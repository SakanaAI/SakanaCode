//! `sakana doctor` — the effective configuration and auth state, as a
//! preflight check.

use std::io::{self, Write};
use std::path::Path;

use anyhow::Result;
use sakanacode_core::providers;

use crate::cli::PermissionMode;
use crate::spawn::{self, ClientSettings};

/// Report the EFFECTIVE configuration (after env resolution and the
/// permission flags) and whether a usable API key exists. Prints to stdout and
/// exits non-zero when no key is found — or when a selected `--engine` fails
/// its load probe — so scripts can use it as a preflight check.
pub async fn run(
    cwd: &Path,
    mode: PermissionMode,
    allow_network: bool,
    client: &ClientSettings,
    engine: Option<&str>,
) -> Result<()> {
    let base = providers::active().resolved_base_url();
    let ClientSettings {
        model,
        effort,
        web_search,
        ..
    } = client;

    // Mirror `Client::from_env`'s key resolution: SAKANA_API_KEY first, then the
    // key stored by `login`.
    let has_env_key = providers::active().api_key_from_env().is_some();
    let has_key = has_env_key || sakanacode_core::credentials::load_api_key().is_some();
    let in_git = cwd.ancestors().any(|p| p.join(".git").exists());

    // Stop writing after the first error, but finish the preflight checks
    // even when a reader like `head` closes the pipe early.
    let mut output = Ok(());
    macro_rules! report {
        ($($arg:tt)*) => {
            if output.is_ok() {
                output = writeln!(io::stdout(), $($arg)*);
            }
        };
    }

    report!("sakana doctor");
    report!("  version    {}", crate::update::VERSION);
    report!("  install    {}", crate::update::describe());
    report!("  cwd        {}", cwd.display());
    report!("  base url   {base}");
    report!("  model      {model}");
    report!("  effort     {}", effort.as_deref().unwrap_or("none"));
    report!("  web search {}", if *web_search { "on" } else { "off" });
    report!(
        "  api key    {}",
        if has_key {
            if has_env_key {
                "found (env)"
            } else {
                "found (login)"
            }
        } else {
            "MISSING — run `sakana login`"
        }
    );
    // The same resolution a run performs, so doctor gates on it too.
    let engine_check = spawn::resolve_engine(engine, cwd);
    match &engine_check {
        Ok(choice) => report!("  engine     {}", choice.label),
        Err(e) => report!("  engine     BROKEN — {e:#}"),
    }
    report!("  git repo   {}", if in_git { "yes" } else { "no" });

    // What the sandbox will and won't allow, in plain words — the same
    // policy `policy_for` builds for a session with these flags.
    match mode {
        PermissionMode::ReadOnly => {
            report!("  sandbox    read-only — no writes at all;");
            report!("             reads cover the project and home, minus keys and credentials");
        }
        PermissionMode::WorkspaceWrite => {
            report!("  sandbox    workspace-write — writes stay inside the project;");
            report!("             reads cover the project and home, minus keys and credentials");
        }
        PermissionMode::FullAccess => {
            report!("  sandbox    full-access — NO confinement; everything is readable");
            report!("             and writable, including keys and credentials");
        }
    }
    // Confined modes refuse every shell call on a host that cannot confine it:
    // `bash`, or `powershell` on Windows.
    if mode != PermissionMode::FullAccess {
        let shell = if cfg!(windows) { "powershell" } else { "bash" };
        let policy = spawn::policy_for(mode, cwd, allow_network);
        match sakanacode_core::sandbox::backend(&policy, cwd).await {
            Ok(backend) => report!("             enforced by {backend}"),
            Err(e) => report!(
                "             UNAVAILABLE — {e:#}; `{shell}` is refused (--yolo runs it unconfined)"
            ),
        }
    }
    let network = match (mode, allow_network) {
        (PermissionMode::FullAccess, _) => "allowed (full-access is unconfined)",
        (_, true) => "allowed for commands",
        (_, false) => "denied for commands (--deny-network)",
    };
    report!("  network    {network}");
    match crate::logger::path() {
        Some(path) => report!("  log        {}", path.display()),
        None => report!("  log        none — no home folder"),
    }

    match output {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => (),
        result => result?,
    }
    anyhow::ensure!(has_key, "no API key configured (run `sakana login`)");
    engine_check.map(drop)
}
