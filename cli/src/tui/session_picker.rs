//! The session selector: a full-screen picker for reopening a past session.
//!
//! Codex's `/resume` shape, in sakanacode's terms — the chat UI steps aside and the
//! selector owns the screen, because choosing which conversation to reopen is
//! its own task, not a dropdown over a conversation you are still reading.
//! Reached two ways: `sakana resume` opens it before any session starts,
//! and `/resume` opens it mid-session (the inline surface suspends the way it
//! does for `/login`). What comes back is a [`Picked`], which the caller turns
//! into a resume-respawn.
//!
//! [`SessionPicker`] is the pure half — list, search, selection, painted rows —
//! and [`run`] is the loop that owns the alt screen and the keyboard. Every
//! row is derived from [`SessionSummary`], which [`crate::sessions`] built in
//! one pass per transcript; the picker never opens a transcript itself.
//!
//! ## The screen
//!
//! Sessions in one workspace differ by WHEN and by WHAT ABOUT, so those are the
//! only two things a row carries: an elapsed age and the title. Everything
//! else — id, exact times, length, whether the context was folded — belongs to
//! the selection, and lives in a pinned pane at the bottom that never moves as
//! you browse. That pane renders the tail of the conversation in the chat's own
//! idiom (the `▌` gutter for what you said, an indent for what came back), so
//! it reads as an excerpt of the transcript you are about to reopen rather than
//! a summary of it.
//!
//! Rows are grouped by elapsed-time bucket, the one structure the data really
//! has. The brand's red is spent in exactly one place: the lone fish marking
//! the selection — the banner calls it "the one highlighted thing", and here it
//! has a job.

use std::path::Path;

use crate::sessions::{PreviewLine, SessionSummary};
use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use sakanacode_core::session::store::SessionStore;
use tokio::sync::mpsc;

use super::terminal::TerminalGuard;
use super::theme;
use super::toolcard::clip_row;
use super::ui;

/// Rows the list falls back to before the first draw has measured the screen.
const DEFAULT_VIEWPORT: usize = 10;
/// Conversation lines the detail pane shows.
const PREVIEW_LINES: usize = 3;
/// Characters of a matched conversation line quoted under its row.
const QUOTE_CHARS: usize = 90;
/// Width of the age column, sized for the longest short form (`12mo`).
const AGE_WIDTH: usize = 6;
/// Screen rows the pinned pane occupies (blank, rule, meta, blank, preview).
const PANE_ROWS: usize = PREVIEW_LINES + 4;
/// A screen shorter than this hides the pane by default — a two-row list with
/// a preview under it is worse than a list you can actually browse.
const PANE_MIN_HEIGHT: u16 = 20;

/// What the selector was closed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picked {
    /// Reopen this session.
    Session(String),
    /// Leave the picker without choosing: a new session at launch, the
    /// untouched current one mid-session.
    Cancelled,
    /// Ctrl+C — close the app entirely, without starting anything.
    Quit,
}

/// Why a session survived the filter — and therefore what the row has to
/// show to justify itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    /// The title matched (or nothing is being searched): the row explains
    /// itself.
    Title,
    /// Only the conversation matched, at this line of the session's tail. The
    /// row has to quote it, or it reads as a filter that let a stranger in.
    Said(usize),
}

/// Where the picker was opened from. Only the footer differs, but the
/// difference matters: at launch Esc means "start a new session", mid-session
/// it means "never mind".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Context {
    /// `sakana resume`, before any session exists.
    Launch,
    /// `/resume`, with a session already running.
    InSession,
}

/// The session selector: the sessions, the query that filters them, and where
/// the selection sits.
pub struct SessionPicker {
    /// Every resumable session, newest first (the core's own order).
    sessions: Vec<SessionSummary>,
    /// Indices into `sessions` that match `query`, in the same order.
    matches: Vec<usize>,
    /// Selected row, as an index into `matches`.
    selected: usize,
    /// First visible row — the scroll window's origin, kept so a long history
    /// browses instead of repainting a hundred rows.
    top: usize,
    /// The search text typed into the picker (not the composer).
    query: String,
    /// Whether the pinned preview pane is shown. On by default: recognizing
    /// a conversation is what the screen is FOR, and the preview is what does
    /// the recognizing. Ctrl+E hides it when a longer list matters more.
    expanded: bool,
    /// "Now" in epoch millis, captured when the picker opened: relative times
    /// must not drift row-to-row while the list is up.
    now_ms: u64,
    /// The session the app is on right now, when there is one. It stays in the
    /// list — picking it is how a cleared screen gets its conversation back —
    /// but it is marked so nobody wonders which one they are looking at.
    current_id: Option<String>,
    /// Where this was opened from; decides what Esc is called.
    context: Context,
    /// List rows the screen currently has room for, measured each frame.
    viewport: usize,
    /// Ctrl+D was pressed: the footer asks, and `y` deletes the selection.
    confirming_delete: bool,
    /// The session whose deletion was confirmed, for [`run`] to carry out.
    delete_request: Option<String>,
    /// Why the last deletion did not happen, until the next key.
    notice: Option<String>,
}

impl SessionPicker {
    /// A picker over `sessions` (already newest-first), with everything
    /// matching and the newest selected.
    pub fn new(
        sessions: Vec<SessionSummary>,
        now_ms: u64,
        current_id: Option<String>,
        context: Context,
    ) -> Self {
        let matches = (0..sessions.len()).collect();
        Self {
            sessions,
            matches,
            selected: 0,
            top: 0,
            query: String::new(),
            expanded: true,
            now_ms,
            current_id,
            context,
            viewport: DEFAULT_VIEWPORT,
            confirming_delete: false,
            delete_request: None,
            notice: None,
        }
    }

    /// Tell the picker how many list rows the screen has room for. Called with
    /// the measured height before each draw, so browsing follows the window
    /// the user can actually see.
    fn set_viewport(&mut self, rows: usize) {
        self.viewport = rows.max(1);
        self.scroll_to_selection();
    }

    /// Move the selection by `delta`, wrapping, and scroll the window to keep
    /// it visible.
    fn move_sel(&mut self, delta: isize) {
        if self.matches.is_empty() {
            return;
        }
        let len = self.matches.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
        self.scroll_to_selection();
    }

    /// Type into the search box: refilter and re-anchor the selection.
    fn insert(&mut self, ch: char) {
        self.query.push(ch);
        self.refilter();
    }

    /// Backspace in the search box; a no-op on an empty query (Esc closes).
    fn backspace(&mut self) {
        if self.query.pop().is_some() {
            self.refilter();
        }
    }

    /// Open/close the detail pane for the selected session.
    fn toggle_expand(&mut self) {
        self.expanded = !self.expanded;
    }

    /// The selected session's id, or `None` when there is nothing to resume.
    ///
    /// A damaged transcript refuses here rather than in the caller: the core's
    /// reader is strict, so resuming one starts over with an empty context and
    /// appends to the broken log. The pane says so on the row itself.
    fn confirm(&self) -> Option<String> {
        self.selection()
            .filter(|session| !session.transcript.damaged)
            .map(|s| s.transcript.id.clone())
    }

    /// Ctrl+D: ask before deleting the selected session. The one the app is
    /// on is refused.
    fn ask_delete(&mut self) {
        let Some(session) = self.selection() else {
            return;
        };
        if self.current_id.as_deref() == Some(session.transcript.id.as_str()) {
            self.notice = Some("The current session can't be deleted".to_string());
        } else {
            self.confirming_delete = true;
        }
    }

    /// Fold the outcome of deleting `id`: its row goes and the selection
    /// stays where it was, or the footer says why it is still there.
    fn on_deleted(&mut self, id: &str, outcome: anyhow::Result<()>) {
        if let Err(e) = outcome {
            self.notice = Some(format!("Not deleted: {e:#}"));
            return;
        }
        let (selected, top) = (self.selected, self.top);
        self.sessions.retain(|s| s.transcript.id != id);
        self.refilter();
        self.selected = selected.min(self.matches.len().saturating_sub(1));
        self.top = top.min(self.selected);
    }

    /// The selected session, if any row matches.
    fn selection(&self) -> Option<&SessionSummary> {
        self.matches
            .get(self.selected)
            .map(|&idx| &self.sessions[idx])
    }

    /// Recompute `matches` for the current query.
    fn refilter(&mut self) {
        self.matches = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| self.hit(session).is_some())
            .map(|(idx, _)| idx)
            .collect();
        self.selected = 0;
        self.top = 0;
    }

    /// Where the query hit this session, if it did.
    ///
    /// A plain case-insensitive substring, over the title AND the tail of the
    /// conversation — a session is often remembered by something said in it
    /// rather than by how it opened. That is only defensible because the row
    /// then SHOWS the line it matched: a filter that hides its own reasons
    /// looks broken, which is exactly what an unexplained `cat readme` row
    /// under the query "md" looks like.
    fn hit(&self, session: &SessionSummary) -> Option<Hit> {
        if self.query.is_empty() {
            return Some(Hit::Title);
        }
        let needle = self.query.to_lowercase();
        if session.label().to_lowercase().contains(&needle) {
            return Some(Hit::Title);
        }
        session
            .transcript
            .preview
            .iter()
            .position(|line| line.text.to_lowercase().contains(&needle))
            .map(Hit::Said)
    }

    /// Keep `selected` inside the visible window.
    fn scroll_to_selection(&mut self) {
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + self.viewport {
            self.top = self.selected + 1 - self.viewport;
        }
    }

    // ── keyboard ─────────────────────────────────────────────────────────

    /// Fold one terminal event; `Some` ends the picker.
    ///
    /// Printable keys go to the search field, so nothing typed while browsing
    /// can escape into the session underneath.
    fn on_term_event(&mut self, ev: CtEvent) -> Option<Picked> {
        match ev {
            // Press only: Kitty-protocol terminals also send Release/Repeat.
            CtEvent::Key(key) if key.kind == KeyEventKind::Press => self.on_key(key),
            // The search field is one line: a paste's line breaks are dropped.
            CtEvent::Paste(text) => {
                self.confirming_delete = false;
                text.chars()
                    .filter(|c| !c.is_control())
                    .for_each(|c| self.insert(c));
                None
            }
            _ => None,
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> Option<Picked> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        self.notice = None;
        // Any key answers the question; only `y` says yes. Ctrl+D and Enter
        // do not: a held key would delete, or resume, the sessions after it.
        let confirming = std::mem::take(&mut self.confirming_delete);
        match key.code {
            KeyCode::Char('c') if ctrl => return Some(Picked::Quit),
            KeyCode::Char('d') if ctrl => self.ask_delete(),
            KeyCode::Char('y') if confirming && key.modifiers.is_empty() => {
                self.delete_request = self.selection().map(|s| s.transcript.id.clone());
            }
            KeyCode::Enter | KeyCode::Esc if confirming => {}
            KeyCode::Char('e') if ctrl => self.toggle_expand(),
            KeyCode::Up => self.move_sel(-1),
            KeyCode::Down => self.move_sel(1),
            KeyCode::PageUp => self.move_sel(-(self.viewport as isize)),
            KeyCode::PageDown => self.move_sel(self.viewport as isize),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Char(c) if !ctrl => self.insert(c),
            // Enter with nothing matching is not a pick — there is nothing to
            // resume, and closing the screen would look like one.
            KeyCode::Enter => return self.confirm().map(Picked::Session),
            KeyCode::Esc => return Some(Picked::Cancelled),
            _ => {}
        }
        None
    }

    // ── painting ─────────────────────────────────────────────────────────
    //
    // Colour is rationed to one loud thing. Brand red marks the selection —
    // the lone fish and the title it sits on — and appears nowhere else, not
    // even in the screen's own heading, so where you are is never in
    // question. Ink carries titles, muted ages and quoted replies, dim
    // everything structural. A fifth role would be decoration and does not
    // get one.

    /// The whole screen: title, search field, grouped list, pinned pane,
    /// hints. Returns where the hardware cursor belongs — inside the search
    /// field, because that is the one place typing goes.
    fn render_frame(&mut self, frame: &mut ratatui::Frame, workspace: &str) {
        let area = frame.area();
        let width = area.width as usize;
        let pane_available = area.height >= PANE_MIN_HEIGHT;
        let hints = self.hint_lines(width, pane_available);
        let pane = self.pane_height(area.height);

        let chunks = Layout::vertical([
            Constraint::Length(1), // blank
            Constraint::Length(2), // title + subtitle
            Constraint::Length(2), // blank + search field
            Constraint::Length(1), // blank
            Constraint::Min(1),    // the list
            Constraint::Length(pane as u16),
            Constraint::Length(hints.len() as u16 + 1),
        ])
        .split(area);

        // The window follows the rows the screen actually has, minus the
        // group label and more-indicator that may share them.
        self.set_viewport(chunks[4].height.saturating_sub(3).max(1) as usize);

        let buf = frame.buffer_mut();
        Paragraph::new(self.header_lines(workspace)).render(chunks[1], buf);
        Paragraph::new(vec![Line::raw(""), self.search_line(width)]).render(chunks[2], buf);
        let list = self.list_lines(width, chunks[4].height as usize);
        Paragraph::new(list).render(chunks[4], buf);
        if pane > 0 {
            Paragraph::new(self.pane_lines(width)).render(chunks[5], buf);
        }
        let mut footer = vec![Line::raw("")];
        footer.extend(hints);
        Paragraph::new(footer).render(chunks[6], buf);

        frame.set_cursor_position(self.caret_position(chunks[2]));
    }

    /// Rows the pinned pane gets: none when the user hid it, and none on a
    /// screen too short to afford both a list and a preview.
    fn pane_height(&self, screen_height: u16) -> usize {
        if self.expanded && screen_height >= PANE_MIN_HEIGHT && self.selection().is_some() {
            PANE_ROWS
        } else {
            0
        }
    }

    /// Title and subtitle. The subtitle answers the question a missing session
    /// always raises — which workspace am I looking at? — since transcripts
    /// live per workspace and nowhere else.
    fn header_lines(&self, workspace: &str) -> Vec<Line<'static>> {
        let total = self.sessions.len();
        vec![
            ui::heading("Resume a session"),
            ui::caption(format!(
                "Workspace {workspace}  {}  {total} session{}",
                theme::glyph::DOT,
                if total == 1 { "" } else { "s" }
            )),
        ]
    }

    /// The search field: a label, what has been typed, and — only while it is
    /// narrowing anything — how much it narrowed to.
    fn search_line(&self, width: usize) -> Line<'static> {
        let dim = Style::default().fg(theme::dim());
        let mut spans = vec![Span::raw(ui::MARGIN), Span::styled(ui::FIND, dim)];
        if self.query.is_empty() {
            spans.push(Span::styled(
                "Type to narrow the list".to_string(),
                Style::default().fg(theme::dim()),
            ));
        } else {
            spans.push(Span::styled(
                self.query.clone(),
                Style::default().fg(theme::ink()),
            ));
        }
        if self.query.is_empty() {
            return Line::from(spans);
        }
        let count = format!("{} of {}  ", self.matches.len(), self.sessions.len());
        let used = ui::cols(ui::MARGIN) + ui::cols(ui::FIND) + ui::cols(&self.query);
        let gap = width.saturating_sub(used + ui::cols(&count)).max(2);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(count, dim));
        Line::from(spans)
    }

    /// Where the terminal cursor sits: after the typed query, so the field
    /// behaves like a field.
    fn caret_position(&self, area: Rect) -> ratatui::layout::Position {
        let col = ui::cols(ui::MARGIN) + ui::cols(ui::FIND) + ui::cols(&self.query);
        ratatui::layout::Position::new(
            area.x + col.min(area.width.saturating_sub(1) as usize) as u16,
            area.y + 1,
        )
    }

    /// The list: time-group labels, the visible window of rows, and the
    /// counts of what sits outside it.
    ///
    /// Filled twice when it has to be. The first pass uses every row on
    /// offer; if anything was left over, the second pass repacks one row
    /// shorter so the "older below" count has a line of its own. A list that
    /// silently stops looks complete, which is the one thing it is not.
    fn list_lines(&self, width: usize, available: usize) -> Vec<Line<'static>> {
        if self.matches.is_empty() {
            return clip_all(self.empty_lines(), width);
        }
        let dim = Style::default().fg(theme::dim());
        let mut out = Vec::new();
        if self.top > 0 {
            out.push(Line::from(Span::styled(
                format!("{}     {} newer above", ui::MARGIN, self.top),
                dim,
            )));
        }
        let budget = available.saturating_sub(out.len());
        let (rows, shown) = match self.fill(budget) {
            (rows, shown) if self.top + shown == self.matches.len() => (rows, shown),
            _ => self.fill(budget.saturating_sub(1)),
        };
        out.extend(rows);
        let remaining = self.matches.len() - (self.top + shown);
        if remaining > 0 {
            // Anchored to the bottom of the list, opposite its "newer above"
            // twin, so the window has two edges instead of one and a ragged
            // gap where the groups did not divide evenly.
            while out.len() + 1 < available {
                out.push(Line::raw(""));
            }
            out.push(Line::from(Span::styled(
                format!("{}     {remaining} older below", ui::MARGIN),
                dim,
            )));
        }
        clip_all(out, width)
    }

    /// Lay out as many sessions from `top` as fit in `budget` rows, with a
    /// group label wherever the elapsed-time bucket changes. Returns the rows
    /// and how many sessions they covered.
    ///
    /// A label is only ever emitted with its first row underneath: a heading
    /// stranded at the bottom of the window reads as a list that broke.
    fn fill(&self, budget: usize) -> (Vec<Line<'static>>, usize) {
        let dim = Style::default().fg(theme::dim());
        let mut rows = Vec::new();
        let mut bucket = None;
        let mut shown = 0;
        for row in self.top..self.matches.len() {
            let session = &self.sessions[self.matches[row]];
            let label = bucket_label(self.now_ms, session.transcript.updated_ms);
            let lines = self.session_lines(session, row == self.selected);
            let lead = usize::from(bucket != Some(label))
                + usize::from(shown > 0 && bucket != Some(label));
            if rows.len() + lead + lines.len() > budget {
                break;
            }
            if bucket != Some(label) {
                bucket = Some(label);
                if shown > 0 {
                    rows.push(Line::raw(""));
                }
                rows.push(Line::from(vec![
                    Span::raw(ui::MARGIN),
                    Span::styled(label.to_string(), dim),
                ]));
            }
            rows.extend(lines);
            shown += 1;
        }
        (rows, shown)
    }

    /// Nothing to show — and what to press about it. An empty screen is an
    /// instruction, not an apology.
    fn empty_lines(&self) -> Vec<Line<'static>> {
        let dim = Style::default().fg(theme::dim());
        let (what, how) = if self.sessions.is_empty() {
            (
                "No sessions in this workspace yet".to_string(),
                match self.context {
                    Context::Launch => "esc starts one",
                    Context::InSession => "esc goes back",
                },
            )
        } else {
            (
                format!("Nothing matches {:?}", self.query),
                "backspace widens the search",
            )
        };
        vec![
            Line::from(vec![
                Span::raw(ui::MARGIN),
                Span::styled(what, Style::default().fg(theme::muted())),
            ]),
            Line::raw(""),
            Line::from(vec![
                Span::raw(ui::MARGIN),
                Span::styled(how.to_string(), dim),
            ]),
        ]
    }

    /// One session's rows: the marker, the age, the title — and, when the
    /// query matched something that was SAID rather than the title, the line
    /// it matched, quoted underneath in the transcript's own idiom.
    ///
    /// The matched text is underlined wherever it appears, so a filtered list
    /// shows its reasons instead of asking you to take them on faith.
    fn session_lines(&self, session: &SessionSummary, selected: bool) -> Vec<Line<'static>> {
        let title_style = ui::name_style(selected);
        // A named session shows its name; an unnamed one shows what it opened
        // with. The name is the whole point of naming.
        let title = session.label().to_string();
        let mut spans = vec![
            ui::marker(selected),
            Span::styled(
                format!(
                    "{:<AGE_WIDTH$}",
                    short_age(self.now_ms, session.transcript.updated_ms)
                ),
                Style::default().fg(theme::muted()),
            ),
        ];
        spans.extend(highlight(&title, &self.query, title_style));
        if self.current_id.as_deref() == Some(session.transcript.id.as_str()) {
            spans.push(Span::styled(
                format!("  {} current", theme::glyph::DOT),
                Style::default().fg(theme::dim()),
            ));
        }
        if session.transcript.damaged {
            spans.push(Span::styled(
                format!("  {} damaged", theme::glyph::DOT),
                Style::default().fg(theme::error()),
            ));
        }
        let mut out = vec![Line::from(spans)];
        if let Some(Hit::Said(idx)) = self.hit(session) {
            if let Some(line) = session.transcript.preview.get(idx) {
                out.push(self.quoted_match(line));
            }
        }
        out
    }

    /// The matched conversation line, quoted under its row: indented to the
    /// title column, marked with the same gutter the chat uses for what you
    /// said, and windowed so the match itself is always visible.
    fn quoted_match(&self, line: &PreviewLine) -> Line<'static> {
        let indent = ui::MARKER_W + AGE_WIDTH;
        let gutter = if line.role == "user" {
            format!("{} ", theme::glyph::GUTTER)
        } else {
            "  ".to_string()
        };
        let mut spans = vec![Span::styled(
            format!("{}{gutter}", " ".repeat(indent)),
            Style::default().fg(theme::dim()),
        )];
        spans.extend(highlight(
            &window_around_match(&line.text, &self.query, QUOTE_CHARS),
            &self.query,
            Style::default().fg(theme::dim()),
        ));
        Line::from(spans)
    }

    /// The pinned pane: the selected session's facts, then the tail of its
    /// conversation in the chat's own idiom — the `▌` gutter for what you
    /// said, an indent for what came back — so it reads as an excerpt of the
    /// transcript rather than a description of one.
    fn pane_lines(&self, width: usize) -> Vec<Line<'static>> {
        let Some(session) = self.selection() else {
            return Vec::new();
        };
        let dim = Style::default().fg(theme::dim());
        let rule_w = width.saturating_sub(ui::cols(ui::MARGIN) * 2);
        let mut out = vec![
            Line::raw(""),
            Line::from(vec![
                Span::raw(ui::MARGIN),
                Span::styled(theme::glyph::H.repeat(rule_w), dim),
            ]),
            Line::from(vec![
                Span::raw(ui::MARGIN),
                Span::styled(
                    short_session_id(&session.transcript.id),
                    Style::default().fg(theme::muted()),
                ),
                Span::styled(format!("   {}", self.facts(session)), dim),
            ]),
            Line::raw(""),
        ];
        if session.transcript.damaged {
            out.push(Line::from(vec![
                Span::raw(ui::MARGIN),
                Span::styled(
                    "a line of this transcript will not parse — resuming it \
                     would start over with an empty context, so enter is refused"
                        .to_string(),
                    Style::default().fg(theme::error()),
                ),
            ]));
            out.push(Line::raw(""));
        }
        let tail = session
            .transcript
            .preview
            .iter()
            .rev()
            .take(PREVIEW_LINES)
            .rev()
            .collect::<Vec<_>>();
        for line in tail {
            let (gutter, style) = if line.role == "user" {
                (
                    Span::styled(
                        format!("{}{} ", ui::MARGIN, theme::glyph::GUTTER),
                        Style::default().fg(theme::brand_soft()),
                    ),
                    Style::default().fg(theme::ink()),
                )
            } else {
                (
                    Span::raw(format!("{}  ", ui::MARGIN)),
                    Style::default().fg(theme::muted()),
                )
            };
            out.push(Line::from(vec![
                gutter,
                Span::styled(line.text.clone(), style),
            ]));
        }
        clip_all(out, width)
    }

    /// The facts strip: when it ran, how long it got, whether resuming will
    /// pick up a folded context.
    fn facts(&self, session: &SessionSummary) -> String {
        let dot = theme::glyph::DOT;
        let mut facts = format!(
            "Started {} {dot} updated {} {dot} {}",
            relative_age(self.now_ms, session.transcript.created_ms),
            relative_age(self.now_ms, session.transcript.updated_ms),
            prompt_label(session.transcript.turns),
        );
        if session.transcript.compacted {
            facts.push_str(&format!(" {dot} context compacted"));
        }
        facts
    }

    /// The key hints. Spelled by [`ui::hints`] like every other screen; only
    /// the verbs are this screen's own — and Esc is named for what it
    /// actually does from here. A pending deletion asks here instead, and one
    /// that failed says why above them.
    fn hint_lines(&self, width: usize, pane_available: bool) -> Vec<Line<'static>> {
        let alert = |text: String| {
            let style = Style::default().fg(theme::error());
            let line = Line::from(vec![Span::raw(ui::MARGIN), Span::styled(text, style)]);
            clip_all(vec![line], width)
        };
        if let Some(session) = self.selection().filter(|_| self.confirming_delete) {
            let mut out = alert(format!("Delete for good? {}", session.label()));
            out.extend(ui::hints(&[("y", "delete"), ("esc", "cancel")], width));
            return out;
        }
        let mut pairs = vec![("↑↓", "browse"), ("enter", "resume")];
        // Never offer a preview a short screen has no room for.
        if pane_available {
            pairs.push((
                "ctrl+e",
                if self.expanded {
                    "hide preview"
                } else {
                    "show preview"
                },
            ));
        }
        pairs.push(("ctrl+d", "delete"));
        pairs.push((
            "esc",
            match self.context {
                Context::Launch => "start new",
                Context::InSession => "cancel",
            },
        ));
        pairs.push(("ctrl+c", "quit"));
        let mut out = self.notice.clone().map(alert).unwrap_or_default();
        out.extend(ui::hints(&pairs, width));
        out
    }
}

/// Underline the query wherever it appears in `text`, keeping the row's own
/// colour. Underline rather than a colour: red belongs to the selection, and a
/// search hit is emphasis, not a second kind of importance.
fn highlight(text: &str, query: &str, base: Style) -> Vec<Span<'static>> {
    let Some((at, end)) = ui::find_fold(text, query) else {
        return vec![Span::styled(text.to_string(), base)];
    };
    vec![
        Span::styled(text[..at].to_string(), base),
        Span::styled(
            text[at..end].to_string(),
            base.add_modifier(Modifier::UNDERLINED),
        ),
        Span::styled(text[end..].to_string(), base),
    ]
}

/// A `max` character window of `text` centred on the query, with `…` where it
/// was cut. Quoting the first N characters would routinely miss the match the
/// quote exists to show.
fn window_around_match(text: &str, query: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max || query.is_empty() {
        return chars.into_iter().take(max).collect();
    }
    let at = ui::find_fold(text, query)
        .map(|(byte, _)| text[..byte].chars().count())
        .unwrap_or(0);
    // Keep a little of what came before the match, so it reads as a sentence.
    let start = at
        .saturating_sub(max / 4)
        .min(chars.len().saturating_sub(max));
    let end = (start + max).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push_str(theme::glyph::LEAD);
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push_str(theme::glyph::LEAD);
    }
    out
}

/// The elapsed-time bucket a session falls in.
///
/// Elapsed, not calendar: with no date library in reach, "today" would be a
/// claim we cannot back up, while "past day" is exactly what we measured.
fn bucket_label(now_ms: u64, then_ms: u64) -> &'static str {
    match now_ms.saturating_sub(then_ms) / 1_000 {
        0..=3_599 => "Past hour",
        3_600..=86_399 => "Past day",
        86_400..=604_799 => "Past week",
        604_800..=2_591_999 => "Past month",
        _ => "Older",
    }
}

/// The age as a list row shows it: one token, no "ago" — the column header is
/// the group label above it, and every row in a group reads the same way.
fn short_age(now_ms: u64, then_ms: u64) -> String {
    if then_ms == 0 {
        return "—".to_string();
    }
    let secs = now_ms.saturating_sub(then_ms) / 1_000;
    match secs {
        0..=59 => "now".to_string(),
        60..=3_599 => format!("{}m", secs / 60),
        3_600..=86_399 => format!("{}h", secs / 3_600),
        86_400..=2_591_999 => format!("{}d", secs / 86_400),
        2_592_000..=31_535_999 => format!("{}mo", secs / 2_592_000),
        _ => format!("{}y", secs / 31_536_000),
    }
}

/// A session id shortened to its distinguishing half — the random suffix, not
/// the shared millis prefix — which is also what `sakana resume <id>` takes
/// back. Mirrors the chat's own `/status` abbreviation.
fn short_session_id(id: &str) -> String {
    match id.rsplit_once('-') {
        Some((_, suffix)) if !suffix.is_empty() => suffix.to_string(),
        _ => id.chars().take(8).collect(),
    }
}

/// Run the selector on the alternate screen until the user picks, cancels, or
/// quits. `delete` removes a session the user confirmed deleting.
///
/// The loop is deliberately plain — no ticks, no animation: the screen only
/// changes when a key does something, so it repaints on input alone.
pub async fn run(
    guard: &mut TerminalGuard,
    term_rx: &mut mpsc::UnboundedReceiver<CtEvent>,
    sessions: Vec<SessionSummary>,
    current_id: Option<String>,
    context: Context,
    workspace: &str,
    delete: impl Fn(&str) -> anyhow::Result<()>,
) -> anyhow::Result<Picked> {
    let mut picker = SessionPicker::new(sessions, now_millis(), current_id, context);
    loop {
        guard.draw(|frame| picker.render_frame(frame, workspace))?;
        let Some(ev) = term_rx.recv().await else {
            // The input thread ended: treat it as a quit, not a pick.
            return Ok(Picked::Quit);
        };
        if let Some(picked) = picker.on_term_event(ev) {
            return Ok(picked);
        }
        if let Some(id) = picker.delete_request.take() {
            let outcome = delete(&id);
            picker.on_deleted(&id, outcome);
        }
    }
}

/// How many recent sessions the banner lists.
const BANNER_RECENT: usize = 4;

/// The latest sessions of `project` other than `current`, as `(title, age)`
/// for the banner. A store that cannot be read lists nothing.
pub(super) fn recent(store: &SessionStore, project: &Path, current: &str) -> Vec<(String, String)> {
    let now_ms = now_millis();
    store
        .list(Some(project))
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.id != current && !row.label().trim().is_empty())
        .take(BANNER_RECENT)
        .map(|row| {
            (
                row.label().to_string(),
                relative_age(now_ms, row.updated_ms),
            )
        })
        .collect()
}

/// Wall-clock now, in epoch millis — what the relative times measure against.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Clip every row to the screen's width, marking what was cut. ONE pass over
/// the finished screen, so no row-building helper has to remember to do it.
///
/// A row that ran out of room ends in `…`: a title or a quoted reply cut
/// mid-word reads as a rendering fault, while an ellipsis reads as a title
/// that is longer than the window.
fn clip_all(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|line| {
            let painted: usize = line
                .spans
                .iter()
                .map(|span| ui::cols(span.content.as_ref()))
                .sum();
            if painted <= width || width == 0 {
                return clip_row(line.spans, width);
            }
            let mut clipped = clip_row(line.spans, width - 1);
            clipped.spans.push(Span::styled(
                theme::glyph::LEAD.to_string(),
                Style::default().fg(theme::dim()),
            ));
            clipped
        })
        .collect()
}

/// `12 prompts` / `1 prompt`, the conversation-length label.
fn prompt_label(turns: usize) -> String {
    format!("{turns} prompt{}", if turns == 1 { "" } else { "s" })
}

/// Coarse relative time ("just now", "15m ago", "3d ago"). Relative only, on
/// purpose: it is what tells sessions apart at a glance, and it needs no
/// calendar dependency.
fn relative_age(now_ms: u64, then_ms: u64) -> String {
    if then_ms == 0 {
        return "unknown".to_string();
    }
    let secs = now_ms.saturating_sub(then_ms) / 1_000;
    match secs {
        0..=44 => "just now".to_string(),
        45..=5_399 => format!("{}m ago", (secs + 30) / 60),
        5_400..=79_199 => format!("{}h ago", (secs + 1_800) / 3_600),
        79_200..=2_591_999 => format!("{}d ago", (secs + 43_200) / 86_400),
        2_592_000..=31_535_999 => format!("{}mo ago", secs / 2_592_000),
        _ => format!("{}y ago", secs / 31_536_000),
    }
}
// ── tests ─────────────────────────────────────────────────────────────────
// Drives the real picker state and asserts on the visible text rebuilt from
// spans — the rows a user would read, not our internal indices.
#[cfg(test)]
mod tests {
    use super::*;
    use sakanacode_core::transcript::TranscriptSummary;

    /// A realistic wall clock, so ages of weeks and months can be expressed
    /// as offsets from it without underflowing.
    const NOW: u64 = 1_786_500_000_000;
    const MINUTE: u64 = 60_000;
    const DAY: u64 = 24 * 60 * MINUTE;

    fn session(id: &str, title: &str, age_minutes: u64, turns: usize) -> SessionSummary {
        SessionSummary {
            name: None,
            transcript: TranscriptSummary {
                id: id.to_string(),
                created_ms: NOW - age_minutes * MINUTE - MINUTE,
                updated_ms: NOW - age_minutes * MINUTE,
                turns,
                title: title.to_string(),
                preview: vec![
                    PreviewLine {
                        role: "user".to_string(),
                        text: title.to_string(),
                    },
                    PreviewLine {
                        role: "assistant".to_string(),
                        text: format!("done with {title}"),
                    },
                ],
                compacted: false,
                damaged: false,
            },
        }
    }

    /// A picker in the mid-session context (the one with a `current_id`),
    /// sized to a fixed viewport so window assertions are stable.
    fn picker(sessions: Vec<SessionSummary>) -> SessionPicker {
        let mut p = SessionPicker::new(sessions, NOW, Some("live".to_string()), Context::InSession);
        p.set_viewport(VIEWPORT);
        p
    }

    /// List rows the tests give the picker.
    const VIEWPORT: usize = 8;

    fn flat(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn two() -> Vec<SessionSummary> {
        vec![
            session("a", "port the resume picker", 15, 4),
            session("b", "fix the flaky wasm test", 120, 12),
        ]
    }

    /// The row a session gets: marker, age, title — and nothing else, because
    /// everything else is in the pane.
    #[test]
    fn a_row_carries_the_marker_the_age_and_the_title() {
        let p = picker(two());
        let rows = flat(&p.list_lines(80, 40));
        let selected = rows
            .iter()
            .find(|r| r.contains(ui::MARKER))
            .expect("a marked row");
        assert!(selected.contains("15m"), "{rows:?}");
        assert!(selected.contains("port the resume picker"), "{rows:?}");
        assert!(
            !selected.contains("turn"),
            "length belongs to the pane, not the row: {rows:?}"
        );
        // The unselected row keeps the same columns, minus the fish.
        let other = rows
            .iter()
            .find(|r| r.contains("fix the flaky"))
            .expect("the second session");
        assert!(!other.contains(ui::MARKER), "{rows:?}");
        assert!(other.contains("2h"), "{rows:?}");
    }

    /// Rows are grouped by how long ago they ran — the one structure a
    /// single-workspace list really has.
    #[test]
    fn rows_are_grouped_by_elapsed_time() {
        let rows = flat(&picker(two()).list_lines(80, 40));
        assert_eq!(rows[0], "  Past hour", "{rows:?}");
        assert!(rows[1].contains("port the resume picker"), "{rows:?}");
        assert_eq!(rows[3], "  Past day", "{rows:?}");
        assert_eq!(bucket_label(NOW, NOW - 3 * DAY), "Past week");
        assert_eq!(bucket_label(NOW, NOW - 20 * DAY), "Past month");
        assert_eq!(bucket_label(NOW, 0), "Older");
    }

    #[test]
    fn arrows_move_and_wrap_the_selection() {
        let mut p = picker(two());
        assert_eq!(p.confirm().as_deref(), Some("a"));
        p.move_sel(1);
        assert_eq!(p.confirm().as_deref(), Some("b"));
        p.move_sel(1);
        assert_eq!(p.confirm().as_deref(), Some("a"), "wraps to the top");
        p.move_sel(-1);
        assert_eq!(p.confirm().as_deref(), Some("b"), "wraps backwards");
    }

    /// Search matches the title AND what was said, and re-anchors the
    /// selection so Enter never resumes a row that scrolled out of the match.
    #[test]
    fn search_filters_on_title_and_preview() {
        let mut p = picker(two());
        for ch in "flaky".chars() {
            p.insert(ch);
        }
        let search = flat(&[p.search_line(80)]).remove(0);
        assert!(search.contains("flaky"), "the field shows what was typed");
        assert!(search.contains("1 of 2"), "and how far it narrowed");
        assert_eq!(p.confirm().as_deref(), Some("b"));

        // Preview-only text still matches.
        for _ in 0.."flaky".len() {
            p.backspace();
        }
        for ch in "done with port".chars() {
            p.insert(ch);
        }
        assert_eq!(p.confirm().as_deref(), Some("a"));
    }

    /// An empty field explains itself and reports no count — there is nothing
    /// to count until it narrows something.
    #[test]
    fn the_empty_field_invites_typing() {
        let search = flat(&[picker(two()).search_line(80)]).remove(0);
        assert!(search.contains("Find"), "{search:?}");
        assert!(search.contains("Type to narrow the list"), "{search:?}");
        assert!(!search.contains("of 2"), "{search:?}");
    }

    /// The pane carries the facts and the tail of the conversation, in the
    /// chat's own idiom.
    #[test]
    fn the_pane_shows_the_facts_and_the_conversation_tail() {
        let p = picker(two());
        let pane = flat(&p.pane_lines(80));
        assert!(pane[1].trim().starts_with(theme::glyph::H), "a rule on top");
        assert!(pane[2].contains("Started 16m ago"), "{pane:?}");
        assert!(pane[2].contains("updated 15m ago"), "{pane:?}");
        assert!(pane[2].contains("4 prompts"), "{pane:?}");
        // The user's line keeps the transcript's gutter; the reply is indented.
        assert!(
            pane.iter()
                .any(|l| l.starts_with(&format!("  {} ", theme::glyph::GUTTER))),
            "{pane:?}"
        );
        assert!(
            pane.iter()
                .any(|l| l.contains("done with port the resume picker")),
            "{pane:?}"
        );
    }

    /// A compacted session says so: resuming it picks up a folded context,
    /// which is the one fact that changes what you get back.
    #[test]
    fn the_pane_flags_a_compacted_context() {
        let mut sessions = two();
        sessions[0].transcript.compacted = true;
        let pane = flat(&picker(sessions).pane_lines(80));
        assert!(pane[2].contains("context compacted"), "{pane:?}");
    }

    /// Ctrl+D asks, and only `y` deletes: any other key, a second Ctrl+D or
    /// Enter included, deletes nothing. The selection then stays in place.
    #[test]
    fn ctrl_d_deletes_only_once_y_confirms() {
        let ctrl_d = || KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut p = picker(vec![
            session("a", "first", 1, 1),
            session("b", "second", 2, 1),
            session("c", "third", 3, 1),
        ]);
        p.move_sel(1);

        p.on_key(ctrl_d());
        let asked = flat(&p.hint_lines(80, true));
        assert!(asked[0].contains("Delete for good? second"), "{asked:?}");
        assert!(p.on_key(key(KeyCode::Esc)).is_none(), "esc only cancels");
        p.on_key(ctrl_d());
        p.on_key(ctrl_d());
        assert_eq!(p.delete_request, None, "a held key does not confirm");
        p.on_term_event(CtEvent::Paste(String::new()));
        assert!(!p.confirming_delete, "a paste cancels");

        p.on_key(ctrl_d());
        assert!(p.on_key(key(KeyCode::Enter)).is_none(), "nothing resumes");
        assert_eq!(p.delete_request, None, "enter does not confirm");

        p.on_key(ctrl_d());
        p.on_key(key(KeyCode::Char('y')));
        assert!(p.query.is_empty(), "the answer is not typing");
        assert_eq!(p.delete_request.take().as_deref(), Some("b"));

        p.on_deleted("b", Err(anyhow::anyhow!("the session is open elsewhere")));
        let refused = flat(&p.hint_lines(80, true));
        assert!(refused[0].contains("Not deleted: the session is open"));
        assert_eq!(p.sessions.len(), 3);

        p.on_deleted("b", Ok(()));
        assert_eq!(p.confirm().as_deref(), Some("c"), "the next row moves up");
        p.on_deleted("c", Ok(()));
        assert_eq!(p.confirm().as_deref(), Some("a"));
        p.on_deleted("a", Ok(()));
        assert!(p.selection().is_none());
        p.on_key(ctrl_d());
        assert!(!p.confirming_delete, "nothing left to delete");
    }

    #[test]
    fn modified_y_does_not_confirm_deletion() {
        for modifier in [
            KeyModifiers::ALT,
            KeyModifiers::CONTROL,
            KeyModifiers::SHIFT,
        ] {
            let mut p = picker(two());
            p.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
            p.on_key(KeyEvent::new(KeyCode::Char('y'), modifier));
            assert!(p.delete_request.is_none());
            assert!(!p.confirming_delete);
        }
    }

    /// The session the app is on is never offered for deletion.
    #[test]
    fn ctrl_d_refuses_the_current_session() {
        let mut p = picker(two());
        p.current_id = p.selection().map(|s| s.transcript.id.clone());
        p.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(!p.confirming_delete);
        assert!(flat(&p.hint_lines(80, true))[0].contains("current session"));
    }

    /// The pane is on by default, hidden by ctrl+e, and never shown on a
    /// screen too short to afford both it and a list.
    #[test]
    fn the_pane_yields_to_a_short_screen() {
        let mut p = picker(two());
        assert_eq!(p.pane_height(30), PANE_ROWS, "on by default");
        p.toggle_expand();
        assert_eq!(p.pane_height(30), 0, "ctrl+e hides it");
        p.toggle_expand();
        assert_eq!(p.pane_height(PANE_MIN_HEIGHT - 1), 0, "no room for both");
    }

    /// A long history browses in a window that fits the screen, with both
    /// ends reporting what is outside it.
    #[test]
    fn long_lists_browse_in_a_window() {
        let many: Vec<SessionSummary> = (0..30)
            .map(|i| session(&format!("s{i}"), &format!("session {i}"), i as u64 * 90, 1))
            .collect();
        let mut p = picker(many);
        p.set_viewport(6);
        for _ in 0..12 {
            p.move_sel(1);
        }
        let rows = flat(&p.list_lines(80, 10));
        assert!(rows.len() <= 10, "the window fits the screen: {rows:?}");
        assert!(rows[0].contains("newer above"), "{rows:?}");
        assert!(rows.last().unwrap().contains("older below"), "{rows:?}");
        assert!(
            rows.iter().any(|r| r.contains(ui::MARKER)),
            "the selection stays visible: {rows:?}"
        );
    }

    /// Rows never exceed the width — they are painted into a fixed buffer,
    /// and an overflowing row would smear the frame.
    #[test]
    fn rows_are_clipped_to_the_width() {
        let long = session("x", &"very long title ".repeat(20), 5, 3);
        let p = picker(vec![long]);
        let painted = p
            .list_lines(40, 40)
            .into_iter()
            .chain(p.pane_lines(40))
            .chain(p.hint_lines(40, true));
        for line in painted {
            let w: usize = line
                .spans
                .iter()
                .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            assert!(w <= 40, "row overflows: {w}");
        }
    }

    /// The live session stays in the list — re-picking it is how a cleared
    /// screen gets its conversation back — but it is labelled.
    #[test]
    fn the_current_session_is_marked_in_the_list() {
        let mut sessions = two();
        sessions[1].transcript.id = "live".to_string();
        let rows = flat(&picker(sessions).list_lines(90, 40));
        let current = rows
            .iter()
            .find(|r| r.contains("fix the flaky"))
            .expect("the live session");
        assert!(current.contains("· current"), "{rows:?}");
        assert_eq!(rows.iter().filter(|r| r.contains("current")).count(), 1);
    }

    /// Both empty states name what happened and what to press about it.
    #[test]
    fn empty_states_give_directions() {
        let launch = SessionPicker::new(Vec::new(), NOW, None, Context::Launch);
        let rows = flat(&launch.list_lines(80, 40));
        assert!(
            rows[0].contains("No sessions in this workspace yet"),
            "{rows:?}"
        );
        assert!(rows[2].contains("esc starts one"), "{rows:?}");

        let mut p = picker(two());
        for ch in "zzz".chars() {
            p.insert(ch);
        }
        let rows = flat(&p.list_lines(80, 40));
        assert!(rows[0].contains("Nothing matches \"zzz\""), "{rows:?}");
        assert!(rows[2].contains("backspace"), "{rows:?}");
        assert_eq!(p.confirm(), None, "and nothing can be resumed");
    }

    #[test]
    fn ages_read_as_one_token_per_row() {
        assert_eq!(short_age(NOW, NOW), "now");
        assert_eq!(short_age(NOW, NOW - 15 * MINUTE), "15m");
        assert_eq!(short_age(NOW, NOW - 3 * 60 * MINUTE), "3h");
        assert_eq!(short_age(NOW, NOW - 48 * 60 * MINUTE), "2d");
        assert_eq!(short_age(NOW, 0), "—");
        // The pane keeps the spoken form.
        assert_eq!(relative_age(NOW, NOW - 15 * MINUTE), "15m ago");
        assert_eq!(relative_age(NOW, 0), "unknown");
    }

    /// The pane's id is the half that tells sessions apart, matching what
    /// `/status` prints and what `resume <id>` accepts.
    #[test]
    fn the_pane_id_is_the_distinguishing_half() {
        assert_eq!(short_session_id("1786500123456-a7c3f10e"), "a7c3f10e");
        assert_eq!(short_session_id("plain"), "plain");
    }

    // ── keys ─────────────────────────────────────────────────────────────

    fn key(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(c: char) -> CtEvent {
        CtEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn type_into(p: &mut SessionPicker, text: &str) {
        for c in text.chars() {
            assert_eq!(p.on_term_event(key(KeyCode::Char(c))), None);
        }
    }

    /// Search, then Enter: the selector answers with the session that was
    /// searched for, not the one that happened to be on top.
    #[test]
    fn typing_searches_and_enter_picks() {
        let mut p = picker(two());
        type_into(&mut p, "flaky");
        assert_eq!(
            p.on_term_event(key(KeyCode::Enter)),
            Some(Picked::Session("b".to_string()))
        );
    }

    /// Esc cancels and Ctrl+C quits — two different answers, because at
    /// launch one starts a session and the other must not.
    #[test]
    fn escape_cancels_and_ctrl_c_quits() {
        let mut p = picker(two());
        assert_eq!(p.on_term_event(key(KeyCode::Esc)), Some(Picked::Cancelled));
        let mut p = picker(two());
        assert_eq!(p.on_term_event(ctrl('c')), Some(Picked::Quit));
    }

    /// Ctrl+E toggles the pane instead of typing an `e` into the field, and
    /// arrows browse rather than moving a text cursor.
    #[test]
    fn ctrl_e_toggles_the_pane_and_arrows_browse() {
        let mut p = picker(two());
        assert_eq!(p.on_term_event(ctrl('e')), None);
        assert_eq!(p.pane_height(30), 0);
        assert!(p.query.is_empty(), "ctrl+e is not typing");
        assert_eq!(p.on_term_event(key(KeyCode::Down)), None);
        assert_eq!(p.confirm().as_deref(), Some("b"));
    }

    /// Enter with nothing matching is not a pick: there is nothing to resume,
    /// and closing the screen would look like one.
    #[test]
    fn enter_with_no_match_does_nothing() {
        let mut p = picker(two());
        type_into(&mut p, "zzz");
        assert_eq!(p.on_term_event(key(KeyCode::Enter)), None);
    }

    /// A paste goes into the search field as one line and never confirms.
    #[test]
    fn a_paste_types_into_the_search_field() {
        let mut p = picker(two());
        assert_eq!(
            p.on_term_event(CtEvent::Paste("no such\nsession\n".into())),
            None
        );
        assert_eq!(p.query, "no suchsession");
    }

    /// Key RELEASE events (Kitty-protocol terminals send them) must not
    /// double-fire the keymap.
    #[test]
    fn release_events_are_ignored() {
        let mut p = picker(two());
        let release = CtEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(p.on_term_event(release), None);
    }

    /// The footer names what Esc does, which differs by where the picker was
    /// opened from, and tracks the pane's state.
    #[test]
    fn the_footer_names_the_escape_hatch() {
        let in_session = flat(&picker(two()).hint_lines(120, true));
        assert!(in_session[0].contains("esc cancel"), "{in_session:?}");
        assert!(in_session[0].contains("hide preview"), "{in_session:?}");
        let launch = SessionPicker::new(two(), NOW, None, Context::Launch);
        assert!(
            flat(&launch.hint_lines(120, true))[0].contains("esc start new"),
            "at launch, esc starts a session"
        );
        // Narrow screens wrap the hints instead of clipping one mid-word.
        let narrow = flat(&picker(two()).hint_lines(40, true));
        assert!(narrow.len() > 1, "{narrow:?}");
        for row in &narrow {
            assert!(ui::cols(row) <= 40, "{row:?}");
        }
    }

    /// The caret sits at the end of what has been typed, so the field behaves
    /// like a field.
    #[test]
    fn the_caret_follows_the_query() {
        let mut p = picker(two());
        let area = Rect::new(0, 4, 80, 2);
        let empty = p.caret_position(area);
        type_into(&mut p, "fix");
        let typed = p.caret_position(area);
        assert_eq!(typed.y, empty.y, "same row");
        assert_eq!(typed.x, empty.x + 3, "one column per character");
    }

    // ── search ───────────────────────────────────────────────────────────

    fn said(role: &str, text: &str) -> PreviewLine {
        PreviewLine {
            role: role.to_string(),
            text: text.to_string(),
        }
    }

    /// Two sessions whose titles look alike; only one says the search term.
    fn lookalikes() -> Vec<SessionSummary> {
        let mut sessions = vec![
            session("a", "cat README.md for me", 4320, 2),
            session("b", "cat readme", 5760, 2),
        ];
        sessions[1].transcript.preview = vec![
            said("user", "cat readme"),
            said(
                "assistant",
                "Here is the top of README.md — the Sakana Code tagline first.",
            ),
        ];
        sessions
    }

    /// The row that matched on something SAID quotes the line it matched.
    /// Without this the filter looks broken: `md` leaving a row titled
    /// "cat readme" on screen has no visible reason to be there.
    #[test]
    fn a_body_match_quotes_the_line_it_matched() {
        let mut p = picker(lookalikes());
        for c in "md".chars() {
            p.insert(c);
        }
        let rows = flat(&p.list_lines(100, 40));
        let title = rows
            .iter()
            .position(|r| r.contains("cat readme") && !r.contains("README.md for me"))
            .expect("the lookalike row");
        assert!(
            rows[title + 1].contains("Here is the top of README.md"),
            "the matched line is quoted under its row: {rows:?}"
        );
        // The row whose TITLE matched explains itself and is not quoted.
        let matched_title = rows
            .iter()
            .position(|r| r.contains("cat README.md for me"))
            .expect("the title match");
        assert!(
            !rows[matched_title + 1].contains("Sakana Code tagline"),
            "{rows:?}"
        );
    }

    /// The hit is underlined wherever it shows — colour stays reserved for
    /// the selection.
    #[test]
    fn the_hit_is_underlined_in_place() {
        let mut p = picker(lookalikes());
        for c in "readme".chars() {
            p.insert(c);
        }
        let marked: Vec<String> = p
            .list_lines(100, 40)
            .into_iter()
            .flat_map(|line| line.spans)
            .filter(|span| span.style.add_modifier.contains(Modifier::UNDERLINED))
            .map(|span| span.content.to_string())
            .collect();
        assert!(!marked.is_empty(), "something is marked");
        for span in &marked {
            assert_eq!(span.to_lowercase(), "readme", "only the hit: {marked:?}");
        }
    }

    /// A match late in a long line is still visible: the quote is a window
    /// centred on the hit, not the first N characters.
    #[test]
    fn a_quote_is_windowed_around_the_hit() {
        let lead = "x".repeat(400);
        let windowed = window_around_match(&format!("{lead} needle at the end"), "needle", 40);
        assert!(windowed.contains("needle"), "{windowed:?}");
        assert!(windowed.starts_with(theme::glyph::LEAD), "{windowed:?}");
        assert!(windowed.chars().count() <= 42, "{windowed:?}");
        // A line that already fits is quoted whole, with no ellipsis.
        assert_eq!(window_around_match("short line", "line", 40), "short line");
    }

    /// Case folding can move byte offsets; an unhighlightable match degrades
    /// to plain text instead of panicking on a slice.
    #[test]
    fn highlighting_never_slices_mid_character() {
        let base = Style::default();
        assert_eq!(highlight("readme", "", base).len(), 1, "no query, no marks");
        assert_eq!(
            highlight("readme", "zzz", base).len(),
            1,
            "no hit, no marks"
        );
        assert_eq!(
            highlight("readme", "ADM", base).len(),
            3,
            "case-insensitive"
        );
        // Multi-byte text with a multi-byte query resolves or degrades, but
        // never panics.
        let _ = highlight("Straße für alle", "ß", base);
        let _ = highlight("日本語のセッション", "セッション", base);
    }

    /// A damaged transcript is listed — hiding it would be mysterious — but
    /// cannot be resumed: the core's reader is strict, so resuming it starts
    /// over with an empty context and appends to the broken log.
    #[test]
    fn a_damaged_session_is_shown_and_refused() {
        let mut sessions = two();
        sessions[0].transcript.damaged = true;
        let p = picker(sessions);

        let rows = flat(&p.list_lines(100, 40));
        let row = rows
            .iter()
            .find(|r| r.contains("port the resume picker"))
            .expect("the damaged session is still listed");
        assert!(row.contains("· damaged"), "{rows:?}");

        assert_eq!(p.confirm(), None, "enter is refused on it");
        let pane = flat(&p.pane_lines(100));
        assert!(
            pane.iter().any(|l| l.contains("will not parse")),
            "the pane says why: {pane:?}"
        );

        // Its neighbour is unaffected.
        let mut p = p;
        p.move_sel(1);
        assert_eq!(p.confirm().as_deref(), Some("b"));
    }

    /// A named session is listed and searched by its name; an unnamed one
    /// falls back to what it opened with.
    #[test]
    fn the_row_shows_the_name_when_there_is_one() {
        let mut sessions = two();
        sessions[0].name = Some("the flaky wasm hunt".to_string());
        let mut p = picker(sessions);

        let rows = flat(&p.list_lines(100, 40));
        assert!(
            rows.iter().any(|r| r.contains("the flaky wasm hunt")),
            "{rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.contains("port the resume picker")),
            "the name replaces the opening prompt: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.contains("fix the flaky wasm test")),
            "{rows:?}"
        );

        // Searching finds it by its name, and the hit is marked in place.
        for c in "hunt".chars() {
            p.insert(c);
        }
        assert_eq!(p.confirm().as_deref(), Some("a"));
        let marked: Vec<String> = p
            .list_lines(100, 40)
            .into_iter()
            .flat_map(|line| line.spans)
            .filter(|span| span.style.add_modifier.contains(Modifier::UNDERLINED))
            .map(|span| span.content.to_string())
            .collect();
        assert_eq!(marked, vec!["hunt"], "the name carries the hit");
    }
}
