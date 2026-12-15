//! Client-supplied stdio MCP tools. The session owns the children and their registry.
use std::{collections::HashSet, path::Path, process::Stdio, sync::Arc, time::Duration};

use anyhow::{anyhow, ensure, Result};
use sakanacode_core::{
    policy::Policy,
    sandbox::{self, ProcessTree},
    tools::{
        registry::{ModuleSpec, ToolSpec},
        tooldefs::{ToolImpl, ToolOutput},
        ToolCapability, ToolRegistry,
    },
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::Mutex,
    time::timeout,
};

use super::{invalid, Error, RpcResult};

#[derive(Deserialize)]
pub(super) struct Server {
    name: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<Variable>,
    #[serde(rename = "type")]
    transport: Option<String>,
}

#[derive(Deserialize)]
struct Variable {
    name: String,
    value: String,
}

pub(super) fn validate(servers: &[Server]) -> RpcResult<()> {
    let mut names = HashSet::new();
    if servers.len() > 16
        || servers.iter().any(|s| {
            !matches!(s.transport.as_deref(), None | Some("stdio"))
                || !Path::new(&s.command).is_absolute()
                || s.name.is_empty()
                || !names.insert(&s.name)
        })
    {
        return Err(invalid(
            "Expected up to 16 distinct stdio MCP servers with absolute command paths",
        ));
    }
    Ok(())
}

struct Peer {
    _tree: ProcessTree,
    _child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next: u64,
}

impl Peer {
    async fn send(&mut self, frame: Value) -> Result<()> {
        self.input
            .write_all(format!("{frame}\n").as_bytes())
            .await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params,"id":id}))
            .await?;
        const LIMIT: u64 = 8 * 1024 * 1024;
        loop {
            let mut line = Vec::new();
            let n = (&mut self.output)
                .take(LIMIT)
                .read_until(b'\n', &mut line)
                .await?;
            ensure!(
                n > 0 && (n as u64) < LIMIT,
                "missing or oversized MCP response"
            );
            let message: Value = serde_json::from_slice(&line)?;
            ensure!(message["jsonrpc"] == "2.0", "invalid MCP frame");
            if let Some(method) = message["method"].as_str() {
                if let Some(id) = message.get("id") {
                    let reply = if method == "ping" {
                        json!({"jsonrpc":"2.0","id":id,"result":{}})
                    } else {
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})
                    };
                    self.send(reply).await?;
                }
                continue;
            }
            ensure!(
                message["id"] == id && message["result"].is_object(),
                "MCP request failed"
            );
            return Ok(message["result"].clone());
        }
    }

    async fn start(server: &Server, cwd: &Path, policy: &Policy) -> Result<Option<Self>> {
        let vars = server
            .env
            .iter()
            .map(|v| (v.name.as_str(), v.value.as_str()))
            .collect::<Vec<_>>();
        let mut child = sandbox::command_with_env(policy, cwd, &server.command, &vars)?
            .args(&server.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut peer = Self {
            _tree: ProcessTree::of(&child),
            input: child
                .stdin
                .take()
                .ok_or_else(|| anyhow!("MCP stdin unavailable"))?,
            output: BufReader::new(
                child
                    .stdout
                    .take()
                    .ok_or_else(|| anyhow!("MCP stdout unavailable"))?,
            ),
            _child: child,
            next: 0,
        };
        let hello = peer
            .request(
                "initialize",
                json!({
                    "protocolVersion":"2025-11-25","capabilities":{},
                    "clientInfo":{"name":"sakana","version":crate::update::VERSION}
                }),
            )
            .await?;
        ensure!(
            matches!(
                hello["protocolVersion"].as_str(),
                Some("2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05")
            ),
            "invalid MCP handshake"
        );
        peer.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        Ok(hello["capabilities"]["tools"].is_object().then_some(peer))
    }
}

fn tool(peer: Arc<Mutex<Option<Peer>>>, name: String) -> Arc<ToolImpl> {
    ToolImpl::from_async_fn(move |args| {
        let peer = Arc::clone(&peer);
        let params = json!({"name":name,"arguments":args.args()});
        async move {
            let mut slot = tokio::select! {
                () = args.cancel().cancelled() => anyhow::bail!("cancelled"),
                slot = peer.lock() => slot,
            };
            // A cancelled call drops the whole tree. No stale response can reach another call.
            let mut client = slot
                .take()
                .ok_or_else(|| anyhow!("MCP server disconnected"))?;
            let result = tokio::select! {
                biased;
                () = args.cancel().cancelled() => anyhow::bail!("cancelled"),
                reply = timeout(Duration::from_secs(120),client.request("tools/call",params)) =>
                    reply.map_err(|_| anyhow!("MCP tool timed out"))?
                        .map_err(|_| anyhow!("MCP tool call failed"))?,
            };
            *slot = Some(client);
            let mut output = ToolOutput::text(result["content"].to_string());
            if result["isError"] == true {
                output.exit_code = Some(1);
            }
            Ok(output)
        }
    })
}

async fn discover(servers: Vec<Server>, cwd: &Path, policy: &Policy) -> Result<Arc<ToolRegistry>> {
    let mut registry = ToolRegistry::with_standard_tools();
    let mut catalog_bytes = 0;
    for server in servers {
        let Some(mut peer) = Peer::start(&server, cwd, policy).await? else {
            continue;
        };
        let mut tools = Vec::new();
        let mut params = json!({});
        loop {
            let page = peer.request("tools/list", params).await?;
            catalog_bytes += serde_json::to_vec(&page)?.len();
            ensure!(catalog_bytes <= 4 * 1024 * 1024, "oversized MCP catalog");
            let listed = page["tools"]
                .as_array()
                .ok_or_else(|| anyhow!("invalid MCP list"))?;
            ensure!(tools.len() + listed.len() <= 128, "too many MCP tools");
            tools.extend(listed.iter().cloned());
            let Some(cursor) = page["nextCursor"].as_str() else {
                break;
            };
            ensure!(!listed.is_empty(), "invalid MCP page");
            params = json!({"cursor":cursor});
        }
        let peer = Arc::new(Mutex::new(Some(peer)));
        let module = Arc::new(ModuleSpec::new(
            &format!("@mcp/{}", server.name),
            &server.name,
            "MCP",
            true,
        ));
        for entry in tools {
            let name = entry["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| anyhow!("missing tool name"))?;
            let wire: String = format!("mcp__{}__{name}", server.name)
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            ensure!(!registry.contains(&wire), "duplicate tool name");
            let mut schema = entry["inputSchema"].clone();
            if let Some(properties) = schema["properties"].as_object_mut() {
                for value in properties.values_mut().filter_map(Value::as_object_mut) {
                    value.entry("description").or_insert(json!(""));
                }
            }
            let spec = ToolSpec::function(
                wire,
                entry["description"].as_str().unwrap_or(name).to_owned(),
                schema,
            )
            .ok_or_else(|| anyhow!("unsupported MCP tool schema"))?;
            registry.register(
                &module,
                spec,
                tool(Arc::clone(&peer), name.to_owned()),
                vec![
                    ToolCapability::ProcessExec,
                    ToolCapability::FsRead,
                    ToolCapability::FsWrite,
                    ToolCapability::Network,
                ],
            );
        }
    }
    Ok(Arc::new(registry))
}

pub(super) async fn connect(
    servers: Vec<Server>,
    cwd: &Path,
    policy: &Policy,
) -> RpcResult<Arc<ToolRegistry>> {
    // Do not include server arguments, environment, stderr or raw responses in diagnostics.
    timeout(Duration::from_secs(15), discover(servers, cwd, policy))
        .await
        .map_err(|_| Error::internal("MCP startup timed out"))?
        .map_err(|_| Error::internal("Could not start sandboxed stdio MCP tools"))
}
