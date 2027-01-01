//! The workspace's past sessions, as the picker needs to see them.
//!
//! Rows come from the core's session store, shared with the GUI, so names and
//! sessions are seen on both sides. Each transcript is still read once: the
//! picker searches what was said, and only a read tells whether it parses.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result};
use sakanacode_core::attachments;
use sakanacode_core::protocol::UserInputPayload;
use sakanacode_core::session::store::{SessionRow, SessionStore};
use sakanacode_core::session::OpenSessionError;
pub use sakanacode_core::transcript::PreviewLine;
use sakanacode_core::transcript::{self, session_file_path, Record, Transcript, TranscriptSummary};

/// A session's name, or `None` when it was never named.
pub fn read_name(store: &SessionStore, id: &str) -> Option<String> {
    store.get(id).ok().flatten().and_then(|row| row.name)
}

/// A past session as the picker shows it: what the transcript says about
/// itself, plus the name given with `/rename`.
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub name: Option<String>,
    pub transcript: TranscriptSummary,
}

impl SessionSummary {
    /// What this session is called on screen: its name if it has one, else
    /// the opening prompt. A name is chosen; a title is merely observed, so
    /// the name wins wherever both exist.
    pub fn label(&self) -> &str {
        match self.name.as_deref() {
            Some(name) => name,
            None if self.transcript.title.is_empty() => "(no prompt)",
            None => &self.transcript.title,
        }
    }

    fn has_name(&self, name: &str) -> bool {
        self.name
            .as_deref()
            .is_some_and(|n| n.to_lowercase() == name.to_lowercase())
    }
}

/// Every resumable session in `cwd`, newest activity first.
///
/// Transcripts the store does not know yet are indexed first, with their
/// `.name` sidecars. Best-effort: an unreadable file or a torn line is skipped,
/// never fatal. Sessions with no user message are omitted, since every launch
/// writes a system prompt.
pub fn list_sessions(store: &SessionStore, cwd: &Path) -> Vec<SessionSummary> {
    let _ = store.backfill(cwd);
    let mut sessions: Vec<SessionSummary> = store
        .list(Some(cwd))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            let transcript = transcript::summarize(&session_file_path(cwd, &row.id))?;
            (transcript.turns > 0).then_some(SessionSummary {
                name: row.name,
                transcript,
            })
        })
        .collect();
    // Newest activity first; the id (millis-prefixed) breaks ties stably.
    sessions.sort_by(|a, b| {
        let (a, b) = (&a.transcript, &b.transcript);
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    sessions
}

/// The most recently active session in `cwd` (`resume --last`).
///
/// Whatever its state. A damaged newest session is reported by the caller,
/// never stepped over: `--last` means the last one, and quietly opening the
/// one BEFORE it — a different conversation, with no hint that a substitution
/// happened — is worse than saying the newest cannot be read.
pub fn latest_session(store: &SessionStore, cwd: &Path) -> Option<SessionSummary> {
    list_sessions(store, cwd).into_iter().next()
}

/// Resolve what a person typed to the session they meant.
///
/// Tried in order of how deliberate the match is: an exact id, an exact name,
/// then the partial forms — a name they remember part of, a prefix or the
/// suffix of an id (the short form the UI prints). Names come before partial
/// ids because a name is the handle a person chose; an id is one they were
/// given.
///
/// Ambiguity resolves to `None` at every step: reopening the wrong
/// conversation is worse than refusing. Damaged sessions resolve too, so the
/// caller can say WHY it refused rather than claiming nothing matched.
pub fn resolve_session(store: &SessionStore, cwd: &Path, needle: &str) -> Option<SessionSummary> {
    resolve_among(&list_sessions(store, cwd), needle).map(|(session, _)| session)
}

/// How an argument names the session that it resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Match {
    /// By the full id or by an exact name, and it names no other listed
    /// session.
    Exact,
    /// By a part of a name or of an id, or it names another session too.
    Inexact,
}

fn resolve_among(sessions: &[SessionSummary], needle: &str) -> Option<(SessionSummary, Match)> {
    let needle = needle.trim();
    if needle.is_empty() {
        return None;
    }
    let lower = needle.to_lowercase();
    if let Some(exact) = sessions.iter().find(|s| s.transcript.id == needle) {
        return Some((exact.clone(), Match::Exact));
    }
    if let Some(named) = unique_match(sessions, |s| s.has_name(needle)) {
        return Some((named, Match::Exact));
    }
    unique_match(sessions, |s| {
        s.name
            .as_deref()
            .is_some_and(|n| n.to_lowercase().contains(&lower))
    })
    .or_else(|| unique_match(sessions, |s| s.transcript.id.starts_with(needle)))
    .or_else(|| unique_match(sessions, |s| s.transcript.id.ends_with(needle)))
    .map(|partial| (partial, Match::Inexact))
}

/// Resolve `needle` to the session that `sessions delete` would remove.
///
/// A `needle` is read as an id first. In the format of a full id it names the
/// session with that id and no other: it is never matched against names. Any
/// other `needle` then resolves as [`resolve_session`] does.
///
/// [`list_sessions`] omits a session with no user message, and one whose
/// deletion stopped after its transcript was gone. Only the id finds such a
/// session.
///
/// # Returns
///
/// The session, and how `needle` names it.
///
/// # Errors
///
/// When no single session in `cwd` matches `needle`, or when `store` cannot
/// be read.
pub fn find_deletable(
    store: &SessionStore,
    cwd: &Path,
    needle: &str,
) -> Result<(SessionSummary, Match)> {
    let needle = needle.trim();
    let sessions = list_sessions(store, cwd);
    let by_id = store
        .list(Some(cwd))?
        .into_iter()
        .find(|row| row.id == needle);
    // The id comes before any name. The error of a deletion that stopped
    // halfway asks for it, and by then the session may not be listed.
    if let Some(row) = by_id {
        // An id that another session has as its name would go on to name that
        // session once this one is gone. A full id is never read as a name.
        let also_a_name = !is_full_id(needle)
            && sessions
                .iter()
                .any(|s| s.transcript.id != needle && s.has_name(needle));
        let how = if also_a_name {
            Match::Inexact
        } else {
            Match::Exact
        };
        let session = match sessions.into_iter().find(|s| s.transcript.id == needle) {
            Some(listed) => listed,
            None => summary_from_row(row)?,
        };
        return Ok((session, how));
    }
    let named = if is_full_id(needle) {
        // Once the session with this id is gone, the same command must not go
        // on to delete a session that is named with the id.
        None
    } else {
        resolve_among(&sessions, needle)
    };
    // Without the argument: the log file keeps every error.
    named.with_context(|| {
        format!(
            "no session in {} matches the argument \
             (an ambiguous name or prefix counts as no match, \
             and a full id is never read as a name; `sakana resume` lists them)",
            cwd.display()
        )
    })
}

/// A summary from the index row alone, for a session that [`list_sessions`]
/// omits.
fn summary_from_row(row: SessionRow) -> Result<SessionSummary> {
    Ok(SessionSummary {
        name: row.name,
        transcript: TranscriptSummary {
            id: row.id,
            created_ms: row.created_ms,
            updated_ms: row.updated_ms,
            turns: usize::try_from(row.turns)?,
            title: row.title,
            preview: Vec::new(),
            compacted: false,
            damaged: false,
        },
    })
}

/// Whether `text` has the format of a full session id.
///
/// The core writes two: the one of [`transcript::new_session_id`], and
/// `session_for_<agent id>` for the session of a sub-agent.
fn is_full_id(text: &str) -> bool {
    // In either letter case: names match in either case, so an id typed in
    // upper case would otherwise still reach a session named with it.
    let text = text.to_ascii_lowercase();
    let Some((head, random)) = text.rsplit_once('-') else {
        return false;
    };
    let hex = |len| random.len() == len && random.bytes().all(|b| b.is_ascii_hexdigit());
    let millis = head.len() == 13 && head.bytes().all(|b| b.is_ascii_digit());
    let sub_agent = head.strip_prefix("session_for_").is_some_and(|agent| {
        !agent.is_empty()
            && agent
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    });
    (millis && hex(8)) || (sub_agent && hex(16))
}

/// The one session satisfying `pred`, or `None` when none or several do.
fn unique_match(
    sessions: &[SessionSummary],
    pred: impl Fn(&SessionSummary) -> bool,
) -> Option<SessionSummary> {
    let mut matches = sessions.iter().filter(|s| pred(s));
    let first = matches.next()?;
    matches.next().is_none().then(|| first.clone())
}

/// Copy session `source_id` of `cwd` into a new session and return its id.
/// Inputs still queued stay with the source, the copy gets its own attached
/// files, and it is named after the source (see [`fork_name`]).
pub fn fork_session(store: &SessionStore, cwd: &Path, source_id: &str) -> Result<String> {
    // `attachments::fork` joins a kept file's path onto `cwd` again, which
    // only an absolute `cwd` survives; `-C project` gives a relative one.
    let cwd = &std::path::absolute(cwd)?;
    let mut history = transcript::read_records(&session_file_path(cwd, source_id))?;
    history.retain(|record| !matches!(record, Record::Queue { .. } | Record::Accepted { .. }));
    // An empty queue stamped now dates the fork as the newest session.
    history.push(Record::queue(std::iter::empty::<&UserInputPayload>()));
    let id = transcript::new_session_id();
    let copied = (|| -> Result<()> {
        for record in &mut history {
            // A resume rebuilds its history from the latest compaction, so
            // the messages kept there point at the copies too.
            let messages = match record {
                Record::Message { message, .. } => std::slice::from_mut(message),
                Record::Compaction { replacement, .. } => replacement.as_mut_slice(),
                _ => &mut [],
            };
            for message in messages {
                attachments::fork(cwd, source_id, cwd, &id, message)?;
            }
        }
        // Renamed into place once whole: another process listing sessions
        // indexes any `.jsonl` it finds, and never reads one twice.
        let path = session_file_path(cwd, &id);
        let partial = path.with_extension("partial");
        let mut file = BufWriter::new(File::create(&partial)?);
        for record in &history {
            serde_json::to_writer(&mut file, record)?;
            file.write_all(b"\n")?;
        }
        file.into_inner()?.sync_all()?;
        std::fs::rename(&partial, &path)?;
        // Indexed from the transcript, so the row has its title and turns
        // before the respawn registers it.
        store.backfill(cwd)?;
        if let Some(source) = store.get(source_id)? {
            store.rename(&id, &fork_name(store, cwd, &source)?)?;
        }
        Ok(())
    })();
    if copied.is_err() {
        let _ = transcript::remove_session_files(cwd, &id);
        let _ = store.delete(&id);
    }
    copied.map(|()| id)
}

/// Delete session `id` of `cwd`: its transcript, every file kept beside it,
/// the record of its relocation into `cwd` and its row in `store`.
///
/// # Errors
///
/// [`OpenSessionError::SessionInUse`] while the session is open, in this or
/// another process; nothing is removed then. Any other error says what was
/// left behind.
pub fn delete_session(store: &SessionStore, cwd: &Path, id: &str) -> Result<()> {
    // Its lock lasts until this function returns, so nobody appends to a
    // session that is being deleted.
    let transcript = Transcript::open(cwd, id);
    if transcript.in_use() {
        return Err(OpenSessionError::SessionInUse {
            session_id: id.to_owned(),
        }
        .into());
    }
    // Files before the row: another process listing sessions indexes any
    // transcript without a row, which would bring the title back.
    remove_files(cwd, id).with_context(|| {
        format!(
            "session {id} was not fully deleted: its files in {} may be partly removed, \
             and its title is still in the session index. \
             Delete it again by its full id to finish",
            transcript::sessions_dir(cwd).display()
        )
    })?;
    store.delete(id).with_context(|| {
        format!(
            "the files of session {id} were removed, \
             but its title is still in the session index. \
             Delete it again by its full id to finish"
        )
    })
}

/// Remove the files of session `id` and the record of its relocation.
fn remove_files(cwd: &Path, id: &str) -> Result<()> {
    transcript::remove_session_files(cwd, id)?;
    // A session that was moved into `cwd` left a record of the move there. It
    // names the session and both folders, so it goes with the session. After
    // the transcript: a session that outlives a failed deletion keeps it.
    let relocation = transcript::relocation_metadata_path(cwd, id);
    match std::fs::remove_file(&relocation) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("cannot remove {}", relocation.display()))
        }
        _ => Ok(()),
    }
}

/// The name for a fork of `source`: its label with a `(fork)` suffix,
/// numbered past the names `cwd` already has, so each fork can be resumed by
/// name. A fork's own suffix is dropped first: a fork of a fork counts on
/// rather than stacking suffixes.
fn fork_name(store: &SessionStore, cwd: &Path, source: &SessionRow) -> Result<String> {
    let label = source.label();
    let base = match label.rsplit_once(" (fork") {
        Some((base, rest))
            if rest
                .strip_suffix(')')
                .is_some_and(|n| n.trim().bytes().all(|b| b.is_ascii_digit())) =>
        {
            base
        }
        _ => label,
    };
    let taken: Vec<_> = store
        .list(Some(cwd))?
        .into_iter()
        .filter_map(|row| row.name)
        .collect();
    Ok((1u32..)
        .map(|n| match n {
            1 => format!("{base} (fork)"),
            n => format!("{base} (fork {n})"),
        })
        .find(|name| !taken.contains(name))
        .expect("an unbounded range has a free number"))
}

/// Transcript fixtures for tests across this crate.
///
/// Records are written as the JSONL the core produces rather than through its
/// writer: the writer takes a `Message`, and that type is deliberately not
/// nameable from a frontend. Parsing stays the core's — every fixture is read
/// back through `read_records` — so a format change surfaces as a failing
/// test here rather than as a silent behaviour change.
#[cfg(test)]
pub(crate) mod fixture {
    use std::path::PathBuf;

    /// A scratch workspace holding one transcript built from `lines`.
    /// Returns the workspace and the session id written into it.
    pub(crate) fn seed(tag: &str, lines: &[String]) -> (PathBuf, String) {
        let cwd = std::env::temp_dir().join(format!("sakanacode_tx_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        let id = "0000000009000-ffffffff".to_string();
        write(&cwd, &id, lines);
        (cwd, id)
    }

    /// Write one transcript into `cwd` under `id`.
    pub(crate) fn write(cwd: &std::path::Path, id: &str, lines: &[String]) {
        let path = sakanacode_core::transcript::session_file_path(cwd, id);
        std::fs::create_dir_all(path.parent().expect("a sessions dir")).unwrap();
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    }

    pub(crate) fn message(role: &str, content: &str) -> String {
        format!(
            r#"{{"type":"message","ts":1,"role":"{role}","content":{}}}"#,
            serde_json::to_string(content).unwrap()
        )
    }

    /// A message stamped at `ts`, for tests that assert on recency.
    pub(crate) fn message_at(ts: u64, role: &str, content: &str) -> String {
        format!(
            r#"{{"type":"message","ts":{ts},"role":"{role}","content":{}}}"#,
            serde_json::to_string(content).unwrap()
        )
    }

    /// An assistant message carrying one tool call.
    pub(crate) fn calls(content: &str, id: &str, tool: &str, args: &str) -> String {
        format!(
            r#"{{"type":"message","ts":1,"role":"assistant","content":{},"tool_calls":[{{"id":"{id}","type":"function","function":{{"name":"{tool}","arguments":{}}}}}]}}"#,
            serde_json::to_string(content).unwrap(),
            serde_json::to_string(args).unwrap()
        )
    }

    /// The tool result answering `call_id`; a shell call records its exit
    /// code beside the output.
    pub(crate) fn result(call_id: &str, exit_code: Option<i32>, output: &str) -> String {
        format!(
            r#"{{"type":"message","ts":1,"role":"tool","tool_call_id":"{call_id}","exit_code":{},"content":{}}}"#,
            serde_json::to_string(&exit_code).unwrap(),
            serde_json::to_string(output).unwrap()
        )
    }

    /// A compaction record replacing the history with one user message.
    pub(crate) fn compaction(replacement: &str) -> String {
        format!(
            r#"{{"type":"compaction","ts":2,"summary":"s","replacement":[{{"role":"user","content":{}}}],"reason":"manual","tokens_before":100,"tokens_after":10,"compaction_version":1}}"#,
            serde_json::to_string(replacement).unwrap()
        )
    }

    /// A settled turn's token usage record.
    pub(crate) fn token_usage(context_tokens: u64) -> String {
        format!(
            r#"{{"type":"token_usage","ts":3,"context_tokens":{context_tokens},"context_window":128000,"compact_limit":108800,"last_output_tokens":10,"total_input_tokens":{context_tokens},"total_output_tokens":10,"total_cached_input_tokens":0}}"#,
        )
    }
}

// ── tests ─────────────────────────────────────────────────────────────────
// Seeds real transcripts in the core's format and lists them through a store
// of their own, so the listing is checked against what the core produces.
#[cfg(test)]
mod tests {
    use super::*;
    use fixture::{message, message_at};
    use sakanacode_core::transcript::session_file_path;

    /// A scratch workspace of its own, so parallel tests never share a
    /// sessions directory.
    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sakanacode_sessions_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A store beside the workspace, so the test owns both.
    fn store_in(cwd: &Path) -> SessionStore {
        SessionStore::open(&cwd.join("sessions.db")).unwrap()
    }

    /// Write one session: system prompt, then the given user/assistant turns.
    /// The timestamp carries the id's millis, so recency ordering is exact.
    fn seed_session(cwd: &Path, id: &str, turns: &[(&str, &str)]) {
        let ts = transcript::id_millis(id).unwrap_or(1);
        let mut lines = vec![message("system", "you are sakanacode")];
        lines.extend(turns.iter().map(|(role, text)| message_at(ts, role, text)));
        fixture::write(cwd, id, &lines);
    }

    /// The listing carries what a picker row needs — title from the first
    /// user message, turn count, tail preview — and hides the plumbing.
    #[test]
    fn list_sessions_summarizes_and_orders_by_recency() {
        let cwd = tmp_dir("list");
        let store = store_in(&cwd);
        seed_session(
            &cwd,
            "0000000001000-aaaaaaaa",
            &[("user", "fix the flaky test"), ("assistant", "found it")],
        );
        seed_session(
            &cwd,
            "0000000002000-bbbbbbbb",
            &[("user", "port the picker"), ("assistant", "on it")],
        );
        // System-only: a launch that never got a prompt is not resumable.
        seed_session(&cwd, "0000000003000-cccccccc", &[]);

        let sessions = list_sessions(&store, &cwd);
        assert_eq!(sessions.len(), 2, "system-only session must be hidden");
        // Newest activity first.
        assert_eq!(sessions[0].transcript.id, "0000000002000-bbbbbbbb");
        assert_eq!(sessions[0].transcript.title, "port the picker");
        assert_eq!(sessions[0].transcript.turns, 1);
        assert!(!sessions[0].transcript.compacted);
        // The preview is the conversation tail only — no system prompt.
        assert_eq!(
            sessions[0]
                .transcript
                .preview
                .iter()
                .map(|l| (l.role.as_str(), l.text.as_str()))
                .collect::<Vec<_>>(),
            vec![("user", "port the picker"), ("assistant", "on it")]
        );
        assert_eq!(sessions[1].transcript.id, "0000000001000-aaaaaaaa");
        assert_eq!(
            latest_session(&store, &cwd).unwrap().transcript.id,
            "0000000002000-bbbbbbbb"
        );
        // The transcripts were indexed on the way, so another frontend sees them.
        assert_eq!(store.list(Some(&cwd)).unwrap().len(), 3);

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A fork is a session of its own holding the same conversation: it lists
    /// as the newest, the source is untouched, and input the source had
    /// accepted or still queued is not carried into the copy.
    #[test]
    fn fork_session_copies_the_conversation_into_a_new_session() {
        let cwd = tmp_dir("fork");
        let store = store_in(&cwd);
        let source = "0000000001000-aaaaaaaa";
        seed_session(
            &cwd,
            source,
            &[("user", "fix the flaky test"), ("assistant", "found it")],
        );
        let path = session_file_path(&cwd, source);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"accepted\",\"ts\":2,\"client_message_id\":\"m1\"}\n");
        text.push_str("{\"type\":\"queue\",\"ts\":3,\"pending\":[{\"text\":\"later\"}]}\n");
        std::fs::write(&path, &text).unwrap();

        let fork = fork_session(&store, &cwd, source).unwrap();

        assert_ne!(fork, source);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let records = transcript::read_records(&session_file_path(&cwd, &fork)).unwrap();
        let contents: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                Record::Message { message, .. } => message.content.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(
            contents,
            ["you are sakanacode", "fix the flaky test", "found it"]
        );
        assert!(
            matches!(&records[3..], [Record::Queue { pending, .. }] if pending.is_empty()),
            "only an empty queue follows the messages"
        );
        let sessions = list_sessions(&store, &cwd);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].transcript.id, fork, "the fork is the newest");
        assert_eq!(sessions[0].label(), "fix the flaky test (fork)");
        assert_eq!(store.get(&fork).unwrap().unwrap().turns, 1);
        let transcripts = std::fs::read_dir(transcript::sessions_dir(&cwd)).unwrap();
        assert_eq!(transcripts.count(), 2, "nothing half-written is left");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Forks are named after their source and numbered apart, a fork of a
    /// fork included, so `resume <name>` finds exactly one.
    #[test]
    fn forks_are_named_after_their_source_and_numbered_apart() {
        let cwd = tmp_dir("fork_names");
        let store = store_in(&cwd);
        let source = "0000000001000-aaaaaaaa";
        seed_session(&cwd, source, &[("user", "fix the flaky test")]);
        store.backfill(&cwd).unwrap();
        store.rename(source, "flaky hunt").unwrap();

        let first = fork_session(&store, &cwd, source).unwrap();
        let second = fork_session(&store, &cwd, source).unwrap();
        let of_a_fork = fork_session(&store, &cwd, &first).unwrap();

        let names = [first, second, of_a_fork].map(|id| read_name(&store, &id).unwrap());
        assert_eq!(
            names,
            [
                "flaky hunt (fork)",
                "flaky hunt (fork 2)",
                "flaky hunt (fork 3)"
            ]
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A fork has its own copies of the files its history refers to, so it
    /// outlives the source: in the messages, and in the compacted history a
    /// resume rebuilds from. The workspace is relative, as `-C project` gives
    /// it.
    #[test]
    fn fork_session_copies_the_attached_files() {
        let cwd = Path::new("target").join(format!("fork_files_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(&cwd).unwrap();
        let store = store_in(&cwd);
        let source = "0000000001000-aaaaaaaa";
        let notes = std::path::absolute(cwd.join("notes.txt")).unwrap();
        std::fs::write(&notes, "notes").unwrap();
        let kept =
            attachments::keep(&cwd, source, vec![attachments::inspect(&notes).unwrap()]).unwrap();
        let user = serde_json::json!({"role": "user", "content": "read it", "attachments": kept});
        let mut message = user.clone();
        message["type"] = "message".into();
        message["ts"] = 1000.into();
        let compaction = serde_json::json!({
            "type": "compaction", "ts": 2000, "summary": "s", "replacement": [user],
            "reason": "manual", "tokens_before": 100, "tokens_after": 10, "compaction_version": 1,
        });
        fixture::write(&cwd, source, &[message.to_string(), compaction.to_string()]);

        let fork = fork_session(&store, &cwd, source).unwrap();
        transcript::remove_session_files(&cwd, source).unwrap();

        let records = transcript::read_records(&session_file_path(&cwd, &fork)).unwrap();
        let copied: Vec<_> = records
            .iter()
            .flat_map(|record| match record {
                Record::Message { message, .. } => std::slice::from_ref(message),
                Record::Compaction { replacement, .. } => replacement.as_slice(),
                _ => &[],
            })
            .collect();
        assert_eq!(copied.len(), 2, "the message and its compacted copy");
        for message in copied {
            let copy = attachments::resolve(&cwd, &fork, &message.attachments[0]).unwrap();
            assert_eq!(std::fs::read_to_string(copy).unwrap(), "notes");
        }

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A torn line loses that record, not the session — but the session is
    /// FLAGGED, because the core's reader is strict: one bad line and a
    /// resume starts fresh under the same id, appending to the broken log.
    /// Listing it as resumable would be a promise we cannot keep.
    #[test]
    fn a_torn_line_marks_the_session_damaged() {
        let cwd = tmp_dir("corrupt");
        let store = store_in(&cwd);
        let id = "0000000004000-dddddddd";
        seed_session(&cwd, id, &[("user", "keep going")]);
        let path = session_file_path(&cwd, id);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"messa\n");
        std::fs::write(&path, text).unwrap();

        let sessions = list_sessions(&store, &cwd);
        assert_eq!(sessions.len(), 1, "still listed, so it can be explained");
        assert_eq!(sessions[0].transcript.title, "keep going");
        assert_eq!(sessions[0].transcript.created_ms, 4000);
        assert!(sessions[0].transcript.damaged);

        // Both non-interactive paths surface it rather than working around
        // it: `--last` returns it damaged, and a named id resolves, so the
        // caller refuses by name instead of substituting another session.
        assert!(latest_session(&store, &cwd).is_some_and(|s| s.transcript.damaged));
        assert!(resolve_session(&store, &cwd, id).is_some_and(|s| s.transcript.damaged));

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// `--last` reports the newest session even when it is damaged. Skipping
    /// to the one before it would open a DIFFERENT conversation with nothing
    /// on screen to say so.
    #[test]
    fn latest_session_does_not_step_over_a_damaged_newest() {
        let cwd = tmp_dir("latest");
        let store = store_in(&cwd);
        seed_session(&cwd, "0000000001000-aaaaaaaa", &[("user", "the good one")]);
        seed_session(&cwd, "0000000002000-bbbbbbbb", &[("user", "the torn one")]);
        let path = session_file_path(&cwd, "0000000002000-bbbbbbbb");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"messa\n");
        std::fs::write(&path, text).unwrap();

        let latest = latest_session(&store, &cwd).expect("the newest session");
        assert_eq!(
            latest.transcript.id, "0000000002000-bbbbbbbb",
            "the newest, not the newest usable"
        );
        assert!(
            latest.transcript.damaged,
            "so the caller can refuse it by name"
        );
        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Ids resolve exactly or by unique prefix; ambiguity fails closed so a
    /// `resume` never reopens a session the user didn't name.
    #[test]
    fn resolve_session_prefers_exact_then_unique_prefix() {
        let cwd = tmp_dir("resolve");
        let store = store_in(&cwd);
        seed_session(&cwd, "0000000005000-abcd0000", &[("user", "one")]);
        seed_session(&cwd, "0000000006000-abcd1111", &[("user", "two")]);
        let by = |needle: &str| resolve_session(&store, &cwd, needle).map(|s| s.transcript.id);

        assert_eq!(
            by("0000000005000-abcd0000").as_deref(),
            Some("0000000005000-abcd0000")
        );
        assert_eq!(by("0000000006").as_deref(), Some("0000000006000-abcd1111"));
        // The suffix is what the UI shows, so it resolves too — the two ids
        // here share everything but their tail.
        assert_eq!(by("abcd1111").as_deref(), Some("0000000006000-abcd1111"));
        // Shared prefix: ambiguous, so nothing is opened.
        assert!(by("00000000").is_none());
        assert!(by("nope").is_none());
        assert!(by("  ").is_none());

        let _ = std::fs::remove_dir_all(&cwd);
    }

    // ── deletion ─────────────────────────────────────────────────────────

    const DOOMED: &str = "0000000001000-aaaaaaaa";
    const NEIGHBOUR: &str = "0000000002000-bbbbbbbb";

    /// Two named sessions, each with an attachment and an event log beside
    /// its transcript, and the record of a relocation into `cwd`.
    fn seed_two_sessions(cwd: &Path) -> SessionStore {
        let store = store_in(cwd);
        std::fs::create_dir_all(transcript::relocation_dir(cwd)).unwrap();
        for (id, name) in [(DOOMED, "doomed"), (NEIGHBOUR, "neighbour")] {
            seed_session(cwd, id, &[("user", "look at this"), ("assistant", "ok")]);
            let transcript = session_file_path(cwd, id);
            std::fs::write(transcript.with_extension("name"), name).unwrap();
            std::fs::write(transcript.with_extension("events.jsonl"), "{}\n").unwrap();
            let files = transcript.with_extension("files");
            std::fs::create_dir(&files).unwrap();
            std::fs::write(files.join("shot.png"), "png").unwrap();
            std::fs::write(transcript::relocation_metadata_path(cwd, id), "{}").unwrap();
        }
        store.backfill(cwd).unwrap();
        store
    }

    /// The names in the sessions folder, sorted.
    fn files_in_sessions(cwd: &Path) -> Vec<String> {
        names_in(&transcript::sessions_dir(cwd))
    }

    fn relocation_records(cwd: &Path) -> Vec<String> {
        names_in(&transcript::relocation_dir(cwd))
    }

    fn names_in(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn files_of(id: &str) -> [String; 4] {
        ["events.jsonl", "files", "jsonl", "name"].map(|ext| format!("{id}.{ext}"))
    }

    #[test]
    fn delete_session_removes_every_trace_of_that_session_only() {
        let cwd = tmp_dir("delete");
        let store = seed_two_sessions(&cwd);
        let neighbour = store.get(NEIGHBOUR).unwrap();
        let transcript = std::fs::read_to_string(session_file_path(&cwd, NEIGHBOUR)).unwrap();

        delete_session(&store, &cwd, DOOMED).unwrap();

        assert_eq!(files_in_sessions(&cwd), files_of(NEIGHBOUR));
        assert_eq!(relocation_records(&cwd), [format!("{NEIGHBOUR}.json")]);
        assert_eq!(store.get(DOOMED).unwrap(), None);
        assert_eq!(store.get(NEIGHBOUR).unwrap(), neighbour);
        assert_eq!(
            std::fs::read_to_string(session_file_path(&cwd, NEIGHBOUR)).unwrap(),
            transcript
        );
        let shot = session_file_path(&cwd, NEIGHBOUR)
            .with_extension("files")
            .join("shot.png");
        assert_eq!(std::fs::read_to_string(shot).unwrap(), "png");

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn delete_session_refuses_a_session_that_is_open() {
        let cwd = tmp_dir("delete_open");
        let store = seed_two_sessions(&cwd);
        let (files, row) = (files_in_sessions(&cwd), store.get(DOOMED).unwrap());
        let records = relocation_records(&cwd);

        let open = Transcript::open(&cwd, DOOMED);
        let error = delete_session(&store, &cwd, DOOMED).unwrap_err();

        assert!(matches!(
            error.downcast_ref(),
            Some(OpenSessionError::SessionInUse { session_id }) if session_id == DOOMED
        ));
        assert_eq!(files_in_sessions(&cwd), files);
        assert_eq!(relocation_records(&cwd), records);
        assert_eq!(store.get(DOOMED).unwrap(), row);

        drop(open);
        delete_session(&store, &cwd, DOOMED).unwrap();
        assert_eq!(files_in_sessions(&cwd), files_of(NEIGHBOUR));

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// The sessions folder refuses the removal (read-only) or hides what is
    /// in it (write-only). Either way the session stays, and a later attempt
    /// finishes the job.
    #[cfg(unix)]
    #[test]
    fn delete_session_keeps_the_row_when_the_files_stay() {
        use std::os::unix::fs::PermissionsExt;

        for mode in [0o500, 0o300] {
            let cwd = tmp_dir(&format!("delete_denied_{mode:o}"));
            let store = seed_two_sessions(&cwd);
            let row = store.get(DOOMED).unwrap();
            let records = relocation_records(&cwd);
            let folder = transcript::sessions_dir(&cwd);
            let set_mode = |mode| {
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
            };

            set_mode(mode);
            let deleted = delete_session(&store, &cwd, DOOMED);
            set_mode(0o700);

            assert!(deleted.is_err(), "{mode:o}");
            assert_eq!(store.get(DOOMED).unwrap(), row, "{mode:o}");
            assert_eq!(relocation_records(&cwd), records, "{mode:o}");
            let listed = resolve_session(&store, &cwd, "doomed").expect("still listed");
            assert_eq!(listed.transcript.turns, 1, "{mode:o}");

            delete_session(&store, &cwd, DOOMED).unwrap();
            assert_eq!(files_in_sessions(&cwd), files_of(NEIGHBOUR), "{mode:o}");

            let _ = std::fs::remove_dir_all(&cwd);
        }
    }

    #[test]
    fn only_the_full_id_or_a_name_of_its_own_is_exact() {
        let cwd = tmp_dir("exact");
        let store = seed_two_sessions(&cwd);
        store.rename(DOOMED, "Flaky Hunt").unwrap();
        let found = |needle: &str| {
            let (session, matched) = find_deletable(&store, &cwd, needle).unwrap();
            (session.transcript.id, matched)
        };
        let doomed = |matched| (DOOMED.to_owned(), matched);

        for needle in [DOOMED, "Flaky Hunt", "flaky hunt", " FLAKY HUNT "] {
            assert_eq!(found(needle), doomed(Match::Exact), "{needle:?}");
        }
        for needle in ["flaky", "aaaaaaaa", "0000000001000"] {
            assert_eq!(found(needle), doomed(Match::Inexact), "{needle:?}");
        }
        // A name that both sessions have picks neither. The end of an id
        // then picks one, and that is no exact match.
        store.rename(DOOMED, "aa").unwrap();
        store.rename(NEIGHBOUR, "AA").unwrap();
        assert_eq!(found("aa"), doomed(Match::Inexact));

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn find_deletable_never_reads_a_full_id_as_a_name() {
        // An id as the core makes one, so that the format read as an id is
        // the format in use. The core has no function for the id of a
        // sub-agent session, so that one is written out.
        let sub_agent = "session_for_Helper_2-00000000deadbeef".to_owned();
        for id in [transcript::new_session_id(), sub_agent] {
            let cwd = tmp_dir("id_as_name");
            let store = store_in(&cwd);
            seed_session(&cwd, &id, &[("user", "one")]);
            seed_session(&cwd, NEIGHBOUR, &[("user", "two")]);
            store.backfill(&cwd).unwrap();
            store.rename(NEIGHBOUR, &id).unwrap();
            let found = |needle: &str| {
                find_deletable(&store, &cwd, needle)
                    .ok()
                    .map(|(session, _)| session.transcript.id)
            };

            assert_eq!(found(&id), Some(id.clone()));
            delete_session(&store, &cwd, &id).unwrap();

            for needle in [id.clone(), format!(" {id} "), id.to_uppercase()] {
                assert_eq!(found(&needle), None, "{needle:?}");
                let resumed = resolve_session(&store, &cwd, &needle).expect("resumed by name");
                assert_eq!(resumed.transcript.id, NEIGHBOUR, "{needle:?}");
            }
            for needle in [&id[..13], &id[..id.len() - 1], NEIGHBOUR] {
                assert_eq!(found(needle).as_deref(), Some(NEIGHBOUR), "{needle:?}");
            }

            let _ = std::fs::remove_dir_all(&cwd);
        }
    }

    #[test]
    fn find_deletable_matches_an_id_as_it_is_written() {
        let cwd = tmp_dir("id_case");
        let store = seed_two_sessions(&cwd);
        store.rename(NEIGHBOUR, DOOMED).unwrap();

        // In upper case it is not the id of the one session, and a full id is
        // never read as the name of the other.
        assert!(find_deletable(&store, &cwd, &DOOMED.to_uppercase()).is_err());

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn an_id_that_another_session_has_as_its_name_is_not_exact() {
        let cwd = tmp_dir("id_and_name");
        let store = seed_two_sessions(&cwd);
        // A transcript that a person copied has an id of no known format.
        seed_session(&cwd, "backup", &[("user", "three")]);
        store.backfill(&cwd).unwrap();
        let found = |needle: &str| {
            let (session, matched) = find_deletable(&store, &cwd, needle).unwrap();
            (session.transcript.id, matched)
        };
        let backup = |matched| ("backup".to_owned(), matched);

        // A session that is named with its own id is no other session.
        store.rename("backup", "backup").unwrap();
        assert_eq!(found("backup"), backup(Match::Exact));
        store.rename(NEIGHBOUR, "Backup").unwrap();
        assert_eq!(found("backup"), backup(Match::Inexact));
        // Not listed, as a deletion that stopped halfway leaves it.
        std::fs::remove_file(session_file_path(&cwd, "backup")).unwrap();
        assert_eq!(found("backup"), backup(Match::Inexact));
        let (unlisted, _) = find_deletable(&store, &cwd, "backup").unwrap();
        assert_eq!(unlisted.name.as_deref(), Some("backup"));
        assert_eq!(unlisted.transcript.title, "three");
        store.rename(NEIGHBOUR, "neighbour").unwrap();
        assert_eq!(found("backup"), backup(Match::Exact));

        let _ = std::fs::remove_dir_all(&cwd);
    }

    // ── names ────────────────────────────────────────────────────────────

    /// A name round-trips through the store and takes over the row label,
    /// while the opening prompt stays available underneath as the title.
    #[test]
    fn a_named_session_is_labelled_by_its_name() {
        let cwd = tmp_dir("named");
        let store = store_in(&cwd);
        let id = "0000000008000-abcdef01";
        seed_session(&cwd, id, &[("user", "cat README.md for me")]);
        assert_eq!(
            list_sessions(&store, &cwd)[0].label(),
            "cat README.md for me"
        );

        store.rename(id, "the readme spelunk").unwrap();
        let session = list_sessions(&store, &cwd).remove(0);
        assert_eq!(session.name.as_deref(), Some("the readme spelunk"));
        assert_eq!(session.label(), "the readme spelunk");
        assert_eq!(
            session.transcript.title, "cat README.md for me",
            "the prompt is kept"
        );
        assert_eq!(read_name(&store, id).as_deref(), Some("the readme spelunk"));

        // Clearing hands the label back to the title.
        store.rename(id, "").unwrap();
        assert_eq!(read_name(&store, id), None);
        assert_eq!(
            list_sessions(&store, &cwd)[0].label(),
            "cat README.md for me"
        );

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// A name is the handle a person chose, so it resolves ahead of the id
    /// they were given — exactly, then by any part they remember.
    #[test]
    fn resolve_session_finds_a_session_by_name() {
        let cwd = tmp_dir("byname");
        let store = store_in(&cwd);
        seed_session(&cwd, "0000000001000-aaaaaaaa", &[("user", "one")]);
        seed_session(&cwd, "0000000002000-bbbbbbbb", &[("user", "two")]);
        // Listing indexes the transcripts; names need their rows.
        list_sessions(&store, &cwd);
        store
            .rename("0000000001000-aaaaaaaa", "the flaky wasm hunt")
            .unwrap();
        store
            .rename("0000000002000-bbbbbbbb", "release notes")
            .unwrap();

        let by = |needle: &str| resolve_session(&store, &cwd, needle).map(|s| s.transcript.id);
        assert_eq!(
            by("the flaky wasm hunt").as_deref(),
            Some("0000000001000-aaaaaaaa")
        );
        assert_eq!(
            by("THE FLAKY WASM HUNT").as_deref(),
            Some("0000000001000-aaaaaaaa")
        );
        assert_eq!(
            by("flaky").as_deref(),
            Some("0000000001000-aaaaaaaa"),
            "part of it"
        );
        assert_eq!(by("notes").as_deref(), Some("0000000002000-bbbbbbbb"));
        // Ids still work, and ambiguity still fails closed.
        assert_eq!(by("bbbbbbbb").as_deref(), Some("0000000002000-bbbbbbbb"));
        assert!(by("e").is_none(), "matches both names, so it names neither");

        let _ = std::fs::remove_dir_all(&cwd);
    }
}
