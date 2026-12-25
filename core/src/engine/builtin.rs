use std::ops::ControlFlow;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::common_tasks::{run_compaction, spawn_compaction};
use crate::client::message::Message;
use crate::protocol::{Op, Submission, UserInputPayload};
use crate::session::Session;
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
    // Ahead of the first compaction check, so the budget counts them.
    if !cancel.is_cancelled() {
        session.steer_queued_inputs(id);
    }

    let mut is_err: bool = false;
    // Off once compaction can't get under the limit, so steps aren't all re-summarized.
    let mut compaction_helps = true;
    let mut previous_request = None;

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
                previous_request,
                cancel,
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
        previous_request = None;

        // error is logged automatically, but ignored.
        let Ok((reply, sent)) = session.call_llm_with_request(id, cancel).await else {
            is_err = true;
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
        previous_request = sent;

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

    // The failing operation already emitted TokenUsage + Error.
    if is_err {
        return;
    }
    // Exactly one terminal event per turn.
    if cancel.is_cancelled() {
        session.finish_turn_aborted(id).await;
    } else {
        session.finish_turn_completed(id).await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::constants::agent::{SUMMARIZATION_PROMPT, SUMMARY_PREFIX};
    use crate::protocol::{EventMsg, QueueMessageState};
    use crate::session::client::Submitter;
    use serde_json::{json, Value};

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
        let mut token_usage_count = 0;
        let mut unexpected_terminals = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let EventMsg::Error { message, .. } = event.msg {
                errors.push(message);
            } else if matches!(event.msg, EventMsg::TokenUsage { .. }) {
                token_usage_count += 1;
            } else if matches!(event.msg, EventMsg::TurnAborted | EventMsg::TurnComplete) {
                unexpected_terminals.push(event.msg);
            }
        }
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("compaction failed"), "{errors:?}");
        assert_eq!(token_usage_count, 1);
        assert!(unexpected_terminals.is_empty(), "{unexpected_terminals:?}");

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
        let body: String = items
            .iter()
            .chain([&completed])
            .map(|item| format!("data: {item}\n\n"))
            .collect();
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

    fn continue_call() -> Value {
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "call_id": "call_1",
                "name": "continue",
                "arguments": json!({"reason": "x".repeat(400)}).to_string(),
            },
        })
    }

    // Return the new input between the original request and the summary instruction.
    fn assert_summary_prefix(requests: &[wiremock::Request]) -> Vec<Value> {
        let normal = requests[0].body_json::<Value>().unwrap();
        let mut summary = requests[1].body_json::<Value>().unwrap();
        for request in requests {
            assert_eq!(
                request.headers["x-session-id"],
                requests[0].headers["x-session-id"]
            );
            assert_eq!(
                request.headers["x-session-affinity"],
                requests[0].headers["x-session-id"]
            );
        }
        assert_eq!(normal["reasoning"]["effort"], "high");
        let tools = normal["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["name"] == "read_skill"));
        let input = summary["input"].as_array_mut().unwrap();
        assert_eq!(
            input.pop().unwrap(),
            json!({"role": "user", "content": SUMMARIZATION_PROMPT})
        );
        let extra = input.split_off(normal["input"].as_array().unwrap().len());
        assert_eq!(summary, normal);
        extra
    }

    /// Tool results over the budget compact mid-turn, before the follow-up request.
    #[tokio::test]
    async fn tool_results_over_budget_compact_mid_turn() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request};

        let server = MockServer::start().await;
        let cwd = temp_cwd("mid_turn_compact");
        let instructions = cwd.join("AGENTS.md");
        std::fs::write(&instructions, "original project instructions").unwrap();
        let (tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model")
            .with_reasoning_effort("high");
        let agent_state = AgentState::new(client, &cwd).with_event_sender(tx);
        let session = Session::new("mid-turn", Arc::new(agent_state));
        let limit = session.compact_limit();

        // Just under the limit; the ~100-token tool result tips it over.
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|r: &Request| {
                !has_user_text(r, SUMMARIZATION_PROMPT) && !has_user_text(r, SUMMARY_PREFIX)
            })
            .respond_with(move |_: &Request| {
                // Running request middleware again would pick up the edit.
                std::fs::write(&instructions, "updated project instructions").unwrap();
                sse(&[continue_call()], limit - 10)
            })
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

        let requests = server.received_requests().await.unwrap();
        let extra = assert_summary_prefix(&requests);
        assert_eq!(extra.len(), 2);
        assert_eq!(extra[0]["type"], "function_call");
        assert_eq!(extra[1]["type"], "function_call_output");
        assert!(crate::client::mock::request_has_message_containing(
            &requests[0],
            "system",
            "original project instructions"
        ));
        assert!(crate::client::mock::request_has_message_containing(
            &requests[2],
            "system",
            "updated project instructions"
        ));
        assert!(has_user_text(&requests[2], "the task is half done"));
        assert!(!has_user_text(&requests[2], SUMMARIZATION_PROMPT));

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

    fn image_only_task(session: &Session, width: u32) -> Message {
        let image = session.cwd().join("shot.png");
        image::RgbImage::new(width, 1).save(&image).unwrap();
        let mut task = Message::user("");
        task.attachments = crate::attachments::keep(
            session.cwd(),
            session.id(),
            vec![crate::attachments::inspect(&image).unwrap()],
        )
        .unwrap();
        task
    }

    #[tokio::test]
    async fn image_only_compaction_survives_an_unreadable_image() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/responses"))
            .respond_with(text_reply("checkpoint"))
            .expect(1)
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let (agent, _rx) = AgentState::test_with_cwd_and_event_rx(client, cwd.path());
        let session = Session::new("images", agent);
        let task = image_only_task(&session, 1);
        let path =
            crate::attachments::resolve(cwd.path(), session.id(), &task.attachments[0]).unwrap();
        session.record(task);
        // Requests leave the image out, but it is still the user's exchange.
        std::fs::remove_file(path).unwrap();
        assert!(run_compaction(
            &session,
            "compact",
            CompactionReason::Tokens,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap());
        server.verify().await;
        assert_eq!(
            session.messages().last().unwrap().content.as_deref(),
            Some(format!("{SUMMARY_PREFIX}\ncheckpoint").as_str())
        );
    }

    #[tokio::test]
    async fn manual_compaction_retries_mixed_output_without_function_schemas() {
        use wiremock::{Mock, MockServer, Request};

        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::path("/responses"))
            .respond_with(|request: &Request| {
                if !has_user_text(request, SUMMARIZATION_PROMPT) {
                    return text_reply("started");
                }
                if request.body_json::<Value>().unwrap().get("tools").is_none() {
                    return text_reply("valid checkpoint");
                }
                sse(
                    &[
                        json!({"type": "response.output_text.delta", "delta": "not a summary"}),
                        continue_call(),
                    ],
                    10,
                )
            })
            .expect(3)
            .mount(&server)
            .await;

        let cwd = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model")
            .with_reasoning_effort("high")
            .with_web_search(false)
            .with_retry();
        // A separate e2e test registers this stateful module process-wide.
        let mut config = crate::project_config::MiddlewareActivation::default();
        config.set_module_enabled("@test/counter".to_owned(), false);
        let agent = AgentState::new(client, cwd.path())
            .with_middleware_activation_config(config)
            .with_event_sender(tx);
        let session = Session::new("manual", Arc::new(agent));
        let cancel = CancellationToken::new();
        let task = image_only_task(&session, 1);
        let url =
            crate::attachments::data_url(cwd.path(), session.id(), &task.attachments[0]).unwrap();
        session.record(task);
        session.record(session.call_llm("turn", &cancel).await.unwrap());
        assert!(
            run_compaction(&session, "compact", CompactionReason::Manual, None, &cancel)
                .await
                .unwrap()
        );
        session.emit_turn_complete("compact");

        let requests = server.received_requests().await.unwrap();
        let extra = assert_summary_prefix(&requests);
        assert_eq!(
            session.context_tokens(),
            crate::session::approx_history_tokens(&session.messages())
        );
        assert!(!session.over_compact_limit());
        assert_eq!(extra, [json!({"role":"assistant", "content":"started"})]);
        let summary = requests[1].body_json::<Value>().unwrap();
        let retry = requests[2].body_json::<Value>().unwrap();
        assert_eq!(
            summary["input"][1]["content"],
            json!([{"type":"input_image","image_url":url}])
        );
        assert!(retry.get("tools").is_none());
        assert_eq!(retry["input"], summary["input"]);
        assert_eq!(
            session
                .messages()
                .iter()
                .filter(|m| m.role == "user")
                .count(),
            1
        );
        assert_eq!(
            session.messages().last().unwrap().content.as_ref().unwrap(),
            &format!("{SUMMARY_PREFIX}\nvalid checkpoint")
        );
        let mut total = 0;
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(
                event.msg,
                EventMsg::ToolCallEnd { .. } | EventMsg::WebSearchCall { .. }
            ));
            if let EventMsg::TokenUsage {
                total_input_tokens, ..
            } = event.msg
            {
                total = total_input_tokens;
            }
        }
        assert_eq!(total, 12);
    }

    #[tokio::test]
    async fn invalid_compaction_keeps_the_last_exchange() {
        use wiremock::ResponseTemplate;

        let refusal = json!({"type":"response.refusal.delta", "delta":"declined"});
        let search = json!({"type":"response.output_item.done", "item":{"type":"web_search_call"}});
        let overflow = ResponseTemplate::new(400).set_body_string("context_length_exceeded");
        let call = sse(&[continue_call()], 1);
        for (response, retry, spend) in [
            (text_reply("   "), None, (1, 1)),
            (sse(&[refusal], 1), None, (1, 1)),
            (sse(&[search], 1), None, (1, 1)),
            (call.clone(), Some(call), (2, 2)),
            (overflow.clone(), Some(overflow), (0, 0)),
        ] {
            assert_rejected_compaction(response, retry, spend).await;
        }
    }

    async fn compact_before_skill(manual: bool) {
        use wiremock::{Mock, MockServer, Request};

        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::path("/responses"))
            .respond_with(|r: &Request| {
                if has_user_text(r, SUMMARIZATION_PROMPT) {
                    text_reply("checkpoint")
                } else {
                    text_reply("done")
                }
            })
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let skill = cwd.path().join(".agents/skills/demo");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo skill\n---\nunique skill body",
        )
        .unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let session = Session::new("skill", Arc::new(AgentState::new(client, cwd.path())));
        session.record(Message::user("old task"));
        session.record(Message::assistant("work so far"));
        session.set_context_tokens(session.compact_limit());
        let input = UserInputPayload::new("/demo arg").with_is_cmd(true);
        let cancel = CancellationToken::new();
        if manual {
            session.record(Message::user_from_input(&input));
            assert!(
                run_compaction(&session, "manual", CompactionReason::Manual, None, &cancel)
                    .await
                    .unwrap()
            );
            let pending = session.messages().pop().unwrap();
            assert!(pending.is_cmd);
            assert_eq!(pending.content.as_deref(), Some("/demo arg"));
            // Resume the pending command without submitting a second copy.
            let reply = session.call_llm("turn", &cancel).await.unwrap();
            let call = reply.tool_calls.as_ref().unwrap()[0].clone();
            assert_eq!(call.function.name, "read_skill");
            session.record(reply);
            session.call_tool("turn", call, &cancel).await.unwrap();
            session.call_llm("turn", &cancel).await.unwrap();
        } else {
            run_turn(&session, "turn", &input, &cancel).await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(has_user_text(&requests[0], SUMMARIZATION_PROMPT));
        assert!(!has_user_text(&requests[0], "/demo arg"));
        assert!(!has_tool_result(&requests[0]));
        assert!(has_user_text(&requests[1], "/demo arg"));
        let body = requests[1].body_json::<Value>().unwrap();
        let mut outputs = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output");
        let output = outputs.next().unwrap()["output"].as_str().unwrap();
        assert!(output.contains("unique skill body"), "{output}");
        assert!(outputs.next().is_none());
    }

    #[tokio::test]
    async fn automatic_compaction_preserves_pending_skill() {
        compact_before_skill(false).await;
    }

    #[tokio::test]
    async fn manual_compaction_preserves_pending_skill() {
        compact_before_skill(true).await;
    }

    #[tokio::test]
    async fn compaction_cannot_trim_to_an_injected_user() {
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::path("/responses"))
            .respond_with(|r: &Request| {
                if has_user_text(r, "real exchange") {
                    ResponseTemplate::new(400).set_body_string("context_length_exceeded")
                } else {
                    text_reply("injection only")
                }
            })
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let (agent, _rx) = AgentState::test_with_cwd_and_event_rx(client, cwd.path());
        let session = Session::new("injected", agent);
        session.record(Message::user("real exchange"));
        session.record(Message::assistant("unfinished work"));
        let mut carrier = Message::user("image from a tool");
        carrier.tool_output_attachments.push(Default::default());
        session.record(carrier);
        let before = serde_json::to_value(session.messages()).unwrap();
        let (mut request, _) = session
            .prepare_model_request("turn", session.messages())
            .await;
        // Exactly the tail added by model.user.inject.
        request.messages.push(Message::user("ephemeral hint"));
        run_compaction(
            &session,
            "compact",
            CompactionReason::Tokens,
            Some(request),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        assert_eq!(serde_json::to_value(session.messages()).unwrap(), before);
    }

    #[tokio::test]
    async fn compaction_summarizes_rewrites_and_trims_only_matching_exchanges() {
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::path("/responses"))
            .respond_with(|r: &Request| {
                if has_user_text(r, "real exchange") {
                    ResponseTemplate::new(400).set_body_string("context_length_exceeded")
                } else {
                    text_reply("checkpoint")
                }
            })
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let (agent, _rx) = AgentState::test_with_cwd_and_event_rx(client, cwd.path());
        let session = Session::new("rewrite", agent);
        session.record(Message::user("real exchange"));
        session.record(Message::assistant("unfinished work"));
        session.record(Message::user("later exchange"));
        let before = serde_json::to_value(session.messages()).unwrap();
        let compact = async |edit: &dyn Fn(&mut Vec<Message>)| {
            let (mut request, _) = session
                .prepare_model_request("turn", session.messages())
                .await;
            edit(&mut request.messages);
            let result = run_compaction(
                &session,
                "compact",
                CompactionReason::Tokens,
                Some(request),
                &CancellationToken::new(),
            )
            .await;
            (result, server.received_requests().await.unwrap())
        };
        let rewrite = |from: &'static str, to: &'static str| {
            move |messages: &mut Vec<Message>| {
                let message = messages
                    .iter_mut()
                    .find(|m| m.content.as_deref() == Some(from));
                message.unwrap().content = Some(to.to_owned());
            }
        };

        // Middleware left no user exchange: nothing to fold, and raw history is not sent.
        let hidden = Message::user("real exchange")
            .with_response_items([json!({"role":"system","content":"system only"})]);
        for messages in [vec![], vec![Message::system("system only")], vec![hidden]] {
            let (result, requests) = compact(&|m| *m = messages.clone()).await;
            assert!(!result.unwrap());
            assert!(requests.is_empty());
        }
        // A rewritten exchange is no trim boundary, so the original one is kept.
        let (result, requests) = compact(&rewrite("later exchange", "rewritten later")).await;
        result.unwrap_err();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| has_user_text(r, "rewritten later")));
        assert!(!requests.iter().any(|r| has_user_text(r, "later exchange")));
        assert_eq!(serde_json::to_value(session.messages()).unwrap(), before);
        // The model sees the rewrite; history keeps what the user wrote.
        let (result, requests) = compact(&rewrite("real exchange", "rewritten first")).await;
        assert!(result.unwrap());
        assert!(has_user_text(&requests[2], "rewritten first"));
        let kept: Vec<_> = session
            .messages()
            .into_iter()
            .filter(|m| m.role == "user")
            .filter_map(|m| m.content)
            .collect();
        assert_eq!(
            kept,
            [
                "real exchange".to_owned(),
                "later exchange".to_owned(),
                format!("{SUMMARY_PREFIX}\ncheckpoint")
            ]
        );
    }

    #[tokio::test]
    async fn rejected_compaction_charges_both_attempts_without_resetting_the_budget() {
        let refusal = json!({"type":"response.refusal.delta", "delta":"declined"});
        assert_rejected_compaction(
            sse(&[continue_call()], 100_000),
            Some(sse(&[refusal], 98_000)),
            (198_000, 2),
        )
        .await;
    }

    async fn assert_rejected_compaction(
        first: wiremock::ResponseTemplate,
        retry: Option<wiremock::ResponseTemplate>,
        spend: (u64, u64),
    ) {
        use wiremock::{Mock, MockServer, Request};

        let server = MockServer::start().await;
        let attempts = 1 + u64::from(retry.is_some());
        Mock::given(wiremock::matchers::path("/responses"))
            .respond_with(move |r: &Request| {
                if r.body_json::<Value>().unwrap()["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().any(|t| t["type"] == "function"))
                {
                    first.clone()
                } else {
                    retry.clone().expect("unexpected schema-free retry")
                }
            })
            .expect(attempts)
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let (agent, mut rx) = AgentState::test_with_cwd_and_event_rx(client, cwd.path());
        let session = Session::new("rejected", agent);
        session.record(Message::user("task"));
        session.set_context_tokens(session.compact_limit());
        session.record(Message::assistant("unmeasured reply"));
        let history = serde_json::to_value(session.messages()).unwrap();
        let before = session.compaction_tokens();
        run_compaction(
            &session,
            "manual",
            CompactionReason::Manual,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        session.emit_turn_complete("manual");
        let EventMsg::TokenUsage {
            context_tokens,
            total_input_tokens,
            total_output_tokens,
            ..
        } = rx.try_recv().unwrap().msg
        else {
            panic!("missing usage")
        };
        assert_eq!(serde_json::to_value(session.messages()).unwrap(), history);
        assert_eq!((total_input_tokens, total_output_tokens), spend);
        assert_eq!(context_tokens, session.compact_limit());
        assert_eq!(session.compaction_tokens(), before);
        session.record(Message::user("next"));
        assert!(session.over_compact_limit());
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
