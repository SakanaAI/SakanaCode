//! Linux backend: the policy's path rules as Landlock filesystem rules plus a
//! seccomp network filter. Where the policy has trap files, the mounts of
//! `bwrap` go around both.
//!
//! Landlock cannot subtract from a grant, so it cannot keep
//! `Policy::protected_paths` (the trap files inside writable roots) read-only.
//! A mount can: `bwrap` binds each one read-only inside a private mount
//! namespace. Where the host's `bwrap` cannot do that, the command runs on
//! Landlock alone and can write the trap files: [`warning`] says so.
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
use std::path::Path;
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

/// Why the trap files of `policy` go without the mounts of `bwrap` in this
/// launch, where it has some and they do.
fn exposed(policy: &Policy) -> io::Result<Option<String>> {
    if policy.protected_paths().is_empty() {
        return Ok(None);
    }
    bwrap::unusable_here()
}

/// What `policy` asks for and this host's sandbox does not give: no shell at
/// all without Landlock, and writable trap files without `bwrap`.
pub fn warning(policy: &Policy) -> Option<Warning> {
    if policy.is_unrestricted() {
        return None;
    }
    if let Err(e) = landlock::check() {
        return Some(Warning::NoShell(format!("{e:#}")));
    }
    match exposed(policy) {
        Ok(why) => why.map(Warning::Weak),
        Err(e) => Some(Warning::NoShell(format!("cannot check the sandbox: {e}"))),
    }
}

/// The backend confining `policy` on this kernel, or why it cannot.
pub fn name(policy: &Policy) -> anyhow::Result<String> {
    let release = landlock::check()?;
    Ok(match exposed(policy).context("cannot check the sandbox")? {
        Some(why) => format!(
            "Landlock + seccomp (kernel {release}); {}",
            Warning::Weak(why)
        ),
        None if policy.protected_paths().is_empty() => {
            format!("Landlock + seccomp (kernel {release})")
        }
        None => format!("bubblewrap + Landlock + seccomp (kernel {release})"),
    })
}

/// `program` confined to `policy`, started in `cwd`.
pub fn confine(
    policy: &Policy,
    home: Option<&Path>,
    cwd: &Path,
    program: &str,
    env: &[(&str, &str)],
) -> anyhow::Result<Command> {
    let ruleset = landlock::ruleset(policy, home)?;
    let exposed = exposed(policy).context("refusing to run: cannot check the sandbox")?;
    if policy.protected_paths().is_empty() || exposed.is_some() {
        let mut cmd = landlocked(policy, ruleset, program)?;
        cmd.envs(env.iter().copied());
        return Ok(cmd);
    }
    // No descriptor: this kernel has no Landlock, and nothing would be enforced.
    let ruleset = Option::<OwnedFd>::from(ruleset).context("no Landlock ruleset was made")?;
    bwrap::confine(policy, cwd, ruleset, program, env)
        .context("refusing to run: cannot build the sandbox")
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
