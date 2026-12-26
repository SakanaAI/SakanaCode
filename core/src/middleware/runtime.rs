//! Project-scoped middleware execution backed by the process-wide registry.
//!
//! Handlers run in registry priority order. Each validated action mutates the
//! current model/tool environment before the next handler is invoked.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub use super::apply::SessionContinuation;
use super::apply::{
    apply_model_after_actions, apply_model_before_actions, apply_tool_after_actions,
    apply_tool_before_actions, apply_turn_end_actions, reject_wrong_hook, resolve_continuation,
    resolve_gate, GateOutcomes, SessionTitleProposal,
};
use super::audit::MiddlewarePointAudit;
use super::errors::{ModuleLoadError, ModuleLoadReport};
use super::registry;
use super::types::{
    ExtCmd, MiddlewareContext, MiddlewareEventPayload, TokenUsageSummary, ToolResultEdit,
};
use super::wasm::{Impl as WasmImpl, WasmMiddlewareManifest};
use super::{
    MiddlewareConfigurationSchema, MiddlewareImpl, MiddlewareState, POINT_MODEL_AFTER_RESPONSE,
    POINT_MODEL_BEFORE_CALL, POINT_TOOL_AFTER_EXECUTE, POINT_TOOL_BEFORE_EXECUTE,
    POINT_TURN_CANCEL, POINT_TURN_END, POINT_TURN_START,
};
use crate::agent::UiKind;
use crate::client::message::Message;
use crate::client::protocol::{ToolCall, ToolSpec};
use crate::client::LlmClient;
use crate::project_config::MiddlewareActivation;
use crate::tools::media::ToolOutputImage;
use crate::tools::ToolCapability;
use crate::wasm_runtime::{best_effort_name, WasmManifest};

/// Get the per-session sidecar that holds the latest middleware states.
fn state_file_path(cwd: &Path, session_id: &str) -> PathBuf {
    crate::transcript::sessions_dir(cwd).join(format!("{session_id}.middleware-state.json"))
}

/// Load a session's state snapshot, treating a missing or invalid file as empty.
fn read_state_file(path: &Path) -> MiddlewareState {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            log::warn!("cannot parse middleware state {}: {error}", path.display());
            MiddlewareState::new()
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => MiddlewareState::new(),
        Err(error) => {
            log::warn!("cannot read middleware state {}: {error}", path.display());
            MiddlewareState::new()
        }
    }
}

/// Atomically replace the latest state snapshot, removing its file when empty.
fn write_state_file(path: &Path, state: &MiddlewareState) -> io::Result<()> {
    if state.is_empty() {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        };
    }

    let bytes = serde_json::to_vec(state)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    crate::ioutils::write_atomic(path, &bytes)
}

/// Moves persistent state out of the synchronous mutex while middleware awaits.
/// Drop restores it on normal return, cancellation, and unwinding.
struct StateLease<'a> {
    slot: &'a Mutex<MiddlewareState>,
    state_file: Option<PathBuf>,
    original: MiddlewareState,
    value: MiddlewareState,
}

impl<'a> StateLease<'a> {
    fn take(slot: &'a Mutex<MiddlewareState>, state_file: Option<PathBuf>) -> Self {
        let value = std::mem::take(&mut *slot.lock().expect("middleware state poisoned"));
        Self {
            slot,
            state_file,
            original: value.clone(),
            value,
        }
    }
}

impl std::ops::Deref for StateLease<'_> {
    type Target = MiddlewareState;
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl std::ops::DerefMut for StateLease<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

impl Drop for StateLease<'_> {
    fn drop(&mut self) {
        if self.value != self.original {
            if let Some(path) = &self.state_file {
                if let Err(error) = write_state_file(path, &self.value) {
                    log::warn!("cannot save middleware state {}: {error}", path.display());
                }
            }
        }
        *self.slot.lock().expect("middleware state poisoned") = std::mem::take(&mut self.value);
    }
}

/// Host facts included in every middleware invocation for one turn.
pub struct MiddlewareTurnContext<'a> {
    pub client: Cow<'a, LlmClient>,
    pub roots: Cow<'a, [PathBuf]>,
    pub session_id: &'a str,
    pub turn_id: &'a str,
    pub cwd: &'a Path,
    pub is_subagent: bool,
    pub ui_kind: &'a UiKind,
    pub compaction_count: u64,
    pub session_title: String,
}

/// Per-project middleware state. Compiled implementations live in the shared
/// registry; this value owns only activation, roots, state, and the LLM client.
pub struct MiddlewareHost {
    enabled: bool,
    activation: BTreeMap<String, bool>,
    roots: Vec<PathBuf>,
    state: Mutex<MiddlewareState>,
    /// Scoped like `state`: sub-agents share both.
    compactions: AtomicU64,
    invoke_lock: tokio::sync::Mutex<()>,
    cwd: PathBuf,
    client: LlmClient,
}

impl std::fmt::Debug for MiddlewareHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MiddlewareHost")
            .field("enabled", &self.enabled)
            .field("activation", &self.activation)
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

impl MiddlewareHost {
    pub(crate) fn from_config(
        client: LlmClient,
        cwd: &Path,
        config: &MiddlewareActivation,
    ) -> Self {
        let mut roots = vec![cwd.to_owned()];
        if let Some(home) = middleware_home_dir() {
            roots.push(home.join(".sakana"));
            roots.push(home.join(".agents"));
        }
        Self {
            enabled: config.enabled,
            activation: config.module_activation_flags.clone(),
            roots,
            state: Mutex::new(BTreeMap::new()),
            compactions: AtomicU64::new(0),
            invoke_lock: tokio::sync::Mutex::new(()),
            cwd: cwd.to_owned(),
            client,
        }
    }

    /// Clone self with initializing middleware state variable.
    pub(crate) fn fresh(&self) -> Self {
        Self {
            enabled: self.enabled,
            activation: self.activation.clone(),
            roots: self.roots.clone(),
            state: Mutex::new(BTreeMap::new()),
            compactions: AtomicU64::new(0),
            invoke_lock: tokio::sync::Mutex::new(()),
            cwd: self.cwd.clone(),
            client: self.client.clone(),
        }
    }

    #[cfg(test)]
    fn is_active(&self) -> bool {
        self.enabled
            && registry::shared()
                .read()
                .expect("middleware registry poisoned")
                .list()
                .iter()
                .any(|imp| self.activation.get(imp.id()).copied().unwrap_or(true))
    }

    #[cfg(test)]
    fn registered_module_ids(&self) -> Vec<String> {
        if !self.enabled {
            return Vec::new();
        }
        registry::shared()
            .read()
            .expect("middleware registry poisoned")
            .list()
            .iter()
            .filter(|imp| self.activation.get(imp.id()).copied().unwrap_or(true))
            .map(|imp| imp.id().to_owned())
            .collect()
    }

    pub(crate) fn state_snapshot(&self) -> MiddlewareState {
        self.state
            .lock()
            .expect("middleware state poisoned")
            .clone()
    }

    /// Get a state sidecar path for a resumable session.
    fn state_file(&self, turn: &MiddlewareTurnContext<'_>) -> Option<PathBuf> {
        (!turn.is_subagent).then(|| state_file_path(&self.cwd, turn.session_id))
    }

    /// Restore one session's latest middleware state snapshot.
    pub(crate) fn restore_state(&self, session_id: &str) {
        let state = read_state_file(&state_file_path(&self.cwd, session_id));
        *self.state.lock().expect("middleware state poisoned") = state;
    }

    /// Notify middleware that a turn is starting. Returns the point audit for
    /// the transcript when middleware said or attempted anything.
    pub(crate) async fn notify_turn_started(
        &self,
        turn: &MiddlewareTurnContext<'_>,
        input: &str,
        messages: &[Message],
    ) -> Option<MiddlewarePointAudit> {
        self.notify(
            POINT_TURN_START,
            turn,
            MiddlewareEventPayload::turn_start(input.to_owned(), message_count(messages)),
        )
        .await
    }

    /// Notify middleware that a turn completed normally.
    ///
    /// Unlike the other turn points, `turn.end` accepts one action:
    /// `session.continue`; the winning proposal is returned for the session
    /// to resolve.
    pub(crate) async fn notify_turn_completed(
        &self,
        turn: &MiddlewareTurnContext<'_>,
        messages: &[Message],
        context_tokens: u64,
        cumulative_usage: TokenUsageSummary,
        allow_continuation: bool,
    ) -> (
        Option<MiddlewarePointAudit>,
        Option<SessionContinuation>,
        Option<SessionTitleProposal>,
    ) {
        let handlers = self.handlers(POINT_TURN_END);
        if handlers.is_empty() {
            return (None, None, None);
        }
        let payload = MiddlewareEventPayload::turn_end(
            last_assistant_message(messages).map(Into::into),
            message_count(messages),
            context_tokens,
            cumulative_usage,
        );
        let mut audit = MiddlewarePointAudit::new(POINT_TURN_END);
        let _guard = self.invoke_lock.lock().await;
        let mut state = StateLease::take(&self.state, self.state_file(turn));
        let mut pending = None;
        let mut pending_title = None;
        for imp in &handlers {
            let actions = imp
                .invoke_one(
                    POINT_TURN_END,
                    turn,
                    payload.clone(),
                    &mut state,
                    &mut audit,
                )
                .await;
            apply_turn_end_actions(
                imp.id(),
                actions,
                allow_continuation,
                &mut pending,
                &mut pending_title,
                &mut audit,
            );
        }
        let continuation = resolve_continuation(pending);
        (audit.into_nonempty(), continuation, pending_title)
    }

    /// Notify middleware that a turn was cancelled.
    pub(crate) async fn notify_turn_cancelled(
        &self,
        turn: &MiddlewareTurnContext<'_>,
        messages: &[Message],
        context_tokens: u64,
        cumulative_usage: TokenUsageSummary,
    ) -> Option<MiddlewarePointAudit> {
        self.notify(
            POINT_TURN_CANCEL,
            turn,
            MiddlewareEventPayload::turn_cancel(
                last_assistant_message(messages).map(Into::into),
                message_count(messages),
                context_tokens,
                cumulative_usage,
            ),
        )
        .await
    }

    /// Notify-only turn points (`turn.start` / `turn.cancel`): no returned
    /// actions are accepted. Host state calls take effect during invocation;
    /// returned actions are stamped rejected. (`turn.end` is effectful — see
    /// [`Self::notify_turn_completed`].)
    async fn notify(
        &self,
        point: &str,
        turn: &MiddlewareTurnContext<'_>,
        payload: MiddlewareEventPayload,
    ) -> Option<MiddlewarePointAudit> {
        let handlers = self.handlers(point);
        if handlers.is_empty() {
            return None;
        }
        let mut audit = MiddlewarePointAudit::new(point);
        let _guard = self.invoke_lock.lock().await;
        let mut state = StateLease::take(&self.state, self.state_file(turn));
        for imp in &handlers {
            let actions = imp
                .invoke_one(point, turn, payload.clone(), &mut state, &mut audit)
                .await;
            for action in actions {
                reject_wrong_hook(point, imp.id(), &action, &mut audit);
            }
        }
        audit.into_nonempty()
    }

    /// Also returns the point audit for the transcript when middleware
    /// applied or said anything; entries store the injected/replacement
    /// content (`after`) — the pre-mutation history is already on disk.
    ///
    /// The second value is the reply a `model.short_circuit` supplied, if
    /// any: the caller uses it instead of calling the model. Every handler
    /// still runs, so a lower-priority proposal is audited as rejected.
    pub(crate) async fn reduce_model_request(
        &self,
        turn: MiddlewareTurnContext<'_>,
        mut messages: Vec<Message>,
        tools: &mut Vec<ToolSpec>,
    ) -> (Vec<Message>, Option<Message>, Option<MiddlewarePointAudit>) {
        let handlers = self.handlers(POINT_MODEL_BEFORE_CALL);
        if handlers.is_empty() {
            return (messages, None, None);
        }
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_BEFORE_CALL);
        let _guard = self.invoke_lock.lock().await;
        let mut state = StateLease::take(&self.state, self.state_file(&turn));
        let mut short_circuit = None;
        for imp in &handlers {
            let payload = MiddlewareEventPayload::model_before_call(
                messages.iter().map(Into::into).collect(),
                tools.iter().map(ToolSpec::to_summary).collect(),
            );
            let actions = imp
                .invoke_one(
                    POINT_MODEL_BEFORE_CALL,
                    &turn,
                    payload,
                    &mut state,
                    &mut audit,
                )
                .await;
            apply_model_before_actions(
                imp.id(),
                actions,
                &mut messages,
                tools,
                &mut short_circuit,
                &mut audit,
            );
        }
        (messages, short_circuit, audit.into_nonempty())
    }

    /// The audit stores each replaced reply serialized whole (`before`) —
    /// including its `tool_calls`, so a rewrite that tampers with tool
    /// invocations leaves a trace.
    pub(crate) async fn reduce_model_response(
        &self,
        turn: &MiddlewareTurnContext<'_>,
        reply: &mut Message,
    ) -> Option<MiddlewarePointAudit> {
        let handlers = self.handlers(POINT_MODEL_AFTER_RESPONSE);
        if handlers.is_empty() {
            return None;
        }
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_AFTER_RESPONSE);
        let _guard = self.invoke_lock.lock().await;
        let mut state = StateLease::take(&self.state, self.state_file(turn));
        for imp in &handlers {
            let payload = MiddlewareEventPayload::model_after_response((&*reply).into());
            let actions = imp
                .invoke_one(
                    POINT_MODEL_AFTER_RESPONSE,
                    turn,
                    payload,
                    &mut state,
                    &mut audit,
                )
                .await;
            apply_model_after_actions(imp.id(), actions, reply, &mut audit);
        }
        audit.into_nonempty()
    }

    /// The audit marks the winning branch applied; superseded or ignored
    /// proposals are kept as rejected shapes. `tool.input.rewrite` stores
    /// both sides — the executed arguments appear in no message.
    pub(crate) async fn reduce_tool_before(
        &self,
        turn: &MiddlewareTurnContext<'_>,
        call: &mut ToolCall,
        declared: &[ToolCapability],
    ) -> (Option<(String, Option<i32>)>, Option<MiddlewarePointAudit>) {
        let handlers = self.handlers(POINT_TOOL_BEFORE_EXECUTE);
        if handlers.is_empty() {
            return (None, None);
        }
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_BEFORE_EXECUTE);
        let _guard = self.invoke_lock.lock().await;
        let mut state = StateLease::take(&self.state, self.state_file(turn));
        let mut gate = GateOutcomes::default();
        let capabilities: Vec<super::types::ToolCapability> =
            declared.iter().copied().map(Into::into).collect();
        for imp in &handlers {
            let payload = MiddlewareEventPayload::tool_before_execute(
                call.function.name.clone(),
                call.function.arguments.clone(),
                capabilities.clone(),
                provider_call_id(call),
            );
            let actions = imp
                .invoke_one(
                    POINT_TOOL_BEFORE_EXECUTE,
                    turn,
                    payload,
                    &mut state,
                    &mut audit,
                )
                .await;
            apply_tool_before_actions(imp.id(), actions, call, &mut gate, &mut audit);
        }
        let blocked = resolve_gate(gate, &mut audit);
        (blocked, audit.into_nonempty())
    }

    /// One pass over the `tool.after_execute` handlers, from a single registry
    /// snapshot, so a reload takes effect on the next result. Those that may
    /// change the result run first, each seeing it as the previous one left
    /// it; `host_edit` then applies the host's own notices and bound; the rest
    /// observe the result committed to session history. Each handler is given
    /// the changes made so far. `prior_edits` is the kind of each change the
    /// host made before the pass, and `host_edit` returns the kind of each it
    /// makes in it.
    ///
    /// The audit stores each replaced output (`before`); the rewritten value
    /// is what gets recorded as the tool result.
    #[allow(
        clippy::too_many_arguments,
        reason = "one call owns the pass, so both groups share a snapshot and a lock"
    )]
    pub(crate) async fn reduce_tool_after(
        &self,
        turn: &MiddlewareTurnContext<'_>,
        call: &ToolCall,
        output: &mut String,
        media: &mut Vec<ToolOutputImage>,
        success: bool,
        used: &[ToolCapability],
        prior_edits: Vec<&'static str>,
        host_edit: impl FnOnce(&mut String) -> Vec<&'static str> + Send,
    ) -> Option<MiddlewarePointAudit> {
        let (changers, observers): (Vec<_>, Vec<_>) = self
            .handlers(POINT_TOOL_AFTER_EXECUTE)
            .into_iter()
            .partition(MiddlewareImpl::may_change_tool_result);
        if changers.is_empty() && observers.is_empty() {
            host_edit(output);
            return None;
        }
        let mut edits: Vec<_> = prior_edits
            .into_iter()
            .map(ToolResultEdit::by_host)
            .collect();
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_AFTER_EXECUTE);
        let _guard = self.invoke_lock.lock().await;
        let mut state = StateLease::take(&self.state, self.state_file(turn));
        for imp in &changers {
            let payload = tool_after_payload(call, output, &edits, media, success, used);
            let actions = imp
                .invoke_one(
                    POINT_TOOL_AFTER_EXECUTE,
                    turn,
                    payload,
                    &mut state,
                    &mut audit,
                )
                .await;
            apply_tool_after_actions(imp.id(), actions, output, media, &mut edits, &mut audit);
        }
        edits.extend(host_edit(output).into_iter().map(ToolResultEdit::by_host));
        let payload = tool_after_payload(call, output, &edits, media, success, used);
        for imp in &observers {
            let actions = imp
                .invoke_one(
                    POINT_TOOL_AFTER_EXECUTE,
                    turn,
                    payload.clone(),
                    &mut state,
                    &mut audit,
                )
                .await;
            // No permission of theirs covers an action this point accepts.
            for action in actions {
                reject_wrong_hook(POINT_TOOL_AFTER_EXECUTE, imp.id(), &action, &mut audit);
            }
        }
        audit.into_nonempty()
    }

    /// Collect the slash commands offered by the activated middleware.
    ///
    /// Commands are listed per project and UI rather than per turn, so the
    /// modules receive a context without session-specific facts.
    pub(crate) async fn collect_ext_commands(&self, ui_kind: &UiKind) -> Vec<ExtCmd> {
        if !self.enabled {
            return Vec::new();
        }
        let middlewares: Vec<MiddlewareImpl> = registry::shared()
            .read()
            .expect("middleware registry poisoned")
            .list()
            .iter()
            .filter(|imp| self.activation.get(imp.id()).copied().unwrap_or(true))
            .cloned()
            .collect();
        let context = MiddlewareContext {
            cwd: self.cwd.display().to_string(),
            home: middleware_home_dir().map_or_default(|home| home.display().to_string()),
            active_model: None,
            active_model_metadata: None,
            reasoning_effort: None,
            is_subagent: false,
            ui_kind: ui_kind.to_string(),
            compaction_count: 0,
            session_title: String::new(),
        }
        .with_model(&self.client);
        let mut ext_cmds = Vec::new();
        for imp in &middlewares {
            for mut command in imp
                .slash_commands(&self.client, &self.roots, &context)
                .await
            {
                // Record which module returned the command ourselves, rather
                // than trusting whatever the module wrote there.
                command.module_id = imp.id().to_owned();
                ext_cmds.push(command);
            }
        }
        ext_cmds
    }

    fn handlers(&self, point: &str) -> Vec<MiddlewareImpl> {
        if !self.enabled {
            return Vec::new();
        }
        registry::shared()
            .read()
            .expect("middleware registry poisoned")
            .get_handlers(point)
            .into_iter()
            .filter(|imp| self.activation.get(imp.id()).copied().unwrap_or(true))
            .collect()
    }

    pub(crate) fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub(crate) fn increment_compaction_count(&self) {
        self.compactions.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn compaction_count(&self) -> u64 {
        self.compactions.load(Ordering::Relaxed)
    }
}

impl Clone for MiddlewareHost {
    fn clone(&self) -> Self {
        Self {
            enabled: self.enabled,
            activation: self.activation.clone(),
            roots: self.roots.clone(),
            state: Mutex::new(self.state_snapshot()),
            compactions: AtomicU64::new(self.compaction_count()),
            invoke_lock: tokio::sync::Mutex::new(()),
            cwd: self.cwd.clone(),
            client: self.client.clone(),
        }
    }
}

fn message_count(messages: &[Message]) -> u32 {
    u32::try_from(messages.len()).unwrap_or(u32::MAX)
}

fn last_assistant_message(messages: &[Message]) -> Option<Message> {
    messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .cloned()
}

fn tool_after_payload(
    call: &ToolCall,
    output: &str,
    edits: &[ToolResultEdit],
    media: &[ToolOutputImage],
    success: bool,
    used: &[ToolCapability],
) -> MiddlewareEventPayload {
    MiddlewareEventPayload::tool_after_execute(
        call.function.name.clone(),
        call.function.arguments.clone(),
        output.to_owned(),
        edits.to_vec(),
        success,
        used.iter().copied().map(Into::into).collect(),
        media
            .iter()
            .map(|image| image.meta.clone().into())
            .collect(),
        provider_call_id(call),
    )
}

fn provider_call_id(call: &ToolCall) -> Option<String> {
    (!call.id.is_empty()).then(|| call.id.clone())
}

fn middleware_home_dir() -> Option<PathBuf> {
    if cfg!(test) {
        None
    } else {
        dirs::home_dir()
    }
}

#[derive(Debug, Clone)]
pub struct MiddlewareInfo {
    pub id: String,
    pub description: String,
    pub source: String,
}

pub fn registered_middlewares() -> Vec<MiddlewareInfo> {
    registry::shared()
        .read()
        .expect("middleware registry poisoned")
        .list()
        .iter()
        .map(|imp| MiddlewareInfo {
            id: imp.id().to_owned(),
            description: imp.description().to_owned(),
            source: imp.source().unwrap_or("<builtin>").to_owned(),
        })
        .collect()
}

/// Re-read the middleware directory and atomically rebuild the process
/// registry. Existing project hosts observe the new registry on their next
/// hook while retaining their own activation and state.
pub fn reload_user_middlewares() -> Vec<ModuleLoadReport> {
    let mut registry = registry::shared()
        .write()
        .expect("middleware registry poisoned");
    registry.reload_user_middlewares();
    registry.user_reports().to_vec()
}

/// Load reports of the middleware directory from the last registry build,
/// without reading the directory again.
pub fn user_middleware_reports() -> Vec<ModuleLoadReport> {
    registry::shared()
        .read()
        .expect("middleware registry poisoned")
        .user_reports()
        .to_vec()
}

/// Apply the currently configured component parameters to the registered
/// middleware, without reloading the middleware directory.
pub fn reload_middleware_parameters() {
    let parameters = configured_parameters();
    registry::shared()
        .write()
        .expect("middleware registry poisoned")
        .apply_parameters(&parameters);
}

pub fn check_one_module(path: &Path) -> ModuleLoadReport {
    let parameters = configured_parameters();
    match load_file_impl_with_parameters(path, &parameters) {
        Ok(imp) => {
            let module_id = Some(imp.id().to_owned());
            let error = imp.verify().err();
            ModuleLoadReport {
                manifest_path: path.to_owned(),
                module_id,
                error,
            }
        }
        Err(report) => report,
    }
}

/// Register one filesystem middleware in the process-wide registry.
/// Projects refer to it only by id in their activation config.
pub fn register_middleware(path: &Path) -> ModuleLoadReport {
    match load_verified_impl(path) {
        Ok(imp) => {
            let module_id = Some(imp.id().to_owned());
            let _ = registry::shared()
                .write()
                .expect("middleware registry poisoned")
                .register(imp.into());
            ModuleLoadReport {
                manifest_path: path.to_owned(),
                module_id,
                error: None,
            }
        }
        Err(report) => report,
    }
}

/// Register process-wide native middleware supplied by a linked client crate.
/// A registry reload removes it, so the client must register it again.
pub fn register_builtin_middleware<M>(middleware: M) -> Result<(), String>
where
    M: super::Middleware + 'static,
{
    let id = middleware.id().to_owned();
    registry::shared()
        .write()
        .expect("middleware registry poisoned")
        .register(middleware.into())
        .map_err(|_| format!("middleware id {id:?} is already registered"))
}

pub(super) fn load_verified_impl(path: &Path) -> Result<WasmImpl, ModuleLoadReport> {
    let parameters = configured_parameters();
    load_verified_impl_with_parameters(path, &parameters)
}

pub(super) fn load_verified_impl_with_parameters(
    path: &Path,
    parameters: &crate::project_config::ComponentParametersConfig,
) -> Result<WasmImpl, ModuleLoadReport> {
    let imp = load_file_impl_with_parameters(path, parameters)?;
    let module_id = Some(imp.id().to_owned());
    imp.verify().map_err(|error| ModuleLoadReport {
        manifest_path: path.to_owned(),
        module_id,
        error: Some(error),
    })?;
    Ok(imp)
}

fn load_file_impl_with_parameters(
    path: &Path,
    parameters: &crate::project_config::ComponentParametersConfig,
) -> Result<WasmImpl, ModuleLoadReport> {
    let manifest = load_manifest(path).map_err(|error| ModuleLoadReport {
        manifest_path: path.to_owned(),
        module_id: best_effort_name(path),
        error: Some(error),
    })?;
    let module_id = Some(manifest.name().to_owned());
    let mut imp = WasmImpl::load(manifest).map_err(|error| ModuleLoadReport {
        manifest_path: path.to_owned(),
        module_id,
        error: Some(error),
    })?;
    apply_configured_parameters(&mut imp, parameters);
    Ok(imp)
}

fn load_manifest(path: &Path) -> Result<WasmMiddlewareManifest, ModuleLoadError> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        ModuleLoadError::manifest(
            if error.kind() == std::io::ErrorKind::NotFound {
                "manifest.not_found"
            } else {
                "manifest.unreadable"
            },
            format!("read manifest {}: {error}", path.display()),
        )
    })?;
    let mut manifest =
        WasmMiddlewareManifest::from_toml_str(&text).map_err(ModuleLoadError::from)?;
    manifest.normalize_source(path);
    Ok(manifest)
}

pub(super) fn configured_parameters() -> crate::project_config::ComponentParametersConfig {
    crate::project_config::global_config_path()
        .and_then(|path| crate::project_config::ComponentParametersConfig::load(&path).ok())
        .unwrap_or_default()
}

pub(super) fn apply_configured_parameters(
    imp: &mut WasmImpl,
    config: &crate::project_config::ComponentParametersConfig,
) {
    if let Some(overrides) = config.get(imp.id()) {
        imp.set_parameter_overrides(overrides);
    }
}

/// Effective parameters of one currently registered middleware component.
#[allow(clippy::significant_drop_tightening, reason = "false alarm")]
pub fn middleware_parameters(module_id: &str) -> Option<serde_json::Value> {
    let registry = registry::shared().read().ok()?;
    let implementation = registry.list().iter().find(|item| item.id() == module_id)?;
    implementation.middleware_parameters()
}

/// Get the configuration schema of middleware parameters.
#[allow(clippy::significant_drop_tightening, reason = "false alarm")]
pub fn middleware_configuration_schema(module_id: &str) -> Option<MiddlewareConfigurationSchema> {
    let registry = registry::shared().read().ok()?;
    let implementation = registry.list().iter().find(|item| item.id() == module_id)?;
    implementation.middleware_configuration_schema()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_lease_saves_changed_snapshots_and_removes_cleared_state() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.middleware-state.json");
        let module_id = "@test/state".to_owned();
        let state = Mutex::new(BTreeMap::from([(
            module_id.clone(),
            serde_json::json!({ "count": 1 }),
        )]));

        {
            let _lease = StateLease::take(&state, Some(path.clone()));
        }
        assert!(!path.exists());

        {
            let mut lease = StateLease::take(&state, Some(path.clone()));
            lease.get_mut(&module_id).unwrap()["count"] = serde_json::json!(2);
            lease.get_mut(&module_id).unwrap()["_private"] = serde_json::json!(true);
        }
        assert_eq!(read_state_file(&path), *state.lock().unwrap());

        {
            let mut lease = StateLease::take(&state, Some(path.clone()));
            lease.remove(&module_id);
        }
        assert!(!path.exists());
    }

    #[test]
    fn handlers_run_in_descending_priority_order() {
        let handlers = registry::shared()
            .read()
            .unwrap()
            .get_handlers(POINT_MODEL_BEFORE_CALL);
        assert!(handlers
            .windows(2)
            .all(|pair| pair[0].priority() >= pair[1].priority()));
    }

    #[test]
    fn absent_provider_call_id_maps_to_none_not_empty() {
        let mut call = ToolCall {
            id: String::new(),
            kind: "function".into(),
            function: crate::client::protocol::FunctionCall {
                name: "bash".into(),
                arguments: "{}".into(),
            },
        };
        assert_eq!(provider_call_id(&call), None);
        call.id = "call_1".into();
        assert_eq!(provider_call_id(&call).as_deref(), Some("call_1"));
    }

    #[test]
    fn registry_is_process_wide_but_activation_is_per_project() {
        assert!(std::ptr::eq(registry::shared(), registry::shared()));

        let enabled = MiddlewareHost::from_config(
            LlmClient::new_null(),
            Path::new("/tmp/project-a"),
            &MiddlewareActivation::default(),
        );
        let disabled = MiddlewareHost::from_config(
            LlmClient::new_null(),
            Path::new("/tmp/project-b"),
            &MiddlewareActivation {
                enabled: false,
                module_activation_flags: BTreeMap::new(),
            },
        );

        assert!(enabled.is_active());
        assert!(!disabled.is_active());
        assert!(!enabled.registered_module_ids().is_empty());
        assert!(disabled.registered_module_ids().is_empty());
    }

    #[test]
    fn chat_activation_ignores_project_switches() {
        let cwd =
            std::env::temp_dir().join(format!("sakanacode-chat-middleware-{}", std::process::id()));
        std::fs::create_dir_all(cwd.join(".sakana")).unwrap();
        std::fs::write(
            cwd.join(".sakana/config.toml"),
            "[runtime.middleware_activation]\nenabled = false\n",
        )
        .unwrap();

        let project_config = MiddlewareActivation::load(&cwd.join(".sakana/config.toml")).unwrap();
        let project = MiddlewareHost::from_config(LlmClient::new_null(), &cwd, &project_config);
        let chat = MiddlewareHost::from_config(
            LlmClient::new_null(),
            &cwd,
            &MiddlewareActivation::default(),
        );

        assert!(!project.is_active());
        assert!(chat.is_active());
        assert!(!chat.registered_module_ids().is_empty());
        let _ = std::fs::remove_dir_all(cwd);
    }

    /// Run the built-in modules before a model call and return the system prompt.
    async fn system_prompt_in(cwd: &Path) -> String {
        let client = LlmClient::new_null();
        let host =
            MiddlewareHost::from_config(client.clone(), cwd, &MiddlewareActivation::default());
        let turn = MiddlewareTurnContext {
            client: Cow::Owned(client),
            roots: Cow::Borrowed(host.roots()),
            session_id: "session",
            turn_id: "turn",
            cwd,
            is_subagent: true,
            ui_kind: &UiKind::Cli,
            compaction_count: 0,
            session_title: String::new(),
        };
        let (messages, _, _) = host
            .reduce_model_request(turn, vec![Message::system("base")], &mut Vec::new())
            .await;
        messages[0].content.clone().unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_in_a_subdirectory_gets_the_instructions_of_the_repository() {
        // A repository has a `.git` directory, a linked worktree or submodule a
        // file, and some setups a symlink out of the checkout.
        let elsewhere = tempfile::tempdir().unwrap();
        for kind in ["directory", "file", "symlink"] {
            let repo = tempfile::tempdir().unwrap();
            let app = std::fs::canonicalize(repo.path())
                .unwrap()
                .join("packages/app");
            std::fs::create_dir_all(&app).unwrap();
            let git = repo.path().join(".git");
            match kind {
                "directory" => std::fs::create_dir_all(git).unwrap(),
                "file" => std::fs::write(git, "gitdir: elsewhere").unwrap(),
                _ => std::os::unix::fs::symlink(elsewhere.path(), git).unwrap(),
            }
            std::fs::write(repo.path().join("AGENTS.md"), "root rule").unwrap();
            std::fs::write(repo.path().join("packages/AGENTS.md"), "packages rule").unwrap();
            std::fs::write(app.join("AGENTS.md"), "app rule").unwrap();

            let prompt = system_prompt_in(&app).await;
            let position = |rule| {
                prompt
                    .find(rule)
                    .unwrap_or_else(|| panic!("{kind}, {rule}: {prompt}"))
            };
            assert!(position("root rule") < position("packages rule"));
            assert!(position("packages rule") < position("app rule"));
        }
    }

    #[tokio::test]
    async fn parent_instructions_stay_out_without_a_repository() {
        let parent = tempfile::tempdir().unwrap();
        let cwd = parent.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(parent.path().join("AGENTS.md"), "parent rule").unwrap();
        std::fs::write(cwd.join("AGENTS.md"), "cwd rule").unwrap();

        let prompt = system_prompt_in(&cwd).await;
        assert!(prompt.contains("cwd rule"), "{prompt}");
        assert!(!prompt.contains("parent rule"), "{prompt}");
    }

    /// The host drops a response over the module's output limit as a whole, so
    /// large files of parent directories must not push out the nearest one.
    #[cfg(unix)]
    #[tokio::test]
    async fn oversized_parent_instructions_leave_the_nearest_ones() {
        let repo = tempfile::tempdir().unwrap();
        let app = std::fs::canonicalize(repo.path())
            .unwrap()
            .join("packages/app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        let large = |letter: &str, kib: usize| letter.repeat(kib * 1024);
        // Too large alone, too large together with the next one, and fitting.
        std::fs::write(repo.path().join("AGENTS.md"), large("x", 300)).unwrap();
        std::fs::write(repo.path().join("packages/AGENTS.md"), large("y", 200)).unwrap();
        std::fs::write(app.join("AGENTS.md"), large("z", 100)).unwrap();

        let prompt = system_prompt_in(&app).await;
        assert!(prompt.contains("zzz"));
        assert!(!prompt.contains("xxx"));
        assert!(!prompt.contains("yyy"));
    }

    #[test]
    fn one_standard_module_can_be_disabled_for_only_one_project() {
        let mut config = MiddlewareActivation::default();
        config.set_module_enabled("@std/agents-md-loader".into(), false);
        let customized = MiddlewareHost::from_config(
            LlmClient::new_null(),
            Path::new("/tmp/project-c"),
            &config,
        );
        let default = MiddlewareHost::from_config(
            LlmClient::new_null(),
            Path::new("/tmp/project-d"),
            &MiddlewareActivation::default(),
        );

        assert!(!customized
            .registered_module_ids()
            .iter()
            .any(|id| id == "@std/agents-md-loader"));
        assert!(default
            .registered_module_ids()
            .iter()
            .any(|id| id == "@std/agents-md-loader"));
    }
}
