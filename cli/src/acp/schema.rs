//! The ACP v1 messages this frontend reads and writes.
//!
//! Readers keep only the fields they act on and ignore the rest, so a client
//! that sends a newer field is still served.

use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// The one protocol version served.
pub(super) const PROTOCOL_VERSION: u16 = 1;

/// `initialize` params.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InitializeParams {
    /// The latest version the client speaks.
    pub(super) protocol_version: u16,
}

/// `initialize` result.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InitializeResult {
    pub(super) protocol_version: u16,
    pub(super) agent_capabilities: AgentCapabilities,
    pub(super) agent_info: Implementation,
    /// Empty: signing in happens outside the connection, with `sakana login`.
    pub(super) auth_methods: [(); 0],
}

/// What the client may ask of this agent.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AgentCapabilities {
    /// Whether `session/load` replays a session's history.
    pub(super) load_session: bool,
    pub(super) prompt_capabilities: PromptCapabilities,
    pub(super) mcp_capabilities: McpCapabilities,
    pub(super) session_capabilities: SessionCapabilities,
}

/// The content a prompt may carry besides text and resource links.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptCapabilities {
    pub(super) image: bool,
    pub(super) audio: bool,
    pub(super) embedded_context: bool,
}

/// The MCP transports served besides stdio.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct McpCapabilities {
    pub(super) http: bool,
    pub(super) sse: bool,
}

/// The optional session methods served; a present member is a served one.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct SessionCapabilities {
    pub(super) resume: Empty,
}

/// An object with no members.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct Empty {}

/// The name and version of one side of the connection.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Implementation {
    pub(super) name: &'static str,
    pub(super) title: &'static str,
    pub(super) version: &'static str,
}

/// `session/new` params.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NewSessionParams {
    pub(super) cwd: PathBuf,
    #[serde(default)]
    pub(super) mcp_servers: Vec<McpServer>,
    #[serde(default)]
    pub(super) additional_directories: Vec<PathBuf>,
    /// Instructions the client wants added to or put in place of the agent's.
    #[serde(default)]
    pub(super) system_prompt: Option<Value>,
}

/// `session/new` result.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NewSessionResult {
    pub(super) session_id: String,
}

/// `session/resume` params.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ResumeSessionParams {
    pub(super) session_id: String,
    pub(super) cwd: PathBuf,
    #[serde(default)]
    pub(super) mcp_servers: Vec<McpServer>,
    #[serde(default)]
    pub(super) additional_directories: Vec<PathBuf>,
    /// Instructions the client wants added to or put in place of the agent's.
    #[serde(default)]
    pub(super) system_prompt: Option<Value>,
}

/// An MCP server the client asks the agent to connect to.
///
/// Only the name is read; how to reach the server is not kept.
#[derive(Clone, Debug, Deserialize)]
pub(super) struct McpServer {
    pub(super) name: String,
}

/// `session/prompt` params.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PromptParams {
    pub(super) session_id: String,
    pub(super) prompt: Vec<ContentBlock>,
}

/// One piece of a prompt.
///
/// Only the kinds every agent serves are read; the others need a prompt
/// capability this agent does not offer.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ContentBlock {
    Text {
        text: String,
    },
    /// A file or page the prompt points at without carrying it.
    ResourceLink {
        uri: String,
    },
}

/// `session/cancel` params.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CancelParams {
    pub(super) session_id: String,
}
