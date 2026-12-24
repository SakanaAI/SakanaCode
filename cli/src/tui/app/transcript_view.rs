//! The Ctrl+T transcript view: the committed transcript on the alternate
//! screen, as the chat prints it.
//!
//! The wheel scrolls, and a drag selects text that is copied on release as it
//! was before it was wrapped (see [`Rows::text`]).

use std::path::Path;

use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_segmentation::UnicodeSegmentation;

use super::super::rows::{Cell, Rows};
use super::super::toolcard::clip_text;
use super::super::{clipboard, theme, ui};
use super::transcript::Transcript;
use super::view::{Frame, View};
use super::App;

/// Rows one notch of the mouse wheel scrolls.
const WHEEL_ROWS: isize = 3;

/// Where the reader is in the transcript.
#[derive(Clone, Debug)]
pub(super) struct TranscriptView {
    wrapped: Wrapped,
    /// First transcript row on screen.
    top: usize,
    /// At the end, where new rows scroll into sight as they are committed.
    follow: bool,
    /// Where the last frame painted the rows. The mouse points at what that
    /// frame shows.
    body: Rect,
    gesture: Gesture,
    /// How the last copy went, until the next key or press.
    note: Option<String>,
}

/// The cells from where the button went down to where the pointer is, both
/// included, in the order they were reached.
#[derive(Clone, Debug)]
struct Selection {
    anchor: Cell,
    head: Cell,
}

impl Selection {
    /// Its first and last cell in reading order, `None` when they are the same.
    fn ends(&self) -> Option<(Cell, Cell)> {
        let (anchor, head) = (self.anchor, self.head);
        (anchor != head).then(|| (anchor.min(head), anchor.max(head)))
    }
}

/// What the left button is doing.
#[derive(Clone, Debug)]
enum Gesture {
    /// Nothing is selected.
    Idle,
    /// The button is down. The selection runs from `anchor` to the cell under
    /// `pointer`, a screen position, so scrolling moves its far end too.
    Dragging { anchor: Cell, pointer: Position },
    /// The button is up, and what was copied stays highlighted.
    Held(Selection),
}

/// The transcript's rows at one width. A redraw comes every tick, so they are
/// kept, and only blocks committed since the last frame are rendered.
#[derive(Clone, Debug)]
struct Wrapped {
    width: u16,
    rows: Rows,
    /// Blocks rendered so far.
    blocks: usize,
    /// The first block a later commit can still change (see
    /// [`Transcript::settled`]).
    open_block: usize,
    /// The row that block starts at.
    open_row: usize,
}

impl Wrapped {
    fn new(width: u16) -> Self {
        Self {
            width,
            rows: Rows::default(),
            blocks: 0,
            open_block: 0,
            open_row: 0,
        }
    }

    /// Render the blocks committed since the last call.
    fn update(&mut self, transcript: &Transcript, recent: &[(String, String)], cwd: &Path) {
        let blocks = transcript.blocks().len();
        if blocks == self.blocks {
            return;
        }
        let settled = transcript.settled();
        self.rows.truncate(self.open_row);
        self.rows
            .append(transcript.rows(self.open_block, settled, self.width, recent, cwd));
        self.open_block = settled;
        self.open_row = self.rows.len();
        self.rows
            .append(transcript.rows(settled, blocks, self.width, recent, cwd));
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
            gesture: Gesture::Idle,
            note: None,
        }
    }

    /// The first row on screen when scrolled to the end.
    fn max_top(&self) -> usize {
        let height = self.body.height as usize;
        self.wrapped.rows.len().saturating_sub(height)
    }

    /// Put row `top` first on screen, or scroll to the end when it is past it.
    ///
    /// At the end, the view follows new rows.
    fn scroll_to(&mut self, top: usize) {
        let max = self.max_top();
        self.top = top.min(max);
        self.follow = self.top == max;
    }

    /// Scroll by `rows`, up when negative.
    fn scroll_by(&mut self, rows: isize) {
        self.scroll_to(self.top.saturating_add_signed(rows));
    }

    /// The transcript cell under a screen position.
    ///
    /// Beside or past the text, it is the nearest cell on that side.
    fn cell_at(&self, at: Position) -> Cell {
        let Rect { x, y, .. } = self.body;
        let edge = self.body.right().saturating_sub(1).max(x);
        let bottom = self.body.bottom().saturating_sub(1).max(y);
        let row = self.top + (at.y.clamp(y, bottom) - y) as usize;
        let last = self.wrapped.rows.len().saturating_sub(1);
        // Under a short transcript there is only its end.
        let col = if row > last {
            edge
        } else {
            at.x.clamp(x, edge)
        };
        Cell {
            row: row.min(last),
            col: (col - x) as usize,
        }
    }

    /// What is selected right now.
    ///
    /// A drag's far end is the cell under the pointer, wherever the rows have
    /// scrolled to.
    fn selection(&self) -> Option<Selection> {
        match &self.gesture {
            Gesture::Idle => None,
            Gesture::Dragging { anchor, pointer } => Some(Selection {
                anchor: *anchor,
                head: self.cell_at(*pointer),
            }),
            Gesture::Held(selection) => Some(selection.clone()),
        }
    }

    /// Scroll a row when a drag is on the first or last row on screen, or past it.
    ///
    /// On the row the drag started from, only a pointer past it scrolls.
    fn scroll_at_edge(&mut self) {
        let Gesture::Dragging { anchor, pointer } = &self.gesture else {
            return;
        };
        let started_here = self.cell_at(*pointer).row == anchor.row;
        let (first, last) = (self.body.top(), self.body.bottom().saturating_sub(1));
        let y = pointer.y;
        if y < first || (y == first && !started_here) {
            self.scroll_by(-1);
        } else if y > last || (y == last && !started_here) {
            self.scroll_by(1);
        }
    }

    /// Keep scrolling while a drag is held at an edge.
    pub(super) fn on_tick(&mut self) {
        // A terminal sends no events for a pointer at rest.
        self.scroll_at_edge();
    }

    /// Scroll by a row, a page or to an end.
    pub(super) fn on_key(&mut self, key: KeyCode) {
        self.note = None;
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

    /// Scroll with the wheel, select with the left button.
    ///
    /// Returns the text to copy when a release ends a selection that has any.
    pub(super) fn on_mouse(&mut self, mouse: MouseEvent) -> Option<String> {
        let pointer = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(button) => {
                self.note = None;
                if button == MouseButton::Left {
                    self.gesture = self.press(pointer);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.drag_to(pointer);
                self.scroll_at_edge();
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.drag_to(pointer);
                return self.release();
            }
            // Moving with no button down: the release went to another window.
            MouseEventKind::Moved if matches!(self.gesture, Gesture::Dragging { .. }) => {
                self.gesture = Gesture::Idle;
            }
            MouseEventKind::ScrollUp => self.scroll_by(-WHEEL_ROWS),
            MouseEventKind::ScrollDown => self.scroll_by(WHEEL_ROWS),
            _ => {}
        }
        None
    }

    /// The gesture a press starts: a drag on the transcript, none elsewhere.
    fn press(&self, pointer: Position) -> Gesture {
        if !self.body.contains(pointer) {
            return Gesture::Idle;
        }
        Gesture::Dragging {
            anchor: self.cell_at(pointer),
            pointer,
        }
    }

    /// Move the pointer of the drag in progress to `to`.
    fn drag_to(&mut self, to: Position) {
        if let Gesture::Dragging { pointer, .. } = &mut self.gesture {
            *pointer = to;
        }
    }

    /// End the drag and return the text it selected.
    ///
    /// A click, or a drag over blanks, selects nothing.
    fn release(&mut self) -> Option<String> {
        if !matches!(self.gesture, Gesture::Dragging { .. }) {
            return None;
        }
        let selection = self.selection()?;
        let text = selection
            .ends()
            .map(|(from, to)| self.wrapped.rows.text(from, to))
            .filter(|text| !text.is_empty());
        self.gesture = match text {
            Some(_) => Gesture::Held(selection),
            None => Gesture::Idle,
        };
        text
    }

    /// Take the size of this frame and the blocks committed since the last.
    fn lay_out(
        &mut self,
        body: Rect,
        transcript: &Transcript,
        recent: &[(String, String)],
        cwd: &Path,
    ) {
        if self.body != body {
            // The rows wrap anew, or stand elsewhere under the pointer.
            self.gesture = Gesture::Idle;
        }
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
        // New rows wait while a drag is on: they would move the text away
        // from under the pointer.
        if self.follow && !matches!(self.gesture, Gesture::Dragging { .. }) {
            self.top = self.max_top();
        }
        self.top = self.top.min(self.max_top());
    }
}

/// What the view says of `text` once it is on the clipboard.
fn copied(text: &str) -> String {
    let count = text.graphemes(true).count();
    let noun = if count == 1 {
        "character"
    } else {
        "characters"
    };
    format!("{} Copied {count} {noun} to clipboard", theme::glyph::OK)
}

impl App {
    /// Ctrl+T: open the view at the end of the transcript.
    pub(super) fn open_transcript_view(&mut self) {
        self.view = Some(View::Transcript(TranscriptView::new()));
    }

    /// Hand a mouse event to the view, and what it selected to the
    /// clipboard.
    pub(super) fn on_transcript_view_mouse(&mut self, mouse: MouseEvent) {
        let Some(View::Transcript(view)) = &mut self.view else {
            return;
        };
        if let Some(text) = view.on_mouse(mouse) {
            view.note = Some(match (self.clipboard)(&text) {
                Ok(()) => copied(&text),
                Err(err) => clipboard::not_taken(&err),
            });
        }
    }

    /// Paint the view over the whole screen, the transcript in its body.
    pub(super) fn render_transcript_view(&mut self, area: Rect, buf: &mut Buffer) {
        let keys = [
            ("drag", "copy"),
            ("↑↓", "scroll"),
            ("pgup/pgdn", "page"),
            ("end", "latest"),
            ("esc", "back to chat"),
        ];
        let Frame { body, under } =
            self.render_view_frame(ui::heading("Transcript"), &keys, area, buf);
        let Some(View::Transcript(view)) = &mut self.view else {
            return;
        };
        view.lay_out(body, &self.transcript, &self.recent_sessions, &self.cwd);
        let selected = view.selection().and_then(|selection| selection.ends());
        view.wrapped.rows.paint(view.top, selected, body, buf);
        if let Some(note) = &view.note {
            let room = (under.width as usize).saturating_sub(ui::cols(ui::MARGIN));
            let note = format!("{}{}", ui::MARGIN, clip_text(note, room));
            Line::from(Span::styled(note, Style::default().fg(theme::ink()))).render(under, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use crossterm::event::{Event as CtEvent, KeyModifiers};
    use ratatui::style::Modifier;
    use sakanacode_core::protocol::EventMsg;
    use sakanacode_core::sandbox::Warning;
    use unicode_width::UnicodeWidthStr;

    use super::super::super::notice::Notice;
    use super::super::test_support::*;
    use super::super::Block;
    use super::*;

    thread_local! {
        /// What this test's app put on the clipboard.
        static COPIED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    /// The view open on `blocks`, over a clipboard the test reads.
    fn open(blocks: Vec<Block>) -> App {
        let mut app = mk();
        app.clipboard = |text| {
            COPIED.with_borrow_mut(|copied| copied.push(text.to_owned()));
            Ok(())
        };
        for block in blocks {
            app.commit(block);
        }
        app.on_term_event(ctrl('t'));
        app
    }

    /// The copies since the last call.
    fn copied() -> Vec<String> {
        COPIED.take()
    }

    fn reply(text: &str) -> Block {
        Block::Assistant(text.to_owned())
    }

    fn numbered(n: usize) -> Block {
        let rows = (1..=n).map(|i| format!("row {i}."));
        Block::Raw(rows.collect::<Vec<_>>().join("\n"))
    }

    fn tool(name: &str, args: serde_json::Value, output: &str) -> Block {
        Block::Tool {
            tool: name.into(),
            args: args.to_string(),
            output: output.into(),
            is_error: false,
            duration: None,
            seq: 0,
        }
    }

    /// One painted frame.
    struct Shot(Buffer);

    fn shoot(app: &mut App, w: u16, h: u16) -> Shot {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        app.render_view(area, &mut buf);
        Shot(buf)
    }

    impl Shot {
        /// The characters of row `y` with the column each is at.
        fn cells(&self, y: u16) -> Vec<(u16, &str)> {
            let mut cells = Vec::new();
            let mut x = 0;
            while x < self.0.area.width {
                let symbol = self.0[(x, y)].symbol();
                cells.push((x, symbol));
                x += (symbol.width() as u16).max(1);
            }
            cells
        }

        fn row(&self, y: u16) -> String {
            let row: String = self.cells(y).iter().map(|(_, symbol)| *symbol).collect();
            row.trim_end().to_owned()
        }

        fn text(&self) -> String {
            let rows = (0..self.0.area.height).map(|y| self.row(y));
            rows.collect::<Vec<_>>().join("\n")
        }

        /// Where `text` starts on screen.
        fn start(&self, text: &str) -> (u16, u16) {
            for y in 0..self.0.area.height {
                let cells = self.cells(y);
                for (i, (x, _)) in cells.iter().enumerate() {
                    let rest: String = cells[i..].iter().map(|(_, symbol)| *symbol).collect();
                    if rest.starts_with(text) {
                        return (*x, y);
                    }
                }
            }
            panic!("{text:?} is not on screen:\n{}", self.text());
        }

        /// The last column `text` takes on screen.
        fn end(&self, text: &str) -> (u16, u16) {
            let (x, y) = self.start(text);
            (x + text.width() as u16 - 1, y)
        }

        /// The highlighted characters, a line per row that has any.
        fn highlighted(&self) -> String {
            let rows = (0..self.0.area.height).map(|y| {
                let cells = self.cells(y).into_iter();
                let lit = cells.filter(|(x, _)| {
                    let modifier = self.0[(*x, y)].modifier;
                    modifier.contains(Modifier::REVERSED)
                });
                lit.map(|(_, symbol)| symbol).collect::<String>()
            });
            rows.filter(|row| !row.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        }
    }

    fn mouse(app: &mut App, kind: MouseEventKind, (column, row): (u16, u16)) {
        app.on_term_event(CtEvent::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
    const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
    const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) {
        mouse(app, DOWN, from);
        mouse(app, DRAG, to);
        mouse(app, UP, to);
    }

    /// Drag from the start of `first` to the end of `last` on a `w` x `h`
    /// screen and return what reached the clipboard.
    fn copy(app: &mut App, (w, h): (u16, u16), first: &str, last: &str) -> String {
        let shot = shoot(app, w, h);
        drag(app, shot.start(first), shot.end(last));
        let copied = copied();
        assert_eq!(copied.len(), 1, "one copy, on release: {copied:?}");
        copied.into_iter().next().unwrap()
    }

    // ── what is copied ──

    /// A drag copies its text and says so until the next key or press.
    #[tokio::test]
    async fn a_drag_copies_the_text_it_covers() {
        let mut app = open(vec![reply("Run cargo test --workspace before you push.")]);
        let text = copy(&mut app, (80, 24), "cargo", "workspace");
        assert_eq!(text, "cargo test --workspace");
        let shot = shoot(&mut app, 80, 24);
        assert!(
            shot.text()
                .contains("  ✓ Copied 22 characters to clipboard"),
            "{}",
            shot.text()
        );
        app.on_term_event(k(KeyCode::Up));
        assert!(!shoot(&mut app, 80, 24).text().contains("Copied"));

        let shot = shoot(&mut app, 80, 24);
        drag(&mut app, shot.end("workspace"), shot.start("cargo"));
        assert_eq!(copied(), ["cargo test --workspace"]);
        assert!(shoot(&mut app, 80, 24).text().contains("Copied"));
        mouse(&mut app, DOWN, (4, 5));
        assert!(!shoot(&mut app, 80, 24).text().contains("Copied"));
    }

    /// A wrap leaves no mark in the copy, at a space or inside a word.
    #[tokio::test]
    async fn wrapped_text_copies_as_it_was_written() {
        let word = "abcdefghij".repeat(6);
        let prose = format!("Begin with **bold words**, then {word} and `code of mine` to finish$");
        let shown = prose.replace("**", "").replace('`', "");
        let raw = format!("note  with  gaps {word} goes on until the stop$");
        for width in [16, 23, 40, 41, 77] {
            let mut app = open(vec![Block::User(prose.clone())]);
            assert_eq!(copy(&mut app, (width, 40), "Begin", "$"), prose);
            let mut app = open(vec![reply(&prose)]);
            assert_eq!(copy(&mut app, (width, 40), "Begin", "$"), shown);
            let mut app = open(vec![reply(&format!("> {prose}"))]);
            assert_eq!(copy(&mut app, (width, 40), "Begin", "$"), shown);
            let mut app = open(vec![reply(&format!("## {prose}"))]);
            assert_eq!(copy(&mut app, (width, 40), "Begin", "$"), shown);
            let mut app = open(vec![reply(&format!("```\n{raw}\n```"))]);
            assert_eq!(copy(&mut app, (width, 40), "note", "$"), raw);
            let mut app = open(vec![Block::Raw(raw.clone())]);
            assert_eq!(copy(&mut app, (width, 40), "note", "$"), raw);
        }
    }

    /// Blocks keep the lines between them and lose their gutters.
    #[tokio::test]
    async fn gutters_stay_behind_and_blank_lines_stay() {
        let mut app = open(vec![
            Block::User("first ask\nsecond line".into()),
            reply("The reply.\n\n```\nfn main() {\n    run();\n}\n```"),
            tool("bash", serde_json::json!({ "command": "ls" }), "a.rs\nb.rs"),
        ]);
        assert_eq!(
            copy(&mut app, (80, 40), "▌ first", "b.rs"),
            "first ask\nsecond line\n\nThe reply.\n\nfn main() {\n    run();\n}\n\nRan  ls\na.rs\nb.rs"
        );
    }

    /// A wrapped list item keeps its marker and nesting, not its wrap indent.
    #[tokio::test]
    async fn a_wrapped_list_item_copies_as_one_line() {
        let list = "- one two three four five six\n  - seven eight nine ten eleven";
        let mut app = open(vec![reply(list)]);
        assert_eq!(
            copy(&mut app, (20, 40), "• one", "eleven"),
            "• one two three four five six\n  • seven eight nine ten eleven"
        );
    }

    /// An edit copies as its code, without the card's line numbers.
    #[tokio::test]
    async fn an_edit_copies_without_its_line_numbers() {
        let args = serde_json::json!({
            "file_path": "a.rs", "old_string": "let a = 1;", "new_string": "let a = 2;",
        });
        let mut app = open(vec![tool("edit_file", args, "ok")]);
        assert_eq!(
            copy(&mut app, (80, 40), "-let", "+let a = 2;"),
            "-let a = 1;\n+let a = 2;"
        );
    }

    /// A notice copies without the indent that hangs it beside its badge.
    #[tokio::test]
    async fn a_notice_copies_without_its_indent() {
        let why = "bwrap is not installed on this machine, so writes are only checked by path";
        let notice = Notice::sandbox(Warning::Weak(why.into()));
        let mut app = open(vec![Block::Notice(notice)]);
        assert_eq!(
            copy(&mut app, (64, 40), "bwrap", "full-access"),
            format!("{why}\nworkspace-write protection is close to full-access")
        );
    }

    /// A wide character is copied whole from either half, and counts as one.
    #[tokio::test]
    async fn a_wide_character_is_taken_by_either_half() {
        let mut app = open(vec![reply("日本語のテキスト")]);
        let (x, y) = shoot(&mut app, 80, 24).start("日");
        // From the right half of 本 to the left half of の.
        drag(&mut app, (x + 3, y), (x + 6, y));
        assert_eq!(copied(), ["本語の"]);
        let text = shoot(&mut app, 80, 24).text();
        assert!(text.contains("✓ Copied 3 characters"), "{text}");
        // Both halves of one.
        drag(&mut app, (x, y), (x + 1, y));
        assert_eq!(copied(), ["日"]);
        let text = shoot(&mut app, 80, 24).text();
        assert!(text.contains("✓ Copied 1 character to clipboard"), "{text}");

        // Wrapped, no space appears between the halves.
        let long = "日本語のテキストを長く書く".repeat(3);
        let mut app = open(vec![reply(&format!("{long}。"))]);
        assert_eq!(copy(&mut app, (21, 24), "日", "。"), format!("{long}。"));
    }

    /// A joined emoji counts as one character.
    #[tokio::test]
    async fn the_count_is_of_characters_as_read() {
        let mut app = open(vec![reply("ok 👩‍💻é done")]);
        assert_eq!(copy(&mut app, (80, 24), "👩‍💻", "é"), "👩‍💻é");
        let text = shoot(&mut app, 80, 24).text();
        assert!(text.contains("✓ Copied 2 characters"), "{text}");
    }

    /// A link shows and copies its label, on every row it wraps over.
    #[tokio::test]
    async fn a_link_is_its_label() {
        let src = "See [the long guide to sessions](https://sakana.ai/guide) first.";
        for width in [80, 18] {
            let mut app = open(vec![reply(src)]);
            let text = shoot(&mut app, width, 24).text();
            assert!(!text.contains("sakana.ai"), "{text}");
            assert_eq!(
                copy(&mut app, (width, 24), "See", "first."),
                "See the long guide to sessions first."
            );
        }
    }

    /// Output copies as the terminal shows it: expanded tabs as spaces, no
    /// control characters, no blanks at the end of a line.
    #[tokio::test]
    async fn output_copies_as_it_is_shown() {
        let output = "a\tb   \n\u{1b}[31mred";
        let args = serde_json::json!({ "command": "x" });
        let mut app = open(vec![tool("bash", args, output)]);
        assert_eq!(
            copy(&mut app, (80, 24), "a  ", "red"),
            "a       b\n [31mred"
        );
    }

    /// A table copies as it is drawn.
    #[tokio::test]
    async fn a_table_copies_as_displayed() {
        let mut app = open(vec![reply("| a | bb |\n|---|---|\n| 1 | 2 |")]);
        assert_eq!(
            copy(&mut app, (80, 24), "a │", "1 │ 2"),
            "a │ bb\n──┼───\n1 │ 2"
        );
    }

    /// A tab in fenced code copies as a tab.
    #[tokio::test]
    async fn a_tab_in_fenced_code_copies_as_a_tab() {
        let mut app = open(vec![reply("```make\nall:\n\tcargo build\n```")]);
        assert_eq!(
            copy(&mut app, (80, 24), "all:", "build"),
            "all:\n\tcargo build"
        );
    }

    /// Each banner row copies from its first character, in either layout.
    #[tokio::test]
    async fn the_banner_copies_without_its_margin() {
        for width in [24, 40, 80, 120] {
            let mut app = open(Vec::new());
            let shot = shoot(&mut app, width, 30);
            let mut rows = 0;
            for y in 0..30 {
                drag(&mut app, (0, y), (width - 1, y));
                if let [text] = &copied()[..] {
                    let row = shot.row(y);
                    assert_eq!(row.strip_prefix(ui::MARGIN), Some(text.as_str()), "{width}");
                    rows += 1;
                }
            }
            assert!(rows >= 2, "{rows} banner rows copied at {width}");
        }
    }

    /// A failed copy says so in `/copy`'s words.
    #[tokio::test]
    async fn a_failed_copy_says_so() {
        let mut app = open(vec![reply("some text")]);
        app.clipboard = |_| Err("xsel: not found".into());
        let shot = shoot(&mut app, 100, 24);
        drag(&mut app, shot.start("some"), shot.end("text"));
        let text = shoot(&mut app, 100, 24).text();
        assert!(
            text.contains(
                "· Sent to the terminal as OSC 52; no clipboard tool worked: xsel: not found"
            ),
            "{text}"
        );
        assert!(!text.contains("Copied"), "{text}");
    }

    // ── the gesture ──

    /// The highlight outlasts the copy, until a press; a click copies nothing.
    #[tokio::test]
    async fn the_highlight_stays_until_the_next_press() {
        let mut app = open(vec![reply("alpha beta\n\ngamma delta")]);
        let shot = shoot(&mut app, 80, 24);
        assert_eq!(shot.highlighted(), "");
        mouse(&mut app, DOWN, shot.start("beta"));
        mouse(&mut app, DRAG, shot.end("gamma"));
        assert_eq!(shoot(&mut app, 80, 24).highlighted(), "beta\ngamma");
        assert_eq!(copied(), [""; 0], "nothing before the release");
        mouse(&mut app, UP, shot.end("gamma"));
        assert_eq!(copied(), ["beta\n\ngamma"]);
        app.on_term_event(k(KeyCode::Up));
        assert_eq!(shoot(&mut app, 80, 24).highlighted(), "beta\ngamma");

        let at = shot.start("delta");
        mouse(&mut app, DOWN, at);
        mouse(&mut app, UP, at);
        let after = shoot(&mut app, 80, 24);
        assert_eq!(after.highlighted(), "");
        assert_eq!(copied(), [""; 0]);
        assert!(!after.text().contains("Copied"), "{}", after.text());
    }

    /// Dragging over blanks or gutters alone, or pressing outside the
    /// transcript, leaves the clipboard as it was.
    #[tokio::test]
    async fn a_drag_over_nothing_copies_nothing() {
        let mut app = open(vec![Block::User("ask".into()), reply("answer")]);
        let shot = shoot(&mut app, 80, 24);
        let (x, y) = shot.start("▌");
        drag(&mut app, (x, y), (x + 1, y));
        drag(&mut app, (40, y), (60, y));
        drag(&mut app, (0, 0), shot.end("answer"));
        for button in [MouseButton::Right, MouseButton::Middle] {
            mouse(&mut app, MouseEventKind::Down(button), shot.start("ask"));
            mouse(&mut app, MouseEventKind::Drag(button), shot.end("ask"));
            mouse(&mut app, MouseEventKind::Up(button), shot.end("ask"));
        }
        assert_eq!(copied(), [""; 0]);
        assert_eq!(shoot(&mut app, 80, 24).highlighted(), "");

        drag(&mut app, shot.start("swer"), (3, 17));
        assert_eq!(copied(), ["swer"]);
    }

    /// The wheel scrolls under a drag, and text out of sight stays selected.
    #[tokio::test]
    async fn scrolling_during_a_drag_keeps_the_selection_on_its_text() {
        let mut app = open(vec![numbered(60)]);
        let shot = shoot(&mut app, 80, 24);
        let from = shot.end("row 55.");
        mouse(&mut app, DOWN, from);
        for _ in 0..4 {
            mouse(&mut app, MouseEventKind::ScrollUp, from);
        }
        let shot = shoot(&mut app, 80, 24);
        assert!(!shot.text().contains("row 55."), "{}", shot.text());
        assert!(shot.highlighted().contains("row 45."), "{}", shot.text());
        mouse(&mut app, UP, shot.start("row 40."));
        let rows: Vec<String> = (40..=55).map(|i| format!("row {i}.")).collect();
        assert_eq!(copied(), [rows.join("\n")]);
    }

    /// Held at an edge of the pane, a drag scrolls, and goes on while the
    /// pointer rests.
    #[tokio::test]
    async fn dragging_to_an_edge_scrolls() {
        let mut app = open(vec![numbered(60)]);
        let shot = shoot(&mut app, 80, 24);
        let (_, bottom) = shot.start("row 60.");
        let top = 3;
        assert_eq!(shot.row(top), "row 43.");
        let first = |app: &mut App| shoot(app, 80, 24).row(top);

        mouse(&mut app, DOWN, shot.end("row 50."));
        mouse(&mut app, DRAG, (0, top));
        assert_eq!(first(&mut app), "row 42.");
        for _ in 0..10 {
            app.on_tick();
        }
        assert_eq!(first(&mut app), "row 32.");
        mouse(&mut app, UP, (0, top));
        let rows: Vec<String> = (32..=50).map(|i| format!("row {i}.")).collect();
        assert_eq!(copied(), [rows.join("\n")]);
        app.on_tick();
        assert_eq!(first(&mut app), "row 32.", "only while the button is down");

        mouse(&mut app, DOWN, (0, top));
        mouse(&mut app, DRAG, (6, bottom));
        mouse(&mut app, DRAG, (6, bottom + 3));
        assert_eq!(first(&mut app), "row 34.");
        mouse(&mut app, UP, (6, bottom));
        let last = 34 + (bottom - top);
        let rows: Vec<String> = (32..=last).map(|i| format!("row {i}.")).collect();
        assert_eq!(copied(), [rows.join("\n")]);
    }

    /// Selecting along the first row on screen does not scroll it away.
    #[tokio::test]
    async fn a_drag_along_the_top_row_stays_on_it() {
        let mut app = open(vec![numbered(60)]);
        let before = shoot(&mut app, 80, 24);
        for x in 1..6 {
            if x == 1 {
                mouse(&mut app, DOWN, (0, 3));
            }
            mouse(&mut app, DRAG, (x, 3));
        }
        app.on_tick();
        mouse(&mut app, UP, (5, 3));
        assert_eq!(copied(), [before.row(3).trim_end_matches('.')]);
    }

    /// Rows committed during a drag scroll into sight only on its release.
    #[tokio::test]
    async fn new_rows_do_not_move_the_text_under_a_drag() {
        let mut app = open(vec![numbered(60)]);
        let shot = shoot(&mut app, 80, 24);
        mouse(&mut app, DOWN, shot.start("row 50."));
        app.commit(Block::Raw("late".into()));
        let during = shoot(&mut app, 80, 24);
        assert_eq!(during.start("row 50."), shot.start("row 50."));
        mouse(&mut app, UP, shot.end("row 51."));
        assert_eq!(copied(), ["row 50.\nrow 51."]);
        let after = shoot(&mut app, 80, 24);
        assert!(after.text().contains("late"), "{}", after.text());
        assert_eq!(after.highlighted(), "row 50.\nrow 51.");
    }

    /// A resize drops the selection, a drag in progress included.
    #[tokio::test]
    async fn a_resize_clears_the_selection() {
        let mut app = open(vec![reply("alpha beta gamma")]);
        for size in [(60, 24), (60, 30)] {
            let shot = shoot(&mut app, 80, 24);
            drag(&mut app, shot.start("alpha"), shot.end("beta"));
            assert_eq!(copied(), ["alpha beta"]);
            assert_eq!(shoot(&mut app, size.0, size.1).highlighted(), "");

            let shot = shoot(&mut app, 80, 24);
            mouse(&mut app, DOWN, shot.start("alpha"));
            shoot(&mut app, size.0, size.1);
            mouse(&mut app, UP, shot.end("beta"));
            assert_eq!(copied(), [""; 0]);
        }
    }

    /// A move with no button down ends a drag whose release was lost.
    #[tokio::test]
    async fn a_lost_release_ends_the_drag() {
        let mut app = open(vec![numbered(60)]);
        let shot = shoot(&mut app, 80, 24);
        mouse(&mut app, DOWN, shot.start("row 50."));
        mouse(&mut app, DRAG, (0, 0));
        mouse(&mut app, MouseEventKind::Moved, (10, 10));
        let before = shoot(&mut app, 80, 24);
        app.on_tick();
        let after = shoot(&mut app, 80, 24);
        assert_eq!(after.text(), before.text());
        assert_eq!(after.highlighted(), "");
        mouse(&mut app, UP, (10, 10));
        assert_eq!(copied(), [""; 0]);
    }

    // ── the view ──

    /// It opens at the end and stays there as rows are committed, until the
    /// reader scrolls up; back at the end it follows again.
    #[tokio::test]
    async fn it_follows_new_rows_until_scrolled_up() {
        let mut app = open(vec![numbered(60)]);
        assert!(shoot(&mut app, 80, 24).text().contains("row 60."));
        app.commit(Block::Raw("second".into()));
        assert!(shoot(&mut app, 80, 24).text().contains("second"));

        mouse(&mut app, MouseEventKind::ScrollUp, (5, 5));
        let before = shoot(&mut app, 80, 24);
        assert!(!before.text().contains("second"), "{}", before.text());
        app.commit(Block::Raw("third".into()));
        assert_eq!(shoot(&mut app, 80, 24).text(), before.text(), "held");

        for _ in 0..3 {
            mouse(&mut app, MouseEventKind::ScrollDown, (5, 5));
        }
        assert!(shoot(&mut app, 80, 24).text().contains("third"));
        app.commit(Block::Raw("fourth".into()));
        assert!(shoot(&mut app, 80, 24).text().contains("fourth"));
    }

    #[tokio::test]
    async fn the_keys_scroll_by_row_page_and_end() {
        let mut app = open(vec![numbered(100)]);
        let first = |app: &mut App| shoot(app, 80, 24).row(3);
        let end = first(&mut app);
        assert_eq!(end, "row 83.");
        for (key, row) in [
            (KeyCode::Up, "row 82."),
            (KeyCode::PageUp, "row 65."),
            (KeyCode::PageDown, "row 82."),
            (KeyCode::Down, "row 83."),
            (KeyCode::Down, "row 83."),
            (KeyCode::Home, ""),
            (KeyCode::End, "row 83."),
        ] {
            app.on_term_event(k(key));
            assert_eq!(first(&mut app), row, "{key:?}");
        }
        app.on_term_event(k(KeyCode::Home));
        assert!(shoot(&mut app, 80, 24).text().contains("Sakana Code"));
    }

    /// The rows are the chat's own, a run of reads still one row.
    #[tokio::test]
    async fn it_shows_what_the_chat_prints() {
        let blocks = || {
            let read = |path: &str| {
                let args = serde_json::json!({ "path": path });
                tool("read_file", args, "one\ntwo")
            };
            vec![
                Block::User("look around".into()),
                read("a.rs"),
                read("b.rs"),
                read("c.rs"),
                reply("First part."),
                reply("Second part."),
                read("d.rs"),
            ]
        };
        let mut app = open(Vec::new());
        for block in blocks() {
            app.commit(block);
            shoot(&mut app, 80, 60);
        }
        let shown = shoot(&mut app, 80, 60).text();
        assert!(
            shown.contains("Read  3 files (a.rs, b.rs, c.rs)"),
            "{shown}"
        );
        let printed: Vec<String> = app
            .take_unflushed_lines(80)
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect();
        assert!(shown.contains(&printed.join("\n")), "{shown}");
    }

    /// The status row says the turn runs, then how it ended.
    ///
    /// A reply still streaming is not shown.
    #[tokio::test]
    async fn the_status_row_says_what_the_session_does() {
        let mut app = open(vec![Block::User("go".into())]);
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        let delta = "half a sen".to_owned();
        app.on_core_event(ev("s", EventMsg::AgentMessageDelta { delta }));
        let text = shoot(&mut app, 80, 24).text();
        assert!(text.contains("Working…"), "{text}");
        assert!(!text.contains("half a sen"), "{text}");
        app.commit(reply("All done."));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        let text = shoot(&mut app, 80, 24).text();
        assert!(text.contains("  Finished · All done."), "{text}");
    }

    /// The view has the mouse only while it is open, and every way back
    /// leaves the turn running and the composer alone.
    #[tokio::test]
    async fn it_closes_without_touching_the_turn() {
        for close in [k(KeyCode::Esc), k(KeyCode::Char('q')), ctrl('t'), ctrl('c')] {
            let mut app = open(vec![reply("text")]);
            app.on_core_event(ev("s", EventMsg::TurnStarted));
            assert!(app.view_open() && app.view_takes_mouse());
            typ(&mut app, "hi");
            app.on_term_event(close);
            assert!(!app.view_open() && !app.view_takes_mouse());
            assert!(app.is_busy(), "the turn runs on");
            assert!(!app.exit_armed, "ctrl+c only closed the view");
            assert!(app.composer.text.is_empty());

            drag(&mut app, (0, 0), (9, 9));
            assert_eq!(copied(), [""; 0], "the chat's mouse is the terminal's");
            app.on_term_event(ctrl('o'));
            assert!(app.view_open() && !app.view_takes_mouse());
        }
    }

    /// AltGr types text and can arrive as Ctrl+Alt: it is not the shortcut.
    #[tokio::test]
    async fn ctrl_alt_t_does_not_open_the_view() {
        let mut app = mk();
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        app.on_term_event(kmod(KeyCode::Char('t'), altgr));
        assert!(!app.view_open());
    }

    /// No screen size panics, an empty one included.
    #[tokio::test]
    async fn a_tiny_screen_does_not_panic() {
        let mut app = open(vec![reply("日本語 and [link](https://x.example)")]);
        for (w, h) in [(0, 0), (1, 1), (3, 5), (12, 8), (80, 2)] {
            shoot(&mut app, w, h);
            drag(&mut app, (0, 0), (w, h));
            app.on_term_event(k(KeyCode::PageUp));
            app.on_tick();
            shoot(&mut app, w, h);
        }
    }
}
