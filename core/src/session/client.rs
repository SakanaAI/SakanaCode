//! Frontend interface for `sakanacode-core`.
//!
//! The module exposes [`Conversation`] that is a front-end interface of
//! Sakana Code's chat sessions.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::agent::AgentState;
use crate::middleware::ExtCmd;
use crate::protocol::{Attachment, Event, Op, Submission, UserInputPayload};
use crate::session::trusted_repos;
use crate::session::OpenSessionError;
use crate::session::Session;
use crate::transcript;

/// Optional metadata for a user input submission.
#[derive(Debug, Clone, Default)]
pub struct UserInputOptions {
    /// The files behind the message, for the transcript.
    pub attachments: Vec<Attachment>,
    /// Caller-owned message id used to correlate queued/steering state changes.
    pub client_message_id: String,
    /// Try steering into the active turn; queue if its mailbox has closed.
    /// Has no effect when idle (older queued input still takes priority).
    pub try_steering: bool,
    /// Is special command
    pub is_cmd: bool,
}

/// Submit side of a conversation. Clone it to submit from multiple tasks.
#[derive(Clone)]
pub struct Submitter {
    tx: UnboundedSender<Submission>,
    next_id: Arc<AtomicU64>,
}

impl Submitter {
    pub(crate) fn new(tx: UnboundedSender<Submission>) -> Self {
        Self {
            tx,
            next_id: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Submit an op and return its generated submission id.
    pub fn submit(&self, op: Op) -> String {
        let id = self.mint_id();
        let _ = self.tx.send(Submission::new(id.clone(), op));
        id
    }

    /// Mint the next submission id without sending anything.
    pub(crate) fn mint_id(&self) -> String {
        format!("sub-{}", self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Start a turn with user text.
    pub fn user_input<S: Into<String>>(&self, text: S) -> String {
        self.user_input_with_options(text, UserInputOptions::default())
    }
    /// Start a turn, or queue it when one is already running.
    pub fn user_input_with_options<S: Into<String>>(
        &self,
        text: S,
        options: UserInputOptions,
    ) -> String {
        self.submit(
            UserInputPayload::new(text)
                .with_attachments(options.attachments)
                .with_client_message_id(options.client_message_id)
                .with_try_steering(options.try_steering)
                .with_is_cmd(options.is_cmd)
                .into(),
        )
    }
    /// Move a queued message to the agent's steering mailbox.
    pub fn start_steering<S: Into<String>>(&self, client_message_id: S) -> String {
        self.submit(Op::StartSteering {
            client_message_id: client_message_id.into(),
        })
    }
    /// Return unread steering input to the queue for the next turn.
    pub fn stop_steering<S: Into<String>>(&self, client_message_id: S) -> String {
        self.submit(Op::StopSteering {
            client_message_id: client_message_id.into(),
        })
    }
    /// Cancel the in-flight turn.
    pub fn interrupt(&self) -> String {
        self.submit(Op::Interrupt)
    }
    /// Compact the conversation now (manual checkpoint).
    pub fn compact(&self) -> String {
        self.submit(Op::Compact)
    }
}

/// Public conversation handle: submit `Op`s, drain `Event`s.
///
/// Dropping it ends the session; [`Conversation::shutdown`] also waits for that.
pub struct Conversation {
    sub: Submitter,
    rx_event: UnboundedReceiver<Event>,
    id: String,
    transcript_path: PathBuf,
    agent_state: Weak<AgentState>,
    main_loop: Option<JoinHandle<()>>,
    initialization: Option<JoinHandle<()>>,
}

impl Conversation {
    /// Spawn with an explicit agent state. This is the entry point future
    /// subagents can use to provide narrower tools, scoped policy, and custom
    /// prompts.
    ///
    /// # Errors
    /// [`OpenSessionError::TrustRequired`] when the project carries
    /// repository-specific prompts the user has not trusted yet.
    pub fn spawn(agent_state: AgentState) -> Result<Self, OpenSessionError> {
        let id = transcript::new_session_id();
        trusted_repos::ensure_trusted(agent_state.cwd(), &id)?;
        Ok(Self::spawn_with_id(id, agent_state))
    }

    /// Spawn without checking repository prompt trust.
    ///
    /// Use this only when the caller has already established trust; ordinary
    /// callers go through [`Self::spawn`], which performs the check.
    pub fn spawn_unchecked(agent_state: AgentState) -> Self {
        Self::spawn_with_id(transcript::new_session_id(), agent_state)
    }

    /// Build a conversation around an already minted session id.
    fn spawn_with_id(id: String, agent_state: AgentState) -> Self {
        let cwd = agent_state.cwd();
        let transcript_path = transcript::session_file_path(cwd, &id);
        let (tx_sub, rx_sub) = mpsc::unbounded_channel::<Submission>();
        let (tx_event, rx_event) = mpsc::unbounded_channel::<Event>();
        let agent_state = Arc::new(
            agent_state
                .with_event_sender(tx_event)
                .refresh_middleware_host(),
        );
        let agent_state_weak = Arc::downgrade(&agent_state);
        let engine = agent_state
            .engine_builder()
            .build()
            .expect("Engine should be built without an error");
        let sub = Submitter::new(tx_sub);
        let session = Arc::new(Session::new(id.clone(), agent_state).with_submitter(sub.clone()));
        let initialization = session.spawn_agent_initialization();
        let main_loop = tokio::spawn(engine.main_loop(session, rx_sub));
        Self {
            sub,
            rx_event,
            id,
            transcript_path,
            agent_state: agent_state_weak,
            main_loop: Some(main_loop),
            initialization: Some(initialization),
        }
    }

    /// Resume an existing session with an explicit agent state. The transcript
    /// remains authoritative; system prompts are only written on the fresh-session
    /// fallback path.
    ///
    /// # Errors
    /// [`OpenSessionError::SessionInUse`] while another handle holds the
    /// session; shut a conversation down before resuming its own session again.
    /// [`OpenSessionError::TrustRequired`] when the project carries
    /// repository-specific prompts the user has not trusted yet.
    pub fn resume(session_id: &str, agent_state: AgentState) -> Result<Self, OpenSessionError> {
        trusted_repos::ensure_trusted(agent_state.cwd(), session_id)?;
        Self::resume_unchecked(session_id, agent_state)
    }

    /// Resume without checking repository prompt trust.
    ///
    /// Use this only when the caller has already established trust; ordinary
    /// callers go through [`Self::resume`], which performs the check.
    ///
    /// # Errors
    /// [`OpenSessionError::SessionInUse`] while another handle holds the
    /// session.
    pub fn resume_unchecked(
        session_id: &str,
        agent_state: AgentState,
    ) -> Result<Self, OpenSessionError> {
        let cwd = agent_state.cwd();
        let transcript_path = transcript::session_file_path(cwd, session_id);
        let (tx_sub, rx_sub) = mpsc::unbounded_channel::<Submission>();
        let (tx_event, rx_event) = mpsc::unbounded_channel::<Event>();
        let agent_state = Arc::new(
            agent_state
                .with_event_sender(tx_event)
                .refresh_middleware_host(),
        );
        let agent_state_weak = Arc::downgrade(&agent_state);
        let engine = agent_state
            .engine_builder()
            .build()
            .expect("Engine should be built without an error");
        let sub = Submitter::new(tx_sub);
        let session = Session::resume(session_id.to_owned(), agent_state);
        if session.transcript.in_use() {
            return Err(OpenSessionError::SessionInUse {
                session_id: session_id.to_owned(),
            });
        }
        let session = Arc::new(session.with_submitter(sub.clone()));
        let initialization = session.spawn_agent_initialization();
        let main_loop = tokio::spawn(engine.main_loop(session, rx_sub));
        Ok(Self {
            sub,
            rx_event,
            id: session_id.to_owned(),
            transcript_path,
            agent_state: agent_state_weak,
            main_loop: Some(main_loop),
            initialization: Some(initialization),
        })
    }

    /// A clonable submit handle, for driving the conversation from other tasks.
    pub fn submitter(&self) -> Submitter {
        self.sub.clone()
    }

    /// This conversation's session id (the transcript file stem).
    pub fn session_id(&self) -> &str {
        &self.id
    }

    /// Path of this conversation's append-only transcript.
    pub fn transcript_path(&self) -> &std::path::Path {
        &self.transcript_path
    }

    /// Await the next event, or `None` once the session is gone.
    pub async fn next_event(&mut self) -> Option<Event> {
        self.rx_event.recv().await
    }

    /// End the session and wait until its engine loop and running turn are gone.
    /// Events emitted on the way out can still be drained afterwards.
    pub async fn shutdown(&mut self) {
        self.sub.interrupt();
        self.sub.submit(Op::End);
        if let Some(main_loop) = self.main_loop.take() {
            let _ = main_loop.await;
        }
        self.wait_for_initialization().await;
    }

    /// Wait for middleware command discovery before presenting completions.
    pub async fn wait_for_initialization(&mut self) {
        if let Some(task) = self.initialization.take() {
            let _ = task.await;
        }
    }

    /// Get a list of extra command that agent can handle.
    ///
    /// This is to provide a proper UI with auto completion.
    pub fn ext_cmds(&self) -> Vec<ExtCmd> {
        self.agent_state.upgrade().map_or_default(|p| p.ext_cmds())
    }
}

impl Drop for Conversation {
    /// Nobody can read the session's events any more, so end it.
    fn drop(&mut self) {
        if self.main_loop.is_some() {
            self.sub.interrupt();
            self.sub.submit(Op::End);
        }
    }
}
