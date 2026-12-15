use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use super::protocol::{ToolCall, Usage};
use crate::protocol::{Attachment, UserInputPayload};
use crate::tools::media::ToolOutputAttachment;

/// One message in the conversation.
#[derive(Clone, Debug, Default, Serialize, Deserialize, TS)]
#[ts(export, optional_fields = nullable)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Images a tool produced, as typed attachments (origin call id, audit
    /// metadata, and the live bytes). Distinct from `attachments` (the user's
    /// own files): only tool attachments are subject to live-memory retention,
    /// and each carries the metadata that IS persisted for audit while its bytes
    /// are not. Lowered into provider image parts at the request boundary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(skip)]
    pub tool_output_attachments: Vec<ToolOutputAttachment>,
    /// What the user attached (a user message). Other files are named in the
    /// text; images are loaded when a model request is built.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(skip)]
    pub attachments: Vec<Attachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable, type = "Array<unknown>")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// A shell tool's exit code (a tool message). Not sent to the model: the
    /// output already says how the command ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub exit_code: Option<i32>,
    /// Exact output items returned by the Responses API.
    ///
    /// Replaying these keeps reasoning and function-call context intact
    /// across manually managed turns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(skip)]
    pub response_items: Vec<Value>,
    /// The provider's id for the response this assistant message came from.
    /// Feedback rates the last one in a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub response_id: Option<String>,
    /// Author sub-agent id of this message.
    ///
    /// `None` on a `user` message means that the user wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(skip)]
    pub author: Option<String>,
    /// The user sent this message as a slash command (see
    /// [`UserInputPayload`]), so middleware can expand it. Kept in the
    /// transcript, so a resumed session still knows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(skip)]
    pub is_cmd: bool,
}

impl Message {
    pub fn system<S: Into<String>>(content: S) -> Self {
        Self::text("system", content)
    }

    pub fn user<S: Into<String>>(content: S) -> Self {
        Self::text("user", content)
    }

    pub fn assistant<S: Into<String>>(content: S) -> Self {
        Self::text("assistant", content)
    }

    pub fn sub_agent<S: Into<String>, T: Into<String>>(content: S, author: T) -> Self {
        Self::text("user", content).with_author(Some(author.into()))
    }

    /// Tell whether the user wrote this message, rather than a sub-agent.
    ///
    /// A sub-agent's report reaches its parent model as a `user` message, so
    /// the role alone cannot tell it apart from what the user typed.
    pub fn is_user_input(&self) -> bool {
        self.role == "user" && self.author.is_none()
    }

    pub fn user_from_input(input: &UserInputPayload) -> Self {
        Self {
            role: "user".into(),
            content: Some(input.text().to_owned()),
            tool_output_attachments: Vec::new(),
            attachments: input.attachments().to_owned(),
            tool_calls: None,
            tool_call_id: None,
            exit_code: None,
            response_items: Vec::new(),
            response_id: None,
            author: None,
            is_cmd: input.is_cmd(),
        }
    }

    pub fn tool_result<I: Into<String>, C: Into<String>>(tool_call_id: I, content: C) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_output_attachments: Vec::new(),
            attachments: Vec::new(),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            exit_code: None,
            response_items: Vec::new(),
            response_id: None,
            author: None,
            is_cmd: false,
        }
    }

    fn text<S: Into<String>>(role: &str, content: S) -> Self {
        Self {
            role: role.into(),
            content: Some(content.into()),
            tool_output_attachments: Vec::new(),
            attachments: Vec::new(),
            tool_calls: None,
            tool_call_id: None,
            exit_code: None,
            response_items: Vec::new(),
            response_id: None,
            author: None,
            is_cmd: false,
        }
    }

    pub fn with_role<S: Into<String>>(mut self, role: S) -> Self {
        self.role = role.into();
        self
    }

    pub fn with_content<S: Into<String>>(mut self, content: S) -> Self {
        self.content = Some(content.into());
        self
    }

    pub fn with_tool_calls<I>(mut self, tool_calls: I) -> Self
    where
        I: IntoIterator<Item = ToolCall>,
    {
        self.tool_calls = Some(tool_calls.into_iter().collect());
        self
    }

    pub fn with_response_items<I>(mut self, response_items: I) -> Self
    where
        I: IntoIterator<Item = Value>,
    {
        self.response_items = response_items.into_iter().collect();
        self
    }

    pub fn with_response_id(mut self, response_id: Option<String>) -> Self {
        self.response_id = response_id;
        self
    }

    pub fn with_author<S: Into<String>>(mut self, author: Option<S>) -> Self {
        self.author = author.map(Into::into);
        self
    }

    /// Convert one transcript message to Responses API input items.
    pub(crate) fn to_response_items(&self) -> Vec<Value> {
        if !self.response_items.is_empty() {
            // if this message is an LLM response, `respons_items` must be prefilled.
            let mut items = self.response_items.clone();
            for item in &mut items {
                // The provider rejects a request echoing a malformed call; the
                // call's tool result already reports the raw arguments.
                let malformed = item["type"] == "function_call"
                    && item["arguments"]
                        .as_str()
                        .is_some_and(|args| serde_json::from_str::<Value>(args).is_err());
                if malformed {
                    item["arguments"] = "{}".into();
                }
            }
            return items;
        }
        // if this message is not an LLM message (or an LLM message rewritten
        // by a middleware), we need to reconstruct JSON ourselves from the
        // original data, as below.
        if self.role == "tool" {
            return vec![serde_json::json!({
                "type": "function_call_output",
                "call_id": self.tool_call_id,
                "output": self.content.as_deref().unwrap_or_default(),
            })];
        }
        let mut items = Vec::new();
        // The request boundary is where tool media is lowered into provider
        // image parts: the user's attachments and tool attachments (whose
        // `data_url` is live-only) contribute the image URLs, skipping any that
        // were not loaded, or dropped on resume or by retention.
        let image_urls: Vec<&str> = self
            .attachments
            .iter()
            .map(|attachment| attachment.data_url.as_str())
            .chain(
                self.tool_output_attachments
                    .iter()
                    .map(|attachment| attachment.data_url.as_str()),
            )
            .filter(|url| !url.is_empty())
            .collect();
        if image_urls.is_empty() {
            if let Some(content) = &self.content {
                // A `user` message must not be empty or whitespace-only — the
                // API rejects the whole request. This happens after a resume:
                // image bytes are `#[serde(skip)]` (too big to persist), so an
                // image-carrier message is replayed as text only, and an old
                // transcript can hold one with empty text. Drop it rather than
                // send invalid content. Other roles keep their behavior.
                if self.role != "user" || !content.trim().is_empty() {
                    items.push(serde_json::json!({ "role": self.role, "content": content }));
                }
            }
        } else {
            let mut parts: Vec<Value> = Vec::new();
            if let Some(text) = &self.content {
                if !text.is_empty() {
                    parts.push(serde_json::json!({ "type": "input_text", "text": text }));
                }
            }
            for url in image_urls {
                parts.push(serde_json::json!({ "type": "input_image", "image_url": url }));
            }
            items.push(serde_json::json!({ "role": self.role, "content": parts }));
        }
        if let Some(tool_calls) = &self.tool_calls {
            items.extend(tool_calls.iter().map(|call| {
                serde_json::json!({
                    "type": "function_call",
                    "call_id": call.id,
                    "name": call.function.name,
                    "arguments": call.function.arguments,
                })
            }));
        }
        items
    }
}

/// A completed streamed reply
///
/// the assembled assistant message plus the token usage
/// the API reported (present only when the server includes it).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reply {
    message: Message,
    usage: Option<Usage>,
    /// Refusal deltas also populate message content for ordinary turns.
    #[serde(skip)]
    pub(crate) refused: bool,
}

impl Reply {
    /// Construct [`StreamReply`] with consuming the parts.
    pub const fn from_parts(message: Message, usage: Option<Usage>) -> Self {
        Self {
            message,
            usage,
            refused: false,
        }
    }

    /// Construct empty reply.
    pub fn cancelled_empty() -> Self {
        Self::from_parts(Message::assistant(""), None)
    }

    pub const fn message(&self) -> &Message {
        &self.message
    }

    pub const fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::protocol::FunctionCall;

    /// A slash command stays marked as one through the transcript, while an
    /// ordinary message is written without the flag at all.
    #[test]
    fn user_input_keeps_its_command_flag_through_the_transcript() {
        let command =
            Message::user_from_input(&UserInputPayload::new("/demo now").with_is_cmd(true));
        let json = serde_json::to_value(&command).unwrap();
        assert_eq!(json["is_cmd"], true);
        let restored: Message = serde_json::from_value(json).unwrap();
        assert!(restored.is_cmd);

        let prompt = Message::user_from_input(&UserInputPayload::new("hello"));
        let json = serde_json::to_value(&prompt).unwrap();
        assert!(json.get("is_cmd").is_none(), "{json}");
        assert!(!serde_json::from_value::<Message>(json).unwrap().is_cmd);
    }

    /// An attached image whose bytes were loaded for a request.
    fn image(data_url: &str) -> Attachment {
        Attachment {
            name: "shot.png".into(),
            mime: "image/png".into(),
            size: 1,
            sha256: String::new(),
            path: None,
            data_url: data_url.into(),
        }
    }

    #[test]
    fn message_with_images_serializes_to_content_parts() {
        let mut m = Message::user("look");
        m.attachments = vec![image("data:image/png;base64,AA")];
        let wire = m.to_response_items().remove(0);
        assert_eq!(wire["role"], "user");
        let parts = wire["content"]
            .as_array()
            .expect("content is a parts array");
        assert_eq!(parts[0]["type"], "input_text");
        assert_eq!(parts[0]["text"], "look");
        assert_eq!(parts[1]["type"], "input_image");
        assert_eq!(parts[1]["image_url"], "data:image/png;base64,AA");
    }

    #[test]
    fn message_without_images_serializes_as_string_content() {
        let wire = Message::user("just text").to_response_items().remove(0);
        assert_eq!(wire["content"], "just text");
    }

    /// An empty (or whitespace-only) user message produces no wire item, so a
    /// resumed transcript that holds an image-carrier message stripped of its
    /// (unpersisted) image never sends `content: ""` — the API rejects that.
    #[test]
    fn empty_user_message_is_dropped_from_the_wire() {
        assert!(Message::user("").to_response_items().is_empty());
        assert!(Message::user("   ").to_response_items().is_empty());
        // A user message that still carries its image is unaffected.
        let mut with_image = Message::user("");
        with_image.attachments = vec![image("data:image/png;base64,AAAA")];
        let wire = with_image.to_response_items();
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0]["content"][0]["type"], "input_image");
    }

    #[test]
    fn rewritten_tool_call_serializes_as_responses_function_call() {
        let message = Message::assistant("Persona A").with_tool_calls([ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "continue".into(),
                arguments: r#"{"reason":"continue"}"#.into(),
            },
        }]);

        let items = message.to_response_items();
        assert_eq!(items[0]["role"], "assistant");
        assert_eq!(items[1]["type"], "function_call");
        assert_eq!(items[1]["call_id"], "call_1");
        assert_eq!(items[1]["name"], "continue");
        assert_eq!(items[1]["arguments"], r#"{"reason":"continue"}"#);

        let output = Message::tool_result("call_1", "continued").to_response_items();
        assert_eq!(output[0]["type"], "function_call_output");
        assert_eq!(output[0]["call_id"], items[1]["call_id"]);
    }

    #[test]
    fn malformed_call_arguments_are_echoed_as_an_empty_object() {
        let reply = Message::assistant("").with_response_items([
            serde_json::json!({"type": "function_call", "arguments": r#"{"cmd":"ls"#}),
            serde_json::json!({"type": "function_call", "arguments": r#"{"cmd":"ls"}"#}),
        ]);
        let items = reply.to_response_items();
        assert_eq!(items[0]["arguments"], "{}");
        assert_eq!(items[1]["arguments"], r#"{"cmd":"ls"}"#);
    }

    #[test]
    fn tool_result_becomes_function_call_output() {
        let wire = Message::tool_result("call_7", "ok")
            .to_response_items()
            .remove(0);
        assert_eq!(wire["type"], "function_call_output");
        assert_eq!(wire["call_id"], "call_7");
        assert_eq!(wire["output"], "ok");
    }
}
