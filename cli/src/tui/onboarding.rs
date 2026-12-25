//! Sign in at launch, from `/login`, or for another provider in `/model`.
//!
//! Key events fold into the [`Onboarding`] state machine, which
//! answers with an [`Action`]; the [`run`] loop performs the IO — loopback
//! bind, browser open, abortable wait, validation and storage. That split keeps
//! every transition testable without a terminal or a stored key.

use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;

use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use sakanacode_core::credentials::KeyStore;
use sakanacode_core::login;
use sakanacode_core::providers::{Account, Provider};
use tokio::sync::mpsc;

use super::banner;
use super::fish;
use super::session_picker::Context;
use super::terminal::TerminalGuard;
use super::theme;
use super::ui;
use crate::promotion_credit::PromotionCredit;

/// The command that opened the sign-in screen.
#[derive(Clone, Copy, Debug)]
pub(super) enum Entry {
    /// Startup uses the configured provider, including when retrying a key.
    Launch(Account),
    /// `/login` starts with Console when available.
    Login(Account),
    /// `/model` opens the provider list on the first signed-out account.
    Provider(Account),
}

impl Entry {
    fn initial(self) -> Account {
        match self {
            Self::Login(_) if Account::default_account().is_console() => Account::default_account(),
            Self::Launch(account) | Self::Login(account) | Self::Provider(account) => account,
        }
    }
}

/// The provider's position in the sign-in menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Menu {
    Direct,
    Main,
    Additional,
}

/// Only the credential source is retained while the provider list is visible.
enum KeySource {
    Environment,
    Saved,
    Missing,
}

/// The screen being shown.
enum Screen {
    Pick {
        selected: usize,
    },
    More {
        selected: usize,
        options: Vec<(Account, KeySource)>,
    },
    Browser {
        url: String,
    },
    Manual {
        input: String,
    },
    Existing,
    EnvOverride,
    Checking {
        existing: bool,
    },
}

impl Screen {
    fn more(selected: usize) -> Self {
        // Read the vault once on opening the list, never on the animation tick.
        let options = additional_providers()
            .map(|account| {
                let status = if account.provider().api_key_from_env().is_some() {
                    KeySource::Environment
                } else if account.load_api_key().is_some() {
                    KeySource::Saved
                } else {
                    KeySource::Missing
                };
                (account, status)
            })
            .collect();
        Self::More { selected, options }
    }

    fn first(has_browser_login: bool) -> Self {
        if has_browser_login {
            Self::Pick { selected: 0 }
        } else {
            Self::Manual {
                input: String::new(),
            }
        }
    }
}

/// IO a transition asks [`run`] to perform.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Bind the loopback, open the browser, start the wait.
    StartBrowser,
    /// Cancel the pending browser callback or model discovery.
    CancelWait,
    OpenProvider(Account),
    ReplaceKey(Account),
    BackToProviders,
    UseExisting,
    /// Check this key before saving it.
    StoreKey {
        key: String,
        promotion_credit: Option<PromotionCredit>,
    },
    SignedIn(SignedIn),
    /// Leave without signing in.
    Quit,
}

/// A completed sign-in and the models offered by the verified key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedIn {
    pub account: Account,
    /// Absent when the user continued with an existing key.
    pub store: Option<KeyStore>,
    pub models: Option<Vec<String>>,
    pub promotion_credit: Option<PromotionCredit>,
}

/// The onboarding state machine: current screen plus a sticky error line.
struct Onboarding<'a> {
    screen: Screen,
    provider: &'a Provider,
    console: Option<Cow<'a, str>>,
    key_url: Option<String>,
    error: Option<String>,
    /// The drifting fish's position; cruised by the run loop's tick.
    swim: fish::Swim,
    /// Last rendered width; sizes the fish's roam on the next tick.
    last_width: u16,
    /// Where the screen was opened from: Esc on the first screen ends the app at
    /// launch (`quit`) and returns to the chat from `/login` (`cancel`).
    context: Context,
    menu: Menu,
}

// ── transitions ──

impl<'a> Onboarding<'a> {
    fn new(context: Context, provider: &'a Provider) -> Self {
        let console = provider.sakana_console_url();
        let key_url = provider
            .api_key_url()
            .map(str::to_owned)
            .or_else(|| console.as_ref().map(|url| format!("{url}/api-keys")));
        Self {
            screen: Screen::first(console.is_some()),
            provider,
            console,
            key_url,
            error: None,
            swim: fish::Swim::default(),
            last_width: 80,
            context,
            menu: Menu::Direct,
        }
    }

    fn menu_for(entry: Entry, account: Account) -> Onboarding<'static> {
        let context = match entry {
            Entry::Launch(_) => Context::Launch,
            Entry::Login(_) | Entry::Provider(_) => Context::InSession,
        };
        let mut ob = Onboarding::new(context, account.provider());
        if account.is_console() && additional_providers().next().is_some() {
            ob.menu = Menu::Main;
        } else if !account.is_console() {
            ob.menu = Menu::Additional;
        }
        ob
    }

    fn provider_list(entry: Entry, focus: Account) -> Onboarding<'static> {
        let mut ob = Self::menu_for(entry, Account::default_account());
        if matches!(entry, Entry::Provider(_)) || ob.menu != Menu::Main {
            ob.menu = Menu::Direct;
        }
        let selected = additional_providers().position(|a| a == focus).unwrap_or(0);
        ob.screen = Screen::more(selected);
        ob
    }

    fn for_account(entry: Entry, account: Account, error: Option<String>) -> Onboarding<'static> {
        let mut ob = Self::menu_for(entry, account);
        if let Some(error) = error {
            ob.fail(error);
        } else if ob.context == Context::Launch && account.api_key().is_some() {
            ob.screen = Screen::Existing;
        } else if ob.console.is_none() && ob.provider.api_key_from_env().is_some() {
            ob.screen = Screen::EnvOverride;
        } else if ob.console.is_some() && crate::browser_unavailable() {
            ob.screen = Screen::Pick { selected: 1 };
        }
        ob
    }

    fn leave(&self) -> Action {
        if self.menu == Menu::Additional {
            Action::BackToProviders
        } else {
            Action::Quit
        }
    }

    /// Show the browser-wait screen for `url`.
    fn browser(&mut self, url: String) {
        self.error = None;
        self.screen = Screen::Browser { url };
    }

    /// Report a failed step and return to the first screen.
    fn fail(&mut self, message: String) {
        self.error = Some(message);
        self.screen = if self.provider.api_key_from_env().is_some()
            && (self.console.is_none() || self.context == Context::Launch)
        {
            Screen::EnvOverride
        } else {
            Screen::first(self.console.is_some())
        };
    }

    fn on_term_event(&mut self, ev: CtEvent) -> Option<Action> {
        match ev {
            // Press only: Kitty-protocol terminals also send Release/Repeat.
            CtEvent::Key(k) if k.kind == KeyEventKind::Press => self.on_key(k),
            CtEvent::Paste(s) => {
                if let Screen::Manual { input } = &mut self.screen {
                    input.push_str(&s);
                }
                None
            }
            _ => None,
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        // Ctrl+C leaves from anywhere; Esc means "one level up" per screen.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Some(Action::Quit);
        }
        match &mut self.screen {
            Screen::Existing | Screen::EnvOverride if key.code == KeyCode::Esc => {
                Some(self.leave())
            }
            Screen::Existing if key.code == KeyCode::Enter => Some(Action::UseExisting),
            Screen::Existing | Screen::EnvOverride => None,
            Screen::Pick { selected } => match key.code {
                KeyCode::Enter if *selected == 0 => Some(Action::StartBrowser),
                KeyCode::Enter if *selected == 2 => {
                    self.error = None;
                    self.screen = Screen::more(0);
                    None
                }
                KeyCode::Enter => {
                    self.error = None;
                    self.screen = Screen::Manual {
                        input: String::new(),
                    };
                    None
                }
                KeyCode::Esc => Some(self.leave()),
                code => {
                    let count = if self.menu == Menu::Main { 3 } else { 2 };
                    navigate(selected, count, code);
                    None
                }
            },
            Screen::More { selected, options } => match key.code {
                KeyCode::Enter => Some(Action::OpenProvider(options[*selected].0)),
                KeyCode::Char('r') if matches!(options[*selected].1, KeySource::Saved) => {
                    Some(Action::ReplaceKey(options[*selected].0))
                }
                KeyCode::Esc if self.menu != Menu::Main => Some(Action::Quit),
                KeyCode::Esc => {
                    self.screen = Screen::Pick { selected: 2 };
                    None
                }
                code => {
                    navigate(selected, options.len(), code);
                    None
                }
            },
            Screen::Browser { .. } | Screen::Checking { .. } => match key.code {
                KeyCode::Esc => {
                    self.error = None;
                    self.screen = if matches!(self.screen, Screen::Checking { existing: true }) {
                        Screen::Existing
                    } else {
                        Screen::first(self.console.is_some())
                    };
                    Some(Action::CancelWait)
                }
                _ => None,
            },
            Screen::Manual { input } => match key.code {
                KeyCode::Enter => {
                    let key = input.trim().to_string();
                    if key.is_empty() {
                        self.error = Some("No key entered".to_string());
                        None
                    } else {
                        Some(Action::StoreKey {
                            key,
                            promotion_credit: None,
                        })
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                    None
                }
                KeyCode::Esc if self.console.is_none() => Some(self.leave()),
                KeyCode::Esc => {
                    self.error = None;
                    self.screen = Screen::Pick { selected: 0 };
                    None
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.push(c);
                    None
                }
                _ => None,
            },
        }
    }
}

fn additional_providers() -> impl Iterator<Item = Account> {
    Account::all().filter(|a| !a.is_console())
}

fn navigate(selected: &mut usize, count: usize, code: KeyCode) {
    match code {
        KeyCode::Up => *selected = (*selected + count - 1) % count,
        KeyCode::Down => *selected = (*selected + 1) % count,
        KeyCode::Char(c @ '1'..='9') => {
            let index = c as usize - '1' as usize;
            if index < count {
                *selected = index;
            }
        }
        _ => {}
    }
}

// ── render ──

impl Onboarding<'_> {
    fn render(&mut self, f: &mut Frame) {
        self.last_width = f.area().width;
        let name = self.provider.display_name();
        let mut lines = vec![heading("  Sign in to Sakana Code")];
        match &self.screen {
            Screen::More { .. } => lines.extend([blank(), heading("  More sign-in options")]),
            Screen::Existing | Screen::EnvOverride | Screen::Checking { .. } => {
                lines.push(line(&format!("  {name}"), theme::muted()));
            }
            Screen::Manual { .. } if self.menu == Menu::Additional => {}
            _ => {
                let hint = match (&self.console, self.provider.api_key_env()) {
                    (Some(_), _) => {
                        "  Sakana Code talks to the model with your Sakana AI API key".to_owned()
                    }
                    (None, Some(env)) => format!("  Set {env} or paste a key below."),
                    (None, None) => {
                        format!("  Sakana Code talks to the model with your {name} API key")
                    }
                };
                lines.push(line(&hint, theme::muted()));
            }
        }
        lines.push(blank());
        match &self.screen {
            Screen::Existing => {
                let source = self
                    .provider
                    .api_key_from_env()
                    .and_then(|_| self.provider.api_key_env())
                    .unwrap_or("your saved key");
                lines.push(heading(&format!("  Continue with {source}?")));
                lines.push(blank());
                lines.extend(ui::hints(
                    &[("enter", "continue"), ("esc", self.leave_label())],
                    self.last_width as usize,
                ));
            }
            Screen::EnvOverride => {
                let env = self
                    .provider
                    .api_key_env()
                    .expect("environment override has a name");
                lines.push(line(
                    &format!("  {env} overrides your saved key."),
                    theme::ink(),
                ));
                lines.push(line(
                    &format!("  Run `unset {env}` and restart to sign in."),
                    theme::muted(),
                ));
                lines.push(blank());
                lines.extend(ui::hints(
                    &[("esc", self.leave_label())],
                    self.last_width as usize,
                ));
                self.error_line(&mut lines);
            }
            Screen::Checking { .. } => {
                lines.push(line("  Checking API key…  ·  esc back", theme::muted()));
            }
            Screen::Pick { selected } => self.pick_lines(*selected, &mut lines),
            Screen::More { selected, options } => {
                self.more_lines(*selected, options, f.area().height as usize, &mut lines)
            }
            Screen::Browser { url } => browser_lines(url, &mut lines),
            Screen::Manual { input } => self.manual_lines(input, &mut lines),
        }
        // In a short split, keep every choice, hint and error above the fold.
        let height = usize::from(f.area().height);
        let banner = [
            blank(),
            fish::line(&self.swim, self.last_width),
            blank(),
            banner::wordmark(Some(crate::update::VERSION)),
            banner::tagline(),
            blank(),
        ];
        if lines.len() + banner.len() <= height {
            lines.splice(..0, banner);
        } else if lines.len() > height {
            lines.retain(|line| line.width() > 0);
        }
        f.render_widget(Paragraph::new(lines), f.area());
    }

    fn leave_label(&self) -> &'static str {
        if self.menu == Menu::Additional {
            return "back";
        }
        match self.context {
            Context::Launch => "quit",
            Context::InSession => "cancel",
        }
    }

    fn pick_lines(&self, selected: usize, lines: &mut Vec<Line>) {
        let paste_desc = match &self.key_url {
            Some(url) => format!("Create one at {url}"),
            None => "Enter an API key for the current provider".to_string(),
        };
        let items = [
            (
                "1. Sign in with your browser",
                "The console opens and sends the key back here".to_string(),
            ),
            ("2. Paste an API key", paste_desc),
        ];
        for (i, (title, desc)) in items.into_iter().enumerate() {
            // The selected item's description is ink; the others' sink to
            // dim, as in every list with the marker.
            lines.push(pick_row(i == selected, title));
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(ui::MARKER_W)),
                Span::styled(desc, ui::desc_style(i == selected)),
            ]));
            lines.push(blank());
        }
        if self.menu == Menu::Main {
            lines.push(pick_row(selected == 2, "3. More sign-in options…"));
            lines.push(blank());
        }
        let leave = self.leave_label();
        lines.extend(ui::hints(
            &[("↑↓", "browse"), ("enter", "continue"), ("esc", leave)],
            self.last_width as usize,
        ));
        self.error_line(lines);
    }

    fn more_lines(
        &self,
        selected: usize,
        options: &[(Account, KeySource)],
        height: usize,
        lines: &mut Vec<Line>,
    ) {
        let leave = if self.menu == Menu::Main {
            "back"
        } else {
            self.leave_label()
        };
        let mut hints = vec![("enter", "continue"), ("esc", leave)];
        if matches!(options[selected].1, KeySource::Saved) {
            hints.insert(1, ("r", "replace key"));
        }
        if options.len() > 1 {
            hints.insert(0, ("↑↓", "browse"));
        }
        let hints = ui::hints(&hints, self.last_width as usize);
        let room = height.saturating_sub(lines.len() + 1 + hints.len()).max(1);
        let top = selected
            .saturating_sub(room / 2)
            .min(options.len().saturating_sub(room));
        for (i, (account, status)) in options.iter().enumerate().skip(top).take(room) {
            let mut row = pick_row(i == selected, account.provider().display_name());
            let (status, color) = match status {
                KeySource::Environment => ("use environment key", theme::success()),
                KeySource::Saved => ("configured", theme::success()),
                KeySource::Missing => ("use API key", theme::muted()),
            };
            row.spans.push(Span::styled(
                format!(" · {status}"),
                Style::default().fg(color),
            ));
            lines.push(row);
        }
        lines.push(blank());
        lines.extend(hints);
    }

    fn manual_lines(&self, input: &str, lines: &mut Vec<Line>) {
        let esc = if self.console.is_none() {
            lines.push(heading(&format!(
                "  Paste an API key for {}",
                self.provider.display_name()
            )));
            self.leave_label()
        } else {
            lines.push(heading("  Paste your API key"));
            "back"
        };
        if let Some(url) = &self.key_url {
            lines.push(line(&format!("  Create one at {url}"), theme::dim()));
        } else if self.menu == Menu::Additional {
            let endpoint = self.provider.resolved_base_url();
            lines.push(line(&format!("  Key for {endpoint}"), theme::dim()));
        }
        lines.push(blank());
        lines.push(Line::from(vec![
            Span::styled("  › ", link()),
            Span::styled(
                "•".repeat(
                    input
                        .chars()
                        .count()
                        .min(self.last_width.saturating_sub(5) as usize),
                ),
                Style::default().fg(theme::ink()),
            ),
            Span::styled("▌", link()),
        ]));
        lines.push(blank());
        lines.extend(ui::hints(
            &[("enter", "save"), ("esc", esc)],
            self.last_width as usize,
        ));
        self.error_line(lines);
    }

    fn error_line(&self, lines: &mut Vec<Line>) {
        if let Some(err) = &self.error {
            lines.push(blank());
            lines.push(Line::styled(
                format!("  {} {err}", theme::glyph::FAIL),
                Style::default().fg(theme::error()),
            ));
        }
    }
}

fn browser_lines(url: &str, lines: &mut Vec<Line>) {
    lines.push(heading("  Finish signing in in your browser"));
    lines.push(blank());
    lines.push(line(
        "  If the browser did not open, use this link:",
        theme::ink(),
    ));
    lines.push(blank());
    // Indent OUTSIDE the styled span: the underline must hug the URL text,
    // not stretch across the leading spaces.
    lines.push(Line::from(vec![
        Span::raw("    "),
        Span::styled(url.to_owned(), link().add_modifier(Modifier::UNDERLINED)),
    ]));
    lines.push(blank());
    lines.push(line(
        "  Waiting for the console…  ·  esc back",
        theme::muted(),
    ));
}

/// A picker row: the marker and a bright, bold title mark the selection.
fn pick_row(selected: bool, title: &str) -> Line<'static> {
    Line::from(vec![
        ui::marker(selected),
        Span::styled(title.to_owned(), ui::name_style(selected)),
    ])
}

// Every screen is "  text" lines in a few color roles — one builder instead
// of ratatui style spelling at each call site.
fn line(text: &str, color: ratatui::style::Color) -> Line<'static> {
    Line::styled(text.to_owned(), Style::default().fg(color))
}
fn blank() -> Line<'static> {
    Line::raw("")
}
fn heading(text: &str) -> Line<'static> {
    Line::styled(
        text.to_owned(),
        Style::default()
            .fg(theme::ink())
            .add_modifier(Modifier::BOLD),
    )
}
fn link() -> Style {
    Style::default().fg(theme::link())
}

// ── run loop ──

async fn sign_in(
    account: Account,
    new_key: Option<String>,
    promotion_credit: Option<PromotionCredit>,
) -> anyhow::Result<Action> {
    let key = match new_key.as_ref() {
        Some(key) => Cow::Borrowed(key.as_str()),
        None => Cow::Owned(
            account
                .api_key()
                .ok_or_else(|| anyhow::anyhow!("No saved API key"))?,
        ),
    };
    let models = crate::spawn::validate_login(account, &key).await?;
    let store = new_key
        .as_ref()
        .map(|key| account.store_api_key(key))
        .transpose()
        .map_err(|e| anyhow::anyhow!("Could not save the key: {e:#}"))?;
    Ok(Action::SignedIn(SignedIn {
        account,
        store,
        models,
        promotion_credit,
    }))
}

/// Prompt for sign-in, returning `None` if the user cancels.
///
/// Launch and `/login` offer additional providers. The model picker can
/// enter the additional provider list directly.
pub(super) async fn run(
    guard: &mut TerminalGuard,
    term_rx: &mut mpsc::UnboundedReceiver<CtEvent>,
    entry: Entry,
    initial_error: Option<String>,
) -> anyhow::Result<Option<SignedIn>> {
    let mut account = entry.initial();
    let show_list = match entry {
        Entry::Login(_) | Entry::Provider(_) => !account.is_console(),
        Entry::Launch(_) => {
            !Account::default_account().is_console()
                && sakanacode_core::providers::selected_id().is_none()
                && initial_error.is_none()
        }
    };
    let mut ob = if show_list {
        Onboarding::provider_list(entry, account)
    } else {
        Onboarding::for_account(entry, account, initial_error.clone())
    };
    // Dropping the future closes the loopback listener or cancels validation.
    type Pending = Pin<Box<dyn Future<Output = anyhow::Result<Action>> + Send>>;
    let mut wait: Option<Pending> = None;
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(90));
    loop {
        guard.draw(|f| ob.render(f))?;

        let action = tokio::select! {
            maybe_ev = term_rx.recv() => match maybe_ev {
                Some(ev) => ob.on_term_event(ev),
                None => return Ok(None),
            },
            _ = tick.tick() => {
                ob.swim.tick(true, fish::roam_bound(ob.last_width));
                None
            }
            res = async { wait.as_mut().expect("guarded by condition").await },
                if wait.is_some() =>
            {
                wait = None;
                match res {
                    Ok(action) => Some(action),
                    Err(error) => {
                        ob.fail(error.to_string());
                        None
                    }
                }
            }
        };

        match action {
            Some(Action::ReplaceKey(next)) => {
                account = next;
                ob = Onboarding::menu_for(entry, account);
            }
            Some(Action::OpenProvider(next)) => {
                account = next;
                let error = initial_error.clone().filter(|_| account == entry.initial());
                ob = Onboarding::for_account(entry, account, error);
                // Selecting an existing account in the submenu reconnects it.
                // A failed check returns to key entry for that same provider.
                if ob.context == Context::InSession && account.api_key().is_some() {
                    ob.screen = Screen::Checking { existing: true };
                    wait = Some(Box::pin(sign_in(account, None, None)));
                }
            }
            Some(Action::BackToProviders) => {
                ob = Onboarding::provider_list(entry, account);
                account = Account::default_account();
            }
            Some(Action::StartBrowser) => match ob.console.as_deref() {
                Some(console) => match login::BrowserLogin::start(console).await {
                    Ok(login) => {
                        login::open_browser(&login.url);
                        ob.browser(login.url.clone());
                        wait = Some(Box::pin(async move {
                            let callback = login
                                .finish()
                                .await
                                .map_err(|e| anyhow::anyhow!("Sign-in failed: {e:#}"))?;
                            Ok(Action::StoreKey {
                                key: callback.api_key,
                                promotion_credit: PromotionCredit::from_callback(&callback.extra),
                            })
                        }));
                    }
                    Err(e) => ob.fail(format!("Could not start sign-in: {e:#}")),
                },
                None => ob.fail(format!(
                    "Could not start sign-in: {}",
                    login::LoginError::ProviderNotSupported
                )),
            },
            Some(Action::CancelWait) => wait = None,
            Some(Action::UseExisting) => {
                ob.screen = Screen::Checking { existing: true };
                wait = Some(Box::pin(sign_in(account, None, None)));
            }
            Some(Action::StoreKey {
                key,
                promotion_credit,
            }) => {
                ob.screen = Screen::Checking { existing: false };
                wait = Some(Box::pin(sign_in(account, Some(key), promotion_credit)));
            }
            Some(Action::SignedIn(result)) => return Ok(Some(result)),
            Some(Action::Quit) => return Ok(None),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn onboarding(context: Context) -> Onboarding<'static> {
        Onboarding::new(context, Account::default_account().provider())
    }

    fn k(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn more_sign_in_options_are_available_at_launch_and_from_login() {
        let primary = Account::default_account();
        let other = additional_providers().next().unwrap();
        for entry in [
            Entry::Launch(primary),
            Entry::Login(primary),
            Entry::Login(other),
        ] {
            assert_eq!(entry.initial(), primary);
            let mut ob = Onboarding::menu_for(entry, primary);
            let main = content(&mut ob);
            assert!(main.contains("3. More sign-in options…"), "{main}");
            assert!(!main.contains(other.provider().display_name()));
            assert!(!main.contains("change provider"));
            ob.on_term_event(k(KeyCode::Char('3')));
            ob.on_term_event(k(KeyCode::Enter));
            let submenu = content(&mut ob);
            assert!(submenu.contains(other.provider().display_name()));
            assert!(!submenu.contains("console.sakana.ai/api-keys"));
            assert_eq!(
                ob.on_term_event(k(KeyCode::Enter)),
                Some(Action::OpenProvider(other))
            );
            assert_eq!(ob.on_term_event(k(KeyCode::Esc)), None);
            assert!(matches!(ob.screen, Screen::Pick { selected: 2 }));
            ob.on_term_event(k(KeyCode::Down));
            assert_eq!(
                ob.on_term_event(k(KeyCode::Enter)),
                Some(Action::StartBrowser)
            );
        }
    }

    #[test]
    fn additional_key_entry_backs_out_without_submitting_or_changing_providers() {
        let primary = Account::default_account();
        let other = additional_providers().next().unwrap();
        let mut ob = Onboarding::menu_for(Entry::Login(primary), other);
        let prompt = content(&mut ob);
        assert!(prompt.contains("Paste an API key for platform.sakana.ai"));
        assert!(prompt.contains("https://platform.sakana.ai"));
        assert!(!prompt.contains("console.sakana.ai"));
        assert!(prompt.contains("esc back"));
        ob.on_term_event(CtEvent::Paste("unsaved".into()));
        assert_eq!(ob.on_term_event(k(KeyCode::Left)), None);
        assert_eq!(
            ob.on_term_event(k(KeyCode::Esc)),
            Some(Action::BackToProviders)
        );
    }

    #[test]
    fn more_from_the_model_picker_returns_directly_to_the_picker() {
        let other = additional_providers().next().unwrap();
        let entry = Entry::Provider(other);
        assert_eq!(entry.initial(), other);
        let mut ob = Onboarding::provider_list(entry, other);
        assert!(content(&mut ob).contains("More sign-in options"));
        assert_eq!(
            ob.on_term_event(k(KeyCode::Enter)),
            Some(Action::OpenProvider(other))
        );
        assert_eq!(ob.on_term_event(k(KeyCode::Esc)), Some(Action::Quit));
    }

    #[test]
    fn more_lists_key_sources_and_only_offers_to_replace_saved_keys() {
        let mut ob = onboarding(Context::InSession);
        let other = additional_providers().next().unwrap();
        ob.screen = Screen::More {
            selected: 0,
            options: vec![
                (other, KeySource::Missing),
                (other, KeySource::Environment),
                (other, KeySource::Saved),
            ],
        };
        let screen = content(&mut ob);
        assert!(screen.contains("use API key"));
        assert!(screen.contains("use environment key"));
        assert!(screen.contains("configured"));
        assert_eq!(ob.on_term_event(k(KeyCode::Char('r'))), None);
        ob.on_term_event(k(KeyCode::Down));
        assert_eq!(ob.on_term_event(k(KeyCode::Char('r'))), None);
        ob.on_term_event(k(KeyCode::Down));
        assert!(content_at_height(&mut ob, 8).contains("replace key"));
        assert_eq!(
            ob.on_term_event(k(KeyCode::Char('r'))),
            Some(Action::ReplaceKey(other))
        );
    }

    #[test]
    fn checking_an_existing_key_can_be_cancelled_without_storing_it() {
        let mut ob = onboarding(Context::Launch);
        ob.screen = Screen::Existing;
        assert_eq!(
            ob.on_term_event(k(KeyCode::Enter)),
            Some(Action::UseExisting)
        );
        ob.screen = Screen::Checking { existing: true };
        assert_eq!(ob.on_term_event(k(KeyCode::Enter)), None);
        assert_eq!(ob.on_term_event(k(KeyCode::Esc)), Some(Action::CancelWait));
        assert!(matches!(ob.screen, Screen::Existing));
    }

    #[test]
    fn rejected_key_clears_the_prompt_for_retry_and_never_renders_plaintext() {
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "id": "test", "base_url": "https://example.invalid", "reasoning_efforts": []
        }))
        .unwrap();
        let mut ob = Onboarding::new(Context::Launch, &provider);
        ob.menu = Menu::Additional;
        ob.on_term_event(CtEvent::Paste("secret-key".into()));
        assert!(!content(&mut ob).contains("secret-key"));
        assert_eq!(ob.on_term_event(k(KeyCode::Right)), None);
        ob.fail("Invalid API key".into());
        assert!(matches!(&ob.screen, Screen::Manual { input } if input.is_empty()));
        let rendered = content(&mut ob);
        assert!(rendered.contains("Invalid API key") && rendered.contains("esc back"));
        ob.on_term_event(CtEvent::Paste("replacement".into()));
        assert_eq!(
            ob.on_term_event(k(KeyCode::Enter)),
            Some(Action::StoreKey {
                key: "replacement".into(),
                promotion_credit: None,
            })
        );
    }

    #[test]
    fn rejected_environment_override_explains_how_to_unset_and_allows_switching() {
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "id": "test", "base_url": "https://example.invalid", "reasoning_efforts": [],
            "env_keys": {"api_key": "EXAMPLE_TEST_KEY"}
        }))
        .unwrap();
        let mut ob = Onboarding::new(Context::Launch, &provider);
        ob.menu = Menu::Additional;
        ob.error = Some("Rejected".into());
        ob.screen = Screen::EnvOverride;
        let rendered = content(&mut ob);
        assert!(rendered.contains("unset EXAMPLE_TEST_KEY") && rendered.contains("Rejected"));
        assert_eq!(ob.on_term_event(k(KeyCode::Enter)), None);
        assert_eq!(
            ob.on_term_event(k(KeyCode::Esc)),
            Some(Action::BackToProviders)
        );
    }

    #[test]
    fn picker_confirms_browser_and_switches_to_manual() {
        let mut ob = onboarding(Context::Launch);
        assert_eq!(
            ob.on_term_event(k(KeyCode::Enter)),
            Some(Action::StartBrowser)
        );
        // Down (or '2') selects manual; Enter switches the screen.
        assert_eq!(ob.on_term_event(k(KeyCode::Down)), None);
        assert_eq!(ob.on_term_event(k(KeyCode::Enter)), None);
        assert!(matches!(ob.screen, Screen::Manual { .. }));
    }

    #[test]
    fn manual_edits_pastes_and_saves_the_trimmed_key() {
        let mut ob = onboarding(Context::Launch);
        ob.on_term_event(k(KeyCode::Char('2')));
        ob.on_term_event(k(KeyCode::Enter));
        // Empty submit: an error, no action.
        assert_eq!(ob.on_term_event(k(KeyCode::Enter)), None);
        assert!(ob.error.is_some());
        ob.on_term_event(k(KeyCode::Char('x')));
        ob.on_term_event(k(KeyCode::Backspace));
        ob.on_term_event(CtEvent::Paste(" key-1 ".to_string()));
        assert_eq!(
            ob.on_term_event(k(KeyCode::Enter)),
            Some(Action::StoreKey {
                key: "key-1".to_string(),
                promotion_credit: None,
            })
        );
    }

    #[test]
    fn esc_quits_the_picker_but_backs_out_of_the_other_screens() {
        let mut ob = onboarding(Context::Launch);
        assert_eq!(ob.on_term_event(k(KeyCode::Esc)), Some(Action::Quit));

        let mut ob = onboarding(Context::Launch);
        ob.browser("http://x".to_string());
        assert_eq!(ob.on_term_event(k(KeyCode::Esc)), Some(Action::CancelWait));
        assert!(matches!(ob.screen, Screen::Pick { .. }));

        ob.on_term_event(k(KeyCode::Char('2')));
        ob.on_term_event(k(KeyCode::Enter));
        assert_eq!(ob.on_term_event(k(KeyCode::Esc)), None);
        assert!(matches!(ob.screen, Screen::Pick { .. }));
    }

    #[test]
    fn ctrl_c_quits_from_any_screen() {
        let ctrl_c = CtEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let mut ob = onboarding(Context::Launch);
        assert_eq!(ob.on_term_event(ctrl_c.clone()), Some(Action::Quit));
        ob.browser("http://x".to_string());
        assert_eq!(ob.on_term_event(ctrl_c.clone()), Some(Action::Quit));
    }

    fn content(ob: &mut Onboarding<'_>) -> String {
        content_at_height(ob, 24)
    }

    fn content_at_height(ob: &mut Onboarding<'_>, height: u16) -> String {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut term = Terminal::new(TestBackend::new(80, height)).unwrap();
        term.draw(|f| ob.render(f)).unwrap();
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..80 {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn short_terminals_keep_the_third_choice_and_keyboard_hints() {
        let account = Account::default_account();
        let mut ob = Onboarding::menu_for(Entry::Login(account), account);
        ob.on_term_event(k(KeyCode::Up));
        for height in [8, 10, 16, 24] {
            let screen = content_at_height(&mut ob, height);
            assert!(screen.contains("><> 3. More sign-in options…"), "{screen}");
            assert!(screen.contains("esc cancel"), "{screen}");
        }
    }

    /// Each screen renders its key facts (smoke-level, via TestBackend).
    #[test]
    fn screens_render_their_essentials() {
        let mut ob = onboarding(Context::Launch);
        let s = content(&mut ob);
        assert!(s.contains("Sign in to Sakana Code"));
        assert!(s.contains("><>"), "the drifting fish must be on screen");
        assert!(
            s.contains("Sakana Code"),
            "the wordmark must brand the screen"
        );
        assert!(s.contains("Sakana AI API key"));
        assert!(s.contains("The intelligence of a school"));
        assert!(s.contains("1. Sign in with your browser"));
        assert!(s.contains("2. Paste an API key"));

        // Esc on the picker says what it does: quit at launch, cancel from
        // `/login` (where it returns to the chat).
        assert!(s.contains("esc quit") && !s.contains("esc cancel"), "{s}");
        let mut from_login = onboarding(Context::InSession);
        assert!(content(&mut from_login).contains("esc cancel"));

        ob.browser("http://console.test/cli-auth?port=1".to_string());
        let s = content(&mut ob);
        assert!(s.contains("Finish signing in in your browser"));
        assert!(s.contains("http://console.test/cli-auth?port=1"));

        ob.fail("login failed: nope".to_string());
        let s = content(&mut ob);
        assert!(s.contains("login failed: nope"));
    }

    #[test]
    fn manual_sign_in_uses_the_configured_provider_and_stays_manual_after_failure() {
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "id": "example",
            "display_name": "Example Cloud",
            "base_url": "https://example.invalid/v1",
            "reasoning_efforts": [],
            "env_keys": { "api_key": "EXAMPLE_TOKEN" },
            "login": { "method": "api_key", "api_key_url": "https://example.invalid/tokens" }
        }))
        .unwrap();
        let mut manual = Onboarding::new(Context::InSession, &provider);
        let s = content(&mut manual);
        assert!(s.contains("Paste an API key for Example Cloud"));
        assert!(s.contains("https://example.invalid/tokens"));
        assert!(s.contains("EXAMPLE_TOKEN"));
        assert!(!s.contains("browser"));
        assert!(s.contains("esc cancel"));
        manual.fail("save failed".to_string());
        assert!(matches!(manual.screen, Screen::Manual { .. }));
        assert_eq!(manual.on_term_event(k(KeyCode::Esc)), Some(Action::Quit));
    }

    #[test]
    fn manual_sign_in_without_optional_metadata_only_asks_for_a_key() {
        let provider: Provider = serde_json::from_value(serde_json::json!({
            "id": "local",
            "base_url": "http://localhost:9999",
            "reasoning_efforts": []
        }))
        .unwrap();
        let mut manual = Onboarding::new(Context::Launch, &provider);
        let s = content(&mut manual);
        assert!(s.contains("Paste an API key for local"));
        assert!(s.contains("esc quit"));
        assert!(!s.contains("Create one at") && !s.contains("browser") && !s.contains("Set "));
    }

    /// The selected item's description is ink; the other one's is dim.
    #[test]
    fn the_selected_items_description_is_ink() {
        let ob = onboarding(Context::Launch);
        let desc_fg = |selected: usize, needle: &str| {
            let mut lines = Vec::new();
            ob.pick_lines(selected, &mut lines);
            lines
                .iter()
                .flat_map(|l| l.spans.iter())
                .find(|s| s.content.contains(needle))
                .and_then(|s| s.style.fg)
        };
        let (browser, paste) = ("The console opens", "Create one at");
        assert_eq!(desc_fg(0, browser), Some(theme::ink()));
        assert_eq!(desc_fg(0, paste), Some(theme::dim()));
        assert_eq!(desc_fg(1, browser), Some(theme::dim()));
        assert_eq!(desc_fg(1, paste), Some(theme::ink()));
    }

    /// The underline hugs the URL: indent cells stay plain.
    #[test]
    fn the_browser_url_underline_hugs_the_url() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut ob = onboarding(Context::Launch);
        ob.browser("http://console.test/cli-auth".to_string());
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| ob.render(f)).unwrap();
        let buf = term.backend().buffer().clone();

        // Find the URL row, then check the modifier boundary at its start.
        let url_y = (0..24)
            .find(|&y| {
                (0..76).any(|x| {
                    (0..4).all(|i| {
                        buf[(x + i, y)].symbol() == "http".get(i as usize..=i as usize).unwrap()
                    })
                })
            })
            .expect("url row on screen");
        assert!(
            !buf[(0, url_y)].modifier.contains(Modifier::UNDERLINED),
            "indent must not be underlined"
        );
        assert!(
            buf[(4, url_y)].modifier.contains(Modifier::UNDERLINED),
            "the url itself must be underlined"
        );
    }

    /// Advancing the frame moves the fish: the header line differs.
    #[test]
    fn the_fish_drifts_across_frames() {
        let header = |ticks: u64| {
            let mut ob = onboarding(Context::Launch);
            for _ in 0..ticks {
                ob.swim.tick(true, fish::roam_bound(80));
            }
            content(&mut ob).lines().nth(1).unwrap().to_owned()
        };
        assert!(header(0).contains("><>"));
        assert_ne!(header(0), header(4), "the fish must move between ticks");
    }
}
