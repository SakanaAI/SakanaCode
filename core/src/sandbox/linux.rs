//! Linux backend: the policy's path rules as Landlock filesystem rules plus a
//! seccomp network filter. Where the policy has trap files, or the host is
//! WSL, the mounts of `bwrap` go around both.
//!
//! Landlock cannot subtract from a grant, so it cannot keep
//! `Policy::protected_paths` (the trap files inside writable roots) read-only.
//! A mount can: `bwrap` binds each one read-only inside a private mount
//! namespace. Where the host's `bwrap` cannot do that, the command runs on
//! Landlock alone and can write the trap files: [`warning`] says so.
//!
//! On WSL a command starts Windows programs through the interop sockets
//! under `/run/WSL`, and a Windows program runs outside every rule of the
//! policy. Landlock does not govern connecting to a socket, so only a mount
//! over the folder takes them out of reach: every confined command runs under
//! `bwrap` there, and none runs where `bwrap` cannot.
//!
//! Landlock is installed by the process it confines, and bars that process
//! from mounting. So it comes after `bwrap`: `bwrap` starts this program again
//! inside the namespace ([`enter`]), which enforces the ruleset and becomes the
//! command. Both run before the sandbox holds, so they start with an empty
//! environment and the command's own is restored last. Without `bwrap`, the
//! child installs Landlock between `fork` and `exec`; everything that
//! allocates is built in the parent first, since a forked child of a
//! multi-threaded runtime must not.
//!
//! One gap against macOS stays: a folder holding a secret is granted child by
//! child, so a file a command creates directly in it is readable only from
//! the next command. This needs a writable root that holds a secret, such as
//! home as the workspace.

mod bwrap;
mod landlock;
mod seccomp;

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _, Seek as _};
use std::os::fd::{FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context as _;
use tokio::process::Command;

use super::Warning;
use crate::policy::Policy;

/// The first argument of this program started as the step inside `bwrap`;
/// the descriptors of the ruleset and of the command's environment follow,
/// then the command.
const INNER_STEP: &str = "--sandbox-inner-step";

/// Whether this program began with [`enter`], and so becomes the inner step
/// when started as it. Another program built on this crate (a test binary)
/// would run its own `main` there instead.
static ENTERS: AtomicBool = AtomicBool::new(false);

/// What confines a command on this host.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Backend {
    /// Landlock and seccomp, which hold every rule of the policy.
    Landlock,
    /// The mounts of `bwrap` around both, covering WSL's interop folder.
    Bwrap(Option<PathBuf>),
    /// Landlock and seccomp with writable trap files, and why not `bwrap`.
    Exposed(String),
    /// No command runs, and why.
    Refused(String),
}

/// Choose what confines a command under `policy` in this launch.
///
/// # Errors
///
/// The lookup of WSL's interop folder or the probe of `bwrap` failed.
fn backend(policy: &Policy) -> io::Result<Backend> {
    // An unrestricted policy runs unconfined, Windows programs included.
    let interop = if policy.is_unrestricted() {
        None
    } else {
        bwrap::interop_dir()?
    };
    if policy.protected_paths().is_empty() && interop.is_none() {
        return Ok(Backend::Landlock);
    }
    Ok(match bwrap::unusable_here()? {
        None => Backend::Bwrap(interop),
        // Landlock alone would leave the interop sockets in reach.
        Some(why) if interop.is_some() => Backend::Refused(format!(
            "{why}, and on WSL only its mounts keep Windows programs out of reach"
        )),
        Some(why) => Backend::Exposed(why),
    })
}

/// What `policy` asks for and this host's sandbox does not give.
///
/// No shell at all without Landlock, or on WSL without `bwrap`; elsewhere,
/// writable trap files without `bwrap`.
pub fn warning(policy: &Policy) -> Option<Warning> {
    if policy.is_unrestricted() {
        return None;
    }
    if let Err(e) = landlock::check() {
        return Some(Warning::NoShell(format!("{e:#}")));
    }
    match backend(policy) {
        Ok(Backend::Landlock | Backend::Bwrap(_)) => None,
        Ok(Backend::Exposed(why)) => Some(Warning::Weak(why)),
        Ok(Backend::Refused(why)) => Some(Warning::NoShell(why)),
        Err(e) => Some(Warning::NoShell(format!("cannot check the sandbox: {e}"))),
    }
}

/// The backend confining `policy` on this kernel, or why it cannot.
pub fn name(policy: &Policy) -> anyhow::Result<String> {
    let release = landlock::check()?;
    Ok(match backend(policy).context("cannot check the sandbox")? {
        Backend::Landlock => format!("Landlock + seccomp (kernel {release})"),
        Backend::Bwrap(_) => format!("bubblewrap + Landlock + seccomp (kernel {release})"),
        Backend::Exposed(why) => format!(
            "Landlock + seccomp (kernel {release}); {}",
            Warning::Weak(why)
        ),
        Backend::Refused(why) => anyhow::bail!(why),
    })
}

/// `program` confined to `policy`, started in `cwd`.
pub fn confine(
    policy: &Policy,
    home: Option<&Path>,
    cwd: &Path,
    program: &str,
) -> anyhow::Result<Command> {
    let ruleset = landlock::ruleset(policy, home)?;
    match backend(policy).context("refusing to run: cannot check the sandbox")? {
        Backend::Landlock | Backend::Exposed(_) => landlocked(policy, ruleset, program),
        Backend::Bwrap(interop) => {
            // No descriptor: this kernel has no Landlock, and nothing would
            // be enforced.
            let ruleset =
                Option::<OwnedFd>::from(ruleset).context("no Landlock ruleset was made")?;
            bwrap::confine(policy, cwd, interop.as_deref(), ruleset, program)
                .context("refusing to run: cannot build the sandbox")
        }
        Backend::Refused(why) => {
            anyhow::bail!("refusing to run unsandboxed: {why} (use Full Access to run unconfined)")
        }
    }
}

/// `program` under `ruleset`, applied by the child right before `exec`.
fn landlocked(
    policy: &Policy,
    ruleset: ::landlock::RulesetCreated,
    program: &str,
) -> anyhow::Result<Command> {
    let mut ruleset = Some(ruleset);
    let network = (!policy.allows_network())
        .then(seccomp::network_filter)
        .transpose()?;

    let mut cmd = Command::new(program);
    // SAFETY: the closure only makes syscalls on what the parent built above:
    // no allocation and no locks, as required between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            // Landlock first: `restrict_self` also sets no_new_privs, which
            // seccomp requires.
            if let Some(ruleset) = ruleset.take() {
                landlock::restrict_self(ruleset)?;
            }
            if let Some(filter) = &network {
                // Keep the errno: a wrapped error reaches the parent as EINVAL.
                ::seccompiler::apply_filter(filter).map_err(|e| {
                    let errno = std::error::Error::source(&e)
                        .and_then(|source| source.downcast_ref::<io::Error>())
                        .and_then(io::Error::raw_os_error);
                    errno.map_or_else(|| io::Error::other(e), io::Error::from_raw_os_error)
                })?;
            }
            Ok(())
        });
    }
    Ok(cmd)
}

/// Become the command when `args` are those of the step inside `bwrap`;
/// `Ok` at once for any other run of this program. `Err`: this run was that
/// step and enforced nothing, so the host must exit.
pub fn enter<I: Iterator<Item = OsString>>(mut args: I) -> io::Result<()> {
    if args.nth(1).as_deref() != Some(OsStr::new(INNER_STEP)) {
        ENTERS.store(true, Ordering::Relaxed);
        return Ok(());
    }
    let descriptor = |arg: Option<OsString>| -> Option<RawFd> { arg?.to_str()?.parse().ok() };
    let (ruleset, environment) = (descriptor(args.next()), descriptor(args.next()));
    let (Some(ruleset), Some(environment), Some(program)) = (ruleset, environment, args.next())
    else {
        return Err(io::Error::other(
            "the sandbox's inner step takes a ruleset, an environment and a command",
        ));
    };
    // SAFETY: both calls only read their arguments. The kernel refuses an
    // unprivileged caller that has not set no_new_privs.
    let refused = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0) != 0
    };
    if refused {
        return Err(io::Error::last_os_error());
    }
    let mut inherited = Vec::new();
    // SAFETY: the launcher opened this descriptor for this step alone.
    let mut file = unsafe { File::from_raw_fd(environment) };
    // From the start: the launcher's writes moved the shared position.
    file.rewind()?;
    file.read_to_end(&mut inherited)?;
    drop(file);
    // The command starts with the standard descriptors only: not the ruleset,
    // and not this program's own image.
    // SAFETY: nothing here uses a descriptor above 2 again.
    if unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // `NAME=value` entries; a name may start with `=`, as std reads them.
    let variables = inherited.split(|byte| *byte == 0).filter_map(|entry| {
        let cut = 1 + entry.iter().skip(1).position(|byte| *byte == b'=')?;
        let (name, value) = (&entry[..cut], &entry[cut + 1..]);
        Some((OsStr::from_bytes(name), OsStr::from_bytes(value)))
    });
    // Under what a caller set on the launcher, which reached this step.
    let unset = variables.filter(|(name, _)| std::env::var_os(name).is_none());
    Err(std::process::Command::new(program)
        .args(args)
        .envs(unset)
        .exec())
}
