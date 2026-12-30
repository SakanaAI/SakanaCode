//! One ACP session: a task that owns the conversation and runs its prompts
//! one at a time.

use std::path::PathBuf;
use std::sync::Arc;

use sakanacode_core::protocol::EventMsg;
use sakanacode_core::session::client::Conversation;
use sakanacode_core::session::client::Submitter;
use sakanacode_core::session::OpenSessionError;
use serde_json::json;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;

use super::rpc::RpcError;
use super::turn::End;
use super::turn::Turn;
use super::Options;
use super::Outbox;
use crate::module::MiddlewareHealth;
use crate::spawn::ClientSettings;

/// What the connection asks of a session.
#[derive(Clone, Debug)]
pub(super) enum Command {
    /// Run a prompt and answer the request `id` when its turn ends.
    Prompt { id: Value, text: String },
    /// Stop the prompt that is running.
    Cancel,
}

/// A session's identity and what its conversation is opened with.
#[derive(Clone, Debug)]
pub(super) struct Session {
    pub(super) id: String,
    pub(super) cwd: PathBuf,
    /// Whether the session was saved by an earlier run.
    pub(super) resumed: bool,
    pub(super) client: ClientSettings,
    pub(super) options: Arc<Options>,
    pub(super) out: Outbox,
}

impl Session {
    /// Serve `commands` until the connection drops them, then close the
    /// conversation.
    pub(super) async fn serve(self, mut commands: UnboundedReceiver<Command>) {
        // Opened by the first prompt: a session nobody prompts leaves no
        // transcript behind.
        let mut conversation: Option<Conversation> = None;
        while let Some(command) = commands.recv().await {
            // Nothing is running between prompts, so there is nothing to stop.
            let Command::Prompt { id, text } = command else {
                continue;
            };
            let opened = match conversation.as_mut() {
                Some(conversation) => conversation,
                None => match self.open() {
                    Ok(opened) => conversation.insert(opened),
                    Err(error) => {
                        self.out.respond(&id, Err(error));
                        continue;
                    }
                },
            };
            let Some(result) = self.run_turn(opened, text, &mut commands).await else {
                break;
            };
            self.out.respond(&id, result);
        }
        if let Some(mut conversation) = conversation {
            conversation.shutdown().await;
        }
    }

    /// Open the session's conversation.
    fn open(&self) -> Result<Conversation, RpcError> {
        // A module that fails to load would change what the agent does with
        // no surface here to say so.
        match crate::module::middleware_health(&self.cwd) {
            MiddlewareHealth::Ok => {}
            MiddlewareHealth::ConfigError(error) => {
                return Err(RpcError::internal(format!(
                    "cannot read middleware config: {error}"
                )));
            }
            MiddlewareHealth::Broken(modules) => {
                return Err(RpcError::internal(format!(
                    "user middleware failed to load: {}",
                    modules.join("; ")
                )));
            }
        }
        // The transcript can change between the resume and the first
        // prompt. Opening one that is gone or damaged would start a new
        // session under its id, with none of the conversation the client
        // resumed.
        if self.resumed {
            super::check_saved(&self.cwd, &self.id)?;
        }
        let options = &self.options;
        let engine = crate::spawn::resolve_engine(options.engine.as_deref(), &self.cwd)
            .map_err(|error| RpcError::internal(format!("{error:#}")))?;
        let client = self
            .client
            .client()
            .map_err(|error| RpcError::auth_required(format!("{error:#}")))?
            .with_metadata([("client", "Sakana Code (ACP)")])
            .with_client_name(&format!("sakana-code-cli-acp/{}", crate::update::VERSION))
            .with_retry();
        crate::spawn::open(
            client,
            &self.cwd,
            options.mode,
            options.allow_network,
            engine.builder,
            &self.id,
            Arc::clone(&options.store),
        )
        .map_err(|error| match error {
            OpenSessionError::TrustRequired { .. } => RpcError::internal(format!(
                "repository prompts in {} are not trusted; run `sakana` in that directory to \
                 review them",
                self.cwd.display()
            )),
            error @ OpenSessionError::SessionInUse { .. } => RpcError::internal(error.to_string()),
        })
    }

    /// Run one prompt to the end of its turn, sending its updates.
    ///
    /// # Returns
    /// The answer to the prompt request, or `None` when the connection is
    /// gone and nobody is left to answer.
    async fn run_turn(
        &self,
        conversation: &mut Conversation,
        text: String,
        commands: &mut UnboundedReceiver<Command>,
    ) -> Option<Result<Value, RpcError>> {
        let submitter: Submitter = conversation.submitter();
        let mut turn = Turn::new(submitter.user_input(text));
        let mut cancelled = false;
        loop {
            tokio::select! {
                event = conversation.next_event() => {
                    let Some(event) = event else {
                        return Some(Err(RpcError::internal("the session ended mid-turn")));
                    };
                    // A cancel that arrives before the turn starts stops
                    // nothing, so the turn is stopped as it starts.
                    if cancelled && matches!(event.msg, EventMsg::TurnStarted) {
                        submitter.interrupt();
                    }
                    let (updates, end) = turn.on_event(event);
                    for update in updates {
                        self.out.notify(
                            "session/update",
                            &json!({"sessionId": self.id, "update": update}),
                        );
                    }
                    match end {
                        None => {}
                        Some(End::Complete) => return Some(Ok(stop("end_turn"))),
                        Some(End::Aborted) => return Some(Ok(stop("cancelled"))),
                        // Stopping a request mid-flight can surface as its
                        // failure; the client asked for the stop, so that is
                        // what it is told.
                        Some(End::Failed(_)) if cancelled => return Some(Ok(stop("cancelled"))),
                        Some(End::Failed(message)) => return Some(Err(RpcError::internal(message))),
                    }
                }
                command = commands.recv() => match command {
                    Some(Command::Cancel) => {
                        cancelled = true;
                        submitter.interrupt();
                    }
                    Some(Command::Prompt { id, .. }) => self.out.respond(
                        &id,
                        Err(RpcError::invalid_request(
                            "a prompt is already running in this session",
                        )),
                    ),
                    None => return None,
                },
            }
        }
    }
}

/// The result of a prompt request.
fn stop(reason: &str) -> Value {
    json!({"stopReason": reason})
}
