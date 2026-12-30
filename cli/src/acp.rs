//! `sakana acp`: the Agent Client Protocol (v1) over stdin and stdout, so an
//! editor or another host app can drive Sakana Code as its coding agent.
//!
//! stdout carries only protocol messages, one JSON object per line; anything
//! for a person goes to the log file. The connection ends when stdin closes.
//!
//! This file owns the connection and the session lifecycle. [`rpc`] is the
//! JSON-RPC framing, [`schema`] the ACP messages, [`session`] the task that
//! runs one session's prompts and [`turn`] what a client is told of a turn.

mod rpc;
mod schema;
mod session;
mod turn;

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::transcript;
use sakanacode_core::transcript::Record;
use serde::Serialize;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::sync::mpsc;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::cli::PermissionMode;
use crate::spawn::ClientSettings;
use rpc::Incoming;
use rpc::RpcError;
use schema::ContentBlock;
use schema::McpServer;
use session::Command;
use session::Session;

/// What every session of a connection is opened with.
#[derive(Clone)]
pub(crate) struct Options {
    pub(crate) mode: PermissionMode,
    pub(crate) allow_network: bool,
    /// The `--engine` value, resolved against each session's own folder.
    pub(crate) engine: Option<String>,
    /// The session index the sessions register in.
    pub(crate) store: Arc<SessionStore>,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("mode", &self.mode)
            .field("allow_network", &self.allow_network)
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

/// Serve ACP on stdin and stdout until the client closes stdin.
///
/// # Errors
/// When stdin cannot be read or stdout cannot be written.
pub(crate) async fn run(client: ClientSettings, options: Options) -> Result<()> {
    // Responses and the updates of running turns share stdout, so one task
    // writes and everything else queues whole lines for it.
    let (lines, queued) = mpsc::unbounded_channel();
    let writer = tokio::spawn(write_lines(queued));
    let out = Outbox { lines };
    let mut server = Server::new(client, options, out.clone());
    let mut input = BufReader::new(tokio::io::stdin());
    let mut writer = writer;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = tokio::select! {
            read = input.read_until(b'\n', &mut line) => read,
            // stdout is gone: nothing served from here on could be answered.
            written = &mut writer => {
                server.close().await;
                log::error!("acp: stdout closed: {written:?}");
                // Returning would wait on the thread that reads stdin, which
                // only ends when the client writes again.
                std::process::exit(1);
            }
        };
        if read? == 0 {
            break;
        }
        match std::str::from_utf8(&line) {
            Ok(text) if text.trim().is_empty() => {}
            Ok(text) => server.handle(text),
            Err(_) => out.respond(
                &Value::Null,
                Err(RpcError::parse_error("the message is not UTF-8")),
            ),
        }
    }
    server.close().await;
    // The writer ends once every sender is gone.
    drop(out);
    writer.await??;
    Ok(())
}

/// Write each queued line to stdout, in order.
async fn write_lines(mut queued: UnboundedReceiver<String>) -> std::io::Result<()> {
    let mut output = tokio::io::stdout();
    while let Some(mut line) = queued.recv().await {
        line.push('\n');
        output.write_all(line.as_bytes()).await?;
        output.flush().await?;
    }
    Ok(())
}

/// The way to the client: whole lines, written in the order they are queued.
#[derive(Clone, Debug)]
pub(crate) struct Outbox {
    lines: UnboundedSender<String>,
}

impl Outbox {
    /// Answer the request `id`.
    fn respond(&self, id: &Value, result: Result<Value, RpcError>) {
        if let Err(error) = &result {
            log::warn!("acp: request failed: {} ({})", error.message, error.code);
        }
        // A send fails only once stdout is gone, which ends the run.
        let _ = self.lines.send(rpc::response(id, result));
    }

    /// Send a notification.
    fn notify(&self, method: &str, params: &Value) {
        let _ = self.lines.send(rpc::notification(method, params));
    }
}

/// A session this connection opened: the way to its task.
struct OpenSession {
    commands: UnboundedSender<Command>,
    task: JoinHandle<()>,
}

/// One client connection: what it negotiated and the sessions it opened.
struct Server {
    client: ClientSettings,
    options: Arc<Options>,
    out: Outbox,
    initialized: bool,
    /// The sessions this connection opened, by id.
    sessions: HashMap<String, OpenSession>,
}

impl Server {
    fn new(client: ClientSettings, options: Options, out: Outbox) -> Self {
        Self {
            client,
            options: Arc::new(options),
            out,
            initialized: false,
            sessions: HashMap::new(),
        }
    }

    /// End every session and wait until each has closed its conversation.
    async fn close(self) {
        for (_, session) in self.sessions {
            drop(session.commands);
            let _ = session.task.await;
        }
    }

    /// Start the task of the session `id`, which works in `cwd`.
    fn open_session(&mut self, id: String, cwd: PathBuf, resumed: bool) {
        let (commands, received) = mpsc::unbounded_channel();
        let session = Session {
            id: id.clone(),
            cwd,
            resumed,
            client: self.client.clone(),
            options: Arc::clone(&self.options),
            out: self.out.clone(),
        };
        let task = tokio::spawn(session.serve(received));
        self.sessions.insert(id, OpenSession { commands, task });
    }

    /// Handle one line from the client.
    fn handle(&mut self, line: &str) {
        match rpc::parse(line) {
            Ok(Incoming::Request { id, method, params }) => {
                match self.request(&id, &method, params) {
                    Ok(Some(result)) => self.out.respond(&id, Ok(result)),
                    // The session answers when the turn ends.
                    Ok(None) => {}
                    Err(error) => self.out.respond(&id, Err(error)),
                }
            }
            Ok(Incoming::Notification { method, params }) => self.notification(&method, params),
            // No request of this side is waiting for a response.
            Ok(Incoming::Response) => {}
            Err(error) => self.out.respond(&Value::Null, Err(error)),
        }
    }

    /// Serve one request.
    ///
    /// # Returns
    /// Its result, or `None` when something else answers it later.
    fn request(
        &mut self,
        id: &Value,
        method: &str,
        params: Value,
    ) -> Result<Option<Value>, RpcError> {
        if method != "initialize" && !self.initialized {
            return Err(RpcError::invalid_request(
                "`initialize` must come before any other request",
            ));
        }
        match method {
            "initialize" => result(&self.initialize(&rpc::params(params)?)?),
            "session/new" => result(&self.new_session(rpc::params(params)?)?),
            "session/resume" => result(&self.resume_session(rpc::params(params)?)?),
            "session/prompt" => self.prompt(id, rpc::params(params)?).map(|()| None),
            _ => Err(RpcError::method_not_found(method)),
        }
    }

    /// Serve one notification. One this agent does not know is skipped, as
    /// the protocol asks.
    fn notification(&self, method: &str, params: Value) {
        if method != "session/cancel" {
            return;
        }
        let Ok(schema::CancelParams { session_id }) = rpc::params(params) else {
            return;
        };
        if let Some(session) = self.sessions.get(&session_id) {
            let _ = session.commands.send(Command::Cancel);
        }
    }

    /// Hand a prompt to its session, which answers the request `id`.
    fn prompt(&self, id: &Value, params: schema::PromptParams) -> Result<(), RpcError> {
        let session_id = params.session_id;
        let session = self.sessions.get(&session_id).ok_or_else(|| {
            RpcError::not_found(format!("no session {session_id:?} on this connection"))
        })?;
        let pieces: Vec<String> = params
            .prompt
            .into_iter()
            .map(|block| match block {
                ContentBlock::Text { text } => text,
                ContentBlock::ResourceLink { uri } => uri,
            })
            .collect();
        let text = pieces.join("\n");
        if text.trim().is_empty() {
            return Err(RpcError::invalid_params("the prompt is empty"));
        }
        let command = Command::Prompt {
            id: id.clone(),
            text,
        };
        session
            .commands
            .send(command)
            .map_err(|_| RpcError::internal(format!("session {session_id:?} has ended")))
    }

    fn initialize(
        &mut self,
        params: &schema::InitializeParams,
    ) -> Result<schema::InitializeResult, RpcError> {
        if self.initialized {
            return Err(RpcError::invalid_request(
                "the connection is already initialized",
            ));
        }
        self.initialized = true;
        log::info!(
            "acp: client speaks protocol version {}",
            params.protocol_version
        );
        // The one version served is the answer to any request: a client that
        // cannot speak it closes the connection.
        Ok(schema::InitializeResult {
            protocol_version: schema::PROTOCOL_VERSION,
            agent_capabilities: schema::AgentCapabilities::default(),
            agent_info: schema::Implementation {
                name: "sakana",
                title: "Sakana Code",
                version: crate::update::VERSION,
            },
            auth_methods: [],
        })
    }

    fn new_session(
        &mut self,
        params: schema::NewSessionParams,
    ) -> Result<schema::NewSessionResult, RpcError> {
        let cwd = self.workspace(
            &params.cwd,
            &params.additional_directories,
            &params.mcp_servers,
            params.system_prompt.as_ref(),
        )?;
        let session_id = transcript::new_session_id();
        log::info!("acp: new session {session_id} in {}", cwd.display());
        self.open_session(session_id.clone(), cwd, false);
        Ok(schema::NewSessionResult { session_id })
    }

    fn resume_session(
        &mut self,
        params: schema::ResumeSessionParams,
    ) -> Result<schema::Empty, RpcError> {
        let cwd = self.workspace(
            &params.cwd,
            &params.additional_directories,
            &params.mcp_servers,
            params.system_prompt.as_ref(),
        )?;
        let id = params.session_id;
        if self.sessions.contains_key(&id) {
            return Err(RpcError::invalid_request(format!(
                "session {id:?} is already open on this connection"
            )));
        }
        check_saved(&cwd, &id)?;
        log::info!("acp: resumed session {id} in {}", cwd.display());
        self.open_session(id, cwd, true);
        Ok(schema::Empty {})
    }

    /// Check what every session setup needs and return the folder to work in.
    fn workspace(
        &self,
        cwd: &Path,
        additional_directories: &[PathBuf],
        mcp_servers: &[McpServer],
        system_prompt: Option<&Value>,
    ) -> Result<PathBuf, RpcError> {
        if system_prompt.is_some_and(|prompt| !prompt.is_null()) {
            return Err(RpcError::invalid_params("a system prompt is not supported"));
        }
        if !additional_directories.is_empty() {
            return Err(RpcError::invalid_params(
                "additional directories are not supported",
            ));
        }
        if !cwd.is_absolute() {
            return Err(RpcError::invalid_params("`cwd` must be an absolute path"));
        }
        let cwd = crate::working_dir(Some(cwd))
            .map_err(|error| RpcError::invalid_params(format!("{error:#}")))?;
        self.client
            .client()
            .map_err(|error| RpcError::auth_required(format!("{error:#}")))?;
        if !mcp_servers.is_empty() {
            let names: Vec<&str> = mcp_servers.iter().map(|s| s.name.as_str()).collect();
            log::warn!(
                "acp: MCP servers are not supported; left disconnected: {}",
                names.join(", ")
            );
        }
        Ok(cwd)
    }
}

/// Check that `cwd` holds the session `id` in a state a prompt can go on
/// from.
///
/// # Errors
/// Not found when no transcript carries the id or no turn ever ran in it,
/// and an internal error when the transcript is damaged or still holds
/// queued input.
fn check_saved(cwd: &Path, id: &str) -> Result<(), RpcError> {
    let missing = || RpcError::not_found(format!("no session {id:?} in {}", cwd.display()));
    // The id comes from the client and names a file, so it is checked
    // before it becomes a path.
    if !transcript::is_valid_session_id(id) {
        return Err(missing());
    }
    let path = transcript::session_file_path(cwd, id);
    // Found by its exact file name: a folder that ignores case would open
    // one transcript under several ids.
    let listed = std::fs::read_dir(transcript::sessions_dir(cwd))
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| Some(entry.file_name().as_os_str()) == path.file_name());
    if !listed || !path.is_file() {
        return Err(missing());
    }
    // Read as strictly as the conversation will read it: a transcript it
    // refuses would start over empty under the same id.
    // The reader's error quotes the line it could not parse, which is
    // conversation text, so it is neither logged nor sent.
    let records = transcript::read_records(&path).map_err(|_| {
        RpcError::internal(format!(
            "session {id:?} has a damaged transcript and cannot be resumed"
        ))
    })?;
    // A transcript no user wrote to is a launch that never ran a turn.
    let has_turn = records.iter().any(|record| {
        matches!(record, Record::Message { message, .. }
            if message.role == "user" && message.is_user_input())
    });
    if !has_turn {
        return Err(missing());
    }
    // Core runs queued input ahead of the next prompt, and a cancel cannot
    // stop the one without dropping the rest. The last record is the queue.
    let queued = records.iter().rev().find_map(|record| match record {
        Record::Queue { pending, .. } => Some(!pending.is_empty()),
        _ => None,
    });
    if queued == Some(true) {
        return Err(RpcError::internal(format!(
            "session {id:?} still has queued input; open it with `sakana resume` first"
        )));
    }
    Ok(())
}

/// A handler's result as the JSON a response carries.
fn result<T: Serialize>(value: &T) -> Result<Option<Value>, RpcError> {
    serde_json::to_value(value)
        .map(Some)
        .map_err(|error| RpcError::internal(error.to_string()))
}
