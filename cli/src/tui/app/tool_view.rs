//! The Ctrl+O tool call view: the session's tool calls on the alternate
//! screen, the selected one open with its whole input and result.
//!
//! Printed rows belong to the terminal's scrollback and cannot open in place,
//! so the view takes a screen of its own. The session keeps running under it:
//! the loop still folds core events, calls arrive here as they happen, and
//! the transcript rows they commit print once the view closes (`runtime`).
//!
//! The list ([`super::tool`]) is read from the transcript and the running turn
//! on every frame, so a resumed session lists what the live one did. The view
//! keeps only where the reader is.

use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::super::toolcard::Detail;
use super::super::{theme, ui, working};
use super::op::Operation;
use super::tool::{tool_items, Item};
use super::{App, Block};
use crate::textutils::clip_text;

/// Where the reader is: the call that is open and the rows on screen.
pub(super) struct ToolView {
    /// The call being read, counted over the session's calls in start
    /// order. `None` rides the newest call as calls arrive.
    selected: Option<usize>,
    /// The call Enter folded back to its header.
    folded: Option<usize>,
    /// First list row on screen.
    top: usize,
    /// PgUp/PgDn placed the window, so redraws leave it there.
    paged: bool,
    /// List rows the last frame showed, the size of a page.
    page: usize,
    /// The open call's rows, with the call, width and running state they
    /// were wrapped for. A finished call never changes, so the redraw every
    /// tick reuses them instead of wrapping a long result again.
    wrapped: Option<((usize, usize, bool), Vec<Line<'static>>)>,
}

impl ToolView {
    /// The selected call, `last` being the newest call's index.
    fn current(&self, last: usize) -> usize {
        self.selected.map_or(last, |at| at.min(last))
    }

    /// Select call `at`; landing on the newest rides it again.
    fn select(&mut self, at: usize, last: usize) {
        self.selected = (at < last).then_some(at);
        self.folded = None;
        self.paged = false;
    }

    /// Move the window a page up or down; the next frame clamps it. Paging
    /// is reading, so the selection stays on `current` while calls arrive.
    fn page_by(&mut self, current: usize, down: bool) {
        let step = self.page.saturating_sub(1).max(1);
        self.top = if down {
            self.top + step
        } else {
            self.top.saturating_sub(step)
        };
        self.selected = Some(current);
        self.paged = true;
    }

    /// The `h` list rows on screen. A redraw comes every tick, so only those
    /// rows are built: a prompt or a shut call is one row, so the layout is
    /// known before any card but the open one is drawn.
    fn window(
        &mut self,
        items: &[Item],
        frame: u64,
        width: usize,
        h: usize,
        cwd: &Path,
    ) -> Vec<Line<'static>> {
        let calls = items.iter().filter(|item| item.is_call()).count();
        let last = calls.saturating_sub(1);
        let sel = self.current(last);
        let open = self.folded != Some(sel);

        // Each item's height; a prompt after the first has a blank above it.
        let mut heights = Vec::with_capacity(items.len());
        // The selected call's rows, from its prompt when it is the first
        // call under one: scrolling to the call keeps what it answers.
        let mut selected = 0..0;
        let mut prompt_at = None;
        let (mut total, mut at) = (0, 0);
        for item in items {
            let height = match item {
                Item::Prompt(_) => {
                    let blank = usize::from(total > 0);
                    prompt_at = Some(total + blank);
                    1 + blank
                }
                Item::Tool { .. } => {
                    let is_sel = at == sel;
                    at += 1;
                    let height = if is_sel && open {
                        // A running call's header moves with the frame.
                        let key = (sel, width, item.is_running());
                        if key.2 || self.wrapped.as_ref().map(|(k, _)| *k) != Some(key) {
                            let rows = call_rows(item, frame, width, true, Detail::Open, cwd);
                            self.wrapped = Some((key, rows));
                        }
                        self.wrapped.as_ref().map_or(0, |(_, rows)| rows.len())
                    } else {
                        1
                    };
                    let start = prompt_at.take().unwrap_or(total);
                    if is_sel {
                        selected = start..total + height;
                    }
                    height
                }
            };
            heights.push(height);
            total += height;
        }

        // Riding the newest call shows the end: its last lines, where a
        // command prints its verdict. Browsing keeps the selected header on
        // screen and as much of its call under it as fits.
        let max_top = total.saturating_sub(h);
        if !self.paged {
            self.top = if self.selected.is_none() {
                max_top
            } else if selected.start < self.top {
                selected.start
            } else if selected.end > self.top + h {
                selected.start.min(selected.end - h)
            } else {
                self.top
            };
        }
        self.top = self.top.min(max_top);
        // Paged back to the end of the newest call: riding it again.
        if self.paged && self.top == max_top && sel == last {
            self.selected = None;
            self.paged = false;
        }
        self.page = h;
        let window = self.top..(self.top + h).min(total);

        let card = self.wrapped.as_ref().map_or(&[][..], |(_, rows)| rows);
        let mut rows = Vec::with_capacity(window.len());
        let (mut row, mut at) = (0, 0);
        for (item, height) in items.iter().zip(heights) {
            let is_sel = item.is_call() && at == sel;
            if row + height > window.start && row < window.end {
                let skip = window.start.saturating_sub(row);
                let take = window.end - row - skip;
                match item {
                    Item::Prompt(text) => {
                        let blank = (height > 1).then(|| Line::raw(""));
                        let lines = blank.into_iter().chain([prompt_row(text, width)]);
                        rows.extend(lines.skip(skip).take(take));
                    }
                    // Only the rows on screen are copied out of the open call.
                    _ if is_sel && open => rows.extend(card.iter().skip(skip).take(take).cloned()),
                    _ => {
                        let lines = call_rows(item, frame, width, is_sel, Detail::Header, cwd);
                        rows.extend(lines.into_iter().skip(skip).take(take));
                    }
                }
            }
            row += height;
            at += usize::from(item.is_call());
        }
        rows
    }
}

/// A call's rows in the list: its card behind the selection marker, the
/// whole call for [`Detail::Open`], its header row for [`Detail::Header`].
fn call_rows(
    item: &Item,
    frame: u64,
    width: usize,
    is_sel: bool,
    detail: Detail,
    cwd: &Path,
) -> Vec<Line<'static>> {
    let card = item.card(frame, width.saturating_sub(ui::MARKER_W), detail, cwd);
    card.into_iter()
        .enumerate()
        .map(|(i, row)| {
            let lead = if i == 0 {
                ui::marker(is_sel)
            } else {
                Span::raw(" ".repeat(ui::MARKER_W))
            };
            // Only the selected row of a list is bold.
            let spans = row.spans.into_iter().map(|s| {
                if is_sel {
                    s
                } else {
                    let style = s.style.remove_modifier(Modifier::BOLD);
                    Span::styled(s.content, style)
                }
            });
            Line::from(std::iter::once(lead).chain(spans).collect::<Vec<_>>())
        })
        .collect()
}

/// A prompt heading its calls: the user's gutter bar and its first line.
fn prompt_row(text: &str, width: usize) -> Line<'static> {
    let first = first_line(text).unwrap_or_default();
    Line::from(vec![
        Span::styled(
            format!("{}{} ", ui::MARGIN, theme::glyph::GUTTER),
            Style::default().fg(theme::brand_soft()),
        ),
        Span::styled(
            clip_text(&ui::printable(first), width.saturating_sub(4)),
            Style::default().fg(theme::muted()),
        ),
    ])
}

/// The first line of `text` with anything on it, trimmed.
fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

impl App {
    /// Ctrl+O: open the view on the newest call.
    pub(super) fn open_tool_view(&mut self) {
        self.tool_view = Some(ToolView {
            selected: None,
            folded: None,
            top: 0,
            paged: false,
            page: 0,
            wrapped: None,
        });
    }

    /// Whether the Ctrl+O view holds the screen.
    pub(in crate::tui) fn tool_view_open(&self) -> bool {
        self.tool_view.is_some()
    }

    /// The view owns the keyboard while it is open. Esc, q, Ctrl+O and
    /// Ctrl+C go back to the chat; none of them touches the turn.
    pub(super) fn on_tool_view_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
            || (ctrl && matches!(key.code, KeyCode::Char('o' | 'c')))
        {
            self.tool_view = None;
            return;
        }
        let calls = tool_items(&self.transcript, &self.op)
            .iter()
            .filter(|item| item.is_call())
            .count();
        let last = calls.saturating_sub(1);
        let Some(view) = &mut self.tool_view else {
            return;
        };
        let sel = view.current(last);
        match key.code {
            KeyCode::Up => view.select(sel.saturating_sub(1), last),
            KeyCode::Down => view.select((sel + 1).min(last), last),
            KeyCode::Home => view.select(0, last),
            KeyCode::End => view.select(last, last),
            KeyCode::Enter => {
                view.folded = (view.folded != Some(sel)).then_some(sel);
                view.paged = false;
            }
            KeyCode::PageUp => view.page_by(sel, false),
            KeyCode::PageDown => view.page_by(sel, true),
            _ => {}
        }
    }

    /// Paint the view over the whole screen: heading, the list, what the
    /// session is doing, the keys.
    pub(in crate::tui) fn render_tool_view(&mut self, area: Rect, buf: &mut Buffer) {
        let width = area.width as usize;
        let hints = ui::hints(
            &[
                ("↑↓", "select"),
                ("enter", "fold"),
                ("pgup/pgdn", "scroll"),
                ("end", "latest"),
                ("esc", "back to chat"),
            ],
            width,
        );
        let chunks = Layout::vertical([
            Constraint::Length(1), // blank
            Constraint::Length(1), // heading
            Constraint::Length(1), // blank
            Constraint::Min(1),    // the list
            Constraint::Length(1), // blank
            Constraint::Length(1), // what the session is doing
            Constraint::Length(hints.len() as u16),
        ])
        .split(area);

        let items = tool_items(&self.transcript, &self.op);
        let calls = items.iter().filter(|item| item.is_call()).count();
        let running = items.iter().filter(|item| item.is_running()).count();
        let dim = Style::default().fg(theme::dim());
        let mut heading = ui::heading("Tool calls");
        if calls > 0 {
            let noun = if calls == 1 { "call" } else { "calls" };
            let mut caption = format!("  {}  {calls} {noun}", theme::glyph::DOT);
            if running > 0 {
                caption.push_str(&format!(" {} {running} running", theme::glyph::DOT));
            }
            heading.spans.push(Span::styled(caption, dim));
        }
        Paragraph::new(heading).render(chunks[1], buf);

        let shown = match &mut self.tool_view {
            Some(view) if calls > 0 => view.window(
                &items,
                self.anim_frame,
                width,
                chunks[3].height as usize,
                &self.cwd,
            ),
            _ => vec![Line::from(Span::styled(
                format!("{}No tool calls yet", ui::MARGIN),
                dim,
            ))],
        };
        Paragraph::new(shown).render(chunks[3], buf);

        // The chat's working line is under this screen, so the view says it.
        let elapsed = self
            .op
            .started()
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        let status = match &self.op {
            Operation::Turn(t) => working::working_line(
                elapsed,
                t.activity().as_deref(),
                &[],
                self.anim_frame,
                width,
            ),
            Operation::Compact(_) => working::compacting_line(elapsed, &[], self.anim_frame, width),
            // A continuation or a sent message is about to start a turn.
            Operation::Idle(_) if self.is_busy() => {
                working::working_line(0, None, &[], self.anim_frame, width)
            }
            Operation::Idle(_) => self.finished_line(width),
        };
        Paragraph::new(status).render(chunks[5], buf);
        Paragraph::new(hints).render(chunks[6], buf);
    }

    /// The status once the turn is over. The reply is not a call, so the
    /// view would otherwise look stalled: it says how the turn ended, with
    /// the reply's first line or the note the turn stopped on.
    fn finished_line(&self, width: usize) -> Line<'static> {
        let blocks = self.transcript.blocks();
        if !blocks
            .iter()
            .any(|b| matches!(b, Block::User(_) | Block::Command(_)))
        {
            return Line::raw("");
        }
        let ink = Style::default().fg(theme::ink());
        let room = width.saturating_sub(ui::cols(ui::MARGIN));
        // Notices after the turn say nothing of how it ended.
        let mut ending = blocks
            .iter()
            .rev()
            .skip_while(|b| matches!(b, Block::Raw(_)))
            .peekable();
        if let Some(Block::Stopped(note)) = ending.peek() {
            let note = first_line(note).unwrap_or_default();
            return Line::from(Span::styled(
                format!("{}{}", ui::MARGIN, clip_text(&ui::printable(note), room)),
                ink,
            ));
        }
        // The reply is the assistant text after the last call or prompt.
        let reply = ending
            .take_while(|b| matches!(b, Block::Assistant(_)))
            .last()
            .and_then(|b| match b {
                Block::Assistant(text) => first_line(text),
                _ => None,
            });
        let mut spans = vec![Span::styled(format!("{}Finished", ui::MARGIN), ink)];
        if let Some(line) = reply {
            spans.push(Span::styled(
                format!(
                    " {} {}",
                    theme::glyph::DOT,
                    clip_text(&ui::printable(line), room.saturating_sub(11))
                ),
                Style::default().fg(theme::muted()),
            ));
        }
        Line::from(spans)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};
    use sakanacode_core::protocol::EventMsg;

    fn screen(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        app.render_tool_view(area, &mut buf);
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn begin(app: &mut App, id: &str, command: &str) {
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: id.into(),
                tool: "bash".into(),
                args: serde_json::json!({ "command": command }).to_string(),
            },
        ));
    }

    fn end(app: &mut App, id: &str, output: &str) {
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: id.into(),
                output: output.into(),
                exit_code: Some(0),
                images: Vec::new(),
            },
        ));
    }

    /// A session with a finished call and a running one, under its prompt.
    fn running_session() -> App {
        let mut app = mk();
        app.commit(Block::User("run the tests".into()));
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        begin(&mut app, "c1", "cargo test");
        end(&mut app, "c1", "test result: ok. 42 passed");
        begin(
            &mut app,
            "c2",
            &format!("cargo clippy {}", "--flag ".repeat(30)),
        );
        app
    }

    /// Ctrl+O opens on the newest call: the running one, its whole command
    /// wrapped where the chat row clips it, under the prompt that led to it.
    #[tokio::test]
    async fn opens_on_the_running_call_in_full() {
        let mut app = running_session();
        app.on_term_event(ctrl('o'));
        assert!(app.tool_view_open());
        let rows = screen(&mut app, 80, 24);
        let text = rows.join("\n");
        assert!(
            text.contains("Tool calls  ·  2 calls · 1 running"),
            "{text}"
        );
        assert!(text.contains("▌ run the tests"), "{text}");
        assert!(
            text.contains("● Ran  cargo test"),
            "the other call is its row: {text}"
        );
        assert!(
            text.contains("><> ○ Ran"),
            "the fish marks the running call: {text}"
        );
        assert_eq!(
            text.matches("--flag").count(),
            30,
            "the whole command: {text}"
        );
        assert!(text.contains("output arrives when the call ends"), "{text}");
        assert!(
            text.contains("Running command…"),
            "the turn's status: {text}"
        );
        assert!(text.contains("esc back to chat"), "{text}");
    }

    /// A delete held back for approval is no success here either: its shut row
    /// and its open call both say `failed`, and the open call says why.
    #[tokio::test]
    async fn a_call_that_needs_approval_reads_as_failed() {
        let mut app = mk();
        app.commit(Block::User("clean up".into()));
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        let input = "*** Begin Patch\n*** Delete File: src/old.py\n*** End Patch";
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "apply_patch".into(),
                args: serde_json::json!({ "input": input }).to_string(),
            },
        ));
        let held = "tool call requires approval by middleware @x/guard";
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: "c1".into(),
                output: held.into(),
                exit_code: None,
                images: Vec::new(),
            },
        ));
        app.on_term_event(ctrl('o'));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("● Edited  failed"), "{text}");
        assert!(text.contains(&format!("│ {held}")), "{text}");

        app.on_term_event(k(KeyCode::Enter));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("● Deleted  failed  src/old.py"), "{text}");
        assert!(!text.contains(held), "{text}");
    }

    /// The view keeps up with the turn: a call that ends shows its output,
    /// and the selection follows the newest call until the user moves it.
    #[tokio::test]
    async fn follows_the_newest_call_until_moved() {
        let mut app = running_session();
        app.on_term_event(ctrl('o'));
        end(&mut app, "c2", "warning: one");
        begin(&mut app, "c3", "git diff --stat");
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("><> ○ Ran"), "on the newest: {text}");
        assert!(text.contains("git diff --stat"), "{text}");

        app.on_term_event(k(KeyCode::Up));
        end(&mut app, "c3", " 1 file changed");
        begin(&mut app, "c4", "cargo build");
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(
            text.contains("│ warning: one"),
            "the picked call stays open: {text}"
        );
        assert!(
            !text.contains("1 file changed"),
            "the newer call stays shut: {text}"
        );

        app.on_term_event(k(KeyCode::End));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("><> ○ Ran"), "back on the newest: {text}");
    }

    /// Enter folds the open call; the keys stay in the view, out of the
    /// composer; every way back leaves the turn running.
    #[tokio::test]
    async fn owns_the_keys_and_closes_without_stopping_the_turn() {
        for close in [k(KeyCode::Esc), k(KeyCode::Char('q')), ctrl('o'), ctrl('c')] {
            let mut app = running_session();
            app.on_term_event(ctrl('o'));
            app.on_term_event(k(KeyCode::Up));
            app.on_term_event(k(KeyCode::Enter));
            let text = screen(&mut app, 80, 24).join("\n");
            assert!(!text.contains("42 passed"), "folded: {text}");
            typ(&mut app, "hi");
            app.on_term_event(close);
            assert!(!app.tool_view_open());
            assert!(app.is_busy(), "the turn runs on");
            assert!(!app.exit_armed, "ctrl+c only closed the view");
            assert!(
                app.composer.text.is_empty(),
                "the keys never reached the composer"
            );
        }
    }

    /// PgUp moves the window where the user puts it, and it stays there.
    #[tokio::test]
    async fn paging_moves_the_window() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        let long = (1..=100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        begin(&mut app, "c1", "seq 100");
        end(&mut app, "c1", &long);
        app.on_term_event(ctrl('o'));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("line 100"), "following shows the end: {text}");
        app.on_term_event(kmod(KeyCode::PageUp, KeyModifiers::NONE));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(!text.contains("line 100"), "{text}");
        assert!(text.contains("line 70"), "a page up: {text}");
        let again = screen(&mut app, 80, 24).join("\n");
        assert_eq!(text, again, "a redraw keeps the window");
    }

    /// A turn that ended under the view says so, with its reply's first
    /// line: the reply is not a call, and without it the view looks stalled.
    #[tokio::test]
    async fn a_finished_turn_says_so_with_its_reply() {
        let mut app = running_session();
        app.on_term_event(ctrl('o'));
        end(&mut app, "c2", "clean");
        app.commit(Block::Assistant(
            "Both commands ran.\n\nDetails follow.".into(),
        ));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(!text.contains("Running"), "{text}");
        assert!(text.contains("  Finished · Both commands ran."), "{text}");
    }

    /// A turn that failed under the view says its error, not `Finished` over
    /// the partial reply it left.
    #[tokio::test]
    async fn a_failed_turn_says_its_error() {
        let mut app = running_session();
        app.on_term_event(ctrl('o'));
        end(&mut app, "c2", "clean");
        app.commit(Block::Assistant("Half a reply".into()));
        app.on_core_event(ev(
            "s",
            EventMsg::Error {
                message: "stream disconnected".into(),
                error_code: "llm.stream".into(),
                params: serde_json::json!({}),
            },
        ));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("  Error: stream disconnected"), "{text}");
        assert!(!text.contains("Finished"), "{text}");
    }

    /// A parallel call that finishes first keeps its place: the list stays
    /// in start order, so neither a picked call nor the followed newest one
    /// changes under the reader.
    #[tokio::test]
    async fn parallel_calls_keep_their_start_order() {
        let mut app = mk();
        app.commit(Block::User("check both".into()));
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        begin(&mut app, "a", "sleep 9 && echo slow");
        begin(&mut app, "b", "echo fast");
        app.on_term_event(ctrl('o'));
        app.on_term_event(k(KeyCode::Up));
        end(&mut app, "b", "fast");
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(
            text.contains("><> ○ Ran"),
            "still on the running call: {text}"
        );
        let (slow, fast) = (
            text.find("sleep 9").unwrap(),
            text.find("echo fast").unwrap(),
        );
        assert!(slow < fast, "listed as they started: {text}");

        app.on_term_event(k(KeyCode::End));
        end(&mut app, "a", "slow");
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("│ fast"), "the newest stays open: {text}");
        assert!(!text.contains("│ slow"), "{text}");
    }

    /// A message steered in while calls run lands between a call's start and
    /// its result. The call stays under the prompt that started it, in start
    /// order; the steered prompt heads only what started after it.
    #[tokio::test]
    async fn a_steered_prompt_heads_only_the_calls_after_it() {
        let mut app = mk();
        app.commit(Block::User("first prompt".into()));
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        begin(&mut app, "a", "echo slow");
        begin(&mut app, "b", "echo fast");
        end(&mut app, "b", "fast");
        app.commit(Block::User("steered prompt".into()));
        end(&mut app, "a", "slow");
        begin(&mut app, "c", "echo later");
        end(&mut app, "c", "later");

        let items = tool_items(&app.transcript, &app.op);
        let listed: Vec<&str> = items
            .iter()
            .map(|item| match item {
                Item::Prompt(text) => *text,
                Item::Tool { output, .. } => output.unwrap_or_default(),
            })
            .collect();
        assert_eq!(
            listed,
            ["first prompt", "slow", "fast", "steered prompt", "later"]
        );
    }

    /// A command heads the calls it led to and ends its turn as any other
    /// prompt does.
    #[tokio::test]
    async fn a_command_heads_its_calls() {
        let mut app = mk();
        app.commit(Block::Command("/deploy now".into()));
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        begin(&mut app, "a", "make deploy");
        end(&mut app, "a", "deployed");
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        app.on_term_event(ctrl('o'));
        let rows = screen(&mut app, 80, 24);
        assert_eq!(rows[3], "  ▌ /deploy now", "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("Finished")), "{rows:#?}");
    }

    /// AltGr types text and can arrive as Ctrl+Alt: it is not the shortcut.
    #[tokio::test]
    async fn ctrl_alt_o_does_not_open_the_view() {
        let mut app = running_session();
        app.on_term_event(kmod(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert!(!app.tool_view_open());
    }

    /// Only the rows on screen are built, and both ends of a long history
    /// are still in reach.
    #[tokio::test]
    async fn a_long_history_reaches_both_ends() {
        let mut app = mk();
        for i in 1..=40 {
            app.commit(Block::User(format!("prompt {i}")));
            app.on_core_event(ev("s", EventMsg::TurnStarted));
            begin(&mut app, &format!("c{i}"), &format!("echo {i}"));
            end(&mut app, &format!("c{i}"), &format!("out {i}"));
            app.on_core_event(ev("s", EventMsg::TurnComplete));
        }
        app.on_term_event(ctrl('o'));
        let rows = screen(&mut app, 80, 24);
        assert!(
            rows.iter()
                .any(|r| r == "│ out 40" || r.ends_with("│ out 40")),
            "{rows:#?}"
        );
        assert!(!rows.iter().any(|r| r.ends_with("▌ prompt 1")), "{rows:#?}");

        // The first call comes with the prompt it answers.
        app.on_term_event(k(KeyCode::Home));
        let rows = screen(&mut app, 80, 24);
        assert_eq!(rows[3], "  ▌ prompt 1", "{rows:#?}");
        assert!(rows[4].starts_with("  ><> ● Ran"), "{rows:#?}");
        assert_eq!(rows[5].trim(), "echo 1", "{rows:#?}");
        assert!(rows.iter().any(|r| r.ends_with("│ out 1")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.ends_with("▌ prompt 2")), "{rows:#?}");
        assert!(!rows.iter().any(|r| r.ends_with("│ out 40")), "{rows:#?}");
    }

    /// With nothing run yet the view says so; a prompt with no calls under
    /// it heads nothing.
    #[tokio::test]
    async fn an_empty_session_says_so() {
        let mut app = mk();
        app.commit(Block::User("hello".into()));
        app.on_term_event(ctrl('o'));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("No tool calls yet"), "{text}");
        assert!(!text.contains("hello"), "{text}");
    }

    /// The open call's rows are kept between redraws. Its result arriving, or
    /// a new width, wraps them again: nothing stale is shown.
    #[tokio::test]
    async fn the_open_call_follows_its_result_and_a_resize() {
        let mut app = running_session();
        app.on_term_event(ctrl('o'));
        let text = screen(&mut app, 80, 40).join("\n");
        assert!(text.contains("output arrives"), "{text}");

        end(&mut app, "c2", &"word ".repeat(40));
        for width in [80, 40, 80] {
            let text = screen(&mut app, width, 40).join("\n");
            assert!(!text.contains("output arrives"), "{text}");
            assert_eq!(text.matches("word").count(), 40, "at {width}: {text}");
        }
    }

    /// A pane narrower than the card once allowed still wraps the open call
    /// inside it: no character of the command or its output is lost.
    #[tokio::test]
    async fn a_narrow_pane_wraps_the_open_call() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        begin(&mut app, "c1", &"Q".repeat(50));
        end(&mut app, "c1", &"Z".repeat(50));
        app.on_term_event(ctrl('o'));
        let text = screen(&mut app, 24, 24).join("\n");
        assert_eq!(text.matches('Q').count(), 50, "{text}");
        assert_eq!(text.matches('Z').count(), 50, "{text}");
    }

    /// Paging is reading: the call on screen stays open when a newer one
    /// starts, and paging back to its end rides the newest call again.
    #[tokio::test]
    async fn paging_holds_the_call_being_read() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        let long = (1..=100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        begin(&mut app, "c1", "seq 100");
        end(&mut app, "c1", &long);
        app.on_term_event(ctrl('o'));
        screen(&mut app, 80, 24);
        app.on_term_event(kmod(KeyCode::PageUp, KeyModifiers::NONE));
        let before = screen(&mut app, 80, 24);

        begin(&mut app, "c2", "echo next");
        let after = screen(&mut app, 80, 24);
        assert_eq!(before[3..20], after[3..20], "the page being read is kept");
        assert!(!after.join("\n").contains("echo next"), "{after:#?}");

        // PgDn to the end of the call that is still the newest rides again.
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        begin(&mut app, "c1", "seq 100");
        end(&mut app, "c1", &long);
        app.on_term_event(ctrl('o'));
        screen(&mut app, 80, 24);
        app.on_term_event(kmod(KeyCode::PageDown, KeyModifiers::NONE));
        screen(&mut app, 80, 24);
        begin(&mut app, "c2", "echo next");
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("echo next"), "the newest call opens: {text}");
    }

    /// Enter folds one call: the next call to start opens as usual.
    #[tokio::test]
    async fn a_fold_stays_with_its_call() {
        let mut app = running_session();
        app.on_term_event(ctrl('o'));
        app.on_term_event(k(KeyCode::Enter));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(!text.contains("output arrives"), "folded: {text}");

        end(&mut app, "c2", "clean");
        begin(&mut app, "c3", "git diff --stat");
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("  git diff --stat"), "{text}");
        assert!(
            text.contains("output arrives"),
            "the new call is open: {text}"
        );
    }

    /// The status row says how the latest turn ended: the reply of a
    /// continuation, not of the turn before it, and a notice after the
    /// turn changes nothing.
    #[tokio::test]
    async fn the_status_is_the_latest_turns_ending() {
        let mut app = running_session();
        end(&mut app, "c2", "clean");
        app.commit(Block::Assistant("First reply.".into()));
        app.commit(Block::Raw("↻ @test/goal continues: keep going".into()));
        app.commit(Block::Assistant("Second reply.".into()));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        app.commit(Block::Raw("· Model → fugu-ultra".into()));
        app.on_term_event(ctrl('o'));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("  Finished · Second reply."), "{text}");
    }

    /// An interrupted turn says so, over the partial reply it left.
    #[tokio::test]
    async fn an_interrupted_turn_says_so() {
        let mut app = running_session();
        end(&mut app, "c2", "clean");
        app.commit(Block::Assistant("Half a reply".into()));
        app.on_core_event(ev("s", EventMsg::TurnAborted));
        app.on_term_event(ctrl('o'));
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("  · Interrupted"), "{text}");
        assert!(!text.contains("Finished"), "{text}");
    }

    /// One session, watched live and read back from its log, lists the same
    /// calls in the same order and says the same of how it ended. Every
    /// fact the view shows is in the transcript, so the two cannot differ.
    /// The reply ran two commands at once.
    #[tokio::test]
    async fn a_resumed_session_shows_what_the_live_one_did() {
        use crate::sessions::fixture::{message, result, seed};
        let args = |command: &str| serde_json::json!({ "command": command }).to_string();
        // The log as the core writes it: both calls in one message, each
        // result when its call finished, then the turn's failure.
        let both = serde_json::json!({
            "type": "message", "ts": 1, "role": "assistant", "content": "",
            "tool_calls": [
                { "id": "a", "type": "function",
                  "function": { "name": "bash", "arguments": args("sleep 9 && echo slow") } },
                { "id": "b", "type": "function",
                  "function": { "name": "bash", "arguments": args("echo fast") } },
            ],
        });
        let failed = serde_json::json!({
            "type": "turn_failed", "ts": 2, "turn_id": "s",
            "message": "stream disconnected", "error_code": "llm.stream", "params": {},
        });
        let (cwd, id) = seed(
            "view_parity",
            &[
                message("user", "check both"),
                both.to_string(),
                result("b", Some(0), "fast"),
                result("a", Some(0), "slow"),
                failed.to_string(),
            ],
        );

        let mut live = mk();
        live.commit(Block::User("check both".into()));
        live.on_core_event(ev("s", EventMsg::TurnStarted));
        begin(&mut live, "a", "sleep 9 && echo slow");
        begin(&mut live, "b", "echo fast");
        end(&mut live, "b", "fast");
        end(&mut live, "a", "slow");
        live.on_core_event(ev(
            "s",
            EventMsg::Error {
                message: "stream disconnected".into(),
                error_code: "llm.stream".into(),
                params: serde_json::json!({}),
            },
        ));
        let mut resumed = mk_in(cwd.clone());
        resumed.show_resumed_session(id);

        // Only a live call is timed; the log keeps no timings.
        let shown = |app: &mut App| {
            app.on_term_event(ctrl('o'));
            app.on_term_event(k(KeyCode::Up));
            screen(app, 80, 24).join("\n").replace("  <0.1s", "")
        };
        let live = shown(&mut live);
        assert_eq!(live, shown(&mut resumed));
        let (slow, fast) = (
            live.find("sleep 9").unwrap(),
            live.find("echo fast").unwrap(),
        );
        assert!(slow < fast, "listed as they started: {live}");
        assert!(live.contains("│ slow"), "the first command is open: {live}");
        assert!(live.contains("  Error: stream disconnected"), "{live}");
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
