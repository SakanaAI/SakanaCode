//! The workspace's prompt history — what `Up` walks back through and `Ctrl+R`
//! searches.
//!
//! Per workspace, in `.sakana/history.jsonl` beside the transcripts, because
//! a prompt is about the project it was typed at. JSON Lines rather than
//! plain text so a Shift+Enter prompt survives a round trip as ONE entry.
//!
//! Writes are APPENDS, never rewrites: two terminals open on one workspace
//! both add to the same file, and a read-modify-write would have each of them
//! quietly drop the other's prompts. Trimming happens on load, where a full
//! rewrite only discards what is already too old to reach.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Entries kept in memory, newest last: what `Up` and `Ctrl+R` go through.
const MAX_ENTRIES: usize = 200;

/// How far the on-disk file may run past [`MAX_ENTRIES`] before a load trims it.
const TRIM_AT: usize = MAX_ENTRIES * 5;

/// This workspace's past prompts, plus the state of an `Up`/`Down` walk
/// through them.
pub struct History {
    path: PathBuf,
    /// Oldest first.
    entries: Vec<String>,
    /// Where the walk sits in `entries`; `None` when not walking.
    at: Option<usize>,
    /// The draft the walk interrupted, restored by stepping past the newest.
    draft: String,
    /// What the composer held when the walk started: only entries beginning
    /// with it are visited, so `Up` after typing `cargo` finds cargo lines.
    prefix: String,
    /// Whether a failed write was already reported — once per session, not
    /// per prompt.
    warned: bool,
}

impl History {
    /// Load this workspace's prompts. A missing, unreadable, or partly
    /// corrupt file reads as whatever could be recovered: history is a
    /// convenience, and no failure here is worth delaying a session over.
    pub fn load(cwd: &Path) -> Self {
        let path = cwd.join(".sakana").join("history.jsonl");
        let all: Vec<String> = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<String>(line).ok())
            .filter(|entry| !entry.trim().is_empty())
            .collect();
        if all.len() > TRIM_AT {
            // Best-effort: a failed trim only means trying again next launch.
            let _ = rewrite(&path, &all[all.len() - MAX_ENTRIES..]);
        }
        let start = all.len().saturating_sub(MAX_ENTRIES);
        Self {
            path,
            entries: all[start..].to_vec(),
            at: None,
            draft: String::new(),
            prefix: String::new(),
            warned: false,
        }
    }

    /// The prompts kept in memory, oldest first.
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Record a submitted prompt, in memory and on disk. An immediate repeat
    /// is not recorded, as in any shell. Returns the first write failure
    /// only: a read-only workspace gets one notice, not one per prompt.
    pub fn remember(&mut self, text: &str) -> Option<std::io::Error> {
        if self.entries.last().is_some_and(|last| last == text) {
            return None;
        }
        self.entries.push(text.to_string());
        match append(&self.path, text) {
            Err(e) if !self.warned => {
                self.warned = true;
                Some(e)
            }
            _ => None,
        }
    }

    /// Step to the previous matching prompt. The first step remembers the
    /// draft and the prefix to match; later steps keep walking under it.
    /// `None` when nothing older matches — the walk holds rather than
    /// emptying the composer.
    pub fn prev(&mut self, current: &str) -> Option<&str> {
        if self.at.is_none() {
            self.draft = current.to_string();
            self.prefix = current.to_string();
        }
        let mut i = self.at.unwrap_or(self.entries.len());
        while i > 0 {
            i -= 1;
            if self.entries[i].starts_with(&self.prefix) {
                self.at = Some(i);
                return Some(&self.entries[i]);
            }
        }
        None
    }

    /// Step to the next matching prompt, or past the newest back to the
    /// draft the walk interrupted. `None` when not walking.
    pub fn next(&mut self) -> Option<String> {
        let mut i = self.at?;
        while i + 1 < self.entries.len() {
            i += 1;
            if self.entries[i].starts_with(&self.prefix) {
                self.at = Some(i);
                return Some(self.entries[i].clone());
            }
        }
        self.at = None;
        Some(std::mem::take(&mut self.draft))
    }

    /// Any edit ends the walk, so the next `Up` starts fresh from what is on
    /// screen and typing never fights the arrows.
    pub fn end_walk(&mut self) {
        self.at = None;
    }

    pub fn walking(&self) -> bool {
        self.at.is_some()
    }
}

fn append(path: &Path, entry: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{line}")
}

fn rewrite(path: &Path, entries: &[String]) -> std::io::Result<()> {
    let mut body = String::new();
    for entry in entries {
        body.push_str(&serde_json::to_string(entry).map_err(std::io::Error::other)?);
        body.push('\n');
    }
    std::fs::write(path, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(ws: &tempfile::TempDir) -> PathBuf {
        ws.path().join(".sakana/history.jsonl")
    }

    #[test]
    fn empty_workspace_has_no_history() {
        let ws = tempfile::tempdir().unwrap();
        assert!(History::load(ws.path()).entries().is_empty());
    }

    #[test]
    fn prompts_round_trip_oldest_first() {
        let ws = tempfile::tempdir().unwrap();
        let mut h = History::load(ws.path());
        assert!(h.remember("first").is_none());
        assert!(h.remember("second").is_none());
        assert_eq!(History::load(ws.path()).entries(), ["first", "second"]);
    }

    /// The reason for JSON Lines: a Shift+Enter prompt is ONE entry.
    #[test]
    fn a_multiline_prompt_stays_one_entry() {
        let ws = tempfile::tempdir().unwrap();
        History::load(ws.path()).remember("fix this:\n\n    let x = 1;\n");
        assert_eq!(
            History::load(ws.path()).entries(),
            ["fix this:\n\n    let x = 1;\n"]
        );
    }

    /// A corrupt line is skipped, not fatal — the rest still loads.
    #[test]
    fn a_damaged_line_does_not_lose_the_file() {
        let ws = tempfile::tempdir().unwrap();
        History::load(ws.path()).remember("good");
        let mut text = std::fs::read_to_string(file(&ws)).unwrap();
        text.push_str("{ not a json string\n");
        std::fs::write(file(&ws), text).unwrap();
        History::load(ws.path()).remember("also good");
        assert_eq!(History::load(ws.path()).entries(), ["good", "also good"]);
    }

    /// An oversized file is trimmed on load, and keeps the NEWEST entries.
    #[test]
    fn an_oversized_file_is_trimmed_to_the_newest() {
        let ws = tempfile::tempdir().unwrap();
        let mut h = History::load(ws.path());
        for i in 0..TRIM_AT + 10 {
            h.remember(&format!("prompt {i}"));
        }
        let loaded = History::load(ws.path());
        assert_eq!(loaded.entries().len(), MAX_ENTRIES);
        assert_eq!(
            loaded.entries().last().unwrap(),
            &format!("prompt {}", TRIM_AT + 9)
        );
        // The trim reached disk, so the next load is already the short one.
        let lines = std::fs::read_to_string(file(&ws)).unwrap();
        assert_eq!(lines.lines().count(), MAX_ENTRIES);
    }

    #[test]
    fn the_same_prompt_twice_is_one_entry() {
        let ws = tempfile::tempdir().unwrap();
        let mut h = History::load(ws.path());
        h.remember("same");
        h.remember("same");
        assert_eq!(h.entries(), ["same"]);
        assert_eq!(History::load(ws.path()).entries(), ["same"]);
    }

    /// A write failure is reported once; later prompts stay in memory.
    #[test]
    fn a_failed_write_is_reported_once() {
        let ws = tempfile::tempdir().unwrap();
        // A FILE where the `.sakana` directory should be, so create_dir_all fails.
        std::fs::write(ws.path().join(".sakana"), "").unwrap();
        let mut h = History::load(ws.path());
        assert!(h.remember("one").is_some());
        assert!(h.remember("two").is_none());
        assert_eq!(h.entries(), ["one", "two"]);
    }

    #[test]
    fn the_walk_filters_by_prefix_and_restores_the_draft() {
        let ws = tempfile::tempdir().unwrap();
        let mut h = History::load(ws.path());
        h.remember("cargo test");
        h.remember("explain the policy module");
        h.remember("cargo clippy");

        assert_eq!(h.prev("cargo"), Some("cargo clippy"));
        assert_eq!(h.prev("cargo clippy"), Some("cargo test"));
        // Nothing older matches: the walk holds.
        assert_eq!(h.prev("cargo test"), None);
        assert_eq!(h.next().as_deref(), Some("cargo clippy"));
        // Past the newest is the draft the walk started from.
        assert_eq!(h.next().as_deref(), Some("cargo"));
        assert_eq!(h.next(), None);
    }

    #[test]
    fn ending_the_walk_restarts_it_from_the_current_text() {
        let ws = tempfile::tempdir().unwrap();
        let mut h = History::load(ws.path());
        h.remember("alpha");
        h.remember("beta");
        assert_eq!(h.prev(""), Some("beta"));
        h.end_walk();
        assert_eq!(h.prev("beta!"), None);
        assert_eq!(h.prev(""), Some("beta"));
    }
}
