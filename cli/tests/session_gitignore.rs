//! Git sees the project's own files in `.sakana/`, not the session records.
//!
//! These tests start Git. They are not unit tests of `core` because a child
//! process holds a duplicate of every open transcript lock until it execs, and
//! that fails the unit tests that reopen a transcript. They are not in
//! `core/tests/` because Clippy would then also check `core` without `cfg(test)`,
//! where Windows has an unused function.

use std::path::Path;
use std::process::Command;

use sakanacode_core::transcript::Transcript;

/// Run Git in `cwd` with a fixed identity and without a global ignore file,
/// and return its stdout.
fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "core.excludesFile="])
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// The config and the skills of a project are shared through Git, also when a
/// skill uses the same names as the session records.
#[test]
fn opening_a_session_keeps_its_records_out_of_git() {
    let cwd = tempfile::tempdir().unwrap();
    let write = |path: &str| {
        let path = cwd.path().join(".sakana").join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    };
    git(cwd.path(), &["init", "-q"]);
    write("config.toml");
    write("skills/demo/.gitignore");
    write("skills/demo/history.jsonl");
    write("skills/demo/relocation/notes.md");
    write("skills/demo/sessions/notes.md");

    assert!(Transcript::open(cwd.path(), "s").sync());
    write("sessions/s.events.jsonl");
    write("sessions/s.files/shot.png");
    write("relocation/s.json");
    write("history.jsonl");

    let args = ["status", "--porcelain", "--untracked-files=all"];
    let status = git(cwd.path(), &args);
    let mut untracked: Vec<_> = status.lines().collect();
    untracked.sort_unstable();
    assert_eq!(
        untracked,
        [
            "?? .sakana/config.toml",
            "?? .sakana/skills/demo/.gitignore",
            "?? .sakana/skills/demo/history.jsonl",
            "?? .sakana/skills/demo/relocation/notes.md",
            "?? .sakana/skills/demo/sessions/notes.md",
        ]
    );
}

/// Git refuses to replace an untracked file unless it is ignored.
#[test]
fn a_shared_gitignore_can_be_checked_out_over_the_created_one() {
    let cwd = tempfile::tempdir().unwrap();
    let gitignore = cwd.path().join(".sakana/.gitignore");
    git(cwd.path(), &["init", "-q"]);
    git(
        cwd.path(),
        &["commit", "-q", "--allow-empty", "-m", "start"],
    );
    assert!(Transcript::open(cwd.path(), "first").sync());
    git(cwd.path(), &["add", "-f", ".sakana/.gitignore"]);
    git(cwd.path(), &["commit", "-q", "-m", "share the file"]);

    git(cwd.path(), &["checkout", "-q", "HEAD~1"]);
    assert!(!gitignore.exists());
    assert!(Transcript::open(cwd.path(), "second").sync());
    assert!(gitignore.exists());

    git(cwd.path(), &["checkout", "-q", "-"]);
    let tracked = git(cwd.path(), &["ls-files", ".sakana"]);
    assert_eq!(tracked, ".sakana/.gitignore\n");
}
