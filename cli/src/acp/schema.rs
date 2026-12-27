//! The ACP v1 messages this frontend reads and writes.
//!
//! Readers keep only the fields they act on and ignore the rest, so a client
//! that sends a newer field is still served.

use serde::Deserialize;
use serde::Serialize;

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

/// The name and version of one side of the connection.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Implementation {
    pub(super) name: &'static str,
    pub(super) title: &'static str,
    pub(super) version: &'static str,
}
