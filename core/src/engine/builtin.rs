use std::ops::ControlFlow;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::common_tasks::{run_compaction, spawn_compaction};
use crate::client::message::Message;
use crate::protocol::{Op, Submission, UserInputPayload};
use crate::session::Session;
use crate::tools::builtins::{stop_turn_jobs, turn_jobs_reminder};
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

    loop {
        if cancel.is_cancelled() {
            break;
        }

        // The engine chooses when waiting mail enters model-facing history.
        // Plain queued messages still wait for their own turn.
        session.drain_mailbox(id);

        // Checked before every request; a failed compaction ends the turn rather than overflow.
        if compaction_helps && session.over_compact_limit() {
            match run_compaction(session, id, CompactionReason::Tokens, cancel).await {
                Ok(_) => compaction_helps = !session.over_compact_limit(),
                Err(e) => {
                    if !cancel.is_cancelled() {
                        stop_turn_jobs().await;
                        session.emit_turn_failed(id, &e);
                        is_err = true;
                    }
                    break;
                }
            }
        }

        // error is logged automatically, but ignored.
        let Ok(reply) = session.call_llm(id, cancel).await else {
            is_err = true;
            break;
        };

        let calls = reply.tool_calls.clone().unwrap_or_default();
        session.record(reply); // reply moved here.

        if calls.is_empty() {
            // Name uncollected bash jobs once rather than stop them unread.
            // An interrupted call also replies empty, but ends the turn.
            if !cancel.is_cancelled() {
                if let Some(note) = turn_jobs_reminder() {
                    session.record(Message::user(note).with_author(Some("bash")));
                    continue;
                }
            }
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

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_handle_and_poll_result_reach_the_next_requests() {
        check_bash_yield(async |session| {
            assert!(!session.set_busy());
            spawn_turn(
                Arc::clone(&session),
                "turn-1".to_owned(),
                UserInputPayload::new("run"),
            );
            session.wait_task().await;
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wasm_single_turn_can_poll_bash() {
        check_bash_yield(async |session| {
            let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../test_modules/std_engine/manifest.toml");
            crate::engine::EngineBuilder::wasm(&manifest)
                .build()
                .unwrap()
                .run_single_turn(
                    session,
                    "turn-1".into(),
                    "run".into(),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
        })
        .await;
    }

    #[cfg(unix)]
    async fn check_bash_yield(run: impl std::ops::AsyncFnOnce(Arc<Session>)) {
        use serde_json::{json, Value};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, Request};

        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        let server = MockServer::start().await;
        let (agent, _events) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            dir.path(),
        );
        let call = |name: &str, args: Value| {
            sse(
                &[json!({
                    "type": "response.output_item.done", "output_index": 0,
                    "item": {"type": "function_call", "call_id": format!("call_{name}"),
                             "name": name, "arguments": args.to_string()},
                })],
                1,
            )
        };
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body = request.body_json::<Value>().unwrap();
                let last = body["input"].as_array().unwrap().last().unwrap();
                match last["call_id"].as_str() {
                    None => call("bash", json!({
                        "command": "echo first; while [ ! -f release ]; do sleep 0.05; done; echo last >&2; exit 3",
                        "timeout_ms": 15000
                    })),
                    Some("call_bash") => {
                        let output = last["output"].as_str().unwrap();
                        assert!(output.contains("first"), "{output}");
                        let id = output.lines().next().unwrap().strip_prefix("Process running with job ID ").unwrap();
                        std::fs::write(&release, "").unwrap();
                        call("bash_poll", json!({"job_id": id}))
                    }
                    Some("call_bash_poll") => {
                        let output = last["output"].as_str().unwrap();
                        assert!(output.starts_with("exit code 3\nelapsed "), "{output}");
                        assert!(output.contains("last") && !output.contains("first"));
                        text_reply("done")
                    }
                    other => panic!("unexpected call {other:?}"),
                }
            })
            .expect(3)
            .mount(&server)
            .await;
        run(Arc::new(Session::new("yield", agent))).await;
        server.verify().await;
    }

    /// A final answer that leaves a bash job uncollected gets one reminder
    /// naming it. Answering again ends the turn and stops the job.
    #[cfg(unix)]
    #[tokio::test]
    async fn final_answer_names_an_uncollected_bash_job_once() {
        check_bash_reminder(false).await;
    }

    /// An interrupted model call also replies empty. The job stops and no
    /// reminder is left in history.
    #[cfg(unix)]
    #[tokio::test]
    async fn interrupted_reply_leaves_no_bash_reminder() {
        check_bash_reminder(true).await;
    }

    #[cfg(unix)]
    async fn check_bash_reminder(interrupt: bool) {
        use serde_json::{json, Value};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, Request};

        use crate::process_tree::testing::{is_running, stops_running};

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let read_pid = move || -> u32 {
            std::fs::read_to_string(&pidfile)
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        };
        let server = MockServer::start().await;
        let (agent, _events) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            dir.path(),
        );
        let args = json!({"command": "echo $$ > pid; exec sleep 30"});
        let bash = sse(
            &[json!({
                "type": "response.output_item.done", "output_index": 0,
                "item": {"type": "function_call", "call_id": "call_bash", "name": "bash",
                         "arguments": args.to_string()},
            })],
            1,
        );
        let session = Arc::new(Session::new("remind", agent));
        let mock_session = Arc::clone(&session);
        let mock_pid = read_pid.clone();
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body = request.body_json::<Value>().unwrap();
                let input = body["input"].as_array().unwrap();
                let last = input.last().unwrap();
                if last["content"] == "run" {
                    return bash.clone();
                }
                if last["call_id"] == "call_bash" {
                    if interrupt {
                        // The user interrupts before the reply arrives.
                        mock_session.interrupt_turn();
                        return text_reply("late").set_delay(Duration::from_secs(5));
                    }
                    return text_reply("started");
                }
                let id = input
                    .iter()
                    .find_map(|item| item["output"].as_str()?.lines().next())
                    .and_then(|line| line.strip_prefix("Process running with job ID "))
                    .unwrap();
                let note = last["content"].as_str().unwrap();
                assert!(last["role"] == "user" && note.contains(id) && note.contains("bash_poll"));
                assert!(is_running(mock_pid()));
                text_reply("still started")
            })
            .expect(if interrupt { 2 } else { 3 })
            .mount(&server)
            .await;
        assert!(!session.set_busy());
        spawn_turn(
            Arc::clone(&session),
            "turn-1".to_owned(),
            UserInputPayload::new("run"),
        );
        session.wait_task().await;
        server.verify().await;
        assert!(stops_running(read_pid()));
        let messages = session.messages();
        let reminded = messages.iter().any(|m| m.author.as_deref() == Some("bash"));
        assert_eq!(reminded, !interrupt);
    }

    /// A turn stops its bash jobs before it reports its end: `sakana exec` may
    /// exit on that event, which skips any later cleanup.
    #[cfg(unix)]
    #[tokio::test]
    async fn bash_jobs_stop_before_the_turn_completes() {
        check_bash_stops(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_jobs_stop_before_a_failed_request_is_reported() {
        check_bash_stops(true).await;
    }

    #[cfg(unix)]
    async fn check_bash_stops(fail: bool) {
        let dir = tempfile::tempdir().unwrap();
        // With no mock mounted, every request gets a 404.
        let server = wiremock::MockServer::start().await;
        let client = LlmClient::new_http(server.uri(), "test-key", "test-model");
        let (agent, mut events) = AgentState::test_with_cwd_and_event_rx(client, dir.path());
        let session = Session::new("stop", agent);
        crate::tools::builtins::with_turn_scope(async {
            let args = r#"{"command":"echo $$ > pid; exec sleep 30"}"#;
            let out = session
                .agent_state()
                .dispatch_tool("bash", args, &CancellationToken::new(), "stop")
                .await
                .unwrap();
            assert_eq!(out.exit_code, None);
            let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
            let pid = pid.trim().parse().unwrap();
            assert!(crate::process_tree::testing::is_running(pid));
            if fail {
                let cancel = CancellationToken::new();
                assert!(session.call_llm("turn", &cancel).await.is_err());
            } else {
                session.finish_turn_completed("turn").await;
            }
            assert!(crate::process_tree::testing::stops_running(pid));
        })
        .await;
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|e| {
            if fail {
                matches!(e.msg, EventMsg::Error { .. })
            } else {
                e.msg == EventMsg::TurnComplete
            }
        }));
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
        let call = serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "call_id": "call_1",
                "name": "continue",
                "arguments": serde_json::json!({"reason": "x".repeat(400)}).to_string(),
            },
        });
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

    /// A turn that opens over the limit compacts before its first model call;
    /// the image sent with that turn must still reach the model.
    #[tokio::test]
    async fn image_sent_over_the_compact_limit_still_reaches_the_model() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(text_reply("ok"))
            .mount(&server)
            .await;
        let cwd = tempfile::tempdir().unwrap();
        let (agent_state, _events) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            cwd.path(),
        );
        let session = Session::new("compact-image".to_owned(), agent_state);
        session.record(Message::user("earlier question"));
        session.record_usage(&crate::client::protocol::Usage {
            prompt_tokens: session.compact_limit(),
            ..Default::default()
        });
        assert!(session.over_compact_limit());

        std::fs::write(cwd.path().join("shot.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let image = crate::attachments::inspect(&cwd.path().join("shot.png")).unwrap();
        let kept = crate::attachments::keep(cwd.path(), session.id(), vec![image]).unwrap();
        run_turn(
            &session,
            "turn-1",
            &UserInputPayload::new("what is in this image?").with_attachments(kept),
            &CancellationToken::new(),
        )
        .await;

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "one summarization call, one turn call");
        let turn_call: serde_json::Value = requests[1].body_json().unwrap();
        let has_image = turn_call["input"].as_array().unwrap().iter().any(|item| {
            item["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["type"] == "input_image"))
        });
        assert!(has_image, "{}", turn_call["input"]);
    }
}
