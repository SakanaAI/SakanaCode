//! The per-turn event pump: drain ONE submitted turn to its terminal event,
//! rendering the two output modes ([`Options::json`] decides) and appending
//! every native event to the [`EventLog`]. Returns plain values — no process
//! exit — so the orchestration in `headless` (and a future batch mode) can
//! reuse it per prompt.

use std::collections::HashMap;

use sakanacode_core::protocol::EventMsg;
use serde_json::{json, Value};

use super::event_log::EventLog;
use super::events::Events;
use super::output::Output;
use super::schema::{command_execution, oneline, turn_failed, web_search, ItemIds, Metrics};
use super::Options;
use crate::pragma::without_pragmas;
use crate::web_search::{describe, Search, Searches};

/// Drain ONE submitted turn to its terminal event: `--json` emits the
/// codex-aligned lines; otherwise each settled assistant step prints to
/// stdout as one block (deltas are buffered — stdout cannot retract a
/// failed attempt) and tool notices go to stderr. Every native event is
/// appended to `log` in both modes. Returns `(exit_code, last_message,
/// metrics)` without touching the process, so batch mode can reuse it per
/// prompt.
pub async fn drain_turn(
    events: &mut Events<'_>,
    sub_id: &str,
    opts: &Options,
    out: &mut Output,
    log: &mut EventLog,
) -> (i32, String, Metrics) {
    let mut exit_code = 0;
    let mut saw_terminal = false;
    // The in-flight model step's streamed text; committed to stdout only
    // when the step settles, discarded when a retry abandons the attempt.
    let mut step_buffer = String::new();
    // Offsets in `step_buffer` where a web search fell between two pieces of
    // text: the final message joins the pieces with nothing between them.
    let mut breaks: Vec<usize> = Vec::new();
    let mut searches = Searches::default();
    let mut last_message = String::new();
    let mut metrics = Metrics::default();
    let mut items = ItemIds::default();
    // call_id → (item id, tool, args): the started/completed pair of a
    // command shares one item id, like codex.
    let mut open_tools: HashMap<String, (String, String, String)> = HashMap::new();

    // A continuation runs under a NEW submission id, so the chain is followed
    // by adopting that id.
    let mut current_id = sub_id.to_string();
    // The continuation the host announced, until it starts or is dropped.
    let mut awaiting_continuation: Option<String> = None;

    while let Some(ev) = events.next().await {
        log.append(&ev);
        // The host abandoned the continuation it announced: the run is over.
        if let EventMsg::AutoContinuationDropped {
            submission_id,
            interrupted,
            detail,
            ..
        } = &ev.msg
        {
            if awaiting_continuation.as_deref() == Some(submission_id.as_str()) {
                // The chain stopped before completing: a failure, whatever
                // the predecessor turn did. 130 is the interrupt convention.
                exit_code = if *interrupted { 130 } else { 1 };
                let note = if *interrupted {
                    "interrupted".to_string()
                } else {
                    format!("continuation stopped: {detail}")
                };
                emit_terminal(out, opts, turn_failed(&note), &note).await;
                saw_terminal = true;
                break;
            }
            continue;
        }
        // The awaited continuation can fail before starting a turn, under an
        // id `current_id` has not adopted yet.
        if awaiting_continuation.as_deref() == Some(ev.id.as_str()) {
            if let EventMsg::Error { message, .. } = &ev.msg {
                exit_code = 1;
                emit_terminal(
                    out,
                    opts,
                    turn_failed(message),
                    &format!("error: {message}"),
                )
                .await;
                saw_terminal = true;
                break;
            }
        }
        // Only the announced continuation's own turn: a user message queued
        // ahead of it starts first, and is not the chain.
        if awaiting_continuation.as_deref() == Some(ev.id.as_str())
            && matches!(ev.msg, EventMsg::TurnStarted)
        {
            current_id = ev.id.clone();
            awaiting_continuation = None;
        }
        // Only OUR submission's events reach the payload streams. Foreign
        // ids (module-spawned subtasks, busy rejections) are recorded in the
        // log above but never rendered as this turn's output.
        if ev.id != current_id {
            continue;
        }
        // A web search is reported once: when its finished item arrives,
        // when text follows it, or when the reply or the turn ends.
        let settled = match &ev.msg {
            EventMsg::WebSearchCall {
                item_id,
                status,
                action,
                ..
            } => {
                let (first, done) = searches.on_event(item_id, status, action.clone());
                // Back-to-back searches share one break.
                if first && !step_buffer.is_empty() && breaks.last() != Some(&step_buffer.len()) {
                    breaks.push(step_buffer.len());
                }
                done.into_iter().collect()
            }
            EventMsg::AgentMessageDelta { .. } => searches.on_text(),
            EventMsg::AgentMessage { .. } | EventMsg::TurnAborted | EventMsg::Error { .. } => {
                searches.finish()
            }
            _ => Vec::new(),
        };
        report_searches(out, opts, &mut items, settled).await;
        let json_line: Option<Value> = match &ev.msg {
            EventMsg::TurnStarted => Some(json!({"type": "turn.started"})),
            // Tool-call-only steps carry an EMPTY message — skip them, or
            // they would pollute the item stream and clobber `-o`.
            EventMsg::AgentMessage { text, .. } if text.is_empty() => None,
            // The JSON item stays as stored.
            EventMsg::AgentMessage { text, .. } => Some(json!({
                "type": "item.completed",
                "item": {"id": items.next(), "type": "agent_message", "text": text},
            })),
            EventMsg::ToolCallBegin {
                call_id,
                tool,
                args,
            } => {
                let id = items.next();
                let started = json!({
                    "type": "item.started",
                    "item": command_execution(&id, tool, args, "", None),
                });
                open_tools.insert(call_id.clone(), (id, tool.clone(), args.clone()));
                Some(started)
            }
            EventMsg::ToolCallEnd {
                call_id,
                output,
                exit_code: code,
                ..
            } => {
                let (id, tool, args) = open_tools
                    .remove(call_id)
                    .unwrap_or_else(|| (items.next(), String::new(), String::new()));
                Some(json!({
                    "type": "item.completed",
                    "item": command_execution(&id, &tool, &args, output, *code),
                }))
            }
            // Informational: the core is retrying a transient API failure.
            // Not a terminal — the exit code is unaffected.
            EventMsg::StreamRetry {
                attempt,
                max_attempts,
                message,
            } => Some(json!({
                "type": "turn.retrying",
                "attempt": attempt,
                "max_attempts": max_attempts,
                "message": message,
            })),
            // The chain emits one terminal, when it settles.
            EventMsg::TurnComplete if awaiting_continuation.is_some() => None,
            EventMsg::TurnComplete => Some(metrics.turn_completed()),
            EventMsg::TurnAborted => Some(turn_failed("interrupted")),
            EventMsg::Error { message, .. } => Some(turn_failed(message)),
            _ => None,
        };
        if opts.json {
            if let Some(line) = &json_line {
                out.write(format!("{line}\n").as_bytes()).await;
            }
        }
        match ev.msg {
            EventMsg::AgentMessageDelta { delta } => {
                step_buffer.push_str(&delta);
            }
            EventMsg::AgentMessage { text, .. } => {
                // Prefer the final text; fall back to the buffered deltas when
                // it is empty (e.g. a middleware rewrote the reply away). A
                // rewritten reply has no known break points.
                let streamed = std::mem::take(&mut step_buffer);
                let breaks = std::mem::take(&mut breaks);
                let stored = !text.is_empty();
                let settled = without_pragmas(&if text.trim().is_empty() || text == streamed {
                    with_breaks(streamed, &breaks)
                } else {
                    text
                });
                if !opts.json && !settled.trim().is_empty() {
                    out.write(format!("{settled}\n").as_bytes()).await;
                }
                // `-o` saves what a script reads.
                if stored {
                    last_message = settled;
                }
            }
            EventMsg::ToolCallBegin { tool, args, .. } if !opts.json => {
                out.note(&format!("  · {tool}({})", oneline(&args))).await;
            }
            EventMsg::ToolCallEnd {
                exit_code: Some(code),
                ..
            } if !opts.json => {
                out.note(&format!("  · exit {code}")).await;
            }
            EventMsg::Compacted {
                tokens_before,
                tokens_after,
            } if !opts.json => {
                out.note(&format!(
                    "  · compacted {tokens_before} → {tokens_after} tokens"
                ))
                .await;
            }
            EventMsg::StreamRetry {
                attempt,
                max_attempts,
                ..
            } => {
                // Drop the failed attempt's text; the retry re-streams it.
                step_buffer.clear();
                breaks.clear();
                searches.retry();
                match max_attempts {
                    _ if opts.json => {}
                    Some(max_attempts) => {
                        out.note(&format!("  · reconnecting {attempt}/{max_attempts}"))
                            .await
                    }
                    None => out.note(&format!("  · reconnecting {attempt}")).await,
                }
            }
            EventMsg::TokenUsage {
                context_tokens,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
                ..
            } => {
                metrics.context_tokens = context_tokens;
                metrics.total_input_tokens = total_input_tokens;
                metrics.total_output_tokens = total_output_tokens;
                metrics.total_cached_input_tokens = total_cached_input_tokens;
            }
            // A module scheduled the next turn: this turn's terminal is not
            // the run's terminal.
            EventMsg::AutoContinuation { submission_id, .. } => {
                awaiting_continuation = Some(submission_id);
            }
            EventMsg::TurnComplete => {
                if awaiting_continuation.is_some() {
                    continue;
                }
                saw_terminal = true;
                break;
            }
            EventMsg::TurnAborted => {
                saw_terminal = true;
                if !opts.json {
                    let streamed = with_breaks(std::mem::take(&mut step_buffer), &breaks);
                    note_interrupted(out, &streamed).await;
                }
                exit_code = 130;
                break;
            }
            EventMsg::Error { message, .. } => {
                saw_terminal = true;
                if !opts.json {
                    // The buffer belongs to the failed attempt; drop it.
                    out.note(&format!("error: {message}")).await;
                }
                exit_code = 1;
                break;
            }
            _ => {}
        }
    }

    if !saw_terminal && out.stopped() {
        // The session has shut down, and the turn did not report its own end.
        // That happens when the session aborts a turn that takes too long to
        // stop, for example in a middleware hook that waits for the model.
        if opts.json {
            let line = turn_failed("interrupted");
            out.write(format!("{line}\n").as_bytes()).await;
        } else {
            note_interrupted(out, &with_breaks(step_buffer, &breaks)).await;
        }
        exit_code = 130;
    } else if !saw_terminal {
        // A stream that ends without OUR terminal event is a failure, never a
        // success: exit 1 so a harness cannot score a dead run as complete.
        if opts.json {
            let line = turn_failed("event stream ended without a terminal event");
            out.write(format!("{line}\n").as_bytes()).await;
        } else {
            out.note("error: event stream ended without a terminal event")
                .await;
        }
        exit_code = 1;
    }

    (exit_code, last_message, metrics)
}

/// Text mode's end of an interrupted turn: the reply that had streamed so far
/// on stdout, then a note on stderr.
async fn note_interrupted(out: &mut Output, streamed: &str) {
    // An interrupt is not a retry: the text that had streamed is part of the
    // reply, so keep it.
    let partial = without_pragmas(streamed);
    if !partial.trim().is_empty() {
        out.write(format!("{partial}\n").as_bytes()).await;
    }
    out.note("[interrupted]").await;
}

/// Emit the run's one terminal: a JSON line under `--json`, else a stderr
/// note. For the chain-settling paths, which end the run outside the match.
async fn emit_terminal(out: &mut Output, opts: &Options, line: Value, note: &str) {
    if opts.json {
        out.write(format!("{line}\n").as_bytes()).await;
    } else {
        out.note(&format!("[{note}]")).await;
    }
}

/// `text` with a paragraph break at each of `breaks` (ascending byte
/// offsets). A break with no text after it separates nothing and is dropped.
fn with_breaks(mut text: String, breaks: &[usize]) -> String {
    let end = text.len();
    for &at in breaks.iter().rev().filter(|&&at| at < end) {
        text.insert_str(at, "\n\n");
    }
    text
}

/// Report settled web searches: codex `web_search` items under `--json`,
/// else notes on stderr.
async fn report_searches(
    out: &mut Output,
    opts: &Options,
    items: &mut ItemIds,
    searches: Vec<Search>,
) {
    for search in searches {
        if opts.json {
            let line = json!({
                "type": "item.completed",
                "item": web_search(&items.next(), &search),
            });
            out.write(format!("{line}\n").as_bytes()).await;
        } else {
            let query = describe(search.action.as_ref()).1;
            let failed = if search.failed { " failed" } else { "" };
            out.note(&format!("  · web_search({query}){failed}")).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::with_breaks;

    /// The pieces of a reply around its web searches read as paragraphs.
    #[test]
    fn breaks_separate_the_text_around_a_search() {
        let joined = "Searching.Searching again.Answer.".to_string();
        assert_eq!(
            with_breaks(joined.clone(), &[10, 26]),
            "Searching.\n\nSearching again.\n\nAnswer."
        );
        assert_eq!(with_breaks(joined.clone(), &[]), joined);
        // A search with no text after it leaves no trailing blank lines.
        assert_eq!(with_breaks("Searching.".to_string(), &[10]), "Searching.");
    }
}
