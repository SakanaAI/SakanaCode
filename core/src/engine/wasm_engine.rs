//! WASM-based engine implementation.
use std::borrow::Cow;
use std::future::Future;
use std::ops::ControlFlow;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use semver::Version;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::Store;
use wasmtime_wasi::{WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtxView, WasiHttpView};

use crate::client::message::Message;
use crate::engine::common_tasks::spawn_compaction;
use crate::error::Coded;
use crate::middleware::{ModuleLoadError, ModuleLoadReport};
use crate::protocol::{Op, Submission, UserInputPayload};
use crate::session::Session;
use crate::transcript::CompactionReason;
use crate::wasm_runtime::{
    best_effort_name, build_default_linker, default_wasi_view_impls, load_wasm_component,
    shared_engine, wasm_module_log, ManifestError, WasiResources, WasmManifest, WasmManifestHeader,
};

/// The `kind` an engine module manifest declares (the consolidated header's
/// [`WasmManifestHeader::validate`] enforces it).
pub const ENGINE_MODULE_KIND: &str = "engine.wasm_module";
const ENGINE_API_VERSION: Version = Version::new(1, 0, 0);

const ENGINE_WASM_DEADLINE_IN_TICKS: u64 = 365 * 24 * 60 * 60 * 100; // 1 year (1 tick = 10ms)

#[allow(clippy::impl_trait_in_params, reason = "macro-generated code")]
mod generated_bindings {
    wasmtime::component::bindgen!({
        world: "engine-module",
        path: "wit/engine",
        imports: {
            "sakanacode:engine/host.notify-turn-started": async,
            "sakanacode:engine/host.notify-turn-completed": async,
            "sakanacode:engine/host.notify-turn-aborted": async,
            "sakanacode:engine/host.call-llm": async,
            "sakanacode:engine/host.call-tool": async,
        },
        exports: {
            default: async,
        }
    });
}
use generated_bindings::{sakanacode, EngineModule, EngineModulePre};

/// An engine module manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmEngineManifest {
    #[serde(flatten)]
    header: WasmManifestHeader,
}

impl WasmEngineManifest {
    pub fn parameters_json(&self) -> String {
        serde_json::to_string(self.parameters())
            .expect("non serializable value found in `parameters`.")
    }
}

impl WasmManifest for WasmEngineManifest {
    fn header(&self) -> &WasmManifestHeader {
        &self.header
    }
    fn header_mut(&mut self) -> &mut WasmManifestHeader {
        &mut self.header
    }
    fn validate(&self) -> Result<(), ManifestError> {
        self.header().validate()?;
        if self.header().kind() != ENGINE_MODULE_KIND {
            return Err(ManifestError::WrongKind {
                actual: self.header().kind().to_owned(),
                expected: ENGINE_MODULE_KIND.to_owned(),
            });
        }
        if self.api_version() != &ENGINE_API_VERSION {
            return Err(ManifestError::WrongApiVersion {
                actual: self.api_version().clone(),
                expected: ENGINE_API_VERSION.to_string(),
            });
        }

        if let Some(source_path) = self.source_path() {
            if !source_path.is_file() {
                return Err(ManifestError::UnreadableSource { path: source_path });
            }
        }
        Ok(())
    }
}

/// Report whether one engine-module manifest loads, discarding the compiled
/// artifact. To RUN the engine, use
/// [`EngineBuilder::checked_wasm`](crate::engine::EngineBuilder::checked_wasm).
pub fn check_engine_module(manifest_path: &Path) -> ModuleLoadReport {
    ModuleLoadReport {
        manifest_path: manifest_path.to_path_buf(),
        module_id: best_effort_name(manifest_path),
        error: load_checked_engine(manifest_path).err(),
    }
}

/// Load, validate, and compile one engine module — the single primitive
/// behind both the check and the builder, so they cannot diverge.
///
/// Stages, each with its own error code: manifest, component compile, and a
/// world-level link check (imports and the `engine-module` exports; no store,
/// no session).
pub fn load_checked_engine(manifest_path: &Path) -> Result<Arc<WasmEngineImpl>, ModuleLoadError> {
    // Manifest stage. Same read semantics (and codes) as the middleware
    // loader: a missing file is structural, everything else is unreadable.
    let manifest = WasmEngineManifest::load_toml(manifest_path)?;

    let imp = WasmEngineImpl::load(manifest.clone())
        .map_err(|e| ModuleLoadError::component("component.invalid", format!("{e:#}")))?;

    // Link stage, without instantiating: `instantiate_pre` resolves the
    // imports (catching a wrong-world binary), `EngineModulePre` requires the
    // world's exports (catching one that exports nothing).
    let linker: wasmtime::component::Linker<HostState> =
        build_default_linker!(async, EngineModule, manifest.links())
            .map_err(|e| ModuleLoadError::link("link.instantiate_failed", format!("{e:#}")))?;
    let pre = linker
        .instantiate_pre(&imp.component)
        .map_err(|e| ModuleLoadError::link("link.instantiate_failed", format!("{e:#}")))?;
    EngineModulePre::new(pre)
        .map_err(|e| ModuleLoadError::link("link.missing_exports", format!("{e:#}")))?;
    Ok(imp)
}

/// Temporary object for constructing json for [`Submission`].
#[derive(Deserialize, Serialize)]
struct SubmissionJson<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    #[serde(flatten)]
    op: Cow<'a, Op>,
}

fn submission_to_json(msg: &Submission) -> String {
    serde_json::to_string(&SubmissionJson {
        id: Some(&msg.id),
        op: Cow::Borrowed(&msg.op),
    })
    .expect("INTERNAL ERROR: SubmissionJson should always be JSON-serializable.")
}

/// Host state data type for WASM invocation.
struct HostState {
    imp: Arc<WasmEngineImpl>,
    module_id: String,
    wasi_resources: WasiResources,
    parameters_json: String,
    session: Arc<Session>,
    /// Cancellation token supplied by the caller for a synchronous single turn.
    turn_cancel: Option<CancellationToken>,
}

impl HostState {
    fn new(
        imp: Arc<WasmEngineImpl>,
        session: Arc<Session>,
        turn_cancel: Option<CancellationToken>,
    ) -> Self {
        let wasi_resources = WasiResources::with_preopen_roots(imp.manifest.links(), &[]);
        Self {
            module_id: imp.manifest.name().to_owned(),
            parameters_json: imp.manifest.parameters_json(),
            imp,
            wasi_resources,
            session,
            turn_cancel,
        }
    }

    fn current_cancel_token(&self) -> CancellationToken {
        self.turn_cancel
            .clone()
            .or_else(|| self.session.active_cancel_token())
            .unwrap_or_else(|| {
                log::warn!("engine host operation called without an active turn");
                CancellationToken::new()
            })
    }
}

#[allow(clippy::needless_pass_by_ref_mut, reason = "generated interface")]
impl sakanacode::engine::host::Host for HostState {
    fn log(&mut self, level: String, message: String) {
        wasm_module_log(&self.module_id, &level, &message);
    }

    fn parameters(&mut self) -> String {
        self.parameters_json.clone()
    }

    fn is_session_active(&mut self) -> bool {
        self.session.is_busy()
    }

    fn finish_active_task(&mut self) -> String {
        self.session.unset_busy();
        self.session.note_turn_provenance(false);
        // User-queued work first; only an idle session starts the continuation.
        if let Some(submission) = self.session.pop_queue() {
            self.session
                .take_continuation_dropped(false, "user input takes priority");
            return submission_to_json(&submission);
        }
        self.session
            .take_continuation_submission()
            .map_or_else(String::new, |submission| {
                self.session.note_turn_provenance(true);
                submission_to_json(&submission)
            })
    }

    fn cancel_active_session(&mut self) {
        self.session.interrupt_turn();
    }

    fn notify_submitted(&mut self, submission_id: String, client_message_id: String) {
        self.session
            .notify_submitted(&submission_id, &client_message_id);
    }

    async fn notify_turn_started(&mut self, submission_id: String, input: String) {
        self.session.begin_turn(&submission_id, &input).await;
    }

    async fn notify_turn_aborted(&mut self, submission_id: String) {
        self.session.finish_turn_aborted(&submission_id).await;
    }

    async fn notify_turn_completed(&mut self, submission_id: String) {
        if self.current_cancel_token().is_cancelled() {
            self.session.finish_turn_aborted(&submission_id).await;
        } else {
            self.session.finish_turn_completed(&submission_id).await;
        }
    }

    async fn call_llm(&mut self, submission_id: String, message_json: String) -> String {
        let cancel = self.current_cancel_token();
        // The engine decides what (if anything) to add before the call. An empty
        // string adds nothing; otherwise it is a JSON `Message`, recorded as-is
        // so it keeps its attachments (a text-only `call-llm` cannot carry those).
        if !message_json.trim().is_empty() {
            match serde_json::from_str::<Message>(&message_json) {
                Ok(message) => self.session.record(message),
                Err(error) => {
                    log::error!("call_llm received an undecodable message: {error}");
                    return r#"{"type": "error"}"#.to_owned();
                }
            }
        }
        // An engine records its opening input with the turn's first call, so
        // the queued inputs that join the turn can only follow it from here.
        if !cancel.is_cancelled() {
            self.session.steer_queued_inputs(&submission_id);
        }
        let result = self.session.call_llm(&submission_id, &cancel).await;
        if cancel.is_cancelled() {
            return r#"{"type": "cancelled"}"#.to_owned();
        }
        match result {
            Ok(msg) => {
                self.session.record(msg.clone());
                // TODO: this and below JSON literals shouldn't be hard coded.
                //       we need to introduce mechanism to convert errors into json.
                serde_json::to_string(&msg).unwrap_or_else(|_| r#"{"type": "error"}"#.to_owned())
            }
            Err(e) => {
                log::warn!("error occured in call_llm {e}");
                r#"{"type": "error"}"#.to_owned()
            }
        }
    }

    async fn call_tool(&mut self, submission_id: String, tool: String) -> String {
        let cancel = self.current_cancel_token();

        let Ok(tool_call) = serde_json::from_str(&tool) else {
            // TODO: this and below JSON literals shouldn't be hard coded.
            //       we need to introduce mechanism to convert errors into json.
            return r#"{"type": "error", "reason": "json error"}"#.to_owned();
        };

        match self
            .session
            .call_tool(&submission_id, tool_call, &cancel)
            .await
        {
            Ok((output, _)) => output,
            Err(_) => r#"{"type": "error", "reason": "tool error"}"#.to_owned(),
        }
    }

    fn queue_input(&mut self, submission_json: String) -> bool {
        let Ok(sub) = serde_json::from_str::<SubmissionJson>(&submission_json) else {
            log::error!("failed to parse submission json.");
            return false;
        };
        let Some(sub_id) = &sub.id else {
            log::error!("input to be queued does not have a submission id");
            return false;
        };

        if let Op::UserInput(input) = sub.op.as_ref() {
            if self.session.is_busy() {
                // Synthetic turns steer by default. Explicitly opted-in inputs
                // also try steering; a closed mailbox falls back to the queue.
                if !((self.session.current_turn_synthetic() || input.try_steering())
                    && self.session.steer_user_input(sub_id, input))
                {
                    self.session
                        .enqueue_submission(Submission::new(sub_id.to_owned(), input.clone()));
                }
                true
            } else {
                false
            }
        } else {
            log::error!("submission to be queued is not a user-input submission");
            false
        }
    }

    fn start_steering(&mut self, submission_id: String, client_message_id: String) {
        self.session
            .start_steering(&submission_id, &client_message_id);
    }

    fn drain_mailbox(&mut self, submission_id: String) -> bool {
        self.session.drain_mailbox(&submission_id)
    }

    fn try_close_mailbox(&mut self) -> bool {
        self.session.try_close_mailbox().is_ok()
    }

    fn spawn(&mut self, submission_id: String, func_name: String, params_json: String) {
        if let Err(e) = spawn_impl(
            Arc::clone(&self.imp),
            Arc::clone(&self.session),
            &submission_id,
            func_name.clone(),
            params_json,
        ) {
            log::error!("Failed to spawn subtask: {func_name}, e={e}");
        }
    }

    fn spawn_builtin_compaction(&mut self, submission_id: String, params_json: String) {
        #[derive(Deserialize, Serialize)]
        struct CompactionParams<'a> {
            reason: &'a str,
        }
        let compaction_params: CompactionParams<'_> =
            serde_json::from_str(&params_json).expect("compaction params protocol error.");
        let compaction_reason = CompactionReason::from_str(compaction_params.reason)
            .unwrap_or_else(|()| {
                log::warn!(
                    "Unknown compaction reason specified \"{}\" fall back to \"manual\"",
                    compaction_params.reason
                );
                CompactionReason::Manual
            });

        if self.session.set_busy() {
            self.session
                .enqueue_submission(Submission::new(submission_id, Op::Compact));
        } else {
            spawn_compaction(Arc::clone(&self.session), submission_id, compaction_reason);
        }
    }
}

default_wasi_view_impls!(HostState);

pub struct WasmEngineImpl {
    manifest: WasmEngineManifest,
    component: Component,
}

impl WasmEngineImpl {
    pub fn load(manifest: WasmEngineManifest) -> anyhow::Result<Arc<Self>> {
        let component = load_wasm_component(&manifest)?;
        Ok(Arc::new(Self {
            manifest,
            component,
        }))
    }

    async fn call<R, Fut>(
        self: &Arc<Self>,
        session: Arc<Session>,
        turn_cancel: Option<CancellationToken>,
        f: impl FnOnce(EngineModule, Store<HostState>) -> Fut,
    ) -> anyhow::Result<R>
    where
        Fut: Future<Output = wasmtime::Result<R>>,
        R: 'static,
    {
        let mut store = Store::new(
            &shared_engine(),
            HostState::new(Arc::clone(self), session, turn_cancel),
        );
        store.set_epoch_deadline(ENGINE_WASM_DEADLINE_IN_TICKS);

        let linker = build_default_linker!(async, EngineModule, self.manifest.links())?;
        let rt = EngineModule::instantiate_async(&mut store, &self.component, &linker).await?;
        Ok(f(rt, store).await?)
    }

    pub(crate) async fn submission_handler(
        self: &Arc<Self>,
        session: Arc<Session>,
    ) -> anyhow::Result<WasmSubmissionHandler> {
        let mut store = Store::new(
            &shared_engine(),
            HostState::new(Arc::clone(self), session, None),
        );
        store.set_epoch_deadline(ENGINE_WASM_DEADLINE_IN_TICKS);
        let linker = build_default_linker!(async, EngineModule, self.manifest.links())?;
        let module = EngineModule::instantiate_async(&mut store, &self.component, &linker).await?;
        Ok(WasmSubmissionHandler { module, store })
    }

    pub async fn run_single_turn(
        self: &Arc<Self>,
        session: Arc<Session>,
        id: String,
        text: String,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let submission = Submission::new(id, UserInputPayload::new(text));
        let submission_json = submission_to_json(&submission);
        self.call(session, Some(cancel.clone()), async |rt, store| {
            rt.call_invoke_single_turn(store, &submission_json).await
        })
        .await
    }

    /// Get the manifest this engine module was loaded with.
    pub(crate) fn manifest(&self) -> &WasmEngineManifest {
        &self.manifest
    }
}

pub struct WasmSubmissionHandler {
    module: EngineModule,
    store: Store<HostState>,
}

impl WasmSubmissionHandler {
    pub async fn handle_submission(
        &mut self,
        submission: &Submission,
    ) -> anyhow::Result<ControlFlow<()>> {
        let submission_json = submission_to_json(submission);
        let should_continue = self
            .module
            .call_handle_submission(&mut self.store, &submission_json)
            .await?;
        Ok(if should_continue {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        })
    }
}

fn spawn_impl(
    imp: Arc<WasmEngineImpl>,
    session: Arc<Session>,
    submission_id: &str,
    func_name: String,
    params_json: String,
) -> anyhow::Result<()> {
    if session.set_busy() {
        session.emit_turn_failed(
            submission_id,
            &Coded::message_only("busy: a turn is already running", "turn_busy"),
        );
        return Ok(());
    }
    let submission_id_str = submission_id.to_owned();
    Arc::clone(&session).spawn_task(submission_id, async move |session, _cancel| {
        let mut store = Store::new(
            &shared_engine(),
            HostState::new(Arc::clone(&imp), Arc::clone(&session), None),
        );
        store.set_epoch_deadline(ENGINE_WASM_DEADLINE_IN_TICKS);
        let Ok(linker) = build_default_linker!(async, EngineModule, imp.manifest().links()) else {
            session.emit_turn_failed(
                &submission_id_str,
                &Coded::message_only("failed to build wasm linker", "engine.wasm.linker"),
            );
            return;
        };
        let Ok(rt) = EngineModule::instantiate_async(&mut store, &imp.component, &linker).await
        else {
            // internally this can also happen when the deadline is not properly set.
            session.emit_turn_failed(
                &submission_id_str,
                &Coded::message_only(
                    "failed to instantiate the module.",
                    "engine.wasm.module_loading",
                ),
            );
            return;
        };
        let result = rt
            .call_invoke_sub_task(&mut store, &func_name, &params_json)
            .await;
        if let Err(e) = result {
            session.emit_turn_failed(&submission_id_str, &Coded::new(e, "engine.wasm.invocation"));
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::Value;
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request};

    use crate::agent::AgentState;
    use crate::client::message::{Message, Reply};
    use crate::client::mock::FlakyMockClient;
    use crate::client::mock::{completion_response, request_has_message};
    use crate::client::protocol::{FunctionCall, ToolCall};
    use crate::client::{LlmClient, LlmError};
    use crate::constants::agent::SUMMARIZATION_PROMPT;
    use crate::engine::{EngineBuilder, EngineImpl};
    use crate::policy::Policy;
    use crate::protocol::{Event, EventMsg, QueueMessageState};
    use crate::session::client::Submitter;

    fn init_test_logger() {
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
            .is_test(true)
            .try_init();
    }

    fn std_engine_manifest() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../test_modules/std_engine/manifest.toml")
    }

    #[test]
    fn engine_entry_point_uses_an_async_linker() {
        let manifest = WasmEngineManifest::load_toml(&std_engine_manifest()).unwrap();
        let _: Linker<HostState> =
            build_default_linker!(async, EngineModule, manifest.links()).unwrap();
    }

    /// A checked builder carries the compiled module: `build` still works
    /// after the files are deleted, and returns the same artifact.
    #[test]
    fn a_checked_builder_survives_the_module_disappearing() {
        let dir_guard = tempfile::tempdir().unwrap();
        let dir = dir_guard.path().to_path_buf();
        let wasm = dir.join("std_engine.wasm");
        let manifest = dir.join("manifest.toml");
        let fixture = WasmEngineManifest::load_toml(&std_engine_manifest()).unwrap();
        std::fs::copy(fixture.source(), &wasm).unwrap();
        std::fs::write(
            &manifest,
            format!(
                "name = \"@test/std_engine\"\nkind = \"engine.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"{}\"\n",
                wasm.display()
            ),
        )
        .unwrap();

        let builder = EngineBuilder::checked_wasm(&manifest).expect("fixture is loadable");
        std::fs::remove_file(&wasm).unwrap();
        std::fs::remove_file(&manifest).unwrap();

        let (first, second) = (
            builder.build().expect("checked build needs no files"),
            builder.build().expect("checked build needs no files"),
        );
        match (first, second) {
            (EngineImpl::Wasm(a), EngineImpl::Wasm(b)) => {
                assert!(Arc::ptr_eq(&a, &b), "the module must compile exactly once");
            }
            _ => panic!("a checked wasm builder must build a wasm engine"),
        }
    }

    /// The check probe passes the real engine fixture end to end: manifest,
    /// compile, and the world-level link check.
    #[test]
    fn check_accepts_the_std_engine_fixture() {
        let report = check_engine_module(&std_engine_manifest());
        assert_eq!(report.module_id.as_deref(), Some("@test/std_engine"));
        assert!(
            report.error.is_none(),
            "unexpected error: {:?}",
            report.error
        );
    }

    /// Each probe stage reports its own structured code — the shapes the CLI
    /// and GUI checks key their presentation on.
    #[test]
    fn check_reports_the_failing_stage() {
        let dir_guard = tempfile::tempdir().unwrap();
        let dir = dir_guard.path().to_path_buf();
        let code = |r: &ModuleLoadReport| {
            serde_json::to_value(r.error.as_ref().unwrap()).unwrap()["code"]
                .as_str()
                .unwrap()
                .to_owned()
        };

        // Manifest stage: the file is missing.
        let report = check_engine_module(&dir.join("nope/manifest.toml"));
        assert_eq!(code(&report), "manifest.read");

        // Manifest stage: a middleware manifest is not an engine.
        let wrong = dir.join("wrong_kind.toml");
        std::fs::write(
            &wrong,
            "name = \"mw\"\nkind = \"middleware.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"./x.wasm\"\n",
        )
        .unwrap();
        assert_eq!(code(&check_engine_module(&wrong)), "manifest.wrong_kind");

        // Manifest stage: the declared source does not exist.
        let missing_src = dir.join("missing_source.toml");
        std::fs::write(
            &missing_src,
            "name = \"e\"\nkind = \"engine.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"./missing.wasm\"\n",
        )
        .unwrap();
        assert_eq!(
            code(&check_engine_module(&missing_src)),
            "manifest.unreadable_source"
        );

        // Link stage: a component with no exports satisfies every import
        // trivially, so only the export check can reject it.
        let empty = dir.join("empty.wasm");
        // The 8-byte component preamble: "\0asm" + component layer/version.
        std::fs::write(&empty, b"\x00asm\x0d\x00\x01\x00").unwrap();
        let empty_manifest = dir.join("empty.toml");
        std::fs::write(
            &empty_manifest,
            format!(
                "name = \"@test/empty\"\nkind = \"engine.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"{}\"\n",
                empty.display()
            ),
        )
        .unwrap();
        let report = check_engine_module(&empty_manifest);
        assert_eq!(code(&report), "link.missing_exports");

        // Link stage: a middleware component compiles but cannot satisfy the
        // engine imports.
        let mw_wasm = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/wasm_middleware/counter/counter.wasm");
        if mw_wasm.is_file() {
            let wrong_world = dir.join("wrong_world.toml");
            std::fs::write(
                &wrong_world,
                format!(
                    "name = \"mw-as-engine\"\nkind = \"engine.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"{}\"\n",
                    mw_wasm.display()
                ),
            )
            .unwrap();
            let report = check_engine_module(&wrong_world);
            assert_eq!(code(&report), "link.instantiate_failed");
        }
    }

    fn loop_session(
        id: &str,
        agent_state: Arc<AgentState>,
        tx: tokio::sync::mpsc::UnboundedSender<Submission>,
    ) -> Arc<Session> {
        Arc::new(Session::new(id, agent_state).with_submitter(Submitter::new(tx)))
    }

    /// Run the std engine for one submission and return the single provider
    /// request it produced, so a test can inspect the wire content parts.
    #[allow(clippy::wildcard_enum_match_arm, reason = "test event drain")]
    async fn std_engine_single_request(
        tag: &str,
        input: impl FnOnce(&Path, &str) -> UserInputPayload,
    ) -> Request {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response("ok"))
            .expect(1)
            .mount(&server)
            .await;

        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let manifest_path = std_engine_manifest();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                server.uri(),
                "test-key",
                "test-model",
            ))
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_engine_builder(EngineBuilder::wasm(&manifest_path))
            .with_event_sender(event_tx),
        );
        let session_id = format!("wasm_image_{tag}");
        let input = input(&cwd, &session_id);
        let session = loop_session(&session_id, agent_state, submission_tx.clone());
        init_test_logger();

        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();
        let engine_task = tokio::spawn(EngineImpl::Wasm(imp).main_loop(session, submission_rx));

        submission_tx.send(Submission::new("s_001", input)).unwrap();
        submission_tx
            .send(Submission::new("s_end", Op::End))
            .unwrap();

        while let Some(event) = event_rx.recv().await {
            match event.msg {
                EventMsg::TurnComplete => break,
                EventMsg::TurnAborted => panic!("turn should not be cancelled"),
                EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        engine_task.await.expect("engine should terminate normally");

        let mut requests = server
            .received_requests()
            .await
            .expect("request recording should be enabled");
        assert_eq!(requests.len(), 1, "expected exactly one provider request");
        server.verify().await;
        requests.remove(0)
    }

    /// A PNG's signature, enough for the content sniffing to call it an image.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    /// `PNG` as the data URL the provider receives.
    const PNG_URL: &str = "data:image/png;base64,iVBORw0KGgo=";

    /// An input carrying `PNG` as a file kept with the session.
    fn input_with_image(cwd: &Path, session_id: &str, text: &str) -> UserInputPayload {
        let source = cwd.join("shot.png");
        std::fs::write(&source, PNG).unwrap();
        let kept = crate::attachments::keep(
            cwd,
            session_id,
            vec![crate::attachments::inspect(&source).unwrap()],
        )
        .unwrap();
        UserInputPayload::new(text).with_attachments(kept)
    }

    /// True when a user message on the wire carries `expected_image`, and either
    /// the given text part (Some) or no text part at all (None).
    fn user_message_has_image(
        request: &Request,
        expected_text: Option<&str>,
        expected_image: &str,
    ) -> bool {
        let Ok(body) = request.body_json::<Value>() else {
            return false;
        };
        body["input"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                if message["role"] != "user" {
                    return false;
                }
                let Some(parts) = message["content"].as_array() else {
                    return false;
                };
                let has_image = parts.iter().any(|part| {
                    part["type"] == "input_image"
                        && part["image_url"].as_str() == Some(expected_image)
                });
                let text_matches = expected_text.map_or_else(
                    || !parts.iter().any(|part| part["type"] == "input_text"),
                    |text| {
                        parts.iter().any(|part| {
                            part["type"] == "input_text" && part["text"].as_str() == Some(text)
                        })
                    },
                );
                has_image && text_matches
            })
        })
    }

    /// A wrong-world component: `WasmEngineImpl::load` only compiles, so it
    /// passes the static check and fails at instantiation.
    fn wrong_world_engine() -> Arc<WasmEngineImpl> {
        let dir = tempfile::tempdir().unwrap();
        let manifest_path = dir.path().join("manifest.toml");
        std::fs::write(
            &manifest_path,
            format!(
                "name = \"@test/wrong-world\"\nkind = \"engine.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"{}\"\n",
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("testdata/wasm_middleware/counter/counter.wasm")
                    .display()
            ),
        )
        .unwrap();
        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        WasmEngineImpl::load(manifest).expect("a middleware component still compiles")
    }

    /// The events up to and including the first `Error`, and its index.
    async fn events_until_error(rx: &mut UnboundedReceiver<Event>) -> (Vec<Event>, usize) {
        let mut events = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .expect("the failure must be reported, not swallowed")
                .expect("event stream must not end silently");
            let is_error = matches!(event.msg, EventMsg::Error { .. });
            events.push(event);
            if is_error {
                let at = events.len() - 1;
                return (events, at);
            }
        }
    }

    /// An engine that compiles but cannot be instantiated reports why, against
    /// the submission that asked for it — the static check cannot catch a
    /// component that traps while initializing, so this must surface at run
    /// time rather than ending the stream. Like every failure terminal, the
    /// `Error` is preceded by `TokenUsage`.
    #[tokio::test]
    async fn an_engine_that_cannot_instantiate_reports_the_reason() {
        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http("http://unused.invalid", "k", "m"))
                .with_policy(Policy::full_access())
                .with_cwd(&cwd)
                .with_event_sender(event_tx),
        );
        let session = loop_session("engine_init_failure", agent_state, submission_tx.clone());
        let imp = wrong_world_engine();
        let engine_task = tokio::spawn(EngineImpl::Wasm(imp).main_loop(session, submission_rx));

        submission_tx
            .send(Submission::new(
                "s_001",
                UserInputPayload::new("does this reach me?"),
            ))
            .unwrap();

        let (events, at) = events_until_error(&mut event_rx).await;
        assert!(
            events.iter().all(|event| event.id == "s_001"),
            "reported against the submission"
        );
        assert!(
            at > 0 && matches!(events[at - 1].msg, EventMsg::TokenUsage { .. }),
            "usage must precede the failure terminal, got {events:?}"
        );
        let EventMsg::Error {
            message, params, ..
        } = &events[at].msg
        else {
            unreachable!()
        };
        assert!(
            message.contains("error_code=engine.wasm.start"),
            "must contain the correct error code: {message}"
        );
        assert_eq!(
            params["module_name"],
            serde_json::json!("@test/wrong-world"),
            "must carry the module name"
        );
        let _ = tokio::time::timeout(Duration::from_secs(5), engine_task).await;
    }

    /// An engine that starts a turn on its first submission, which must have
    /// the id `sub-0`. The turn sends one model request.
    ///
    /// The tests replace `ANSWER_TO_PROMPT` with what the engine returns for
    /// that submission. It returns false for every later one.
    const ONE_TURN_ENGINE: &str = r#"
(component
  (import "sakanacode:engine/host@0.1.0" (instance $host
    (export "notify-turn-completed" (func (param "submission-id" string)))
    (export "spawn" (func
      (param "submission-id" string) (param "func-name" string) (param "params-json" string)))
    (export "call-llm" (func
      (param "submission-id" string) (param "message-json" string) (result string)))))

  (core module $libc
    (memory (export "memory") 1)
    (data (i32.const 60000) "sub-0")
    ;; The first 8 bytes receive the result of `call-llm`.
    (global $next (mut i32) (i32.const 8))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (global.get $next)
      (global.set $next (i32.add (global.get $next) (local.get 3)))))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $memory))
  (alias core export $libc "realloc" (core func $realloc))

  (core func $done (canon lower (func $host "notify-turn-completed") (memory $memory)))
  (core func $spawn (canon lower (func $host "spawn") (memory $memory)))
  (core func $call_llm
    (canon lower (func $host "call-llm") (memory $memory) (realloc $realloc)))

  ;; Every string passed to the host is empty, except for the submission id.
  (core module $main
    (import "host" "done" (func $done (param i32 i32)))
    (import "host" "spawn" (func $spawn (param i32 i32 i32 i32 i32 i32)))
    (import "host" "call-llm" (func $call_llm (param i32 i32 i32 i32 i32)))
    (global $called (mut i32) (i32.const 0))
    (func (export "handle-submission") (param i32 i32) (result i32)
      (if (global.get $called) (then (return (i32.const 0))))
      (global.set $called (i32.const 1))
      (call $spawn
        (i32.const 60000) (i32.const 5) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0))
      ANSWER_TO_PROMPT)
    (func (export "invoke-single-turn") (param i32 i32))
    (func (export "invoke-sub-task") (param i32 i32 i32 i32)
      (call $call_llm
        (i32.const 60000) (i32.const 5) (i32.const 0) (i32.const 0) (i32.const 0))
      (call $done (i32.const 60000) (i32.const 5))))
  (core instance $main (instantiate $main
    (with "host" (instance
      (export "done" (func $done))
      (export "spawn" (func $spawn))
      (export "call-llm" (func $call_llm))))))

  (func (export "handle-submission") (param "submission-json" string) (result bool)
    (canon lift (core func $main "handle-submission") (memory $memory) (realloc $realloc)))
  (func (export "invoke-single-turn") (param "submission-json" string)
    (canon lift (core func $main "invoke-single-turn") (memory $memory) (realloc $realloc)))
  (func (export "invoke-sub-task") (param "func-name" string) (param "params-json" string)
    (canon lift (core func $main "invoke-sub-task") (memory $memory) (realloc $realloc))))
"#;
    const ANSWER_STOP: &str = "(i32.const 0)";
    const ANSWER_CONTINUE: &str = "(i32.const 1)";

    /// The loop of a [`ONE_TURN_ENGINE`] whose turn waits for the model.
    struct WaitingTurn {
        submitter: Submitter,
        events: UnboundedReceiver<Event>,
        engine_task: tokio::task::JoinHandle<()>,
        /// Lets the model answer. The server blocks on it, so this field must
        /// be dropped before the server is.
        let_model_answer: std::sync::mpsc::Sender<()>,
        _server: MockServer,
        _cwd: tempfile::TempDir,
    }

    impl WaitingTurn {
        async fn start(answer_to_prompt: &str) -> Self {
            let (let_model_answer, answer_rx) = std::sync::mpsc::channel();
            let answer_rx = std::sync::Mutex::new(answer_rx);
            let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(move |_: &Request| {
                    let _ = request_tx.send(());
                    let _ = answer_rx.lock().unwrap().recv();
                    completion_response("ok")
                })
                .mount(&server)
                .await;

            let cwd = tempfile::tempdir().unwrap();
            let manifest_path = cwd.path().join("manifest.toml");
            std::fs::write(
                cwd.path().join("engine.wat"),
                ONE_TURN_ENGINE.replace("ANSWER_TO_PROMPT", answer_to_prompt),
            )
            .unwrap();
            std::fs::write(
                &manifest_path,
                "name = \"@test/one-turn\"\nkind = \"engine.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"./engine.wat\"\n",
            )
            .unwrap();
            let engine = EngineBuilder::wasm(&manifest_path).build().unwrap();

            let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
            let (event_tx, events) = tokio::sync::mpsc::unbounded_channel();
            let agent_state = Arc::new(
                AgentState::default_with_client(LlmClient::new_http(
                    server.uri(),
                    "test-key",
                    "test-model",
                ))
                .with_cwd(cwd.path())
                .with_event_sender(event_tx),
            );
            let submitter = Submitter::new(submission_tx);
            let session = Arc::new(
                Session::new("one_turn_engine", agent_state).with_submitter(submitter.clone()),
            );
            let engine_task = tokio::spawn(engine.main_loop(session, submission_rx));

            assert_eq!(submitter.user_input("please wait"), "sub-0");
            tokio::time::timeout(Duration::from_secs(30), request_rx.recv())
                .await
                .expect("the turn must reach the model");
            Self {
                submitter,
                events,
                engine_task,
                let_model_answer,
                _server: server,
                _cwd: cwd,
            }
        }

        /// Wait until the loop has ended, and return how the turn ended.
        async fn outcome(&mut self) -> Vec<EventMsg> {
            tokio::time::timeout(Duration::from_secs(30), &mut self.engine_task)
                .await
                .expect("the engine loop must end")
                .expect("engine should terminate normally");
            std::iter::from_fn(|| self.events.try_recv().ok())
                .filter(|event| event.id == "sub-0" && event.msg.ends_turn())
                .map(|event| event.msg)
                .collect()
        }
    }

    /// Nobody handles the second prompt, but the interrupt behind it counts.
    #[tokio::test]
    async fn an_interrupt_stops_the_turn_of_an_engine_that_has_stopped() {
        let mut turn = WaitingTurn::start(ANSWER_STOP).await;

        turn.submitter.user_input("and this?");
        turn.submitter.interrupt();

        assert_eq!(turn.outcome().await, [EventMsg::TurnAborted]);
    }

    #[tokio::test]
    async fn an_engine_that_stops_after_its_prompt_still_completes_the_turn() {
        let mut turn = WaitingTurn::start(ANSWER_STOP).await;

        turn.let_model_answer.send(()).unwrap();

        assert_eq!(turn.outcome().await, [EventMsg::TurnComplete]);
    }

    /// `End` lets the turn finish, and nothing sent after it counts. That
    /// holds for an engine that has stopped and for one that has not.
    #[tokio::test]
    async fn an_interrupt_after_end_does_not_stop_the_turn() {
        for answer_to_prompt in [ANSWER_STOP, ANSWER_CONTINUE] {
            let mut turn = WaitingTurn::start(answer_to_prompt).await;

            turn.submitter.submit(Op::End);
            turn.submitter.interrupt();
            // No event tells that the interrupt was ignored. The loop shares
            // this test's thread, so let it run before the model answers.
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
            turn.let_model_answer.send(()).unwrap();

            assert_eq!(
                turn.outcome().await,
                [EventMsg::TurnComplete],
                "the engine answered its prompt with {answer_to_prompt}"
            );
        }
    }

    #[tokio::test]
    async fn an_engine_that_stops_on_the_interrupt_stops_the_turn() {
        let mut turn = WaitingTurn::start(ANSWER_CONTINUE).await;

        turn.submitter.interrupt();
        turn.submitter.submit(Op::End);

        assert_eq!(turn.outcome().await, [EventMsg::TurnAborted]);
    }

    /// The single-turn entry point (what sub-agents run on) settles a failing
    /// engine the same way: `TurnStarted`, then `TokenUsage`, then `Error`.
    #[tokio::test]
    async fn a_failing_single_turn_is_metered_before_its_error() {
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http("http://unused.invalid", "k", "m"))
                .with_policy(Policy::full_access())
                .with_cwd(&cwd)
                .with_event_sender(event_tx),
        );
        let session = Arc::new(Session::new("engine_single_turn_failure", agent_state));
        let imp = wrong_world_engine();

        let result = EngineImpl::Wasm(imp)
            .run_single_turn(
                session,
                "s_single".to_owned(),
                "does this reach me?".to_owned(),
                &CancellationToken::new(),
            )
            .await;
        assert!(
            result.is_err(),
            "the failure is also returned to the caller"
        );

        let (events, at) = events_until_error(&mut event_rx).await;
        assert!(matches!(events[0].msg, EventMsg::TurnStarted));
        assert!(
            at > 0 && matches!(events[at - 1].msg, EventMsg::TokenUsage { .. }),
            "usage must precede the failure terminal, got {events:?}"
        );
    }

    #[tokio::test]
    async fn wasm_std_engine_forwards_an_attached_image_alongside_text() {
        let request = std_engine_single_request("text_and_image", |cwd, id| {
            input_with_image(cwd, id, "look at this")
        })
        .await;

        assert!(
            user_message_has_image(&request, Some("look at this"), PNG_URL),
            "the WASM engine must forward the attached image on the provider request",
        );
    }

    #[tokio::test]
    async fn wasm_std_engine_forwards_image_only_input() {
        let request =
            std_engine_single_request("image_only", |cwd, id| input_with_image(cwd, id, "")).await;

        assert!(
            user_message_has_image(&request, None, PNG_URL),
            "an image-only submission must still produce an input_image part",
        );
    }

    /// The std engine forwards the submitted text to the model as the user
    /// message.
    #[tokio::test]
    async fn test_wasm_std_engine_e2e() {
        let request = std_engine_single_request("e2e", |_, _| {
            UserInputPayload::new("this is a test message.")
        })
        .await;
        assert!(request_has_message(
            &request,
            "user",
            "this is a test message."
        ));
    }

    #[tokio::test]
    async fn wasm_std_engine_runs_single_turn_with_supplied_cancel_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response("too late").set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;

        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let manifest_path = std_engine_manifest();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                server.uri(),
                "test-key",
                "test-model",
            ))
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_event_sender(event_tx),
        );
        let session = Arc::new(Session::new(
            "wasm_std_engine_single_turn_cancel".to_owned(),
            agent_state,
        ));
        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            EngineImpl::Wasm(imp)
                .run_single_turn(
                    session,
                    "single-turn".to_owned(),
                    "please wait".to_owned(),
                    &task_cancel,
                )
                .await
        });

        while let Some(event) = event_rx.recv().await {
            if event.msg == EventMsg::TurnStarted {
                break;
            }
        }
        cancel.cancel();

        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("single turn should observe the supplied cancellation token")
            .expect("single-turn task should not panic")
            .expect("single-turn invocation should return normally");
        let mut aborted = false;
        while let Ok(event) = event_rx.try_recv() {
            aborted |= event.msg == EventMsg::TurnAborted;
        }
        assert!(aborted, "cancelled single turn should emit TurnAborted");
    }

    #[tokio::test]
    async fn wasm_std_engine_stops_when_cancelled_reply_requests_continuation() {
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let manifest_path = std_engine_manifest();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let continuation_reply = Reply::from_parts(
            Message::assistant("").with_tool_calls([ToolCall {
                id: "call_mpr_cancelled".to_owned(),
                kind: "function".to_owned(),
                function: FunctionCall {
                    name: "continue".to_owned(),
                    arguments: r#"{"reason":"continue"}"#.to_owned(),
                },
            }]),
            None,
        );
        let client = LlmClient::Mock(FlakyMockClient::new(
            0,
            LlmError::Other("unused initial mock error".to_owned()),
            Ok(continuation_reply),
        ));
        let agent_state = Arc::new(
            AgentState::default_with_client(client)
                .with_policy(Policy::full_access())
                .with_cwd(&cwd)
                .with_event_sender(event_tx),
        );
        let session = Arc::new(Session::new(
            "wasm_std_engine_cancelled_continuation".to_owned(),
            agent_state,
        ));
        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();

        tokio::time::timeout(
            Duration::from_secs(5),
            EngineImpl::Wasm(imp).run_single_turn(
                session,
                "single-turn".to_owned(),
                "please wait".to_owned(),
                &cancel,
            ),
        )
        .await
        .expect("cancelled continuation must not start another model call")
        .expect("single-turn invocation should return normally");
        let events = std::iter::from_fn(|| event_rx.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.msg == EventMsg::TurnAborted)
                .count(),
            1,
            "cancelled turn should emit exactly one TurnAborted"
        );
        assert!(
            events
                .iter()
                .all(|event| event.msg != EventMsg::TurnComplete),
            "cancelled turn must not complete normally"
        );
    }

    #[tokio::test]
    async fn wasm_std_engine_single_turn_records_final_message() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_message(request, "user", "single task"))
            .respond_with(completion_response("single answer"))
            .expect(1)
            .mount(&server)
            .await;

        let manifest_path = std_engine_manifest();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                server.uri(),
                "test-key",
                "test-model",
            ))
            .with_policy(Policy::full_access())
            .with_cwd(&cwd),
        );
        let session = Arc::new(Session::new(
            "wasm_std_engine_single_turn_result".to_owned(),
            agent_state,
        ));
        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();

        EngineImpl::Wasm(imp)
            .run_single_turn(
                Arc::clone(&session),
                "single-turn".to_owned(),
                "single task".to_owned(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(
            session.last_agent_message().as_deref(),
            Some("single answer")
        );
    }

    #[tokio::test]
    async fn wasm_std_engine_does_not_record_empty_user_input() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(completion_response("ok"))
            .up_to_n_times(1)
            .expect(1)
            .named("wasm engine accepts an empty initial input without recording it")
            .mount(&server)
            .await;

        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let manifest_path = std_engine_manifest();

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                server.uri(),
                "test-key",
                "test-model",
            ))
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_engine_builder(EngineBuilder::wasm(&manifest_path))
            .with_event_sender(event_tx),
        );

        let session = loop_session(
            "wasm_std_engine_empty_input_session",
            agent_state,
            submission_tx.clone(),
        );
        init_test_logger();

        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();
        let engine_session = Arc::clone(&session);
        let engine_task =
            tokio::spawn(EngineImpl::Wasm(imp).main_loop(engine_session, submission_rx));

        submission_tx
            .send(Submission::new("s_empty", UserInputPayload::new("")))
            .unwrap();

        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        while let Some(ev) = event_rx.recv().await {
            match ev.msg {
                EventMsg::TurnComplete => break,
                EventMsg::TurnAborted => panic!("turn should not be cancelled"),
                EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }

        let history = session.messages();
        assert!(history
            .iter()
            .filter(|message| message.role == "user")
            .filter_map(|message| message.content.as_deref())
            .next()
            .is_none());

        submission_tx
            .send(Submission::new("s_end", Op::End))
            .unwrap();

        engine_task.await.expect("engine should terminate normally");

        server.verify().await;
    }

    /// A compaction driven through the WASM module settles with `TokenUsage`
    /// immediately before its terminal, like every other task terminal.
    ///
    /// End to end over the real module: `Op::Compact` reaches the
    /// `spawn-builtin-compaction` host import, which must end the task through
    /// the shared `spawn_compaction` rather than emitting the terminal itself.
    #[tokio::test]
    async fn wasm_std_engine_compaction_settles_with_token_usage() {
        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let manifest_path = std_engine_manifest();

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                "http://localhost",
                "test-key",
                "test-model",
            ))
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_engine_builder(EngineBuilder::wasm(&manifest_path))
            .with_event_sender(event_tx),
        );

        let session = loop_session(
            "wasm_compaction_token_usage_session",
            agent_state,
            submission_tx.clone(),
        );
        init_test_logger();

        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();
        let engine_session = Arc::clone(&session);
        let engine_task =
            tokio::spawn(EngineImpl::Wasm(imp).main_loop(engine_session, submission_rx));

        submission_tx
            .send(Submission::new("s_compact", Op::Compact))
            .unwrap();

        let mut msgs = Vec::new();
        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        while let Some(ev) = event_rx.recv().await {
            match &ev.msg {
                EventMsg::Error { message, .. } => panic!("compaction failed: {message}"),
                EventMsg::TurnAborted => panic!("compaction should not be cancelled"),
                _ => {}
            }
            let done = matches!(ev.msg, EventMsg::TurnComplete);
            msgs.push(ev.msg);
            if done {
                break;
            }
        }
        assert!(
            matches!(msgs[msgs.len() - 2], EventMsg::TokenUsage { .. }),
            "terminal must be preceded by TokenUsage, got {msgs:?}"
        );

        submission_tx
            .send(Submission::new("s_end", Op::End))
            .unwrap();

        engine_task.await.expect("engine should terminate normally");
    }

    #[tokio::test]
    async fn wasm_std_engine_queues_compaction_while_a_turn_is_busy() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message(request, "user", "please wait")
                    && !request_has_message(request, "user", SUMMARIZATION_PROMPT)
            })
            .respond_with(completion_response("first").set_delay(Duration::from_millis(150)))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_message(request, "user", SUMMARIZATION_PROMPT))
            .respond_with(completion_response("summary"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;

        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let manifest_path = std_engine_manifest();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                server.uri(),
                "test-key",
                "test-model",
            ))
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_engine_builder(EngineBuilder::wasm(&manifest_path))
            .with_event_sender(event_tx),
        );
        let session = loop_session(
            "wasm_queued_compaction_session",
            agent_state,
            submission_tx.clone(),
        );
        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();
        let engine_task = tokio::spawn(EngineImpl::Wasm(imp).main_loop(session, submission_rx));

        submission_tx
            .send(Submission::new(
                "s_turn",
                UserInputPayload::new("please wait"),
            ))
            .unwrap();
        wait_until_turn_start(&mut event_rx).await;
        submission_tx
            .send(Submission::new("s_compact", Op::Compact))
            .unwrap();

        let mut turn_completed = false;
        let mut compact_started = false;
        let mut compacted = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = event_rx.recv().await.unwrap();
                if event.id == "s_turn" && event.msg == EventMsg::TurnComplete {
                    turn_completed = true;
                }
                if event.id == "s_compact" && event.msg == EventMsg::TurnStarted {
                    assert!(
                        turn_completed,
                        "queued compaction started before the active turn completed"
                    );
                    compact_started = true;
                }
                if event.id == "s_compact" && matches!(event.msg, EventMsg::Compacted { .. }) {
                    compacted = true;
                }
                if event.id == "s_compact" {
                    assert!(
                        !matches!(event.msg, EventMsg::Error { .. }),
                        "queued compaction was rejected as busy"
                    );
                }
                if event.id == "s_compact" && event.msg == EventMsg::TurnComplete {
                    break;
                }
            }
        })
        .await
        .expect("queued compaction should complete");
        assert!(compact_started);
        assert!(compacted);

        submission_tx
            .send(Submission::new("s_end", Op::End))
            .unwrap();
        engine_task.await.expect("engine should terminate normally");
        server.verify().await;
    }

    #[tokio::test]
    async fn wasm_std_engine_interrupt_aborts_active_turn() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_message(request, "user", "please wait"))
            .respond_with(completion_response("late").set_delay(Duration::from_millis(200)))
            .up_to_n_times(1)
            .named("delayed wasm engine LLM call")
            .mount(&server)
            .await;

        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let manifest_path = std_engine_manifest();

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                server.uri(),
                "test-key",
                "test-model",
            ))
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_engine_builder(EngineBuilder::wasm(&manifest_path))
            .with_event_sender(event_tx),
        );

        let session = loop_session(
            "wasm_std_engine_interrupt_session",
            agent_state,
            submission_tx.clone(),
        );
        init_test_logger();

        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();
        let engine_task = tokio::spawn(EngineImpl::Wasm(imp).main_loop(session, submission_rx));

        submission_tx
            .send(Submission::new(
                "s_001",
                UserInputPayload::new("please wait"),
            ))
            .unwrap();

        while let Some(ev) = event_rx.recv().await {
            if ev.msg == EventMsg::TurnStarted {
                break;
            }
        }

        submission_tx
            .send(Submission::new("s_interrupt", Op::Interrupt))
            .unwrap();

        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        while let Some(ev) = event_rx.recv().await {
            match ev.msg {
                EventMsg::TurnAborted => break,
                EventMsg::TurnComplete => panic!("interrupted turn should not complete"),
                EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }

        submission_tx
            .send(Submission::new("s_end", Op::End))
            .unwrap();

        engine_task.await.expect("engine should terminate normally");

        server.verify().await;
    }

    async fn wait_until_turn_start(event_rx: &mut UnboundedReceiver<Event>) {
        while let Some(ev) = event_rx.recv().await {
            if ev.msg == EventMsg::TurnStarted {
                break;
            }
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines, reason = "end-to-end steering lifecycle setup")]
    async fn wasm_std_engine_promoted_steering_input_is_injected() {
        init_test_logger();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message(request, "user", "initial")
                    && !request_has_message(request, "user", "steer now")
            })
            .respond_with(completion_response("first").set_delay(Duration::from_millis(240)))
            .up_to_n_times(1)
            .expect(1)
            .named("first wasm request before steering")
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| user_message_has_image(request, Some("steer now"), PNG_URL))
            .respond_with(completion_response("second"))
            .up_to_n_times(1)
            .expect(1)
            .named("second wasm request with steering")
            .mount(&server)
            .await;

        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let manifest_path = std_engine_manifest();
        let cwd = tempfile::tempdir().unwrap();

        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                server.uri(),
                "test-key",
                "test-model",
            ))
            .with_cwd(cwd.path())
            .with_engine_builder(EngineBuilder::wasm(&manifest_path))
            .with_event_sender(event_tx),
        );

        let session = loop_session("steering_session", agent_state, submission_tx.clone());

        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();
        let engine_session = Arc::clone(&session);
        let engine_task =
            tokio::spawn(EngineImpl::Wasm(imp).main_loop(engine_session, submission_rx));

        submission_tx
            .send(Submission::new("s_001", UserInputPayload::new("initial")))
            .unwrap();

        wait_until_turn_start(&mut event_rx).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        submission_tx
            .send(Submission::new(
                "s_queue",
                input_with_image(cwd.path(), "steering_session", "steer now")
                    .with_client_message_id("queue-1"),
            ))
            .unwrap();
        submission_tx
            .send(Submission::new(
                "s_steer",
                Op::StartSteering {
                    client_message_id: "queue-1".to_owned(),
                },
            ))
            .unwrap();

        let mut queue_states = Vec::new();

        #[allow(clippy::wildcard_enum_match_arm, reason = "for test readability")]
        while let Some(ev) = event_rx.recv().await {
            match ev.msg {
                EventMsg::QueueMessageState {
                    client_message_id,
                    state,
                } => {
                    queue_states.push((client_message_id, state));
                }
                EventMsg::TurnComplete => break,
                EventMsg::TurnAborted => panic!("turn should not be cancelled"),
                EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }

        assert_eq!(
            queue_states,
            vec![
                ("queue-1".to_owned(), QueueMessageState::Queued),
                ("queue-1".to_owned(), QueueMessageState::Steering),
                ("queue-1".to_owned(), QueueMessageState::Steered),
            ]
        );

        let history = session.messages();
        let user_messages: Vec<_> = history
            .iter()
            .filter(|message| message.role == "user")
            .filter_map(|message| message.content.as_deref())
            .collect();
        assert_eq!(user_messages, vec!["initial", "steer now"]);
        let steered = history
            .iter()
            .find(|message| message.content.as_deref() == Some("steer now"))
            .expect("the steering message should be in history");
        assert_eq!(
            steered.attachments.len(),
            1,
            "steering must carry the user's attachment",
        );

        submission_tx
            .send(Submission::new("s_end", Op::End))
            .unwrap();

        engine_task.await.expect("engine should terminate normally");

        server.verify().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines, reason = "end-to-end queue lifecycle setup")]
    async fn wasm_std_engine_preserves_image_on_queued_auto_submit() {
        init_test_logger();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_message(request, "user", "initial"))
            .respond_with(completion_response("first").set_delay(Duration::from_millis(120)))
            .up_to_n_times(1)
            .expect(1)
            .named("first request before the queued image")
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| user_message_has_image(request, Some("queued image"), PNG_URL))
            .respond_with(completion_response("second"))
            .up_to_n_times(1)
            .expect(1)
            .named("second request carries the queued image")
            .mount(&server)
            .await;

        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let manifest_path = std_engine_manifest();
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                server.uri(),
                "test-key",
                "test-model",
            ))
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_engine_builder(EngineBuilder::wasm(&manifest_path))
            .with_event_sender(event_tx),
        );
        let session = loop_session(
            "wasm_queued_image_session",
            agent_state,
            submission_tx.clone(),
        );
        let manifest = WasmEngineManifest::load_toml(&manifest_path).unwrap();
        let imp = WasmEngineImpl::load(manifest).unwrap();
        let engine_task =
            tokio::spawn(EngineImpl::Wasm(imp).main_loop(Arc::clone(&session), submission_rx));

        submission_tx
            .send(Submission::new(
                "s_initial",
                UserInputPayload::new("initial"),
            ))
            .unwrap();
        wait_until_turn_start(&mut event_rx).await;
        // Queued while the first turn runs; it auto-submits once that completes.
        submission_tx
            .send(Submission::new(
                "s_queued",
                input_with_image(&cwd, "wasm_queued_image_session", "queued image")
                    .with_client_message_id("queue-1"),
            ))
            .unwrap();

        let mut completed = 0;
        #[allow(clippy::wildcard_enum_match_arm, reason = "test event drain")]
        {
            tokio::time::timeout(Duration::from_secs(3), async {
                while let Some(event) = event_rx.recv().await {
                    match event.msg {
                        EventMsg::TurnComplete => {
                            completed += 1;
                            if completed == 2 {
                                break;
                            }
                        }
                        EventMsg::TurnAborted => panic!("turn should not be cancelled"),
                        EventMsg::Error { message, .. } => panic!("turn failed: {message}"),
                        _ => {}
                    }
                }
            })
            .await
            .expect("both turns should complete");
        }

        let queued = session
            .messages()
            .into_iter()
            .find(|message| message.content.as_deref() == Some("queued image"))
            .expect("the queued message should be in history");
        assert_eq!(
            queued.attachments.len(),
            1,
            "an auto-submitted queued message must keep its attachment",
        );

        submission_tx
            .send(Submission::new("s_end", Op::End))
            .unwrap();
        engine_task.await.expect("engine should terminate normally");
        server.verify().await;
    }
}
