//! Trust gating for repository-specific prompts.
//!
//! A repository can carry instructions (`AGENTS.md` and skill files) that the
//! agent reads and follows. Because a cloned repository may contain arbitrary
//! instructions, opening a project with such files needs the user's consent
//! first.
//!
//! Consent is remembered as a *signature*: the project path and the SHA-256 of
//! the concatenated prompt contents. Editing a prompt changes the hash, so the
//! next session asks again.

use std::collections::BTreeSet;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{LazyLock, PoisonError, RwLock};

use glob::glob;
use sha2::{Digest, Sha256};

use super::OpenSessionError;
use crate::constants::agent::{GLOBS_REPO_SPECIFIC_PROMPTS, PROJECT_INSTRUCTIONS_FILE};
use crate::constants::path::TRUSTED_REPOS_FILE;
use crate::pathutils::project_root;
use crate::project_config::global_config_dir;

static USER_TRUSTED_REPOS: LazyLock<RwLock<BTreeSet<String>>> = LazyLock::new(|| {
    RwLock::new(trust_file_path().map_or_else(BTreeSet::new, |path| load_trusted(&path)))
});

/// Fail unless the repository-specific prompts under `cwd` are trusted.
///
/// A project without any prompt file needs no consent and always passes.
pub fn ensure_trusted(cwd: &Path, session_id: &str) -> Result<(), OpenSessionError> {
    ensure_trusted_with(cwd, session_id, is_signature_trusted)
}

fn ensure_trusted_with(
    cwd: &Path,
    session_id: &str,
    is_trusted: impl Fn(&str) -> bool,
) -> Result<(), OpenSessionError> {
    let Some(signature) = repo_signature(cwd) else {
        return Ok(());
    };
    if is_trusted(&signature) {
        return Ok(());
    }
    Err(OpenSessionError::TrustRequired {
        session_id: session_id.to_owned(),
        signature,
    })
}

/// Mark a repository prompt signature as trusted by the user.
///
/// Pass the signature carried by [`OpenSessionError::TrustRequired`] after the
/// user has reviewed the project's prompts. It is persisted under
/// [`global_config_dir`] and reused by later sessions.
///
/// # Errors
/// If the user-level configuration directory is unavailable or the file cannot
/// be written.
pub fn trust_signature(signature: &str) -> io::Result<()> {
    let path = trust_file_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no user-level configuration directory (set $SAKANA_HOME)",
        )
    })?;
    let mut trusted = USER_TRUSTED_REPOS
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if trusted.contains(signature) {
        return Ok(());
    }
    // Persist before publishing the change so a failed write leaves the
    // in-memory view equal to the file.
    let mut updated = trusted.clone();
    updated.insert(signature.to_owned());
    save_trusted(&path, &updated)?;
    *trusted = updated;
    drop(trusted);
    Ok(())
}

fn is_signature_trusted(signature: &str) -> bool {
    USER_TRUSTED_REPOS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(signature)
}

/// Compute the signature of `cwd`'s repository-specific prompts.
///
/// Returns `None` when the project has no prompt file. The signature is
/// `"{path}\t{hash}"`, where the hash covers the files' contents concatenated
/// in path order.
fn repo_signature(cwd: &Path) -> Option<String> {
    // Canonicalize so `.`, `..`, and symlinks to the same project produce one
    // signature instead of asking the user again.
    let cwd = std::fs::canonicalize(cwd).ok()?;
    let paths = repo_prompt_paths(&cwd);
    let mut hasher = Sha256::new();
    let mut found = false;
    for path in paths {
        match std::fs::read(&path) {
            Ok(bytes) => {
                hasher.update(bytes);
                found = true;
            }
            Err(error) => log::warn!(
                "sakanacode: can't read repository prompt {}: {error}",
                path.display()
            ),
        }
    }
    found.then(|| format!("{}\t{:x}", cwd.display(), hasher.finalize()))
}

/// List the prompt files a session in `cwd` loads, in path order.
///
/// Besides those under `cwd`, these are the project instructions of its parent
/// directories up to the top of the Git checkout.
fn repo_prompt_paths(cwd: &Path) -> BTreeSet<PathBuf> {
    // Escape metacharacters in the project path, but not in a canonical Windows
    // prefix. `glob` does not support `\\?\UNC\`, so that one becomes `\\`.
    let mut components = cwd.components();
    let (prefix, rest) = if let Some(Component::Prefix(prefix)) = components.next() {
        let prefix = if let Prefix::VerbatimUNC(server, share) = prefix.kind() {
            format!(r"\\{}\{}", server.display(), share.display())
        } else {
            prefix.as_os_str().display().to_string()
        };
        (prefix, components.as_path())
    } else {
        (String::new(), cwd)
    };
    let root = format!("{prefix}{}", glob::Pattern::escape(&rest.to_string_lossy()));
    let mut paths = BTreeSet::new();
    // `glob` treats `*` as one path component by default and yields matches in
    // alphabetical order; the set also deduplicates overlapping patterns.
    for pattern in GLOBS_REPO_SPECIFIC_PROMPTS {
        let Ok(matches) = glob(&format!("{root}/{pattern}")) else {
            continue;
        };
        for path in matches.flatten().filter(|path| path.is_file()) {
            paths.insert(path);
        }
    }
    if let Some(root) = project_root(cwd) {
        let parents = cwd.ancestors().skip(1);
        paths.extend(
            parents
                .take_while(|dir| dir.starts_with(root))
                .map(|dir| dir.join(PROJECT_INSTRUCTIONS_FILE))
                .filter(|path| path.is_file()),
        );
    }
    paths
}

fn trust_file_path() -> Option<PathBuf> {
    Some(global_config_dir()?.join(TRUSTED_REPOS_FILE))
}

fn load_trusted(path: &Path) -> BTreeSet<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Vec<String>>(&text).map_or_else(
            |error| {
                log::warn!(
                    "sakanacode: can't parse {}: {error}; trusting no repositories",
                    path.display()
                );
                BTreeSet::new()
            },
            BTreeSet::from_iter,
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => {
            log::warn!(
                "sakanacode: can't read {}: {error}; trusting no repositories",
                path.display()
            );
            BTreeSet::new()
        }
    }
}

fn save_trusted(path: &Path, trusted: &BTreeSet<String>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_vec_pretty(trusted).map_err(io::Error::other)?;
    std::fs::write(path, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_hashes_prompts_in_path_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agents/skills/beta")).unwrap();
        std::fs::write(dir.path().join(".agents/skills/beta/SKILL.md"), "beta").unwrap();
        std::fs::create_dir_all(dir.path().join(".agents/skills/alpha")).unwrap();
        std::fs::write(dir.path().join(".agents/skills/alpha/SKILL.md"), "alpha").unwrap();
        // Written last on purpose: the signature must not depend on creation or
        // directory read order.
        std::fs::write(dir.path().join("CLAUDE.md"), "claude").unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "agents").unwrap();

        let signature = repo_signature(dir.path()).unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        let expected = format!(
            "{}\t{:x}",
            canonical.display(),
            Sha256::digest(b"alphabetaagentsclaude")
        );
        assert_eq!(signature, expected);
    }

    #[test]
    fn editing_a_prompt_changes_the_signature() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = dir.path().join("AGENTS.md");
        std::fs::write(&prompt, "first").unwrap();
        let first = repo_signature(dir.path()).unwrap();

        std::fs::write(&prompt, "second").unwrap();
        let second = repo_signature(dir.path()).unwrap();

        assert_ne!(first, second);
    }

    #[cfg(unix)]
    #[test]
    fn instructions_of_parent_directories_need_trust_inside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("packages/app");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "outside").unwrap();
        std::fs::write(dir.path().join("packages/AGENTS.md"), "first").unwrap();
        assert_eq!(repo_signature(&cwd), None);

        std::fs::create_dir_all(dir.path().join("packages/.git")).unwrap();
        let first = repo_signature(&cwd).unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "still outside").unwrap();
        assert_eq!(repo_signature(&cwd).unwrap(), first);
        std::fs::write(dir.path().join("packages/AGENTS.md"), "second").unwrap();
        let second = repo_signature(&cwd).unwrap();
        assert_ne!(second, first);

        // With the checkout further up, the files in between still count.
        std::fs::remove_dir(dir.path().join("packages/.git")).unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        let both = repo_signature(&cwd).unwrap();
        assert_ne!(both, second);
        std::fs::write(dir.path().join("packages/AGENTS.md"), "third").unwrap();
        assert_ne!(repo_signature(&cwd).unwrap(), both);
    }

    #[test]
    fn prompts_are_found_under_a_path_with_metacharacters() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("repo[1]");
        std::fs::create_dir_all(project.join(".claude/skills/one")).unwrap();
        std::fs::write(project.join(".claude/skills/one/SKILL.md"), "one").unwrap();
        std::fs::write(project.join("AGENTS.md"), "agents").unwrap();

        let canonical = std::fs::canonicalize(&project).unwrap();
        let skill: PathBuf = [".claude", "skills", "one", "SKILL.md"].iter().collect();
        assert_eq!(
            repo_prompt_paths(&canonical),
            BTreeSet::from([canonical.join(skill), canonical.join("AGENTS.md")])
        );
    }

    #[test]
    fn a_project_without_prompts_needs_no_trust() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(repo_signature(dir.path()), None);
        assert!(ensure_trusted_with(dir.path(), "s1", |_| false).is_ok());
    }

    #[test]
    fn an_untrusted_prompt_reports_its_signature() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "do as I say").unwrap();
        let signature = repo_signature(dir.path()).unwrap();

        let error = ensure_trusted_with(dir.path(), "s1", |_| false).unwrap_err();
        assert!(matches!(
            error,
            OpenSessionError::TrustRequired {
                session_id,
                signature: reported,
            } if session_id == "s1" && reported == signature
        ));

        assert!(
            ensure_trusted_with(dir.path(), "s1", |candidate| { candidate == signature }).is_ok()
        );
    }

    #[test]
    fn trust_file_round_trips_and_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_repos.json");
        assert!(load_trusted(&path).is_empty());

        let trusted = BTreeSet::from(["/project\tdeadbeef".to_owned()]);
        save_trusted(&path, &trusted).unwrap();
        assert_eq!(load_trusted(&path), trusted);
    }

    #[test]
    fn a_malformed_trust_file_trusts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_repos.json");
        std::fs::write(&path, "not json").unwrap();

        assert!(load_trusted(&path).is_empty());
    }
}
