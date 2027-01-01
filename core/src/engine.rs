//! Engine module that drives the main agentic loop.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::anyhow;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

use crate::error::Coded;
use crate::middleware::ModuleLoadReport;
use crate::protocol::{Op, Submission, UserInputPayload};
use crate::session::Session;
use crate::wasm_runtime::{best_effort_name, WasmManifest};

pub(crate) mod builtin;
pub(crate) mod common_tasks;
pub(crate) mod wasm_engine;

pub use wasm_engine::{check_engine_module, ENGINE_MODULE_KIND};

/// Builder of engines.
#[derive(Clone)]
pub struct EngineBuilder {
    kind: EngineKind,
}

#[derive(Clone)]
enum EngineKind {
    Builtin,
    /// A manifest path, read and compiled at every [`EngineBuilder::build`].
    Wasm(PathBuf),
    /// Already validated and compiled: `build` hands back this artifact.
    Checked {
        manifest: PathBuf,
        imp: Arc<wasm_engine::WasmEngineImpl>,
    },
}

// `wasmtime::component::Component` is not `Debug`, so the compiled variant
// prints its manifest path instead of its bytes.
impl std::fmt::Debug for EngineBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            EngineKind::Builtin => f.write_str("EngineBuilder::builtin"),
            EngineKind::Wasm(manifest) => {
                write!(f, "EngineBuilder::wasm({})", manifest.display())
            }
            EngineKind::Checked { manifest, .. } => {
                write!(f, "EngineBuilder::checked_wasm({})", manifest.display())
            }
        }
    }
}

impl EngineBuilder {
    pub const fn builtin() -> Self {
        Self {
            kind: EngineKind::Builtin,
        }
    }

    /// Name a wasm engine module to load at `build` time, from whatever is on
    /// disk then. Prefer [`Self::checked_wasm`].
    pub fn wasm(manifest: &Path) -> Self {
        Self {
            kind: EngineKind::Wasm(manifest.to_owned()),
        }
    }

    /// Validate and compile the module now, keeping the artifact so `build`
    /// returns exactly these bytes however long after the check it runs.
    ///
    /// # Errors
    /// The [`ModuleLoadReport`] a
    /// [`check_engine_module`](wasm_engine::check_engine_module) would give.
    pub fn checked_wasm(manifest: &Path) -> Result<Self, ModuleLoadReport> {
        match wasm_engine::load_checked_engine(manifest) {
            Ok(imp) => Ok(Self {
                kind: EngineKind::Checked {
                    manifest: manifest.to_owned(),
                    imp,
                },
            }),
            Err(error) => Err(ModuleLoadReport {
                manifest_path: manifest.to_owned(),
                module_id: best_effort_name(manifest),
                error: Some(error),
            }),
        }
    }

    pub fn build(&self) -> anyhow::Result<EngineImpl> {
        match &self.kind {
            EngineKind::Builtin => Ok(EngineImpl::Builtin),
            EngineKind::Wasm(manifest_path) => {
                let imp =
                    wasm_engine::load_checked_engine(manifest_path).map_err(|e| anyhow!("{e}"))?;
                Ok(EngineImpl::Wasm(imp))
            }
            EngineKind::Checked { imp, .. } => Ok(EngineImpl::Wasm(Arc::clone(imp))),
        }
    }
}

pub enum EngineImpl {
    Builtin,
    Wasm(Arc<wasm_engine::WasmEngineImpl>),
}

impl EngineImpl {
    pub async fn main_loop(self, session: Arc<Session>, mut rx_sub: UnboundedReceiver<Submission>) {
        let mut stopped_before_end = false;
        match self {
            Self::Builtin => {
                while let Some(submission) = rx_sub.recv().await {
                    let Some(submission) = session.intake(submission) else {
                        continue;
                    };
                    if builtin::handle_submission(Arc::clone(&session), submission).is_break() {
                        break;
                    }
                }
            }
            Self::Wasm(imp) => {
                // Instantiated on the first submission: a component can trap
                // while initializing, and reporting that needs an id to
                // attach the error to.
                let mut handler = None;
                while let Some(submission) = rx_sub.recv().await {
                    let Some(submission) = session.intake(submission) else {
                        continue;
                    };
                    let submission_id = submission.id.clone();
                    let is_end = matches!(submission.op, Op::End);
                    if handler.is_none() {
                        if is_end {
                            break;
                        }
                        match imp.submission_handler(Arc::clone(&session)).await {
                            Ok(started) => handler = Some(started),
                            Err(error) => {
                                session.emit_turn_failed(
                                    &submission_id,
                                    &Coded::new(error, "engine.wasm.start")
                                        .with_param("module_name", imp.manifest().name()),
                                );
                                break;
                            }
                        }
                    }
                    let handler = handler.as_mut().expect("instantiated just above");
                    match handler.handle_submission(&submission).await {
                        Ok(control) if control.is_break() => {
                            // The module may have stopped without acting on
                            // this interrupt, and `Conversation::shutdown()`
                            // sends only one.
                            if matches!(submission.op, Op::Interrupt) {
                                session.interrupt_turn();
                            }
                            stopped_before_end = !is_end;
                            break;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            session.emit_turn_failed(
                                &submission_id,
                                &Coded::new(error, "engine.wasm.handle_submission"),
                            );
                            break;
                        }
                    }
                    // `End` stops the loop whatever the module answered.
                    if is_end {
                        break;
                    }
                }
            }
        }
        // However the loop ended, an accepted continuation can no longer
        // start; close the slot so a still-running turn task cannot fill it.
        session.close_continuation_slot();
        // Nothing the loop started outlives it.
        let wait = session.wait_task();
        tokio::pin!(wait);
        if stopped_before_end {
            // A turn may still run, and the module no longer reads interrupts,
            // so the host does. It does not cancel the turn at once, because a
            // module may handle one prompt and stop.
            let interrupt = async {
                while let Some(submission) = rx_sub.recv().await {
                    if matches!(submission.op, Op::Interrupt) {
                        session.interrupt_turn();
                        break;
                    }
                    if matches!(submission.op, Op::End) {
                        break;
                    }
                }
            };
            tokio::select! {
                () = &mut wait => return,
                () = interrupt => {}
            }
        }
        wait.await;
    }

    /// Run one turn outside the submission loop.
    ///
    /// Emit `TurnStarted` for `id` and let the engine emit the terminal event.
    /// Report a failed WASM invocation as an `Error` event before returning.
    pub async fn run_single_turn(
        self,
        session: Arc<Session>,
        id: String,
        text: String,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        session.emit(&id, crate::protocol::EventMsg::TurnStarted);
        let result = match self {
            Self::Builtin => {
                builtin::run_turn(&session, &id, &UserInputPayload::new(&text), cancel).await;
                Ok(())
            }
            Self::Wasm(imp) => {
                let result = imp
                    .run_single_turn(Arc::clone(&session), id.clone(), text, cancel)
                    .await;
                if let Err(error) = &result {
                    session
                        .emit_turn_failed(&id, &Coded::new(error, "engine.wasm.run_single_turn"));
                }
                result
            }
        };
        // No sub-task outlives its turn, however the turn ended.
        session.agent_state().abort_sub_tasks();
        result
    }
}
