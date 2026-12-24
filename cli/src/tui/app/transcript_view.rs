//! The Ctrl+T transcript view: the committed transcript on the alternate
//! screen, as the chat prints it.
//!
//! The chat's own rows belong to the terminal, which scrolls and selects them
//! its way. Here the app has the mouse, so the wheel scrolls these rows.
//! Everything else goes on as under the Ctrl+O view (see [`super::view`]).

use std::path::Path;

use crossterm::event::{KeyCode, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::super::{markdown, ui};
use super::transcript::Transcript;
use super::view::View;
use super::App;

/// Rows one notch of the mouse wheel scrolls.
const WHEEL_ROWS: isize = 3;

/// Where the reader is in the transcript.
pub(super) struct TranscriptView {
    wrapped: Wrapped,
    /// First transcript row on screen.
    top: usize,
    /// At the end, where new rows scroll into sight as they are committed.
    follow: bool,
    /// Where the last frame painted the rows.
    body: Rect,
}

/// The transcript's rows at one width. A redraw comes every tick, so they are
/// kept, and only blocks committed since the last frame are rendered.
struct Wrapped {
    width: u16,
    rows: Vec<Line<'static>>,
    /// Blocks rendered so far.
    blocks: usize,
    /// The first block a later commit can still change (see
    /// [`Transcript::settled`]), and the row it starts at.
    open: (usize, usize),
}

impl Wrapped {
    fn new(width: u16) -> Self {
        Self {
            width,
            rows: Vec::new(),
            blocks: 0,
            open: (0, 0),
        }
    }

    /// Render the blocks committed since the last call.
    fn update(&mut self, transcript: &Transcript, recent: &[(String, String)], cwd: &Path) {
        let blocks = transcript.blocks().len();
        if blocks == self.blocks {
            return;
        }
        let (from, row) = self.open;
        let settled = transcript.settled();
        self.rows.truncate(row);
        self.rows
            .extend(transcript.lines(from, settled, self.width, recent, cwd));
        self.open = (settled, self.rows.len());
        self.rows
            .extend(transcript.lines(settled, blocks, self.width, recent, cwd));
        self.blocks = blocks;
    }
}

impl TranscriptView {
    /// A view that opens at the end.
    pub(super) fn new() -> Self {
        Self {
            wrapped: Wrapped::new(0),
            top: 0,
            follow: true,
            body: Rect::ZERO,
        }
    }

    /// The first row on screen when the end is.
    fn max_top(&self) -> usize {
        let height = self.body.height as usize;
        self.wrapped.rows.len().saturating_sub(height)
    }

    /// Put row `top` first. The end is as far as it goes, and following
    /// starts there.
    fn scroll_to(&mut self, top: usize) {
        let max = self.max_top();
        self.top = top.min(max);
        self.follow = self.top == max;
    }

    fn scroll_by(&mut self, rows: isize) {
        self.scroll_to(self.top.saturating_add_signed(rows));
    }

    /// Scroll by a row, a page or to an end.
    pub(super) fn on_key(&mut self, key: KeyCode) {
        // A row of the last page stays, to read on from.
        let page = (self.body.height as isize - 1).max(1);
        match key {
            KeyCode::Up => self.scroll_by(-1),
            KeyCode::Down => self.scroll_by(1),
            KeyCode::PageUp => self.scroll_by(-page),
            KeyCode::PageDown => self.scroll_by(page),
            KeyCode::Home => self.scroll_to(0),
            KeyCode::End => self.scroll_to(usize::MAX),
            _ => {}
        }
    }

    /// Scroll with the wheel.
    pub(super) fn on_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll_by(-WHEEL_ROWS),
            MouseEventKind::ScrollDown => self.scroll_by(WHEEL_ROWS),
            _ => {}
        }
    }

    /// Take the size of this frame and the blocks committed since the last.
    fn lay_out(
        &mut self,
        body: Rect,
        transcript: &Transcript,
        recent: &[(String, String)],
        cwd: &Path,
    ) {
        self.body = body;
        let old = self.wrapped.rows.len();
        let rewrap = self.wrapped.width != body.width;
        if rewrap {
            self.wrapped = Wrapped::new(body.width);
        }
        self.wrapped.update(transcript, recent, cwd);
        if rewrap {
            // As far down as it was, which keeps the reader near the place.
            self.top = self.top * self.wrapped.rows.len() / old.max(1);
        }
        let max = self.max_top();
        self.top = if self.follow { max } else { self.top.min(max) };
    }
}

impl App {
    /// Ctrl+T: open the view at the end of the transcript.
    pub(super) fn open_transcript_view(&mut self) {
        self.view = Some(View::Transcript(TranscriptView::new()));
    }

    /// Paint the view over the whole screen, the transcript in its body.
    pub(super) fn render_transcript_view(&mut self, area: Rect, buf: &mut Buffer) {
        let keys = [
            ("↑↓", "scroll"),
            ("pgup/pgdn", "page"),
            ("home", "start"),
            ("end", "latest"),
            ("esc", "back to chat"),
        ];
        let body = self
            .render_view_frame(ui::heading("Transcript"), &keys, area, buf)
            .body;
        let Some(View::Transcript(view)) = &mut self.view else {
            return;
        };
        view.lay_out(body, &self.transcript, &self.recent_sessions, &self.cwd);
        let shown = view.wrapped.rows.iter().skip(view.top);
        let shown: Vec<Line> = shown
            .take(body.height as usize)
            .map(|line| {
                let labels = line
                    .spans
                    .iter()
                    .map(|span| Span::styled(markdown::split_link(span).0, span.style));
                Line::from(labels.collect::<Vec<_>>()).style(line.style)
            })
            .collect();
        Paragraph::new(shown).render(body, buf);
    }
}
