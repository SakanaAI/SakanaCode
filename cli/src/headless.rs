//! Headless one-shot mode: `sakana exec "<prompt>"` / `-p` runs a single
//! turn of the same `Conversation` the TUI uses, then exits — the scripting
//! and piping surface, following the codex `exec` output contract.
//!
//! Text mode: stdout is ONLY the settled assistant text — each model step
//! prints as one block once it completes, never mid-stream. Everything else
//! (config block, tool notices, token footer) goes to stderr. `--json`:
//! stdout is codex-schema JSON Lines and stderr stays silent, so even a
//! `2>&1` consumer parses cleanly. Every native event is also appended to
//! `<session>.events.jsonl` beside the transcript, so metrics survive any
//! pipe. Exit codes: 0 complete, 1 error, 130 interrupted; a run interrupted
//! by a signal exits with 128 plus its number (SIGINT 130, SIGTERM 143, SIGHUP
//! 129).
//!
//! The core has no approval prompts — the sandbox [`Policy`] bound at spawn
//! decides all tool access — so a headless run can never block on a human.
//!
//! This file owns only the RUN ORCHESTRATION (gates → spawn → submit →
//! settle); the reusable pieces live in submodules so both stay small as the
//! surface grows: [`schema`] is the codex output contract, [`event_log`] the
//! native-event JSONL, and [`drain`] the per-turn event pump.
//!
//! [`Policy`]: sakanacode_core::policy::Policy

mod drain;
mod event_log;
mod schema;

pub(crate) use drain::without_pragmas;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sakanacode_core::providers;
use sakanacode_core::session::client::Conversation;
use sakanacode_core::session::store::SessionStore;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, Stdout};

use crate::cli::PermissionMode;
use crate::signals::StopSignals;
use crate::spawn::{self, ClientSettings};
use event_log::EventLog;
use schema::{outcome_word, turn_failed};

/// How long an interrupted run may take to write its last output.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Headless run options.
pub struct Options {
    /// Emit codex-aligned JSON Lines instead of human text.
    pub json: bool,
    /// Write the final assistant message to this path if the run completes.
    pub output_last_message: Option<PathBuf>,
    /// The session index the run registers in.
    pub store: Arc<SessionStore>,
}

/// Run a single turn and exit. `Error` terminal → exit(1); `TurnAborted` →
/// exit(130), or 128 plus the number of the signal that interrupted the turn;
/// `TurnComplete` → exit(0). `prompt: None` reads the prompt from stdin (the
/// `echo "…" | sakana -p` shape).
///
/// A signal that finds the run unable to wind down ends it after a grace
/// period, with that signal's code.
///
/// In `--json` mode even pre-flight failures (no key, empty prompt, broken
/// engine) keep the contract: a `turn.failed` line on stdout, exit 1, stderr
/// silent.
pub async fn run(
    cwd: PathBuf,
    prompt: Option<String>,
    mode: PermissionMode,
    allow_network: bool,
    client: ClientSettings,
    engine: Option<String>,
    opts: Options,
) -> Result<()> {
    run_inner(cwd, prompt, mode, allow_network, client, engine, &opts)
        .await
        .map_err(|e| fail(e, opts.json))
}

/// End a headless run on an error it cannot recover from.
///
/// With `json`, prints a `turn.failed` line on stdout and exits the process
/// with code 1. Otherwise returns `error` for the caller to propagate.
pub fn fail(error: anyhow::Error, json: bool) -> anyhow::Error {
    if json {
        // The exit below skips `main`, which logs every other fatal error.
        log::error!("{error:#}");
        println!("{}", turn_failed(&format!("{error:#}")));
        std::process::exit(1);
    }
    error
}

async fn run_inner(
    cwd: PathBuf,
    prompt: Option<String>,
    mode: PermissionMode,
    allow_network: bool,
    client: ClientSettings,
    engine: Option<String>,
    opts: &Options,
) -> Result<()> {
    let prompt = match prompt {
        Some(p) if p != "-" => p,
        _ => read_stdin_prompt().await?,
    };
    // Headless runs fail on malformed project activation because there is no
    // interactive surface on which to report a degraded configuration.
    match crate::module::middleware_health(&cwd) {
        crate::module::MiddlewareHealth::Ok => {}
        crate::module::MiddlewareHealth::ConfigError(e) => {
            anyhow::bail!("cannot read middleware config: {e}");
        }
        crate::module::MiddlewareHealth::Broken(modules) => {
            anyhow::bail!("user middleware failed to load: {}", modules.join("; "));
        }
    }
    // Mirrors the middleware gate above; `--json` turns this into a
    // `turn.failed` line via the wrapper.
    let spawn::EngineChoice {
        builder: engine,
        label: engine_label,
    } = spawn::resolve_engine(engine.as_deref(), &cwd)?;
    let model = client.model.clone();
    let client = client
        .client()?
        .with_metadata([("client", "Sakana Code (headless)")])
        .with_client_name(&format!(
            "sakana-code-cli-headless/{}",
            crate::update::VERSION
        ))
        .with_retry();
    // Only for the model catalog; no picker reads the answer.
    drop(crate::tui::spawn_model_discovery());
    // The permission mode binds as the session policy at spawn — the same
    // seam the TUI and the GUI use.
    let mut convo = spawn::spawn(
        client,
        &cwd,
        mode,
        allow_network,
        engine,
        Arc::clone(&opts.store),
    );
    let mut log = EventLog::beside(convo.transcript_path());
    let mut out = tokio::io::stdout();

    // On stderr in either output mode: stdout stays the JSONL stream.
    let policy = spawn::policy_for(mode, &cwd, allow_network);
    if let Some(warning) = sakanacode_core::sandbox::warning(&policy) {
        eprintln!("warning: {warning}");
    }
    if opts.json {
        // codex `thread.started`, with the sakanacode record paths as extras.
        let header = json!({
            "type": "thread.started",
            "thread_id": convo.session_id(),
            "transcript": convo.transcript_path(),
            "events": log.path(),
        });
        let _ = out.write_all(header.to_string().as_bytes()).await;
        let _ = out.write_all(b"\n").await;
    } else {
        // The codex-style config block: what this run is, before it runs — so
        // a CI log always shows the model, sandbox, and workspace a surprise
        // came from.
        eprintln!("Sakana Code v{}", crate::update::VERSION);
        eprintln!("--------");
        eprintln!("workdir: {}", cwd.display());
        eprintln!("model: {model}");
        eprintln!("base url: {}", providers::active().resolved_base_url());
        eprintln!("engine: {engine_label}");
        eprintln!("sandbox: {}", mode_word(mode));
        let network = spawn::network_allowed(mode, allow_network);
        eprintln!("network: {}", if network { "allowed" } else { "denied" });
        eprintln!("session id: {}", convo.session_id());
        eprintln!("transcript: {}", convo.transcript_path().display());
        if let Some(path) = log.path() {
            eprintln!("events: {}", path.display());
        }
        eprintln!("--------");
        eprintln!("user");
        eprintln!("{prompt}");
        eprintln!("Sakana Code");
    }

    // Before the turn is submitted: from then on it can start a command, which
    // a signal's default action would leave running.
    let mut stop_signals = StopSignals::listen();
    let sub_id = convo.submitter().user_input(prompt);
    let interrupter = convo.submitter();
    let mut stop_code = None;
    let mut exit_code = tokio::select! {
        code = settle(&mut convo, &sub_id, &cwd, opts, &mut out, &mut log) => code,
        () = async {
            stop_code = Some(stop_signals.recv().await);
            interrupter.interrupt();
            tokio::time::sleep(STOP_GRACE).await;
        } => 130,
    };
    if exit_code == 130 {
        exit_code = stop_code.unwrap_or(exit_code);
    }

    // Exiting before the turn is gone could leave its command running. The
    // cost is that a slow middleware hook can delay the exit.
    convo.shutdown().await;
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

/// Drain the turn, then write the output file and the footer.
///
/// Returns the exit code, which is 130 for every interrupt.
async fn settle(
    convo: &mut Conversation,
    sub_id: &str,
    cwd: &Path,
    opts: &Options,
    out: &mut Stdout,
    log: &mut EventLog,
) -> i32 {
    let started = Instant::now();
    let (mut exit_code, last_message, metrics) =
        drain::drain_turn(convo, sub_id, opts, out, log).await;

    // `-o/--output-last-message`: persist the final assistant text. A run that
    // did not complete leaves the file alone: its last message is an interim
    // step, and writing it would destroy an earlier run's result.
    if let Some(path) = opts.output_last_message.as_deref() {
        let skipped = match exit_code {
            0 if !last_message.is_empty() => None,
            0 => Some("no assistant message"),
            _ => Some("run did not complete"),
        };
        if let Some(reason) = skipped {
            if !opts.json {
                note(&format!("{reason}; {} not written", path.display())).await;
            }
        } else if let Err(e) = write_last_message(cwd, path, &last_message)
            .with_context(|| format!("writing last message to {}", path.display()))
        {
            log::error!("{e:#}");
            if opts.json {
                let line = json!({"type": "error", "message": format!("{e:#}")});
                let _ = out.write_all(format!("{line}\n").as_bytes()).await;
                let _ = out.flush().await;
            } else {
                note(&format!("error: {e:#}")).await;
            }
            exit_code = 1;
        }
    }

    // The metrics footer outlives the pipe (the log file holds the rest).
    // Silent in `--json`: `turn.completed` already carried the usage.
    if !opts.json {
        note("tokens used").await;
        note(&metrics.footer(outcome_word(exit_code), started.elapsed().as_secs_f32())).await;
    }
    exit_code
}

/// Write a line to stderr, if stderr still takes it.
async fn note(line: &str) {
    // `eprintln!` would panic once the terminal is gone. While nobody reads
    // stderr it would also block this thread, which waits for the signals.
    let mut err = tokio::io::stderr();
    let _ = err.write_all(format!("{line}\n").as_bytes()).await;
    let _ = err.flush().await;
}

/// The CLI's kebab name for a sandbox mode.
fn mode_word(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::FullAccess => "full-access",
    }
}

/// Read the prompt from stdin (piped input), verbatim; empty input is an error.
async fn read_stdin_prompt() -> Result<String> {
    use std::io::IsTerminal;
    // An interactive terminal here means nothing is piped: reading would
    // block silently until Ctrl-D and look like a hang.
    anyhow::ensure!(
        !std::io::stdin().is_terminal(),
        "no prompt: pass one as an argument or pipe it in"
    );
    let mut buf = String::new();
    tokio::io::stdin()
        .read_to_string(&mut buf)
        .await
        .context("read prompt from stdin")?;
    anyhow::ensure!(!buf.trim().is_empty(), "no prompt: pass one or pipe it in");
    Ok(buf)
}

/// Write the final assistant message to `path` (resolved against `cwd` when
/// relative), creating parent directories.
fn write_last_message(cwd: &Path, path: &Path, text: &str) -> Result<()> {
    let file = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if let Some(parent) = file.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&file, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `-o` resolves relative paths against the workspace and creates parents.
    #[test]
    fn last_message_lands_relative_to_the_workspace() {
        let dir = std::env::temp_dir().join(format!("sakanacode-lastmsg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_last_message(&dir, Path::new("out/reply.md"), "pong").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("out/reply.md")).unwrap(),
            "pong"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
