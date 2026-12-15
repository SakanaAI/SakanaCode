//! Interactive terminal UI. The chat renders INLINE in the main terminal
//! buffer (see [`render`]): finalized output becomes real scrollback, and
//! only a small live tail repaints. This layer owns the pieces both the
//! session loop and the alt-screen onboarding flow share — client and engine
//! setup, the input thread, model discovery — and the event fold seam
//! ([`app::App`]) is the same in-process seam the Tauri GUI drives.

mod app;
mod banner;
mod editor;
mod edits;
mod fish;
mod input;
mod markdown;
mod notice;
mod onboarding;
// `main` takes the terminal's token through this before any thread starts.
pub mod program_resume;
mod progress;
mod render;
mod runtime;
mod session_picker;
mod status;
mod terminal;
mod theme;
mod toolcard;
mod ui;
mod working;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use sakanacode_core::client::LlmClient;
use sakanacode_core::providers::{self, Quota};
use sakanacode_core::session::store::SessionStore;
use tokio::sync::oneshot;

use crate::cli::PermissionMode;
use crate::spawn::ClientSettings;

/// The client a TUI session runs on.
fn client(settings: &ClientSettings, api_key: Arc<str>) -> LlmClient {
    settings
        .client(api_key)
        .with_metadata([("client", "Sakana Code")])
        .with_retry()
}

/// Parse project activation BEFORE any screen setup so config errors remain
/// visible in the normal terminal. Shared by both surfaces.
fn middleware_notes(cwd: &std::path::Path) -> Vec<String> {
    match crate::module::middleware_health(cwd) {
        crate::module::MiddlewareHealth::Ok => Vec::new(),
        crate::module::MiddlewareHealth::ConfigError(e) => vec![format!(
            "· .sakana/config.toml unreadable — middleware disabled ({e})"
        )],
        crate::module::MiddlewareHealth::Broken(modules) => vec![format!(
            "· user middleware failed to load — {}",
            modules.join("; ")
        )],
    }
}

/// Refresh the shared model catalog and the `/model` picker using the same
/// credential as the conversation.
pub(crate) fn spawn_model_discovery(api_key: Arc<str>) -> oneshot::Receiver<Vec<String>> {
    let (models_tx, models_rx) = oneshot::channel();
    tokio::spawn(async move {
        if let Ok(models) = sakanacode_core::model_catalog::refresh(&api_key).await {
            let _ = models_tx.send(models);
        }
    });
    models_rx
}

/// Ask the provider for the user's quota, for `/usage`.
pub(crate) fn spawn_quota_query(api_key: Arc<str>) -> oneshot::Receiver<Quota> {
    let (quota_tx, quota_rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = quota_tx.send(providers::active().quota(&api_key).await);
    });
    quota_rx
}

/// Which session a launch opens on.
///
/// Ids are resolved by the caller (`main`), before any screen setup: an id
/// that names nothing has to fail in the user's shell, not inside a UI that
/// would quietly start a new session instead.
pub enum Resume {
    /// Start a new session — the default.
    Fresh,
    /// Reopen this exact session, replaying its transcript into the view.
    Session(String),
    /// Open a copy of this session (`resume --fork`), made once the launch
    /// can no longer be called off.
    Fork(String),
    /// Open the `/resume` picker as soon as the UI is up; Esc leaves the
    /// fresh session that was started underneath it.
    Pick,
}

/// Launch the TUI in `cwd`: spawn the conversation, then run the input +
/// core event loop until the user quits.
pub async fn run(
    cwd: PathBuf,
    mode: PermissionMode,
    allow_network: bool,
    client: ClientSettings,
    engine: Option<String>,
    resume: Resume,
    store: Arc<SessionStore>,
) -> Result<()> {
    runtime::run(cwd, mode, allow_network, client, engine, resume, store).await
}
