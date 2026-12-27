//! `sakana acp`: the Agent Client Protocol (v1) over stdin and stdout, so an
//! editor or another host app can drive Sakana Code as its coding agent.
//!
//! stdout carries only protocol messages, one JSON object per line; anything
//! for a person goes to the log file. The connection ends when stdin closes.
//!
//! This file owns the connection. [`rpc`] is the
//! JSON-RPC framing and [`schema`] the ACP messages.

mod rpc;
mod schema;

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;

use rpc::Incoming;
use rpc::RpcError;

/// Serve ACP on stdin and stdout until the client closes stdin.
///
/// # Errors
/// When stdin cannot be read or stdout cannot be written.
pub(crate) async fn run() -> Result<()> {
    let mut server = Server::default();
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        let reply = match std::str::from_utf8(&line) {
            Ok(text) if text.trim().is_empty() => continue,
            Ok(text) => server.handle(text),
            Err(_) => Some(rpc::response(
                &Value::Null,
                Err(RpcError::parse_error("the message is not UTF-8")),
            )),
        };
        if let Some(mut reply) = reply {
            reply.push('\n');
            output.write_all(reply.as_bytes()).await?;
            output.flush().await?;
        }
    }
}

/// One client connection and what it negotiated.
#[derive(Clone, Debug, Default)]
struct Server {
    initialized: bool,
}

impl Server {
    /// Handle one line from the client; returns the line to answer with.
    fn handle(&mut self, line: &str) -> Option<String> {
        match rpc::parse(line) {
            Ok(Incoming::Request { id, method, params }) => {
                let result = self.request(&method, params);
                if let Err(error) = &result {
                    log::warn!("acp: {method} failed: {} ({})", error.message, error.code);
                }
                Some(rpc::response(&id, result))
            }
            // A notification this agent does not know is skipped, as the
            // protocol asks; no request of this side is waiting for a response.
            Ok(Incoming::Notification { .. } | Incoming::Response) => None,
            Err(error) => Some(rpc::response(&Value::Null, Err(error))),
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
}

/// A handler's result as the JSON a response carries.
fn result<T: Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|error| RpcError::internal(error.to_string()))
}
