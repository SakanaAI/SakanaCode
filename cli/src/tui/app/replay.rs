//! Replaying a resumed session into the on-screen transcript.
//!
//! The core's `history_events` replays the log as the events a live client
//! would have seen. They go through the fold a live turn goes through
//! ([`App::on_core_event`]), so a resumed conversation reads like the one you
//! left, by the same rules.

use std::collections::HashSet;
use std::path::Path;

use sakanacode_core::protocol::{Event, EventMsg};
use sakanacode_core::transcript::{self, Record};

use super::op::Operation;
use super::{App, Block};

/// The submission the replayed events are folded as.
const REPLAY: &str = "replay";

impl App {
    /// Rebuild the on-screen transcript and last reported context size of
    /// the session. Returns how many blocks the log made.
    ///
    /// Shows everything that was said, the same history the desktop app shows:
    /// compaction shrinks what the model keeps, not what the user can read back
    /// (or open with Ctrl+O).
    ///
    /// Best-effort like every transcript read: an unreadable log replays as
    /// nothing, and the session still opens.
    ///
    /// The log is not quite a live stream, and this is where they differ:
    /// - A prompt is an event here; a live one is on screen once sent.
    /// - There are no turn events, and a user message can sit between a call
    ///   and its result (a tool's image, a steered message). So one turn
    ///   holds what is in flight until an error or the end of the log.
    /// - A logged search is final, so it is its row at once, whatever its
    ///   status. A live one is tracked by id until its details arrive.
    /// - There are no timings, so replayed cards show none.
    pub(super) fn replay_session(&mut self) -> usize {
        let path = transcript::session_file_path(&self.cwd, &self.session_id);
        self.context_tokens = None;
        let Ok(events) = transcript::history_events(&path) else {
            return 0;
        };
        let commands = logged_commands(&path);
        let first = self.transcript.blocks().len();
        let event = |msg| Event {
            id: REPLAY.to_owned(),
            sender_id: String::new(),
            msg,
        };
        for (_, msg) in events {
            match msg {
                EventMsg::UserMessage(input) => {
                    let text = input.text();
                    if !text.trim().is_empty() {
                        self.commit(Block::prompt(text.to_owned(), commands.contains(text)));
                    }
                }
                EventMsg::WebSearchCall { status, action, .. } => {
                    self.commit(Block::WebSearch {
                        action,
                        failed: status == "failed",
                        duration: None,
                    });
                }
                msg => {
                    if !self.op.is_active() {
                        self.on_core_event(event(EventMsg::TurnStarted));
                    }
                    self.on_core_event(event(msg));
                }
            }
        }
        // End the turn the replay opened. It is history, not an outcome
        // the terminal is told about.
        self.on_core_event(event(EventMsg::TurnComplete));
        self.op = Operation::Idle(None);
        // What the fold timed was the replay.
        self.transcript.clear_durations(first);
        self.transcript.blocks().len() - first
    }
}

/// The prompts in the log at `path` that were sent as registered commands.
fn logged_commands(path: &Path) -> HashSet<String> {
    // The replayed events do not say which prompts were commands. Nor can the
    // session's own list: it is empty until its middleware has run, and the
    // replay is in the terminal's scrollback by then.
    let records = transcript::read_records(path).unwrap_or_default();
    records
        .into_iter()
        .filter_map(|record| match record {
            Record::Message { message, .. } if message.is_cmd => message.content,
            _ => None,
        })
        .collect()
}

// ── tests ─────────────────────────────────────────────────────────────────
// Drives the real reader over real on-disk transcripts and asserts on what
// the view would SHOW.
//
// Records are written as the JSONL the core produces rather than through its
// writer: the writer takes a `Message`, and that type is deliberately not
// nameable from a frontend. Parsing stays the core's — these fixtures go in
// through `read_records` — so a format change surfaces here as a failing
// test rather than as a silent behaviour change.
#[cfg(test)]
mod tests {
    use super::super::test_support::{in_skill_color, mk_in};
    use super::*;
    use crate::sessions::fixture::{calls, compaction, message, result, seed, token_usage};

    /// An app that replayed session `id` of the workspace `cwd`.
    fn replayed(cwd: &Path, id: &str) -> App {
        let mut app = mk_in(cwd.to_path_buf());
        app.session_id = id.to_owned();
        app.replay_session();
        app
    }

    /// What the replay put on screen, under the banner.
    fn shown(app: &App) -> &[Block] {
        &app.transcript.blocks()[1..]
    }

    /// A resumed session prints at the saved `/verbosity` level: in quiet,
    /// the calls between two replies are one row.
    #[tokio::test]
    async fn replay_prints_at_the_saved_verbosity() {
        let command = |id: &str| calls("", id, "bash", r#"{"command":"make"}"#);
        let (cwd, id) = seed(
            "replay_verbosity",
            &[
                message("user", "build it"),
                command("c1"),
                result("c1", Some(0), "exit code 0\nnoise"),
                command("c2"),
                result("c2", Some(0), "exit code 0\nnoise"),
                message("assistant", "green"),
            ],
        );
        let mut app = mk_in(cwd.clone());
        app.restore_verbosity(Some("quiet"));
        app.show_resumed_session(id);
        let rows: Vec<String> = app
            .take_unflushed_lines(80)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let row = "● 2 tool calls  Ran 2";
        assert_eq!(rows.iter().filter(|r| *r == row).count(), 1, "{rows:#?}");
        assert!(!rows.iter().any(|r| r.contains("noise")), "{rows:#?}");
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Calls that never got to their end are not shown as done at any level: one
    /// an interrupt answered, and one the core answers for a session that was
    /// cut off.
    #[tokio::test]
    async fn replay_shows_calls_that_were_cut_short() {
        let deploy = |id: &str| calls("", id, "deploy", r#"{"name":"site"}"#);
        let (cwd, id) = seed(
            "replay_cut_short",
            &[
                message("user", "ship it"),
                deploy("c1"),
                result("c1", None, "done"),
                deploy("c2"),
                result("c2", None, "tool call aborted"),
                calls("", "c3", "run_sub_agent", r#"{"name":"docs"}"#),
            ],
        );
        for level in ["normal", "quiet"] {
            let mut app = mk_in(cwd.clone());
            app.restore_verbosity(Some(level));
            app.show_resumed_session(id.clone());
            let rows: Vec<String> = app
                .take_unflushed_lines(80)
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect();
            for row in [
                "● deploy  site",
                "● deploy  failed  site",
                "│ tool call aborted",
                "● Agent  failed  docs",
            ] {
                assert!(
                    rows.iter().any(|r| r.trim_end() == row),
                    "{level}, {row}: {rows:#?}"
                );
            }
            assert!(
                rows.iter().any(|r| r.contains("agent_aborted")),
                "{level}: {rows:#?}"
            );
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// The replayed view pairs each tool call back with its result and drops
    /// the system prompt — what the user reads is the conversation, not the
    /// plumbing.
    #[tokio::test]
    async fn replay_folds_a_transcript_into_blocks() {
        let (cwd, id) = seed(
            "replay_fold",
            &[
                message("system", "you are sakanacode"),
                message("user", "build it"),
                calls(
                    "running the build",
                    "c1",
                    "bash",
                    r#"{"command":"cargo build"}"#,
                ),
                result("c1", Some(0), "exit code 0\nFinished"),
                message("assistant", "green"),
            ],
        );
        let app = replayed(&cwd, &id);
        match shown(&app) {
            [Block::User(u), Block::Assistant(a1), Block::Tool {
                tool,
                args,
                output,
                is_error,
                duration,
                seq: 0,
            }, Block::Assistant(a2)] => {
                assert_eq!(u, "build it");
                assert_eq!(a1, "running the build");
                assert_eq!(tool, "bash");
                assert_eq!(args, r#"{"command":"cargo build"}"#);
                assert!(output.contains("Finished"));
                assert!(!is_error);
                assert!(duration.is_none(), "the log has no timings to replay");
                assert_eq!(a2, "green");
            }
            other => panic!("unexpected replay: {} blocks", other.len()),
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A command replays as the command it was sent as. The log says so: the
    /// resumed session has no commands of its own yet, and a prompt that only
    /// looks like one stays plain.
    #[tokio::test]
    async fn replay_marks_the_prompts_sent_as_commands() {
        let command =
            r#"{"type":"message","ts":1,"role":"user","content":"/deploy now","is_cmd":true}"#;
        let (cwd, id) = seed(
            "replay_command",
            &[
                message("user", "/nope now"),
                command.to_string(),
                message("assistant", "deployed"),
            ],
        );
        let mut app = replayed(&cwd, &id);
        assert!(app.ext_cmds.is_empty());
        assert!(matches!(
            shown(&app),
            [Block::User(plain), Block::Command(command), Block::Assistant(_)]
                if plain == "/nope now" && command == "/deploy now"
        ));
        assert_eq!(in_skill_color(&app.take_unflushed_lines(80)), ["/deploy"]);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A provider web search replays as its row. The log keeps the reply as
    /// one text, so the rows come ahead of it rather than where they fell.
    #[tokio::test]
    async fn replay_shows_provider_web_searches() {
        let searched = format!(
            r#"{{"type":"message","ts":1,"role":"assistant","content":"Found it.","response_items":{}}}"#,
            serde_json::json!([
                {"id": "msg_1", "type": "message"},
                {"id": "ws_1", "type": "web_search_call", "status": "completed",
                 "action": {"type": "search", "query": "fugu"}},
            ])
        );
        let (cwd, id) = seed("replay_search", &[message("user", "find it"), searched]);
        let app = replayed(&cwd, &id);
        match shown(&app) {
            [Block::User(_), Block::WebSearch {
                action: Some(action),
                failed: false,
                duration: None,
            }, Block::Assistant(text)] => {
                assert_eq!(action["query"], "fugu");
                assert_eq!(text, "Found it.");
            }
            other => panic!("unexpected replay: {} blocks", other.len()),
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A search the provider gave no details for keeps its place: above the
    /// calls of its reply, and above the next prompt, as a live turn shows it.
    #[tokio::test]
    async fn replay_keeps_a_bare_search_in_its_reply() {
        let bare = |id: &str, calls: &str| {
            format!(
                r#"{{"type":"message","ts":1,"role":"assistant","content":"","response_items":{}{calls}}}"#,
                serde_json::json!([{"id": id, "type": "web_search_call", "status": "completed"}])
            )
        };
        let (cwd, id) = seed(
            "replay_bare_search",
            &[
                message("user", "look"),
                bare(
                    "ws_1",
                    r#","tool_calls":[{"id":"c1","type":"function","function":{"name":"bash","arguments":"{}"}}]"#,
                ),
                result("c1", Some(0), "ran"),
                bare("ws_2", ""),
                message("user", "next"),
                message("assistant", "done"),
            ],
        );
        let app = replayed(&cwd, &id);
        let kinds: Vec<&str> = shown(&app)
            .iter()
            .map(|block| match block {
                Block::User(_) => "prompt",
                Block::WebSearch { action: None, .. } => "search",
                Block::Tool { .. } => "call",
                Block::Assistant(_) => "reply",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            ["prompt", "search", "call", "search", "prompt", "reply"]
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// The searches of one reply keep the order the log has them in, one
    /// without details included.
    #[tokio::test]
    async fn replay_keeps_consecutive_searches_in_order() {
        let searched = format!(
            r#"{{"type":"message","ts":1,"role":"assistant","content":"Found it.","response_items":{}}}"#,
            serde_json::json!([
                {"id": "ws_1", "type": "web_search_call", "status": "failed"},
                {"id": "ws_2", "type": "web_search_call", "status": "completed",
                 "action": {"type": "search", "query": "fugu"}},
            ])
        );
        let (cwd, id) = seed(
            "replay_search_order",
            &[message("user", "find it"), searched],
        );
        let app = replayed(&cwd, &id);
        let failed: Vec<bool> = shown(&app)
            .iter()
            .filter_map(|block| match block {
                Block::WebSearch { failed, .. } => Some(*failed),
                _ => None,
            })
            .collect();
        assert_eq!(failed, [true, false]);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// One logged reply holding one provider search.
    fn searched(item_id: &str, status: &str, query: &str) -> String {
        format!(
            r#"{{"type":"message","ts":1,"role":"assistant","content":"Found it.","response_items":{}}}"#,
            serde_json::json!([
                {"id": item_id, "type": "web_search_call", "status": status,
                 "action": {"type": "search", "query": query}},
            ])
        )
    }

    fn search_rows(app: &App) -> usize {
        let is_search = |block: &&Block| matches!(block, Block::WebSearch { .. });
        shown(app).iter().filter(is_search).count()
    }

    /// Item ids are the provider's, and nothing makes them unique across
    /// turns: a later search under an id already seen is still its own row.
    #[tokio::test]
    async fn replay_shows_a_search_whose_id_an_earlier_turn_used() {
        let (cwd, id) = seed(
            "replay_search_same_id",
            &[
                message("user", "find it"),
                searched("ws_1", "completed", "fugu"),
                message("user", "again"),
                searched("ws_1", "completed", "ponzu"),
            ],
        );
        assert_eq!(search_rows(&replayed(&cwd, &id)), 2);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A search logged before it completed keeps its row and its query.
    #[tokio::test]
    async fn replay_shows_a_search_logged_as_incomplete() {
        let (cwd, id) = seed(
            "replay_search_incomplete",
            &[
                message("user", "find it"),
                searched("ws_1", "incomplete", "fugu"),
            ],
        );
        assert_eq!(search_rows(&replayed(&cwd, &id)), 1);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A recorded non-zero exit code replays as a failed card, the same mark
    /// the live turn painted. An exit code inside the output decides nothing: a
    /// file that merely holds the words is a read that passed. An empty
    /// assistant message is not a block of its own.
    #[tokio::test]
    async fn replay_marks_failed_tool_calls() {
        let (cwd, id) = seed(
            "replay_failed",
            &[
                calls("", "c1", "bash", "{}"),
                result("c1", Some(1), "exit code 1\nboom"),
                calls("", "c2", "read_file", "{}"),
                result("c2", None, "Build log\nexit code 1"),
            ],
        );
        let app = replayed(&cwd, &id);
        let failed: Vec<bool> = shown(&app)
            .iter()
            .map(|block| matches!(block, Block::Tool { is_error: true, .. }))
            .collect();
        assert_eq!(failed, [true, false]);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Parallel calls log their results as they finish, and the replay
    /// keeps that order, as the live chat printed them. Each carries the
    /// number of its begin event, for the Ctrl+O view to list them by.
    #[tokio::test]
    async fn replay_numbers_parallel_calls_by_start() {
        let both = r#"{"type":"message","ts":1,"role":"assistant","content":"","tool_calls":[{"id":"a","type":"function","function":{"name":"bash","arguments":"{\"command\":\"slow\"}"}},{"id":"b","type":"function","function":{"name":"bash","arguments":"{\"command\":\"fast\"}"}}]}"#;
        let (cwd, id) = seed(
            "replay_parallel",
            &[
                message("user", "run both"),
                both.to_string(),
                result("b", Some(0), "fast done"),
                result("a", Some(0), "slow done"),
            ],
        );
        let app = replayed(&cwd, &id);
        let calls: Vec<(usize, &str)> = shown(&app)
            .iter()
            .filter_map(|block| match block {
                Block::Tool { output, seq, .. } => Some((*seq, output.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(calls, [(1, "fast done"), (0, "slow done")]);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A compaction changes what the model keeps, not what the user reads
    /// back: the folded turns and their tool output stay, and the summary
    /// the model was handed is not shown as something the user said.
    #[tokio::test]
    async fn replay_keeps_what_was_said_across_compaction() {
        let (cwd, id) = seed(
            "replay_compacted",
            &[
                message("user", "before the fold"),
                calls("", "c1", "bash", "{}"),
                result("c1", Some(0), "built"),
                compaction("the summary stands in"),
                message("assistant", "after the fold"),
            ],
        );
        let app = replayed(&cwd, &id);
        match shown(&app) {
            [Block::User(u), Block::Tool { output, .. }, Block::Raw(mark), Block::Assistant(a)] => {
                assert_eq!(u, "before the fold");
                assert_eq!(output, "built");
                assert_eq!(mark, "· Compacted 100 → 10 tokens");
                assert_eq!(a, "after the fold");
            }
            other => panic!("unexpected replay: {} blocks", other.len()),
        }
        // A session with no log replays as nothing rather than failing.
        assert!(shown(&replayed(&cwd, "no-such-session")).is_empty());
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A user message recorded between a call and its result (a steered
    /// message, a tool's image) does not end the turn: the result that
    /// follows it still finds its call.
    #[tokio::test]
    async fn replay_keeps_a_call_open_across_a_user_message() {
        let both = r#"{"type":"message","ts":1,"role":"assistant","content":"","tool_calls":[{"id":"a","type":"function","function":{"name":"bash","arguments":"{}"}},{"id":"b","type":"function","function":{"name":"bash","arguments":"{}"}}]}"#;
        let (cwd, id) = seed(
            "replay_mid_turn",
            &[
                message("user", "run both"),
                both.to_string(),
                result("a", Some(0), "first"),
                message("user", "and hurry"),
                result("b", Some(0), "second"),
            ],
        );
        let app = replayed(&cwd, &id);
        match shown(&app) {
            [Block::User(_), Block::Tool { output: a, .. }, Block::User(steered), Block::Tool { output: b, .. }] =>
            {
                assert_eq!((a.as_str(), b.as_str()), ("first", "second"));
                assert_eq!(steered, "and hurry");
            }
            other => panic!("unexpected replay: {} blocks", other.len()),
        }
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A failed turn ends as a live one does, with its note, and what the
    /// log holds after it replays as usual. The core answers a call the turn
    /// cut short, so it keeps its row; a result with no call in the log has
    /// none, as a live one has none.
    #[tokio::test]
    async fn replay_ends_a_failed_turn_and_goes_on() {
        let failed = r#"{"type":"turn_failed","ts":2,"turn_id":"t","message":"stream disconnected","error_code":"llm.stream","params":{}}"#;
        let (cwd, id) = seed(
            "replay_failed_turn",
            &[
                message("user", "first try"),
                calls("", "cut", "bash", "{}"),
                failed.to_string(),
                result("stray", Some(0), "no call for this"),
                message("user", "again"),
                calls("", "c2", "bash", "{}"),
                result("c2", Some(0), "done"),
            ],
        );
        let app = replayed(&cwd, &id);
        match shown(&app) {
            [Block::User(_), Block::Tool { output: cut, .. }, Block::Stopped(note), Block::User(_), Block::Tool { output, .. }] =>
            {
                assert!(cut.contains("agent_aborted"), "{cut}");
                assert_eq!(note, "Error: stream disconnected");
                assert_eq!(output, "done");
            }
            other => panic!("unexpected replay: {} blocks", other.len()),
        }
        assert!(!app.is_busy(), "the replay leaves no turn running");
        assert_eq!(app.status(), crate::tui::status::Status::Idle);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Replay restores the last `TokenUsage` context count so `/compact` and
    /// context displays have the settled size before the next reply arrives.
    #[tokio::test]
    async fn replay_restores_the_latest_context_tokens() {
        let (cwd, id) = seed(
            "replay_usage",
            &[
                message("user", "first"),
                message("assistant", "one"),
                token_usage(1_200),
                message("user", "second"),
                message("assistant", "two"),
                token_usage(3_400),
            ],
        );
        let mut app = replayed(&cwd, &id);
        assert_eq!(shown(&app).len(), 4);
        assert_eq!(app.context_tokens, Some(3_400));
        // A session with no count does not keep the last one's.
        app.session_id = "no-such-session".to_owned();
        app.replay_session();
        assert_eq!(app.context_tokens, None);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
