use std::collections::BTreeMap;

use serde_json::Value;

use crate::client::LlmStreamHandler;

use super::error::LlmError;
use super::message::{Message, Reply};
use super::protocol::{FunctionCall, ToolCall, Usage};

/// Assembles a streamed assistant message from SSE `data:` lines.
pub struct StreamAccumulator<H> {
    handler: H,
    content: String,
    tool_calls: BTreeMap<usize, ToolCallAccum>,
    output_items: BTreeMap<usize, Value>,
    response_id: Option<String>,
    usage: Option<Usage>,
    error: Option<LlmError>,
    completed: bool,
    reasoning: Vec<(String, u32, String)>,
}

impl<H> StreamAccumulator<H>
where
    H: LlmStreamHandler,
{
    pub const fn new(handler: H) -> Self {
        Self {
            handler,
            content: String::new(),
            tool_calls: BTreeMap::new(),
            output_items: BTreeMap::new(),
            response_id: None,
            usage: None,
            error: None,
            completed: false,
            reasoning: Vec::new(),
        }
    }

    /// Ingest one raw SSE line. Returns `true` when the stream is done (`[DONE]`).
    #[allow(clippy::too_many_lines, reason = "it's actually complicated")]
    pub fn ingest(&mut self, line: &str) -> bool {
        let Some(data) = line.trim().strip_prefix("data:") else {
            return false;
        };
        let data = data.trim();
        if data == "[DONE]" {
            self.completed = true;
            return true;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return false;
        };

        if event.get("type").is_none() {
            log::warn!("legacy chat-completion event is no longer supported");
            return false;
        }
        if let Some(id) = event.pointer("/response/id").and_then(Value::as_str) {
            self.response_id = Some(id.to_owned());
        }

        match event.get("type").and_then(Value::as_str) {
            Some("response.output_text.delta" | "response.refusal.delta") => {
                if let Some(text) = event.get("delta").and_then(Value::as_str) {
                    if !text.is_empty() {
                        self.content.push_str(text);
                        if self.handler.on_message_delta(text).is_err() {
                            return false;
                        }
                    }
                }
            }
            Some("response.reasoning_summary_text.delta") => {
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        let item_id = event
                            .get("item_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let summary_index = event
                            .get("summary_index")
                            .and_then(Value::as_u64)
                            .and_then(|index| u32::try_from(index).ok())
                            .unwrap_or(0);
                        self.reasoning
                            .push((item_id.clone(), summary_index, delta.to_owned()));
                        if self
                            .handler
                            .on_reasoning_delta(&item_id, summary_index, delta)
                            .is_err()
                        {
                            return false;
                        }
                    }
                }
            }
            Some("response.output_item.added") => {
                let index = event_index(&event);
                if let Some(item) = event.get("item") {
                    self.seed_function_call(index, item);
                    if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
                        self.emit_web_search_call(&event, Some(item), "in_progress");
                    }
                }
            }
            Some("response.function_call_arguments.delta") => {
                let acc = self.tool_calls.entry(event_index(&event)).or_default();
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    acc.arguments.push_str(delta);
                }
            }
            Some("response.output_item.done") => {
                let index = event_index(&event);
                if let Some(item) = event.get("item") {
                    self.seed_function_call(index, item);
                    if item.get("type").and_then(Value::as_str) == Some("web_search_call") {
                        self.emit_web_search_call(&event, Some(item), "completed");
                    }
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        if let Some(args) = item.get("arguments").and_then(Value::as_str) {
                            self.tool_calls.entry(index).or_default().arguments = args.to_owned();
                        }
                    }
                    self.output_items.insert(index, item.clone());
                }
            }
            Some(kind) if kind.starts_with("response.web_search_call.") => {
                let status = kind.trim_start_matches("response.web_search_call.");
                self.emit_web_search_call(&event, None, status);
            }
            Some("response.completed") => {
                self.usage = event.pointer("/response/usage").and_then(response_usage);
                self.completed = true;
                return true;
            }
            Some("response.failed" | "error") => {
                self.error = Some(response_error(&event));
                return true;
            }
            Some("response.incomplete") => {
                self.error = Some(incomplete_error(&event));
                return true;
            }
            _ => {}
        }
        false
    }

    fn seed_function_call(&mut self, index: usize, item: &Value) {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        let acc = self.tool_calls.entry(index).or_default();
        if let Some(id) = item.get("call_id").and_then(Value::as_str) {
            acc.id = id.to_owned();
        }
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            acc.name = name.to_owned();
        }
    }

    /// Forward a provider web search update with its item identity and available action.
    fn emit_web_search_call(&mut self, event: &Value, item: Option<&Value>, fallback: &str) {
        let Some(item_id) = item
            .and_then(|item| item.get("id"))
            .or_else(|| event.get("item_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let output_index = event
            .get("output_index")
            .and_then(Value::as_u64)
            .and_then(|index| u32::try_from(index).ok())
            .unwrap_or(0);
        let status = item
            .and_then(|item| item.get("status"))
            .and_then(Value::as_str)
            .unwrap_or(fallback);
        let action = item.and_then(|item| item.get("action"));
        let _ = self
            .handler
            .on_web_search_call(item_id, output_index, status, action);
    }

    /// Finish into the assembled reply (message + reported usage).
    ///
    /// A stream cut off before its terminal event keeps only the text.
    pub fn into_reply(mut self) -> Reply {
        if !self.completed {
            // Providers can reject a replayed partial call, and any completed item
            // would be sent instead of the text.
            self.tool_calls.clear();
            self.output_items.clear();
        }
        let usage = self.usage;
        Reply::from_parts(self.into_message(), usage)
    }

    pub fn into_message(self) -> Message {
        let tool_calls: Vec<ToolCall> = self
            .tool_calls
            .into_values()
            .map(|a| ToolCall {
                id: a.id,
                kind: "function".into(),
                function: FunctionCall {
                    name: a.name,
                    arguments: a.arguments,
                },
            })
            .collect();
        let mut ret = Message::default()
            .with_role("assistant")
            .with_response_items(self.output_items.into_values())
            .with_response_id(self.response_id);
        if !self.content.is_empty() {
            ret = ret.with_content(self.content);
        }
        if !tool_calls.is_empty() {
            ret = ret.with_tool_calls(tool_calls);
        }
        ret
    }

    pub const fn take_error(&mut self) -> Option<LlmError> {
        self.error.take()
    }

    /// Did the stream reach a terminal event (`response.completed` or
    /// `[DONE]`)? A stream that ends without one was cut off mid-response.
    pub const fn is_complete(&self) -> bool {
        self.completed
    }
}

fn event_index(event: &Value) -> usize {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

fn response_usage(value: &Value) -> Option<Usage> {
    Some(Usage {
        prompt_tokens: value.get("input_tokens")?.as_u64()?,
        completion_tokens: value.get("output_tokens")?.as_u64()?,
        total_tokens: value.get("total_tokens")?.as_u64()?,
        cached_prompt_tokens: value
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

/// `response.incomplete` reports its cause in `incomplete_details.reason`;
/// carried as the error code so deterministic cutoffs (`max_output_tokens`,
/// `content_filter`) are not retried.
fn incomplete_error(event: &Value) -> LlmError {
    let reason = event
        .pointer("/response/incomplete_details/reason")
        .and_then(Value::as_str);
    let message = reason.map_or_else(
        || event.to_string(),
        |reason| format!("response incomplete: {reason}"),
    );
    LlmError::from_api_error(reason.map(str::to_owned), message)
}

fn response_error(event: &Value) -> LlmError {
    let code = event
        .pointer("/response/error/code")
        .or_else(|| event.pointer("/error/code"))
        .or_else(|| event.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let message = event
        .pointer("/response/error/message")
        .or_else(|| event.pointer("/error/message"))
        .or_else(|| event.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| event.to_string(), str::to_owned);
    LlmError::from_api_error(code, message)
}

#[derive(Clone, Debug, Default)]
struct ToolCallAccum {
    id: String,
    name: String,
    arguments: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::client::NullHandler;
    use crate::retry::MaybeRetryable;

    /// `response.incomplete` carries its cause in `incomplete_details.reason`,
    /// not an error code; the reason must reach the error so deterministic
    /// cutoffs (output cap, content filter) are not retried.
    #[test]
    fn incomplete_reason_becomes_the_error_code() {
        let mut acc = StreamAccumulator::new(NullHandler);
        assert!(acc.ingest(
            r#"data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        ));
        let err = acc.take_error().expect("incomplete is an error");
        assert!(matches!(
            &err,
            LlmError::Api { code: Some(code), .. } if code == "max_output_tokens"
        ));
        assert!(!err.is_retryable());
    }

    #[test]
    fn ingest_reports_done_on_sentinel() {
        let mut acc = StreamAccumulator::new(NullHandler);
        assert!(acc.ingest("data: [DONE]"));
        assert!(!acc.ingest("data: {\"type\":\"response.created\"}"));
    }

    #[test]
    fn ingest_ignores_non_data_and_malformed_lines() {
        let mut acc = StreamAccumulator::new(NullHandler);
        assert!(!acc.ingest(""));
        assert!(!acc.ingest(": comment"));
        assert!(!acc.ingest("data: {not json"));
        assert!(acc.into_message().content.is_none());
    }

    #[test]
    fn ingest_assembles_tool_call_from_fragments() {
        let mut acc = StreamAccumulator::new(NullHandler);
        // call_id + name arrive first, arguments stream in pieces at output index 0.
        acc.ingest(r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"bash","arguments":""}}"#);
        acc.ingest(r#"data: {"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"comm"}"#);
        acc.ingest(r#"data: {"type":"response.function_call_arguments.delta","output_index":0,"delta":"and\":\"ls\"}"}"#);

        let msg = acc.into_message();
        let calls = msg.tool_calls.expect("tool_calls present");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].kind, "function");
        assert_eq!(calls[0].function.name, "bash");
        assert_eq!(calls[0].function.arguments, r#"{"command":"ls"}"#);
    }

    #[test]
    fn ingest_captures_usage_from_final_choiceless_chunk() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.output_text.delta","delta":"hi"}"#);
        assert!(acc.ingest(
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}}"#,
        ));
        let reply = acc.into_reply();
        assert_eq!(reply.message().content.as_deref(), Some("hi"));
        let usage = reply.usage().expect("usage present");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.total_tokens, 12);
        assert_eq!(usage.cached_prompt_tokens, 0, "absent details default to 0");
    }

    /// Cached tokens are reported by the Responses API under
    /// `input_tokens_details.cached_tokens`.
    #[test]
    fn ingest_captures_cached_tokens() {
        let mut acc = StreamAccumulator::new(NullHandler);
        assert!(acc.ingest(
            r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":7},"output_tokens":2,"total_tokens":12}}}"#,
        ));
        assert_eq!(acc.into_reply().usage().unwrap().cached_prompt_tokens, 7);
    }

    #[test]
    fn into_reply_has_no_usage_when_server_omits_it() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.output_text.delta","delta":"x"}"#);
        assert!(acc.into_reply().usage().is_none());
    }

    #[test]
    fn into_reply_keeps_only_the_text_of_an_interrupted_stream() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[]}}"#);
        acc.ingest(
            r#"data: {"type":"response.output_text.delta","output_index":1,"delta":"Writing it."}"#,
        );
        acc.ingest(r#"data: {"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","call_id":"call_1","name":"bash","arguments":""}}"#);
        acc.ingest(r#"data: {"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"comm"}"#);

        let reply = acc.into_reply();
        assert_eq!(
            reply.message().to_response_items(),
            [serde_json::json!({ "role": "assistant", "content": "Writing it." })]
        );
    }

    #[test]
    fn ingest_keeps_parallel_tool_calls_separate_by_index() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"a","name":"read_file","arguments":"{}"}}"#);
        acc.ingest(r#"data: {"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"b","name":"bash","arguments":"{}"}}"#);

        let calls = acc.into_message().tool_calls.unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "a");
        assert_eq!(calls[1].id, "b");
    }

    #[test]
    fn response_id_is_taken_from_the_response_events() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(r#"data: {"type":"response.created","response":{"id":"resp_1"}}"#);
        assert_eq!(acc.into_message().response_id.as_deref(), Some("resp_1"));
    }

    #[test]
    fn completed_output_items_are_replayed_exactly() {
        let mut acc = StreamAccumulator::new(NullHandler);
        acc.ingest(
            r#"data: {"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[]}}"#,
        );
        let message = acc.into_message();
        assert_eq!(message.response_items[0]["id"], "rs_1");
        assert_eq!(message.to_response_items(), message.response_items);
    }
}
