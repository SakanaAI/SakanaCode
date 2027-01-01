//! The branch a workspace has checked out, for its `dir (branch)` label.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use crate::spawn::read_small;

/// Hex digits in a SHA-1 and in a SHA-256 commit id.
const COMMIT_ID_LENGTHS: [usize; 2] = [40, 64];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Head {
    NoBranch,
    Branch(String),
    Detached,
    AskGit,
}

/// The branch checked out in the repository around `cwd`.
///
/// Returns `HEAD` when a commit is checked out instead of a branch, and
/// `None` when there is no branch name to show.
pub(super) fn git_branch(cwd: &Path) -> Option<String> {
    match find_head(cwd) {
        Head::NoBranch => None,
        Head::Branch(name) => Some(name),
        Head::Detached => Some("HEAD".to_string()),
        Head::AskGit => ask_git(cwd).filter(|name| is_showable(name)),
    }
}

fn find_head(cwd: &Path) -> Head {
    // Resolved, as git does: a symlink's parents are not those of the
    // directory it names, and may hold another repository.
    let Ok(cwd) = cwd.canonicalize() else {
        return Head::AskGit;
    };
    let mut entries = cwd.ancestors().map(|dir| dir.join(".git"));
    let Some(dotgit) = entries.find(|entry| entry.exists()) else {
        return Head::NoBranch;
    };
    gitdir(dotgit).map_or(Head::AskGit, |dir| read_head(&dir.join("HEAD")))
}

/// The git directory a `.git` entry is, or points at.
///
/// Linked worktrees and submodules have a `gitdir: <path>` file there.
fn gitdir(dotgit: PathBuf) -> Option<PathBuf> {
    if dotgit.is_dir() {
        return Some(dotgit);
    }
    let pointer = read_small(&dotgit)?;
    let path = pointer
        .strip_prefix("gitdir: ")?
        .trim_end_matches(['\r', '\n']);
    let worktree = dotgit.parent()?;
    (!path.is_empty()).then(|| worktree.join(path))
}

fn read_head(path: &Path) -> Head {
    // Git is not asked about these: a plain open of a FIFO waits for a writer.
    if path.exists() && !path.is_file() {
        return Head::NoBranch;
    }
    // An old form of `HEAD` is a symlink to the branch's file. Read through
    // the link, that branch would look like a detached commit.
    if path.is_symlink() {
        return Head::AskGit;
    }
    let Some(text) = read_small(path) else {
        return Head::AskGit;
    };
    let line = text.strip_suffix('\n').unwrap_or(&text);
    match line.strip_prefix("ref: refs/heads/") {
        // The reftable format keeps this stub here and the branch elsewhere.
        Some(".invalid") => Head::AskGit,
        Some(name) if is_showable(name) => Head::Branch(name.to_string()),
        None if is_commit_id(line) => Head::Detached,
        _ => Head::AskGit,
    }
}

fn is_commit_id(text: &str) -> bool {
    COMMIT_ID_LENGTHS.contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_showable(name: &str) -> bool {
    !name.is_empty() && !name.contains(|c: char| c.is_whitespace() || c.is_control())
}

fn ask_git(cwd: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::find_head;
    use super::git_branch;
    use super::Head;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn write_gitdir(dir: &Path, head: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("HEAD"), head).unwrap();
    }

    fn repo(head: &str) -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_gitdir(&dir.path().join(".git"), head);
        dir
    }

    fn branch(name: &str) -> Option<String> {
        Some(name.to_string())
    }

    #[test]
    fn the_branch_shows_from_the_top_and_from_a_subdirectory() {
        let repo = repo("ref: refs/heads/feat/tui\n");
        let nested = repo.path().join("src/deep");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(git_branch(repo.path()), branch("feat/tui"));
        assert_eq!(git_branch(&nested), branch("feat/tui"));
    }

    #[test]
    fn a_linked_worktree_shows_its_own_branch() {
        let repo = repo("ref: refs/heads/main\n");
        let gitdir = repo.path().join(".git/worktrees/wt");
        write_gitdir(&gitdir, "ref: refs/heads/fix/label\n");
        let worktree = repo.path().join("wt");
        fs::create_dir(&worktree).unwrap();
        for pointer in [
            format!("gitdir: {}\n", gitdir.display()),
            "gitdir: ../.git/worktrees/wt\n".to_string(),
        ] {
            fs::write(worktree.join(".git"), &pointer).unwrap();
            assert_eq!(git_branch(&worktree), branch("fix/label"), "{pointer:?}");
        }
        assert_eq!(git_branch(repo.path()), branch("main"));
    }

    #[test]
    fn a_detached_head_shows_as_head() {
        for id in ["01234567".repeat(5), "01234567".repeat(8)] {
            let repo = repo(&format!("{id}\n"));
            assert_eq!(git_branch(repo.path()), branch("HEAD"), "{id}");
        }
    }

    #[test]
    fn a_directory_outside_a_repository_has_no_branch() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(git_branch(dir.path()), None);
    }

    #[test]
    fn the_reftable_stub_is_left_to_git() {
        let repo = repo("ref: refs/heads/.invalid\n");
        assert_eq!(find_head(repo.path()), Head::AskGit);
    }

    #[test]
    fn a_name_with_a_space_or_control_character_is_not_taken_from_the_file() {
        for name in ["a b", "a\tb", "a\u{1b}[31mb", "a\u{9b}31mb", "a\nb"] {
            let repo = repo(&format!("ref: refs/heads/{name}\n"));
            assert_eq!(find_head(repo.path()), Head::AskGit, "{name:?}");
        }
    }

    #[test]
    fn a_head_that_names_no_branch_is_left_to_git() {
        for head in [
            "ref: refs/remotes/origin/main\n",
            "ref: refs/heads/\n",
            "refs/heads/main\n",
            "",
        ] {
            let repo = repo(head);
            assert_eq!(find_head(repo.path()), Head::AskGit, "{head:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_head_is_left_to_git() {
        let repo = repo("");
        let gitdir = repo.path().join(".git");
        fs::create_dir_all(gitdir.join("refs/heads")).unwrap();
        let commit = format!("{}\n", "01234567".repeat(5));
        fs::write(gitdir.join("refs/heads/main"), commit).unwrap();
        fs::remove_file(gitdir.join("HEAD")).unwrap();
        std::os::unix::fs::symlink("refs/heads/main", gitdir.join("HEAD")).unwrap();
        assert_eq!(find_head(repo.path()), Head::AskGit);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_shows_the_branch_of_its_target() {
        let target = repo("ref: refs/heads/target\n");
        let sub = target.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let other = repo("ref: refs/heads/other\n");
        let link = other.path().join("link");
        std::os::unix::fs::symlink(&sub, &link).unwrap();
        assert_eq!(git_branch(&link), branch("target"));
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_in_place_of_head_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(dir.path().join(".git/HEAD"))
            .status()
            .unwrap();
        assert!(made.success());

        let (tx, rx) = std::sync::mpsc::channel();
        let cwd = dir.path().to_path_buf();
        std::thread::spawn(move || tx.send(git_branch(&cwd)));
        let answer = rx.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(answer, Ok(None));
    }
}
