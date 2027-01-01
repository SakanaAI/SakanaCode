//! One prompt turn as the client sees it: core events in, `session/update`
//! payloads out, until the turn ends.

use sakanacode_core::protocol::Event;
use sakanacode_core::protocol::EventMsg;
use serde_json::json;
use serde_json::Value;

use crate::pragma::without_pragmas;
use crate::pragma::PragmaStream;
use crate::tool_summary::summarize_args;
use crate::web_search::describe;
use crate::web_search::Search;
use crate::web_search::Searches;

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum End {
    /// The model finished its reply.
    Complete,
    /// The turn was interrupted.
    Aborted,
    /// The turn failed, with the reason.
    Failed(String),
}

/// The state of one prompt turn, from its submission to its end.
pub(super) struct Turn {
    /// Sets this turn's web searches apart from every other turn's, in this
    /// run or an earlier one of the same session.
    search_tag: String,
    /// The submission whose events are this turn's. A continuation runs
    /// under a new id, which replaces this one when it starts.
    current_id: String,
    /// The continuation a module announced, until it starts or is dropped.
    awaiting_continuation: Option<String>,
    /// The reply being streamed, with pragma comments held back.
    reply: PragmaStream,
    /// Whether the reply in flight sent any text yet.
    streamed: bool,
    searches: Searches,
    /// Numbers the web searches, which carry no call id of their own.
    search_count: usize,
}

impl Turn {
    /// A turn that follows the submission `submission_id`.
    pub(super) fn new(submission_id: String) -> Self {
        // Submission ids start over with each run, so the clock names the
        // turn instead.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            search_tag: format!("{:x}", now.as_nanos()),
            current_id: submission_id,
            awaiting_continuation: None,
            reply: PragmaStream::default(),
            streamed: false,
            searches: Searches::default(),
            search_count: 0,
        }
    }

    /// Fold one core event.
    ///
    /// # Returns
    /// The `update` payloads to send for it, in order, and how the turn ended
    /// when this event ends it.
    pub(super) fn on_event(&mut self, event: Event) -> (Vec<Value>, Option<End>) {
        let mut updates = Vec::new();
        let awaited = self.awaiting_continuation.as_deref() == Some(event.id.as_str());
        match &event.msg {
            EventMsg::AutoContinuationDropped {
                submission_id,
                interrupted,
                ..
            } => {
                if self.awaiting_continuation.as_deref() != Some(submission_id.as_str()) {
                    return (updates, None);
                }
                // The turn before it did complete; only an interrupt makes
                // the chain's end a cancellation.
                let end = if *interrupted {
                    End::Aborted
                } else {
                    End::Complete
                };
                return (updates, Some(end));
            }
            // The awaited continuation can fail before it starts a turn.
            EventMsg::Error { message, .. } if awaited => {
                return (updates, Some(End::Failed(message.clone())));
            }
            EventMsg::TurnStarted if awaited => {
                self.current_id.clone_from(&event.id);
                self.awaiting_continuation = None;
            }
            _ => {}
        }
        // Another submission's events (a sub-agent's, a module's) are not
        // this turn's output.
        if event.id != self.current_id {
            return (updates, None);
        }

        let settled = match &event.msg {
            EventMsg::WebSearchCall {
                item_id,
                status,
                action,
                ..
            } => self
                .searches
                .on_event(item_id, status, action.clone())
                .1
                .into_iter()
                .collect(),
            EventMsg::AgentMessageDelta { .. } => self.searches.on_text(),
            EventMsg::AgentMessage { .. } | EventMsg::TurnAborted | EventMsg::Error { .. } => {
                self.searches.finish()
            }
            _ => Vec::new(),
        };
        for search in settled {
            self.search_count += 1;
            let id = format!("web-search-{}-{}", self.search_tag, self.search_count);
            updates.push(web_search(&id, &search));
        }

        let end = match event.msg {
            EventMsg::AgentMessageDelta { delta } => {
                let ready = self.reply.push(&delta);
                self.streamed |= push_text(&mut updates, &ready);
                None
            }
            EventMsg::AgentMessage { text, .. } => {
                let rest = self.reply.finish();
                // A reply that never streamed (a module wrote it) arrives
                // whole here.
                let rest = if self.streamed {
                    rest
                } else {
                    without_pragmas(&text)
                };
                push_text(&mut updates, &rest);
                self.streamed = false;
                None
            }
            EventMsg::ReasoningSummaryDelta { delta, .. } => {
                updates.push(chunk("agent_thought_chunk", &delta));
                None
            }
            EventMsg::ToolCallBegin {
                call_id,
                tool,
                args,
            } => {
                updates.push(tool_call(&call_id, &tool, &args));
                None
            }
            EventMsg::ToolCallEnd {
                call_id,
                output,
                exit_code,
                ..
            } => {
                updates.push(tool_call_end(&call_id, &output, exit_code));
                None
            }
            EventMsg::StreamRetry { .. } => {
                // The retry streams the reply again. What was sent stays
                // with the client, which has no way to take it back; only
                // the text still held here is dropped.
                self.reply = PragmaStream::default();
                self.searches.retry();
                None
            }
            EventMsg::AutoContinuation { submission_id, .. } => {
                self.awaiting_continuation = Some(submission_id);
                None
            }
            // A module scheduled the next turn: this one's end is not the
            // prompt's end.
            EventMsg::TurnComplete if self.awaiting_continuation.is_some() => None,
            EventMsg::TurnComplete => Some(End::Complete),
            EventMsg::TurnAborted => {
                // What streamed before the interrupt is the reply so far.
                let rest = self.reply.finish();
                push_text(&mut updates, &rest);
                self.streamed = false;
                Some(End::Aborted)
            }
            EventMsg::Error { message, .. } => {
                self.reply = PragmaStream::default();
                self.streamed = false;
                Some(End::Failed(message))
            }
            _ => None,
        };
        (updates, end)
    }
}

/// Add `text` to `updates` as a piece of the reply, unless it is empty.
/// Returns whether it was added.
fn push_text(updates: &mut Vec<Value>, text: &str) -> bool {
    if !text.is_empty() {
        updates.push(chunk("agent_message_chunk", text));
    }
    !text.is_empty()
}

/// A piece of a message or of the model's reasoning.
fn chunk(kind: &str, text: &str) -> Value {
    json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
}

/// The ACP kind of a tool, which picks how a client presents the call.
fn tool_kind(tool: &str) -> &'static str {
    match tool {
        "bash" | "powershell" => "execute",
        "read_file" | "read_image" | "read_skill" => "read",
        "write_file" | "edit_file" | "apply_patch" => "edit",
        "grep" | "glob" | "ls" => "search",
        _ => "other",
    }
}

/// A tool call that is about to run.
fn tool_call(call_id: &str, tool: &str, args: &str) -> Value {
    let summary = summarize_args(tool, args);
    let title = if summary.is_empty() {
        tool.to_owned()
    } else {
        format!("{tool}: {summary}")
    };
    let mut update = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": call_id,
        "title": title,
        "name": tool,
        "kind": tool_kind(tool),
        "status": "in_progress",
    });
    if let Ok(input @ Value::Object(_)) = serde_json::from_str(args) {
        update["rawInput"] = input;
    }
    update
}

/// A tool call that finished, with what it printed.
fn tool_call_end(call_id: &str, output: &str, exit_code: Option<i32>) -> Value {
    let failed = exit_code.is_some_and(|code| code != 0);
    let mut update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": call_id,
        "status": if failed { "failed" } else { "completed" },
    });
    if !output.is_empty() {
        update["content"] = json!([
            {"type": "content", "content": {"type": "text", "text": output}}
        ]);
    }
    update
}

/// A finished provider web search, reported as one tool call.
fn web_search(id: &str, search: &Search) -> Value {
    let (name, input) = describe(search.action.as_ref());
    let title = if input.is_empty() {
        name.to_owned()
    } else {
        format!("{name}: {input}")
    };
    let kind = if name == "Web search" {
        "search"
    } else {
        "fetch"
    };
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "title": title,
        "kind": kind,
        "status": if search.failed { "failed" } else { "completed" },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, msg: EventMsg) -> Event {
        Event {
            id: id.to_owned(),
            sender_id: String::new(),
            msg,
        }
    }

    fn delta(text: &str) -> EventMsg {
        EventMsg::AgentMessageDelta {
            delta: text.to_owned(),
        }
    }

    fn message(text: &str) -> EventMsg {
        EventMsg::AgentMessage {
            text: text.to_owned(),
            response_id: None,
        }
    }

    /// The text of every message chunk among `updates`, joined.
    fn said(updates: &[Value]) -> String {
        updates
            .iter()
            .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
            .map(|update| update["content"]["text"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_reply_streams_without_its_pragmas_and_ends_the_turn() {
        let mut turn = Turn::new("sub-0".to_owned());
        let mut updates = Vec::new();
        for msg in [
            EventMsg::TurnStarted,
            delta("Done. <!-- pra"),
            delta("gma[title]: x -->"),
            message("Done. <!-- pragma[title]: x -->"),
        ] {
            let (more, end) = turn.on_event(event("sub-0", msg));
            assert_eq!(end, None);
            updates.extend(more);
        }
        // The space before the pragma was sent before the pragma was known.
        assert_eq!(said(&updates), "Done. ");
        let (more, end) = turn.on_event(event("sub-0", EventMsg::TurnComplete));
        assert!(more.is_empty());
        assert_eq!(end, Some(End::Complete));
    }

    #[test]
    fn a_reply_that_never_streamed_is_sent_whole() {
        let mut turn = Turn::new("sub-0".to_owned());
        let (updates, _) = turn.on_event(event("sub-0", message("Rewritten.")));
        assert_eq!(said(&updates), "Rewritten.");
        // A step that only called tools carries an empty message.
        let (updates, _) = turn.on_event(event("sub-0", message("")));
        assert!(updates.is_empty());
    }

    #[test]
    fn a_tool_call_is_reported_when_it_starts_and_when_it_ends() {
        let mut turn = Turn::new("sub-0".to_owned());
        let begin = EventMsg::ToolCallBegin {
            call_id: "c1".to_owned(),
            tool: "read_file".to_owned(),
            args: r#"{"path":"notes.md"}"#.to_owned(),
        };
        let (updates, _) = turn.on_event(event("sub-0", begin));
        assert_eq!(
            updates,
            [json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "c1",
                "title": "read_file: notes.md",
                "name": "read_file",
                "kind": "read",
                "status": "in_progress",
                "rawInput": {"path": "notes.md"},
            })]
        );
        let end = |exit_code| EventMsg::ToolCallEnd {
            call_id: "c1".to_owned(),
            output: "hello".to_owned(),
            exit_code,
            images: Vec::new(),
        };
        let (updates, _) = turn.on_event(event("sub-0", end(None)));
        assert_eq!(updates[0]["status"], "completed");
        assert_eq!(updates[0]["content"][0]["content"]["text"], "hello");
        let (updates, _) = turn.on_event(event("sub-0", end(Some(2))));
        assert_eq!(updates[0]["status"], "failed");
    }

    #[test]
    fn web_search_ids_differ_within_a_turn_and_between_turns() {
        let search = |item: &str| EventMsg::WebSearchCall {
            item_id: item.to_owned(),
            output_index: 0,
            status: "completed".to_owned(),
            action: Some(json!({"type": "search", "query": "rust"})),
        };
        // The same submission id, as two runs of one session give it.
        let mut ids = std::collections::HashSet::new();
        for _ in 0..2 {
            let mut turn = Turn::new("sub-0".to_owned());
            for item in ["ws_1", "ws_2"] {
                let (updates, _) = turn.on_event(event("sub-0", search(item)));
                assert_eq!(updates[0]["kind"], "search");
                ids.insert(updates[0]["toolCallId"].to_string());
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(ids.len(), 4, "{ids:?}");
    }

    #[test]
    fn another_submission_is_not_this_turn() {
        let mut turn = Turn::new("sub-0".to_owned());
        for msg in [delta("from a sub-agent"), EventMsg::TurnComplete] {
            assert_eq!(turn.on_event(event("sub-9", msg)), (Vec::new(), None));
        }
    }

    #[test]
    fn a_continuation_carries_the_turn_on_under_its_own_id() {
        let mut turn = Turn::new("sub-0".to_owned());
        let announced = EventMsg::AutoContinuation {
            submission_id: "sub-1".to_owned(),
            module_id: "@test/goal".to_owned(),
            content: "go on".to_owned(),
        };
        for (id, msg) in [
            ("sub-0", announced),
            ("sub-0", EventMsg::TurnComplete),
            ("sub-1", EventMsg::TurnStarted),
        ] {
            assert_eq!(turn.on_event(event(id, msg)).1, None);
        }
        let (updates, _) = turn.on_event(event("sub-1", delta("More.")));
        assert_eq!(said(&updates), "More.");
        let (_, end) = turn.on_event(event("sub-1", EventMsg::TurnComplete));
        assert_eq!(end, Some(End::Complete));
    }

    #[test]
    fn an_interrupt_and_a_failure_end_the_turn() {
        let mut turn = Turn::new("sub-0".to_owned());
        turn.on_event(event("sub-0", delta("Partial <!-- not a pragma")));
        let (updates, end) = turn.on_event(event("sub-0", EventMsg::TurnAborted));
        assert_eq!(said(&updates), "<!-- not a pragma");
        assert_eq!(end, Some(End::Aborted));

        let mut turn = Turn::new("sub-0".to_owned());
        let failed = EventMsg::Error {
            message: "offline".to_owned(),
            error_code: String::new(),
            params: Value::Null,
        };
        let (_, end) = turn.on_event(event("sub-0", failed));
        assert_eq!(end, Some(End::Failed("offline".to_owned())));
    }
}
