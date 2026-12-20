//! Bubblewrap: the policy's write rules as the mounts of a private mount
//! namespace, built by the system's `bwrap`. What a command reads is
//! Landlock's to decide, enforced inside the namespace by this program's
//! inner step.
//!
//! Every source is opened here and bound by descriptor, so what was checked
//! is what gets mounted, whatever a command left running puts at the name
//! meanwhile. Only `/` and `/dev` are bound by path.
//!
//! A mount covers what is at a name when the command starts, not the name.
//! Trap files sit inside a live writable folder, so:
//! - A missing one (`.git/commondir`) can still be created.
//! - One the host replaces while a command runs (Git renames a new file over
//!   `.git/config`) loses its cover, and that command can write it.
//! - A linked one is read-only at its target while the link itself can be
//!   replaced.
//!
//! A deny beats a grant wherever the paths lead: a trap or pin is mounted only
//! inside a writable root, and nothing writable is mounted inside a trap.

use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{self, PipeReader, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::process::Command;

use super::{seccomp, ENTERS, INNER_STEP};
use crate::constants::sandbox::{DEFAULT_BWRAP_PATH, WSL_INTEROP_DIR, WSL_INTEROP_ENVS};
use crate::policy::Policy;
use crate::providers;

/// Probe whether bwrap works; return the reason if it is unusable here.
///
/// # Returns
///
/// - Ok(None): if it works.
/// - Ok(Some(msg)): if not, return the error message explaining why.
/// - Err(e): the probe did not run successfully.
pub(super) fn unusable_here() -> io::Result<Option<String>> {
    static WORKS: AtomicBool = AtomicBool::new(false);
    if !WORKS.load(Ordering::Relaxed) {
        match probe() {
            Ok(None) => WORKS.store(true, Ordering::Relaxed),
            // Unless a probe beside this one found it working meanwhile.
            other if !WORKS.load(Ordering::Relaxed) => {
                return Ok(other?.map(|why| format!("{DEFAULT_BWRAP_PATH} {why}")));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Implementation of the probe used in the above `unusable_here`
///
/// What the host answers: `--version`, `--help`, then a trial launch, since a
/// container or an AppArmor profile can refuse the user namespace.
fn probe() -> io::Result<Option<String>> {
    // A test of the host without `bwrap`, on a host that has it.
    #[cfg(test)]
    if std::env::var_os("SAKANACODE_TEST_NO_BWRAP").is_some() {
        return Ok(Some("is not installed (install bubblewrap)".into()));
    }

    let run = |args: &[&str]| {
        let mut system = std::process::Command::new(DEFAULT_BWRAP_PATH);
        system.args(args).env_clear().output()
    };
    let says = |option: &str| {
        let said = run(&[option])?;
        if !said.status.success() {
            let failed = format!("{DEFAULT_BWRAP_PATH} {option}: {}", said.status);
            return Err(io::Error::other(failed));
        }
        Ok([said.stdout, said.stderr].concat())
    };

    let version = match says("--version") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Some("is not installed (install bubblewrap)".into()));
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(Some(format!("does not run: {e}")));
        }
        said => said?,
    };

    if let Some(why) = unusable(&version, &says("--help")?) {
        return Ok(Some(why));
    }
    let namespace = ["--unshare-user", "--cap-drop", "ALL", "--ro-bind", "/", "/"];
    let trial = run(&[&namespace[..], &[DEFAULT_BWRAP_PATH, "--version"]].concat())?;
    if trial.status.success() {
        return Ok(None);
    }
    let said = String::from_utf8_lossy(&trial.stderr);

    // Switched off by the administrator: `bwrap` reports it like a full table.
    let limit = std::fs::read_to_string("/proc/sys/user/max_user_namespaces");
    if refused(&said) || limit.is_ok_and(|limit| limit.trim() == "0") {
        // Up to the first comma: `bwrap` adds a hint there.
        let said = said.split([',', '\n']).next().unwrap_or_default();
        return Ok(Some(format!("cannot run here ({said})")));
    }
    let failed = format!(
        "{DEFAULT_BWRAP_PATH} in a namespace: {} ({})",
        trial.status,
        said.trim()
    );
    Err(io::Error::other(failed))
}

/// Whether `said`, the last words of a failed trial, are the host refusing
/// `bwrap` a user namespace: a sysctl, a container's seccomp filter, an
/// AppArmor profile, a kernel without them. Any other failure may pass.
/// The texts are those of 0.5.0 to 0.13.1.
fn refused(said: &str) -> bool {
    let refusals = [
        "No permissions to creat",
        "Operation not permitted",
        "Permission denied",
        "does not support user namespaces",
    ];
    refusals.iter().any(|refusal| said.contains(refusal))
}

/// Why a `bwrap` whose `--version` and `--help` gave these cannot build the
/// mounts, where it cannot:
/// - older than 0.5.0: it opens a destination that is not a regular file, and
///   waits forever on a FIFO the agent put at a trap's name.
/// - no `--bind-fd` or `--ro-bind-fd`: upstream has them from 0.10.0, and
///   distributions added them to older versions.
fn unusable(version: &[u8], help: &[u8]) -> Option<String> {
    let version = String::from_utf8_lossy(version);
    let version = version.trim().strip_prefix("bubblewrap ").unwrap_or("");
    let mut numbers = version.split('.').map(|number| number.parse::<u32>().ok());
    let Some(numbers) = numbers.next().flatten().zip(numbers.next().flatten()) else {
        return Some("is not bubblewrap".into());
    };
    if numbers < (0, 5) {
        return Some(format!(
            "is {version}, older than 0.5.0 (update bubblewrap)"
        ));
    }
    let help = String::from_utf8_lossy(help);
    let binds = help.contains("--bind-fd") && help.contains("--ro-bind-fd");
    (!binds).then(|| format!("{version} has no --bind-fd (update bubblewrap)"))
}

/// `program` under `bwrap`: writes confined to `policy` by mounts, reads by
/// `ruleset`, which this program enforces as the step inside before it
/// becomes `program`.
///
/// Each launcher option closes a default that would undo the mounts:
/// - `--unshare-user`: a setuid `bwrap` makes no user namespace unless told
///   to, and without one the command reaches the host's files through
///   `/proc/<pid>/root`. Host processes stay visible and signalable.
/// - `--cap-drop ALL`: started by root, the command would keep root's
///   capabilities and could unmount what confines it.
/// - `--die-with-parent`: `bwrap` stays as the command's parent, so killing
///   it on a timeout would otherwise leave the command running.
/// - `--chdir`: `bwrap` would start in home.
pub fn confine(
    policy: &Policy,
    cwd: &Path,
    interop: Option<&Path>,
    ruleset: OwnedFd,
    program: &str,
) -> io::Result<Command> {
    if !ENTERS.load(Ordering::Relaxed) {
        let why = "this program does not run the sandbox's inner step";
        return Err(io::Error::other(why));
    }
    let mut launch = std::process::Command::new(DEFAULT_BWRAP_PATH);
    // `bwrap` and the step run before the sandbox holds, and the dynamic
    // loader obeys the environment (`LD_PRELOAD`, `LD_LIBRARY_PATH`), which
    // can name a folder the agent writes. They get none of it: the step
    // restores it for the command.
    launch.env_clear();
    launch.args(["--unshare-user", "--cap-drop", "ALL", "--die-with-parent"]);
    launch.arg("--chdir").arg(cwd);

    let (mounts, mut held) = mounts(policy, interop)?;
    launch.args(mounts);

    if !policy.allows_network() {
        let filter = seccomp::network_filter().map_err(|err| io::Error::other(err.to_string()))?;
        let filter = piped(&filter)?;
        launch.arg("--seccomp").arg(filter.as_raw_fd().to_string());
        held.push(filter.into());
    }
    // The image this process runs, not the path it came from: the file there
    // can be replaced (an update, or the agent when a writable root holds
    // it), and the step runs before Landlock confines anything.
    let image = File::open("/proc/self/exe")?;
    let environment = inherited(std::env::vars_os())?;
    launch
        .arg(format!("/proc/self/fd/{}", image.as_raw_fd()))
        .arg(INNER_STEP)
        .arg(ruleset.as_raw_fd().to_string())
        .arg(environment.as_raw_fd().to_string())
        .arg(program);
    held.extend([image.into(), ruleset, environment.into()]);
    // SAFETY: async-signal-safe syscalls on descriptors the closure owns.
    unsafe {
        launch.pre_exec(move || {
            // Clear close-on-exec so `bwrap` inherits them. It closes each it
            // mounts, and the inner step closes the rest: one left open in
            // the command would be a way out.
            for fd in &held {
                if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(Command::from(launch))
}

/// Serialize environment variables for the inner process.
///
/// `variables` as the inner step reads them: `NAME=value` entries, each ended
/// by a NUL, without the API keys `sandbox::command` withholds and without
/// WSL's interop variables. In a file that exists in memory only: on the
/// command line any user could read them.
fn inherited<I: Iterator<Item = (OsString, OsString)>>(variables: I) -> io::Result<File> {
    // SAFETY: the name is a C string, and nothing else owns the descriptor.
    let fd = unsafe { libc::memfd_create(c"environment".as_ptr(), libc::MFD_CLOEXEC) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let api_keys = providers::api_key_envs();
    let mut entries = Vec::new();
    for (name, value) in variables {
        let withheld = api_keys.iter().any(|key| name == key.as_str())
            || WSL_INTEROP_ENVS.iter().any(|key| name == *key);
        if !withheld {
            entries.extend([name.as_bytes(), b"=", value.as_bytes(), &[0]].concat());
        }
    }
    file.write_all(&entries)?;
    Ok(file)
}

/// The folder of WSL's interop sockets, or `None` on a host without one.
///
/// # Errors
///
/// The folder could not be looked up, which is no answer.
pub(super) fn interop_dir() -> io::Result<Option<PathBuf>> {
    // Tests name the folder here, or nothing for a host that is not WSL.
    #[cfg(test)]
    if let Some(dir) = std::env::var_os("SAKANACODE_TEST_WSL_INTEROP") {
        return Ok((!dir.is_empty()).then(|| PathBuf::from(dir)));
    }
    let dir = Path::new(WSL_INTEROP_DIR);
    // Not `is_dir`: it reads a failed lookup as a host that is not WSL.
    match std::fs::metadata(dir) {
        Ok(found) => Ok(found.is_dir().then(|| dir.to_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", dir.display()))),
    }
}

/// One mount: `args` act on `at`. Mounts are emitted by `at`, parent first,
/// then by `layer`, since a later mount covers an earlier one.
struct Mount {
    at: PathBuf,
    layer: Layer,
    args: Vec<OsString>,
    /// The descriptor `args` name.
    source: Option<OwnedFd>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    /// The read-only root.
    Base,
    /// A root the policy opens, live.
    Root,
    /// A directory bound onto itself: a mount point cannot be renamed or
    /// removed, which keeps the trap files beneath it where `Trap` names them.
    Pin,
    Trap,
}

impl Mount {
    fn new(layer: Layer, option: &str, at: &Path) -> Self {
        Self {
            at: at.to_owned(),
            layer,
            args: vec![option.into(), at.into()],
            source: None,
        }
    }

    /// The path `at` bound onto itself.
    fn bind(layer: Layer, option: &str, at: &Path) -> Self {
        let mut mount = Self::new(layer, option, at);
        mount.args.push(at.into());
        mount
    }

    /// `source`, opened at `at`, bound there.
    fn held(layer: Layer, option: &str, source: File, at: &Path) -> Self {
        let mut mount = Self::new(layer, option, at);
        mount.args.insert(1, source.as_raw_fd().to_string().into());
        mount.source = Some(source.into());
        mount
    }
}

/// The mount arguments enforcing `policy`'s write rules, and the descriptors
/// they name. An open that fails stops the command: a trap file under a
/// folder the agent made unsearchable must not go unmounted.
///
/// `interop`, WSL's folder of interop sockets, is covered by an empty folder.
pub(super) fn mounts(
    policy: &Policy,
    interop: Option<&Path>,
) -> io::Result<(Vec<OsString>, Vec<OwnedFd>)> {
    let everywhere = [PathBuf::from("/")];
    let writable = policy.writable_paths();
    let writable = held(writable.as_deref().unwrap_or(&everywhere))?;
    let roots: Vec<PathBuf> = writable.iter().map(|(_, at)| at.clone()).collect();
    let inside = |at: &Path| roots.iter().any(|root| at.starts_with(root));

    let mut mounts = Vec::new();
    if !roots.contains(&everywhere[0]) {
        mounts.push(Mount::bind(Layer::Base, "--ro-bind", &everywhere[0]));
    }
    for (root, at) in writable {
        // Device nodes work only under `--dev-bind`, which takes a path. At
        // `/dev` and above it that is safe: no command can swap those.
        mounts.push(if Path::new("/dev").starts_with(&at) {
            Mount::bind(Layer::Root, "--dev-bind", &at)
        } else {
            Mount::held(Layer::Root, "--bind-fd", root, &at)
        });
    }
    for (pin, at) in held(&policy.unlink_denied_paths())? {
        // This bind is writable, so only inside a root that already is: a pin
        // linked elsewhere (`.cargo -> ~`) must not open its target. A root
        // is a mount point already.
        if inside(&at) && !roots.contains(&at) {
            mounts.push(Mount::held(Layer::Pin, "--bind-fd", pin, &at));
        }
    }
    let traps = held(&policy.protected_paths())?;
    // Nothing writable stays inside a trap, wherever the trap leads: a root
    // there (`.sakana/sub`, or the workspace itself under `.sakana -> ..`)
    // would be writable through it.
    mounts.retain(|mount| {
        !matches!(mount.layer, Layer::Root | Layer::Pin)
            || !traps.iter().any(|(_, trap)| mount.at.starts_with(trap))
    });
    for (trap, at) in traps {
        // A trap linked out of the writable roots is read-only there already.
        if inside(&at) {
            mounts.push(Mount::held(Layer::Trap, "--ro-bind-fd", trap, &at));
        }
    }

    // The same result whatever order the policy lists its roots in.
    mounts.sort_by(|a, b| (&a.at, a.layer).cmp(&(&b.at, b.layer)));
    mounts.dedup_by(|a, b| a.at == b.at && a.layer == b.layer);
    let mut args: Vec<OsString> = Vec::new();
    let mut sources = Vec::new();
    for mount in mounts {
        args.extend(mount.args);
        sources.extend(mount.source);
    }
    // Last, so no root at or above it (`/` under full access) brings the
    // sockets back.
    if let Some(interop) = interop {
        args.extend(["--tmpfs".into(), interop.into()]);
    }
    Ok((args, sources))
}

/// Each of `paths` with something at it, opened, and where that is.
fn held(paths: &[PathBuf]) -> io::Result<Vec<(File, PathBuf)>> {
    let mut held = Vec::new();
    for path in paths {
        held.extend(opened(path)?);
    }
    Ok(held)
}

/// `path` opened as a mount source, and where that is as it resolves now. No
/// access to its contents, and no waiting on a pipe. `None`: nothing to mount
/// there, which covers a name under a file (`.git` in a linked worktree) and
/// a link in a loop.
fn opened(path: &Path) -> io::Result<Option<(File, PathBuf)>> {
    let spelled = CString::new(path.as_os_str().as_bytes())?;
    // Not `OpenOptions`: on musl it drops `O_PATH` from the custom flags, and
    // the plain open left would block on a FIFO the agent put at this name.
    // SAFETY: `spelled` is a C string, and nothing else owns the descriptor.
    let fd = unsafe { libc::open(spelled.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd == -1 {
        let err = io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => Ok(None),
            _ => Err(io::Error::new(
                err.kind(),
                format!("{}: {err}", path.display()),
            )),
        };
    }
    // SAFETY: as above.
    let source = unsafe { File::from_raw_fd(fd) };
    let at = std::fs::read_link(format!("/proc/self/fd/{fd}"))?;
    Ok(Some((source, at)))
}

/// `filter` as `--seccomp` reads it: the raw instructions, on a pipe. The
/// program is far smaller than a pipe buffer, so the write cannot block.
fn piped(filter: &[seccompiler::sock_filter]) -> io::Result<PipeReader> {
    let (reader, mut writer) = io::pipe()?;
    for instruction in filter {
        writer.write_all(&instruction.code.to_ne_bytes())?;
        writer.write_all(&[instruction.jt, instruction.jf])?;
        writer.write_all(&instruction.k.to_ne_bytes())?;
    }
    Ok(reader)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io::{Read as _, Seek as _};
    use std::os::unix::fs::symlink;

    use super::*;

    /// A workspace with one existing trap file, beside a folder outside it.
    fn tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = crate::sandbox::tests::workspace();
        let root = dir.path().canonicalize().unwrap();
        let (ws, outside) = (root.join("ws"), root.join("outside"));
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        (dir, ws, outside)
    }

    /// The arguments as one line, each descriptor number as `FD`. Whatever
    /// the layout, nothing writable lies inside what a trap name leads to.
    fn line(policy: &Policy) -> String {
        let (args, _sources) = mounts(policy, None).unwrap();
        let mut words: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let traps = policy.protected_paths();
        let traps: Vec<PathBuf> = traps.iter().flat_map(|trap| trap.canonicalize()).collect();
        for bind in words.windows(3) {
            if ["--dev-bind", "--bind-fd"].contains(&&*bind[0]) {
                let above = traps
                    .iter()
                    .find(|trap| Path::new(&bind[2]).starts_with(trap));
                assert_eq!(above, None, "{}: {words:?}", bind[2]);
            }
        }
        for at in 1..words.len() {
            if words[at - 1].ends_with("bind-fd") {
                words[at] = "FD".to_owned();
            }
        }
        words.join(" ")
    }

    #[test]
    fn workspace_write_carves_traps_out_of_the_writable_workspace() {
        let (_dir, ws, _outside) = tree();
        let line = line(&Policy::workspace_write([ws.clone()]));
        let ws = ws.display();

        assert!(line.starts_with("--ro-bind / / "), "{line}");
        let at = |arg: String| line.find(&arg).unwrap_or_else(|| panic!("{arg}: {line}"));
        let writable = at(format!("--bind-fd FD {ws} "));
        let pinned = at(format!("--bind-fd FD {ws}/.git "));
        let trap = at(format!("--ro-bind-fd FD {ws}/.git/hooks"));
        assert!(writable < pinned && pinned < trap, "{line}");
        // A trap file that does not exist has nothing to mount on.
        assert!(!line.contains(".git/config"), "{line}");
    }

    /// A workspace entry linked out of the workspace is not bound writable
    /// at its target.
    #[test]
    fn a_pin_linked_out_of_the_writable_roots_is_dropped() {
        let (_dir, ws, outside) = tree();
        symlink(&outside, ws.join(".cargo")).unwrap();
        let line = line(&Policy::workspace_write([ws.clone()]));

        assert!(
            line.contains(&format!("--bind-fd FD {}/.git ", ws.display())),
            "{line}"
        );
        assert!(!line.contains(&*outside.to_string_lossy()), "{line}");
    }

    /// A trap name is the agent's to create, as a link to anywhere.
    #[test]
    fn a_trap_linked_out_of_the_writable_roots_is_dropped() {
        let (_dir, ws, outside) = tree();
        symlink(&outside, ws.join(".sakana")).unwrap();
        let line = line(&Policy::workspace_write([ws]));
        assert!(!line.contains(&*outside.to_string_lossy()), "{line}");
    }

    /// Whether the trap is a folder or a link to one above the root.
    #[test]
    fn a_root_inside_a_trap_is_not_bound_writable() {
        let (dir, ws, outside) = tree();
        let sub = ws.join(".sakana/sub");
        std::fs::create_dir_all(sub.join(".cargo")).unwrap();
        let line = line(&Policy::workspace_write([ws.clone(), sub.clone()]));
        let (ws, sub) = (ws.display(), sub.display());
        assert!(line.contains(&format!("--ro-bind-fd FD {ws}/.sakana ")));
        assert!(!line.contains(&format!("FD {sub}")), "{line}");

        let above = dir.path().canonicalize().unwrap();
        symlink(&above, outside.join(".sakana")).unwrap();
        let line = self::line(&Policy::workspace_write([outside]));
        assert!(!line.contains(&format!("--bind-fd FD {}", above.display())));
    }

    /// The agent can make `.git` unsearchable: the command must not start
    /// without the traps inside.
    #[test]
    fn a_trap_that_cannot_be_opened_stops_the_command() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, ws, _outside) = tree();
        let closed = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(ws.join(".git"), closed).unwrap();
        let planned = mounts(&Policy::workspace_write([ws.clone()]), None);
        let open = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(ws.join(".git"), open).unwrap();
        // Root opens the folder all the same, and plans the trap.
        if let Ok((args, _sources)) = planned {
            assert!(args.contains(&ws.join(".git/hooks").into()));
        }
    }

    /// The CLI lists the current folder before the repository around it.
    #[test]
    fn roots_in_either_order_give_the_same_mounts() {
        let (_dir, ws, _outside) = tree();
        let sub = ws.join("sub");
        std::fs::create_dir_all(sub.join(".cargo")).unwrap();
        std::fs::write(sub.join(".cargo/config.toml"), "").unwrap();
        let inner_first = line(&Policy::workspace_write([sub.clone(), ws.clone()]));
        let outer_first = line(&Policy::workspace_write([ws.clone(), sub.clone()]));

        assert_eq!(inner_first, outer_first);
        let at = |arg: String| inner_first.find(&arg).unwrap();
        let outer = at(format!("--bind-fd FD {} ", ws.display()));
        let inner = at(format!("--bind-fd FD {}/.cargo ", sub.display()));
        assert!(outer < inner, "{inner_first}");
    }

    #[test]
    fn read_only_binds_no_workspace_writable() {
        let (_dir, ws, _outside) = tree();
        let line = line(&Policy::read_only([ws.clone()]));

        assert!(line.starts_with("--ro-bind / / "), "{line}");
        assert!(line.contains("--dev-bind /dev /dev"), "{line}");
        assert!(!line.contains(&format!("FD {} ", ws.display())), "{line}");
        assert_eq!(line.matches("--bind-fd").count(), 1, "{line}");
    }

    #[test]
    fn a_refused_namespace_is_told_from_a_failure_that_may_pass() {
        for said in [
            // 0.5.0, Ubuntu's 0.9.0, 0.13.1; then Ubuntu's AppArmor.
            "bwrap: No permissions to creating new namespace, likely because",
            "bwrap: No permissions to create new namespace, likely because",
            "bwrap: No permissions to create a new namespace, likely because",
            "bwrap: setting up uid map: Permission denied",
            "bwrap: Creating new namespace failed: Operation not permitted",
            "bwrap: Creating new namespace failed, likely because the kernel does not support user namespaces.",
        ] {
            assert!(refused(said), "{said}");
        }
        for said in [
            "",
            "bwrap: Creating new namespace failed: Resource temporarily unavailable",
            "bwrap: Creating new namespace failed: Cannot allocate memory",
            "bwrap: Creating new namespace failed: nesting depth or /proc/sys/user/max_*_namespaces exceeded (ENOSPC)",
        ] {
            assert!(!refused(said), "{said}");
        }
    }

    #[test]
    fn system_bwrap_needs_0_5_0_and_both_descriptor_binds() {
        let help = "  --bind-fd FD DEST\n  --ro-bind-fd FD DEST\n";
        let why = |version: &str, help: &str| unusable(version.as_bytes(), help.as_bytes());
        for version in [
            "bubblewrap 0.5.0\n",
            "bubblewrap 0.13.1\n",
            "bubblewrap 1.0.0\n",
        ] {
            assert_eq!(why(version, help), None, "{version}");
        }
        let old = "is 0.4.1, older than 0.5.0 (update bubblewrap)";
        assert_eq!(why("bubblewrap 0.4.1\n", help).as_deref(), Some(old));
        for version in ["bubblewrap\n", "", "usage: bwrap"] {
            assert_eq!(why(version, help).as_deref(), Some("is not bubblewrap"));
        }
        // Upstream 0.5.0 to 0.9.0, where no distribution added the options.
        for help in [
            "",
            "  --bind SRC DEST\n",
            "  --ro-bind-fd FD DEST\n",
            "  --bind-fd FD DEST\n",
        ] {
            let lacks = "0.9.0 has no --bind-fd (update bubblewrap)";
            assert_eq!(
                why("bubblewrap 0.9.0\n", help).as_deref(),
                Some(lacks),
                "{help}"
            );
        }
    }

    /// Whatever the policy mounts, and a root can be the folder itself.
    #[test]
    fn the_wsl_interop_folder_is_covered_last_under_every_policy() {
        let (_dir, ws, interop) = tree();
        let nothing = Policy::full_access().allow_network(false);
        for policy in [
            Policy::read_only([ws.clone()]),
            Policy::workspace_write([ws.clone()]),
            Policy::workspace_write([ws, interop.clone()]),
            nothing,
        ] {
            let (args, _sources) = mounts(&policy, Some(&interop)).unwrap();
            let last = &args[args.len() - 2..];
            assert_eq!(last, [OsStr::new("--tmpfs"), interop.as_os_str()]);
            let (without, _sources) = mounts(&policy, None).unwrap();
            assert_eq!(without.len(), args.len() - 2);
            assert!(!without.contains(&"--tmpfs".into()), "{without:?}");
        }
    }

    #[test]
    fn wsl_interop_variables_are_not_inherited() {
        let variables = [
            (
                OsString::from("WSL_INTEROP"),
                OsString::from("/run/WSL/socket"),
            ),
            (OsString::from("WSLENV"), OsString::from("FOO/p")),
            (OsString::from("KEEP"), OsString::from("value")),
        ];
        let mut environment = inherited(variables.into_iter()).unwrap();
        environment.rewind().unwrap();
        let mut entries = Vec::new();
        environment.read_to_end(&mut entries).unwrap();

        assert_eq!(entries, b"KEEP=value\0");
    }
}
