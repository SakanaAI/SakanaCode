use std::io;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output};

use sakanacode_core::session::store::SessionStore;
use sakanacode_core::transcript::{relocation_metadata_path, session_file_path};
use tempfile::TempDir;

const HUNT: &str = "0000000001000-aaaaaaaa";
const HUNT_2: &str = "0000000002000-bbbbbbbb";
/// The first prompt of both sessions: the label of one that has no name.
const PROMPT: &str = "fix the flaky test";

/// A workspace with two similarly named sessions, and a `SAKANA_HOME`.
struct Setup {
    home: TempDir,
    workspace: TempDir,
}

impl Setup {
    fn new() -> Self {
        let setup = Self {
            home: tempfile::tempdir().unwrap(),
            workspace: tempfile::tempdir().unwrap(),
        };
        for (id, name) in [(HUNT, "flaky hunt"), (HUNT_2, "flaky hunt 2")] {
            let transcript = setup.transcript(id);
            std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            let line = format!(r#"{{"type":"message","ts":1,"role":"user","content":"{PROMPT}"}}"#);
            std::fs::write(&transcript, format!("{line}\n")).unwrap();
            std::fs::write(setup.name_sidecar(id), name).unwrap();
        }
        setup
    }

    fn transcript(&self, id: &str) -> PathBuf {
        session_file_path(self.workspace.path(), id)
    }

    /// The file whose text the first run that lists the session indexes as
    /// its name.
    fn name_sidecar(&self, id: &str) -> PathBuf {
        self.transcript(id).with_extension("name")
    }

    fn relocation_record(&self, id: &str) -> PathBuf {
        relocation_metadata_path(self.workspace.path(), id)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.home.path().join("cli-log.txt")).unwrap()
    }

    /// Run `sakana sessions delete` with "y" waiting on a stdin that is not a
    /// terminal, so a run that asked anyway would go on to delete.
    fn delete(&self, args: &[&str]) -> Output {
        let (stdin, mut answer) = io::pipe().unwrap();
        answer.write_all(b"y\n").unwrap();
        drop(answer);
        Command::new(env!("CARGO_BIN_EXE_sakana"))
            .args(["sessions", "delete"])
            .args(args)
            .current_dir(self.workspace.path())
            .env("SAKANA_HOME", self.home.path())
            .stdin(stdin)
            .output()
            .unwrap()
    }

    /// Whether the session has its transcript and its row.
    fn is_whole(&self, id: &str) -> bool {
        self.transcript(id).exists() && self.is_indexed(id)
    }

    fn is_indexed(&self, id: &str) -> bool {
        self.store().get(id).unwrap().is_some()
    }

    fn store(&self) -> SessionStore {
        SessionStore::open(&self.home.path().join("sessions.db")).unwrap()
    }
}

#[test]
fn yes_deletes_the_named_session_and_a_second_run_deletes_nothing() {
    for needle in [HUNT, "flaky hunt"] {
        let setup = Setup::new();

        let first = setup.delete(&[needle, "--yes"]);
        assert!(first.status.success(), "{first:?}");
        assert!(!setup.transcript(HUNT).exists());
        assert!(!setup.is_indexed(HUNT));
        assert!(setup.is_whole(HUNT_2));

        let second = setup.delete(&[needle, "--yes"]);
        assert_eq!(second.status.code(), Some(1), "{second:?}");
        assert!(setup.is_whole(HUNT_2), "{needle}");
    }
}

/// Two sessions can share a name that is also the end of the id of one of
/// them. The id must not decide which one a script deletes: the next run of
/// the same command would then delete the other.
#[test]
fn yes_refuses_a_name_that_two_sessions_share() {
    let setup = Setup::new();
    for id in [HUNT, HUNT_2] {
        std::fs::write(setup.name_sidecar(id), "aa").unwrap();
    }

    for run in 1..=2 {
        let refused = setup.delete(&["aa", "--yes"]);
        assert_eq!(refused.status.code(), Some(1), "run {run}: {refused:?}");
        assert!(setup.is_whole(HUNT) && setup.is_whole(HUNT_2), "run {run}");
    }
}

/// A transcript that a person copied by hand has an id of no known format.
/// When another session is named with that id, the argument names both: after
/// the first deletion, the same command would delete the other session.
#[test]
fn yes_refuses_an_id_that_is_also_the_name_of_another_session() {
    let setup = Setup::new();
    let copied = setup.transcript("backup");
    std::fs::copy(setup.transcript(HUNT), &copied).unwrap();
    std::fs::write(setup.name_sidecar(HUNT_2), "backup").unwrap();

    for run in 1..=2 {
        let refused = setup.delete(&["backup", "--yes"]);
        assert_eq!(refused.status.code(), Some(1), "run {run}: {refused:?}");
        assert!(copied.exists() && setup.is_whole(HUNT_2), "run {run}");
    }
}

/// The error of a deletion that stopped halfway asks to run it again with the
/// id. With `--yes`, that id must never reach a session that is named with
/// it, and it finishes the deletion once no session is.
#[test]
fn the_id_of_a_half_deleted_session_does_not_reach_its_namesake() {
    let setup = Setup::new();
    let copied = setup.transcript("backup");
    std::fs::copy(setup.transcript(HUNT), &copied).unwrap();
    setup.store().backfill(setup.workspace.path()).unwrap();
    std::fs::remove_file(&copied).unwrap();
    assert!(setup.is_indexed("backup"));
    setup.store().rename(HUNT_2, "backup").unwrap();

    let refused = setup.delete(&["backup", "--yes"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(setup.is_indexed("backup") && setup.is_whole(HUNT_2));

    setup.store().rename(HUNT_2, "flaky hunt 2").unwrap();
    let finished = setup.delete(&["backup", "--yes"]);
    assert!(finished.status.success(), "{finished:?}");
    assert!(!setup.is_indexed("backup") && setup.is_whole(HUNT_2));
}

/// A session that takes the id of another as its name must not take its
/// place when the same command runs again.
#[test]
fn a_full_id_is_never_read_as_a_name() {
    let setup = Setup::new();
    std::fs::write(setup.name_sidecar(HUNT_2), HUNT).unwrap();

    let first = setup.delete(&[HUNT, "--yes"]);
    assert!(first.status.success(), "{first:?}");
    assert!(!setup.transcript(HUNT).exists() && !setup.is_indexed(HUNT));
    assert!(setup.is_whole(HUNT_2));

    let second = setup.delete(&[HUNT, "--yes"]);
    assert_eq!(second.status.code(), Some(1), "{second:?}");
    assert!(setup.is_whole(HUNT_2));

    // Names match in either letter case, so an id in upper case must not
    // reach one.
    let upper_case = setup.delete(&[&HUNT.to_uppercase(), "--yes"]);
    assert_eq!(upper_case.status.code(), Some(1), "{upper_case:?}");
    assert!(setup.is_whole(HUNT_2));

    let by_its_own_id = setup.delete(&[HUNT_2, "--yes"]);
    assert!(by_its_own_id.status.success(), "{by_its_own_id:?}");
    assert!(!setup.is_indexed(HUNT_2));
}

#[test]
fn yes_refuses_a_partial_name_and_says_which_session_it_matched() {
    let setup = Setup::new();

    let refused = setup.delete(&["hunt 2", "--yes"]);

    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(setup.is_whole(HUNT) && setup.is_whole(HUNT_2));
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(stderr.contains(HUNT_2), "{stderr:?}");
    // By its id alone: no part of the name is repeated, or kept in the log.
    assert!(
        !stderr.contains("flaky") && !stderr.contains("hunt"),
        "{stderr:?}"
    );
    let log = setup.log();
    assert!(log.contains(HUNT_2), "{log}");
    assert!(!log.contains("flaky") && !log.contains("hunt"), "{log}");
}

/// Every error is kept in the log file, and the label of a session with no
/// name is its first prompt.
#[test]
fn a_refused_deletion_leaves_no_prompt_in_the_errors_or_the_log() {
    let setup = Setup::new();
    std::fs::remove_file(setup.name_sidecar(HUNT)).unwrap();

    let partial = setup.delete(&["aaaaaaaa", "--yes"]);
    let not_asked = setup.delete(&[HUNT]);

    for refused in [partial, not_asked] {
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert!(stderr.contains(HUNT), "{stderr:?}");
        assert!(!stderr.contains(PROMPT), "{stderr:?}");
    }
    assert!(setup.is_whole(HUNT));
    let deleted = setup.delete(&[HUNT, "--yes"]);
    assert!(deleted.status.success(), "{deleted:?}");
    // The label is still shown to the person, outside the errors.
    assert!(String::from_utf8_lossy(&deleted.stderr).contains(PROMPT));

    let log = setup.log();
    assert_eq!(log.matches(HUNT).count(), 2, "both refusals:\n{log}");
    assert!(!log.contains(PROMPT), "{log}");
}

/// A script that runs twice types the name of a session that is gone.
#[test]
fn a_name_that_matches_nothing_stays_out_of_the_errors_and_the_log() {
    let setup = Setup::new();

    let no_match = setup.delete(&["release notes", "--yes"]);

    assert_eq!(no_match.status.code(), Some(1), "{no_match:?}");
    let stderr = String::from_utf8(no_match.stderr).unwrap();
    assert!(!stderr.contains("release notes"), "{stderr:?}");
    let log = setup.log();
    assert!(log.contains("[ERROR]"), "{log}");
    assert!(!log.contains("release notes"), "{log}");
}

#[test]
fn a_label_is_printed_without_its_control_characters() {
    let setup = Setup::new();
    std::fs::write(setup.name_sidecar(HUNT), "wasm\u{1b}[2J crash").unwrap();

    let deleted = setup.delete(&[HUNT, "--yes"]);

    assert!(deleted.status.success(), "{deleted:?}");
    let stderr = String::from_utf8(deleted.stderr).unwrap();
    assert!(stderr.contains("crash"), "{stderr:?}");
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
}

#[test]
fn without_yes_or_a_terminal_nothing_is_deleted() {
    let setup = Setup::new();

    let refused = setup.delete(&[HUNT]);

    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(setup.is_whole(HUNT) && setup.is_whole(HUNT_2));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--yes"));
}

#[test]
fn a_damaged_session_can_be_deleted() {
    let setup = Setup::new();
    let mut transcript = std::fs::read_to_string(setup.transcript(HUNT)).unwrap();
    transcript.push_str("{\"type\":\"messa\n");
    std::fs::write(setup.transcript(HUNT), transcript).unwrap();

    let deleted = setup.delete(&[HUNT, "--yes"]);

    assert!(deleted.status.success(), "{deleted:?}");
    assert!(!setup.transcript(HUNT).exists());
}

/// A deletion that lost the index partway leaves the row, and possibly some of
/// the files, without the transcript that lists the session.
#[test]
fn a_deletion_that_stopped_halfway_can_be_finished() {
    let setup = Setup::new();
    let attachments = setup.transcript(HUNT).with_extension("files");
    std::fs::create_dir(&attachments).unwrap();
    assert!(!setup.delete(&[HUNT]).status.success());
    std::fs::remove_file(setup.transcript(HUNT)).unwrap();
    assert!(setup.is_indexed(HUNT));

    let partial = setup.delete(&["aaaaaaaa", "--yes"]);
    assert_eq!(partial.status.code(), Some(1), "{partial:?}");
    assert!(setup.is_indexed(HUNT));

    let finished = setup.delete(&[HUNT, "--yes"]);
    assert!(finished.status.success(), "{finished:?}");
    assert!(!setup.is_indexed(HUNT));
    assert!(!attachments.exists());
    assert!(!setup.transcript(HUNT).exists());
    assert!(setup.is_whole(HUNT_2));

    assert_eq!(setup.delete(&[HUNT, "--yes"]).status.code(), Some(1));
}

/// A session that was moved into the workspace has a record of the move
/// there, which holds its id and the path of both folders.
#[test]
fn the_relocation_record_is_deleted_with_the_session() {
    let mut setup = Setup::new();
    let destination = tempfile::tempdir().unwrap();
    let store = setup.store();
    store.backfill(setup.workspace.path()).unwrap();
    for id in [HUNT, HUNT_2] {
        store
            .relocate_session(setup.home.path(), id, destination.path())
            .unwrap();
    }
    setup.workspace = destination;
    assert!(setup.relocation_record(HUNT).exists() && setup.is_whole(HUNT));

    let deleted = setup.delete(&[HUNT, "--yes"]);

    assert!(deleted.status.success(), "{deleted:?}");
    assert!(!setup.relocation_record(HUNT).exists());
    assert!(!setup.transcript(HUNT).exists() && !setup.is_indexed(HUNT));
    assert!(setup.relocation_record(HUNT_2).exists() && setup.is_whole(HUNT_2));
}

/// The session stays in the index while its relocation record does, so the
/// same command finishes the deletion later.
#[test]
fn a_relocation_record_that_stays_is_deleted_by_a_second_run() {
    let setup = Setup::new();
    // A folder in its place cannot be removed as a file.
    let record = setup.relocation_record(HUNT);
    std::fs::create_dir_all(&record).unwrap();

    let failed = setup.delete(&[HUNT, "--yes"]);

    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(record.exists() && setup.is_indexed(HUNT));
    let stderr = String::from_utf8(failed.stderr).unwrap();
    assert!(stderr.contains(&format!("{HUNT}.json")), "{stderr:?}");

    std::fs::remove_dir(&record).unwrap();
    let finished = setup.delete(&[HUNT, "--yes"]);
    assert!(finished.status.success(), "{finished:?}");
    assert!(!setup.is_indexed(HUNT) && !setup.transcript(HUNT).exists());
}

/// With no index to remove the title from, deleting the files alone would
/// pass for a whole deletion.
#[test]
fn an_index_that_will_not_open_keeps_the_files() {
    let setup = Setup::new();
    std::fs::create_dir(setup.home.path().join("sessions.db")).unwrap();

    let failed = setup.delete(&[HUNT, "--yes"]);

    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(setup.transcript(HUNT).exists());
}
