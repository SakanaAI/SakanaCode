//! The workspace's past sessions, as the picker needs to see them.
//!
//! Rows come from the core's session store, shared with the GUI, so names and
//! sessions are seen on both sides. Each transcript is still read once: the
//! picker searches what was said, and only a read tells whether it parses.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::Result;
use sakanacode_core::attachments;
use sakanacode_core::protocol::UserInputPayload;
use sakanacode_core::session::store::{SessionRow, SessionStore};
pub use sakanacode_core::transcript::PreviewLine;
use sakanacode_core::transcript::{self, session_file_path, Record, TranscriptSummary};

use crate::session_images;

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
    let needle = needle.trim();
    if needle.is_empty() {
        return None;
    }
    let lower = needle.to_lowercase();
    let sessions = list_sessions(store, cwd);
    if let Some(exact) = sessions.iter().find(|s| s.transcript.id == needle) {
        return Some(exact.clone());
    }
    if let Some(named) = unique_match(&sessions, |s| {
        s.name.as_deref().is_some_and(|n| n.to_lowercase() == lower)
    }) {
        return Some(named);
    }
    unique_match(&sessions, |s| {
        s.name
            .as_deref()
            .is_some_and(|n| n.to_lowercase().contains(&lower))
    })
    .or_else(|| unique_match(&sessions, |s| s.transcript.id.starts_with(needle)))
    .or_else(|| unique_match(&sessions, |s| s.transcript.id.ends_with(needle)))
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
/// files and pasted images, and it is named after the source (see
/// [`fork_name`]).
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
                if let Some(text) = &mut message.content {
                    session_images::fork(cwd, &id, text)?;
                }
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

    /// A pasted image is named in the text alone. The fork gets a copy and
    /// names it, so the source can go. Nothing else in the folder is copied.
    #[test]
    fn a_fork_names_its_own_copy_of_a_pasted_image() {
        let cwd = tmp_dir("fork_images");
        let store = store_in(&cwd);
        let source = "0000000001000-aaaaaaaa";
        let image = image_of(&cwd, source, "a");
        let folder = cwd.join(&image).parent().unwrap().to_owned();
        std::fs::write(folder.join("0123456789abcdef.png"), "in no message").unwrap();
        std::fs::write(folder.join("0123456789abcdef.1.partial"), "cut off").unwrap();
        std::fs::create_dir(folder.join("folder")).unwrap();
        let text = format!("what is {image}");
        let lines = [message("user", &text), fixture::compaction(&text)];
        fixture::write(&cwd, source, &lines);

        let fork = fork_session(&store, &cwd, source).unwrap();
        assert!(cwd.join(&image).exists(), "the source keeps its own");
        transcript::remove_session_files(&cwd, source).unwrap();

        let records = transcript::read_records(&session_file_path(&cwd, &fork)).unwrap();
        let texts: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                Record::Message { message, .. } => message.content.as_deref(),
                Record::Compaction { replacement, .. } => replacement[0].content.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(texts.len(), 2, "the message and its compacted copy");
        for text in texts {
            let path = text.strip_prefix("what is ").unwrap();
            let copy = std::fs::read(cwd.join(path)).unwrap();
            assert_eq!(copy, crate::agent_image::fixture::png("a"));
            let folder = cwd.join(path).parent().unwrap().to_owned();
            assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1);
        }

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// Write the image `png(tag)` for the session `id` and return its path.
    fn image_of(cwd: &Path, id: &str, tag: &str) -> String {
        let png = crate::agent_image::fixture::png(tag);
        let image = crate::agent_image::AgentImage::new(png).unwrap();
        let image = session_images::SessionImage::new(id, image);
        session_images::save(cwd, &[&image]).unwrap();
        image.path().to_owned()
    }

    /// The texts of the messages of the session `id`, in order.
    fn texts_of(cwd: &Path, id: &str) -> Vec<String> {
        let records = transcript::read_records(&session_file_path(cwd, id)).unwrap();
        records
            .into_iter()
            .filter_map(|record| match record {
                Record::Message { message, .. } => message.content,
                _ => None,
            })
            .collect()
    }

    /// `Up` in a later session brings back the path of an image that belongs to
    /// an earlier one.
    #[test]
    fn a_fork_gets_its_own_copy_of_an_image_of_another_session() {
        let cwd = tmp_dir("fork_images_of_others");
        let store = store_in(&cwd);
        let (earlier, source) = ("0000000001000-aaaaaaaa", "0000000002000-bbbbbbbb");
        let theirs = image_of(&cwd, earlier, "a");
        let own = image_of(&cwd, source, "b");
        image_of(&cwd, earlier, "in no message");
        // What names no image stays as it is.
        let rest =
            format!("and .sakana/sessions/{earlier}.images/ or .sakana/sessions/../x.images/y");
        let lines = [
            message("user", &format!("what is {theirs}")),
            message("user", &format!("{own} {theirs} {rest}")),
        ];
        fixture::write(&cwd, source, &lines);

        let fork = fork_session(&store, &cwd, source).unwrap();
        for id in [earlier, source] {
            transcript::remove_session_files(&cwd, id).unwrap();
        }
        let theirs = theirs.replace(earlier, &fork);
        let own = own.replace(source, &fork);
        assert_eq!(
            texts_of(&cwd, &fork),
            [
                format!("what is {theirs}"),
                format!("{own} {theirs} {rest}")
            ]
        );
        for (path, tag) in [(&theirs, "a"), (&own, "b")] {
            let copy = std::fs::read(cwd.join(path)).unwrap();
            assert_eq!(copy, crate::agent_image::fixture::png(tag));
        }
        let folder = cwd.join(&own).parent().unwrap().to_owned();
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 2);

        let _ = std::fs::remove_dir_all(&cwd);
    }

    /// The copy is read-only like its source, so the second message cannot
    /// write it again.
    #[test]
    fn a_fork_copies_a_read_only_image_that_two_messages_name() {
        let cwd = tmp_dir("fork_read_only");
        let store = store_in(&cwd);
        let source = "0000000001000-aaaaaaaa";
        let image = image_of(&cwd, source, "a");
        let mut permissions = std::fs::metadata(cwd.join(&image)).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(cwd.join(&image), permissions).unwrap();
        let lines = [message("user", &image), message("user", &image)];
        fixture::write(&cwd, source, &lines);

        let fork = fork_session(&store, &cwd, source).unwrap();
        let copy = image.replace(source, &fork);
        assert_eq!(texts_of(&cwd, &fork), [copy.as_str(), copy.as_str()]);
        let copy = cwd.join(copy);
        assert!(std::fs::metadata(&copy).unwrap().permissions().readonly());
        let bytes = std::fs::read(copy).unwrap();
        assert_eq!(bytes, crate::agent_image::fixture::png("a"));

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[test]
    fn a_fork_copies_nothing_from_behind_a_link() {
        use std::os::unix::fs::symlink;

        let cwd = tmp_dir("fork_links");
        let store = store_in(&cwd);
        let source = "0000000001000-aaaaaaaa";
        let key = cwd.join("private/key");
        std::fs::create_dir(key.parent().unwrap()).unwrap();
        std::fs::write(&key, "secret").unwrap();
        let sessions = transcript::sessions_dir(&cwd);
        std::fs::create_dir_all(sessions.join("b.images")).unwrap();
        symlink(key.parent().unwrap(), sessions.join("a.images")).unwrap();
        symlink(&key, sessions.join("b.images/key")).unwrap();
        let text = ".sakana/sessions/a.images/key .sakana/sessions/b.images/key";
        fixture::write(&cwd, source, &[message("user", text)]);

        let fork = fork_session(&store, &cwd, source).unwrap();
        assert_eq!(texts_of(&cwd, &fork), [text]);
        assert!(!sessions.join(format!("{fork}.images")).exists());

        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[cfg(unix)]
    #[test]
    fn a_fork_that_cannot_copy_an_image_leaves_nothing_behind() {
        use std::os::unix::fs::PermissionsExt;

        let cwd = tmp_dir("fork_fails");
        let store = store_in(&cwd);
        let (earlier, source) = ("0000000001000-aaaaaaaa", "0000000002000-bbbbbbbb");
        let own = image_of(&cwd, source, "a");
        let theirs = image_of(&cwd, earlier, "b");
        let closed = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(cwd.join(&theirs), closed).unwrap();
        // Root reads the file all the same, and the fork then has nothing to
        // fail on.
        if std::fs::read(cwd.join(&theirs)).is_ok() {
            let _ = std::fs::remove_dir_all(&cwd);
            return;
        }
        let lines = [message("user", &own), message("user", &theirs)];
        fixture::write(&cwd, source, &lines);

        let error = fork_session(&store, &cwd, source).unwrap_err();
        assert!(format!("{error:#}").contains(&theirs), "{error:#}");
        let mut left: Vec<_> = std::fs::read_dir(transcript::sessions_dir(&cwd))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let [images, transcript] = ["images", "jsonl"].map(|end| format!("{source}.{end}"));
        assert_eq!(left, [format!("{earlier}.images"), images, transcript]);
        assert_eq!(store.list(Some(&cwd)).unwrap().len(), 0);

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
