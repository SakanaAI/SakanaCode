//! Runtime Wasm middleware support: external modules are loaded, invoked, and
//! allowed to modify runtime behavior in a controlled way.
//!
//! A module receives a `MiddlewareEventEnvelope` (JSON) at a runtime hook
//! point and returns a `MiddlewareModuleResponse` of safe `MiddlewareAction`s.
//! Modules describe host actions and, when explicitly enabled in their
//! manifest, may also use WASI capabilities such as outgoing HTTP.
//!
//! Compiled implementations live in one process-wide registry. Each project
//! supplies only an activation map; invocation state remains session-local.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

mod actions;
mod apply;
pub mod audit;
mod errors;
mod registry;
pub(crate) mod runtime;
mod types;
pub(crate) mod wasm;

pub use actions::MiddlewareAction;
pub(crate) use apply::SessionTitleProposal;
use audit::MiddlewarePointAudit;
pub use errors::{ModuleLoadError, ModuleLoadReport};
pub use registry::init_embedded_middlewares;
pub(crate) use runtime::MiddlewareHost;
pub use runtime::MiddlewareTurnContext;
pub(crate) use runtime::SessionContinuation;
pub use runtime::{
    check_one_module, middleware_configuration_schema, middleware_parameters,
    register_builtin_middleware, register_middleware, registered_middlewares,
    reload_middleware_parameters, reload_user_middlewares, user_middleware_reports, MiddlewareInfo,
};
pub use types::ExtCmd;
pub use types::MiddlewareEventPayload;
pub use types::NoticeLevel;
pub(crate) use types::{TokenUsageSummary, ToolDefinitionSummary, ToolResultEdit};
pub(crate) use wasm::Embedded;
pub use wasm::MIDDLEWARE_MODULE_KIND;

use crate::wasm_runtime::WasmManifest;

pub const POINT_MODEL_BEFORE_CALL: &str = "model.before_call";
pub const POINT_MODEL_AFTER_RESPONSE: &str = "model.after_response";
pub const POINT_TOOL_BEFORE_EXECUTE: &str = "tool.before_execute";
pub const POINT_TOOL_AFTER_EXECUTE: &str = "tool.after_execute";
pub const POINT_TURN_START: &str = "turn.start";
pub const POINT_TURN_END: &str = "turn.end";
pub const POINT_TURN_CANCEL: &str = "turn.cancel";

/// Runtime hook points the host invokes.
const STANDARD_MIDDLEWARE_HOOKS: &[&str] = &[
    POINT_TURN_START,
    POINT_TURN_END,
    POINT_TURN_CANCEL,
    POINT_MODEL_BEFORE_CALL,
    POINT_MODEL_AFTER_RESPONSE,
    POINT_TOOL_BEFORE_EXECUTE,
    POINT_TOOL_AFTER_EXECUTE,
];

pub fn is_standard_middleware_hook(hook: &str) -> bool {
    STANDARD_MIDDLEWARE_HOOKS.contains(&hook)
}

/// Action names a manifest may permit.
const KNOWN_MIDDLEWARE_ACTIONS: &[&str] = &[
    "model.system.append",
    "model.system.replace",
    "model.user.inject",
    "model.request.rewrite",
    "model.tool.inject",
    "model.response.rewrite",
    "model.short_circuit",
    "tool.input.rewrite",
    "tool.short_circuit",
    "tool.result.rewrite",
    "tool.media.redact",
    "tool.decision",
    "session.continue",
    "session.title.set",
];

pub fn is_known_middleware_action(action: &str) -> bool {
    KNOWN_MIDDLEWARE_ACTIONS.contains(&action)
}

/// Host-owned persistent state: one JSON value per exact module id.
pub type MiddlewareState = std::collections::BTreeMap<String, serde_json::Value>;

/// Immutable UI-configuration schema for one registered middleware.
pub struct MiddlewareConfigurationSchema {
    pub defaults: serde_json::Value,
    pub plugin_readonly_parameters: std::collections::BTreeSet<String>,
}

/// Trait for hard-coded middleware implementation.
///
/// This needs to keep dyn-compatibility for allowing dynamic extension from
/// the client crates (tauri/ cli).
pub trait Middleware: Send + Sync {
    fn id(&self) -> &str;
    fn handles(&self, point: &str) -> bool;
    fn priority(&self) -> i64;
    fn description(&self) -> &str;

    /// Source file of the middleware.
    fn source(&self) -> Option<&str> {
        None
    }

    /// Effective parameters of one currently registered middleware component.
    fn middleware_parameters(&self) -> Option<serde_json::Value> {
        None
    }

    /// Configuration schema of the middleware.
    fn middleware_configuration_schema(&self) -> Option<MiddlewareConfigurationSchema> {
        None
    }

    /// invoke middleware for the hook point.
    fn invoke_one(
        &self,
        point: &str,
        context: &MiddlewareTurnContext<'_>,
        payload: MiddlewareEventPayload,
        state: &mut MiddlewareState,
        audit: &mut MiddlewarePointAudit,
    ) -> Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>>;
}

/// Implementation of a middleware.
#[allow(
    clippy::large_enum_variant,
    reason = "Only a few `Builtin` can appear here."
)]
#[derive(Clone)]
enum MiddlewareImpl {
    Wasm(wasm::Impl),
    Builtin(Arc<dyn Middleware>),
}

impl From<wasm::Impl> for MiddlewareImpl {
    fn from(x: wasm::Impl) -> Self {
        Self::Wasm(x)
    }
}

impl<M> From<M> for MiddlewareImpl
where
    M: Middleware + 'static,
{
    fn from(x: M) -> Self {
        Self::Builtin(Arc::new(x))
    }
}

impl MiddlewareImpl {
    fn id(&self) -> &str {
        match self {
            Self::Wasm(imp) => imp.id(),
            Self::Builtin(imp) => imp.id(),
        }
    }

    fn handles(&self, point: &str) -> bool {
        match self {
            Self::Wasm(imp) => imp.manifest().handles(point),
            Self::Builtin(imp) => imp.handles(point),
        }
    }

    fn priority(&self) -> i64 {
        match self {
            Self::Wasm(imp) => imp.manifest().priority,
            Self::Builtin(imp) => imp.priority(),
        }
    }

    /// Whether this handler is permitted an action that changes a tool's
    /// result. A hard-coded middleware declares no permissions, so it is.
    fn may_change_tool_result(&self) -> bool {
        match self {
            Self::Wasm(imp) => ["tool.result.rewrite", "tool.media.redact"]
                .iter()
                .any(|action| imp.manifest().permits(action)),
            Self::Builtin(_) => true,
        }
    }

    fn description(&self) -> &str {
        match self {
            Self::Wasm(imp) => imp.manifest().description(),
            Self::Builtin(imp) => imp.description(),
        }
    }

    fn source(&self) -> Option<&str> {
        match self {
            Self::Wasm(imp) => Some(imp.manifest().source()),
            Self::Builtin(imp) => imp.source(),
        }
    }

    /// Effective parameters of one currently registered middleware component.
    fn middleware_parameters(&self) -> Option<serde_json::Value> {
        match self {
            Self::Wasm(imp) => imp.parameters_json_value(),
            Self::Builtin(imp) => imp.middleware_parameters(),
        }
    }

    /// Effective parameters of one currently registered middleware component.
    fn middleware_configuration_schema(&self) -> Option<MiddlewareConfigurationSchema> {
        match self {
            Self::Wasm(imp) => imp.manifest().middleware_configuration_schema(),
            Self::Builtin(imp) => imp.middleware_configuration_schema(),
        }
    }

    async fn invoke_one(
        &self,
        point: &str,
        context: &MiddlewareTurnContext<'_>,
        payload: MiddlewareEventPayload,
        state: &mut MiddlewareState,
        audit: &mut MiddlewarePointAudit,
    ) -> Vec<MiddlewareAction> {
        match self {
            Self::Wasm(imp) => imp.invoke_one(point, context, payload, state, audit).await,
            Self::Builtin(imp) => imp.invoke_one(point, context, payload, state, audit).await,
        }
    }

    /// List the slash commands this middleware offers for `context`.
    ///
    /// Only Wasm modules can offer commands for now; no hard-coded
    /// middleware needs one yet.
    async fn slash_commands(
        &self,
        client: &crate::client::LlmClient,
        roots: &[std::path::PathBuf],
        context: &types::MiddlewareContext,
    ) -> Vec<ExtCmd> {
        match self {
            Self::Wasm(imp) => imp.slash_commands(client, roots, context).await,
            Self::Builtin(_) => Vec::new(),
        }
    }
}

impl std::fmt::Debug for MiddlewareImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MiddlewareImpl")
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}
