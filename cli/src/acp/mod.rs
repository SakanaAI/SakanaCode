//! ACP v1 over newline-delimited JSON-RPC. Only the reader owns idle sessions.
//! A running turn returns its conversation to the reader after its terminal event.
mod config;
mod events;
mod input;
mod mcp;
mod permissions;
mod tools;

use std::{
    collections::HashMap,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use sakanacode_core::{
    agent::ToolApproval,
    credentials, model_catalog,
    policy::Policy,
    providers,
    session::{
        client::{Conversation, Submitter, UserInputOptions},
        store::SessionStore,
        OpenSessionError,
    },
    tools::ToolRegistry,
    transcript,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::mpsc,
    task::JoinSet,
};

use crate::{
    cli::PermissionMode,
    sessions,
    spawn::{self, ClientSettings},
};
use config::Config;
use permissions::Permissions;

#[derive(Debug)]
struct Error(i32, String);
type RpcResult<T> = Result<T, Error>;

impl Error {
    fn auth() -> Self {
        Self(-32000, "Run sakana login or set SAKANA_API_KEY".into())
    }
    fn internal(message: &str) -> Self {
        Self(-32603, message.to_owned())
    }
    fn missing() -> Self {
        Self(-32002, "Session not found in this workspace".into())
    }
}
fn invalid(message: &str) -> Error {
    Error(-32602, message.to_owned())
}
impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        Self::internal(&error.to_string())
    }
}
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::internal(&error.to_string())
    }
}

fn params<T: DeserializeOwned>(value: Value) -> RpcResult<T> {
    serde_json::from_value(value).map_err(|_| invalid("Invalid request parameters"))
}
fn field<'a>(value: &'a Value, key: &str) -> RpcResult<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("Missing or invalid parameter"))
}

fn send(frame: Value) {
    // One lock for the entire frame, including the newline, across all sessions.
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{frame}");
}
fn update(session: &str, packet: Value) {
    send(
        json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":packet}}),
    );
}
fn respond(id: &Value, result: RpcResult<Value>) {
    send(match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(Error(code, message)) => {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
        }
    });
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Open {
    cwd: Option<PathBuf>,
    session_id: Option<String>,
    #[serde(default)]
    mcp_servers: Vec<mcp::Server>,
    #[serde(rename = "_meta", default)]
    metadata: Value,
}

struct Session {
    cwd: PathBuf,
    config: Config,
    convo: Conversation,
    policy: Policy,
    registry: Option<Arc<ToolRegistry>>,
    approvals: mpsc::UnboundedReceiver<ToolApproval>,
    usage: [u64; 3],
}

impl Session {
    fn commands(&self) {
        let mut commands = vec![
            json!({"name":"compact","description":"Compact this conversation"}),
            json!({"name":"status","description":"Show the current model and sandbox"}),
        ];
        commands.extend(self.convo.ext_cmds().into_iter().map(|cmd|
            json!({"name":cmd.name,"description":cmd.descriptions.get("").cloned().unwrap_or_default()})));
        update(
            self.convo.session_id(),
            json!({"sessionUpdate":"available_commands_update","availableCommands":commands}),
        );
    }
}

struct Server {
    cwd: PathBuf,
    config: Config,
    network: bool,
    engine: Option<String>,
    store: Arc<SessionStore>,
    idle: HashMap<String, Session>,
    running: HashMap<String, Submitter>,
    turns: JoinSet<(Session, Value, RpcResult<Value>)>,
    permissions: Arc<Mutex<Permissions>>,
    initialized: bool,
    refreshed: bool,
}

fn key() -> RpcResult<String> {
    providers::active()
        .api_key_from_env()
        .or_else(credentials::load_api_key)
        .filter(|k| !k.trim().is_empty())
        .ok_or_else(Error::auth)
}

impl Server {
    fn directory(&self, cwd: Option<PathBuf>) -> RpcResult<PathBuf> {
        let cwd = cwd.unwrap_or_else(|| self.cwd.clone());
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(invalid("cwd must be an absolute directory"));
        }
        Ok(cwd.canonicalize()?)
    }

    async fn start(
        &self,
        cwd: PathBuf,
        id: Option<&str>,
        config: Config,
        system_prompt: Option<&str>,
        registry: Option<Arc<ToolRegistry>>,
    ) -> RpcResult<Session> {
        let (tx, approvals) = mpsc::unbounded_channel();
        let engine = spawn::resolve_engine(self.engine.as_deref(), &cwd)?;
        let policy = spawn::policy_for(config.sandbox, &cwd, self.network);
        let mut state = spawn::agent_state(
            config.client.client().map_err(|_| Error::auth())?,
            &cwd,
            config.sandbox,
            self.network,
            engine.builder,
            Arc::clone(&self.store),
        )
        .with_tool_approvals(tx);
        if let Some(tools) = &registry {
            state = state.with_tool_registry(Arc::clone(tools));
        }
        if let Some(text) = system_prompt.filter(|s| !s.trim().is_empty()) {
            state = state.with_additional_system_prompt(text);
        }
        let mut convo = match id {
            Some(id) => Conversation::resume(id, state),
            None => Conversation::spawn(state),
        }
        .map_err(|e| match e {
            OpenSessionError::TrustRequired { .. } => Error::internal(
                "Review repository prompts by running sakana in this directory first",
            ),
            OpenSessionError::SessionInUse { .. } => Error::internal("Session is already in use"),
        })?;
        convo.wait_for_initialization().await;
        Ok(Session {
            cwd,
            config,
            convo,
            approvals,
            policy,
            registry,
            usage: [0; 3],
        })
    }

    async fn refresh_models(&mut self) -> RpcResult<()> {
        let api_key = key()?;
        if !self.refreshed {
            self.refreshed = true;
            if let Ok(Ok(listed)) =
                tokio::time::timeout(Duration::from_secs(4), model_catalog::refresh(&api_key)).await
            {
                if !self.config.client.model_named {
                    let model = crate::unnamed_model(Some(&self.config.client.model), &listed);
                    self.config.set("model", &model)?;
                }
            }
        }
        Ok(())
    }

    async fn open(&mut self, method: &str, open: Open) -> RpcResult<Value> {
        mcp::validate(&open.mcp_servers)?;
        let cwd = self.directory(open.cwd)?;
        self.refresh_models().await?;
        let mut config = self.config.clone();
        let mut target = None;
        if method != "session/new" {
            let id = open
                .session_id
                .ok_or_else(|| invalid("Expected sessionId"))?;
            if self.running.contains_key(&id) {
                return Err(invalid("Session is busy"));
            }
            if let Some(session) = self.idle.get_mut(&id) {
                if session.cwd != cwd {
                    return Err(Error::missing());
                }
                if method != "session/fork" {
                    if !open.mcp_servers.is_empty() {
                        return Err(invalid("Close the session before reconnecting MCP servers"));
                    }
                    if method == "session/load" {
                        events::replay(session)?;
                    }
                    return Ok(session.config.response());
                }
            }
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(Error::missing());
            }
            let path = transcript::session_file_path(&cwd, &id);
            if !path.is_file() || path.is_symlink() {
                return Err(Error::missing());
            }
            transcript::read_records(&path).map_err(|_| invalid("Damaged session transcript"))?;
            if let Some(row) = self.store.get(&id)? {
                if !config.client.model_named && !row.model.is_empty() {
                    config.client.model = row.model;
                    if model_catalog::reasoning_efforts(&config.client.model)
                        .contains(&row.reasoning_effort)
                    {
                        config.client.effort = Some(row.reasoning_effort);
                    }
                }
            }
            target = Some(if method == "session/fork" {
                sessions::fork_session(&self.store, &cwd, &id)?
            } else {
                id
            });
        }
        let prompt = open.metadata["sakana"]["systemPrompt"].as_str();
        let registry = if open.mcp_servers.is_empty() {
            None
        } else {
            sakanacode_core::session::ensure_trusted(&cwd, target.as_deref().unwrap_or_default())
                .map_err(|_| {
                Error::internal("Review repository prompts in sakana before connecting MCP servers")
            })?;
            let policy = spawn::policy_for(config.sandbox, &cwd, self.network);
            Some(mcp::connect(open.mcp_servers, &cwd, &policy).await?)
        };
        let mut session = self
            .start(cwd, target.as_deref(), config, prompt, registry)
            .await?;
        let id = session.convo.session_id().to_owned();
        let mut result = session.config.response();
        if matches!(method, "session/new" | "session/fork") {
            result["sessionId"] = json!(id);
        }
        if method == "session/load" {
            events::replay(&mut session)?;
        }
        self.idle.insert(id, session);
        Ok(result)
    }

    fn list(&self, p: &Value) -> RpcResult<Value> {
        let requested: Option<PathBuf> = params(p["cwd"].clone())?;
        let cwd = self.directory(requested.clone())?;
        self.store.backfill(&cwd)?;
        let rows: Vec<_> = self
            .store
            .list(requested.as_ref().map(|_| cwd.as_path()))?
            .into_iter()
            .filter(|row| {
                row.turns > 0 && transcript::session_file_path(&row.project, &row.id).is_file()
            })
            .map(|row| {
                let updated = jiff::Timestamp::from_millisecond(row.updated_ms as i64).ok();
                json!({
                    "sessionId": row.id,
                    "title": row.label(),
                    "cwd": row.project,
                    "updatedAt": updated.map(|ts| ts.to_string())
                })
            })
            .collect();
        Ok(json!({"sessions":rows}))
    }

    async fn configure(&mut self, method: &str, p: &Value) -> RpcResult<Value> {
        let id = field(p, "sessionId")?;
        let (option, value) = match method {
            "session/set_model" => ("model", field(p, "modelId")?),
            "session/set_mode" => ("mode", field(p, "modeId")?),
            _ => (field(p, "configId")?, field(p, "value")?),
        };
        let session = self.idle.get_mut(id).ok_or_else(Error::missing)?;
        let mut config = session.config.clone();
        config.set(option, value)?;
        if config.client.model != session.config.client.model
            || config.client.effort != session.config.client.effort
        {
            let cwd = session.cwd.clone();
            let registry = session.registry.clone();
            key()?;
            session.convo.shutdown().await;
            self.idle.remove(id);
            let replacement = self
                .start(cwd, Some(id), config.clone(), None, registry)
                .await?;
            self.idle.insert(id.to_owned(), replacement);
        } else {
            session.config = config.clone();
        }
        if option == "mode" {
            self.permissions.lock().unwrap().clear(id, true);
            update(
                id,
                json!({"sessionUpdate":"current_mode_update","currentModeId":value}),
            );
        }
        update(
            id,
            json!({"sessionUpdate":"config_option_update","configOptions":config.options()}),
        );
        Ok(json!({"configOptions":config.options()}))
    }

    fn prompt(&mut self, request: &Value, p: Value) -> RpcResult<Option<Value>> {
        let id = field(&p, "sessionId")?.to_owned();
        let session = self.idle.get(&id).ok_or_else(Error::missing)?;
        let (text, attachments) = input::prepare(
            params(p["prompt"].clone())?,
            &session.cwd,
            &id,
            &session.policy,
        )?;
        let sub = session.convo.submitter();
        let turn = match text.trim() {
            "/status" if attachments.is_empty() => {
                let status = format!(
                    "{} · {:?} · {}",
                    session.config.client.model,
                    session.config.sandbox,
                    session.cwd.display()
                );
                update(&id, events::text("agent_message_chunk", &status));
                return Ok(Some(json!({"stopReason":"end_turn"})));
            }
            "/compact" if attachments.is_empty() => sub.compact(),
            _ => {
                let is_cmd = session.convo.ext_cmds().iter().any(|cmd| {
                    text.split_whitespace()
                        .next()
                        .and_then(|s| s.strip_prefix('/'))
                        == Some(&cmd.name)
                });
                sub.user_input_with_options(
                    text,
                    UserInputOptions {
                        attachments,
                        is_cmd,
                        ..Default::default()
                    },
                )
            }
        };
        let mut session = self.idle.remove(&id).unwrap();
        self.running.insert(id, sub);
        let permissions = Arc::clone(&self.permissions);
        let request = request.clone();
        self.turns.spawn(async move {
            let result = events::drain(&mut session, turn, permissions).await;
            (session, request, result)
        });
        Ok(None)
    }

    async fn request(&mut self, id: &Value, method: &str, p: Value) -> RpcResult<Option<Value>> {
        if !self.initialized && method != "initialize" {
            return Err(Error(-32001, "Initialize first".into()));
        }
        if method != "session/cancel"
            && p["sessionId"]
                .as_str()
                .is_some_and(|s| self.running.contains_key(s))
        {
            return Err(invalid("Session is busy"));
        }
        Ok(Some(match method {
            "initialize" => {
                if p["protocolVersion"].as_u64().is_none() {
                    return Err(invalid("Expected protocolVersion"));
                }
                self.initialized = true;
                json!({"protocolVersion":1,
                    "agentInfo":{"name":"sakana","title":"Sakana Code","version":crate::update::VERSION},
                    "agentCapabilities":{"loadSession":true,
                        "promptCapabilities":{"image":true,"embeddedContext":true},
                        "mcpCapabilities":{"http":false,"sse":false},
                        "sessionCapabilities":{"list":{},"fork":{},"resume":{},"close":{}}},
                    "authMethods":[{"id":"sakana","type":"terminal","name":"Sakana login",
                        "description":"Run sakana login or set SAKANA_API_KEY","args":["login"]}]})
            }
            "authenticate" => {
                if field(&p, "methodId")? != "sakana" {
                    return Err(invalid("Unknown authentication method"));
                }
                key()?;
                json!({})
            }
            // Editors can populate their picker without creating a transcript or index row.
            "_sakana/models" => {
                self.refresh_models().await?;
                self.config.model_state()
            }
            "session/list" => self.list(&p)?,
            "session/new" | "session/load" | "session/resume" | "session/fork" => {
                self.open(method, params(p)?).await?
            }
            "session/set_mode" | "session/set_model" | "session/set_config_option" => {
                self.configure(method, &p).await?
            }
            "session/prompt" => return self.prompt(id, p),
            "session/close" => {
                let session = field(&p, "sessionId")?;
                let mut closed = self.idle.remove(session).ok_or_else(Error::missing)?;
                closed.convo.shutdown().await;
                self.permissions.lock().unwrap().clear(session, true);
                json!({})
            }
            _ => return Err(Error(-32601, "Method not found".into())),
        }))
    }

    async fn frame(&mut self, bytes: &[u8]) {
        let Ok(frame) = serde_json::from_slice::<Value>(bytes) else {
            return respond(&Value::Null, Err(Error(-32700, "Parse error".into())));
        };
        let id = &frame["id"];
        if frame["jsonrpc"] != "2.0" || !(id.is_null() || id.is_number() || id.is_string()) {
            return respond(&Value::Null, Err(Error(-32600, "Invalid request".into())));
        }
        if frame.get("method").is_none()
            && (frame.get("result").is_some() || frame.get("error").is_some())
        {
            self.permissions.lock().unwrap().answer(&frame);
            return;
        }
        let Some(method) = frame["method"].as_str() else {
            return respond(&Value::Null, Err(Error(-32600, "Invalid request".into())));
        };
        if method == "session/cancel" {
            if let Some(session) = frame["params"]["sessionId"].as_str() {
                if let Some(sub) = self.running.get(session) {
                    sub.interrupt();
                    self.permissions.lock().unwrap().clear(session, false);
                }
            }
            if frame.get("id").is_some() {
                respond(id, Ok(json!({})));
            }
            return;
        }
        if frame.get("id").is_none() {
            return;
        }
        let p = &frame["params"];
        match self.request(id, method, p.clone()).await {
            Ok(Some(result)) => {
                let session = result["sessionId"]
                    .as_str()
                    .or_else(|| p["sessionId"].as_str())
                    .map(str::to_owned);
                respond(id, Ok(result));
                if matches!(
                    method,
                    "session/new" | "session/resume" | "session/load" | "session/fork"
                ) {
                    if let Some(session) = session.and_then(|s| self.idle.get(&s)) {
                        session.commands();
                    }
                }
            }
            Err(e) => respond(id, Err(e)),
            Ok(None) => {}
        }
    }
}

pub(super) async fn run(
    cwd: PathBuf,
    client: ClientSettings,
    sandbox: PermissionMode,
    auto: bool,
    network: bool,
    engine: Option<String>,
) -> anyhow::Result<()> {
    let mut server = Server {
        cwd,
        config: Config {
            client,
            sandbox,
            auto,
        },
        network,
        engine,
        store: crate::open_store(false),
        idle: HashMap::new(),
        running: HashMap::new(),
        turns: JoinSet::new(),
        permissions: Arc::default(),
        initialized: false,
        refreshed: false,
    };
    let mut input = BufReader::new(tokio::io::stdin());
    let mut line = Vec::new();
    const MAX: u64 = 48 * 1024 * 1024;
    loop {
        let mut reader = (&mut input).take(MAX - line.len() as u64);
        tokio::select! {
            biased;
            Some(result) = server.turns.join_next() => {
                let (session, request, result) = result?;
                let id = session.convo.session_id().to_owned();
                server.permissions.lock().unwrap().clear(&id, false);
                server.running.remove(&id);
                server.idle.insert(id, session);
                respond(&request, result);
            }
            read = reader.read_until(b'\n', &mut line) => {
                if read? == 0 {
                    break;
                }
                if line.len() as u64 >= MAX {
                    respond(&Value::Null, Err(invalid("Frame too large")));
                    break;
                }
                server.frame(&line).await;
                line.clear();
            }
        }
    }
    for sub in server.running.values() {
        sub.interrupt();
    }
    while let Some(result) = server.turns.join_next().await {
        let (mut session, _, _) = result?;
        session.convo.shutdown().await;
    }
    for session in server.idle.values_mut() {
        session.convo.shutdown().await;
    }
    Ok(())
}
