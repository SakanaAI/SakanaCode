//! Self-update for release builds, the Claude Code way: versions install side
//! by side, and an atomic flip of one symlink picks what the NEXT launch runs.
//! A running process keeps executing its own file, so an update never
//! disturbs a live session — it applies on restart.
//!
//! ```text
//! $SAKANA_HOME/cli/versions/<version>/sakana
//! $SAKANA_HOME/cli/current -> versions/<version>
//! ~/.local/bin/sakana  -> $SAKANA_HOME/cli/current/sakana
//! ```
//!
//! The CLI release publishes, under the bucket's `cli/` root, a `feeds/<channel>`
//! file (the latest version, as plain text) and
//! `v1/<platform>/<version>/sakana.tar.gz`, signed with the GUI updater's
//! key. Source builds never update themselves.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use semver::Version;
use tokio::sync::mpsc;

use sakanacode_core::providers;

/// The running version: the stamp CI bakes into release builds, else the
/// crate version.
pub const VERSION: &str = match option_env!("SAKANA_RELEASE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Only stamped release builds update; a source build never replaces itself.
const RELEASE: bool = option_env!("SAKANA_RELEASE_VERSION").is_some();

const BIN: &str = "sakana";
const CHANNEL: &str = crate::build_constants::UPDATER_CHANNEL;
const BASE_URL: &str = crate::build_constants::UPDATER_BASE_URL;
const INSTALL_HINT: &str = "curl -fsSL https://dl.code.sakana.ai/cli/install.sh | sh";
/// What `install` adds to a shell profile when `~/.local/bin` is not on PATH.
const PATH_LINE: &str = r#"export PATH="$HOME/.local/bin:$PATH""#;
const FISH_PATH_LINE: &str = "fish_add_path --global $HOME/.local/bin";

/// The minisign keys a release may be signed with.
///
/// The first is the GUI updater's (`plugins.updater.pubkey` in
/// tauri.conf.json): CI signs both surfaces' releases with it. The second is
/// the standby key, kept apart from the first so releases can move to it if
/// the first leaks. A build-time override lets a debug build trust a
/// throwaway key for local testing; it is baked in, never read at runtime,
/// and ignored by `--release` builds, so a stray variable in CI cannot change
/// what a published binary trusts.
const PUBKEYS: &[&str] = match option_env!("SAKANA_UPDATE_PUBKEY") {
    Some(key) if cfg!(debug_assertions) => &[key],
    _ => &[GUI_PUBKEY, STANDBY_PUBKEY],
};
const GUI_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEM0RDhEOTUyMzFDQjhFMUEKUldRYWpzc3hVdG5ZeE4wRXM5TXJiaXZ5dXl2TFJ5akJYM2RacUw3dm5ubFhjaXJPQnhrNXlYaWoK";
/// Same key as `updater::STANDBY_PUBKEY` in tauri/src-tauri/src/constants.rs.
const STANDBY_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEY3MzdDOTkxQkNFRDRERDYKUldUV1RlMjhrY2szOS9ncTNiSjkrT2EyVnNCOU9kczluVktBVmNqN3B5OXZreG5NM1Y4eHlob1MK";
const _: () = assert!(
    !RELEASE || !STANDBY_PUBKEY.is_empty(),
    "a release must trust the standby key: set STANDBY_PUBKEY"
);

/// Versions kept on disk: the current one plus one to roll back to.
const KEEP: usize = 2;

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const SMOKE_TIMEOUT: Duration = Duration::from_secs(30);
/// First background check, clear of the TUI's startup work.
const FIRST_CHECK: Duration = Duration::from_secs(5);
/// Later checks while the TUI stays open.
const RECHECK: Duration = Duration::from_secs(6 * 60 * 60);

/// What the TUI's status line says about updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// A newer version is installed; the next launch runs it.
    Installed(String),
    /// A newer release exists, but this binary is not the managed install.
    Available(String),
    /// A newer release exists and installing it failed.
    Failed,
}

/// `sakana update`: install the channel's latest release now.
pub async fn update() -> Result<()> {
    let root = managed_root()?;
    let client = http()?;
    let latest = latest(&client)
        .await
        .context("could not check for updates")?;
    if current_version(&root).is_some_and(|current| current >= latest) {
        println!("Sakana Code {latest} is up to date");
        return Ok(());
    }
    eprintln!("Downloading Sakana Code {latest}…");
    match install_release(&client, &root, &latest, true).await? {
        Outcome::Installed => println!(
            "Updated Sakana Code to {latest} — sessions already open keep {VERSION} until they restart"
        ),
        // A sibling process installed it while this one waited for the lock.
        Outcome::UpToDate | Outcome::Busy => println!("Sakana Code {latest} is up to date"),
    }
    Ok(())
}

/// `sakana install`: adopt this binary as the managed install, link it
/// onto the PATH, and make sure new shells find it — the step install.sh ends
/// with, and the repair for a broken layout.
pub fn install() -> Result<()> {
    ensure!(
        RELEASE,
        "sakana {VERSION} is a source build; only release builds install. Get one with:\n  {INSTALL_HINT}"
    );
    let home = std::env::home_dir().context("no home directory")?;
    let bin_dir = home.join(".local").join("bin");
    let link = adopt(
        &std::env::current_exe()?,
        &Version::parse(VERSION)?,
        &root()?,
        &bin_dir,
    )?;
    println!("installed sakana {VERSION} at {}", link.display());
    let on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir == bin_dir));
    if !on_path {
        // The shell that ran the installer keeps its PATH; only new ones read
        // the profile, so the line to run now is printed either way.
        // An empty or relative dir would put the profile under the cwd.
        let dir = |var: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
        };
        let profile = match std::env::var_os("SAKANA_NO_MODIFY_PATH") {
            Some(_) => None,
            None => shell_profile(
                &std::env::var("SHELL").unwrap_or_default(),
                &home,
                dir("ZDOTDIR").as_deref(),
                dir("XDG_CONFIG_HOME").as_deref(),
            ),
        };
        match profile.map(|(file, line)| (append_once(&file, line), file)) {
            Some((Ok(()), file)) => println!(
                "{} is on PATH in new terminals (set in {}); for this one, run:",
                bin_dir.display(),
                file.display()
            ),
            Some((Err(e), file)) => println!(
                "could not update {} ({e:#}); add this to your shell profile:",
                file.display()
            ),
            None => println!(
                "{} is not on your PATH; add this to your shell profile:",
                bin_dir.display()
            ),
        }
        println!("  {PATH_LINE}");
    }
    if providers::active().api_key_from_env().is_none()
        && sakanacode_core::credentials::load_api_key().is_none()
    {
        println!("next: sakana login");
    }
    Ok(())
}

/// The profile new `shell` sessions read, and the line that puts
/// `~/.local/bin` on their PATH; `None` for a shell this does not know.
/// `zdotdir` and `config_home` are `$ZDOTDIR` and `$XDG_CONFIG_HOME`.
fn shell_profile(
    shell: &str,
    home: &Path,
    zdotdir: Option<&Path>,
    config_home: Option<&Path>,
) -> Option<(PathBuf, &'static str)> {
    Some(match Path::new(shell).file_name()?.to_str()? {
        "zsh" => (zdotdir.unwrap_or(home).join(".zshrc"), PATH_LINE),
        // macOS terminals open login shells, which read only the first of
        // these that exists; a new .bash_profile would hide the user's .profile.
        "bash" if cfg!(target_os = "macos") => {
            let file = [".bash_profile", ".bash_login", ".profile"]
                .map(|name| home.join(name))
                .into_iter()
                .find(|file| file.exists())
                .unwrap_or_else(|| home.join(".bash_profile"));
            (file, PATH_LINE)
        }
        "bash" => (home.join(".bashrc"), PATH_LINE),
        "fish" => {
            let config = config_home.map_or_else(|| home.join(".config"), Path::to_path_buf);
            (config.join("fish/conf.d/sakana.fish"), FISH_PATH_LINE)
        }
        _ => return None,
    })
}

/// Append `line` to `file` unless a line of it already says the same,
/// creating the file and its directory if missing.
fn append_once(file: &Path, line: &str) -> Result<()> {
    let existing = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    if existing.lines().any(|l| l.trim() == line) {
        return Ok(());
    }
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    // A blank line between the user's own lines and ours.
    let lead = match existing.is_empty() {
        true => "",
        false if existing.ends_with('\n') => "\n",
        false => "\n\n",
    };
    let mut out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?;
    write!(out, "{lead}# Added by sakana install\n{line}\n")?;
    Ok(())
}

/// What a later launch of this install runs: the managed install's `current`
/// link, since updates prune the `versions/<version>` this process runs from,
/// else this binary's own path.
pub fn relaunch_program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    match root() {
        Ok(root) if is_managed(&exe, &root) => Some(root.join("current").join(BIN)),
        _ => Some(exe),
    }
}

/// How this binary updates, as one `doctor` line.
pub fn describe() -> String {
    if !RELEASE {
        return "source build — no self-update".to_string();
    }
    let Ok(exe) = std::env::current_exe() else {
        return "unknown — cannot locate this binary".to_string();
    };
    match root() {
        Ok(root) if is_managed(&exe, &root) => {
            let auto = if auto_update_disabled() {
                "auto-update off"
            } else {
                "auto-update on"
            };
            match current_version(&root) {
                Some(next) if next.to_string() != VERSION => {
                    format!("managed · {auto} · {next} installed, restart to apply")
                }
                _ => format!("managed · {auto}"),
            }
        }
        _ => format!("unmanaged ({}) — `sakana install` adopts it", exe.display()),
    }
}

/// Keep a release build current while the TUI runs: check shortly after
/// launch, then every few hours, and report each change. The channel closes
/// at once for source builds and under `SAKANA_DISABLE_AUTOUPDATE`.
pub fn spawn_background() -> mpsc::Receiver<Status> {
    let (tx, rx) = mpsc::channel(1);
    let (true, Ok(running), Ok(root), Ok(exe)) = (
        RELEASE && !auto_update_disabled(),
        Version::parse(VERSION),
        root(),
        std::env::current_exe(),
    ) else {
        return rx;
    };
    let managed = is_managed(&exe, &root);
    tokio::spawn(async move {
        let mut wait = FIRST_CHECK;
        let mut reported = None;
        loop {
            tokio::time::sleep(wait).await;
            wait = RECHECK;
            let Some(status) = check(&root, managed, &running).await else {
                continue;
            };
            if reported.as_ref() != Some(&status) {
                if tx.send(status.clone()).await.is_err() {
                    return;
                }
                reported = Some(status);
            }
        }
    });
    rx
}

/// One background pass. Not reaching the feed is silent — offline is not a
/// failure — but an install that was attempted and failed is reported.
async fn check(root: &Path, managed: bool, running: &Version) -> Option<Status> {
    let client = http().ok()?;
    let latest = latest(&client).await.ok();
    if !managed {
        return latest
            .filter(|latest| latest > running)
            .map(|latest| Status::Available(latest.to_string()));
    }
    let failed = match &latest {
        // The TUI sends stderr to its log file, so the reason lands there.
        Some(latest) => install_release(&client, root, latest, false)
            .await
            .inspect_err(|e| eprintln!("sakana: auto-update to {latest} failed: {e:#}"))
            .is_err(),
        None => false,
    };
    // `current` says what the next launch runs, whoever installed it.
    match current_version(root) {
        Some(next) if next > *running => Some(Status::Installed(next.to_string())),
        _ if failed => Some(Status::Failed),
        _ => None,
    }
}

fn auto_update_disabled() -> bool {
    std::env::var_os("SAKANA_DISABLE_AUTOUPDATE").is_some_and(|v| !v.is_empty() && v != "0")
}

/// `$SAKANA_HOME/cli`: the installed versions and the `current` link.
fn root() -> Result<PathBuf> {
    Ok(sakanacode_core::project_config::global_config_dir()
        .context("no home directory")?
        .join("cli"))
}

/// The managed root, or why this binary cannot update itself.
fn managed_root() -> Result<PathBuf> {
    ensure!(
        RELEASE,
        "sakana {VERSION} is a source build and does not update itself; \
         rebuild the checkout, or install a release:\n  {INSTALL_HINT}"
    );
    let root = root()?;
    let exe = std::env::current_exe()?;
    ensure!(
        is_managed(&exe, &root),
        "{} is not the managed install under {}; run `{} install` to adopt it",
        exe.display(),
        root.display(),
        exe.display()
    );
    Ok(root)
}

/// Whether `exe` is a version installed under `root`. Links resolve first:
/// on macOS `current_exe` is the path the shell launched — the PATH link.
fn is_managed(exe: &Path, root: &Path) -> bool {
    match (exe.canonicalize(), root.join("versions").canonicalize()) {
        (Ok(exe), Ok(versions)) => exe.parent().and_then(Path::parent) == Some(versions.as_path()),
        _ => false,
    }
}

/// The version `current` points at: what the next launch runs.
fn current_version(root: &Path) -> Option<Version> {
    let target = fs::read_link(root.join("current")).ok()?;
    Version::parse(target.file_name()?.to_str()?).ok()
}

/// The release key for this machine, spelled as in the GUI feed.
fn platform() -> Result<String> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        other => bail!("no sakana releases for {other}"),
    };
    Ok(format!("{os}-{}", std::env::consts::ARCH))
}

/// The release host. Overridable for testing against a local feed; the
/// signature check still pins releases to the embedded key.
fn base_url() -> String {
    base_url_or_default(std::env::var("SAKANA_UPDATE_BASE_URL").ok())
}

fn base_url_or_default(runtime_override: Option<String>) -> String {
    let url = runtime_override.as_deref().unwrap_or(BASE_URL);
    url.trim_end_matches('/').to_string()
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(format!("{BIN}/{VERSION}"))
        .connect_timeout(CHECK_TIMEOUT)
        .build()?)
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Result<reqwest::Response> {
    client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("GET {url}"))
}

/// The newest release on the channel. Parsing it as semver also keeps the
/// name safe as a URL segment and a directory name.
async fn latest(client: &reqwest::Client) -> Result<Version> {
    let url = format!("{}/feeds/{CHANNEL}", base_url());
    let text = fetch(client, &url, CHECK_TIMEOUT).await?.text().await?;
    Version::parse(text.trim())
        .with_context(|| format!("{url} names no version: {:?}", text.trim()))
}

/// How an install attempt ended.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Installed,
    /// `current` already runs this version or a newer one.
    UpToDate,
    /// Another sakana holds the update lock (only when not waiting).
    Busy,
}

/// Download `version` and make it current, under the update lock.
async fn install_release(
    client: &reqwest::Client,
    root: &Path,
    version: &Version,
    wait: bool,
) -> Result<Outcome> {
    let Some(_lock) = lock(root, wait)? else {
        return Ok(Outcome::Busy);
    };
    // Re-read under the lock: a sibling process may have just installed it.
    if current_version(root).is_some_and(|current| current >= *version) {
        return Ok(Outcome::UpToDate);
    }
    let url = format!("{}/v1/{}/{version}/{BIN}.tar.gz", base_url(), platform()?);
    let signature = fetch(client, &format!("{url}.sig"), CHECK_TIMEOUT)
        .await?
        .text()
        .await?;
    let tarball = fetch(client, &url, DOWNLOAD_TIMEOUT).await?.bytes().await?;
    install_from(root, version, &tarball, &signature, PUBKEYS).await?;
    Ok(Outcome::Installed)
}

/// Verify a downloaded release, stage and smoke-test it, then flip `current`
/// to it. The caller holds the update lock.
async fn install_from(
    root: &Path,
    version: &Version,
    tarball: &[u8],
    signature: &str,
    pubkeys: &[&str],
) -> Result<()> {
    verify(tarball, signature, pubkeys)?;
    let versions = root.join("versions");
    let staging = versions.join(format!(".staging-{}", std::process::id()));
    let staged = stage(&staging, version, tarball).await;
    if staged.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    staged?;
    let dest = versions.join(version.to_string());
    // Only an interrupted run leaves one: staged and tested, never current.
    let _ = fs::remove_dir_all(&dest);
    fs::rename(&staging, &dest)?;
    point_current(root, version)?;
    prune(root);
    Ok(())
}

/// Check `data` against a Tauri-style signature made with any of `pubkeys`.
///
/// Keys and signature are all base64 over minisign's text format — what
/// `tauri signer sign` writes and the GUI updater checks.
fn verify(data: &[u8], signature: &str, pubkeys: &[&str]) -> Result<()> {
    let text = |b64: &str| -> Result<String> { Ok(String::from_utf8(BASE64.decode(b64.trim())?)?) };
    let signature = minisign_verify::Signature::decode(&text(signature)?)?;
    for pubkey in pubkeys {
        let key = minisign_verify::PublicKey::decode(&text(pubkey)?)?;
        if key.verify(data, &signature, true).is_ok() {
            return Ok(());
        }
    }
    bail!("the release signature does not match")
}

/// Unpack the release into `staging` and smoke-test its binary.
async fn stage(staging: &Path, version: &Version, tarball: &[u8]) -> Result<()> {
    let _ = fs::remove_dir_all(staging);
    fs::create_dir_all(staging)?;
    tar::Archive::new(flate2::read::GzDecoder::new(tarball))
        .unpack(staging)
        .context("unpack the release")?;
    let bin = staging.join(BIN);
    ensure!(bin.is_file(), "the release carries no {BIN}");
    smoke_test(&bin, version).await
}

/// Run the staged binary's `--version`: it must start on this machine AND be
/// the version the feed promised. The feed is unsigned, so this is what stops
/// a tampered pointer from passing an older signed build off as newer.
async fn smoke_test(bin: &Path, version: &Version) -> Result<()> {
    let expected = format!("{BIN} {version}");
    let mut busy_retries = 5;
    let output = loop {
        let run = tokio::process::Command::new(bin)
            .arg("--version")
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(SMOKE_TIMEOUT, run).await {
            // Linux refuses to exec a file a forked child still holds open
            // for writing, and the TUI forks tool commands concurrently.
            Ok(Err(e)) if e.kind() == io::ErrorKind::ExecutableFileBusy && busy_retries > 0 => {
                busy_retries -= 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(output) => break output.with_context(|| format!("run {}", bin.display()))?,
            Err(_) => bail!("{} --version did not answer", bin.display()),
        }
    };
    let printed = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success() && printed.trim() == expected,
        "the new binary answered --version with {:?}, expected {expected:?}",
        printed.trim()
    );
    Ok(())
}

#[derive(Debug)]
struct LockGuard(fs::File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        // File locks belong to the open file description and a forked child
        // can keep a duplicated descriptor open after this guard is dropped.
        let _ = self.0.unlock();
    }
}

/// The update lock, so concurrent sakanas never install at once. `None`
/// when another process holds it and `wait` is false.
fn lock(root: &Path, wait: bool) -> Result<Option<LockGuard>> {
    fs::create_dir_all(root)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("update.lock"))?;
    if wait {
        file.lock()?;
    } else if let Err(e) = file.try_lock() {
        return match e {
            fs::TryLockError::WouldBlock => Ok(None),
            fs::TryLockError::Error(e) => Err(e.into()),
        };
    }
    Ok(Some(LockGuard(file)))
}

/// Make `exe` the current version under `root` and link it from `bin_dir`;
/// returns the link.
fn adopt(exe: &Path, version: &Version, root: &Path, bin_dir: &Path) -> Result<PathBuf> {
    // The launcher's target resolves from `bin_dir`, so a relative
    // `$SAKANA_HOME` must not reach it.
    let root = &std::path::absolute(root)?;
    let link = bin_dir.join(BIN);
    // Replace only a link: a real file there is an install this tool does not own.
    if fs::symlink_metadata(&link).is_ok_and(|meta| !meta.file_type().is_symlink()) {
        bail!(
            "{} exists and is not a link; move it aside and run install again",
            link.display()
        );
    }
    let _lock = lock(root, true)?;
    let versions = root.join("versions");
    let dest = versions.join(version.to_string());
    // Re-running install from the managed copy itself must not copy it onto itself.
    if exe.canonicalize()? != dest.join(BIN).canonicalize().unwrap_or_default() {
        let staging = versions.join(format!(".staging-{}", std::process::id()));
        let _ = fs::remove_dir_all(&staging);
        fs::create_dir_all(&staging)?;
        fs::copy(exe, staging.join(BIN))?;
        let _ = fs::remove_dir_all(&dest);
        fs::rename(&staging, &dest)?;
    }
    point_current(root, version)?;
    fs::create_dir_all(bin_dir)?;
    replace_link(&root.join("current").join(BIN), &link)?;
    prune(root);
    Ok(link)
}

/// Point `current` at `versions/<version>`.
fn point_current(root: &Path, version: &Version) -> Result<()> {
    replace_link(
        &Path::new("versions").join(version.to_string()),
        &root.join("current"),
    )
}

/// Make `link` a symlink to `target` atomically: a fresh link renamed over
/// the old one, so a launch never meets a missing or half-made link.
fn replace_link(target: &Path, link: &Path) -> Result<()> {
    let name = link.file_name().context("link has no file name")?;
    let tmp = link.with_file_name(format!(
        ".{}-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    symlink(target, &tmp)?;
    fs::rename(&tmp, link)?;
    Ok(())
}

#[cfg(unix)]
use std::os::unix::fs::symlink;

#[cfg(not(unix))]
fn symlink(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "self-update needs Unix symlinks",
    ))
}

/// Drop all but the newest [`KEEP`] versions (never the current one) and any
/// staging a crashed run left. Unix keeps a deleted binary alive for the
/// processes running it, so this never breaks a live session.
fn prune(root: &Path) {
    let current = current_version(root);
    let Ok(entries) = fs::read_dir(root.join("versions")) else {
        return;
    };
    let mut installed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Ok(version) = Version::parse(&name) {
            installed.push((version, entry.path()));
        } else if name.starts_with(".staging-") {
            // Staging happens only under the lock this caller holds.
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    installed.sort_by(|a, b| b.0.cmp(&a.0));
    for (version, path) in installed.into_iter().skip(KEEP) {
        if current.as_ref() != Some(&version) {
            let _ = fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    /// A throwaway signing key; the public half base64-wrapped like
    /// tauri.conf.json's.
    fn key() -> (minisign::SecretKey, String) {
        let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        (
            pair.sk,
            BASE64.encode(pair.pk.to_box().unwrap().to_string()),
        )
    }

    /// Sign the way `tauri signer sign` does: base64 over minisign's text.
    fn sign(data: &[u8], sk: &minisign::SecretKey) -> String {
        let signature = minisign::sign(
            None,
            sk,
            data,
            Some("timestamp:0\tfile:sakana.tar.gz"),
            Some("signature from tauri secret key"),
        )
        .unwrap();
        BASE64.encode(signature.to_string())
    }

    /// A release tarball whose `sakana` answers `--version` with `printed`.
    fn release(printed: &str) -> Vec<u8> {
        let script = format!("#!/bin/sh\necho '{BIN} {printed}'\n");
        let mut header = tar::Header::new_gnu();
        header.set_size(script.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(gz);
        builder
            .append_data(&mut header, BIN, script.as_bytes())
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn the_runtime_override_wins_over_the_built_in_release_host() {
        let built_in = option_env!("SAKANA_CODE_BUILD_UPDATER_BASE_URL")
            .filter(|url| !url.is_empty())
            .unwrap_or("https://dl.code.sakana.ai/cli");
        assert_eq!(base_url_or_default(None), built_in.trim_end_matches('/'));
        assert_eq!(
            base_url_or_default(Some("http://127.0.0.1:8000/cli/".to_string())),
            "http://127.0.0.1:8000/cli"
        );
    }

    #[test]
    fn verify_takes_only_the_keys_own_signature() {
        let (sk, pk) = key();
        let data = b"release bytes";
        let signature = sign(data, &sk);
        verify(data, &signature, &[&pk]).unwrap();
        assert!(verify(b"tampered bytes", &signature, &[&pk]).is_err());
        let (_, other) = key();
        assert!(verify(data, &signature, &[&other]).is_err());
    }

    #[test]
    fn verify_takes_a_signature_from_either_trusted_key() {
        let (main_sk, main_pk) = key();
        let (standby_sk, standby_pk) = key();
        let trusted = [main_pk.as_str(), standby_pk.as_str()];
        let data = b"release bytes";
        verify(data, &sign(data, &main_sk), &trusted).unwrap();
        verify(data, &sign(data, &standby_sk), &trusted).unwrap();
        assert!(verify(b"tampered bytes", &sign(data, &standby_sk), &trusted).is_err());
        let (untrusted_sk, _) = key();
        assert!(verify(data, &sign(data, &untrusted_sk), &trusted).is_err());
    }

    #[tokio::test]
    async fn install_makes_a_verified_release_current() {
        let root = tempfile::tempdir().unwrap();
        let (sk, pk) = key();
        let tarball = release("1.2.0");
        install_from(
            root.path(),
            &v("1.2.0"),
            &tarball,
            &sign(&tarball, &sk),
            &[&pk],
        )
        .await
        .unwrap();
        assert_eq!(current_version(root.path()), Some(v("1.2.0")));
        assert!(root.path().join("current").join(BIN).is_file());
        let left: Vec<_> = fs::read_dir(root.path().join("versions"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["1.2.0"], "no staging left behind");
    }

    /// A signed binary that is not the version the feed named is a downgrade
    /// in disguise (or a broken build): nothing changes.
    #[tokio::test]
    async fn a_binary_that_disagrees_with_the_feed_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let (sk, pk) = key();
        let tarball = release("1.0.0");
        let err = install_from(
            root.path(),
            &v("1.2.0"),
            &tarball,
            &sign(&tarball, &sk),
            &[&pk],
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("expected \"sakana 1.2.0\""),
            "{err:#}"
        );
        assert_eq!(current_version(root.path()), None);
        assert_eq!(
            fs::read_dir(root.path().join("versions")).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn an_unsigned_release_never_reaches_disk() {
        let root = tempfile::tempdir().unwrap();
        let (sk, pk) = key();
        let tarball = release("1.2.0");
        let signature = sign(b"something else", &sk);
        assert!(
            install_from(root.path(), &v("1.2.0"), &tarball, &signature, &[&pk])
                .await
                .is_err()
        );
        assert!(!root.path().join("versions").exists());
    }

    #[test]
    fn prune_keeps_the_newest_two_and_the_current_one() {
        let root = tempfile::tempdir().unwrap();
        let versions = root.path().join("versions");
        for name in ["1.0.0", "1.1.0", "1.2.0", "1.3.0", ".staging-9"] {
            fs::create_dir_all(versions.join(name)).unwrap();
        }
        // A manual rollback: current is the oldest.
        point_current(root.path(), &v("1.0.0")).unwrap();
        prune(root.path());
        let mut left: Vec<_> = fs::read_dir(&versions)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["1.0.0", "1.2.0", "1.3.0"]);
    }

    #[test]
    fn managed_means_installed_under_versions_even_through_links() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("cli");
        let exe = tempfile::tempdir().unwrap();
        let exe = exe.path().join(BIN);
        fs::write(&exe, "").unwrap();
        let link = adopt(&exe, &v("1.0.0"), &root, &home.path().join("bin")).unwrap();
        assert!(is_managed(&link, &root));
        assert!(is_managed(&root.join("versions/1.0.0").join(BIN), &root));
        assert!(!is_managed(&exe, &root));
    }

    #[test]
    fn adopt_installs_links_and_respects_foreign_files() {
        let home = tempfile::tempdir().unwrap();
        let (root, bin_dir) = (home.path().join("cli"), home.path().join("bin"));
        let exe = home.path().join("download").join(BIN);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "v1").unwrap();

        let link = adopt(&exe, &v("1.0.0"), &root, &bin_dir).unwrap();
        assert_eq!(current_version(&root), Some(v("1.0.0")));
        assert_eq!(fs::read_to_string(&link).unwrap(), "v1");

        // Re-running from the managed copy is a no-op repair, not a self-copy.
        adopt(&link, &v("1.0.0"), &root, &bin_dir).unwrap();
        assert_eq!(fs::read_to_string(&link).unwrap(), "v1");

        fs::remove_file(&link).unwrap();
        fs::write(&link, "someone else's").unwrap();
        assert!(adopt(&exe, &v("1.0.0"), &root, &bin_dir).is_err());
        assert_eq!(fs::read_to_string(&link).unwrap(), "someone else's");
    }

    /// A relative `$SAKANA_HOME` still yields a launcher that runs: the link
    /// target must not resolve against `bin_dir`.
    #[test]
    fn a_relative_home_still_links_a_working_launcher() {
        // `SAKANA_HOME=.sakana`: a home under the cwd, spelled relative to it.
        let cwd_home = tempfile::tempdir_in(".").unwrap();
        let root = Path::new(".")
            .join(cwd_home.path().file_name().unwrap())
            .join("cli");
        let elsewhere = tempfile::tempdir().unwrap();
        let exe = elsewhere.path().join(BIN);
        fs::write(&exe, "v1").unwrap();

        let link = adopt(&exe, &v("1.0.0"), &root, &elsewhere.path().join("bin")).unwrap();
        assert_eq!(fs::read_to_string(&link).unwrap(), "v1");
    }

    #[test]
    fn the_profile_follows_the_shell() {
        let home = Path::new("/home/me");
        let profile = |shell: &str| shell_profile(shell, home, None, None).map(|(file, _)| file);
        assert_eq!(profile("/bin/zsh"), Some(home.join(".zshrc")));
        assert_eq!(
            shell_profile("/bin/zsh", home, Some(Path::new("/cfg/zsh")), None)
                .unwrap()
                .0,
            Path::new("/cfg/zsh/.zshrc")
        );
        let bash = if cfg!(target_os = "macos") {
            ".bash_profile"
        } else {
            ".bashrc"
        };
        assert_eq!(profile("/usr/local/bin/bash"), Some(home.join(bash)));
        assert_eq!(
            shell_profile("/opt/homebrew/bin/fish", home, None, None),
            Some((home.join(".config/fish/conf.d/sakana.fish"), FISH_PATH_LINE))
        );
        assert_eq!(
            shell_profile("fish", home, None, Some(Path::new("/cfg")))
                .unwrap()
                .0,
            Path::new("/cfg/fish/conf.d/sakana.fish")
        );
        assert_eq!(profile("/bin/tcsh"), None);
        assert_eq!(profile(""), None);
    }

    /// Bash login shells read only the first of .bash_profile, .bash_login,
    /// and .profile, so install adds to the one there instead of hiding it.
    #[cfg(target_os = "macos")]
    #[test]
    fn bash_keeps_the_login_file_it_reads() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let bash = || shell_profile("/bin/bash", home, None, None).unwrap().0;
        assert_eq!(bash(), home.join(".bash_profile"));
        fs::write(home.join(".profile"), "").unwrap();
        assert_eq!(bash(), home.join(".profile"));
        fs::write(home.join(".bash_login"), "").unwrap();
        assert_eq!(bash(), home.join(".bash_login"));
    }

    /// A rerun of install (or a repair) never stacks a second PATH line.
    #[test]
    fn the_path_line_is_added_once() {
        let home = tempfile::tempdir().unwrap();
        let rc = home.path().join(".zshrc");
        fs::write(&rc, "alias ll='ls -l'").unwrap();
        append_once(&rc, PATH_LINE).unwrap();
        append_once(&rc, PATH_LINE).unwrap();
        assert_eq!(
            fs::read_to_string(&rc).unwrap(),
            format!("alias ll='ls -l'\n\n# Added by sakana install\n{PATH_LINE}\n")
        );

        // A new file gets no leading blank line; fish's conf.d may not exist yet.
        let fish = home.path().join(".config/fish/conf.d/sakana.fish");
        append_once(&fish, FISH_PATH_LINE).unwrap();
        assert_eq!(
            fs::read_to_string(&fish).unwrap(),
            format!("# Added by sakana install\n{FISH_PATH_LINE}\n")
        );
    }

    #[test]
    fn the_lock_admits_one_installer() {
        let root = tempfile::tempdir().unwrap();
        let held = lock(root.path(), false).unwrap();
        assert!(held.is_some());
        assert!(lock(root.path(), false).unwrap().is_none());
        drop(held);
        // The lock belongs to the open file description, so a child that a
        // parallel test forked while `held` was open keeps it until it execs.
        // Dropping must still free the lock, only not within the same instant.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while lock(root.path(), false).unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the lock outlived its holder"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn dropping_the_lock_guard_unlocks_shared_descriptors() {
        let root = tempfile::tempdir().unwrap();
        let held = lock(root.path(), false).unwrap().unwrap();
        let shared = held.0.try_clone().unwrap();
        drop(held);
        let replacement = lock(root.path(), false).unwrap();
        assert!(replacement.is_some());
        drop(shared);
    }
}
