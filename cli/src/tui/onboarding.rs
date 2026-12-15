//! The sign-in screen: shown when the CLI starts without an API key, and
//! by `/login`.
//!
//! Three screens: pick a method, wait for the browser round-trip, or paste
//! a key. Key events fold into the pure [`Onboarding`] state machine, which
//! answers with an [`Action`]; the [`run`] loop performs the IO — loopback
//! bind, browser open, abortable wait, key store. That split keeps
//! every transition testable without a terminal or a stored key.

use std::sync::Arc;

use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use sakanacode_core::credentials::KeyStore;
use sakanacode_core::login;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::banner;
use super::fish;
use super::session_picker::Context;
use super::terminal::TerminalGuard;
use super::theme;
use super::ui;
use crate::promotion_credit::PromotionCredit;

/// The screen being shown.
enum Screen {
    Pick { selected: usize },
    Browser { url: String },
    Manual { input: String },
}

/// IO a transition asks [`run`] to perform.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Bind the loopback, open the browser, start the wait.
    StartBrowser,
    /// Abort the in-flight browser wait (the user went back).
    CancelBrowser,
    /// Persist this key and finish.
    StoreKey {
        key: String,
        promotion_credit: Option<PromotionCredit>,
    },
    /// Leave without signing in.
    Quit,
}

/// Return the effective key directly instead of reading it back from the vault.
pub struct SignedIn {
    pub api_key: Arc<str>,
    pub store: KeyStore,
    pub promotion_credit: Option<PromotionCredit>,
}

/// The onboarding state machine: current screen plus a sticky error line.
struct Onboarding {
    screen: Screen,
    error: Option<String>,
    /// The drifting fish's position; cruised by the run loop's tick.
    swim: fish::Swim,
    /// Last rendered width; sizes the fish's roam on the next tick.
    last_width: u16,
    /// Where the screen was opened from: Esc on the picker ends the app at
    /// launch (`quit`) and returns to the chat from `/login` (`cancel`).
    context: Context,
}

// ── transitions ──

impl Onboarding {
    fn new(context: Context) -> Self {
        Self {
            screen: Screen::Pick { selected: 0 },
            error: None,
            swim: fish::Swim::default(),
            last_width: 80,
            context,
        }
    }

    /// Show the browser-wait screen for `url`.
    fn browser(&mut self, url: String) {
        self.error = None;
        self.screen = Screen::Browser { url };
    }

    /// Report a failed step and return to the picker.
    fn fail(&mut self, message: String) {
        self.error = Some(message);
        self.screen = Screen::Pick { selected: 0 };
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
            Screen::Pick { selected } => match key.code {
                KeyCode::Up | KeyCode::Down => {
                    *selected = 1 - *selected;
                    None
                }
                KeyCode::Char(c @ ('1' | '2')) => {
                    *selected = c as usize - '1' as usize;
                    None
                }
                KeyCode::Enter if *selected == 0 => Some(Action::StartBrowser),
                KeyCode::Enter => {
                    self.error = None;
                    self.screen = Screen::Manual {
                        input: String::new(),
                    };
                    None
                }
                KeyCode::Esc => Some(Action::Quit),
                _ => None,
            },
            Screen::Browser { .. } => match key.code {
                KeyCode::Esc => {
                    self.error = None;
                    self.screen = Screen::Pick { selected: 0 };
                    Some(Action::CancelBrowser)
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

// ── render ──

impl Onboarding {
    fn render(&mut self, f: &mut Frame) {
        self.last_width = f.area().width;
        // Mirrors the chat banner's shape — fish, wordmark, tagline — so
        // the first screen and the chat read as one brand; the fish is the
        // same live one the chat swims, so the hand-off feels continuous.
        let mut lines = vec![
            blank(),
            fish::line(&self.swim, self.last_width),
            blank(),
            banner::wordmark(Some(crate::update::VERSION)),
            banner::tagline(),
            blank(),
            heading("  Sign in to Sakana Code"),
            line(
                "  Sakana Code talks to the model with your Sakana AI API key",
                theme::muted(),
            ),
            blank(),
        ];
        match &self.screen {
            Screen::Pick { selected } => self.pick_lines(*selected, &mut lines),
            Screen::Browser { url } => browser_lines(url, &mut lines),
            Screen::Manual { input } => self.manual_lines(input, &mut lines),
        }
        f.render_widget(Paragraph::new(lines), f.area());
    }

    fn pick_lines(&self, selected: usize, lines: &mut Vec<Line>) {
        let paste_desc = match sakanacode_core::providers::active().sakana_console_url() {
            Some(console) => format!("Create one at {console}/api-keys"),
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
        let leave = match self.context {
            Context::Launch => "quit",
            Context::InSession => "cancel",
        };
        lines.extend(ui::hints(
            &[("↑↓", "browse"), ("enter", "continue"), ("esc", leave)],
            self.last_width as usize,
        ));
        self.error_line(lines);
    }

    fn manual_lines(&self, input: &str, lines: &mut Vec<Line>) {
        lines.push(heading("  Paste your API key"));
        if let Some(console) = sakanacode_core::providers::active().sakana_console_url() {
            lines.push(line(
                &format!("  Create one at {console}/api-keys"),
                theme::dim(),
            ));
        }
        lines.push(blank());
        lines.push(Line::from(vec![
            Span::styled("  › ", link()),
            Span::styled(input.to_owned(), Style::default().fg(theme::ink())),
            Span::styled("▌", link()),
        ]));
        lines.push(blank());
        lines.extend(ui::hints(
            &[("enter", "save"), ("esc", "back")],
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

/// Run the onboarding screen until a key is stored or the user leaves.
///
/// Returns the completed sign-in, or `None` when the user quit. Performs
/// the IO the state machine requests; the browser wait runs as an abortable
/// task so Esc can cancel it without blocking the screen. `context` says
/// whether leaving ends the app (launch) or returns to the chat (`/login`).
pub async fn run(
    guard: &mut TerminalGuard,
    term_rx: &mut mpsc::UnboundedReceiver<CtEvent>,
    context: Context,
) -> anyhow::Result<Option<SignedIn>> {
    let mut ob = Onboarding::new(context);
    if crate::browser_unavailable()
        || sakanacode_core::providers::active()
            .sakana_console_url()
            .is_none()
    {
        // Preselect paste-a-key: the browser round-trip cannot reach this host
        // or the active provider has no browser sign-in flow.
        ob.screen = Screen::Pick { selected: 1 };
    }
    let mut wait: Option<JoinHandle<anyhow::Result<login::BrowserCallback>>> = None;
    // Same cadence as the chat's animation; only the fish moves on a tick.
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(90));
    loop {
        guard.draw(|f| ob.render(f))?;

        let action = tokio::select! {
            maybe_ev = term_rx.recv() => match maybe_ev {
                Some(ev) => ob.on_term_event(ev),
                None => return Ok(None), // input thread ended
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
                    Ok(Ok(callback)) => Some(Action::StoreKey {
                        key: callback.api_key,
                        promotion_credit: PromotionCredit::from_callback(&callback.extra),
                    }),
                    Ok(Err(e)) => {
                        ob.fail(format!("Sign-in failed: {e:#}"));
                        None
                    }
                    Err(_) => None, // aborted: the user already went back
                }
            }
        };

        match action {
            Some(Action::StartBrowser) => {
                match sakanacode_core::providers::active().sakana_console_url() {
                    Some(console) => match login::BrowserLogin::start(&console).await {
                        Ok(login) => {
                            login::open_browser(&login.url);
                            ob.browser(login.url.clone());
                            wait = Some(tokio::spawn(login.finish()));
                        }
                        Err(e) => ob.fail(format!("Could not start sign-in: {e:#}")),
                    },
                    None => ob.fail(format!(
                        "Could not start sign-in: {}",
                        login::LoginError::ProviderNotSupported
                    )),
                }
            }
            Some(Action::CancelBrowser) => {
                if let Some(handle) = wait.take() {
                    handle.abort();
                }
            }
            Some(Action::StoreKey {
                key,
                promotion_credit,
            }) => match sakanacode_core::credentials::store_api_key(&key) {
                Ok(store) => {
                    let api_key = sakanacode_core::providers::active()
                        .api_key_from_env()
                        .unwrap_or(key);
                    return Ok(Some(SignedIn {
                        api_key: api_key.into(),
                        store,
                        promotion_credit,
                    }));
                }
                Err(e) => ob.fail(format!("Could not save the key: {e:#}")),
            },
            Some(Action::Quit) => {
                if let Some(handle) = wait.take() {
                    handle.abort();
                }
                return Ok(None);
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn picker_confirms_browser_and_switches_to_manual() {
        let mut ob = Onboarding::new(Context::Launch);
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
        let mut ob = Onboarding::new(Context::Launch);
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
        let mut ob = Onboarding::new(Context::Launch);
        assert_eq!(ob.on_term_event(k(KeyCode::Esc)), Some(Action::Quit));

        let mut ob = Onboarding::new(Context::Launch);
        ob.browser("http://x".to_string());
        assert_eq!(
            ob.on_term_event(k(KeyCode::Esc)),
            Some(Action::CancelBrowser)
        );
        assert!(matches!(ob.screen, Screen::Pick { .. }));

        ob.on_term_event(k(KeyCode::Char('2')));
        ob.on_term_event(k(KeyCode::Enter));
        assert_eq!(ob.on_term_event(k(KeyCode::Esc)), None);
        assert!(matches!(ob.screen, Screen::Pick { .. }));
    }

    #[test]
    fn ctrl_c_quits_from_any_screen() {
        let ctrl_c = CtEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let mut ob = Onboarding::new(Context::Launch);
        assert_eq!(ob.on_term_event(ctrl_c.clone()), Some(Action::Quit));
        ob.browser("http://x".to_string());
        assert_eq!(ob.on_term_event(ctrl_c.clone()), Some(Action::Quit));
    }

    /// Each screen renders its key facts (smoke-level, via TestBackend).
    #[test]
    fn screens_render_their_essentials() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let content = |ob: &mut Onboarding| {
            let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
            term.draw(|f| ob.render(f)).unwrap();
            let buf = term.backend().buffer().clone();
            let mut out = String::new();
            for y in 0..24 {
                for x in 0..80 {
                    out.push_str(buf[(x, y)].symbol());
                }
                out.push('\n');
            }
            out
        };

        let mut ob = Onboarding::new(Context::Launch);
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
        let mut from_login = Onboarding::new(Context::InSession);
        assert!(content(&mut from_login).contains("esc cancel"));

        ob.browser("http://console.test/cli-auth?port=1".to_string());
        let s = content(&mut ob);
        assert!(s.contains("Finish signing in in your browser"));
        assert!(s.contains("http://console.test/cli-auth?port=1"));

        ob.fail("login failed: nope".to_string());
        let s = content(&mut ob);
        assert!(s.contains("login failed: nope"));
    }

    /// The selected item's description is ink; the other one's is dim.
    #[test]
    fn the_selected_items_description_is_ink() {
        let ob = Onboarding::new(Context::Launch);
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

        let mut ob = Onboarding::new(Context::Launch);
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
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let header = |ticks: u64| {
            let mut ob = Onboarding::new(Context::Launch);
            for _ in 0..ticks {
                ob.swim.tick(true, fish::roam_bound(80));
            }
            let mut term = Terminal::new(TestBackend::new(80, 8)).unwrap();
            term.draw(|f| ob.render(f)).unwrap();
            let buf = term.backend().buffer().clone();
            (0..80)
                .map(|x| buf[(x, 1)].symbol().to_owned())
                .collect::<String>()
        };
        assert_ne!(header(0), header(4), "the fish must move between ticks");
    }
}
