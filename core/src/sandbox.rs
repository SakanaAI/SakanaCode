//! Kernel sandbox for the processes the agent spawns (`bash`; `powershell` on
//! Windows): one backend per OS, each enforcing the OS-neutral path rules of
//! [`Policy`]. Every OS choice lives in this file.

#[cfg(target_os = "linux")]
mod linux;
// Pure text, so Linux CI tests the profile too.
#[cfg(any(target_os = "macos", test))]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

use std::path::Path;
use std::process::Stdio;

use tokio::process::Command;

use crate::policy::Policy;
use crate::providers;

#[cfg(target_os = "linux")]
pub use linux::warning;
#[cfg(target_os = "linux")]
use linux::{confine, name};
#[cfg(target_os = "macos")]
use macos::confine;
#[cfg(target_os = "windows")]
pub(crate) use windows::spawn;
#[cfg(target_os = "windows")]
pub use windows::warning;
#[cfg(target_os = "windows")]
use windows::{confine, name};

/// What confines the shell under `policy` in `cwd`, proven by running a no-op
/// there the way a confined tool call does; the error is why such calls are
/// refused.
pub async fn backend(policy: &Policy, cwd: &Path) -> anyhow::Result<String> {
    let name = name(policy)?;
    prove(policy, cwd).await?;
    Ok(name)
}

/// `bash -c true` under `policy` in `cwd`.
#[cfg(not(target_os = "windows"))]
async fn prove(policy: &Policy, cwd: &Path) -> anyhow::Result<()> {
    use anyhow::Context as _;

    let out = command(policy, cwd, "bash")?
        .args(["-c", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .await
        .context("start `bash` in the sandbox")?;
    // What the sandbox said, up to the first comma: `bwrap` adds a hint there.
    let stderr = String::from_utf8_lossy(&out.stderr);
    let said = stderr.split([',', '\n']).next().unwrap_or_default();
    let status = out.status;
    anyhow::ensure!(
        status.success(),
        "sandboxed `bash -c true` failed: {status} {said}"
    );
    Ok(())
}

/// MXC starts confined processes itself, so it proves itself too.
#[cfg(target_os = "windows")]
use windows::prove;

/// What a policy asks for and this host's sandbox does not give, with the
/// cause, for a host program to show.
#[derive(Debug, PartialEq, Eq)]
pub enum Warning {
    /// Shell commands can write the workspace's trap files.
    Weak(String),
    /// Shell commands are refused.
    NoShell(String),
}

impl std::fmt::Display for Warning {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let (why, so) = match self {
            Self::Weak(why) => (
                why,
                "shell commands can write the workspace's protected files, such as .git/hooks",
            ),
            Self::NoShell(why) => (why, "shell commands are refused"),
        };
        write!(f, "{why}: {so}")
    }
}

/// Nothing here: the sandbox holds every rule or refuses.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn warning(_policy: &Policy) -> Option<Warning> {
    None
}

/// Seatbelt ships with macOS, and holds any policy.
#[cfg(target_os = "macos")]
fn name(_policy: &Policy) -> anyhow::Result<String> {
    Ok("Seatbelt (sandbox-exec)".to_owned())
}

/// Called first in a host's `main`: a no-op in an ordinary run.
///
/// On Linux the sandbox starts the host program again inside itself, to apply
/// the rules a process can only put on itself. In that run this becomes the
/// command and never returns, or fails, and the host must exit.
pub fn enter() -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    linux::enter(std::env::args_os())?;
    Ok(())
}

/// `program` confined to `policy` and started in `cwd`; plain when `policy`
/// restricts nothing. Its environment lacks every listed provider's API key,
/// so a model-issued `env` cannot leak one.
///
/// Give the returned command arguments and pipes, not variables. On Linux
/// `env` and `envs` also reach `bwrap`, before the sandbox holds, and
/// `env_remove` and `env_clear` take nothing inherited (a secret) away from
/// `program`: its environment is saved here and restored inside the sandbox.
pub fn command(policy: &Policy, cwd: &Path, program: &str) -> anyhow::Result<Command> {
    let mut cmd = if policy.is_unrestricted() {
        Command::new(program)
    } else {
        confine(policy, dirs::home_dir().as_deref(), cwd, program)?
    };
    cmd.current_dir(cwd);
    detach_from_terminal(&mut cmd);
    for key in providers::api_key_envs() {
        cmd.env_remove(key);
    }
    Ok(cmd)
}

/// No stdin and no controlling terminal: a command that prompts (`rm` on
/// stdin, `openssl` on `/dev/tty`) fails at once instead of taking the CLI's
/// keystrokes.
fn detach_from_terminal(cmd: &mut Command) {
    cmd.stdin(Stdio::null());
    // SAFETY: `setsid` is async-signal-safe and the closure allocates nothing.
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// No backend, so confined modes refuse to run commands.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn name(_policy: &Policy) -> anyhow::Result<String> {
    anyhow::bail!("this OS has no kernel sandbox")
}

/// No backend: fail closed rather than silently run unconfined.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn confine(
    _policy: &Policy,
    _home: Option<&Path>,
    _cwd: &Path,
    program: &str,
) -> anyhow::Result<Command> {
    anyhow::bail!(
        "cannot run {program}: this permission mode needs a kernel sandbox, which this OS \
         lacks; refusing to run unsandboxed (use Full Access to run unconfined)"
    )
}

/// The same behavior, enforced by each OS's kernel.
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use std::path::PathBuf;
    use std::process::Output;

    use super::*;

    /// Set to test a host without `bwrap`.
    #[cfg(target_os = "linux")]
    const NO_BWRAP: &str = "SAKANACODE_TEST_NO_BWRAP";

    /// Names the folder standing in for WSL's interop sockets; empty for none.
    #[cfg(target_os = "linux")]
    const WSL_INTEROP: &str = "SAKANACODE_TEST_WSL_INTEROP";

    /// A workspace under home, since temp is always writable.
    pub(super) fn workspace() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("sakanacode_sandbox_")
            .tempdir_in(dirs::home_dir().unwrap())
            .unwrap()
    }

    /// The test binary as the step inside `bwrap`. libtest owns `main`, so
    /// this runs before it, with the arguments read from `/proc`: on musl std
    /// has none this early.
    #[cfg(target_os = "linux")]
    #[used]
    #[link_section = ".init_array"]
    static ENTER: extern "C" fn() = {
        extern "C" fn enter() {
            use std::os::unix::ffi::OsStringExt as _;
            let line = std::fs::read("/proc/self/cmdline").unwrap_or_default();
            let args = line
                .strip_suffix(&[0])
                .unwrap_or(&line)
                .split(|byte| *byte == 0);
            let args = args.map(|arg| std::ffi::OsString::from_vec(arg.to_vec()));
            linux::enter(args).expect("the sandbox's inner step");
        }
        enter
    };

    async fn run_in(mut cmd: Command, script: &str) -> Output {
        cmd.arg("-c").arg(script).output().await.unwrap()
    }

    async fn run(policy: &Policy, cwd: &Path, script: &str) -> Output {
        run_in(command(policy, cwd, "bash").unwrap(), script).await
    }

    /// `bash` in `cwd` under `policy`, with `home` as the home folder.
    fn bash_at_home(policy: &Policy, home: &Path, cwd: &Path) -> Command {
        let mut cmd = confine(policy, Some(home), cwd, "bash").unwrap();
        cmd.current_dir(cwd);
        cmd
    }

    /// The calling test again, in a process that has `variables`: the
    /// environment is shared by every test in this one.
    async fn again_with(variables: &[(&str, &str)]) {
        let thread = std::thread::current();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", thread.name().unwrap()])
            .envs(variables.iter().copied())
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// `doctor` names the backend these tests run under, once `bash` ran in it.
    #[tokio::test]
    async fn backend_names_the_enforcing_sandbox() {
        let ws = workspace();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        let backend = backend(&policy, ws.path()).await.unwrap();
        match warning(&policy) {
            // A Linux host without a usable `bwrap`.
            Some(warning) => {
                assert!(backend.starts_with("Landlock + seccomp"), "{backend}");
                assert!(backend.ends_with(&warning.to_string()), "{backend}");
            }
            None if cfg!(target_os = "linux") => {
                assert!(backend.starts_with("bubblewrap + Landlock"), "{backend}");
            }
            None => assert!(backend.starts_with("Seatbelt"), "{backend}"),
        }
    }

    /// The bundled provider's key is hidden whatever the user's file lists,
    /// and the rest of the environment arrives.
    #[tokio::test]
    async fn command_inherits_the_environment_without_the_api_key() {
        const KEPT: &str = "SAKANACODE_TEST_KEPT";
        if std::env::var_os(KEPT).is_none() {
            return again_with(&[(KEPT, "kept"), ("SAKANA_API_KEY", "key")]).await;
        }
        let ws = workspace();
        for policy in [
            Policy::full_access(),
            Policy::read_only([ws.path().to_owned()]),
            Policy::workspace_write([ws.path().to_owned()]),
        ] {
            let script = format!("echo \"${KEPT} ${{SAKANA_API_KEY-none}}\"");
            let out = run(&policy, ws.path(), &script).await;
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "kept none\n",
                "{out:?}"
            );
        }
    }

    /// `cat` sees end-of-file on stdin, and the shell leads its own process
    /// group. The PTY test below checks controlling-terminal access directly.
    #[tokio::test]
    async fn command_has_no_stdin_and_its_own_session() {
        let ws = workspace();
        let out = run(
            &Policy::full_access(),
            ws.path(),
            "cat; ps -o pgid= -p $$; echo $$",
        )
        .await;
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let ids: Vec<&str> = stdout.split_whitespace().collect();
        assert_eq!(ids.len(), 2, "{out:?}");
        assert_eq!(ids[0], ids[1], "{out:?}");
    }

    #[tokio::test]
    async fn command_cannot_read_the_callers_terminal() {
        // Give the test process a controlling terminal even on headless CI.
        const IN_PTY: &str = "SAKANACODE_TEST_IN_PTY";
        if std::env::var_os(IN_PTY).is_none() {
            let exe = std::env::current_exe().unwrap();
            let thread = std::thread::current();
            let test = thread.name().unwrap();
            let mut script = Command::new("script");
            script.env(IN_PTY, "1");
            #[cfg(target_os = "macos")]
            script
                .arg("-qe")
                .arg("/dev/null")
                .arg(exe)
                .args(["--exact", test]);
            #[cfg(target_os = "linux")]
            script
                .env("SHELL", "/bin/sh")
                .env("TEST_EXE", exe)
                .env("TEST_NAME", test)
                .args([
                    "-qe",
                    "-c",
                    r#"exec "$TEST_EXE" --exact "$TEST_NAME""#,
                    "/dev/null",
                ]);
            let out = script.output().await.unwrap();
            assert!(out.status.success(), "{out:?}");
            return;
        }

        std::fs::File::open("/dev/tty").expect("test parent must have a controlling terminal");
        let mut bash = command(&Policy::full_access(), Path::new("/"), "bash").unwrap();
        let status = bash
            .args([
                "-c",
                r#"
            [[ /dev/stdin -ef /dev/null ]] || exit 1
            if IFS= read -r line; then exit 2; fi
            if (exec 3</dev/tty); then exit 3; fi
        "#,
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success(), "{status}");
    }

    #[tokio::test]
    async fn detached_command_remains_a_waitable_child() {
        let mut bash = command(&Policy::full_access(), Path::new("/"), "bash").unwrap();
        let out = bash
            .args(["-c", r#"echo "$PPID"; exit 23"#])
            .output()
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(23));
        assert_eq!(
            String::from_utf8(out.stdout).unwrap().trim(),
            std::process::id().to_string()
        );
    }

    /// `bwrap` runs before the sandbox holds, and its loader obeys variables
    /// that can name a folder the agent writes.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn launcher_starts_with_an_empty_environment() {
        let ws = workspace();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        let mut bash = command(&policy, ws.path(), "bash").unwrap();
        let child = bash.args(["-c", "sleep 30"]).kill_on_drop(true);
        let child = child.spawn().unwrap();
        // The whole group, as the shell tool does: `bwrap` killed alone as it
        // starts leaves its child waiting for it forever.
        let _group = crate::process_tree::ProcessTree::of(&child);
        let launcher = format!("/proc/{}", child.id().unwrap());
        // `spawn` returns as the exec begins, a moment before the name changes.
        let forked = std::fs::read_to_string("/proc/thread-self/comm").unwrap();
        let mut name = forked.clone();
        for _ in 0..250 {
            name = std::fs::read_to_string(format!("{launcher}/comm")).unwrap();
            if name != forked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_ne!(name, forked);
        // A setuid `bwrap` cannot be read, and its loader obeys no variable.
        if let Ok(environment) = std::fs::read(format!("{launcher}/environ")) {
            assert!(environment.is_empty(), "{environment:?}");
        }
    }

    /// What built the sandbox stays out of it: a descriptor left open would
    /// be a way around the mounts.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn command_inherits_only_the_standard_descriptors() {
        let ws = workspace();
        std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        // Not the last command: `bash` would become `ls` and list its own.
        let out = run(&policy, ws.path(), "ls /proc/$$/fd; true").await;
        assert_eq!(String::from_utf8_lossy(&out.stdout), "0\n1\n2\n", "{out:?}");
    }

    /// macOS getcwd(3) reads each ancestor directory to reconstruct the path,
    /// so a workspace under home must allow traversing its parents.
    #[tokio::test]
    async fn confined_process_resolves_the_workspace_cwd() {
        let ws = workspace();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        let out = run(&policy, ws.path(), "pwd").await;
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(&*ws.path().to_string_lossy()),
            "{out:?}"
        );
    }

    /// A sandboxed command must not reach processes it did not start, but it
    /// must still be able to stop its own children (`timeout`, job control).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn signals_stop_at_the_sandbox_boundary() {
        let ws = workspace();
        let policy = Policy::read_only([ws.path().to_owned()]);

        let mut outside = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let out = run(&policy, ws.path(), &format!("kill -TERM {}", outside.id())).await;
        let survived = outside.try_wait().unwrap().is_none();
        let _ = outside.kill();
        let _ = outside.wait();
        assert!(!out.status.success(), "{out:?}");
        assert!(
            survived,
            "the sandbox signalled a process outside it: {out:?}"
        );

        let out = run(
            &policy,
            ws.path(),
            "sleep 60 & child=$!; kill -TERM \"$child\"; wait \"$child\"; echo status=$?",
        )
        .await;
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("status=143"),
            "a sandboxed command lost the ability to signal its child: {out:?}"
        );
    }

    /// Skip when the unconfined probe fails too: a headless session may have no
    /// pasteboard server, and then "the sandboxed read failed" proves nothing.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn the_clipboard_is_out_of_reach() {
        let ws = workspace();
        let unconfined = run(&Policy::full_access(), ws.path(), "pbpaste").await;
        if !unconfined.status.success() {
            return;
        }
        let out = run(
            &Policy::read_only([ws.path().to_owned()]),
            ws.path(),
            "pbpaste",
        )
        .await;
        assert!(!out.status.success(), "{out:?}");
    }

    #[tokio::test]
    async fn read_only_reads_but_cannot_write_the_workspace() {
        let ws = workspace();
        std::fs::write(ws.path().join("a.txt"), "readable").unwrap();
        let policy = Policy::read_only([ws.path().to_owned()]);

        let read = run(&policy, ws.path(), "cat a.txt").await;
        assert!(
            String::from_utf8_lossy(&read.stdout).contains("readable"),
            "{read:?}"
        );

        let write = run(&policy, ws.path(), "echo x > b.txt").await;
        assert!(!write.status.success(), "{write:?}");
        assert!(!ws.path().join("b.txt").exists());
    }

    #[tokio::test]
    async fn workspace_write_stays_inside_the_workspace() {
        let ws = workspace();
        let outside = workspace();
        let policy = Policy::workspace_write([ws.path().to_owned()]);

        let inside = run(&policy, ws.path(), "echo x > a.txt").await;
        assert!(inside.status.success(), "{inside:?}");

        let target = outside.path().join("b.txt");
        let escape = run(
            &policy,
            ws.path(),
            &format!("echo x > {}", target.display()),
        )
        .await;
        assert!(!escape.status.success(), "{escape:?}");
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn network_is_denied_unless_allowed() {
        let ws = workspace();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let script = format!(
            "exec 3<>/dev/tcp/127.0.0.1/{}",
            listener.local_addr().unwrap().port()
        );
        let denied = Policy::workspace_write([ws.path().to_owned()]);

        let out = run(&denied, ws.path(), &script).await;
        assert!(!out.status.success(), "{out:?}");

        let out = run(&denied.allow_network(true), ws.path(), &script).await;
        assert!(out.status.success(), "{out:?}");
    }

    /// A workspace entry can be a link the agent made: what protects the
    /// entry must not open the link's target.
    #[tokio::test]
    async fn linked_workspace_entry_grants_no_write_outside() {
        let ws = workspace();
        let outside = workspace();
        std::os::unix::fs::symlink(outside.path(), ws.path().join(".cargo")).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);

        let out = run(&policy, ws.path(), "echo x > a.txt; echo x > .cargo/b.txt").await;
        assert!(!out.status.success(), "{out:?}");
        assert!(ws.path().join("a.txt").exists(), "{out:?}");
        assert!(!outside.path().join("b.txt").exists());
    }

    /// The entry can turn into a link after the sandbox was laid out for it.
    #[tokio::test]
    async fn entry_linked_after_the_command_was_built_grants_no_write_outside() {
        let ws = workspace();
        let outside = workspace();
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);

        let cmd = command(&policy, ws.path(), "bash").unwrap();
        std::fs::rename(ws.path().join(".git"), ws.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.path().join(".git")).unwrap();
        let out = run_in(cmd, "echo x > .git/b.txt").await;
        assert!(!out.status.success(), "{out:?}");
        assert!(!outside.path().join("b.txt").exists());
    }

    /// A stand-in home under the real one, since temp is always writable.
    fn home_with(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = workspace();
        let home = dir.path().canonicalize().unwrap();
        for (file, content) in files {
            std::fs::create_dir_all(home.join(file).parent().unwrap()).unwrap();
            std::fs::write(home.join(file), content).unwrap();
        }
        (dir, home)
    }

    /// Secrets stay unreadable where the rest of home is readable.
    #[tokio::test]
    async fn secret_floor_holds_inside_a_readable_home() {
        let (_dir, home) = home_with(&[(".aws/credentials", "secret"), ("notes.txt", "notes")]);
        let ws = workspace();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        let cat = |file: &str| format!("cat {}", home.join(file).display());

        let notes = run_in(bash_at_home(&policy, &home, ws.path()), &cat("notes.txt")).await;
        assert!(notes.status.success(), "{notes:?}");

        let secret = run_in(
            bash_at_home(&policy, &home, ws.path()),
            &cat(".aws/credentials"),
        )
        .await;
        assert!(!secret.status.success(), "{secret:?}");
    }

    /// A command left running can swap what the next one is about to mount:
    /// that one gets what was checked, not where the link leads.
    #[tokio::test]
    async fn source_swapped_while_a_command_starts_is_not_followed() {
        let (_dir, home) = home_with(&[(".aws/credentials", "secret")]);
        let ws = workspace();
        std::fs::create_dir_all(ws.path().join(".sakana")).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        let cmd = bash_at_home(&policy, &home, ws.path());
        std::fs::rename(ws.path().join(".sakana"), ws.path().join("old")).unwrap();
        std::os::unix::fs::symlink(home.join(".aws"), ws.path().join(".sakana")).unwrap();
        let out = run_in(cmd, "cat .sakana/credentials").await;
        assert!(out.stdout.is_empty(), "{out:?}");
    }

    /// A trap name is the agent's to create: linked at a credential, or at
    /// home around one, it must not bring the credential back.
    #[tokio::test]
    async fn trap_linked_at_a_credential_keeps_it_hidden() {
        let (_dir, home) = home_with(&[(".aws/credentials", "secret")]);
        let cat = format!("cat {}", home.join(".aws/credentials").display());
        for target in [home.join(".aws"), home.clone()] {
            let ws = workspace();
            std::os::unix::fs::symlink(target, ws.path().join(".sakana")).unwrap();
            let policy = Policy::workspace_write([ws.path().to_owned()]);
            let out = run_in(bash_at_home(&policy, &home, ws.path()), &cat).await;
            assert!(!out.status.success(), "{out:?}");
            assert!(out.stdout.is_empty(), "{out:?}");
        }
    }

    /// With home itself as the workspace, a new file beside a secret reads back.
    #[tokio::test]
    #[cfg_attr(
        target_os = "linux",
        ignore = "known gap: Landlock grants a folder holding a secret child by child"
    )]
    async fn new_file_beside_a_secret_reads_back() {
        let (_dir, home) = home_with(&[(".aws/credentials", "secret")]);
        let policy = Policy::workspace_write([home.clone()]);

        let script = "echo fresh > new.txt && cat new.txt";
        let out = run_in(bash_at_home(&policy, &home, &home), script).await;
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("fresh"),
            "{out:?}"
        );
    }

    /// Started by root, the command must not keep root's capabilities: with
    /// them it could unmount what confines it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn command_holds_no_capabilities() {
        let ws = workspace();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        let out = run(&policy, ws.path(), "grep CapEff /proc/self/status").await;
        let held = String::from_utf8_lossy(&out.stdout);
        assert!(held.trim_end().ends_with("\t0000000000000000"), "{out:?}");
    }

    #[tokio::test]
    async fn trap_files_stay_unwritable() {
        let ws = workspace();
        std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        let out = run(&policy, ws.path(), "echo x > .git/hooks/pre-commit").await;
        assert!(!out.status.success(), "{out:?}");
        assert!(!ws.path().join(".git/hooks/pre-commit").exists());

        // Moving `.git` aside would leave the trap naming a path that is gone.
        let out = run(&policy, ws.path(), "mv .git aside && mkdir -p .git/hooks").await;
        assert!(!out.status.success(), "{out:?}");
        assert!(!ws.path().join("aside").exists());
    }

    /// The agent can leave a pipe at a protected name: building the next
    /// command must not wait on it for a writer.
    #[tokio::test]
    async fn pipe_at_a_protected_name_does_not_stall_the_next_command() {
        let ws = workspace();
        let pipe = ws.path().join(".cargo");
        let made = std::process::Command::new("mkfifo").arg(pipe).status();
        assert!(made.unwrap().success());
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        let cwd = ws.path().to_owned();
        // Built on a thread, so a regression fails the wait below instead of
        // hanging the suite.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || drop(tx.send(command(&policy, &cwd, "bash"))));
        let cmd = rx.recv_timeout(std::time::Duration::from_secs(10));
        let out = run_in(cmd.unwrap().unwrap(), "true").await;
        assert!(out.status.success(), "{out:?}");
    }

    /// The agent can make `.git` unsearchable, so the next command's sandbox
    /// cannot look inside it: that command must not start without the traps.
    #[tokio::test]
    async fn unsearchable_git_directory_keeps_its_traps() {
        use std::os::unix::fs::PermissionsExt as _;
        let ws = workspace();
        let git = ws.path().join(".git");
        std::fs::create_dir_all(git.join("hooks")).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o000)).unwrap();
        let script = "chmod 755 .git; echo x > .git/hooks/pre-commit";
        // Refused outright, or started and stopped at the trap.
        let out = match command(&policy, ws.path(), "bash") {
            Ok(cmd) => Some(run_in(cmd, script).await),
            Err(_) => None,
        };
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!out.is_some_and(|out| out.status.success()));
        assert!(!git.join("hooks/pre-commit").exists());
    }

    /// The CLI lists the current folder before the repository around it.
    #[tokio::test]
    async fn nested_roots_keep_their_traps_in_either_order() {
        let ws = workspace();
        let sub = ws.path().join("sub");
        std::fs::create_dir_all(sub.join(".cargo")).unwrap();
        std::fs::write(sub.join(".cargo/config.toml"), "").unwrap();
        for roots in [
            [sub.clone(), ws.path().to_owned()],
            [ws.path().to_owned(), sub.clone()],
        ] {
            let policy = Policy::workspace_write(roots);
            let out = run(&policy, &sub, "mv .cargo aside").await;
            assert!(!out.status.success(), "{out:?}");
            assert!(!sub.join("aside").exists());
            let out = run(&policy, &sub, "echo x > .cargo/config.toml").await;
            assert!(!out.status.success(), "{out:?}");
        }
    }

    /// A second root inside a trap folder does not make it writable again.
    #[tokio::test]
    async fn root_inside_a_trap_stays_unwritable() {
        let ws = workspace();
        let sub = ws.path().join(".sakana/sub");
        std::fs::create_dir_all(&sub).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned(), sub.clone()]);
        let out = run(&policy, ws.path(), "echo x > .sakana/sub/file").await;
        assert!(!out.status.success(), "{out:?}");
        assert!(!sub.join("file").exists());
    }

    #[tokio::test]
    #[cfg_attr(
        target_os = "linux",
        ignore = "known gap: neither a mount nor Landlock can deny a name that does not exist yet"
    )]
    async fn missing_trap_files_cannot_be_created() {
        let ws = workspace();
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);

        let out = run(&policy, ws.path(), "echo ../elsewhere > .git/commondir").await;
        assert!(!out.status.success(), "{out:?}");
        assert!(!ws.path().join(".git/commondir").exists());
    }

    /// Nor can a folder that holds one be brought in whole: a prepared folder
    /// renamed to its name would put the trap file in place.
    #[tokio::test]
    #[cfg_attr(
        target_os = "linux",
        ignore = "known gap: neither a mount nor Landlock can deny a name that does not exist yet"
    )]
    async fn missing_trap_folders_cannot_be_renamed_into_place() {
        for (folder, trap) in [
            (".cargo", "config.toml"),
            (".agents", "skills/demo/SKILL.md"),
            (".git", "hooks/pre-commit"),
        ] {
            let ws = workspace();
            let policy = Policy::workspace_write([ws.path().to_owned()]);
            let script = format!(
                "mkdir -p \"$(dirname made/{trap})\" && echo x > made/{trap} && mv made {folder}"
            );

            let out = run(&policy, ws.path(), &script).await;
            assert!(!out.status.success(), "{folder}: {out:?}");
            assert!(!ws.path().join(folder).join(trap).exists(), "{folder}");
        }
    }

    /// A folder that is there cannot be swapped for a prepared one either.
    #[tokio::test]
    async fn trap_folders_cannot_be_swapped_for_prepared_ones() {
        let ws = workspace();
        std::fs::create_dir_all(ws.path().join(".agents")).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        let script = "mkdir -p made/skills/demo && echo x > made/skills/demo/SKILL.md \
                      && mv .agents aside && mv made .agents";

        let out = run(&policy, ws.path(), script).await;
        assert!(!out.status.success(), "{out:?}");
        assert!(!ws.path().join("aside").exists());
        assert!(!ws.path().join(".agents/skills").exists());
    }

    /// A host without a usable `bwrap` runs a writable workspace on Landlock
    /// alone, and says that `bash` can then write the trap files.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_host_without_bwrap_runs_on_landlock_alone_and_warns() {
        let ws = workspace();
        std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);
        // As a host that is not WSL: WSL has no such fallback.
        if std::env::var_os(WSL_INTEROP).is_none() {
            return again_with(&[(WSL_INTEROP, "")]).await;
        }
        // A host that has `bwrap`: once more, as one that has none.
        let Some(warning) = warning(&policy) else {
            assert_eq!(std::env::var_os(NO_BWRAP), None);
            let backend = backend(&policy, ws.path()).await.unwrap();
            assert!(backend.starts_with("bubblewrap + Landlock"), "{backend}");
            return again_with(&[(NO_BWRAP, "1")]).await;
        };
        assert!(
            matches!(&warning, Warning::Weak(why) if why.starts_with("/usr/bin/bwrap ")),
            "{warning}"
        );
        let warning = warning.to_string();
        assert!(warning.ends_with(".git/hooks"), "{warning}");
        let backend = backend(&policy, ws.path()).await.unwrap();
        assert!(backend.starts_with("Landlock"), "{backend}");
        assert!(backend.ends_with(&warning), "{backend}");
        let out = run(&policy, ws.path(), "echo x > .git/hooks/pre-commit").await;
        assert!(out.status.success(), "{out:?}");
        let out = run(&policy, ws.path(), "echo x > ../outside").await;
        assert!(!out.status.success(), "{out:?}");
        // Nothing to warn of where the policy has no trap files.
        let read_only = Policy::read_only([ws.path().to_owned()]);
        assert_eq!(super::warning(&read_only), None);
    }

    /// The policies that confine a command, with and without trap files.
    #[cfg(target_os = "linux")]
    fn confining(ws: &Path) -> [Policy; 3] {
        [
            Policy::read_only([ws.to_owned()]),
            Policy::workspace_write([ws.to_owned()]),
            Policy::full_access().allow_network(false),
        ]
    }

    /// The sockets that start Windows programs are hidden under every policy.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn on_wsl_no_confined_command_reaches_the_interop_sockets() {
        let ws = workspace();
        let Some(interop) = std::env::var_os(WSL_INTEROP) else {
            // Without a usable `bwrap` the host refuses instead: the next test.
            if warning(&Policy::workspace_write([ws.path().to_owned()])).is_some() {
                return;
            }
            let interop = workspace();
            std::fs::write(interop.path().join("1_interop"), "").unwrap();
            let interop = interop.path().to_str().unwrap();
            let socket = format!("{interop}/1_interop");
            return again_with(&[(WSL_INTEROP, interop), ("WSL_INTEROP", &socket)]).await;
        };
        let interop = Path::new(&interop);
        let script = format!(
            "ls -A {} && echo \"${{WSL_INTEROP-unset}}\"",
            interop.display()
        );
        for policy in confining(ws.path()) {
            assert_eq!(warning(&policy), None);
            let backend = backend(&policy, ws.path()).await.unwrap();
            assert!(backend.starts_with("bubblewrap + Landlock"), "{backend}");
            let out = run(&policy, ws.path(), &script).await;
            assert_eq!(String::from_utf8_lossy(&out.stdout), "unset\n", "{out:?}");
        }
        // Full access confines nothing, and keeps Windows programs.
        let backend = backend(&Policy::full_access(), ws.path()).await.unwrap();
        assert!(!backend.contains("bubblewrap"), "{backend}");
        let out = run(&Policy::full_access(), ws.path(), &script).await;
        let socket = interop.join("1_interop");
        let reached = format!("1_interop\n{}\n", socket.display());
        assert_eq!(String::from_utf8_lossy(&out.stdout), reached, "{out:?}");
    }

    /// Landlock alone leaves the sockets in reach, so WSL has no fallback.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn on_wsl_a_host_without_bwrap_refuses_confined_commands() {
        let ws = workspace();
        if std::env::var_os(NO_BWRAP).is_none() {
            let interop = ws.path().to_str().unwrap();
            return again_with(&[(NO_BWRAP, "1"), (WSL_INTEROP, interop)]).await;
        }
        for policy in confining(ws.path()) {
            let Some(Warning::NoShell(why)) = warning(&policy) else {
                panic!("{:?}", warning(&policy));
            };
            assert!(why.starts_with("/usr/bin/bwrap "), "{why}");
            assert!(why.contains("WSL"), "{why}");
            let refused = command(&policy, ws.path(), "bash").unwrap_err();
            assert!(format!("{refused:#}").contains(&why), "{refused:#}");
            let unavailable = backend(&policy, ws.path()).await.unwrap_err();
            assert!(format!("{unavailable:#}").contains(&why), "{unavailable:#}");
        }
        // Full access needs no `bwrap`, here as on any host.
        assert_eq!(warning(&Policy::full_access()), None);
        let backend = backend(&Policy::full_access(), ws.path()).await.unwrap();
        assert!(!backend.contains("bubblewrap"), "{backend}");
        let out = run(&Policy::full_access(), ws.path(), "true").await;
        assert!(out.status.success(), "{out:?}");
    }

    /// A host program can replace a trap file while a command runs (Git
    /// renames a new file over `.git/config`): the new file is a trap too.
    #[tokio::test]
    #[cfg_attr(
        target_os = "linux",
        ignore = "known gap: a mount covers the file at a name, not the name"
    )]
    async fn trap_replaced_by_the_host_during_a_command_stays_unwritable() {
        let ws = workspace();
        let config = ws.path().join(".git/config");
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();
        std::fs::write(&config, "").unwrap();
        let policy = Policy::workspace_write([ws.path().to_owned()]);

        let script = "touch started; until [ -e replaced ]; do sleep 0.05; done; \
            echo x >> .git/config";
        let mut bash = command(&policy, ws.path(), "bash").unwrap();
        let bash = bash.args(["-c", script]).stderr(Stdio::piped());
        let mut child = bash.kill_on_drop(true).spawn().unwrap();
        let started = ws.path().join("started");
        for _ in 0..500 {
            if started.exists() || child.try_wait().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        if !started.exists() {
            let _ = child.start_kill();
            let out = child.wait_with_output().await;
            panic!("the shell never started: {out:?}");
        }
        std::fs::write(ws.path().join("new"), "").unwrap();
        std::fs::rename(ws.path().join("new"), &config).unwrap();
        std::fs::write(ws.path().join("replaced"), "").unwrap();

        let out = child.wait_with_output().await.unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "");
    }

    /// The traps are single files inside `.git`: the rest of it stays writable.
    #[tokio::test]
    async fn git_commits_inside_the_workspace() {
        let ws = workspace();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(ws.path())
            .status()
            .unwrap();
        assert!(init.success());
        let policy = Policy::workspace_write([ws.path().to_owned()]);

        // Signing would need the user's keys, which are behind the secret floor.
        let commit = "echo x > a.txt && git add a.txt && git -c user.name=t \
            -c user.email=t@example.com -c commit.gpgsign=false commit -qm first";
        let out = run(&policy, ws.path(), commit).await;
        assert!(out.status.success(), "{out:?}");
    }
}
