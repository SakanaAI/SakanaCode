//! The login shell's exported environment for the `bash` tool.
//!
//! An app started from Finder or the Dock inherits launchd's bare `PATH` and
//! none of the variables a shell profile exports, so tools such as pyenv,
//! nvm, conda and Homebrew are "command not found". The first `bash` call
//! captures the user's login-shell environment once and reuses it later.
//! This mirrors a terminal launch, except for the provider API keys that
//! [`crate::sandbox::command`] always hides.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal as _;
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context as _;
use tokio::io::AsyncReadExt as _;
use tokio::process::{ChildStdout, Command};
use tokio::sync::OnceCell;

use crate::sliceutils::between_subslice;

/// Brackets the `env -0` dump; a profile may print its own output too.
const MARK: &str = "__SAKANACODE_SHELL_ENV__";

/// A profile that never returns must not hang the first tool call.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

/// A profile that prints without end must not exhaust memory.
const CAPTURE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// The exported variables of the user's login shell.
pub(super) struct ShellEnv {
    vars: HashMap<OsString, OsString>,
}

impl ShellEnv {
    /// Apply the captured variables to `cmd`.
    ///
    /// Only the selected toolchain variables are copied, and their login-shell
    /// values override the app's values for this child process. The app's own
    /// environment is unchanged. Provider API keys are never applied:
    /// [`crate::sandbox::command`] removes them.
    pub(super) fn apply(&self, cmd: &mut Command) {
        for (name, value) in &self.vars {
            if is_importable(name.as_os_str()) {
                cmd.env(name, value);
            }
        }
    }

    /// Parse a NUL-delimited `env -0` dump.
    fn parse(dump: &[u8]) -> anyhow::Result<Self> {
        let mut vars = HashMap::new();
        for entry in dump
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            let Some(equals) = entry.iter().position(|byte| *byte == b'=') else {
                anyhow::bail!(
                    "malformed environment entry: {:?}",
                    String::from_utf8_lossy(entry)
                );
            };
            anyhow::ensure!(
                equals > 0,
                "malformed environment entry: {:?}",
                String::from_utf8_lossy(entry)
            );
            vars.insert(
                OsString::from_vec(entry[..equals].to_vec()),
                OsString::from_vec(entry[equals + 1..].to_vec()),
            );
        }
        anyhow::ensure!(
            vars.contains_key(OsStr::new("PATH")),
            "the login shell exported no PATH"
        );
        Ok(Self { vars })
    }
}

/// Capture the login shell's environment once per process.
///
/// A failure is cached too: a profile that hangs or prints nothing must not
/// delay every later `bash` call. The first call pays the capture; no other
/// call does.
pub(super) async fn get() -> Option<&'static ShellEnv> {
    static ENV: OnceCell<Option<ShellEnv>> = OnceCell::const_new();
    ENV.get_or_init(capture_once).await.as_ref()
}

/// Whether `name` is an allowed login-shell variable.
fn is_importable(name: &OsStr) -> bool {
    crate::constants::shell_env::IMPORT_VARS
        .iter()
        .any(|key| name == OsStr::new(key))
        && !crate::providers::api_key_envs()
            .iter()
            .any(|key| name == OsStr::new(key.as_str()))
}

/// Capture the login shell's environment once.
async fn capture_once() -> Option<ShellEnv> {
    // A terminal launch already carries the user's environment, and tests
    // must not depend on the developer's profile. `parse` and `apply` are
    // unit-tested directly; the capture path has its own test below.
    if cfg!(test) || std::io::stdin().is_terminal() || std::io::stdout().is_terminal() {
        return None;
    }

    let shell = std::env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| OsString::from("/bin/sh"));
    match capture(Path::new(&shell)).await {
        Ok(env) => {
            log::info!(
                "bash: imported {} variables from the login shell {}",
                env.vars.len(),
                shell.to_string_lossy()
            );
            Some(env)
        }
        Err(error) => {
            log::warn!(
                "bash: cannot import the login shell environment from {}: {error:#}",
                shell.to_string_lossy()
            );
            None
        }
    }
}

/// Run `shell` as an interactive login shell and read its `env -0` dump.
async fn capture(shell: &Path) -> anyhow::Result<ShellEnv> {
    let mut arg0 = OsString::from("-");
    arg0.push(shell.file_name().context("SHELL names no program")?);
    // A leading `-` in argv[0] asks for a login shell: csh and tcsh refuse
    // `-l` beside other flags. `-i` reads `.zshrc` and the other interactive
    // files where pyenv and nvm usually add themselves.
    let script = format!("printf %s {MARK}; env -0; printf %s {MARK}");
    let mut child = Command::new(shell)
        .arg0(arg0)
        .args(["-i", "-c"])
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start {}", shell.display()))?;
    let stdout = child.stdout.take().context("shell stdout")?;
    let printed = tokio::time::timeout(CAPTURE_TIMEOUT, read_between_marks(stdout)).await;
    // Printed or out of time, the shell is done: its logout hooks must not
    // hold up the tool call.
    let _ = child.start_kill();
    let _ = child.wait().await;
    let dump = printed
        .with_context(|| format!("the login shell did not finish within {CAPTURE_TIMEOUT:?}"))??;
    ShellEnv::parse(&dump)
}

/// Read `stdout` up to the closing mark, leaving profile noise behind.
async fn read_between_marks(mut stdout: ChildStdout) -> anyhow::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        if let Some(dump) = between_subslice(&output, MARK.as_bytes()) {
            return Ok(dump.to_vec());
        }
        anyhow::ensure!(
            output.len() < CAPTURE_MAX_BYTES,
            "the login shell printed more than {CAPTURE_MAX_BYTES} bytes"
        );
        let read = stdout.read(&mut chunk).await.context("read shell stdout")?;
        anyhow::ensure!(
            read > 0,
            "the login shell exited before printing its environment"
        );
        output.extend_from_slice(&chunk[..read]);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    /// The variables `cmd` sets explicitly, not the ones it inherits.
    fn explicit_env(cmd: &Command) -> HashMap<OsString, Option<OsString>> {
        cmd.as_std()
            .get_envs()
            .map(|(name, value)| (name.to_owned(), value.map(OsStr::to_owned)))
            .collect()
    }

    #[test]
    fn parse_keeps_values_verbatim() {
        let env = ShellEnv::parse(b"PATH=/login/bin\0TEXT=two\nlines\0EQUALS=a=b\0").unwrap();
        assert_eq!(
            env.vars.get(OsStr::new("TEXT")),
            Some(&OsString::from("two\nlines"))
        );
        assert_eq!(
            env.vars.get(OsStr::new("EQUALS")),
            Some(&OsString::from("a=b"))
        );
    }

    #[test]
    fn parse_requires_a_path() {
        assert!(ShellEnv::parse(b"HOME=/home\0").is_err());
    }

    #[test]
    fn imports_toolchain_paths_but_not_arbitrary_or_injection_variables() {
        for name in [
            "PATH",
            "LD_LIBRARY_PATH",
            "DYLD_LIBRARY_PATH",
            "DYLD_FALLBACK_LIBRARY_PATH",
            "CC",
            "LIBRARY_PATH",
            "C_INCLUDE_PATH",
            "PKG_CONFIG_PATH",
            "SDKROOT",
            "CARGO_HOME",
            "GOROOT",
            "PYENV_ROOT",
            "PYENV_VERSION",
        ] {
            assert!(is_importable(OsStr::new(name)), "{name}");
        }
        for name in [
            "GH_TOKEN",
            "EDITOR",
            "PWD",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
        ] {
            assert!(!is_importable(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn apply_overrides_values_for_the_child_without_mutating_the_parent() {
        let env =
            ShellEnv::parse(b"PATH=/login/bin\0CARGO_HOME=/login/cargo\0PWD=/login\0").unwrap();
        let parent_path = std::env::var_os("PATH");
        let mut cmd = Command::new("sh");
        cmd.env("PATH", "/app/bin").env("CARGO_HOME", "/app/cargo");

        env.apply(&mut cmd);

        let vars = explicit_env(&cmd);
        assert_eq!(
            vars.get(OsStr::new("PATH")),
            Some(&Some(OsString::from("/login/bin")))
        );
        assert_eq!(
            vars.get(OsStr::new("CARGO_HOME")),
            Some(&Some(OsString::from("/login/cargo")))
        );
        assert_eq!(std::env::var_os("PATH"), parent_path);
        // PWD describes the capturing shell, not the command's cwd, and is not
        // in the allowlist.
        assert!(!vars.contains_key(OsStr::new("PWD")));
    }

    #[test]
    fn apply_never_copies_a_provider_api_key() {
        let env = ShellEnv::parse(b"PATH=/login/bin\0SAKANA_API_KEY=secret\0").unwrap();
        let mut cmd = Command::new("sh");

        env.apply(&mut cmd);

        assert!(!explicit_env(&cmd).contains_key(OsStr::new("SAKANA_API_KEY")));
    }

    #[test]
    fn apply_ignores_unlisted_profile_variables() {
        let env = ShellEnv::parse(
            b"PATH=/login/bin\0EDITOR=vim\0PWD=/login\0GH_TOKEN=secret\0LD_PRELOAD=/tmp/x.so\0",
        )
        .unwrap();
        let mut cmd = Command::new("sh");

        env.apply(&mut cmd);

        let vars = explicit_env(&cmd);
        for name in ["EDITOR", "PWD", "GH_TOKEN", "LD_PRELOAD"] {
            assert!(!vars.contains_key(OsStr::new(name)), "{name}");
        }
    }

    /// A fake shell makes the capture independent of the developer's profile.
    #[tokio::test]
    async fn capture_reads_the_marked_dump() {
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("fake-shell");
        std::fs::write(
            &shell,
            format!("#!/bin/sh\nprintf %s {MARK}\nenv -0\nprintf %s {MARK}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();

        let env = capture(&shell).await.unwrap();

        assert!(env.vars.contains_key(OsStr::new("PATH")));
    }
}
