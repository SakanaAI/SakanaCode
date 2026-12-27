//! Git sees the project's own files in `.sakana/`, not the session records.
//!
//! These tests start processes, so they are not unit tests of `core`: a child
//! holds a duplicate of every open transcript lock until it execs, and that
//! now and then fails the unit tests that reopen a transcript.

use std::path::Path;
use std::process::Command;

use sakanacode_core::transcript::Transcript;

/// Run Git in `cwd` and return its stdout. Neither the environment nor the
/// settings of the machine reach it: inside a Git hook, `GIT_DIR` would point
/// it at the developer's own repository.
fn git(cwd: &Path, args: &[&str]) -> String {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    let out = git
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // Without a setting, Git still reads `~/.config/git/ignore`.
        .args(["-c", "core.excludesFile="])
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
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
    git(cwd.path(), &["init", "-q", "--template="]);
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
    git(cwd.path(), &["init", "-q", "--template=", "-b", "main"]);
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

    git(cwd.path(), &["checkout", "-q", "main"]);
    let tracked = git(cwd.path(), &["ls-files", ".sakana"]);
    assert_eq!(tracked, ".sakana/.gitignore\n");
}

/// A later session leaves an existing file alone, so a cut one would stay.
#[cfg(unix)]
#[test]
fn a_gitignore_that_cannot_be_written_is_removed() {
    // The file size limit holds for a whole process, so this test runs itself.
    if let Some(cwd) = std::env::var_os("SAKANA_TEST_FULL_DISK") {
        Transcript::open(Path::new(&cwd), "s");
        return;
    }
    let cwd = tempfile::tempdir().unwrap();
    let out = Command::new("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "a_gitignore_that_cannot_be_written_is_removed"])
        .env("SAKANA_TEST_FULL_DISK", cwd.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(cwd.path().join(".sakana/sessions/s.jsonl").exists());
    assert!(!cwd.path().join(".sakana/.gitignore").exists());

    assert!(Transcript::open(cwd.path(), "s").sync());
    assert!(cwd.path().join(".sakana/.gitignore").exists());
}
