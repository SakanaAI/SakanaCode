//! `@std/sub-agent` — run, spawn, and wait on sub-agents.
//!
//! Three tools over one capability: `run_sub_agent` (synchronous: run a child
//! turn and return its final message), `spawn_sub_agent` (asynchronous: start
//! a child in the background, its result arrives by mailbox), and
//! `wait_sub_tasks` (poll the mailbox until requested sub-tasks settle). The
//! tools are thin adapters; running and spawning children is engine behavior
//! (`agent::run_sub_agent`, `AgentState::spawn_sub_agent`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;

use super::BuiltinModule;
use crate::agent;
use crate::agent::{EventSender, MailType};
use crate::client::message::Message;
use crate::client::protocol::ToolSpec;
use crate::constants::agent::{DEFAULT_SUB_TASK_POLL_INTERVAL, DEFAULT_SUB_TASK_WAIT_TIMEOUT};
use crate::tools::registry::ModuleSpec;
use crate::tools::tooldefs::{ToolArgs, ToolImpl, ToolOutput};
use crate::tools::ToolCapability;

pub(super) struct SubAgentModule;

impl BuiltinModule for SubAgentModule {
    fn spec(&self) -> ModuleSpec {
        ModuleSpec::new(
            "@std/sub-agent",
            "Sub-agents",
            "Run, spawn, and wait on sub-agents with their own system prompts.",
            true,
        )
    }

    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)> {
        vec![
            // Orchestration tools: they spawn/await sub-agents, whose own tool calls
            // are gated in the sub-session. The parent call exercises no gated
            // capability itself.
            (
                spawn_sub_agent_spec(),
                ToolImpl::from_async_fn(spawn_sub_agent),
                Vec::new(),
            ),
            (
                wait_sub_tasks_spec(),
                ToolImpl::from_async_fn(wait_sub_tasks),
                Vec::new(),
            ),
            (
                run_sub_agent_spec(),
                ToolImpl::from_async_fn(run_sub_agent),
                Vec::new(),
            ),
        ]
    }
}

/// Build the specification for asynchronously spawning a sub-agent.
fn spawn_sub_agent_spec() -> ToolSpec {
    serde_json::from_value(serde_json::json!({
        "type": "function",
        "name": "spawn_sub_agent",
        "description": "Spawn a sub-agent in the background. Its final response is delivered asynchronously to the parent agent; continue other work or call continue while waiting.  Do not spawn sub-agents unless the user or applicable AGENTS.md/skill instructions explicitly ask for sub-agents, delegation, or parallel agent work.",
        "parameters": {
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Unique sub-agent name consisting of ASCII letters, digits, or underscores."
                },
                "system_prompt": {
                    "type": "string",
                    "description": "System prompt for the sub-agent. If you are about to monitor the progress with using `wait_sub_tasks` tool, you should instruct the agent to report progress (incl. the reasons of toolcall, what the agent is currently working for, and so on) before each tool-call."
                },
                "instruction": {
                    "type": "string",
                    "description": "First message sent to the sub-agent."
                },
                "timeout_seconds": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional maximum runtime in seconds."
                }
            },
            "required": ["name", "system_prompt", "instruction"]
        }
    }))
    .expect("Builtin JSON must be parsable.")
}

/// Spawn a sub-agent and return without waiting for its response.
async fn spawn_sub_agent(tool_args: ToolArgs) -> anyhow::Result<ToolOutput> {
    #[derive(serde::Deserialize)]
    struct Args {
        name: String,
        system_prompt: String,
        instruction: String,
        timeout_seconds: Option<u64>,
    }

    let ToolArgs {
        args: args_value,
        cancel,
        agent_state,
        ..
    } = tool_args;
    let args: Args = serde_json::from_value(args_value)?;

    let sub_agent_state = Arc::new(
        agent_state
            .fork_for_subagent(&args.name)?
            .without_tool("spawn_sub_agent")
            .with_system_prompts([Message::system(&args.system_prompt)])
            .with_event_sender(EventSender::AgentMailbox(Arc::downgrade(&agent_state))),
    );
    let sub_agent_id = sub_agent_state.agent_id().to_owned();
    let deadline = args.timeout_seconds.map(Duration::from_secs);

    // Dropping a Tokio join handle detaches the task. AgentState retains its
    // abort handle and child state through the subtask registry.
    drop(agent_state.spawn_sub_agent(&sub_agent_state, &args.instruction, deadline, &cancel)?);

    Ok(ToolOutput::text(format!(
        "spawned sub-agent {} ({sub_agent_id}); its response will arrive asynchronously",
        args.name
    )))
}

/// Build the specification for waiting on asynchronous sub-tasks.
fn wait_sub_tasks_spec() -> ToolSpec {
    serde_json::from_value(serde_json::json!({
        "type": "function",
        "name": "wait_sub_tasks",
        "description": "Wait until every requested asynchronous sub-task completes or aborts. On timeout, return completed, aborted, pending, or gone_or_unregistered for each task. It can be used when you are asked to monitor the progress of sub-agents by setting a smaller `timeout_ms` value (e.g. 10000 for 10 seconds), by doing so you can get back to the user for each 10 seconds.",
        "parameters": {
            "type": "object",
            "properties": {
                "subtask_ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1,
                    "description": "IDs of asynchronous sub-tasks to wait for."
                },
                "poll_interval_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "default": u64::try_from(DEFAULT_SUB_TASK_POLL_INTERVAL.as_millis()).unwrap(),
                    "description": "Mailbox polling interval in milliseconds."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "default": u64::try_from(DEFAULT_SUB_TASK_WAIT_TIMEOUT.as_millis()).unwrap(),
                    "description": "Maximum time to wait in milliseconds."
                }
            },
            "required": ["subtask_ids"]
        }
    }))
    .expect("Builtin JSON must be parsable.")
}

/// Poll the mailbox until all requested sub-tasks reach a terminal state.
async fn wait_sub_tasks(tool_args: ToolArgs) -> anyhow::Result<ToolOutput> {
    #[derive(Debug, serde::Deserialize)]
    struct Args {
        subtask_ids: Vec<String>,
        poll_interval_ms: Option<u64>,
        timeout_ms: Option<u64>,
    }

    let ToolArgs {
        args: args_value,
        cancel,
        agent_state,
        ..
    } = tool_args;
    let args: Args = serde_json::from_value(args_value)?;
    log::warn!("wait_sub_tasks Args = {args:?}");
    anyhow::ensure!(
        !args.subtask_ids.is_empty(),
        "subtask_ids must not be empty"
    );
    anyhow::ensure!(
        args.subtask_ids.iter().all(|id| !id.is_empty()),
        "subtask_ids must not contain an empty ID"
    );
    let poll_interval = args
        .poll_interval_ms
        .map_or(DEFAULT_SUB_TASK_POLL_INTERVAL, |millis| {
            Duration::from_millis(millis)
        });
    anyhow::ensure!(
        !poll_interval.is_zero(),
        "poll_interval_ms must be positive"
    );
    let timeout = args
        .timeout_ms
        .map_or(DEFAULT_SUB_TASK_WAIT_TIMEOUT, Duration::from_millis);
    anyhow::ensure!(!timeout.is_zero(), "timeout_ms must be positive");

    let requested = args.subtask_ids.into_iter().collect::<BTreeSet<_>>();
    let mut terminal = BTreeMap::new();
    let wait_timeout = tokio::time::sleep(timeout);
    tokio::pin!(wait_timeout);
    loop {
        for (mail_type, _) in agent_state.peek_mail() {
            let (subtask_id, status) = match mail_type {
                MailType::SubTaskCompleted { subtask_id } => (subtask_id, "completed"),
                MailType::SubTaskAborted { subtask_id } => (subtask_id, "aborted"),
                MailType::Steering { .. } | MailType::SubAgent { .. } => continue,
            };
            if requested.contains(&subtask_id) {
                terminal.insert(subtask_id, status);
            }
        }

        for subtask_id in &requested {
            if !terminal.contains_key(subtask_id) && !agent_state.is_sub_task_running(subtask_id) {
                terminal.insert(subtask_id.clone(), "gone_or_unregistered");
            }
        }

        if requested.iter().all(|id| terminal.contains_key(id)) {
            return Ok(ToolOutput::text(serde_json::to_string(&terminal)?));
        }

        tokio::select! {
            () = cancel.cancelled() => anyhow::bail!("waiting for sub-tasks cancelled"),
            () = &mut wait_timeout => {
                for subtask_id in &requested {
                    terminal.entry(subtask_id.clone()).or_insert("pending");
                }
                return Ok(ToolOutput::text(serde_json::to_string(&terminal)?));
            },
            () = tokio::time::sleep(poll_interval) => {}
        }
    }
}

fn run_sub_agent_spec() -> ToolSpec {
    serde_json::from_value(serde_json::json!({
        "type": "function",
        "name": "run_sub_agent",
        "description": "Run a sub-agent with the given system prompt and instruction. Do not use this tool for long-running sub-agents because it blocks the main agent while the sub-agent is processing and only reports the sub-agent's last message from the sub-agent. Even for tasks that are not long-running, do not run sub-agents unless the user or applicable AGENTS.md/skill instructions explicitly ask for sub-agents or delegation.",
        "parameters": {
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "sub-agent name consisting of alpha-numeric characters or an underscore."
                },
                "system_prompt": {
                    "type": "string",
                    "description": "system prompt"
                },
                "instruction": {
                    "type": "string",
                    "description": "the first message to be sent",
                }
            },
            "required": ["name", "system_prompt", "instruction"]
        }
    })).expect("Builtin JSON must be parsable.")
}

async fn run_sub_agent(tool_args: ToolArgs) -> anyhow::Result<ToolOutput> {
    #[derive(serde::Deserialize)]
    struct Args {
        name: String,
        system_prompt: String,
        instruction: String,
    }

    let ToolArgs {
        args: args_value,
        cancel,
        agent_state,
        ..
    } = tool_args;
    let args: Args = serde_json::from_value(args_value)?;

    // Keep the sub-agent's internal stream private. Its final message is returned
    // through ToolOutput and the parent emits that as its ToolCallEnd.
    let (sub_event_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let sub_agent_state = Arc::new(
        agent_state
            .fork_for_subagent(&args.name)?
            .with_system_prompts(&[Message::system(&args.system_prompt)])
            .with_event_sender(sub_event_tx),
    );

    let session = agent::run_sub_agent(&sub_agent_state, &args.instruction, &cancel).await?;
    if cancel.is_cancelled() {
        anyhow::bail!("sub-agent cancelled");
    }

    let message = session
        .last_agent_message()
        .context("sub-agent completed without an agent message")?;
    Ok(ToolOutput::text(message))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{cwd, nocancel, nopolicy, tool_args};
    use super::*;

    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use crate::agent::AgentState;
    use crate::client::mock::{
        completion_response, request_has_message, request_has_message_containing, request_has_role,
    };
    use crate::client::LlmClient;
    use crate::engine::EngineImpl;
    use crate::policy::Policy;
    use crate::protocol::{Event, EventMsg, Op};
    use crate::session::client::Submitter;
    use crate::session::Session;

    fn tool_call_response(name: &str, arguments: serde_json::Value) -> ResponseTemplate {
        let item = serde_json::json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": name,
            "arguments": arguments.to_string(),
        });
        let output_item = serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": item,
        });
        let completed = serde_json::json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 1,
                    "output_tokens": 1,
                    "total_tokens": 2,
                },
            },
        });
        let body = format!("data: {output_item}\n\ndata: {completed}\n\n");
        ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/event-stream")
    }

    #[tokio::test]
    async fn wait_sub_tasks_reports_every_requested_terminal_mail() {
        let agent_state = AgentState::test_default(LlmClient::new_null());
        agent_state.open_mailbox();
        agent_state
            .try_push_mail(
                MailType::SubAgent {
                    sender_agent_id: "agent-one".to_owned(),
                },
                Message::user("still working"),
            )
            .unwrap();
        agent_state
            .try_push_mail(
                MailType::SubTaskCompleted {
                    subtask_id: "agent-one".to_owned(),
                },
                Message::user("agent one completed"),
            )
            .unwrap();
        agent_state
            .try_push_mail(
                MailType::SubTaskAborted {
                    subtask_id: "agent-two".to_owned(),
                },
                Message::user("agent two aborted"),
            )
            .unwrap();
        let args = r#"{
            "subtask_ids":["agent-two","agent-one"],
            "poll_interval_ms":5
        }"#;

        let output = tokio::time::timeout(
            Duration::from_secs(1),
            wait_sub_tasks(tool_args(
                args,
                &cwd(),
                &nopolicy(),
                &nocancel(),
                Arc::clone(&agent_state),
            )),
        )
        .await
        .expect("wait should finish after both terminal messages")
        .unwrap();
        let statuses: BTreeMap<String, String> = serde_json::from_str(&output.output).unwrap();
        assert_eq!(
            statuses.get("agent-one").map(String::as_str),
            Some("completed")
        );
        assert_eq!(
            statuses.get("agent-two").map(String::as_str),
            Some("aborted")
        );
        assert_eq!(agent_state.peek_mail().len(), 3);
    }

    #[tokio::test]
    async fn wait_sub_tasks_reports_tasks_that_are_not_running() {
        let agent_state = AgentState::test_default(LlmClient::new_null());
        agent_state.open_mailbox();
        agent_state
            .try_push_mail(
                MailType::SubTaskCompleted {
                    subtask_id: "finished-task".to_owned(),
                },
                Message::user("finished"),
            )
            .unwrap();
        let args = r#"{
            "subtask_ids":["missing-task","finished-task"],
            "poll_interval_ms":5,
            "timeout_ms":10000
        }"#;

        let output = tokio::time::timeout(
            Duration::from_secs(1),
            wait_sub_tasks(tool_args(
                args,
                &cwd(),
                &nopolicy(),
                &nocancel(),
                agent_state,
            )),
        )
        .await
        .expect("known terminal and missing tasks should not wait for the configured timeout")
        .unwrap();

        let statuses: BTreeMap<String, String> = serde_json::from_str(&output.output).unwrap();
        assert_eq!(
            statuses.get("finished-task").map(String::as_str),
            Some("completed")
        );
        assert_eq!(
            statuses.get("missing-task").map(String::as_str),
            Some("gone_or_unregistered")
        );
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "the complete asynchronous sub-agent lifecycle is clearest in one test"
    )]
    async fn wait_sub_tasks_observes_spawned_agent_without_consuming_mail() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message_containing(request, "system", "background prompt")
                    && request_has_message(request, "user", "do background work")
            })
            .respond_with(
                completion_response("background result").set_delay(Duration::from_millis(500)),
            )
            .expect(1)
            .mount(&server)
            .await;

        let workspace_guard = tempfile::tempdir().unwrap();
        let workspace = workspace_guard.path().to_path_buf();
        let (agent_state, mut event_rx) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            &workspace,
        );
        agent_state.open_mailbox();
        let args = r#"{
            "name":"researcher",
            "system_prompt":"background prompt",
            "instruction":"do background work"
        }"#;

        let output = tokio::time::timeout(
            Duration::from_millis(200),
            spawn_sub_agent(tool_args(
                args,
                &workspace,
                &nopolicy(),
                &nocancel(),
                Arc::clone(&agent_state),
            )),
        )
        .await
        .expect("spawning must not wait for the sub-agent")
        .unwrap();
        assert!(agent_state.take_mail().is_empty());

        let sub_agent_id = output
            .output
            .split_once('(')
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(id, _)| id.to_owned())
            .expect("spawn output should contain the sub-agent ID");
        let progress_args = serde_json::json!({
            "subtask_ids": [&sub_agent_id],
            "poll_interval_ms": 5,
            "timeout_ms": 20
        })
        .to_string();
        let progress = wait_sub_tasks(tool_args(
            &progress_args,
            &workspace,
            &nopolicy(),
            &nocancel(),
            Arc::clone(&agent_state),
        ))
        .await
        .unwrap();
        let progress: BTreeMap<String, String> = serde_json::from_str(&progress.output).unwrap();
        assert_eq!(
            progress.get(&sub_agent_id).map(String::as_str),
            Some("pending")
        );

        let wait_args = serde_json::json!({ "subtask_ids": [&sub_agent_id] }).to_string();
        let waited = tokio::time::timeout(
            Duration::from_secs(3),
            wait_sub_tasks(tool_args(
                &wait_args,
                &workspace,
                &nopolicy(),
                &nocancel(),
                Arc::clone(&agent_state),
            )),
        )
        .await
        .expect("wait should observe sub-agent completion")
        .unwrap();
        let statuses: BTreeMap<String, String> = serde_json::from_str(&waited.output).unwrap();
        assert_eq!(
            statuses.get(&sub_agent_id).map(String::as_str),
            Some("completed")
        );

        let mail = agent_state.peek_mail();
        assert!(mail.iter().any(|(mail_type, message)| {
            matches!(
                mail_type,
                MailType::SubAgent { sender_agent_id }
                    if sender_agent_id == &sub_agent_id
            ) && message.content.as_deref() == Some("background result")
        }));
        assert!(mail.iter().any(|(mail_type, _)| matches!(
            mail_type,
            MailType::SubTaskCompleted { subtask_id }
                if subtask_id == &sub_agent_id
        )));
        assert!(
            event_rx.try_recv().is_err(),
            "child events must stay private"
        );
    }

    #[tokio::test]
    async fn run_sub_agent_returns_its_last_message() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let messages = body["input"].as_array().unwrap();
                messages.iter().any(|message| {
                    message["role"] == "system"
                        && message["content"]
                            .as_str()
                            .is_some_and(|content| content.contains("sub-agent prompt"))
                }) && messages
                    .iter()
                    .any(|message| message["role"] == "user" && message["content"] == "do the work")
            })
            .respond_with(completion_response("sub-agent answer"))
            .expect(1)
            .mount(&server)
            .await;

        let workspace_guard = tempfile::tempdir().unwrap();
        let workspace = workspace_guard.path().to_path_buf();
        let (agent_state, mut event_rx) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            &workspace,
        );
        let args =
            r#"{"name":"child","system_prompt":"sub-agent prompt","instruction":"do the work"}"#;

        let output = tokio::time::timeout(
            Duration::from_secs(3),
            run_sub_agent(tool_args(
                args,
                &workspace,
                &nopolicy(),
                &nocancel(),
                agent_state,
            )),
        )
        .await
        .expect("sub-agent should finish")
        .unwrap();

        assert_eq!(output.output, "sub-agent answer");
        assert!(
            event_rx.try_recv().is_err(),
            "sub-agent events must not be forwarded to the parent stream"
        );
    }

    #[tokio::test]
    async fn parent_stream_resumes_after_sub_agent_tool_result() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message(request, "user", "delegate this")
                    && !request_has_role(request, "tool")
            })
            .respond_with(tool_call_response(
                "run_sub_agent",
                serde_json::json!({
                    "name": "child",
                    "system_prompt": "sub-agent prompt",
                    "instruction": "do the child work",
                }),
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message_containing(request, "system", "sub-agent prompt")
                    && request_has_message(request, "user", "do the child work")
            })
            .respond_with(completion_response("child result"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_message(request, "tool", "child result"))
            .respond_with(completion_response("parent final answer"))
            .expect(1)
            .mount(&server)
            .await;

        let workspace_guard = tempfile::tempdir().unwrap();
        let workspace = workspace_guard.path().to_path_buf();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        let agent_state = Arc::new(
            AgentState::default_with_client(LlmClient::new_http(
                server.uri(),
                "test-key",
                "test-model",
            ))
            .with_cwd(&workspace)
            .with_policy(Policy::full_access())
            .with_system_prompts([Message::system("parent prompt")])
            .with_event_sender(event_tx),
        );
        let session = Arc::new(Session::new("parent-session".to_owned(), agent_state));

        crate::engine::EngineImpl::Builtin
            .run_single_turn(
                session,
                "parent-turn".to_owned(),
                "delegate this".to_owned(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        let mut agent_messages = Vec::new();
        let mut tool_result = None;
        let mut completed = 0;
        while let Ok(event) = event_rx.try_recv() {
            assert_eq!(event.id, "parent-turn", "sub-agent event leaked");

            #[allow(
                clippy::wildcard_enum_match_arm,
                reason = "readability is more important than safety in a test"
            )]
            match event.msg {
                crate::protocol::EventMsg::AgentMessage { text, .. } if !text.is_empty() => {
                    agent_messages.push(text);
                }
                crate::protocol::EventMsg::ToolCallEnd { output, .. } => {
                    tool_result = Some(output);
                }
                crate::protocol::EventMsg::TurnComplete => completed += 1,
                _ => {}
            }
        }

        assert_eq!(tool_result.as_deref(), Some("child result"));
        assert_eq!(agent_messages, vec!["parent final answer"]);
        assert_eq!(completed, 1);
    }

    /// A parent that spawns a child which never answers, then fails its next
    /// model call.
    async fn spawn_then_fail_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message(request, "user", "delegate this")
                    && !request_has_role(request, "tool")
            })
            .respond_with(tool_call_response(
                "spawn_sub_agent",
                serde_json::json!({
                    "name": "child",
                    "system_prompt": "child prompt",
                    "instruction": "child work",
                }),
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| {
                request_has_message_containing(request, "system", "child prompt")
            })
            .respond_with(completion_response("child result").set_delay(Duration::from_secs(60)))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(|request: &Request| request_has_role(request, "tool"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        server
    }

    fn spawned_a_child(event: &Event) -> bool {
        matches!(
            &event.msg,
            EventMsg::ToolCallEnd { output, .. } if output.starts_with("spawned sub-agent")
        )
    }

    #[tokio::test]
    async fn a_failed_turn_aborts_its_spawned_sub_agents() {
        let server = spawn_then_fail_server().await;
        let workspace = tempfile::tempdir().unwrap();
        let (agent_state, mut event_rx) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            workspace.path(),
        );
        let (submission_tx, submission_rx) = tokio::sync::mpsc::unbounded_channel();
        let submitter = Submitter::new(submission_tx);
        let session = Arc::new(
            Session::new("parent", Arc::clone(&agent_state)).with_submitter(submitter.clone()),
        );
        let loop_task = tokio::spawn(EngineImpl::Builtin.main_loop(session, submission_rx));

        let turn_id = submitter.user_input("delegate this");
        let mut spawned = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = event_rx.recv().await.unwrap();
                spawned |= spawned_a_child(&event);
                if event.id == turn_id && matches!(event.msg, EventMsg::Error { .. }) {
                    break;
                }
            }
        })
        .await
        .expect("the failed turn must settle");
        assert!(spawned);

        // The turn task aborts sub-tasks as it exits, just after the terminal.
        tokio::time::timeout(Duration::from_secs(1), async {
            while agent_state.sub_task_count() > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a failed turn must abort its running sub-agents");

        submitter.submit(Op::End);
        loop_task.await.unwrap();
    }

    /// Sub-agents run their turn through `run_single_turn`, outside the event
    /// loop; their own children must not outlive that turn either.
    #[tokio::test]
    async fn a_failed_single_turn_aborts_its_spawned_sub_agents() {
        let server = spawn_then_fail_server().await;
        let workspace = tempfile::tempdir().unwrap();
        let (agent_state, mut event_rx) = AgentState::test_with_cwd_and_event_rx(
            LlmClient::new_http(server.uri(), "test-key", "test-model"),
            workspace.path(),
        );
        let session = Arc::new(Session::new("parent", Arc::clone(&agent_state)));

        tokio::time::timeout(
            Duration::from_secs(3),
            EngineImpl::Builtin.run_single_turn(
                session,
                "turn".to_owned(),
                "delegate this".to_owned(),
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("the failed turn must settle")
        .unwrap();

        let mut spawned = false;
        while let Ok(event) = event_rx.try_recv() {
            spawned |= spawned_a_child(&event);
        }
        assert!(spawned);
        assert_eq!(agent_state.sub_task_count(), 1);
    }
}
