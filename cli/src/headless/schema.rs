//! The codex `exec` output contract: the JSON Lines item shapes, the turn's
//! token metrics, and the text-mode footer derived from them. Pure data —
//! no IO and no session — so the schema is testable (and reusable by a
//! future batch surface) without running a turn.

use serde_json::{json, Value};

use crate::web_search::{describe, Search};

/// codex-style item ids: `item_0`, `item_1`, … in emission order.
#[derive(Default)]
pub struct ItemIds(usize);

impl ItemIds {
    pub fn next(&mut self) -> String {
        let id = format!("item_{}", self.0);
        self.0 += 1;
        id
    }
}

/// A codex `command_execution` item. `exit_code: None` before the process
/// exits (the `item.started` shape); the completed shape carries the code
/// and its pass/fail status.
pub fn command_execution(
    id: &str,
    tool: &str,
    args: &str,
    output: &str,
    exit_code: Option<i32>,
    completed: bool,
) -> Value {
    let status = match exit_code {
        _ if !completed => "in_progress",
        Some(c) if c != 0 => "failed",
        _ => "completed",
    };
    json!({
        "id": id,
        "type": "command_execution",
        "command": format!("{tool}({})", oneline(args)),
        "aggregated_output": output,
        "exit_code": exit_code,
        "status": status,
    })
}

/// A codex `web_search` item, emitted once per search when it settles.
/// `action` is the provider's own, null when it reported none; `query` is
/// its one-line summary, safe to print.
pub fn web_search(id: &str, search: &Search) -> Value {
    let status = if search.failed { "failed" } else { "completed" };
    json!({
        "id": id,
        "type": "web_search",
        "query": describe(search.action.as_ref()).1,
        "action": search.action,
        "status": status,
    })
}

/// A codex `turn.failed` line.
pub fn turn_failed(message: &str) -> Value {
    json!({"type": "turn.failed", "error": {"message": message}})
}

/// The turn's token metrics, from the last `TokenUsage` event.
#[derive(Default)]
pub struct Metrics {
    pub context_tokens: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_input_tokens: u64,
}

impl Metrics {
    /// The codex `turn.completed` line: their usage fields, plus sakanacode's
    /// `context_tokens` as an extra.
    pub fn turn_completed(&self) -> Value {
        json!({
            "type": "turn.completed",
            "usage": {
                "input_tokens": self.total_input_tokens,
                "cached_input_tokens": self.total_cached_input_tokens,
                "output_tokens": self.total_output_tokens,
                "reasoning_output_tokens": 0,
                "context_tokens": self.context_tokens,
            },
        })
    }

    /// The text-mode footer value line under `tokens used`.
    pub fn footer(&self, outcome: &str, secs: f32) -> String {
        format!(
            "in {} (cached {}) · out {} · context {} · {outcome} in {secs:.1}s",
            self.total_input_tokens,
            self.total_cached_input_tokens,
            self.total_output_tokens,
            self.context_tokens
        )
    }
}

/// The word the footer ends with, from the exit code.
pub fn outcome_word(exit_code: i32) -> &'static str {
    match exit_code {
        0 => "complete",
        130 => "interrupted",
        _ => "error",
    }
}

/// Collapse a tool `args` blob to a single diagnostic line, clipped to 120
/// characters (chars, not bytes, so multibyte args don't truncate early).
pub fn oneline(s: &str) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 120 {
        let clipped: String = flat.chars().take(119).collect();
        format!("{clipped}…")
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_search::Searches;

    /// A settled search says what it looked for and how it ended. One that
    /// failed, or whose provider gave no action, still has its item.
    #[test]
    fn web_search_items_cover_failed_and_actionless_searches() {
        let mut searches = Searches::default();
        let action = json!({"type": "search", "query": "fugu"});
        let done = searches
            .on_event("a", "completed", Some(action.clone()))
            .1
            .expect("the finished item reports the search");
        assert_eq!(
            web_search("item_0", &done),
            json!({
                "id": "item_0",
                "type": "web_search",
                "query": "fugu",
                "action": action,
                "status": "completed",
            })
        );
        searches.on_event("b", "failed", None);
        let item = web_search("item_1", &searches.finish()[0]);
        assert_eq!(item["status"], "failed");
        assert_eq!(item["query"], "");
        assert!(item["action"].is_null());
    }

    /// The JSON lines match the codex `exec` schema a harness expects.
    #[test]
    fn json_lines_speak_the_codex_schema() {
        let mut ids = ItemIds::default();
        // A command's started/completed pair shares one item id.
        let id = ids.next();
        let started = command_execution(&id, "bash", r#"{"command":"ls"}"#, "", None, false);
        assert_eq!(started["id"], "item_0");
        assert_eq!(started["type"], "command_execution");
        assert_eq!(started["status"], "in_progress");
        assert_eq!(started["exit_code"], Value::Null);
        let done = command_execution(&id, "bash", r#"{"command":"ls"}"#, "ok", Some(0), true);
        assert_eq!(done["id"], "item_0");
        assert_eq!(done["status"], "completed");
        let empty_done = command_execution(&id, "read_file", "{}", "", None, true);
        assert_eq!(empty_done["status"], "completed");
        let failed = command_execution(&ids.next(), "bash", "{}", "boom", Some(2), true);
        assert_eq!(failed["id"], "item_1");
        assert_eq!(failed["status"], "failed");

        let m = Metrics {
            context_tokens: 1500,
            total_input_tokens: 2500,
            total_output_tokens: 250,
            total_cached_input_tokens: 1000,
        };
        let done = m.turn_completed();
        assert_eq!(done["type"], "turn.completed");
        assert_eq!(done["usage"]["input_tokens"], 2500);
        assert_eq!(done["usage"]["cached_input_tokens"], 1000);
        assert_eq!(done["usage"]["output_tokens"], 250);
        assert_eq!(done["usage"]["context_tokens"], 1500);

        let failed = turn_failed("interrupted");
        assert_eq!(failed["type"], "turn.failed");
        assert_eq!(failed["error"]["message"], "interrupted");
    }

    /// The text footer carries the metrics and the outcome.
    #[test]
    fn the_footer_reads_metrics_and_outcome() {
        let m = Metrics {
            context_tokens: 1500,
            total_input_tokens: 2500,
            total_output_tokens: 250,
            total_cached_input_tokens: 1000,
        };
        assert_eq!(
            m.footer(outcome_word(0), 1.84),
            "in 2500 (cached 1000) · out 250 · context 1500 · complete in 1.8s"
        );
        assert_eq!(outcome_word(130), "interrupted");
        assert_eq!(outcome_word(1), "error");
    }
}
