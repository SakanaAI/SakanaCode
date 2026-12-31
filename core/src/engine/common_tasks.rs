//! Common tasks that can be used by both builtin and WASM engines.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::client::message::Message;
use crate::client::{LlmError, OnRetryFn};
use crate::constants::agent::{
    COMPACT_USER_MESSAGE_MAX_TOKENS, IMAGE_ATTACHMENT_TOKENS, SUMMARIZATION_PROMPT, SUMMARY_PREFIX,
};
use crate::error::Coded;
use crate::error::CodedError;
use crate::protocol::EventMsg;
use crate::session::Session;
use crate::session::{approx_history_tokens, approx_token_count};
use crate::transcript::CompactionReason;

/// User messages from `history`, oldest first, excluding the system prefix
/// and prior summaries (codex's `collect_user_messages`). Assistant/tool turns
/// are dropped — only user intent is carried verbatim; the rest is in the summary.
fn collect_user_messages(history: &[Message]) -> Vec<&Message> {
    history
        .iter()
        .filter(|m| m.role == "user")
        .filter(|m| {
            // An engine may record attachments with no text at all.
            m.content
                .as_deref()
                .map_or(!m.attachments.is_empty(), |content| {
                    !is_summary_message(content)
                })
        })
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

/// Build the history a compaction leaves: the system prefix, the newest user
/// messages that fit in `max_tokens`, and the summary.
///
/// With `command_pending`, the newest user message is a slash command no model
/// call has answered yet, and it goes after the summary instead of before it.
fn build_compacted_history(
    system_prefix: Vec<Message>,
    user_messages: &[&Message],
    command_pending: bool,
    summary_text: &str,
    max_tokens: u64,
) -> Vec<Message> {
    let mut history = system_prefix;

    // Walk newest-first, keeping messages until the budget runs out, then put
    // them back in chronological order (codex's selection).
    let mut selected: Vec<Message> = Vec::new();
    let mut remaining = max_tokens;
    for message in user_messages.iter().rev() {
        if remaining == 0 {
            break;
        }
        let (kept, whole) = keep_user_message(message, &mut remaining);
        selected.push(kept);
        if !whole {
            break;
        }
    }
    selected.reverse();
    // Middleware expands a slash command only while it is the last message,
    // so one still waiting for its first model call must not end up behind
    // the summary.
    let pending = if command_pending {
        selected.pop()
    } else {
        None
    };
    history.extend(selected);

    let summary = if summary_text.is_empty() {
        "(no summary available)".to_owned()
    } else {
        summary_text.to_owned()
    };
    history.push(Message::user(summary));
    history.extend(pending);
    history
}

/// Tell whether `history` ends in a slash command that is the newest of
/// `user_messages`: one that no model call has answered yet.
fn ends_in_pending_command(history: &[Message], user_messages: &[&Message]) -> bool {
    match (history.last(), user_messages.last()) {
        (Some(last), Some(newest)) => last.is_cmd && std::ptr::eq(last, *newest),
        _ => false,
    }
}

/// Copy a user message for the compacted history, charging it to `remaining`.
///
/// Each attached image costs [`IMAGE_ATTACHMENT_TOKENS`] and is left
/// out once the budget cannot cover it; the text is cut to what is then left.
/// Returns the copy and whether the whole message fit.
fn keep_user_message(message: &Message, remaining: &mut u64) -> (Message, bool) {
    let mut whole = true;

    // Images are charged before the text: an image is all or nothing, while
    // text can be cut, so a long paste must not push out its own screenshot.
    let mut attachments = Vec::with_capacity(message.attachments.len());
    for attachment in &message.attachments {
        if attachment.is_image() {
            if *remaining < IMAGE_ATTACHMENT_TOKENS {
                whole = false;
                continue;
            }
            *remaining -= IMAGE_ATTACHMENT_TOKENS;
        }
        attachments.push(attachment.clone());
    }

    // Absent text stays absent, as the engine recorded it.
    let content = message.content.as_deref().map(|text| {
        let tokens = approx_token_count(text);
        if tokens <= *remaining {
            *remaining -= tokens;
            text.to_owned()
        } else {
            whole = false;
            let cut = truncate_to_tokens(text, *remaining);
            *remaining = 0;
            cut
        }
    });

    // What the user sent stays with the message: without its attachments an
    // image never reaches the model again, and without the command flag a
    // slash command reads as ordinary prose. Tool images are not copied; they
    // belong to the tool exchange the summary replaces.
    let kept = Message {
        role: message.role.clone(),
        content,
        attachments,
        is_cmd: message.is_cmd,
        ..Message::default()
    };
    (kept, whole)
}

/// Truncate `text` to at most `max_tokens` by the estimate [`approx_token_count`]
/// uses, keeping the head and marking the cut. The marker is not counted. Only
/// reached when a user message's text exceeds what is left of the budget.
fn truncate_to_tokens(text: &str, max_tokens: u64) -> String {
    // Cut by bytes, as the estimate counts them: cutting by characters would
    // keep up to four times the budget of multibyte text.
    let max_bytes = usize::try_from(max_tokens)
        .unwrap_or(usize::MAX)
        .saturating_mul(4);
    let mut out = text[..text.floor_char_boundary(max_bytes)].to_owned();
    out.push_str("\n…[truncated]");
    out
}

/// Stream the summary, retrying on context-overflow by trimming the oldest
/// exchange (codex's trim-from-the-front fallback). Transient failures are
/// retried with backoff by [`stream_with_retry`]; other errors fail fast.
async fn stream_summary_with_trim(
    session: &Session,
    id: &str,
    mut input: Vec<Message>,
    cancel: &CancellationToken,
) -> Result<String, LlmError> {
    loop {
        // this attempt count is not global meaning that it is incremented for each HTTP failure,
        // but is resetted for each `LlmError::ContextWindowExceeded`.
        let mut attempt: usize = 0;
        let handler = OnRetryFn::new(move |e: &LlmError, delay, max_attempts: Option<usize>| {
            attempt += 1;
            let ma = max_attempts.unwrap_or(0);
            log::warn!("compaction call failed (retry {attempt}/{ma} in {delay:?}): {e}");
            session.emit(
                id,
                EventMsg::StreamRetry {
                    attempt: attempt as u32,
                    max_attempts: max_attempts.map(|x| u32::try_from(x).unwrap_or(u32::MAX)),
                    message: e.to_string(),
                },
            );
        });
        match session.client().stream(&input, &[], handler, cancel).await {
            Ok(reply) => {
                // Summarization is real spend: fold it into the metrics.
                // (`context_tokens` is overwritten right after by the
                // post-fold estimate, so the transient value is harmless.)
                if let Some(usage) = reply.usage() {
                    session.record_usage(usage);
                }
                return Ok(reply.message().content.clone().unwrap_or_default());
            }
            Err(LlmError::ContextWindowExceeded(msg)) => {
                if trim_oldest_exchange(&mut input) {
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
fn trim_oldest_exchange(input: &mut Vec<Message>) -> bool {
    // The leading system messages form the prefix; the last item is the
    // summarization prompt.
    let start = input
        .iter()
        .position(|m| m.role != "system")
        .unwrap_or(input.len());
    if start >= input.len().saturating_sub(1) {
        return false;
    }
    let mut end = start + 1;
    while end < input.len() - 1 && input[end].role != "user" {
        end += 1;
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

    let summary = stream_summary_with_trim(session, id, input, cancel)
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
        ends_in_pending_command(&snapshot, &user_messages),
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
        async move |session, cancel| match run_compaction(&session, &id, reason, &cancel).await {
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
    use crate::protocol::{Attachment, Event};
    use crate::tools::media::ToolOutputAttachment;

    fn agent_state(cwd: &Path, tx: tokio::sync::mpsc::UnboundedSender<Event>) -> Arc<AgentState> {
        Arc::new(
            AgentState::default_with_client(LlmClient::new_http("http://localhost", "k", "m"))
                .with_policy(Policy::full_access())
                .with_cwd(cwd)
                .with_event_sender(tx),
        )
    }

    /// A kept file of session `s`, as a user message records it.
    fn attachment(name: &str, mime: &str) -> Attachment {
        Attachment {
            name: name.to_owned(),
            mime: mime.to_owned(),
            size: 1,
            sha256: String::new(),
            path: Some(format!(".sakana/sessions/s.files/{name}")),
            data_url: String::new(),
        }
    }

    fn user_with(text: &str, attachments: Vec<Attachment>) -> Message {
        let mut message = Message::user(text);
        message.attachments = attachments;
        message
    }

    /// Build the compacted history of `history` with a user-message budget of
    /// `max_tokens`, as `run_compaction` does.
    fn replacement(history: &[Message], max_tokens: u64) -> Vec<Message> {
        let user_messages = collect_user_messages(history);
        build_compacted_history(
            collect_system_prefix(history),
            &user_messages,
            ends_in_pending_command(history, &user_messages),
            "the summary",
            max_tokens,
        )
    }

    /// [`replacement`] without its trailing summary.
    fn compacted(history: &[Message], max_tokens: u64) -> Vec<Message> {
        let mut replacement = replacement(history, max_tokens);
        assert_eq!(
            replacement.pop().unwrap().content.as_deref(),
            Some("the summary")
        );
        replacement
    }

    /// The kept user messages carry what the user sent with them; a tool's
    /// images and an earlier summary are not carried over.
    #[test]
    fn compacted_history_keeps_user_attachments_and_the_command_flag() {
        let files = vec![
            attachment("shot.png", "image/png"),
            attachment("notes.txt", "text/plain"),
        ];
        let mut command = Message::user("/demo now");
        command.is_cmd = true;
        let mut tool_image = Message::user("(image from the previous tool call)");
        tool_image.tool_output_attachments = vec![ToolOutputAttachment {
            call_id: "c".to_owned(),
            data_url: "data:image/png;base64,AA".to_owned(),
            ..Default::default()
        }];
        let history = [
            Message::system("sys"),
            Message::user(format!("{SUMMARY_PREFIX}\nan earlier summary")),
            user_with("look", files.clone()),
            Message::assistant("looking"),
            tool_image,
            command,
            Message::assistant("ran the demo"),
        ];

        let kept = compacted(&history, COMPACT_USER_MESSAGE_MAX_TOKENS);

        let texts: Vec<_> = kept.iter().filter_map(|m| m.content.as_deref()).collect();
        assert_eq!(
            texts,
            [
                "sys",
                "look",
                "(image from the previous tool call)",
                "/demo now"
            ]
        );
        assert_eq!(kept[1].attachments, files);
        assert!(!kept[1].is_cmd);
        assert!(kept[2].tool_output_attachments.is_empty());
        assert!(kept[3].is_cmd);
    }

    /// A slash command no model call has answered stays the last message,
    /// where middleware looks for it; an answered one keeps its place before
    /// the summary.
    #[test]
    fn compacted_history_keeps_a_pending_command_after_the_summary() {
        let mut command = user_with("/demo", vec![attachment("shot.png", "image/png")]);
        command.is_cmd = true;
        let mut history = vec![
            Message::system("sys"),
            Message::user("earlier question"),
            command.clone(),
        ];

        let texts = |messages: &[Message]| -> Vec<String> {
            messages.iter().filter_map(|m| m.content.clone()).collect()
        };
        let pending = replacement(&history, COMPACT_USER_MESSAGE_MAX_TOKENS);
        assert_eq!(
            texts(&pending),
            ["sys", "earlier question", "the summary", "/demo"]
        );
        assert!(pending[3].is_cmd);
        assert_eq!(pending[3].attachments, command.attachments);

        history.push(Message::assistant("ran the demo"));
        let answered = replacement(&history, COMPACT_USER_MESSAGE_MAX_TOKENS);
        assert_eq!(
            texts(&answered),
            ["sys", "earlier question", "/demo", "the summary"]
        );
    }

    /// Each image counts against the budget, so the oldest images go first;
    /// a file the text names by path costs nothing more than that text.
    #[test]
    fn compacted_history_charges_each_image_to_the_budget() {
        let image = || attachment("shot.png", "image/png");
        let notes = || attachment("notes.txt", "text/plain");
        let history = [
            user_with("old", vec![image()]),
            user_with("mid", vec![image(), notes()]),
            user_with("new", vec![image()]),
        ];
        // "old", "mid" and "new" are one token each.
        let two_messages = 2 * (IMAGE_ATTACHMENT_TOKENS + 1);

        let kept = compacted(&history, two_messages);
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[0].attachments, [image(), notes()]);
        assert_eq!(kept[1].attachments, [image()]);

        // One token short of the second image once "new" is paid for: its
        // message keeps the text and the file, and nothing older is kept.
        let kept = compacted(&history, two_messages - 2);
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[0].content.as_deref(), Some("mid"));
        assert_eq!(kept[0].attachments, [notes()]);
        assert_eq!(kept[1].attachments, [image()]);
    }

    /// Text over the budget is cut around the message's image, not instead
    /// of it.
    #[test]
    fn compacted_history_cuts_long_text_before_dropping_its_image() {
        let budget = IMAGE_ATTACHMENT_TOKENS + 2;
        let history = [
            Message::user("older"),
            user_with(
                &"x".repeat(4 * 10),
                vec![attachment("shot.png", "image/png")],
            ),
        ];

        let kept = compacted(&history, budget);

        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].attachments.len(), 1);
        assert_eq!(kept[0].content.as_deref(), Some("xxxxxxxx\n…[truncated]"));
    }

    /// The cut follows the estimate, which counts bytes: multibyte text must
    /// not come out larger than the budget it was cut to.
    #[test]
    fn compacted_history_cuts_multibyte_text_to_the_budget() {
        let history = [Message::user("あ".repeat(100))];

        let kept = compacted(&history, 10);

        // 10 tokens are 40 bytes; 13 three-byte characters fit in them.
        let text = kept[0].content.as_deref().unwrap();
        let head = text.strip_suffix("\n…[truncated]").unwrap();
        assert_eq!(head, "あ".repeat(13));
        assert!(approx_token_count(head) <= 10);
    }

    /// An engine may record a user message that is attachments alone, with
    /// no content; it is kept as recorded. With nothing attached there is
    /// nothing to keep.
    #[test]
    fn compacted_history_keeps_attachments_sent_without_text() {
        let image = attachment("shot.png", "image/png");
        let mut image_only = user_with("", vec![image.clone()]);
        image_only.content = None;
        let mut empty = Message::user("");
        empty.content = None;
        let history = [Message::system("sys"), empty, image_only];

        let kept = compacted(&history, COMPACT_USER_MESSAGE_MAX_TOKENS);

        assert_eq!(kept.len(), 2, "{kept:?}");
        assert_eq!(kept[1].role, "user");
        assert_eq!(kept[1].content, None);
        assert_eq!(kept[1].attachments, [image]);
    }

    /// The estimate that reseeds the context after a compaction counts the
    /// images the replacement keeps, like the budget that selected them.
    #[tokio::test]
    async fn compaction_counts_kept_images_in_the_new_context_size() {
        let cwd = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let client = LlmClient::new_flaky_mock(
            0,
            LlmError::ContextWindowExceeded(String::new()),
            "the summary",
        );
        let state = AgentState::default_with_client(client)
            .with_policy(Policy::full_access())
            .with_cwd(cwd.path())
            .with_event_sender(tx);
        let session = Session::new("s".to_owned(), Arc::new(state));
        session.record(user_with("look", vec![attachment("shot.png", "image/png")]));

        let compacted = run_compaction(
            &session,
            "sub-1",
            CompactionReason::Manual,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(compacted);

        let expected = approx_history_tokens(&session.messages());
        assert!(expected > IMAGE_ATTACHMENT_TOKENS);
        assert_eq!(session.context_tokens(), expected);
        let reported = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| {
                if let EventMsg::Compacted { tokens_after, .. } = event.msg {
                    Some(u64::from(tokens_after))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(reported, expected);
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
