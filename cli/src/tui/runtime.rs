//! The session run loop: the terminal, the conversation, and the [`App`]
//! between them. Owns what the app cannot do itself — respawning the
//! session, and the flows that take the whole screen (sign-in, the session
//! selector, the external editor).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::Event as CtEvent;
use jiff::tz::TimeZone;
use sakanacode_core::client::{LlmClient, LlmError};
use sakanacode_core::model_catalog;
use sakanacode_core::providers::{Account, Quota};
use sakanacode_core::session::client::Conversation;
use sakanacode_core::session::store::SessionStore;
use sakanacode_core::session::OpenSessionError;
use tokio::sync::{mpsc, oneshot};

use super::app::picker::ProviderModels;
use super::app::{App, Block, Request};
use super::notice::Notice;
use super::onboarding;
use super::program_resume;
use super::progress;
use super::render::{draw_exit_frame, draw_frame, Screen};
use super::session_picker;
use super::status::{self, Status};
use super::terminal::{AltScreen, RawGuard, TerminalGuard};
use super::theme;
use crate::cli::{self, PermissionMode};
use crate::spawn::{self, ClientSettings};

/// The session's moving parts, owned in one place so the lifecycle steps
/// below are METHODS instead of a 190-line loop juggling locals. The
/// respawn sequence in particular exists once ([`Runtime::respawn_with`])
/// instead of copied into the login and mode-change arms.
struct Runtime {
    app: App,
    convo: Conversation,
    screen: Screen,
    /// The alternate screen while the Ctrl+O view is open.
    alt: Option<AltScreen>,
    guard: RawGuard,
    input: super::input::InputHandle,
    term_rx: mpsc::UnboundedReceiver<CtEvent>,
    /// Model discovery's one answer; `None` once it has arrived or failed.
    models_rx: Option<oneshot::Receiver<Vec<String>>>,
    /// Requests for other accounts while the grouped picker is open.
    provider_models: tokio::task::JoinSet<(Account, ProviderModels)>,
    /// Background self-update reports (see [`crate::update::spawn_background`]);
    /// `None` once the update task has ended, or never started.
    update_rx: Option<mpsc::Receiver<crate::update::Status>>,
    /// The answer to a `/usage` in flight.
    quota_rx: Option<oneshot::Receiver<Quota>>,
    tick: tokio::time::Interval,
    /// Interactive drag-resize delivers a burst of Resize events, and every
    /// intermediate width would erase-and-repaint the tail. Hold repaints
    /// until the size has been stable for a beat, so one drag costs one
    /// repaint (Codex debounces its reflow the same way).
    resize_hold: Option<std::time::Instant>,
    cwd: PathBuf,
    /// `dir (branch)` for the selector's title row.
    workspace_label: String,
    allow_network: bool,
    engine: spawn::EngineChoice,
    /// The session index every (re)spawn registers in and the selector lists.
    store: Arc<SessionStore>,
    /// The session, mode and provider in the terminal's resume command (OSC 7577).
    advertised: Option<(String, PermissionMode, Account)>,
    /// A message each time the process continues after a stop; `None` once
    /// the channel has closed.
    continued_rx: Option<mpsc::Receiver<()>>,
}

/// What a pick from the selector means for the running session.
#[derive(Debug, PartialEq, Eq)]
enum Resumption {
    /// The pick IS the running session. Nothing to do, and everything to
    /// lose: replaying it would print every turn a second time, under the
    /// copy already in the terminal's scrollback.
    AlreadyHere,
    /// Reopen another session.
    Switch(String),
    /// Leave the running session alone.
    Stay,
    /// Close the app.
    Quit,
}

/// Read a pick against the session already running.
fn resumption(picked: session_picker::Picked, current: &str) -> Resumption {
    match picked {
        session_picker::Picked::Session(id) if id == current => Resumption::AlreadyHere,
        session_picker::Picked::Session(id) => Resumption::Switch(id),
        session_picker::Picked::Cancelled => Resumption::Stay,
        session_picker::Picked::Quit => Resumption::Quit,
    }
}

/// How one pass of the event loop left the session.
enum Flow {
    Continue,
    Quit,
}

impl Runtime {
    const RESIZE_HOLD: Duration = Duration::from_millis(120);

    /// One frame: the Ctrl+O view on the alternate screen while it is open,
    /// else the chat.
    ///
    /// The chat's committed rows are only printed by its own frames, so the
    /// rows a turn commits under the view wait in the transcript and print,
    /// in order, on the first frame after it closes.
    fn draw(&mut self) -> Result<()> {
        match (self.app.tool_view_open(), self.alt.is_some()) {
            (true, false) => {
                // The `/resume` move: the tail leaves with the screen and is
                // repainted from the same row when the chat comes back.
                self.screen.erase_tail(&mut std::io::stdout().lock())?;
                self.alt = Some(AltScreen::enter()?);
            }
            (false, true) => self.close_alt(),
            _ => {}
        }
        match &mut self.alt {
            Some(alt) => {
                let app = &mut self.app;
                alt.draw(|frame| {
                    let area = frame.area();
                    app.render_tool_view(area, frame.buffer_mut());
                })
            }
            None => self.draw_if_ready(),
        }
    }

    /// Back to the main screen; the next chat frame repaints the tail.
    fn close_alt(&mut self) {
        self.alt = None;
        self.screen.reset();
    }

    /// One chat frame, unless a resize debounce is holding repaints.
    fn draw_if_ready(&mut self) -> Result<()> {
        match self.resize_hold {
            Some(until) if std::time::Instant::now() < until => Ok(()),
            _ => {
                self.resize_hold = None;
                draw_frame(
                    &mut self.app,
                    &mut self.screen,
                    &mut std::io::stdout().lock(),
                )
            }
        }
    }

    /// Wait for the next event and fold it; then drain whatever the core has
    /// already queued, so a token burst costs ONE repaint instead of one per
    /// token (the flood shows as tearing mid-stream).
    async fn pump(&mut self) -> Flow {
        // Middleware publishes commands asynchronously after the session
        // starts. Refresh before handling input so a completed list is
        // available to both the palette and command dispatch.
        self.app.set_ext_cmds(self.convo.ext_cmds());
        tokio::select! {
            maybe_term = self.term_rx.recv() => match maybe_term {
                Some(ev) => {
                    if matches!(ev, CtEvent::Resize(..)) {
                        self.resize_hold =
                            Some(std::time::Instant::now() + Self::RESIZE_HOLD);
                    }
                    self.app.on_term_event(ev);
                }
                None => return Flow::Quit, // input thread ended
            },
            maybe_core = self.convo.next_event() => match maybe_core {
                Some(ev) => self.app.on_core_event(ev),
                None => return Flow::Quit, // session gone
            },
            models = async { self.models_rx.as_mut().expect("guarded").await },
                if self.models_rx.is_some() =>
            {
                self.models_rx = None;
                if let Ok(models) = models {
                    let saved = crate::prefs::load_for(self.app.account).model;
                    self.app.set_known_models(models, saved.as_deref());
                }
            },
            result = self.provider_models.join_next(), if !self.provider_models.is_empty() => {
                if let Some(Ok((account, models))) = result {
                    self.app.show_provider_models(account, models, false);
                }
            },
            maybe_update = async { self.update_rx.as_mut().expect("guarded").recv().await },
                if self.update_rx.is_some() => match maybe_update {
                Some(status) => self.app.set_update(status),
                None => self.update_rx = None,
            },
            quota = async { self.quota_rx.as_mut().expect("guarded").await },
                if self.quota_rx.is_some() =>
            {
                self.quota_rx = None;
                // The task always answers; a dropped sender is a panic there.
                if let Ok(quota) = quota {
                    self.app.show_usage(quota);
                }
            },
            continued = async { self.continued_rx.as_mut().expect("guarded").recv().await },
                if self.continued_rx.is_some() => match continued {
                // Whatever the terminal holds now, it may not be ours.
                Some(()) => self.advertised = None,
                None => self.continued_rx = None,
            },
            _ = self.tick.tick() => self.app.on_tick(),
        }
        self.drain_core_events().await
    }

    /// Each `next_event()` poll acts as a try-recv — the ready() arm wins as
    /// soon as the queue is empty, and the batch is folded into one repaint
    /// at the loop top.
    async fn drain_core_events(&mut self) -> Flow {
        for _ in 0..64 {
            tokio::select! {
                biased;
                maybe_core = self.convo.next_event() => match maybe_core {
                    Some(ev) => self.app.on_core_event(ev),
                    None => return Flow::Quit,
                },
                _ = std::future::ready(()) => break,
            }
        }
        Flow::Continue
    }

    /// Do what the app asked for; each of these needs the terminal or the
    /// conversation, which this loop owns.
    async fn handle(&mut self, request: Request) -> Result<()> {
        match request {
            // A permission-mode change or a `/model` pick: rebuild the
            // conversation, keeping the session id so the transcript context
            // carries over.
            Request::Restart => {
                self.respawn_with(self.client()?).await?;
            }
            Request::Login => {
                self.login(onboarding::Entry::Login(self.app.account))
                    .await?;
            }
            Request::DiscoverProviders => {
                self.provider_models = tokio::task::JoinSet::new();
                self.discover_others(None);
            }
            Request::RetryModels(account) => self.discover(account),
            Request::ProviderLogin(account) => {
                self.login(onboarding::Entry::Provider(account)).await?
            }
            Request::SelectModel(account, model) => {
                self.select_model(account, model).await;
            }
            Request::SwitchProvider(account, model, effort) => {
                self.switch_provider(account, model, effort).await?;
            }
            Request::Clear => self.clear()?,
            Request::Resume => self.resume().await?,
            Request::Fork => self.fork().await?,
            Request::Edit(seed) => self.edit(&seed)?,
            // A second `/usage` while one is in flight is answered by the first.
            Request::Usage => {
                if self.quota_rx.is_none() {
                    self.quota_rx = Some(super::spawn_quota_query(self.app.account));
                }
            }
        }
        Ok(())
    }

    fn discover_others(&mut self, signed_in: Option<Account>) {
        for account in Account::all() {
            if account != self.app.account && Some(account) != signed_in {
                self.discover(account);
            }
        }
    }

    fn discover(&mut self, account: Account) {
        let Some(key) = account.api_key() else {
            self.app
                .show_provider_models(account, ProviderModels::SignedOut, false);
            return;
        };
        self.app
            .show_provider_models(account, ProviderModels::Loading, false);
        self.provider_models.spawn(async move {
            let state = match model_catalog::refresh_for(account, &key).await {
                Ok(models) if models.is_empty() => {
                    ProviderModels::Failed("No models available".into())
                }
                Ok(models) => ProviderModels::Ready(models),
                Err(LlmError::Http { status: 401, .. }) => ProviderModels::SignedOut,
                Err(_) => ProviderModels::Failed("Could not load models".into()),
            };
            (account, state)
        });
    }

    async fn select_model(&mut self, account: Account, model: String) {
        let Some(key) = account.api_key() else {
            self.app.note(format!(
                "· Sign in to {} with /login first",
                account.provider().display_name()
            ));
            return;
        };
        let known = model_catalog::model_ids_for(account);
        if !known.contains(&model) || account.provider().requires_model_discovery() {
            match model_catalog::refresh_for(account, &key).await {
                Ok(models) if models.contains(&model) => {}
                Ok(_) => {
                    self.app.note(format!(
                        "· Model {model} unavailable on {}",
                        account.provider().display_name()
                    ));
                    return;
                }
                Err(error) => {
                    // A remote error body can echo credentials.
                    let reason = if matches!(error, LlmError::Http { status: 401, .. }) {
                        "Sign in again with /login"
                    } else {
                        "Retry with /model"
                    };
                    self.app.note(format!(
                        "· Could not load models for {}. {reason}",
                        account.provider().display_name()
                    ));
                    return;
                }
            }
        }
        self.app.select_model(account, model);
    }

    async fn switch_provider(
        &mut self,
        account: Account,
        model: String,
        effort: Option<String>,
    ) -> Result<()> {
        let settings = ClientSettings {
            account,
            model,
            effort,
            model_named: false,
            web_search: self.app.client_settings().web_search,
        };
        let models = model_catalog::model_ids_for(account);
        if !models.contains(&settings.model) {
            self.app
                .note("· The selected model is no longer available".into());
            return Ok(());
        }
        let client = match super::client(&settings) {
            Ok(client) => client,
            Err(error) => {
                self.app
                    .note(format!("· Could not switch provider: {error:#}"));
                return Ok(());
            }
        };

        // Only move the session's provider once we've reacquired its lock.
        // If that fails, never present the old transcript over a fresh chat.
        self.reopen_current(client).await?;
        if let Err(error) =
            crate::sessions::record_provider(&self.cwd, self.convo.session_id(), account)
        {
            self.reopen_current(self.client()?).await?;
            self.app
                .note(format!("· Could not switch provider: {error:#}"));
            return Ok(());
        }
        self.provider_models = tokio::task::JoinSet::new();
        self.models_rx = None;
        self.quota_rx = None;
        let saved = crate::prefs::save_switch(account, &settings.model, settings.effort.as_deref());
        self.app.apply_provider(settings, models);
        if let Err(error) = saved {
            self.app.note(format!(
                "· Provider switched, but saving the default failed: {error:#}"
            ));
        }
        Ok(())
    }

    /// Sign in from `/login` or the selected provider's row in `/model`.
    async fn login(&mut self, entry: onboarding::Entry) -> Result<()> {
        // An earlier lookup must not overwrite a replacement key's catalog.
        self.provider_models.shutdown().await;
        self.screen.erase_tail(&mut std::io::stdout().lock())?;
        let stored = {
            // The alt-screen guard restores raw mode on drop, so the inline
            // surface has to re-enter it below.
            let mut guard = TerminalGuard::new()?;
            status::set(Status::SignIn);
            onboarding::run(&mut guard, &mut self.term_rx, entry, None).await
        };
        self.guard.resume()?;
        self.screen.reset();
        // Cancelled: the stored key and the session stay as they were.
        let Some(signed_in) = stored? else {
            return Ok(());
        };
        let account = signed_in.account;
        if account != self.app.account {
            self.app.note(format!(
                "· Connected to {}. Select a model to switch.",
                account.provider().display_name()
            ));
            if let Some(models) = signed_in.models {
                self.app
                    .show_provider_models(account, ProviderModels::Ready(models), true);
            } else {
                self.app
                    .show_provider_models(account, ProviderModels::Loading, true);
                self.discover(account);
            }
            self.discover_others(Some(account));
        } else {
            let client = match self.client() {
                Ok(client) => client,
                // Keep the old session if the saved key is unusable.
                Err(e) => {
                    self.app.note(format!(
                        "· Sign-in saved a key, but it can't be used: {e:#}"
                    ));
                    return Ok(());
                }
            };
            self.respawn_with(client).await?;
            if let Some(models) = signed_in.models {
                self.models_rx = None;
                self.app
                    .set_known_models(models, crate::prefs::load_for(account).model.as_deref());
            } else {
                self.models_rx = Some(super::spawn_model_discovery(account));
            }
            self.app.note(format!(
                "· Signed in to {} — the session reconnected",
                account.provider().display_name()
            ));
        }
        if let Some(credit) = &signed_in.promotion_credit {
            self.app
                .note(format!("· {}", credit.grant_message(&TimeZone::system())));
        }
        if let Some(note) = super::app::env_key_note(account) {
            self.app.note(format!("· {note}"));
        }
        Ok(())
    }

    /// `/clear`, Codex semantics: hard-wipe the terminal — visible screen AND
    /// scrollback — and start a NEW chat under a fresh session id. The app
    /// already reset its transcript to the banner; the wipe homes the cursor
    /// and forgets the painted state, so the next draw flushes that banner as
    /// the fresh header from the top row.
    fn clear(&mut self) -> Result<()> {
        self.screen.hard_clear(&mut std::io::stdout().lock())?;
        let convo = self.spawn(self.client()?);
        crate::sessions::record_provider(&self.cwd, convo.session_id(), self.app.account)?;
        self.convo = convo;
        self.app.set_session_id(self.convo.session_id().to_string());
        self.app.rebind(self.convo.submitter());
        Ok(())
    }

    /// `/edit` and Ctrl-G: suspend the TUI, open `$VISUAL` or `$EDITOR` on a
    /// temporary file, and write the saved text back into the composer.
    ///
    /// Nothing is sent here: the composer is the user's prompt, and Enter is
    /// what sends it.
    fn edit(&mut self, seed: &str) -> Result<()> {
        self.screen.erase_tail(&mut std::io::stdout().lock())?;
        self.input.pause();
        super::terminal::restore();
        let outcome = super::editor::open_editor(seed);
        let resume_res = self.guard.resume();
        // Drain any key release that arrived before the input thread parked.
        while self.term_rx.try_recv().is_ok() {}
        self.input.resume();
        self.screen.reset();
        resume_res?;
        match outcome {
            super::editor::Outcome::Edited(text) => self.app.set_composer(text),
            super::editor::Outcome::Aborted(note) => self.app.note(note),
        }
        Ok(())
    }

    /// `/resume`: hand the whole screen to the session selector, then reopen
    /// whatever it returns.
    ///
    /// The selector is full-screen (choosing a conversation is its own task,
    /// not a dropdown over the one you are reading), so the inline surface
    /// steps aside exactly as it does for `/login` — except this flow borrows
    /// an alternate screen, so the picker never lands in real scrollback.
    async fn resume(&mut self) -> Result<()> {
        let sessions =
            crate::sessions::list_sessions_for(&self.store, self.app.cwd(), self.app.account);
        if sessions.is_empty() {
            self.app
                .note("· No past sessions in this workspace yet".to_string());
            return Ok(());
        }
        // Wipe the tail before the alt screen takes over: left in place, the
        // composer and status line would stay behind as dead scrollback
        // under a UI that has moved on.
        self.screen.erase_tail(&mut std::io::stdout().lock())?;
        let picked = {
            // The alt-screen guard restores raw mode on drop, so the inline
            // surface has to re-enter it below.
            let mut guard = TerminalGuard::new()?;
            session_picker::run(
                &mut guard,
                &mut self.term_rx,
                sessions,
                Some(self.convo.session_id().to_string()),
                session_picker::Context::InSession,
                &self.workspace_label,
            )
            .await
        };
        self.guard.resume()?;
        self.screen.reset();
        match resumption(picked?, self.convo.session_id()) {
            Resumption::AlreadyHere => {
                self.app.note("· Already on this session".to_string());
            }
            // Switching conversations REPLACES what is on screen, so wipe the
            // terminal the way `/clear` does and let the replay flush from a
            // clean top row. Without the wipe the two conversations run
            // together in the scrollback with only a note between them.
            // Opened before the current one closes, so a session held by
            // another process leaves this one untouched.
            Resumption::Switch(id) => match self.respawn(self.client()?, id.clone()) {
                Ok(convo) => {
                    self.screen.hard_clear(&mut std::io::stdout().lock())?;
                    std::mem::replace(&mut self.convo, convo).shutdown().await;
                    self.app.rebind(self.convo.submitter());
                    self.app.show_resumed_session(id);
                }
                Err(in_use) => self.app.note(format!("· {in_use}")),
            },
            Resumption::Stay => {}
            Resumption::Quit => self.app.should_quit = true,
        }
        Ok(())
    }

    /// `/fork`: copy the conversation into a new session and carry on there.
    /// The screen already shows that conversation, so nothing is repainted.
    async fn fork(&mut self) -> Result<()> {
        let client = self.client()?;
        let forked = crate::sessions::fork_session(&self.store, &self.cwd, self.convo.session_id())
            .and_then(|id| Ok(self.respawn(client, id)?));
        match forked {
            Ok(convo) => {
                std::mem::replace(&mut self.convo, convo).shutdown().await;
                self.app.rebind(self.convo.submitter());
                self.app
                    .show_forked_session(self.convo.session_id().to_string());
            }
            Err(e) => self
                .app
                .note(format!("· Could not fork the session: {e:#}")),
        }
        Ok(())
    }

    /// The client for the next conversation, from the app's current settings.
    fn client(&self) -> Result<LlmClient> {
        super::client(&self.app.client_settings())
    }

    /// A fresh conversation under the app's current mode.
    fn spawn(&self, client: LlmClient) -> Conversation {
        spawn::spawn(
            client,
            &self.cwd,
            self.app.mode(),
            self.allow_network,
            self.engine.builder.clone(),
            Arc::clone(&self.store),
        )
    }

    /// Reopen `session_id` under the app's current mode.
    fn respawn(
        &self,
        client: LlmClient,
        session_id: String,
    ) -> Result<Conversation, OpenSessionError> {
        spawn::respawn(
            client,
            &self.cwd,
            self.app.mode(),
            self.allow_network,
            self.engine.builder.clone(),
            session_id,
            Arc::clone(&self.store),
        )
    }

    /// Reopen the same transcript with a replacement client.
    async fn reopen_current(&mut self, client: LlmClient) -> Result<(), OpenSessionError> {
        // The old conversation holds the session lock until shutdown completes.
        self.convo.shutdown().await;
        self.convo = self.respawn(client, self.convo.session_id().to_owned())?;
        self.app.rebind(self.convo.submitter());
        Ok(())
    }

    /// Reconnect on the same provider, falling back if another process took the session.
    async fn respawn_with(&mut self, client: LlmClient) -> Result<()> {
        if let Err(in_use) = self.reopen_current(client.clone()).await {
            self.app
                .note(format!("· {in_use}; continuing in a new session"));
            self.convo = self.spawn(client);
            crate::sessions::record_provider(&self.cwd, self.convo.session_id(), self.app.account)?;
            self.app.set_session_id(self.convo.session_id().to_string());
            self.app.rebind(self.convo.submitter());
        }
        Ok(())
    }

    /// Keep the terminal's resume command on the running session, mode and provider.
    fn advertise_resume(&mut self) {
        let mode = self.app.mode();
        let wanted = self
            .app
            .resumable_session()
            .map(|id| (id, mode, self.app.account));
        let held = self.advertised.as_ref();
        if wanted == held.map(|(id, mode, account)| (id.as_str(), *mode, *account)) {
            return;
        }
        match wanted.and_then(|(id, mode, _)| self.resume_command(id, mode)) {
            Some(argv) => program_resume::advertise(&argv),
            None => program_resume::withdraw(),
        }
        self.advertised = wanted.map(|(id, mode, account)| (id.to_owned(), mode, account));
    }

    /// The command that reopens `session_id` here under `mode`. Paths are
    /// absolute: the terminal runs it from wherever it restarts, with
    /// whatever `PATH` it has then.
    fn resume_command(&self, session_id: &str, mode: PermissionMode) -> Option<Vec<String>> {
        let program = std::path::absolute(crate::update::relaunch_program()?).ok()?;
        let cwd = std::path::absolute(&self.cwd).ok()?;
        let engine = match self.engine.label.as_str() {
            "builtin" => None,
            manifest => Some(std::path::absolute(manifest).ok()?),
        };
        let args = cli::resume_args(
            session_id,
            &cwd,
            engine.as_deref(),
            mode,
            self.allow_network,
            self.app.client_settings().web_search.unwrap_or(true),
        );
        let mut argv = vec![program.to_str()?.to_owned()];
        argv.extend(["--provider".to_string(), self.app.account.id().to_string()]);
        argv.extend(args?);
        Some(argv)
    }

    /// The event loop, until a quit or an error.
    async fn event_loop(&mut self) -> Result<()> {
        loop {
            if self.app.should_quit {
                return Ok(());
            }
            self.draw()?;
            progress::set(self.app.is_busy());
            status::set(self.app.status());
            self.advertise_resume();
            if matches!(self.pump().await, Flow::Quit) {
                return Ok(());
            }
            while let Some(request) = self.app.take_request() {
                self.handle(request).await?;
            }
        }
    }

    /// The exit frame (the loop's draw sits at its TOP, so blocks committed
    /// on the quitting event flush here), then the terminal restore.
    /// Best-effort: a dying stdout must not skip the restore. Returns the
    /// app for the exit notes.
    fn shutdown(mut self) -> App {
        if self.alt.is_some() {
            self.close_alt();
        }
        let _ = draw_exit_frame(
            &mut self.app,
            &mut self.screen,
            &mut std::io::stdout().lock(),
        );
        drop(self.convo);
        drop(self.guard);
        self.app
    }
}

/// The session event loop.
///
/// The chat itself never touches the alternate screen — onboarding still
/// borrows one (a short, genuinely full-screen flow) and drops it before
/// this loop starts, and the Ctrl+O view borrows one the loop keeps running
/// under. Every flow that takes the screen erases the tail first.
pub(super) async fn run(
    cwd: PathBuf,
    mode: PermissionMode,
    allow_network: bool,
    mut settings: ClientSettings,
    engine: Option<String>,
    resume: super::Resume,
    store: Arc<SessionStore>,
) -> Result<()> {
    // First, so the least type-ahead is lost to the terminal query.
    theme::init();
    let startup_account = settings.account;
    let ready_client = super::client(&settings).ok();
    // Before raw mode, like onboarding: a broken engine is an error in the
    // user's shell, and the wasm compile cost is paid here rather than
    // behind a repainting tail.
    let engine = spawn::resolve_engine(engine.as_deref(), &cwd)?;
    let middleware_notes = super::middleware_notes(&cwd);
    let workspace_label = super::app::workspace_label(&cwd);

    let (term_tx, mut term_rx) = mpsc::unbounded_channel::<CtEvent>();
    let mut input: Option<super::input::InputHandle> = None;

    // No key: onboarding runs on the alt screen, and the guard is dropped
    // before the inline surface starts, so the sign-in never lands in the
    // shell's scrollback.
    let mut initial_error = None;
    let mut initial_models = None;
    let mut ready = ready_client;
    if ready.is_some() {
        match settings.discover_required_models().await {
            Ok(models) => initial_models = models,
            Err(error)
                if matches!(
                    error.downcast_ref::<LlmError>(),
                    Some(LlmError::Http { status: 401, .. })
                ) =>
            {
                initial_error =
                    Some("The provider rejected this API key. Sign in again.".to_string());
                ready = None;
            }
            Err(error) => return Err(error),
        }
    }
    let (client, onboarded) = if let Some(client) = ready {
        (client, None)
    } else {
        let mut guard = TerminalGuard::new()?;
        input = Some(super::input::spawn_thread(term_tx.clone()));
        status::set(Status::SignIn);
        let Some(mut signed_in) = onboarding::run(
            &mut guard,
            &mut term_rx,
            onboarding::Entry::Launch(settings.account),
            initial_error,
        )
        .await?
        else {
            return Ok(());
        };
        if startup_account != signed_in.account {
            let account = signed_in.account;
            let saved = crate::prefs::load_for(account);
            settings.account = account;
            settings.model = crate::unnamed_model(
                saved.model.as_deref(),
                &model_catalog::model_ids_for(account),
            );
            settings.effort =
                crate::resolve_effort(account.provider(), &settings.model, saved.reasoning_effort);
            settings.model_named = false;
        }
        initial_models = signed_in.models.take();
        if let Some(models) = &initial_models {
            settings.apply_required_models(models)?;
        }
        let client = super::client(&settings)?;
        (client, Some(signed_in))
    };
    let client = settings.configure(client);

    // `resume` with no id: the selector runs BEFORE anything is spawned, on
    // its own screen, so the first thing the user sees is the list — not a
    // chat UI with a list stuck inside it.
    let resume = match resume {
        super::Resume::Pick => {
            let sessions = crate::sessions::list_sessions_for(&store, &cwd, settings.account);
            if sessions.is_empty() {
                eprintln!(
                    "sakana: no past sessions in {} — starting a new one",
                    cwd.display()
                );
                super::Resume::Fresh
            } else {
                let mut picker_guard = TerminalGuard::new()?;
                input.get_or_insert_with(|| super::input::spawn_thread(term_tx.clone()));
                let picked = session_picker::run(
                    &mut picker_guard,
                    &mut term_rx,
                    sessions,
                    None,
                    session_picker::Context::Launch,
                    &workspace_label,
                )
                .await;
                drop(picker_guard);
                match picked? {
                    session_picker::Picked::Session(id) => super::Resume::Session(id),
                    session_picker::Picked::Cancelled => super::Resume::Fresh,
                    session_picker::Picked::Quit => return Ok(()),
                }
            }
        }
        other => other,
    };

    // Past the engine check and sign-in, so a launch that ends there leaves
    // no copy behind to be the next `resume --last`.
    let resume = match resume {
        super::Resume::Fork(source) => {
            super::Resume::Session(crate::sessions::fork_session(&store, &cwd, &source)?)
        }
        other => other,
    };

    // Spawn before raw mode: a trust question is ordinary terminal input, and
    // the input reader started by onboarding or the picker must not take it.
    if let Some(input) = &input {
        input.pause();
    }
    // A named resume binds its session at spawn, exactly like the respawn
    // `/resume` performs later; everything else starts fresh.
    let convo = match &resume {
        super::Resume::Session(id) => spawn::respawn_with_trust(
            client,
            &cwd,
            mode,
            allow_network,
            engine.builder.clone(),
            id,
            Arc::clone(&store),
        ),
        _ => spawn::spawn_with_trust(
            client,
            &cwd,
            mode,
            allow_network,
            engine.builder.clone(),
            Arc::clone(&store),
        ),
    };
    if let Some(input) = &input {
        input.resume();
    }
    let convo = convo?;
    let session_id = convo.session_id().to_string();
    if matches!(resume, super::Resume::Fresh) || settings.account != startup_account {
        crate::sessions::record_provider(&cwd, &session_id, settings.account)?;
    }

    // Raw mode WITHOUT the alternate screen; restored on drop and panic.
    let guard = RawGuard::new()?;
    let input = input.unwrap_or_else(|| super::input::spawn_thread(term_tx.clone()));

    let mut app = App::new(
        convo.submitter(),
        cwd.clone(),
        mode,
        session_id.clone(),
        allow_network,
        settings,
        Arc::clone(&store),
    );
    // Before the notes below: the replay resets the transcript, so anything
    // committed first would be wiped.
    if matches!(resume, super::Resume::Session(_)) {
        app.show_resumed_session(session_id);
    }
    if app.account != startup_account {
        if let Err(error) = crate::prefs::select_provider(app.account) {
            app.note(format!(
                "· Provider switched, but saving the default failed: {error:#}"
            ));
        }
    }
    // Once, under the banner, and for workspace-write whatever the mode:
    // Shift+Tab reaches it from any other, and the notice is not said again.
    let policy = spawn::policy_for(PermissionMode::WorkspaceWrite, &cwd, allow_network);
    if let Some(warning) = sakanacode_core::sandbox::warning(&policy) {
        app.commit(Block::Notice(Notice::sandbox(warning)));
    }
    if let Some(signed_in) = onboarded {
        if let Some(store) = signed_in.store {
            app.note(format!("· Signed in — key saved to {store}"));
        }
        if let Some(credit) = &signed_in.promotion_credit {
            app.note(format!("· {}", credit.grant_message(&TimeZone::system())));
        }
    }
    if engine.label != "builtin" {
        app.note(format!("· Engine: {}", engine.label));
    }
    for note in &middleware_notes {
        app.note(note.clone());
    }

    let models_rx = if let Some(models) = initial_models {
        app.set_known_models(models, crate::prefs::load_for(app.account).model.as_deref());
        None
    } else {
        Some(super::spawn_model_discovery(app.account))
    };
    let mut rt = Runtime {
        app,
        convo,
        screen: Screen::new(),
        alt: None,
        guard,
        input,
        term_rx,
        models_rx,
        provider_models: tokio::task::JoinSet::new(),
        update_rx: Some(crate::update::spawn_background()),
        quota_rx: None,
        tick: tokio::time::interval(Duration::from_millis(90)),
        resize_hold: None,
        advertised: None,
        continued_rx: Some(program_resume::continued()),
        cwd,
        workspace_label,
        allow_network,
        engine,
        store,
    };

    let outcome = rt.event_loop().await;

    // A quit the user asked for retires the command. A lost terminal or a
    // signal is what it is kept for.
    if rt.app.should_quit && rt.advertised.is_some() {
        program_resume::withdraw();
    }
    // After an error too, so it prints under the transcript instead of over
    // a composer left on screen.
    let mut app = rt.shutdown();
    for note in app.take_exit_notes() {
        eprintln!("{note}");
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Re-picking the session already running is a no-op, not a replay.
    ///
    /// The current session is normally the most recently updated, so it is
    /// the picker's default selection — Enter on it used to print the whole
    /// conversation a second time, under the copy already in the terminal's
    /// scrollback, which no erase can take back.
    #[test]
    fn re_picking_the_running_session_changes_nothing() {
        use session_picker::Picked;
        assert_eq!(
            resumption(Picked::Session("live".into()), "live"),
            Resumption::AlreadyHere
        );
        assert_eq!(
            resumption(Picked::Session("other".into()), "live"),
            Resumption::Switch("other".into())
        );
        assert_eq!(resumption(Picked::Cancelled, "live"), Resumption::Stay);
        assert_eq!(resumption(Picked::Quit, "live"), Resumption::Quit);
    }
}
