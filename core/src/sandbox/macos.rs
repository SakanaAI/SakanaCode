//! macOS backend: the policy's path rules as a Seatbelt (SBPL) profile, applied by
//! `sandbox-exec`.

use std::fmt::Write;
use std::path::Path;

use tokio::process::Command;

use crate::policy::{Hidden, Policy};

/// `program` under `sandbox-exec`, confined to `policy`. The profile holds
/// wherever the command starts, so `_cwd` is unused.
pub fn confine(
    policy: &Policy,
    home: Option<&Path>,
    _cwd: &Path,
    program: &str,
) -> anyhow::Result<Command> {
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p").arg(profile(policy, home)).arg(program);
    Ok(cmd)
}

/// The Seatbelt profile enforcing `policy`.
///
/// It is allow-by-default (a bare `(deny default)` aborts processes at
/// startup: dyld/libsystem need too much), with the policy's restrictions carved
/// out as denies. The secret floor is emitted last, so no earlier exception
/// can reopen it.
fn profile(policy: &Policy, home: Option<&Path>) -> String {
    let mut p = String::from("(version 1)\n(allow default)\n(deny lsopen)\n");
    if !policy.allows_network() {
        p.push_str("(deny network*)\n");
    }
    deny_session_services(&mut p);

    if let Some(writable) = policy.writable_paths() {
        p.push_str("(deny file-write* (require-all (subpath \"/\")\n");
        for path in &writable {
            let _ = writeln!(p, "  (require-not (subpath {}))", sbpl_string(path));
        }
        p.push_str("))\n");
    }
    for path in policy.protected_paths() {
        let _ = writeln!(p, "(deny file-write* (subpath {}))", sbpl_string(&path));
    }
    // A trap file only protects the repository while `.git` is the directory
    // the trap names. Renaming it away is an unlink of the entry itself, which
    // `file-write*` above does not cover.
    for path in policy.unlink_denied_paths() {
        let _ = writeln!(
            p,
            "(deny file-write-unlink (literal {}))",
            sbpl_string(&path)
        );
    }
    // Nor may the directory be made anew: the traps name files inside it, so
    // a prepared directory renamed to its name would bring them along.
    for path in policy.create_denied_paths() {
        let _ = writeln!(
            p,
            "(deny file-write-create (literal {}))",
            sbpl_string(&path)
        );
    }

    match policy.hidden(home) {
        Some(Hidden::Everything) => p.push_str("(deny file-read-data)\n"),
        Some(Hidden::Home { home: dir, except }) => {
            let _ = writeln!(
                p,
                "(deny file-read-data (require-all (subpath {})",
                sbpl_string(&dir)
            );
            for path in &except {
                let _ = writeln!(p, "  (require-not (subpath {}))", sbpl_string(path));
            }
            p.push_str("))\n");
        }
        None => {}
    }
    for path in policy.secret_paths(home) {
        let _ = writeln!(p, "(deny file-read* (subpath {}))", sbpl_string(&path));
    }
    p
}

/// Deny the session channels a shell command has no business reaching.
///
/// Two kinds of access escape the workspace model: the pasteboard, which holds
/// whatever the user last copied, and signals to processes outside this
/// sandbox, which let a command stop (or probe) the app that spawned it.
///
/// The signal deny comes first and the allows come after: SBPL applies the
/// last matching rule, so descendants of this sandbox — job control, `timeout`,
/// build tools — keep signalling each other. Keychain (`securityd`) and
/// preference (`cfprefsd`) access stay reachable on purpose: credential
/// helpers for `git`/`docker` need the former, and denying the latter breaks
/// most CFPreferences-based tools without hiding the preference files, which
/// the read policy already governs.
fn deny_session_services(p: &mut String) {
    p.push_str("(deny signal (target others))\n");
    p.push_str("(allow signal (target self))\n");
    p.push_str("(allow signal (target same-sandbox))\n");
    p.push_str("(deny mach-lookup\n");
    p.push_str("  (global-name-prefix \"com.apple.pasteboard\")\n");
    p.push_str("  (global-name \"com.apple.pboard\")\n");
    p.push_str("  (global-name \"com.apple.coreservices.uasharedpasteboardmanager.xpc\"))\n");
}

/// Quote a path as an SBPL string literal, escaping `\` and `"`.
fn sbpl_string(path: &Path) -> String {
    let escaped = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::policy::{ReadMode, WriteMode};

    fn profile_of(policy: &Policy) -> String {
        profile(policy, Some(Path::new("/home/u")))
    }

    fn ws() -> Policy {
        Policy::workspace_write([PathBuf::from("/work/space")])
    }

    #[test]
    fn confine_runs_the_program_under_sandbox_exec() {
        let cmd = confine(&ws(), None, Path::new("/"), "bash").unwrap();
        let cmd = cmd.as_std();
        assert_eq!(cmd.get_program(), "/usr/bin/sandbox-exec");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args[0], "-p");
        assert_eq!(args[2], "bash");
    }

    #[test]
    fn network_denied_unless_opted_in() {
        assert!(profile_of(&ws()).contains("(deny network*)"));
        assert!(!profile_of(&ws().allow_network(true)).contains("(deny network*)"));
    }

    #[test]
    fn clipboard_and_outside_signals_are_denied() {
        let profile = profile_of(&ws());
        assert!(profile.contains("(deny signal (target others))"));
        assert!(profile.contains("(global-name-prefix \"com.apple.pasteboard\")"));
        assert!(
            profile.find("(deny signal").unwrap() < profile.find("(allow signal").unwrap(),
            "the allows must follow the deny so children keep their signals: {profile}"
        );
        assert!(profile.contains("(allow signal (target same-sandbox))"));
    }

    #[test]
    fn credential_and_preference_services_stay_reachable() {
        // Denying these would break osxkeychain credential helpers and most
        // CFPreferences-based tools; #953 deliberately leaves them alone.
        let profile = profile_of(&ws());
        assert!(!profile.contains("securityd") && !profile.contains("SecurityServer"));
        assert!(!profile.contains("cfprefsd"));
    }

    #[test]
    fn secret_floor_is_emitted_last() {
        for write_mode in [WriteMode::Denied, WriteMode::Workspace] {
            let profile = profile_of(&Policy::new(
                ReadMode::Workspace,
                write_mode.clone(),
                [PathBuf::from("/work/space")],
            ));
            let floor = profile.find(".aws").unwrap();
            let exempt = profile.find("file-read-data").unwrap();
            assert!(
                floor > exempt,
                "floor must be emitted last ({write_mode:?})"
            );
        }
    }

    #[test]
    fn read_only_never_names_the_root() {
        // WorkspaceWrite names the root once as a write exception plus once per
        // trap file and per trap folder; ReadOnly never names it at all.
        let root = PathBuf::from("/work/space");
        let rw = Policy::workspace_write([root.clone()]);
        let ro = Policy::read_only([root]);
        assert_eq!(
            profile_of(&rw).matches("/work/space").count(),
            1 + rw.protected_paths().len() + rw.create_denied_paths().len()
        );
        assert_eq!(profile_of(&ro).matches("/work/space").count(), 0);
    }

    #[test]
    fn trap_folders_cannot_be_made_anew() {
        let profile = profile_of(&ws());
        for folder in [".git", ".cargo", ".agents"] {
            let expected = format!(
                "(deny file-write-create (literal {}))",
                sbpl_string(&Path::new("/work/space").join(folder))
            );
            assert!(profile.contains(&expected), "{folder}: {profile}");
        }
        // ReadOnly already forbids every write; Full promises no protection.
        let read_only = Policy::read_only([PathBuf::from("/work/space")]);
        assert!(!profile_of(&read_only).contains("file-write-create"));
        assert!(!profile_of(&Policy::full_access()).contains("file-write-create"));
    }

    #[test]
    fn git_directory_cannot_be_renamed_away() {
        let temp_dir = tempfile::tempdir().unwrap();
        let ws_path = std::fs::canonicalize(temp_dir.path()).unwrap();
        let ws = Policy::workspace_write([ws_path.clone()]);

        std::fs::create_dir_all(temp_dir.path().join(".git")).unwrap();

        let profile = profile_of(&ws);
        let expected = format!(
            r#"(deny file-write-unlink (literal "{}/.git"))"#,
            ws_path.to_str().unwrap()
        );
        assert!(
            profile.contains(&expected),
            "the .git entry must not be removable: {profile}\nexpected_pattern={expected}"
        );
        // ReadOnly already forbids every write; Full promises no protection.
        assert!(!profile_of(&Policy::read_only([ws_path])).contains("unlink"));
        assert!(!profile_of(&Policy::full_access()).contains("unlink"));
    }

    #[test]
    fn sbpl_string_escapes_for_scheme_not_shell() {
        // SBPL strings are Scheme-style double-quoted literals: only `\` and `"`
        // need escaping. Shell quoting (e.g. shlex, which single-quotes) would
        // be wrong here: the profile is not parsed by a shell.
        assert_eq!(sbpl_string(Path::new("/work/space")), r#""/work/space""#);
        assert_eq!(sbpl_string(Path::new(r#"/a/"b"/c"#)), r#""/a/\"b\"/c""#);
        assert_eq!(sbpl_string(Path::new(r"/weird/a\b")), r#""/weird/a\\b""#);
    }
}
