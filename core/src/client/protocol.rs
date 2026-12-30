//! Type definitions for LLM server communication protocol.
//!
//! This module is for DTOs for communication between the sakanacode client and
//! an LLM server (typically Fugu). All data types defined in this module is
//! expected to be serializable to JSON.

use std::sync::LazyLock;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::constants::tool::VALID_TOOL_NAME_REGEX;
use crate::middleware::ToolDefinitionSummary;

/// JSON Schema accepts either one type or a union of types, such as string/null.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum ParamType {
    Single(String),
    Multiple(Vec<String>),
}

/// Descriptor of a param for a tool.
///
/// This DTO is designed to be consistent with tool definition in OpenAI
/// Responses API.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ParamProperty {
    #[serde(rename = "type")]
    ty: ParamType,
    description: String,
    /// Any further JSON-schema keywords (`enum`, `items`, …), carried through
    /// verbatim so a tool can declare the exact schema its model was trained
    /// on without this DTO having to name every keyword.
    #[serde(flatten)]
    extra: IndexMap<String, Value>,
}

/// Descriptor of a set of parameters for a tool.
///
/// This DTO is designed to be consistent with tool definition in OpenAI
/// Responses API.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ParamsSpec {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    properties: IndexMap<String, ParamProperty>,
    #[serde(default)]
    required: Vec<String>,
}

/// Descriptor of a function tool.
///
/// This DTO is designed to be consistent with tool definition in OpenAI
/// Responses API.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FunctionToolSpec {
    name: String,
    description: String,
    parameters: ParamsSpec,
}

/// Tool specification.
///
/// This DTO is designed to be consistent with tool definition in OpenAI
/// Responses API.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ToolSpec {
    Function(FunctionToolSpec),
}

impl ToolSpec {
    /// Construct a function tool specification from its name, description, and JSON Schema parameters.
    pub(crate) fn function<P: Serialize>(
        name: String,
        description: String,
        parameters: P,
    ) -> Option<Self> {
        static VALID_TOOL_NAME: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(VALID_TOOL_NAME_REGEX)
                .expect("internal error: VALID_TOOL_NAME_REGEX must be a valid regexp.")
        });
        if !VALID_TOOL_NAME.is_match(&name) {
            return None;
        }
        let value = serde_json::to_value(parameters).ok()?;
        let parameters: ParamsSpec = serde_json::from_value(value).ok()?;
        if parameters.kind != "object" {
            return None;
        }
        Some(Self::Function(FunctionToolSpec {
            name,
            description,
            parameters,
        }))
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Function(f) => &f.name,
        }
    }

    pub fn description(&self) -> &str {
        match self {
            Self::Function(f) => &f.description,
        }
    }

    /// Extract summary for middleware invocation.
    pub(crate) fn to_summary(&self) -> ToolDefinitionSummary {
        ToolDefinitionSummary::new(self.name())
    }

    /// Convert to [`Value`] that can be used for OpenAI Responses API call.
    ///
    /// The JSON for each function tool includes `"strict": false`.
    pub fn to_json_value(&self) -> Value {
        let mut value = serde_json::to_value(self).expect("json serialization should not fail");
        // Without `strict`, the API can enable strict mode and require all
        // optional arguments.
        value["strict"] = Value::Bool(false);
        value
    }
}

/// Tool call specification emitted from an LLM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

/// Tool call specification emitted from an LLM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// JSON-encoded arguments string, as emitted by the model.
    pub arguments: String,
}

/// Token accounting from the API.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Size of input tokens
    #[serde(default)]
    pub prompt_tokens: u64,
    /// The number of tokens generated.
    #[serde(default)]
    pub completion_tokens: u64,
    /// The number of all tokens communicated.
    #[serde(default)]
    pub total_tokens: u64,
    /// The number of cached tokens.
    ///
    /// 0 when the server doesn't report it.
    #[serde(default)]
    pub cached_prompt_tokens: u64,
}
