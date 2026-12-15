use std::ops::ControlFlow;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::common_tasks::{run_compaction, spawn_compaction};
use crate::client::message::Message;
use crate::protocol::{Op, Submission, UserInputPayload};
use crate::session::{Session, TurnRecovery};
use crate::transcript::CompactionReason;

pub fn handle_submission(session: Arc<Session>, sub: Submission) -> ControlFlow<()> {
    match sub.op {
        Op::UserInput(input) => {
            if session.set_busy() {
                // Synthetic turns already accept user steering; an explicit
                // preference also tries steering during an ordinary user turn.
                // A closed mailbox falls back to the normal queue below.
                if (session.current_turn_synthetic() || input.try_steering())
                    && session.steer_user_input(&sub.id, &input)
                {
                    return ControlFlow::Continue(());
                }
                session.enqueue_submission(Submission::new(sub.id, input));
            } else {
                session.notify_submitted(&sub.id, input.client_message_id());
                session.note_turn_provenance(input.origin().is_synthetic());
                spawn_turn(Arc::clone(&session), sub.id, input);
            }
            ControlFlow::Continue(())
        }
        Op::StartSteering { client_message_id } => {
            session.start_steering(&sub.id, &client_message_id);
            ControlFlow::Continue(())
        }
        Op::Compact => {
            if session.set_busy() {
                session.enqueue_submission(Submission::new(sub.id, Op::Compact));
            } else {
                spawn_compaction(Arc::clone(&session), sub.id, CompactionReason::Manual);
            }
            ControlFlow::Continue(())
        }
        Op::Interrupt => {
            session.interrupt_turn();
            ControlFlow::Continue(())
        }
        Op::Error { reason: _ } => {
            // nothing required. the error has already been reported.
            ControlFlow::Continue(())
        }
        Op::TurnEnd => {
            session.unset_busy();
            session.note_turn_provenance(false);
            // User-queued work first; only a truly idle session starts the
            // accepted continuation. A message that slipped in after the
            // turn.end decision runs now and the stale slot is dropped.
            if let Some(submission) = session.pop_queue() {
                session.take_continuation_dropped(false, "user input takes priority");
                return handle_submission(Arc::clone(&session), submission);
            }
            if let Some(submission) = session.take_continuation_submission() {
                return handle_submission(Arc::clone(&session), submission);
            }
            ControlFlow::Continue(())
        }
        Op::End => ControlFlow::Break(()),
        // Consumed by `Session::intake` before an engine sees it.
        Op::RunQueue | Op::StopSteering { .. } => ControlFlow::Continue(()),
    }
}

/// Start a turn task.
pub fn spawn_turn(session: Arc<Session>, id: String, input: UserInputPayload) {
    Arc::clone(&session).spawn_task(&id.clone(), async move |session, cancel| {
        run_turn(&session, &id, &input, &cancel).await;
    });
}

/// Run turn with the builtin engine.
pub async fn run_turn(
    session: &Session,
    id: &str,
    input: &UserInputPayload,
    cancel: &CancellationToken,
) {
    session.begin_turn(id, input.text()).await;
    session.record(Message::user_from_input(input));

    let mut is_err: bool = false;
    // Off once compaction can't get under the limit, so steps aren't all re-summarized.
    let mut compaction_helps = true;
    let mut recovery = session
        .agent_state()
        .recover_token_limits
        .then(TurnRecovery::default);

    loop {
        if cancel.is_cancelled() {
            break;
        }

        // The engine chooses when waiting mail enters model-facing history.
        // Plain queued messages still wait for their own turn.
        session.drain_mailbox(id);

        // Checked before every request; a failed compaction ends the turn rather than overflow.
        if compaction_helps && session.over_compact_limit() {
            match run_compaction(
                session,
                id,
                CompactionReason::Tokens,
                cancel,
                recovery.as_mut(),
            )
            .await
            {
                Ok(_) => compaction_helps = !session.over_compact_limit(),
                Err(e) => {
                    if !cancel.is_cancelled() {
                        session.emit_turn_failed(id, &e);
                        is_err = true;
                    }
                    break;
                }
            }
        }

        let Ok(reply) = session
            .call_llm_with_recovery(id, cancel, recovery.as_mut())
            .await
        else {
            is_err = !cancel.is_cancelled();
            break;
        };

        let calls = reply.tool_calls.clone().unwrap_or_default();
        session.record(reply); // reply moved here.

        if calls.is_empty() {
            if session.try_close_mailbox().is_ok() {
                // no tool-call and no pending mail => end turn
                break;
            }
            // Pending mail keeps the mailbox open and is drained at the top of
            // the next loop iteration.
            continue;
        }

        // Note that there is no guarantee that an LLM will not emit multiple conflicting
        // tool calls at once. To prevent potential conflicts, the system prompt should
        // explicitly address this possibility.
        let cancelled = cancel.is_cancelled();
        let batch = calls.into_iter().map(|call| async move {
            if cancelled {
                session.record(Message::tool_result(call.id, "tool call aborted"));
            } else {
                // A tool failure is already rendered into the result it records.
                let _ = session.call_tool(id, call, cancel).await;
            }
        });
        futures::future::join_all(batch).await;
        // cancel will be checked at the beginning of the next iteration, so no need to check here.
    }

    if is_err && recovery.is_some() {
        // Error already settled this turn. Only the middleware cleanup remains.
        session.notify_turn_cancelled(id).await;
    } else if is_err || cancel.is_cancelled() {
        session.finish_turn_aborted(id).await;
    } else {
        session.finish_turn_completed(id).await;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use wiremock::ResponseTemplate;

    use super::*;
    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::protocol::{EventMsg, QueueMessageState};
    use crate::session::client::Submitter;

    #[test]
    fn busy_input_prefers_steering_without_entering_queue() {
        let (agent_state, mut events) =
            AgentState::test_default_with_event_rx(LlmClient::new_null());
        let session = Arc::new(Session::new("s".to_owned(), agent_state));
        session.agent_state().open_mailbox();
        assert!(!session.set_busy());
        let input = UserInputPayload::new("now")
            .with_client_message_id("m1")
            .with_try_steering(true);
        let submission = session.intake(Submission::new("sub-1", input)).unwrap();
        let _ = handle_submission(Arc::clone(&session), submission);
        assert!(session.pop_queue().is_none());
        assert!(session.drain_mailbox("turn"));
        assert!(session.try_close_mailbox().is_ok());
        let input = UserInputPayload::new("later")
            .with_client_message_id("m2")
            .with_try_steering(true);
        let submission = session.intake(Submission::new("sub-2", input)).unwrap();
        let _ = handle_submission(Arc::clone(&session), submission);
        assert!(
            matches!(session.pop_queue().unwrap().op, Op::UserInput(input) if input.text() == "later")
        );
        let states = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| {
                if let EventMsg::QueueMessageState { state, .. } = event.msg {
                    Some(state)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            vec![
                QueueMessageState::Steering,
                QueueMessageState::Steered,
                QueueMessageState::Queued,
            ]
        );
    }

    #[tokio::test]
    async fn compact_submitted_while_busy_runs_after_the_active_task() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();

        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                "http://localhost",
                "test-key",
                "test-model",
            ))
            .with_cwd(&cwd)
            .with_event_sender(event_tx),
        );
        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let submitter = Submitter::new(submission_tx);
        let session =
            Arc::new(Session::new("queued-compact", agent_state).with_submitter(submitter.clone()));
        let loop_task = tokio::spawn(
            crate::engine::EngineImpl::Builtin.main_loop(Arc::clone(&session), submission_rx),
        );

        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        assert!(!session.set_busy());
        Arc::clone(&session).spawn_task("blocker", |session, _cancel| async move {
            release_rx.await.unwrap();
            session.emit_turn_complete("blocker");
        });

        loop {
            let event = event_rx.recv().await.unwrap();
            if event.id == "blocker" && event.msg == EventMsg::TurnStarted {
                break;
            }
        }

        let compact_id = submitter.compact();
        tokio::time::sleep(Duration::from_millis(20)).await;
        release_tx.send(()).unwrap();

        let mut blocker_completed = false;
        let mut compact_started = false;
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let event = event_rx.recv().await.unwrap();
                if event.id == "blocker" && event.msg == EventMsg::TurnComplete {
                    blocker_completed = true;
                }
                if event.id == compact_id && event.msg == EventMsg::TurnStarted {
                    assert!(
                        blocker_completed,
                        "queued compaction started before the active task completed"
                    );
                    compact_started = true;
                }
                if event.id == compact_id && event.msg == EventMsg::TurnComplete {
                    break;
                }
                if event.id == compact_id {
                    assert!(
                        !matches!(event.msg, EventMsg::Error { .. }),
                        "queued compaction was rejected as busy"
                    );
                }
            }
        })
        .await
        .expect("queued compaction should run after the active task");
        assert!(compact_started);

        submitter.submit(Op::End);
        loop_task.await.unwrap();
    }

    /// A context at the limit compacts at the next turn's start, before the
    /// model call — the scenario the compact-limit headroom exists for.
    #[tokio::test]
    async fn near_limit_context_compacts_on_next_user_message() {
        use crate::client::LlmError;

        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();

        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        // Zero failures: every call (summarization included) replies with text.
        let client = LlmClient::new_flaky_mock(0, LlmError::Transport(String::new()), "a summary");
        let agent_state = Arc::new(
            AgentState::default_with_client(client)
                .with_cwd(&cwd)
                .with_event_sender(event_tx),
        );
        let session = Arc::new(Session::new("near-limit", agent_state));

        // Seed a prior exchange so compaction has something to fold, then put
        // the reported context at the limit (as the previous request's usage
        // would have).
        session.record(Message::user("earlier question"));
        session.record(Message::assistant("earlier answer"));
        session.set_context_tokens(session.compact_limit());

        run_turn(
            &session,
            "turn-next",
            &UserInputPayload::new("another message"),
            &CancellationToken::new(),
        )
        .await;

        let mut compacted = false;
        while let Ok(event) = event_rx.try_recv() {
            compacted |= matches!(event.msg, EventMsg::Compacted { .. });
        }
        assert!(
            compacted,
            "context at the limit must compact before the next model call"
        );
    }

    /// A compaction that fails ends the turn rather than sending the
    /// over-budget request anyway (codex parity).
    #[tokio::test]
    async fn failed_compaction_ends_the_turn() {
        let cwd = temp_cwd("failed_compaction");
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_mock_error("unavailable"))
                .with_cwd(&cwd)
                .with_event_sender(event_tx),
        );
        let session = Session::new("failed-compaction", agent_state);
        session.record(Message::user("earlier question"));
        session.record(Message::assistant("earlier answer"));
        session.set_context_tokens(session.compact_limit());

        run_turn(
            &session,
            "turn-1",
            &UserInputPayload::new("another message"),
            &CancellationToken::new(),
        )
        .await;

        let mut errors = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let EventMsg::Error { message, .. } = event.msg {
                errors.push(message);
            }
        }
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("compaction failed"), "{errors:?}");

        drop(std::fs::remove_dir_all(&cwd));
    }

    fn temp_cwd(tag: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cwd =
            std::env::temp_dir().join(format!("sakanacode_{tag}_{}_{unique}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        cwd
    }

    fn sse(items: &[serde_json::Value], input_tokens: u64) -> wiremock::ResponseTemplate {
        let completed = serde_json::json!({
            "type": "response.completed",
            "response": {"usage": {
                "input_tokens": input_tokens,
                "output_tokens": 1,
                "total_tokens": input_tokens + 1,
            }},
        });
        stream(items.iter().chain([&completed]))
    }

    fn stream<'a, I: Iterator<Item = &'a Value>>(items: I) -> ResponseTemplate {
        let body: String = items.map(|item| format!("data: {item}\n\n")).collect();
        wiremock::ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/event-stream")
    }

    fn text_reply(text: &str) -> wiremock::ResponseTemplate {
        sse(
            &[serde_json::json!({"type": "response.output_text.delta", "delta": text})],
            1,
        )
    }

    fn has_user_text(request: &wiremock::Request, needle: &str) -> bool {
        request
            .body_json::<serde_json::Value>()
            .ok()
            .and_then(|body| body["input"].as_array().cloned())
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item["role"] == "user"
                        && item["content"].as_str().is_some_and(|c| c.contains(needle))
                })
            })
    }

    fn has_tool_result(request: &wiremock::Request) -> bool {
        request
            .body_json::<serde_json::Value>()
            .ok()
            .and_then(|body| body["input"].as_array().cloned())
            .is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item["type"] == "function_call_output")
            })
    }

    fn step(id: &str, reason: &str) -> Value {
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "call_id": id,
                "name": "continue",
                "arguments": json!({"reason": reason}).to_string(),
            },
        })
    }

    fn cutoff() -> Value {
        json!({"type": "response.incomplete", "response": {
            "incomplete_details": {"reason": "max_output_tokens"},
            "usage": {"input_tokens": 7, "output_tokens": 5, "total_tokens": 12},
        }})
    }

    fn overflow() -> ResponseTemplate {
        ResponseTemplate::new(400).set_body_json(json!({
            "error": {"code": "context_length_exceeded", "message": "too long"}
        }))
    }

    async fn unattended(
        responses: Vec<ResponseTemplate>,
    ) -> (Vec<wiremock::Request>, Vec<EventMsg>, Vec<Message>) {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        let expected = responses.len();
        for response in responses {
            Mock::given(path("/responses"))
                .respond_with(response)
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        let cwd = tempfile::tempdir().unwrap();
        let (mut agent, mut rx) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model").with_retry(),
            cwd.path(),
        );
        Arc::get_mut(&mut agent).unwrap().recover_token_limits = true;
        let session = Session::new("exec", agent);
        run_turn(
            &session,
            "turn",
            &UserInputPayload::new("task"),
            &CancellationToken::new(),
        )
        .await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), expected);
        let events = std::iter::from_fn(|| rx.try_recv().ok().map(|event| event.msg)).collect();
        (requests, events, session.messages())
    }

    #[tokio::test]
    async fn separated_overflows_clip_only_the_results_they_carried() {
        let large = "x".repeat(10_000);
        let (requests, events, history) = unattended(vec![
            sse(&[step("first", &large)], 1),
            overflow(),
            sse(&[step("next", &large)], 1),
            overflow(),
            text_reply("done"),
        ])
        .await;
        // Per request: whether it carried the result, and whether that was cut.
        let cut = |id: &str| -> Vec<_> {
            requests
                .iter()
                .map(|request| {
                    let body = request.body_json::<Value>().unwrap();
                    body["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|item| {
                            item["type"] == "function_call_output" && item["call_id"] == id
                        })
                        .map(|result| result["output"].as_str().unwrap().contains("[truncated]"))
                })
                .collect()
        };
        assert_eq!(
            cut("first"),
            [None, Some(false), Some(true), Some(true), Some(true)]
        );
        // A later result is sent whole until a request with it overflows.
        assert_eq!(cut("next"), [None, None, None, Some(false), Some(true)]);
        assert!(requests
            .iter()
            .all(|request| has_user_text(request, "task")));
        assert_eq!(
            history
                .iter()
                .filter(|m| m.role == "tool" && m.content.as_ref() == Some(&large))
                .count(),
            2
        );
        assert_eq!(events.last(), Some(&EventMsg::TurnComplete));
    }

    #[tokio::test]
    async fn overflow_reduces_a_batch_of_sub_8k_tool_results() {
        let output = "XY".repeat(3999);
        let calls: Vec<_> = (0..8)
            .map(|i| {
                let mut call = step(&i.to_string(), &output);
                call["output_index"] = json!(i);
                call
            })
            .collect();
        let (requests, events, history) = unattended(vec![
            sse(&calls, 1),
            ResponseTemplate::new(413)
                .set_body_json(json!({"error":{"code":"context_length_exceeded"}})),
            sse(&[step("next", &output)], 1),
            text_reply("done"),
        ])
        .await;
        for (i, request) in requests.iter().enumerate().skip(1) {
            let body = request.body_json::<Value>().unwrap();
            let items = body["input"].as_array().unwrap();
            let results: Vec<_> = items
                .iter()
                .filter(|v| v["type"] == "function_call_output")
                .collect();
            assert_eq!(results.len(), if i == 3 { 9 } else { 8 });
            for result in results {
                assert!(items
                    .iter()
                    .any(|v| v["type"] == "function_call" && v["call_id"] == result["call_id"]));
                let text = result["output"].as_str().unwrap();
                if i == 1 || result["call_id"] == "next" {
                    assert_eq!(text, output);
                } else {
                    assert!(text.len() <= output.len() / 2 && text.contains("[truncated]"));
                }
            }
        }
        assert_eq!(
            history
                .iter()
                .filter(|m| m.role == "tool" && m.content.as_ref() == Some(&output))
                .count(),
            9
        );
        assert_eq!(events.last(), Some(&EventMsg::TurnComplete));
    }

    #[tokio::test]
    async fn cutoff_discards_the_entire_batch_and_counts_usage_once() {
        let partial = [
            json!({"type": "response.output_text.delta", "delta": "draft"}),
            step("discard", "unused"),
            json!({"type": "response.function_call_arguments.delta", "output_index": 1, "delta": "{"}),
            cutoff(),
        ];
        let (requests, events, history) = unattended(vec![
            stream(partial.iter()),
            sse(&[step("fixed", "small")], 1),
            text_reply("done"),
        ])
        .await;
        assert!(has_user_text(&requests[1], "shorter complete answer"));
        assert!(!has_user_text(&requests[2], "shorter complete answer"));
        assert!(!has_tool_result(&requests[1]));
        assert_eq!(history.iter().filter(|m| m.role == "user").count(), 1);
        assert_eq!(
            history
                .iter()
                .find(|m| m.role == "tool")
                .unwrap()
                .tool_call_id
                .as_deref(),
            Some("fixed")
        );
        assert!(!history
            .iter()
            .any(|m| m.content.as_deref() == Some("draft")));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, EventMsg::ToolCallEnd { .. }))
                .count(),
            1
        );
        assert!(events.iter().any(|e| matches!(
            e,
            EventMsg::TokenUsage {
                total_input_tokens: 9,
                total_output_tokens: 7,
                ..
            }
        )));
        assert_eq!(events.last(), Some(&EventMsg::TurnComplete));
    }

    #[tokio::test]
    async fn summary_overflow_never_drops_the_only_exchange() {
        use crate::constants::agent::SUMMARIZATION_PROMPT;

        let (requests, events, history) = unattended(vec![
            sse(&[step("first", &"x".repeat(10_000))], 1_000_000),
            overflow(),
            overflow(),
        ])
        .await;
        assert!(has_user_text(&requests[2], SUMMARIZATION_PROMPT));
        assert!(has_user_text(&requests[2], "task"));
        assert!(has_tool_result(&requests[2]));
        assert!(requests[2].body.len() < requests[1].body.len());
        assert!(history.iter().any(|m| m.role == "tool"));
        assert!(matches!(events.last(), Some(EventMsg::Error { .. })));
    }

    #[tokio::test]
    async fn summary_and_answer_share_one_output_retry() {
        let limit = stream([cutoff()].iter());
        let (requests, events, _) = unattended(vec![
            sse(&[step("first", "result")], 1_000_000),
            limit.clone(),
            text_reply("private summary"),
            limit,
        ])
        .await;
        assert!(has_user_text(&requests[2], "shorter, complete summary"));
        assert!(has_user_text(&requests[3], "private summary"));
        assert!(!events
            .iter()
            .any(|e| matches!(e, EventMsg::AgentMessageDelta { .. })));
        assert!(matches!(events.last(), Some(EventMsg::Error { .. })));
    }

    #[tokio::test]
    async fn separated_cutoffs_are_each_retried() {
        let limit = stream([cutoff()].iter());
        let (requests, events, _) = unattended(vec![
            limit.clone(),
            sse(&[step("first", "step")], 1),
            limit,
            text_reply("done"),
        ])
        .await;
        let hinted: Vec<_> = requests
            .iter()
            .map(|r| has_user_text(r, "shorter complete answer"))
            .collect();
        assert_eq!(hinted, [false, true, false, true]);
        let calls = events
            .iter()
            .filter(|e| matches!(e, EventMsg::ToolCallEnd { .. }));
        assert_eq!(calls.count(), 1);
        assert_eq!(events.last(), Some(&EventMsg::TurnComplete));
    }

    #[tokio::test]
    async fn recovery_stops_on_unsafe_or_exhausted_retries() {
        let limit = stream([cutoff()].iter());
        let call = sse(&[step("same", "step")], 1);
        // Accepted replies between cutoffs do not lift the per-turn bound.
        let mut spaced: Vec<_> = (0..TurnRecovery::MAX_RETRIES)
            .flat_map(|i| [limit.clone(), sse(&[step(&i.to_string(), "step")], 1)])
            .collect();
        spaced.push(limit.clone());
        let search = json!({"type": "response.web_search_call.completed", "item_id": "ws"});
        let failed = json!({"type": "response.failed", "response": {"error": {"code": "max_output_tokens"}}});
        let mut filtered = cutoff();
        filtered["response"]["incomplete_details"]["reason"] = json!("content_filter");
        for (responses, expected_calls) in [
            (vec![overflow()], 0),
            (vec![call.clone(), overflow()], 1),
            (
                vec![
                    sse(&[step("large", &"x".repeat(10_000))], 1),
                    overflow(),
                    overflow(),
                ],
                1,
            ),
            (vec![stream([search, cutoff()].iter())], 0),
            (vec![stream([failed].iter())], 0),
            (vec![stream([filtered].iter())], 0),
            (vec![limit.clone(), sse(&[step("", "missing")], 1)], 0),
            (vec![limit.clone(), limit.clone()], 0),
            (spaced, TurnRecovery::MAX_RETRIES),
            (vec![call.clone(), limit, call], 1),
        ] {
            let (_, events, _) = unattended(responses).await;
            assert!(matches!(events.last(), Some(EventMsg::Error { .. })));
            let calls = events
                .iter()
                .filter(|e| matches!(e, EventMsg::ToolCallEnd { .. }));
            assert_eq!(calls.count(), expected_calls);
        }
    }

    /// Two tool calls in one reply run concurrently: each writes its own marker
    /// and waits for the other's, so a serial loop would time the first out.
    #[tokio::test]
    async fn tool_calls_in_one_reply_run_concurrently() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request};

        let server = MockServer::start().await;
        let cwd = temp_cwd("parallel_tools");
        let (agent_state, mut event_rx) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            &cwd,
        );
        let session = Session::new("parallel".to_owned(), agent_state);

        let call = |marker: &str, other: &str| {
            let command = format!(
                "touch {marker}; for _ in $(seq 50); do [ -f {other} ] && exit 0; sleep 0.1; done; exit 1"
            );
            serde_json::json!({
                "type": "response.output_item.done",
                "output_index": usize::from(marker == "b"),
                "item": {
                    "type": "function_call",
                    "call_id": format!("call_{marker}"),
                    "name": "bash",
                    "arguments": serde_json::json!({ "command": command }).to_string(),
                },
            })
        };
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|r: &Request| !has_tool_result(r))
            .respond_with(sse(&[call("a", "b"), call("b", "a")], 1))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|r: &Request| has_tool_result(r))
            .respond_with(text_reply("done"))
            .expect(1)
            .mount(&server)
            .await;

        run_turn(
            &session,
            "turn-1",
            &UserInputPayload::new("run both"),
            &CancellationToken::new(),
        )
        .await;
        server.verify().await;

        let mut exit_codes = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let EventMsg::ToolCallEnd {
                call_id, exit_code, ..
            } = event.msg
            {
                exit_codes.push((call_id, exit_code));
            }
        }
        exit_codes.sort();
        assert_eq!(
            exit_codes,
            vec![
                ("call_a".to_owned(), Some(0)),
                ("call_b".to_owned(), Some(0))
            ]
        );

        drop(std::fs::remove_dir_all(&cwd));
    }

    /// Tool results over the budget compact mid-turn, before the follow-up request.
    #[tokio::test]
    async fn tool_results_over_budget_compact_mid_turn() {
        use crate::constants::agent::{SUMMARIZATION_PROMPT, SUMMARY_PREFIX};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request};

        let server = MockServer::start().await;
        let cwd = temp_cwd("mid_turn_compact");
        let (agent_state, mut event_rx) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            &cwd,
        );
        let session = Session::new("mid-turn".to_owned(), agent_state);
        let limit = session.compact_limit();

        // Just under the limit; the ~100-token tool result tips it over.
        let call = step("call_1", &"x".repeat(400));
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|r: &Request| {
                !has_user_text(r, SUMMARIZATION_PROMPT) && !has_user_text(r, SUMMARY_PREFIX)
            })
            .respond_with(sse(&[call], limit - 10))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|r: &Request| has_user_text(r, SUMMARIZATION_PROMPT))
            .respond_with(text_reply("the task is half done"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|r: &Request| has_user_text(r, SUMMARY_PREFIX))
            .respond_with(text_reply("done"))
            .expect(1)
            .mount(&server)
            .await;

        run_turn(
            &session,
            "turn-1",
            &UserInputPayload::new("do the task"),
            &CancellationToken::new(),
        )
        .await;
        server.verify().await;

        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event.msg);
        }
        let position = |pred: &dyn Fn(&EventMsg) -> bool| {
            events
                .iter()
                .position(pred)
                .unwrap_or_else(|| panic!("event missing: {events:?}"))
        };
        let tool_end = position(&|e| matches!(e, EventMsg::ToolCallEnd { .. }));
        let compacted = position(&|e| matches!(e, EventMsg::Compacted { .. }));
        let done =
            position(&|e| matches!(e, EventMsg::AgentMessage { text, .. } if text == "done"));
        assert!(tool_end < compacted && compacted < done, "{events:?}");
        assert!(
            matches!(events.last(), Some(EventMsg::TurnComplete)),
            "{events:?}"
        );

        drop(std::fs::remove_dir_all(&cwd));
    }

    /// An overflow marks the window full, so the next turn compacts first.
    #[tokio::test]
    async fn context_overflow_makes_the_next_turn_compact() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#,
            ))
            .mount(&server)
            .await;
        let cwd = temp_cwd("overflow_marks_full");
        let (agent_state, _events) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            &cwd,
        );
        let session = Session::new("overflow".to_owned(), agent_state);

        assert!(!session.over_compact_limit());
        run_turn(
            &session,
            "turn-1",
            &UserInputPayload::new("hello"),
            &CancellationToken::new(),
        )
        .await;
        assert!(session.over_compact_limit());

        drop(std::fs::remove_dir_all(&cwd));
    }
}
