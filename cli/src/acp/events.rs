//! The same event translator renders live turns and transcript playback.
use sakanacode_core::{protocol::EventMsg, transcript};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use super::{tools, update, Error, Permissions, RpcResult, Session};

#[derive(Default)]
struct Stream {
    streamed: bool,
    edits: HashMap<String, tools::Edits>,
    searches: HashSet<String>,
}

pub(super) fn text(kind: &str, body: &str) -> Value {
    json!({"sessionUpdate":kind,"content":{"type":"text","text":body}})
}

impl Stream {
    fn event(&mut self, session: &mut Session, msg: EventMsg, replay: bool) {
        let id = session.convo.session_id();
        let packet = match msg {
            EventMsg::UserMessage(input) if replay => text("user_message_chunk", input.text()),
            EventMsg::AgentMessageDelta { delta } => {
                self.streamed |= !delta.is_empty();
                text("agent_message_chunk", &delta)
            }
            EventMsg::AgentMessage { text: body, .. } => {
                if std::mem::take(&mut self.streamed) || body.is_empty() {
                    return;
                }
                text("agent_message_chunk", &body)
            }
            EventMsg::ReasoningSummaryDelta { delta, .. } => text("agent_thought_chunk", &delta),
            EventMsg::ToolCallBegin {
                call_id,
                tool,
                args,
            } => {
                let mut call = tools::call(&session.cwd, &call_id, &tool, &args);
                if let Some(plan) = tools::plan(&call) {
                    update(id, plan);
                }
                call["sessionUpdate"] = json!("tool_call");
                call
            }
            EventMsg::ToolCallEnd {
                call_id,
                output,
                exit_code,
                images,
            } => tools::result(
                &call_id,
                &output,
                exit_code,
                &images,
                self.edits.remove(&call_id),
                &session.policy,
            ),
            EventMsg::WebSearchCall {
                item_id,
                status,
                action,
                ..
            } => {
                let first = self.searches.insert(item_id.clone());
                let state = match status.as_str() {
                    "completed" => "completed",
                    "failed" => "failed",
                    _ => "in_progress",
                };
                json!({"sessionUpdate":if first {"tool_call"} else {"tool_call_update"},
                    "toolCallId":item_id,"kind":"search","title":"Web search","status":state,"rawInput":action})
            }
            EventMsg::TokenUsage {
                context_tokens,
                context_window,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
                ..
            } => {
                if !replay {
                    session.usage = [
                        total_input_tokens,
                        total_output_tokens,
                        total_cached_input_tokens,
                    ];
                }
                if context_window == 0 {
                    return;
                }
                json!({"sessionUpdate":"usage_update","used":context_tokens,"size":context_window})
            }
            EventMsg::TitleUpdated { title } => {
                json!({"sessionUpdate":"session_info_update","title":title})
            }
            EventMsg::Compacted { .. } => text("agent_message_chunk", "Context compacted.\n"),
            EventMsg::StreamRetry { .. } => self.reset(),
            EventMsg::Error { message, .. } if replay => text("agent_message_chunk", &message),
            _ => return,
        };
        update(id, packet);
    }

    fn reset(&mut self) -> Value {
        self.streamed = false;
        text("agent_message_chunk", "\n")
    }
}

pub(super) fn replay(session: &mut Session) -> RpcResult<()> {
    let mut stream = Stream::default();
    for (_, msg) in transcript::history_events(session.convo.transcript_path())? {
        stream.event(session, msg, true);
    }
    Ok(())
}

pub(super) async fn drain(
    session: &mut Session,
    mut turn: String,
    permissions: Arc<Mutex<Permissions>>,
) -> RpcResult<Value> {
    let mut stream = Stream::default();
    let [input, output, cached] = session.usage;
    let mut next = None;
    let reason = loop {
        tokio::select! {
            biased;
            event = session.convo.next_event() => {
                let event = event.ok_or_else(|| Error::internal("Agent stopped"))?;
                if let EventMsg::AutoContinuationDropped { submission_id, interrupted, .. } = &event.msg {
                    if *submission_id == turn {
                        if *interrupted { break "cancelled"; }
                        return Err(Error::internal("Continuation dropped"));
                    }
                }
                if turn != event.id { continue; }
                match event.msg {
                    EventMsg::TurnAborted => break "cancelled",
                    EventMsg::Error { message, error_code, params } => {
                        if error_code.ends_with("http.401") || params["original_code"] == "invalid_api_key" {
                            return Err(Error::auth());
                        }
                        return Err(Error::internal(&message));
                    }
                    EventMsg::AutoContinuation { submission_id, .. } => next = Some(submission_id),
                    EventMsg::TurnComplete => match next.take() {
                        Some(id) => turn = id,
                        None => break "end_turn",
                    },
                    msg => stream.event(session, msg, false),
                }
            }
            Some(request) = session.approvals.recv() => {
                if request.reply.is_closed() { continue; }
                let edits = tools::Edits::before(&session.cwd, &session.policy, &request.tool, &request.arguments);
                stream.edits.insert(request.call_id.clone(), edits);
                if session.config.auto {
                    let _ = request.reply.send(true);
                } else {
                    permissions.lock().unwrap().ask(session.convo.session_id(), &session.cwd, request);
                }
            }
        }
    };
    let input = session.usage[0].saturating_sub(input);
    let output = session.usage[1].saturating_sub(output);
    let cached = session.usage[2].saturating_sub(cached);
    Ok(
        json!({"stopReason":reason,"usage":{"inputTokens":input,"outputTokens":output,
        "cachedReadTokens":cached,"totalTokens":input.saturating_add(output)}}),
    )
}
