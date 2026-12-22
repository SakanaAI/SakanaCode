use std::io;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output};

use sakanacode_core::session::store::SessionStore;
use sakanacode_core::transcript::session_file_path;
use tempfile::TempDir;

const HUNT: &str = "0000000001000-aaaaaaaa";
const HUNT_2: &str = "0000000002000-bbbbbbbb";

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
            let line = r#"{"type":"message","ts":1,"role":"user","content":"fix the flaky test"}"#;
            std::fs::write(&transcript, format!("{line}\n")).unwrap();
            // Indexed as the session's name by the first run that lists it.
            std::fs::write(transcript.with_extension("name"), name).unwrap();
        }
        setup
    }

    fn transcript(&self, id: &str) -> PathBuf {
        session_file_path(self.workspace.path(), id)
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
        let store = SessionStore::open(&self.home.path().join("sessions.db")).unwrap();
        store.get(id).unwrap().is_some()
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

#[test]
fn yes_refuses_a_partial_name_and_says_which_session_it_matched() {
    let setup = Setup::new();
    let name = setup.transcript(HUNT).with_extension("name");
    std::fs::write(name, "wasm\u{1b}[2J crash").unwrap();

    let refused = setup.delete(&["wasm", "--yes"]);

    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(setup.is_whole(HUNT) && setup.is_whole(HUNT_2));
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(stderr.contains(HUNT), "{stderr:?}");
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
