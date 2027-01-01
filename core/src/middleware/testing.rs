//! Test helpers shared by the tests of the code that runs hooks.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use super::audit::MiddlewarePointAudit;
use super::{
    register_builtin_middleware, Middleware, MiddlewareAction, MiddlewareEventPayload,
    MiddlewareState, MiddlewareTurnContext,
};

/// Keeps the token that each hook of one session gets.
#[derive(Clone, Debug)]
pub struct HookTokenProbe {
    session_id: &'static str,
    hooks: Arc<Mutex<Vec<HookToken>>>,
}

/// The token that the hook at `point` got.
#[derive(Clone, Debug)]
struct HookToken {
    point: String,
    token: CancellationToken,
    /// Whether the token was already cancelled when the hook ran.
    was_cancelled: bool,
}

impl HookTokenProbe {
    /// Register a probe for the session `session_id`.
    ///
    /// The registry is process-wide, so each test needs a session id of its
    /// own. The probe ignores the hooks of every other session.
    pub fn register(session_id: &'static str) -> Self {
        let probe = Self {
            session_id,
            hooks: Arc::default(),
        };
        register_builtin_middleware(probe.clone()).unwrap();
        probe
    }

    /// Assert that hooks ran at `points`, in this order, and that each of them
    /// got `turn`, the token of its turn, before anything cancelled it.
    ///
    /// Cancels `turn` to tell it from other tokens.
    #[track_caller]
    pub fn assert_hooks_got(&self, turn: &CancellationToken, points: &[&str]) {
        turn.cancel();
        let hooks = self.hooks.lock().unwrap().clone();
        let got: Vec<_> = hooks
            .iter()
            .map(|hook| {
                (
                    hook.point.as_str(),
                    hook.was_cancelled,
                    hook.token.is_cancelled(),
                )
            })
            .collect();
        let expected: Vec<_> = points.iter().map(|point| (*point, false, true)).collect();
        assert_eq!(
            got, expected,
            "(point, cancelled when the hook ran, cancelled with the turn)"
        );
    }
}

impl Middleware for HookTokenProbe {
    fn id(&self) -> &str {
        self.session_id
    }
    fn handles(&self, _point: &str) -> bool {
        true
    }
    fn priority(&self) -> i64 {
        0
    }
    fn description(&self) -> &str {
        "keeps the token of each hook of one session"
    }
    fn invoke_one(
        &self,
        point: &str,
        context: &MiddlewareTurnContext<'_>,
        _payload: MiddlewareEventPayload,
        _state: &mut MiddlewareState,
        _audit: &mut MiddlewarePointAudit,
    ) -> Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
        if context.session_id == self.session_id {
            self.hooks.lock().unwrap().push(HookToken {
                point: point.to_owned(),
                token: context.cancel.clone(),
                was_cancelled: context.cancel.is_cancelled(),
            });
        }
        Box::pin(async { Vec::new() })
    }
}
