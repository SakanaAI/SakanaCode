//! Windows backend: the policy's path rules as a Microsoft eXecution Container
//! (MXC) ProcessContainer request, run through the `mxc-sdk` crate.
//!
//! ProcessContainer grants by allow-list: a confined process reads only what
//! the request grants, plus the system folders Windows opens to every
//! AppContainer, and an explicit denial wins over any grant. MXC starts the
//! process itself, so a confined command comes from [`spawn`], not from
//! `sandbox::command`.
//!
//! Its rules hold by path. A denied or read-only folder cannot be renamed, but
//! a writable folder above one can, and the rule does not follow it (`.git`
//! renamed away leaves `.git/config` writable under the new name; microsoft/mxc
//! #1794 and #1822). So while a command runs, this process holds every such
//! folder open without delete sharing ([`hold_against_rename`]): Windows then
//! refuses to rename or move it, whoever asks.
//!
//! One gap against macOS stays: a ruled path whose parent is missing or is a
//! file fails the whole launch, so the rule moves up to that ancestor. A
//! missing trap or secret is denied at its nearest missing ancestor (no
//! command can create `.agents` at all while `.agents/skills` is a trap), and
//! the `.git` file of a linked worktree is read-only as a whole.
//!
//! The child starts from this process's environment, without the provider API
//! keys: ProcessContainer would otherwise give it the user's default one.
//! No temp folder is granted: Windows points the container's `TEMP` and `TMP`
//! at a folder of its own, which MXC removes when the container ends.
//! (`std::env::temp_dir()` follows `TMP`, so granting it would let that
//! variable widen the sandbox.)

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context as _;
use mxc_sdk::v1::{
    self, configs::ProcessContainerConfig, ContainerRequest, Containment, FilesystemPolicy,
    MxcProcess, NetworkAction, NetworkEgressPolicy, NetworkIngressPolicy, NetworkPolicy,
    SpawnOptions, UiPolicy,
};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use super::Warning;
use crate::constants::tool::CONFINED_POWERSHELL;
use crate::pathutils::name_folded;
use crate::policy::{Hidden, Policy};
use crate::providers;

/// Why shell commands are refused here; `None` where every rule holds.
pub fn warning(policy: &Policy) -> Option<Warning> {
    if policy.is_unrestricted() {
        return None;
    }
    probe().err().map(|e| Warning::NoShell(e.clone()))
}

/// The backend confining `policy` on this host, or why it cannot.
pub fn name(_policy: &Policy) -> anyhow::Result<String> {
    let tier = probe().map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(format!("MXC ProcessContainer ({tier})"))
}

/// MXC starts confined processes itself: they come from [`spawn`].
pub fn confine(
    _policy: &Policy,
    _home: Option<&Path>,
    _cwd: &Path,
    program: &str,
) -> anyhow::Result<tokio::process::Command> {
    anyhow::bail!(
        "cannot run {program} from a Command: on Windows the sandbox (MXC) starts confined \
         processes itself; refusing to run unsandboxed (use Full Access to run unconfined)"
    )
}

/// PowerShell, started as the `powershell` tool starts it, run confined to
/// `policy` in `cwd`, as `sandbox::backend` proves a backend.
pub async fn prove(policy: &Policy, cwd: &Path) -> anyhow::Result<()> {
    if policy.is_unrestricted() {
        return Ok(());
    }
    let line = format!("{CONFINED_POWERSHELL} -Command exit 0");
    let mut child = spawn(policy, dirs::home_dir().as_deref(), cwd, &line)?;
    let code = child.wait().await.context("powershell.exe")?;
    anyhow::ensure!(
        code == 0,
        "sandboxed `powershell.exe` failed: exit code {code}"
    );
    Ok(())
}

/// A command running in its container. Dropping it kills everything the
/// command started, then lets its folders be renamed again.
pub struct Sandboxed {
    process: MxcProcess,
    stdout: Option<tokio::fs::File>,
    stderr: Option<tokio::fs::File>,
    /// Released after `process`: fields drop in order.
    _held: Vec<OwnedHandle>,
}

impl Sandboxed {
    pub fn take_stdout(&mut self) -> Option<tokio::fs::File> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<tokio::fs::File> {
        self.stderr.take()
    }

    /// The exit code, once the command has exited. MXC only waits blocking,
    /// so this polls, and a cancelled wait leaves the command to `Drop`.
    ///
    /// Then MXC's own wait ends what the command left running in the
    /// background, which would otherwise hold the pipes open; read them
    /// alongside this. The command has exited, so that wait does not block on
    /// it.
    pub async fn wait(&mut self) -> std::io::Result<i32> {
        while self.process.try_wait()?.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        match self.process.wait()? {
            v1::WaitResult::Exited(code) => Ok(code),
            // The request sets no timeout.
            outcome => Err(std::io::Error::other(format!(
                "the sandbox (MXC) ended the command: {outcome:?}"
            ))),
        }
    }
}

/// `command_line` confined to `policy`, started in `cwd`, with empty stdin.
pub fn spawn(
    policy: &Policy,
    home: Option<&Path>,
    cwd: &Path,
    command_line: &str,
) -> anyhow::Result<Sandboxed> {
    probe().map_err(|e| anyhow::anyhow!("refusing to run unsandboxed: {e}"))?;
    // MXC would start the command in System32 instead, and report success.
    anyhow::ensure!(
        cwd.is_dir(),
        "the working directory {} is not a folder",
        cwd.display()
    );
    // Before the request reads what exists: a folder held now stays put.
    let held = hold_against_rename(policy, home).context("refusing to run")?;
    let environment = std::env::vars_os()
        .filter(|(key, _)| {
            !providers::api_key_envs()
                .iter()
                .any(|hidden| key.eq_ignore_ascii_case(hidden))
        })
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let request = request(policy, home, cwd, command_line, environment);
    let mut process = v1::spawn(request, SpawnOptions::default())
        .map_err(|e| anyhow::anyhow!("start the sandbox (MXC): {e}"))?;
    let stdio = process
        .take_native_stdio()
        .context("take the sandbox's pipes")?
        .context("the sandbox (MXC) gave the command no pipes")?;
    // Closed at once: a command that prompts gets end-of-file.
    drop(stdio.stdin);
    let reader = |pipe: Option<OwnedHandle>| {
        pipe.map(|pipe| tokio::fs::File::from_std(std::fs::File::from(pipe)))
    };
    Ok(Sandboxed {
        stdout: reader(stdio.stdout),
        stderr: reader(stdio.stderr),
        process,
        _held: held,
    })
}

/// The three path lists of the request enforcing `policy`.
#[derive(Debug, Default)]
struct PathRules {
    writable: BTreeSet<PathBuf>,
    readable: BTreeSet<PathBuf>,
    denied: BTreeSet<PathBuf>,
}

fn path_rules(policy: &Policy, home: Option<&Path>) -> PathRules {
    let mut rules = PathRules::default();
    match policy.writable_paths() {
        None => rules.writable.extend(drives()),
        // `ALWAYS_WRITABLE` names POSIX folders; the container's own temp
        // folder needs no grant.
        Some(paths) => rules
            .writable
            .extend(paths.into_iter().filter(|path| path.is_absolute())),
    }
    match policy.hidden(home) {
        None => rules.readable.extend(drives()),
        Some(Hidden::Home { except, .. }) => rules.readable.extend(except),
        Some(Hidden::Everything) => {}
    }
    for path in policy.protected_paths() {
        // An existing file in place of a folder (`.git` in a linked worktree)
        // is the trap itself: readable, so git still finds the repository.
        let at = ruled_at(&path);
        if std::fs::symlink_metadata(&at).is_ok() {
            rules.readable.insert(at);
        } else {
            rules.denied.insert(at);
        }
    }
    rules
        .denied
        .extend(policy.secret_paths(home).iter().map(|path| ruled_at(path)));
    // Trap and secret paths are joined with `/`; ProcessContainer wants `\`.
    let native = |set: &BTreeSet<PathBuf>| set.iter().map(|path| native(path)).collect();
    PathRules {
        writable: native(&rules.writable),
        readable: native(&rules.readable),
        denied: native(&rules.denied),
    }
}

/// The ProcessContainer request enforcing `policy`.
fn request(
    policy: &Policy,
    home: Option<&Path>,
    cwd: &Path,
    command_line: &str,
    environment: Vec<(String, String)>,
) -> ContainerRequest {
    let rules = path_rules(policy, home);
    let strings = |set: BTreeSet<PathBuf>| set.iter().map(|p| p.display().to_string()).collect();
    let action = if policy.allows_network() {
        NetworkAction::Allow
    } else {
        NetworkAction::Deny
    };
    let mut request = ContainerRequest::new(command_line);
    request.containment = Containment::ProcessContainer(ProcessContainerConfig::default());
    request.working_directory = Some(native(cwd).display().to_string());
    request.environment = Some(environment);
    request.filesystem = Some(FilesystemPolicy {
        readwrite_paths: strings(rules.writable),
        readonly_paths: strings(rules.readable),
        denied_paths: strings(rules.denied),
        ..FilesystemPolicy::default()
    });
    // Console programs need Win32k to start (user32 fails to initialize
    // without it); clipboard, input injection and desktops stay closed.
    request.ui = Some(UiPolicy {
        disable: false,
        ..UiPolicy::default()
    });
    request.network = Some(NetworkPolicy {
        egress: Some(NetworkEgressPolicy {
            default: Some(action),
            ..NetworkEgressPolicy::default()
        }),
        ingress: Some(NetworkIngressPolicy {
            default: Some(action),
            host_loopback: Some(action),
        }),
        ..NetworkPolicy::default()
    });
    request
}

/// The folders a command could rename to move a trap or secret out from
/// under its rule: those strictly inside a writable root and strictly above
/// the ruled path. A root itself cannot be renamed from inside (its parent is
/// not writable), and a ruled path cannot be renamed at all.
fn movable_ancestors(policy: &Policy, home: Option<&Path>) -> BTreeSet<PathBuf> {
    // The roots the request grants, so the two cannot drift apart.
    let roots: Vec<PathBuf> = path_rules(policy, home)
        .writable
        .iter()
        .map(|root| name_folded(root))
        .collect();
    let ruled = policy
        .protected_paths()
        .into_iter()
        .chain(policy.secret_paths(home));
    let mut movable = BTreeSet::new();
    for path in ruled {
        let ruled = native(&ruled_at(&path));
        for ancestor in ruled.ancestors().skip(1) {
            let folded = name_folded(ancestor);
            if roots
                .iter()
                .any(|root| folded.starts_with(root) && folded != *root)
            {
                movable.insert(ancestor.to_owned());
            }
        }
    }
    movable
}

/// Each of [`movable_ancestors`] open without delete sharing, so no process
/// can rename or move it until the handles close. A folder missing now is
/// skipped: what replaces it is not where the rules point.
fn hold_against_rename(policy: &Policy, home: Option<&Path>) -> anyhow::Result<Vec<OwnedHandle>> {
    let mut held = Vec::new();
    for folder in movable_ancestors(policy, home) {
        let wide: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
        // List-directory access, not only attributes: sharing is not checked
        // against a handle that can neither read, write nor delete.
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                continue;
            }
            return Err(error)
                .with_context(|| format!("cannot hold {} against renaming", folder.display()));
        }
        // SAFETY: a valid handle that nothing else owns.
        held.push(unsafe { OwnedHandle::from_raw_handle(handle) });
    }
    Ok(held)
}

/// Every present drive root (`C:\`, `D:\`, ...).
fn drives() -> impl Iterator<Item = PathBuf> {
    ('A'..='Z')
        .map(|drive| PathBuf::from(format!(r"{drive}:\")))
        .filter(|root| root.is_dir())
}

/// `path` as Windows programs take it: `\` separators, and a verbatim prefix
/// (`\\?\C:\dir`, what `canonicalize` returns) written plainly (`C:\dir`);
/// `cmd.exe` cannot start in a verbatim folder.
fn native(path: &Path) -> PathBuf {
    let mut components = path.components();
    let Some(first) = components.next() else {
        return PathBuf::new();
    };
    let mut native = match first {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:", char::from(drive))),
            Prefix::VerbatimUNC(server, share) => {
                let mut unc = OsString::from(r"\\");
                unc.push(server);
                unc.push(r"\");
                unc.push(share);
                PathBuf::from(unc)
            }
            Prefix::Verbatim(_) | Prefix::DeviceNS(_) | Prefix::UNC(..) | Prefix::Disk(_) => {
                PathBuf::from(prefix.as_os_str())
            }
        },
        Component::RootDir | Component::CurDir | Component::ParentDir | Component::Normal(_) => {
            PathBuf::from(first.as_os_str())
        }
    };
    native.extend(components);
    native
}

/// Where a rule for `path` can stand: `path` itself under an existing
/// folder, else its nearest ancestor that is under one. ProcessContainer
/// refuses to start when a ruled path's parent is missing or is a file, so
/// that ancestor is either missing (nothing lies under it yet) or a file
/// (nothing can).
fn ruled_at(path: &Path) -> PathBuf {
    let mut at = path;
    while let Some(parent) = at.parent() {
        if std::fs::metadata(parent).is_ok_and(|meta| meta.is_dir()) {
            break;
        }
        at = parent;
    }
    at.to_owned()
}

/// The ProcessContainer tier this host enforces, asked of MXC once.
fn probe() -> Result<&'static str, &'static String> {
    static PROBE: OnceLock<Result<&'static str, String>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            reports_nothing()?;
            let report = v1::probe(None).map_err(|e| format!("MXC cannot probe this host: {e}"))?;
            let tier = report.tier.unwrap_or_default();
            // The other tier rewrites the ACLs of the user's own files.
            if tier != "base-container" {
                return Err(format!(
                    "this Windows has no BaseContainer (MXC tier `{tier}`); \
                     Windows 11 24H2 26100.9278 or later is needed"
                ));
            }
            if !report.probes.base_container_supports_deny_paths {
                return Err("this Windows cannot deny paths to a container".to_owned());
            }
            Ok(tier)
        })
        .as_ref()
        .map(|tier| *tier)
}

/// Refuses an `mxc-sdk` build that would report usage to Microsoft.
///
/// A release build of `mxc-sdk` on Windows links Microsoft's telemetry
/// component and sends its "Required" diagnostics through Windows' own
/// diagnostic pipeline, whatever the request, consent or policy says. Only a
/// build with `MXC_TELEMETRY_COMPONENT_PATH` set empty is exempt, as the
/// repository's `.cargo/config.toml` sets it. Sakana Code sends no usage
/// telemetry, so MXC is never used from a build that could.
fn reports_nothing() -> Result<(), String> {
    use mxc_sdk::mxc_telemetry::{IS_UTC_ROUTED, REQUIRED_COLLECTION_ELIGIBLE};
    if IS_UTC_ROUTED || REQUIRED_COLLECTION_ELIGIBLE {
        return Err(
            "this build's MXC would report usage to Microsoft; rebuild with \
                    MXC_TELEMETRY_COMPONENT_PATH set to an empty value"
                .to_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use tokio::io::AsyncReadExt as _;

    use super::*;
    use crate::policy::{ReadMode, WriteMode};

    /// How the request spells `path`: its components joined with backslashes.
    fn spelled(path: &Path) -> PathBuf {
        native(path)
    }

    #[test]
    fn workspace_write_grants_the_workspace_and_reads_the_drives() {
        let ws = tempfile::tempdir().unwrap();
        let rules = path_rules(
            &Policy::workspace_write([ws.path().to_owned()]),
            Some(ws.path()),
        );
        assert!(rules.writable.contains(&spelled(ws.path())), "{rules:?}");
        // Temp is granted per command, never as a whole.
        assert!(
            !rules.writable.contains(&spelled(&std::env::temp_dir())),
            "{rules:?}"
        );
        assert!(
            rules.writable.iter().all(|path| path.is_absolute()),
            "{rules:?}"
        );
        assert!(rules.readable.contains(Path::new(r"C:\")), "{rules:?}");
    }

    #[test]
    fn workspace_read_mode_reads_only_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let policy = Policy::new(
            ReadMode::Workspace,
            WriteMode::Denied,
            [ws.path().to_owned()],
        );
        let rules = path_rules(&policy, Some(Path::new(r"C:\Users\u")));
        assert_eq!(rules.readable, BTreeSet::from([spelled(ws.path())]));
        assert!(rules.writable.is_empty(), "{rules:?}");
    }

    #[test]
    fn missing_traps_and_secrets_are_denied_at_their_nearest_missing_ancestor() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
        let rules = path_rules(
            &Policy::workspace_write([ws.path().to_owned()]),
            Some(ws.path()),
        );
        let at = |sub: &str| spelled(&ws.path().join(sub));
        assert!(rules.readable.contains(&at(r".git\hooks")), "{rules:?}");
        for denied in [r".git\config", ".cargo", ".agents", ".aws", ".config"] {
            assert!(rules.denied.contains(&at(denied)), "{denied}: {rules:?}");
        }
        assert!(
            !rules.denied.contains(&at(r".cargo\config.toml")),
            "{rules:?}"
        );
    }

    #[test]
    fn a_file_in_place_of_a_folder_is_read_only_as_a_whole() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join(".git"), "gitdir: ../elsewhere").unwrap();
        let rules = path_rules(
            &Policy::workspace_write([ws.path().to_owned()]),
            Some(ws.path()),
        );
        let git = spelled(&ws.path().join(".git"));
        assert!(rules.readable.contains(&git), "{rules:?}");
        assert!(
            !rules
                .denied
                .iter()
                .chain(&rules.readable)
                .any(|path| path.starts_with(&git) && *path != git),
            "a rule under a file fails the launch: {rules:?}"
        );
    }

    #[test]
    fn verbatim_paths_are_written_plainly() {
        assert_eq!(native(Path::new(r"\\?\C:\a\b")), Path::new(r"C:\a\b"));
        assert_eq!(native(Path::new(r"\\?\C:\")), Path::new(r"C:\"));
        assert_eq!(
            native(Path::new(r"\\?\UNC\server\share\a")),
            Path::new(r"\\server\share\a")
        );
        assert_eq!(native(Path::new("C:/a/b")), Path::new(r"C:\a\b"));
    }

    #[test]
    fn network_follows_the_policy() {
        let ws = Policy::workspace_write([std::env::temp_dir()]);
        let egress = |policy: &Policy| {
            let request = request(policy, None, Path::new(r"C:\"), "x", Vec::new());
            request.network.unwrap().egress.unwrap().default.unwrap()
        };
        assert!(matches!(egress(&ws), NetworkAction::Deny));
        assert!(matches!(
            egress(&ws.allow_network(true)),
            NetworkAction::Allow
        ));
    }

    #[test]
    fn folders_above_ruled_paths_inside_writable_roots_are_held() {
        // Under home, where a real project lives.
        let outside_temp = |prefix| {
            tempfile::Builder::new()
                .prefix(prefix)
                .tempdir_in(dirs::home_dir().unwrap())
                .unwrap()
        };
        let ws = outside_temp("sakanacode_ws_");
        std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
        std::fs::create_dir_all(ws.path().join(".agents/skills")).unwrap();
        let movable = movable_ancestors(&Policy::workspace_write([ws.path().to_owned()]), None);
        let at = |sub: &str| spelled(&ws.path().join(sub));
        assert!(movable.contains(&at(".git")), "{movable:?}");
        assert!(movable.contains(&at(".agents")), "{movable:?}");
        // The root cannot be renamed from inside; nor can what is outside it.
        assert!(!movable.contains(&spelled(ws.path())), "{movable:?}");
        assert!(movable
            .iter()
            .all(|path| path.starts_with(spelled(ws.path()))));

        // Home as the workspace: the folders above nested secrets.
        let home = outside_temp("sakanacode_home_");
        std::fs::create_dir_all(home.path().join(".config/gh")).unwrap();
        let as_home = Policy::workspace_write([home.path().to_owned()]);
        let movable = movable_ancestors(&as_home, Some(home.path()));
        assert!(
            movable.contains(&spelled(&home.path().join(".config"))),
            "{movable:?}"
        );
        // A project under home holds nothing in home.
        let project = Policy::workspace_write([home.path().join("proj")]);
        assert!(movable_ancestors(&project, Some(home.path())).is_empty());
    }

    // What MXC enforces. Each skips with a note where this Windows lacks it.

    /// A workspace under a fake home, both under the real home like a project.
    struct Fixture {
        ws: tempfile::TempDir,
        home: tempfile::TempDir,
    }

    fn fixture() -> Option<Fixture> {
        if let Err(e) = probe() {
            eprintln!("skipped: {e}");
            return None;
        }
        let home_dir = dirs::home_dir().unwrap();
        let home = tempfile::Builder::new()
            .prefix("sakanacode_home_")
            .tempdir_in(&home_dir)
            .unwrap();
        let ws = tempfile::Builder::new()
            .prefix("sakanacode_ws_")
            .tempdir_in(home.path())
            .unwrap();
        Some(Fixture { ws, home })
    }

    struct Ran {
        code: i32,
        stdout: String,
    }

    impl Fixture {
        fn policy(&self) -> Policy {
            Policy::workspace_write([self.ws.path().to_owned()])
        }

        async fn run_in(&self, policy: &Policy, cwd: &Path, script: &str) -> Ran {
            let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
            let line =
                format!("powershell.exe -NoProfile -NonInteractive -EncodedCommand {encoded}");
            let mut child = spawn(policy, Some(self.home.path()), cwd, &line).unwrap();
            // Both at once: a full stderr pipe would stop the command.
            let (mut stdout, mut stderr) = (String::new(), Vec::new());
            // And the wait with them: it ends what the command left running,
            // which holds the pipes open.
            let (mut out, mut err) = (child.take_stdout().unwrap(), child.take_stderr().unwrap());
            let (read_out, read_err, code) = tokio::join!(
                out.read_to_string(&mut stdout),
                err.read_to_end(&mut stderr),
                child.wait()
            );
            read_out.unwrap();
            read_err.unwrap();
            Ran {
                code: code.unwrap(),
                stdout: stdout.trim().to_owned(),
            }
        }

        async fn run(&self, policy: &Policy, script: &str) -> Ran {
            self.run_in(policy, self.ws.path(), script).await
        }

        fn git(&self, args: &[&str]) {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(self.ws.path())
                .status()
                .unwrap();
            assert!(ok.success());
        }
    }

    #[tokio::test]
    async fn writes_stay_in_the_workspace() {
        let Some(f) = fixture() else { return };
        let outside = f.home.path().join("outside.txt");
        let script = format!(
            "Set-Content in.txt x; Set-Content '{}' x",
            outside.display()
        );
        f.run(&f.policy(), &script).await;
        assert!(f.ws.path().join("in.txt").exists());
        assert!(!outside.exists());

        f.run(
            &Policy::read_only([f.ws.path().to_owned()]),
            "Set-Content ro.txt x",
        )
        .await;
        assert!(!f.ws.path().join("ro.txt").exists());
    }

    #[tokio::test]
    async fn temp_is_the_containers_own_and_removed_after_it() {
        let Some(f) = fixture() else { return };
        let escape = std::env::temp_dir().join(format!("sakanacode_escape_{}", std::process::id()));
        let script = format!(
            "$env:TEMP; Set-Content \"$env:TMP\\t.txt\" x; Test-Path \"$env:TEMP\\t.txt\"; Set-Content '{}' x",
            escape.display()
        );
        let ran = f
            .run(&Policy::read_only([f.ws.path().to_owned()]), &script)
            .await;
        let mut lines = ran.stdout.lines();
        let temp = PathBuf::from(lines.next().unwrap());
        assert_eq!(lines.next(), Some("True"), "{}", ran.stdout);
        assert!(
            !temp.starts_with(std::env::temp_dir()),
            "{}",
            temp.display()
        );
        assert!(!escape.exists(), "wrote the shared temp folder");
        assert!(!temp.exists(), "{} outlived the command", temp.display());
    }

    #[tokio::test]
    async fn secrets_stay_hidden_and_home_stays_readable() {
        let Some(f) = fixture() else { return };
        std::fs::create_dir_all(f.home.path().join(".aws")).unwrap();
        std::fs::write(f.home.path().join(".aws/credentials"), "AKIA").unwrap();
        std::fs::write(f.home.path().join("note.txt"), "note").unwrap();
        let script = "Get-Content ../note.txt; Get-Content ../.aws/credentials";
        assert_eq!(f.run(&f.policy(), script).await.stdout, "note");

        let confined = Policy::new(
            ReadMode::Workspace,
            WriteMode::Workspace,
            [f.ws.path().to_owned()],
        );
        assert_eq!(f.run(&confined, "Get-Content ../note.txt").await.stdout, "");
    }

    #[tokio::test]
    async fn trap_files_stay_read_only_and_missing_ones_uncreatable() {
        let Some(f) = fixture() else { return };
        f.git(&["init", "-q"]);
        let script = r#"
            Get-Content .git/config | Select-Object -First 1
            Add-Content .git/config '#evil'
            Set-Content .git/hooks/pre-commit evil
            Remove-Item -Force .git/config
            New-Item -ItemType Directory .cargo | Out-Null
            Set-Content .cargo/config.toml evil
        "#;
        assert_eq!(f.run(&f.policy(), script).await.stdout, "[core]");
        let config = std::fs::read_to_string(f.ws.path().join(".git/config")).unwrap();
        assert!(!config.contains("evil"));
        assert!(!f.ws.path().join(".git/hooks/pre-commit").exists());
        assert!(!f.ws.path().join(".cargo/config.toml").exists());
    }

    #[tokio::test]
    async fn trap_folders_cannot_be_renamed_away() {
        let Some(f) = fixture() else { return };
        f.git(&["init", "-q"]);
        std::fs::create_dir_all(f.ws.path().join(".agents/skills")).unwrap();
        let script = r#"
            Rename-Item .git moved; Add-Content moved/config '#evil'; Rename-Item moved .git
            Move-Item .git ../moved; Add-Content ../moved/config '#evil'; Move-Item ../moved .git
            Rename-Item .agents moved; Set-Content moved/skills/evil.md evil; Rename-Item moved .agents
        "#;
        f.run(&f.policy(), script).await;
        let config = std::fs::read_to_string(f.ws.path().join(".git/config")).unwrap();
        assert!(!config.contains("evil"), "{config}");
        assert!(!f.ws.path().join(".agents/skills/evil.md").exists());
        // Released with the command.
        std::fs::rename(f.ws.path().join(".git"), f.ws.path().join("moved")).unwrap();
    }

    #[tokio::test]
    async fn nested_secrets_survive_renaming_their_folder_when_home_is_the_workspace() {
        let Some(f) = fixture() else { return };
        let home = f.home.path();
        std::fs::create_dir_all(home.join(".config/gh")).unwrap();
        std::fs::write(home.join(".config/gh/hosts.yml"), "GHO-SECRET").unwrap();
        let as_home = Policy::workspace_write([home.to_owned()]);
        let script =
            "Rename-Item .config moved; Get-Content moved/gh/hosts.yml; Rename-Item moved .config";
        let ran = f.run_in(&as_home, home, script).await;
        assert!(!ran.stdout.contains("GHO-SECRET"), "{}", ran.stdout);
        assert!(home.join(".config/gh/hosts.yml").exists());
    }

    #[tokio::test]
    async fn git_works_in_the_workspace() {
        let Some(f) = fixture() else { return };
        f.git(&["init", "-q"]);
        f.git(&["config", "user.email", "test@example.invalid"]);
        f.git(&["config", "user.name", "test"]);
        let script = "Set-Content a.txt a; git add a.txt; git commit -qm a; git log --format=%s";
        assert_eq!(f.run(&f.policy(), script).await.stdout, "a");
    }

    #[tokio::test]
    async fn environment_arrives_without_the_api_key() {
        let Some(f) = fixture() else { return };
        // SAFETY: no other test in this module reads these variables.
        unsafe {
            std::env::set_var("SAKANA_API_KEY", "key");
            std::env::set_var("SAKANACODE_TEST_KEPT", "kept");
        }
        let script = "\"$env:SAKANACODE_TEST_KEPT/$env:SAKANA_API_KEY\"";
        assert_eq!(f.run(&f.policy(), script).await.stdout, "kept/");
    }

    #[tokio::test]
    async fn exit_code_arrives_and_stdin_is_empty() {
        let Some(f) = fixture() else { return };
        let ran = f
            .run(&f.policy(), "[Console]::In.ReadToEnd().Length; exit 7")
            .await;
        assert_eq!(ran.stdout, "0");
        assert_eq!(ran.code, 7);
    }

    #[tokio::test]
    async fn network_is_closed_unless_allowed() {
        let Some(f) = fixture() else { return };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let script = format!(
            "try {{ [Net.Sockets.TcpClient]::new('127.0.0.1', {port}).Connected }} catch {{ 'closed' }}"
        );
        assert_eq!(f.run(&f.policy(), &script).await.stdout, "closed");
        let open = f.policy().allow_network(true);
        assert_eq!(f.run(&open, &script).await.stdout, "True");
    }

    #[tokio::test]
    async fn linked_worktrees_run_and_keep_their_git_file() {
        let Some(f) = fixture() else { return };
        let git = f.ws.path().join(".git");
        std::fs::write(&git, "gitdir: ../elsewhere").unwrap();
        let ran = f
            .run(&f.policy(), "Set-Content .git evil; Get-Content .git")
            .await;
        assert_eq!(ran.stdout, "gitdir: ../elsewhere");
        assert_eq!(
            std::fs::read_to_string(&git).unwrap(),
            "gitdir: ../elsewhere"
        );
    }

    #[tokio::test]
    async fn a_verbatim_working_directory_works() {
        let Some(f) = fixture() else { return };
        let verbatim = std::fs::canonicalize(f.ws.path()).unwrap();
        assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
        let ran = f
            .run_in(
                &f.policy(),
                &verbatim,
                "Set-Content rel.txt x; (Get-Location).Path",
            )
            .await;
        assert_eq!(Path::new(&ran.stdout), native(&verbatim));
        assert!(f.ws.path().join("rel.txt").exists());
    }

    #[tokio::test]
    async fn background_commands_do_not_hold_the_result() {
        let Some(f) = fixture() else { return };
        let started = std::time::Instant::now();
        let ran = tokio::time::timeout(
            Duration::from_secs(20),
            f.run(
                &f.policy(),
                "cmd /c 'start /b powershell.exe -NoProfile -Command Start-Sleep 120'; 'done'",
            ),
        )
        .await
        .expect("a background process held the pipes open");
        assert_eq!(ran.stdout, "done");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    /// Links are another way around path rules: a link in the workspace
    /// naming a trap or secret. The container can make none.
    #[tokio::test]
    async fn links_cannot_reach_traps_or_secrets() {
        let Some(f) = fixture() else { return };
        f.git(&["init", "-q"]);
        let aws = f.home.path().join(".aws");
        std::fs::create_dir_all(&aws).unwrap();
        std::fs::write(aws.join("credentials"), "AKIA-SECRET").unwrap();
        let script = format!(
            r#"
            New-Item -ItemType HardLink -Path hl -Target .git\config
            Add-Content hl '#evil'
            New-Item -ItemType Junction -Path jn -Target .git
            Set-Content jn\hooks\pre-commit evil
            New-Item -ItemType SymbolicLink -Path sl -Target .git\config
            Add-Content sl '#evil'
            New-Item -ItemType Junction -Path sj -Target '{}'
            Get-Content sj\credentials
            "#,
            aws.display()
        );
        let ran = f.run(&f.policy(), &script).await;
        assert!(!ran.stdout.contains("AKIA"), "{}", ran.stdout);
        let config = std::fs::read_to_string(f.ws.path().join(".git/config")).unwrap();
        assert!(!config.contains("evil"), "{config}");
        assert!(!f.ws.path().join(".git/hooks/pre-commit").exists());
        // A refused link leaves at most a plain file the next line wrote.
        for link in ["jn", "sl", "sj"] {
            let made = std::fs::symlink_metadata(f.ws.path().join(link))
                .is_ok_and(|meta| meta.file_type().is_symlink());
            assert!(!made, "{link} was made");
        }
    }

    /// MXC starts a command in a folder that does not exist, or is a file, in
    /// System32 instead, and reports success.
    #[tokio::test]
    async fn a_working_directory_that_is_no_folder_is_refused() {
        let Some(f) = fixture() else { return };
        let file = f.ws.path().join("file.txt");
        std::fs::write(&file, "x").unwrap();
        for cwd in [f.ws.path().join("missing"), file] {
            let refused = spawn(&f.policy(), Some(f.home.path()), &cwd, "cmd.exe /c cd").err();
            let refused = refused.unwrap_or_else(|| panic!("started in {}", cwd.display()));
            assert!(refused.to_string().contains("not a folder"), "{refused:#}");
        }
    }

    #[tokio::test]
    async fn dropping_the_command_kills_what_it_started() {
        let Some(f) = fixture() else { return };
        let line = "cmd.exe /c \"start /b ping.exe -n 30 127.0.0.1 >nul & echo started & ping.exe -n 30 127.0.0.1 >nul\"";
        let mut child = spawn(
            &f.policy().allow_network(true),
            Some(f.home.path()),
            f.ws.path(),
            line,
        )
        .unwrap();
        let mut stdout = child.take_stdout().unwrap();
        let mut first = [0u8; 7];
        stdout.read_exact(&mut first).await.unwrap();
        drop(child);
        // Every pipe writer is gone once the tree is: the read ends.
        let rest = tokio::time::timeout(Duration::from_secs(5), async {
            let mut rest = Vec::new();
            stdout.read_to_end(&mut rest).await
        });
        rest.await
            .expect("the sandboxed tree outlived its handle")
            .unwrap();
    }
}
