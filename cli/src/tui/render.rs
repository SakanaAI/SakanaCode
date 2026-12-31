//! The inline surface: main-buffer rendering with native scrollback.
//!
//! Instead of owning the whole alternate screen, this surface prints
//! finalized transcript blocks ONCE — they scroll into the terminal's real
//! scrollback and become the terminal's rows — and keeps only a small live
//! tail (running tools, streamed text, fish, composer, status) repainted in
//! place at the bottom. The user scrolls, searches, and selects with their
//! terminal's own machinery; the transcript survives exit in the shell.
//!
//! This file owns the frame; the concerns live in their own files: the
//! frame diff in [`screen`], the cell-to-escape encoding in [`ansi`], the
//! named escape sequences in [`esc`]. The event loop that calls it is in
//! `runtime`.

mod ansi;
mod esc;
mod screen;

use std::io::Write;

use anyhow::Result;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::app::App;
pub(super) use screen::Screen;

/// Rows of transcript replayed after a width change. Codex's cap for
/// xterm.js terminals, whose scrollback keeps about this much; replaying
/// more is work the terminal throws away.
const REFLOW_MAX_ROWS: usize = 3_000;

/// One frame: replay the transcript if the width changed, flush newly
/// committed blocks, paint the tail.
pub(super) fn draw_frame<W: Write>(app: &mut App, screen: &mut Screen, w: &mut W) -> Result<()> {
    let size = crossterm::terminal::size()?;
    draw_frame_at(app, screen, w, size)
}

/// [`draw_frame`] with the size injected (testable without a terminal).
///
/// Transcript delivery is a TRANSACTION owned here: pending blocks are
/// inspected without mutation, and the watermark advances only after the
/// write succeeded — a failed write leaves them pending for the next frame.
///
/// A width change follows Codex's resize reflow: the terminal re-wrapped
/// every row it holds, in ways that differ per terminal, so the transcript
/// in memory is the only truth left. Clear the terminal, scrollback
/// included, and emit the flushed blocks again at the new width; the same
/// call then runs the stable pass that flushes pending blocks — callers
/// never coordinate follow-up frames. Whatever the terminal showed before
/// the session started goes with the clear.
fn draw_frame_at<W: Write>(
    app: &mut App,
    screen: &mut Screen,
    w: &mut W,
    size: (u16, u16),
) -> Result<()> {
    let (tw, th) = size;
    let tail_h = app.tail_height(tw, th);
    let mut buf = Buffer::empty(Rect::new(0, 0, tw, tail_h));
    let cursor = app.render_tail_into(&mut buf);
    let overlay = app.overlay_height(tw, th) as usize;
    if screen.needs_reflow(tw) {
        let replay = app.recent_committed_lines(tw, REFLOW_MAX_ROWS);
        screen.hard_clear(w)?;
        screen.draw(w, (tw, th), &replay, &buf, cursor, overlay)?;
    }
    let batch = app.peek_unflushed(tw);
    screen.draw(w, (tw, th), &batch.lines, &buf, cursor, overlay)?;
    app.mark_flushed(batch.cursor);
    Ok(())
}

/// The last frame before exit: settle a turn cut short, flush what is
/// pending, then wipe the tail so the shell prompt starts directly under the
/// transcript, with no composer, fish, status line or palette gap behind it.
pub(super) fn draw_exit_frame<W: Write>(
    app: &mut App,
    screen: &mut Screen,
    w: &mut W,
) -> Result<()> {
    let size = crossterm::terminal::size()?;
    draw_exit_frame_at(app, screen, w, size)
}

/// [`draw_exit_frame`] with the size injected.
fn draw_exit_frame_at<W: Write>(
    app: &mut App,
    screen: &mut Screen,
    w: &mut W,
    size: (u16, u16),
) -> Result<()> {
    app.settle_for_exit();
    draw_frame_at(app, screen, w, size)?;
    screen.erase_tail(w)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! End-to-end frame tests through a miniature terminal emulator: drive
    //! real `App` state through the real frame pipeline and interpret the
    //! emitted escapes, so streaming/commit invariants are checked against
    //! what a terminal would actually SHOW — not against our own model.

    use super::super::app::test_support::{ev, k, mk, turn_id, typ};
    use super::super::app::Block;
    use super::*;
    use crossterm::event::KeyCode;
    use sakanacode_core::middleware::ExtCmd;
    use sakanacode_core::protocol::EventMsg;

    const W: usize = 60;
    const H: usize = 24;

    /// Just enough VT100 to replay our own output: prints, CR/LF with
    /// bottom-row scrolling into `scrolled`, CUU/CUD/CUF, CUP/ED/EL, SGR
    /// stripped. Anything scrolled off the top is IMMUTABLE, exactly like
    /// real scrollback. Erasing below from the first cell archives the screen
    /// first, as tmux does.
    struct MiniTerm {
        rows: Vec<String>,
        scrolled: Vec<String>,
        row: usize,
        col: usize,
    }

    impl MiniTerm {
        fn new() -> Self {
            Self {
                rows: vec![String::new(); H],
                scrolled: Vec::new(),
                row: 0,
                col: 0,
            }
        }

        fn put(&mut self, c: char) {
            let line = &mut self.rows[self.row];
            while line.chars().count() < self.col {
                line.push(' ');
            }
            let byte = line
                .char_indices()
                .nth(self.col)
                .map(|(i, _)| i)
                .unwrap_or(line.len());
            let end = line[byte..]
                .chars()
                .next()
                .map(|ch| byte + ch.len_utf8())
                .unwrap_or(line.len());
            line.replace_range(byte..end, &c.to_string());
            self.col += 1;
        }

        fn linefeed(&mut self) {
            if self.row + 1 < self.rows.len() {
                self.row += 1;
            } else {
                self.scrolled.push(self.rows.remove(0));
                self.rows.push(String::new());
            }
        }

        fn feed(&mut self, s: &str) {
            let mut it = s.chars().peekable();
            while let Some(c) = it.next() {
                match c {
                    '\r' => self.col = 0,
                    '\n' => self.linefeed(),
                    '\x1b' => {
                        if it.peek() != Some(&'[') {
                            continue;
                        }
                        it.next();
                        let mut params = String::new();
                        let mut fin = ' ';
                        for c in it.by_ref() {
                            if c.is_ascii_alphabetic() {
                                fin = c;
                                break;
                            }
                            params.push(c);
                        }
                        let n: usize = params
                            .trim_start_matches('?')
                            .split(';')
                            .next()
                            .unwrap_or("")
                            .parse()
                            .unwrap_or(if fin == 'J' || fin == 'K' { 0 } else { 1 });
                        match fin {
                            'A' => self.row = self.row.saturating_sub(n),
                            'B' => self.row = (self.row + n).min(self.rows.len() - 1),
                            'C' => self.col += n,
                            'D' => self.col = self.col.saturating_sub(n),
                            'H' => {
                                self.row = 0;
                                self.col = 0;
                            }
                            'J' if n == 0 => {
                                let (row, col) = (self.row, self.col);
                                if (row, col) == (0, 0) {
                                    let used = self.rows.iter().rposition(|r| !r.is_empty());
                                    let used = used.map_or(0, |last| last + 1);
                                    self.scrolled.extend_from_slice(&self.rows[..used]);
                                }
                                let keep: String = self.rows[row].chars().take(col).collect();
                                self.rows[row] = keep;
                                for r in &mut self.rows[row + 1..] {
                                    r.clear();
                                }
                            }
                            'K' => {
                                let (row, col) = (self.row, self.col);
                                let keep: String = self.rows[row].chars().take(col).collect();
                                self.rows[row] = keep;
                            }
                            _ => {} // SGR, modes, 2K handled below via n? no-op
                        }
                        if fin == 'K' && n == 2 {
                            self.rows[self.row].clear();
                        }
                    }
                    c => self.put(c),
                }
            }
        }

        /// Shorten the terminal to `height` rows: the rows below the cursor
        /// go first, then the top ones scroll off.
        fn shrink(&mut self, height: usize) {
            self.rows.truncate(height.max(self.row + 1));
            let off = self.rows.len() - height;
            self.scrolled.extend(self.rows.drain(..off));
            self.row -= off;
        }

        /// The numbers of the `transcript line`s held, oldest first.
        fn transcript_lines(&self) -> Vec<usize> {
            self.everything()
                .lines()
                .filter_map(|l| l.split("transcript line ").nth(1)?.trim().parse().ok())
                .collect()
        }

        fn everything(&self) -> String {
            let mut all = self.scrolled.clone();
            all.extend(self.rows.clone());
            all.join("\n")
        }
    }

    fn frame(app: &mut App, screen: &mut Screen, term: &mut MiniTerm) -> String {
        frame_at(app, screen, term, W as u16)
    }

    /// One frame through the REAL `draw_frame_at` branching, at `tw` columns.
    fn frame_at(app: &mut App, screen: &mut Screen, term: &mut MiniTerm, tw: u16) -> String {
        let mut out = Vec::new();
        draw_frame_at(app, screen, &mut out, (tw, term.rows.len() as u16)).unwrap();
        let raw = String::from_utf8(out).unwrap();
        term.feed(&raw);
        raw
    }

    /// The streaming invariants, checked against a replayed terminal:
    /// windowed live text never scrolls into history, the finalized reply
    /// lands in the transcript exactly once, markdown-styled.
    #[tokio::test]
    async fn streaming_never_leaks_and_finalizes_once_with_markdown() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term); // banner flush

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        for i in 0..40 {
            app.on_core_event(ev(
                "s",
                EventMsg::AgentMessageDelta {
                    delta: format!("stream line {i}\n"),
                },
            ));
            frame(&mut app, &mut screen, &mut term);
        }

        // Mid-stream: the live window shows only the TAIL of the stream,
        // and no streamed row has scrolled into (immutable) history.
        let visible = term.rows.join("\n");
        assert!(visible.contains("stream line 39"), "stream tail visible");
        assert!(
            visible.contains("lines streaming"),
            "window marker shown: {visible}"
        );
        let leaked = term
            .scrolled
            .iter()
            .filter(|l| l.contains("stream line"))
            .count();
        assert_eq!(leaked, 0, "streamed rows must never enter history");

        // Finalize with markdown; the reply commits once.
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessage {
                text: "reply with **bold** words".into(),
                response_id: None,
            },
        ));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        let raw = frame(&mut app, &mut screen, &mut term);

        assert!(
            raw.contains(";1;") || raw.contains("[0;1m") || raw.contains(";1m"),
            "markdown bold reaches the terminal as SGR bold: {raw:?}"
        );
        let all = term.everything();
        assert_eq!(
            all.matches("bold").count(),
            1,
            "finalized reply appears exactly once: {all}"
        );
        assert!(
            !term.rows.join("\n").contains("stream line"),
            "streamed window replaced by the finalized reply"
        );
    }

    /// With blank-line boundaries in the stream, finished paragraphs flow
    /// into the terminal's record WHILE streaming — and each lands exactly
    /// once after finalize reconciles against the committed prefix.
    #[tokio::test]
    async fn streaming_paragraphs_flow_into_history_incrementally() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        let para = |i: usize| format!("paragraph number {i} content\n\n");
        for i in 0..12 {
            app.on_core_event(ev("s", EventMsg::AgentMessageDelta { delta: para(i) }));
            frame(&mut app, &mut screen, &mut term);
        }

        // Mid-stream: early paragraphs already left the live window and
        // entered the record.
        let all = term.everything();
        assert!(
            all.contains("paragraph number 0 content"),
            "first paragraph already in the record: {all}"
        );

        let full: String = (0..12).map(para).collect();
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessage {
                text: full,
                response_id: None,
            },
        ));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        frame(&mut app, &mut screen, &mut term);

        let all = term.everything();
        for i in 0..12 {
            assert_eq!(
                all.matches(&format!("paragraph number {i} content"))
                    .count(),
                1,
                "paragraph {i} exactly once: {all}"
            );
        }
    }

    /// A block committed during a resize must still reach the record: the
    /// reflow frame repaints flushed content only, and the pending block
    /// flushes on the next stable frame — exactly once.
    #[tokio::test]
    async fn commit_during_resize_survives_the_reflow() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);
        for i in 0..30 {
            app.commit(Block::Raw(format!("flushed history {i}")));
        }
        frame(&mut app, &mut screen, &mut term); // flush the history

        // Committed while the resize debounce holds — unflushed at reflow.
        app.commit(Block::Raw("committed during resize".into()));
        frame_at(&mut app, &mut screen, &mut term, 50); // width change → reflow
        frame_at(&mut app, &mut screen, &mut term, 50); // stable → pending flushes

        let all = term.everything();
        assert_eq!(
            all.matches("committed during resize").count(),
            1,
            "pending block reaches the record exactly once: {all}"
        );
    }

    #[tokio::test]
    async fn markdown_hyperlinks_survive_scrollback_reflow() {
        let mut app = mk();
        let mut screen = Screen::new();
        app.commit(Block::Assistant(
            "| Link | Status |\n|---|---|\n| [Project docs](https://example.com/Docs_(API)) | Ready<br>Verified |\n\nhttps://example.org/bare"
                .into(),
        ));

        for width in [60, 18] {
            let size = (width, H as u16);
            let mut out = Vec::new();
            draw_frame_at(&mut app, &mut screen, &mut out, size).unwrap();
            let raw = String::from_utf8(out).unwrap();
            let url = "https://example.com/Docs_(API)";
            let open = format!("\x1b]8;;{url}\x1b\\");
            let close = "\x1b]8;;\x1b\\";
            assert!(raw.contains("\x1b]8;;https://example.org/bare\x1b\\"));
            assert!(!raw.contains("click_events="));
            let labels: &[_] = if width == 60 {
                &["Project docs"]
            } else {
                &["Project", "docs"]
            };
            for label in labels {
                assert!(raw.contains(&format!("{open}{label}{close}")), "{raw:?}");
            }
            assert!(raw.contains("Ready") && raw.contains("Verified") && !raw.contains("<br>"));
        }
    }

    /// A width change clears the terminal, scrollback included, and replays
    /// the flushed transcript at the new width — once, with nothing of the
    /// old paint left to show twice.
    #[tokio::test]
    async fn a_width_change_clears_and_replays_the_transcript() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut out = Vec::new();
        app.commit(Block::Raw("an earlier line".into()));
        draw_frame_at(&mut app, &mut screen, &mut out, (80, H as u16)).unwrap();

        let mut out = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut out, (50, H as u16)).unwrap();
        let out = String::from_utf8(out).unwrap();
        let cleared = out
            .find("\x1b[2J\x1b[3J")
            .expect("screen and scrollback wiped");
        assert_eq!(out.matches("an earlier line").count(), 1, "{out:?}");
        assert!(
            out.find("an earlier line").unwrap() > cleared,
            "replayed after the wipe"
        );

        // Same width again: nothing is cleared or replayed.
        let mut out = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut out, (50, H as u16)).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains("\x1b[2J") && !out.contains("an earlier line"));
    }

    /// A resize while a full-screen flow held the terminal still reflows the
    /// chat it returns to: the picker and an editor reset the screen, the
    /// Ctrl+O view only erases the tail.
    #[tokio::test]
    async fn a_width_change_under_a_full_screen_flow_reflows() {
        for reset in [true, false] {
            assert_reflows_after_full_screen_flow(reset);
        }
    }

    fn assert_reflows_after_full_screen_flow(reset: bool) {
        let mut app = mk();
        let mut screen = Screen::new();
        app.commit(Block::Raw("an earlier line".into()));
        draw_frame_at(&mut app, &mut screen, &mut Vec::new(), (80, H as u16)).unwrap();
        screen.erase_tail(&mut Vec::new()).unwrap();
        if reset {
            screen.reset();
        }

        let mut out = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut out, (50, H as u16)).unwrap();
        let out = String::from_utf8(out).unwrap();
        let cleared = out
            .find("\x1b[2J\x1b[3J")
            .expect("screen and scrollback wiped");
        assert!(
            out.find("an earlier line").unwrap() > cleared,
            "replayed after the wipe"
        );
    }

    /// The delivery transaction: ONE `draw_frame_at` call — reflow or not —
    /// flushes pending blocks exactly once. Quitting inside a resize
    /// debounce is the case that used to need caller-coordinated follow-up
    /// frames; now the exit path's single draw covers it.
    #[tokio::test]
    async fn one_frame_flushes_pending_blocks_even_through_a_reflow() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);
        for i in 0..30 {
            app.commit(Block::Raw(format!("flushed history {i}")));
        }
        frame(&mut app, &mut screen, &mut term);

        // The final response lands during the debounce (width changed since
        // the last paint, no stable frame yet); the app quits.
        app.commit(Block::Raw("final response during debounce".into()));
        let mut out = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut out, (50, H as u16)).unwrap();
        term.feed(std::str::from_utf8(&out).unwrap());

        let all = term.everything();
        assert_eq!(
            all.matches("final response during debounce").count(),
            1,
            "the final response reaches the record before exit: {all}"
        );

        // And on a quiet quit (no resize pending) the same single call
        // flushes normally.
        app.commit(Block::Raw("quiet quit note".into()));
        let mut out = Vec::new();
        draw_frame_at(&mut app, &mut screen, &mut out, (50, H as u16)).unwrap();
        term.feed(std::str::from_utf8(&out).unwrap());
        assert_eq!(term.everything().matches("quiet quit note").count(), 1);
    }

    /// The watermark advances only after a successful write: a failed write
    /// leaves the blocks pending, and the next healthy frame delivers them —
    /// exactly once, no loss.
    #[tokio::test]
    async fn failed_write_leaves_blocks_pending_for_the_next_frame() {
        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("pipe died"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("pipe died"))
            }
        }

        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.commit(Block::Raw("must not be lost".into()));
        let failed = draw_frame_at(
            &mut app,
            &mut screen,
            &mut FailingWriter,
            (W as u16, H as u16),
        );
        assert!(failed.is_err(), "the write failure surfaces");

        // Screen state may be torn; a fresh paint (as after a reconnect or
        // simply the next loop frame) must still deliver the block.
        let out = frame(&mut app, &mut screen, &mut term);
        assert!(out.contains("must not be lost"), "delivered on retry");
        let all = term.everything();
        assert_eq!(all.matches("must not be lost").count(), 1, "{all}");
    }

    /// A retry after committed paragraphs marks the discontinuity and the
    /// replayed reply commits fresh — the reader sees the abandoned partial,
    /// the notice, then the complete retried reply.
    #[tokio::test]
    async fn retry_marks_discontinuity_and_replays_fresh() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "attempt one partial\n\nmore".into(),
            },
        ));
        frame(&mut app, &mut screen, &mut term);
        app.on_core_event(ev(
            "s",
            EventMsg::StreamRetry {
                attempt: 1,
                max_attempts: Some(5),
                message: "reconnecting".into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "attempt two full\n\ndone".into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessage {
                text: "attempt two full\n\ndone".into(),
                response_id: None,
            },
        ));
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        frame(&mut app, &mut screen, &mut term);

        let all = term.everything();
        let partial = all
            .find("attempt one partial")
            .expect("abandoned partial visible");
        let notice = all
            .find("Connection dropped")
            .expect("discontinuity notice");
        let fresh = all.find("attempt two full").expect("retried reply");
        assert!(
            partial < notice && notice < fresh,
            "order: partial, notice, retry: {all}"
        );
        assert_eq!(all.matches("attempt two full").count(), 1);
    }

    /// The `/compact` lifecycle on the inline surface: the start note
    /// flushes once, the working line shows the compaction words while it
    /// runs, and the outcome lands exactly once with no stray notes.
    #[tokio::test]
    async fn compaction_flow_renders_inline() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        // The context signal gates /compact; seed it like the core would.
        app.on_core_event(ev(
            "seed",
            EventMsg::TokenUsage {
                context_tokens: 5_000,
                context_window: 120_000,
                compact_limit: 100_000,
                last_output_tokens: 0,
                total_input_tokens: 5_000,
                total_output_tokens: 0,
                total_cached_input_tokens: 0,
            },
        ));
        typ(&mut app, "/compact");
        app.on_term_event(k(KeyCode::Enter));
        frame(&mut app, &mut screen, &mut term);

        // Twice while running: the committed start note AND the live
        // working line both carry the phrase.
        let visible = term.rows.join("\n");
        assert_eq!(
            visible.matches("Compacting the context").count(),
            2,
            "start note + working words visible: {visible}"
        );

        let id = turn_id(&app).expect("compaction tracked like a turn");
        app.on_core_event(ev(
            &id,
            EventMsg::Compacted {
                tokens_before: 4000,
                tokens_after: 400,
            },
        ));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        frame(&mut app, &mut screen, &mut term);

        let all = term.everything();
        assert_eq!(
            all.matches("Compacted 4000 → 400 tokens").count(),
            1,
            "outcome exactly once: {all}"
        );
        assert!(!all.contains("Nothing to compact"), "{all}");
        assert!(!all.contains("Compaction cancelled"), "{all}");
        assert_eq!(
            all.matches("esc cancels").count(),
            1,
            "start note exactly once: {all}"
        );
        // Once after settle: only the committed note remains — the live
        // working line has cleared.
        assert_eq!(
            term.rows
                .join("\n")
                .matches("Compacting the context")
                .count(),
            1,
            "working line cleared after settle: {:?}",
            term.rows
        );
    }

    /// A committed block mid-stream (a finished tool) flushes ABOVE the
    /// still-streaming window, in order.
    #[tokio::test]
    async fn midstream_commit_lands_above_the_live_window() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "bash".into(),
                args: r#"{"command":"ls"}"#.into(),
            },
        ));
        frame(&mut app, &mut screen, &mut term);
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: "c1".into(),
                output: "tool-output-line".into(),
                exit_code: Some(0),
                images: Vec::new(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "after tool".into(),
            },
        ));
        frame(&mut app, &mut screen, &mut term);

        let all = term.everything();
        let tool_at = all.find("tool-output-line").expect("tool committed");
        let stream_at = all.find("after tool").expect("stream visible");
        assert!(tool_at < stream_at, "tool card above the live text: {all}");
        assert_eq!(all.matches("tool-output-line").count(), 1);
    }

    /// The exit frame through a replayed terminal.
    fn exit_frame(app: &mut App, screen: &mut Screen, term: &mut MiniTerm) {
        let mut out = Vec::new();
        draw_exit_frame_at(app, screen, &mut out, (W as u16, H as u16)).unwrap();
        term.feed(std::str::from_utf8(&out).unwrap());
    }

    /// Exiting via `/exit` (after opening the `/` slash palette, which covers
    /// the rows above the tail) flushes any pending transcript
    /// lines and erases the entire live tail, parking the cursor immediately
    /// below the transcript with no composer, fish, status line, or palette
    /// gap left behind.
    #[tokio::test]
    async fn exit_after_slash_palette_erases_tail_and_leaves_no_gap() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        for i in 0..15 {
            app.commit(Block::Raw(format!("transcript line {i}")));
        }
        frame(&mut app, &mut screen, &mut term);
        assert!(
            term.rows.join("\n").contains("Ask Sakana Code"),
            "the composer is on screen before the exit"
        );

        // Typing `/` opens the slash palette over the transcript; typing
        // `exit` narrows it to `/exit`.
        typ(&mut app, "/");
        frame(&mut app, &mut screen, &mut term);
        assert!(
            term.rows.join("\n").contains("/help"),
            "slash palette is visible before submitting /exit"
        );
        typ(&mut app, "exit");
        frame(&mut app, &mut screen, &mut term);

        // Submitting `/exit` closes the palette and requests quit.
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.should_quit);
        exit_frame(&mut app, &mut screen, &mut term);

        // The transcript holds none of these strings, so the rows at and
        // below the cursor being blank covers the fish and the status line.
        let visible = term.rows.join("\n");
        assert!(
            !visible.contains("/help") && !visible.contains("Ask Sakana Code"),
            "no composer or palette remains on screen: {visible}"
        );
        let last_transcript_row = term
            .rows
            .iter()
            .rposition(|r| r.contains("transcript line 14"))
            .expect("last transcript line stays visible on screen");
        assert_eq!(
            term.row,
            last_transcript_row + 1,
            "cursor parks on the row immediately below the last transcript line"
        );
        assert!(
            term.rows[term.row..].iter().all(|r| r.is_empty()),
            "all rows from the cursor to the bottom of the screen are blank: {:?}",
            &term.rows[term.row..]
        );
    }

    fn skills(count: usize) -> Vec<ExtCmd> {
        (0..count)
            .map(|i| ExtCmd {
                module_id: "@test/skills".into(),
                name: format!("skill-{i}"),
                descriptions: Default::default(),
            })
            .collect()
    }

    /// The palette lists every installed skill, so it can be longer than the
    /// screen. Opening it must not push the transcript off, and the selection
    /// stays in view past the last row shown.
    #[tokio::test]
    async fn long_slash_palette_keeps_the_transcript_on_screen() {
        let mut app = mk();
        app.set_ext_cmds(skills(40));
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        for i in 0..30 {
            app.commit(Block::Raw(format!("transcript line {i}")));
        }
        frame(&mut app, &mut screen, &mut term);

        typ(&mut app, "/");
        frame(&mut app, &mut screen, &mut term);
        let visible = term.rows.join("\n");
        assert!(visible.contains("transcript line"), "{visible}");
        typ(&mut app, "usage");
        frame(&mut app, &mut screen, &mut term);
        let visible = term.rows.join("\n");
        assert!(visible.contains("/usage"), "{visible}");
        assert!(visible.contains("transcript line 28"), "{visible}");

        for _ in 0.."usage".len() {
            app.on_term_event(k(KeyCode::Backspace));
        }
        for _ in 0..20 {
            app.on_term_event(k(KeyCode::Down));
            frame(&mut app, &mut screen, &mut term);
            let visible = term.rows.join("\n");
            assert!(visible.contains("><> /"), "selection in view: {visible}");
            assert!(visible.contains("transcript line"), "{visible}");
        }
    }

    /// A chat whose transcript fills the screen, with the tail at the bottom.
    fn full_chat() -> (App, Screen, MiniTerm) {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        for i in 0..30 {
            app.commit(Block::Raw(format!("transcript line {i}")));
        }
        frame(&mut app, &mut screen, &mut term);
        (app, screen, term)
    }

    /// The palette and a modal open over the transcript: nothing scrolls,
    /// and closing them puts every covered row back.
    #[tokio::test]
    async fn palette_and_modal_open_and_close_without_scrolling() {
        let (mut app, mut screen, mut term) = full_chat();
        let (rows, scrolled) = (term.rows.clone(), term.scrolled.clone());

        typ(&mut app, "/");
        frame(&mut app, &mut screen, &mut term);
        assert!(term.rows.join("\n").contains("/help"), "palette is open");
        assert_eq!(term.scrolled, scrolled, "opening the palette scrolls");
        app.on_term_event(k(KeyCode::Backspace));
        frame(&mut app, &mut screen, &mut term);
        assert_eq!(term.rows, rows, "closing the palette restores the rows");

        typ(&mut app, "/help");
        frame(&mut app, &mut screen, &mut term);
        app.on_term_event(k(KeyCode::Enter));
        frame(&mut app, &mut screen, &mut term);
        assert!(term.rows.join("\n").contains("esc close"), "modal is open");
        app.on_term_event(k(KeyCode::Esc));
        frame(&mut app, &mut screen, &mut term);
        assert_eq!(term.rows, rows, "closing the modal restores the rows");
        assert_eq!(term.scrolled, scrolled, "opening the modal scrolls");
    }

    /// Rows committed under an open palette, and the rows it covers, reach
    /// the record once and in order, also when the tail is wiped under it.
    #[tokio::test]
    async fn rows_covered_by_the_palette_are_never_lost() {
        let (mut app, mut screen, mut term) = full_chat();
        typ(&mut app, "/");
        frame(&mut app, &mut screen, &mut term);
        for i in 30..33 {
            app.commit(Block::Raw(format!("transcript line {i}")));
            frame(&mut app, &mut screen, &mut term);
        }
        exit_frame(&mut app, &mut screen, &mut term);

        let want: Vec<usize> = (0..33).collect();
        assert_eq!(term.transcript_lines(), want, "{}", term.everything());
    }

    /// Wiping the tail prints the covered rows back, which can scroll the
    /// first of them off a terminal that got shorter. The palette then covers
    /// only what is still on screen, so no row reaches the record twice.
    #[tokio::test]
    async fn rows_scrolled_off_by_a_wipe_are_not_printed_again() {
        let (mut app, mut screen, mut term) = full_chat();
        typ(&mut app, "/");
        frame(&mut app, &mut screen, &mut term);
        term.shrink(7);
        screen.resized(7);

        // Ctrl+O wipes the tail before the resize is painted.
        let mut out = Vec::new();
        screen.erase_tail(&mut out).unwrap();
        term.feed(&String::from_utf8(out).unwrap());
        term.rows.resize(H, String::new());
        screen.resized(H as u16);
        frame(&mut app, &mut screen, &mut term);
        app.on_term_event(k(KeyCode::Backspace));
        frame(&mut app, &mut screen, &mut term);

        let want: Vec<usize> = (0..30).collect();
        assert_eq!(term.transcript_lines(), want, "{}", term.everything());
    }

    /// A terminal resized and back between two paints has moved its rows, so
    /// the next frame repaints the tail even though the height is the same.
    #[tokio::test]
    async fn a_resize_and_back_repaints_the_tail() {
        let (mut app, mut screen, mut term) = full_chat();
        screen.resized(H as u16 + 6);
        screen.resized(H as u16);
        let raw = frame(&mut app, &mut screen, &mut term);
        assert!(raw.contains("Ask Sakana Code"), "{raw}");
    }

    /// Growing brings rows back from scrollback in some terminals, which
    /// pushes the tail down for good: shrinking back only takes the empty
    /// rows below it.
    #[tokio::test]
    async fn a_resize_and_back_that_moves_the_tail_does_not_scroll() {
        let mut app = mk();
        let mut screen = Screen::new();
        screen.start_at(0);
        let mut term = MiniTerm::new();
        app.commit(Block::Raw("transcript line 0".into()));
        frame(&mut app, &mut screen, &mut term);
        let empty = term.rows.iter().rev().take_while(|r| r.is_empty()).count();
        assert!(empty > 0, "the chat leaves room below it");
        term.rows.rotate_right(empty);
        term.row += empty;
        screen.resized((H + empty) as u16);
        screen.resized(H as u16);
        frame(&mut app, &mut screen, &mut term);

        typ(&mut app, "/");
        frame(&mut app, &mut screen, &mut term);
        assert_eq!(term.scrolled, [""; 0], "opening the palette scrolls");
    }

    /// With empty rows below the tail, the palette opens into those and
    /// covers nothing; it covers rows only once they run out.
    #[tokio::test]
    async fn a_short_chat_stays_visible_under_the_palette() {
        for lines in 0..20 {
            let mut app = mk();
            let mut screen = Screen::new();
            screen.start_at(0);
            let mut term = MiniTerm::new();
            for i in 0..lines {
                app.commit(Block::Raw(format!("transcript line {i}")));
            }
            frame(&mut app, &mut screen, &mut term);
            let (rows, scrolled) = (term.rows.clone(), term.scrolled.clone());
            let blank = rows.iter().rev().take_while(|r| r.is_empty()).count();

            typ(&mut app, "/");
            frame(&mut app, &mut screen, &mut term);
            assert!(term.rows.join("\n").contains("/help"), "palette is open");
            assert_eq!(term.scrolled, scrolled, "nothing scrolls at {lines} lines");
            let hidden = rows
                .iter()
                .filter(|r| r.contains("transcript line") && !term.rows.contains(r))
                .count();
            assert!(hidden <= 8usize.saturating_sub(blank), "{hidden} hidden");

            app.on_term_event(k(KeyCode::Backspace));
            frame(&mut app, &mut screen, &mut term);
            assert_eq!(term.rows, rows, "closing restores {lines} lines");
            assert_eq!(term.scrolled, scrolled);
        }
    }

    /// A chat started from a prompt at the bottom has no empty rows below it,
    /// however few rows it has printed.
    #[tokio::test]
    async fn a_short_chat_at_the_bottom_does_not_scroll() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        term.row = H - 1;
        screen.start_at(term.row as u16);
        for i in 0..3 {
            app.commit(Block::Raw(format!("transcript line {i}")));
        }
        frame(&mut app, &mut screen, &mut term);
        let (rows, scrolled) = (term.rows.clone(), term.scrolled.clone());

        typ(&mut app, "/");
        frame(&mut app, &mut screen, &mut term);
        assert_eq!(term.scrolled, scrolled, "opening the palette scrolls");
        app.on_term_event(k(KeyCode::Backspace));
        frame(&mut app, &mut screen, &mut term);
        assert_eq!(term.rows, rows, "closing the palette restores the rows");
    }

    /// The palette says how many commands it holds back, and fits a short
    /// terminal with the selected one in view.
    #[tokio::test]
    async fn a_windowed_palette_counts_the_rest_and_fits_the_screen() {
        for height in [H, 10, 7] {
            let mut app = mk();
            app.set_ext_cmds(skills(13));
            let mut screen = Screen::new();
            let mut term = MiniTerm::new();
            term.shrink(height);
            typ(&mut app, "/skill");
            for _ in 0..14 {
                frame(&mut app, &mut screen, &mut term);
                let visible = term.rows.join("\n");
                assert!(
                    visible.contains("><> /skill"),
                    "at {height} rows: {visible}"
                );
                let listed = term
                    .rows
                    .iter()
                    .filter(|r| r.replace("><>", "").trim_start().starts_with('/'))
                    .count();
                if height > 7 {
                    let more = format!("… {} more", 13 - listed);
                    assert!(visible.contains(&more), "{more} at {height}: {visible}");
                }
                app.on_term_event(k(KeyCode::Down));
            }
        }
    }

    /// A quiet turn draws its calls on one row that stays in place: the tail
    /// keeps its height as calls start and end, and the settled row prints
    /// once.
    #[tokio::test]
    async fn a_quiet_run_stays_in_place_and_prints_once() {
        let mut app = mk();
        app.restore_verbosity(Some("quiet"));
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);
        for i in 0..30 {
            app.commit(Block::Raw(format!("transcript line {i}")));
        }
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        frame(&mut app, &mut screen, &mut term);

        let mut places = std::collections::BTreeSet::new();
        for i in 0..20 {
            app.on_core_event(ev(
                "s",
                EventMsg::ToolCallBegin {
                    call_id: format!("c{i}"),
                    tool: "bash".into(),
                    args: format!(r#"{{"command":"step {i}"}}"#),
                },
            ));
            frame(&mut app, &mut screen, &mut term);
            places.insert((term.row, term.scrolled.len()));
            app.on_core_event(ev(
                "s",
                EventMsg::ToolCallEnd {
                    call_id: format!("c{i}"),
                    output: "exit code 0\nelapsed 1.0s\nnoise".into(),
                    exit_code: Some(0),
                    images: Vec::new(),
                },
            ));
            frame(&mut app, &mut screen, &mut term);
            places.insert((term.row, term.scrolled.len()));
        }
        assert_eq!(places.len(), 1, "the composer moved: {places:?}");

        app.on_core_event(ev("s", EventMsg::TurnComplete));
        frame(&mut app, &mut screen, &mut term);
        // A width change prints the chat again, with the run still one row.
        for width in [W as u16, 50] {
            frame_at(&mut app, &mut screen, &mut term, width);
            let visible = term.rows.join("\n");
            assert_eq!(visible.matches("20 tool calls  Ran 20").count(), 1);
            assert!(!term.everything().contains("noise"));
        }
        let lines = term.transcript_lines();
        assert_eq!(lines[lines.len() - 30..], (0..30).collect::<Vec<_>>());
    }

    /// Exiting mid-turn keeps what the turn streamed: the live text is the
    /// only copy on screen, so it commits before the tail is erased.
    #[tokio::test]
    async fn exit_mid_turn_keeps_the_streamed_reply() {
        let mut app = mk();
        let mut screen = Screen::new();
        let mut term = MiniTerm::new();
        frame(&mut app, &mut screen, &mut term);

        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessageDelta {
                delta: "half an answer".into(),
            },
        ));
        frame(&mut app, &mut screen, &mut term);
        exit_frame(&mut app, &mut screen, &mut term);

        let all = term.everything();
        assert_eq!(all.matches("half an answer").count(), 1, "{all}");
        assert!(all.contains("Interrupted"), "{all}");
        assert!(
            term.rows[term.row..].iter().all(|r| r.is_empty()),
            "the tail is gone: {:?}",
            &term.rows[term.row..]
        );
    }
}
