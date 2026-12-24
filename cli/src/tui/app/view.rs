//! The views that take the whole screen from the chat: the tool calls
//! (Ctrl+O) and the transcript (Ctrl+T).
//!
//! One is open at a time. The session keeps running under it, so each frame
//! says what the session is doing in the place of the chat's working line.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::super::toolcard::clip_text;
use super::super::{theme, ui, working};
use super::op::Operation;
use super::tool_view::ToolView;
use super::transcript_view::TranscriptView;
use super::{App, Block};

/// The open view, with where its reader is.
pub(super) enum View {
    /// Ctrl+O: every tool call, one of them open.
    Tools(ToolView),
    /// Ctrl+T: the transcript, scrolled by the app.
    Transcript(TranscriptView),
}

impl View {
    /// The letter that opens the view with Ctrl, and closes it again.
    fn letter(&self) -> char {
        match self {
            View::Tools(_) => 'o',
            View::Transcript(_) => 't',
        }
    }
}

/// The rows of a frame the view fills itself.
pub(super) struct Frame {
    pub(super) body: Rect,
}

impl App {
    /// Whether a view holds the screen.
    pub(in crate::tui) fn view_open(&self) -> bool {
        self.view.is_some()
    }

    /// The view owns the keyboard while it is open. Esc, q, Ctrl+C and the
    /// key that opened it go back to the chat; none of them touches the turn.
    pub(super) fn on_view_key(&mut self, key: KeyEvent) {
        let Some(view) = &mut self.view else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let closes = match key.code {
            KeyCode::Esc | KeyCode::Char('q') => true,
            KeyCode::Char(c) => ctrl && (c == 'c' || c == view.letter()),
            _ => false,
        };
        if closes {
            self.view = None;
            return;
        }
        match view {
            View::Tools(_) => self.on_tool_view_key(key.code),
            View::Transcript(view) => view.on_key(key.code),
        }
    }

    /// Whether the open view reads the mouse. Elsewhere the terminal keeps
    /// it, and with it its own selection and scrolling.
    pub(in crate::tui) fn view_takes_mouse(&self) -> bool {
        matches!(self.view, Some(View::Transcript(_)))
    }

    /// Hand a mouse event to the view that reads the mouse.
    pub(super) fn on_view_mouse(&mut self, mouse: MouseEvent) {
        if let Some(View::Transcript(view)) = &mut self.view {
            view.on_mouse(mouse);
        }
    }

    /// Paint the open view over the whole screen.
    pub(in crate::tui) fn render_view(&mut self, area: Rect, buf: &mut Buffer) {
        match &self.view {
            Some(View::Tools(_)) => self.render_tool_view(area, buf),
            Some(View::Transcript(_)) => self.render_transcript_view(area, buf),
            None => {}
        }
    }

    /// Paint what every view has around its body: the heading, what the
    /// session is doing, the keys.
    pub(super) fn render_view_frame(
        &self,
        heading: Line<'static>,
        keys: &[(&str, &str)],
        area: Rect,
        buf: &mut Buffer,
    ) -> Frame {
        let width = area.width as usize;
        let hints = ui::hints(keys, width);
        let chunks = Layout::vertical([
            Constraint::Length(1), // blank
            Constraint::Length(1), // heading
            Constraint::Length(1), // blank
            Constraint::Min(1),    // the body
            Constraint::Length(1), // blank
            Constraint::Length(1), // what the session is doing
            Constraint::Length(hints.len() as u16),
        ])
        .split(area);
        Paragraph::new(heading).render(chunks[1], buf);
        Paragraph::new(self.session_line(width)).render(chunks[5], buf);
        Paragraph::new(hints).render(chunks[6], buf);
        Frame { body: chunks[3] }
    }

    /// What the session is doing: the chat's working line is under this
    /// screen, so the view says it.
    fn session_line(&self, width: usize) -> Line<'static> {
        let elapsed = self
            .op
            .started()
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        match &self.op {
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
        }
    }

    /// The status once the turn is over. The reply is not a call, so the
    /// view would otherwise look stalled: it says how the turn ended, with
    /// the reply's first line or the note the turn stopped on.
    fn finished_line(&self, width: usize) -> Line<'static> {
        let blocks = self.transcript.blocks();
        if !blocks.iter().any(|b| matches!(b, Block::User(_))) {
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

/// The first line of `text` with anything on it, trimmed.
pub(super) fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}
