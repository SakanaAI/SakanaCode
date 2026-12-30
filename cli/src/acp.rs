//! `sakana acp`: the Agent Client Protocol (v1) over stdin and stdout, so an
//! editor or another host app can drive Sakana Code as its coding agent.
//!
//! stdout carries only protocol messages, one JSON object per line; anything
//! for a person goes to the log file. The connection ends when stdin closes.
//!
//! This file owns the connection and the session lifecycle. [`rpc`] is the
//! JSON-RPC framing and [`schema`] the ACP messages.

mod rpc;
mod schema;

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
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

use crate::spawn::ClientSettings;
use rpc::Incoming;
use rpc::RpcError;
use schema::McpServer;

/// Serve ACP on stdin and stdout until the client closes stdin.
///
/// # Errors
/// When stdin cannot be read or stdout cannot be written.
pub(crate) async fn run(client: ClientSettings) -> Result<()> {
    // Everything for the client is queued as whole lines for one task to
    // write, so a response never splits another message.
    let (lines, queued) = mpsc::unbounded_channel();
    let mut writer = tokio::spawn(write_lines(queued));
    let out = Outbox { lines };
    let mut server = Server::new(client, out.clone());
    let mut input = BufReader::new(tokio::io::stdin());
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = tokio::select! {
            read = input.read_until(b'\n', &mut line) => read,
            // stdout is gone: nothing served from here on could be answered.
            written = &mut writer => {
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
    // The writer ends once every sender is gone.
    drop(server);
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
struct Outbox {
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
}

/// One client connection: what it negotiated and the sessions it opened.
struct Server {
    client: ClientSettings,
    out: Outbox,
    initialized: bool,
    /// The ids of the sessions this connection opened.
    sessions: HashSet<String>,
}

impl Server {
    fn new(client: ClientSettings, out: Outbox) -> Self {
        Self {
            client,
            out,
            initialized: false,
            sessions: HashSet::new(),
        }
    }

    /// Handle one line from the client.
    fn handle(&mut self, line: &str) {
        match rpc::parse(line) {
            Ok(Incoming::Request { id, method, params }) => {
                let result = self.request(&method, params);
                self.out.respond(&id, result);
            }
            // A notification this agent does not know is skipped, as the
            // protocol asks; no request of this side is waiting for a response.
            Ok(Incoming::Notification { .. } | Incoming::Response) => {}
            Err(error) => self.out.respond(&Value::Null, Err(error)),
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        if method != "initialize" && !self.initialized {
            return Err(RpcError::invalid_request(
                "`initialize` must come before any other request",
            ));
        }
        match method {
            "initialize" => result(&self.initialize(&rpc::params(params)?)?),
            "session/new" => result(&self.new_session(rpc::params(params)?)?),
            "session/resume" => result(&self.resume_session(rpc::params(params)?)?),
            _ => Err(RpcError::method_not_found(method)),
        }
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
        self.sessions.insert(session_id.clone());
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
        if self.sessions.contains(&id) {
            return Err(RpcError::invalid_request(format!(
                "session {id:?} is already open on this connection"
            )));
        }
        let missing = || RpcError::not_found(format!("no session {id:?} in {}", cwd.display()));
        // The id comes from the client and names a file, so it is checked
        // before it becomes a path.
        if !transcript::is_valid_session_id(&id) {
            return Err(missing());
        }
        let path = transcript::session_file_path(&cwd, &id);
        // Found by its exact file name: a folder that ignores case would open
        // one transcript under several ids.
        let saved = std::fs::read_dir(transcript::sessions_dir(&cwd))
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| Some(entry.file_name().as_os_str()) == path.file_name());
        if !saved || !path.is_file() {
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
        log::info!("acp: resumed session {id} in {}", cwd.display());
        self.sessions.insert(id);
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

/// A handler's result as the JSON a response carries.
fn result<T: Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|error| RpcError::internal(error.to_string()))
}
