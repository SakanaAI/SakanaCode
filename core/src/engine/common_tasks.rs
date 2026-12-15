//! Common tasks that can be used by both builtin and WASM engines.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::client::message::Message;
use crate::client::LlmError;
use crate::constants::agent::{
    COMPACT_USER_MESSAGE_MAX_TOKENS, SUMMARIZATION_PROMPT, SUMMARY_PREFIX,
};
use crate::error::Coded;
use crate::error::CodedError;
use crate::protocol::EventMsg;
use crate::session::{approx_history_tokens, approx_token_count, Session, TurnRecovery};
use crate::transcript::CompactionReason;

/// User message text from `history`, oldest first, excluding the system prefix
/// and prior summaries (codex's `collect_user_messages`). Assistant/tool turns
/// are dropped — only user intent is carried verbatim; the rest is in the summary.
fn collect_user_messages(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .filter(|m| m.role == "user")
        .filter_map(|m| m.content.as_deref())
        .filter(|c| !is_summary_message(c))
        .map(str::to_owned)
        .collect()
}

/// Does this text begin with the compaction summary framing? Such messages are
/// recaps, not real user input — excluded when re-collecting on a re-compaction.
fn is_summary_message(content: &str) -> bool {
    content.starts_with(&format!("{SUMMARY_PREFIX}\n"))
}

fn collect_system_prefix(history: &[Message]) -> Vec<Message> {
    history
        .iter()
        .take_while(|m| m.role == "system")
        .cloned()
        .collect()
}

fn build_compacted_history(
    system_prefix: Vec<Message>,
    user_messages: &[String],
    summary_text: &str,
    max_tokens: u64,
) -> Vec<Message> {
    let mut history = system_prefix;

    // Walk newest-first, keeping messages until the budget runs out, then put
    // them back in chronological order (codex's selection).
    let mut selected: Vec<String> = Vec::new();
    let mut remaining = max_tokens;
    for message in user_messages.iter().rev() {
        if remaining == 0 {
            break;
        }
        let tokens = approx_token_count(message);
        if tokens <= remaining {
            selected.push(message.clone());
            remaining -= tokens;
        } else {
            selected.push(truncate_to_tokens(message, remaining));
            break;
        }
    }
    selected.reverse();
    for message in selected {
        history.push(Message::user(message));
    }

    let summary = if summary_text.is_empty() {
        "(no summary available)".to_owned()
    } else {
        summary_text.to_owned()
    };
    history.push(Message::user(summary));
    history
}

/// Truncate `text` to roughly `max_tokens` (~4 chars/token), keeping the head and
/// marking the cut. Only reached when a single user message exceeds the budget.
fn truncate_to_tokens(text: &str, max_tokens: u64) -> String {
    let max_chars = (max_tokens as usize).saturating_mul(4);
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n…[truncated]");
    out
}

/// Unattended recovery trims in [`Session::stream_step`] and keeps the last
/// exchange. Other callers trim the oldest exchange here on overflow.
async fn stream_summary_with_trim(
    session: &Session,
    id: &str,
    mut input: Vec<Message>,
    cancel: &CancellationToken,
    mut recovery: Option<&mut TurnRecovery>,
) -> Result<String, LlmError> {
    loop {
        match session
            .stream_step(id, &mut input, None, cancel, recovery.as_deref_mut())
            .await
        {
            Ok(reply) => return Ok(reply.message().content.clone().unwrap_or_default()),
            Err(LlmError::ContextWindowExceeded(msg)) if recovery.is_none() => {
                if trim_oldest_exchange(&mut input, false) {
                    continue;
                }
                // Trimmed everything and it still overflows: the summarization
                // prompt itself exceeds the window. Annotate so it's diagnosable.
                return Err(LlmError::ContextWindowExceeded(format!(
                    "compaction overflowed even after trimming all history; \
                     the summarization prompt may exceed the context window: {msg}"
                )));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Remove the oldest exchange (a user message + the assistant/tool messages up
/// to the next user) after the system prefix; keeps the prefix and trailing
/// prompt. Returns `false` when only prefix + prompt remain. Removing a whole
/// exchange — not one message — keeps the request valid (no orphaned tool result).
/// With `whole`, only user input ends an exchange, not a tool's image, and the
/// last exchange stays.
pub fn trim_oldest_exchange(input: &mut Vec<Message>, whole: bool) -> bool {
    // The leading system messages form the prefix; the summarization prompt
    // is last or just before a recovery hint.
    let start = input
        .iter()
        .position(|m| m.role != "system")
        .unwrap_or(input.len());
    let prompt = input
        .iter()
        .rposition(|m| m.content.as_deref() == Some(SUMMARIZATION_PROMPT))
        .unwrap_or_else(|| input.len().saturating_sub(1));
    if start >= prompt {
        return false;
    }
    let ends = |m: &Message| {
        if whole {
            m.is_user_input()
                && m.tool_output_attachments.is_empty()
                && !m.content.as_deref().is_some_and(is_summary_message)
        } else {
            m.role == "user"
        }
    };
    let mut end = start + 1;
    while end < prompt && !ends(&input[end]) {
        end += 1;
    }
    if whole && end == prompt {
        return false;
    }
    input.drain(start..end);
    true
}

/// Wrap `message` in a [`Coded`] that carries the code and parameters of
/// `error`.
///
/// Keeps the LLM failure's own code (for example `llm.usage_limit_reached`) so
/// the frontends can explain it, instead of reporting a generic `compaction`.
fn with_llm_code(message: anyhow::Error, error: &LlmError) -> Coded<anyhow::Error> {
    let mut coded = Coded::new(message, &error.code());
    for (key, value) in error.params().iter() {
        coded = coded.with_param(key, value);
    }
    coded
}

/// Run one compaction. `Ok(true)` if the history was replaced, `Ok(false)` if
/// there was nothing to fold. Emits only the final `Compacted` event.
///
/// Call only when every tool call has its result. Like
/// codex, the summary and kept messages are all `user` messages; the system
/// prefix leads the replacement.
pub async fn run_compaction(
    session: &Session,
    id: &str,
    reason: CompactionReason,
    cancel: &CancellationToken,
    mut recovery: Option<&mut TurnRecovery>,
) -> Result<bool, Coded<anyhow::Error>> {
    let snapshot = session.messages();
    let user_messages = collect_user_messages(&snapshot);
    // Nothing but the system prefix (and maybe a prior summary): nothing to fold.
    if user_messages.is_empty() {
        return Ok(false);
    }

    let tokens_before = session.compaction_tokens();

    // Input = the whole current history + the summarization request.
    let mut input = snapshot.clone();
    input.push(Message::user(SUMMARIZATION_PROMPT));

    let summary = stream_summary_with_trim(session, id, input, cancel, recovery.as_deref_mut())
        .await
        .map_err(|e| {
            let message = anyhow::anyhow!("compaction failed (reason={e})");
            with_llm_code(message, &e)
        })?;
    if cancel.is_cancelled() {
        // Interrupted mid-summary: skip compacting this turn (not an error).
        return Ok(false);
    }
    if summary.trim().is_empty() {
        return Err(Coded::new(
            anyhow::anyhow!("compaction produced an empty summary"),
            "compaction",
        ));
    }
    let summary_text = format!("{SUMMARY_PREFIX}\n{summary}");

    // Replace the history: system prefix + recent user messages + summary.
    let system_prefix = collect_system_prefix(&snapshot);
    let replacement = build_compacted_history(
        system_prefix,
        &user_messages,
        &summary_text,
        COMPACT_USER_MESSAGE_MAX_TOKENS,
    );
    let tokens_after = approx_history_tokens(&replacement);

    // If the record can't be persisted, apply_compaction leaves history intact —
    // bail rather than diverge on-disk (raw) from in-memory (compacted).
    if !session.apply_compaction(replacement, summary, reason, tokens_before, tokens_after) {
        return Err(Coded::new(
            anyhow::anyhow!("compaction record could not be persisted; keeping full history"),
            "compaction",
        ));
    }
    if let Some(state) = recovery {
        state.compacted();
    }
    // Seed the live token estimate so the trigger clears until the next real
    // call reports usage for the (now smaller) history.
    session.set_context_tokens(tokens_after);
    session.emit(
        id,
        EventMsg::Compacted {
            tokens_before: u32::try_from(tokens_before).unwrap_or(u32::MAX),
            tokens_after: u32::try_from(tokens_after).unwrap_or(u32::MAX),
        },
    );
    Ok(true)
}

/// Start a compaction as its own cancellable task.
///
/// Settles through
/// [`Session::emit_turn_complete`], so the terminal is preceded by a
/// `TokenUsage` event like every other task terminal. The single emission
/// point for a compaction lifecycle — engines must end a compaction through
/// here rather than emitting the terminal themselves.
pub fn spawn_compaction(session: Arc<Session>, id: String, reason: CompactionReason) {
    Arc::clone(&session).spawn_task(
        &id.clone(),
        async move |session, cancel| match run_compaction(&session, &id, reason, &cancel, None)
            .await
        {
            Ok(_) => session.emit_turn_complete(&id),
            Err(e) => session.emit_turn_failed(&id, &e),
        },
    );
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::agent::AgentState;
    use crate::client::LlmClient;
    use crate::policy::Policy;
    use crate::protocol::Event;

    fn agent_state(cwd: &Path, tx: tokio::sync::mpsc::UnboundedSender<Event>) -> Arc<AgentState> {
        Arc::new(
            AgentState::default_with_client(LlmClient::new_http("http://localhost", "k", "m"))
                .with_policy(Policy::full_access())
                .with_cwd(cwd)
                .with_event_sender(tx),
        )
    }

    /// A typed overflow trims the oldest exchange and re-asks instead of
    /// failing the compaction.
    #[tokio::test]
    async fn compaction_trims_on_typed_overflow_and_succeeds() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let client = LlmClient::new_flaky_mock(
            1,
            LlmError::ContextWindowExceeded("prompt too long".to_owned()),
            "the summary",
        );
        let state = AgentState::default_with_client(client)
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_event_sender(tx);
        let session = Arc::new(Session::new("s".to_owned(), Arc::new(state)));
        session.record(Message::user("first question"));
        session.record(Message::user("second question"));

        // The first call overflows, one trim drops the oldest exchange, and
        // the mock's next call succeeds.
        let compacted = run_compaction(
            &session,
            "sub-1",
            CompactionReason::Manual,
            &CancellationToken::new(),
            None,
        )
        .await
        .expect("trim must recover the compaction");
        assert!(compacted);

        let mut saw_compacted = false;
        while let Ok(event) = rx.try_recv() {
            saw_compacted |= matches!(event.msg, EventMsg::Compacted { .. });
            assert!(
                !matches!(event.msg, EventMsg::StreamRetry { .. }),
                "overflow is fatal for the attempt, not a transient retry"
            );
        }
        assert!(saw_compacted);
    }

    /// Recovery drops older exchanges within the turn's retries, never the last.
    #[tokio::test]
    async fn recovery_trims_only_an_older_exchange() {
        for (questions, failures, compacts) in [(2, 1, true), (1, 1, false), (10, 9, false)] {
            let cwd = tempfile::tempdir().unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
            let overflow = LlmError::ContextWindowExceeded("prompt too long".to_owned());
            let client = LlmClient::new_flaky_mock(failures, overflow, "ok");
            let state = AgentState::default_with_client(client)
                .with_policy(Policy::full_access())
                .with_cwd(cwd.path())
                .with_event_sender(tx);
            let session = Session::new("s".to_owned(), Arc::new(state));
            for i in 0..questions {
                session.record(Message::user(format!("question {i}")));
            }
            let mut recovery = TurnRecovery::default();
            let result = run_compaction(
                &session,
                "turn",
                CompactionReason::Tokens,
                &CancellationToken::new(),
                Some(&mut recovery),
            )
            .await;
            assert_eq!(result.is_ok(), compacts);
            let retries = std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|e| matches!(e.msg, EventMsg::StreamRetry { .. }))
                .count();
            assert_eq!(retries, (questions - 1).min(TurnRecovery::MAX_RETRIES));
        }
    }

    /// Neither a tool's image nor a sub-agent report ends an exchange, so no
    /// result loses its call.
    #[test]
    fn recovery_trim_keeps_tool_batches_and_the_prompt() {
        let mut image = Message::user("(image from the previous tool call)");
        image.tool_output_attachments.push(Default::default());
        let mut input = vec![
            Message::system("rules"),
            Message::user("first"),
            Message::assistant("calls a and b"),
            Message::tool_result("a", "out"),
            image,
            Message::tool_result("b", "out"),
            Message::sub_agent("report", "helper"),
            Message::user("second"),
            Message::user(SUMMARIZATION_PROMPT),
            Message::user("hint"),
        ];
        assert!(trim_oldest_exchange(&mut input, true));
        assert!(!trim_oldest_exchange(&mut input, true));
        let texts: Vec<_> = input.iter().filter_map(|m| m.content.as_deref()).collect();
        assert_eq!(texts, ["rules", "second", SUMMARIZATION_PROMPT, "hint"]);
    }

    /// A compaction task settles with `TokenUsage` immediately before its
    /// terminal — the invariant every engine gets by ending compactions
    /// through [`spawn_compaction`] instead of emitting terminals directly.
    #[tokio::test]
    async fn compaction_terminal_is_preceded_by_token_usage() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let session = Arc::new(Session::new("s".to_owned(), agent_state(&cwd, tx)));

        // Empty history: run_compaction folds nothing and no LLM is called,
        // but the lifecycle must still settle with the usage/terminal pair.
        assert!(!session.set_busy());
        spawn_compaction(
            Arc::clone(&session),
            "sub-1".to_owned(),
            CompactionReason::Manual,
        );

        let mut msgs = Vec::new();
        let deadline = std::time::Duration::from_secs(10);
        tokio::time::timeout(deadline, async {
            while let Some(ev) = rx.recv().await {
                let done = matches!(ev.msg, EventMsg::TurnComplete);
                msgs.push(ev.msg);
                if done {
                    break;
                }
            }
        })
        .await
        .expect("compaction task should settle");

        assert!(
            matches!(msgs[msgs.len() - 2], EventMsg::TokenUsage { .. }),
            "terminal must be preceded by TokenUsage, got {msgs:?}"
        );
    }

    /// When compaction fails because of an LLM error (such as a usage limit),
    /// both `run_compaction` and `spawn_compaction` preserve the underlying
    /// `LlmError` code and parameters instead of masking them as `"compaction"`.
    #[tokio::test]
    async fn compaction_preserves_underlying_llm_error_code_and_params() {
        let cwd_guard = tempfile::tempdir().unwrap();
        let cwd = cwd_guard.path().to_path_buf();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let resets_at = jiff::Timestamp::from_second(1_795_543_200).unwrap();
        let client = LlmClient::new_flaky_mock(
            1,
            LlmError::UsageLimitReached {
                message: "Subscription weekly limit is exhausted.".to_owned(),
                resets_at: Some(resets_at),
            },
            "unused",
        );
        let state = AgentState::default_with_client(client)
            .with_policy(Policy::full_access())
            .with_cwd(&cwd)
            .with_event_sender(tx);
        let session = Arc::new(Session::new("s".to_owned(), Arc::new(state)));
        session.record(Message::user("hello"));

        assert!(!session.set_busy());
        spawn_compaction(
            Arc::clone(&session),
            "sub-1".to_owned(),
            CompactionReason::Manual,
        );

        let (message, error_code, params) =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(ev) = rx.recv().await {
                    if let EventMsg::Error {
                        message,
                        error_code,
                        params,
                    } = ev.msg
                    {
                        return (message, error_code, params);
                    }
                }
                panic!("expected Error event");
            })
            .await
            .expect("compaction task should fail with Error");

        assert!(message.starts_with("compaction failed"), "{message}");
        assert_eq!(error_code, "llm.usage_limit_reached");
        assert_eq!(
            params["server_message"],
            "Subscription weekly limit is exhausted."
        );
        assert_eq!(params["resets_at"], serde_json::json!(resets_at));
    }
}
