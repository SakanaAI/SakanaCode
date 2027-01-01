//! The differential renderer: previous tail vs next tail, minimal rewrites.
//!
//! Follows pi-tui's model (see also Codex's scroll-region variant): keep the
//! previously painted tail rows, diff, move the cursor to the first changed
//! row, rewrite only what changed. New committed lines are emitted with
//! `\r\n` so the terminal scrolls them into history naturally; anything that
//! has scrolled off is immutable. A suspend is answered by a full repaint of
//! the tail only. A width change cannot be: the terminal re-wraps what it
//! holds in ways that differ per terminal, so the caller clears it and
//! replays the transcript (see [`Screen::needs_reflow`]).

use std::io::Write;

use ratatui::buffer::Buffer;
use ratatui::layout::Position;
use ratatui::text::Line;

use super::ansi::{line_to_ansi, row_to_ansi};
use super::esc;

/// Differential renderer for the live tail.
///
/// Tracks the rows painted last frame and the row the hardware cursor was
/// parked on, so each frame starts by climbing back to the tail's first row.
/// All coordinates are RELATIVE to the tail, which is what makes natural
/// scrolling (committed lines pushing everything up) free. Where the tail
/// sits is only estimated, to tell whether an overlay has empty rows to open
/// into.
pub(in crate::tui) struct Screen {
    /// Painted tail rows as of the last frame, as escape strings.
    prev: Vec<String>,
    /// Row within the tail where the hardware cursor was left.
    cursor_row: usize,
    /// Last composer cursor position, used to skip no-op frames completely.
    last_cursor: Option<Position>,
    width: u16,
    height: u16,
    /// The shortest the terminal has been since the last paint.
    lowest: u16,
    /// The height last seen, painted or not; `u16::MAX` before the first.
    seen: u16,
    /// Rows the terminal grew by since the last paint, every step counted.
    grown: u16,
    /// The lowest screen row the tail's first row can be on; `u16::MAX` when
    /// that is unknown.
    top: u16,
    /// Committed rows known to be on screen right above the tail, the ones
    /// an overlay covers included.
    above: Vec<Line<'static>>,
    /// How many of the last `above` rows the overlay covers.
    covered: usize,
}

impl Screen {
    pub(in crate::tui) fn new() -> Self {
        Self {
            prev: Vec::new(),
            cursor_row: 0,
            last_cursor: None,
            width: 0,
            height: 0,
            lowest: u16::MAX,
            seen: u16::MAX,
            grown: 0,
            top: u16::MAX,
            above: Vec::new(),
            covered: 0,
        }
    }

    /// Note that the cursor is on screen row `row`, before the first draw.
    pub(in crate::tui) fn start_at(&mut self, row: u16) {
        self.top = row;
    }

    /// Forget everything painted. The next draw repaints the whole tail from
    /// the current cursor row — used at startup and after a suspend, when
    /// foreign output (login prompts, shell) moved the cursor. The width
    /// stays: a terminal resized meanwhile (under the picker or an
    /// editor) re-wrapped the scrollback, so the next frame
    /// reflows.
    pub(in crate::tui) fn reset(&mut self) {
        self.prev.clear();
        self.cursor_row = 0;
        self.last_cursor = None;
        self.height = 0;
        self.lowest = u16::MAX;
        self.seen = u16::MAX;
        self.grown = 0;
        self.top = u16::MAX;
        self.above.clear();
        self.covered = 0;
    }

    /// Forget which committed rows sit above the tail, once something else
    /// may have written to the terminal. Rows an overlay covers right now are
    /// kept: they are on no screen, and still have to be printed back.
    pub(in crate::tui) fn forget_above(&mut self) {
        self.above.drain(..self.above.len() - self.covered);
        self.top = u16::MAX;
    }

    /// Note a resize to `th` rows. Paints are held back while a resize or a
    /// full-screen view lasts, so the next one may see only the final size.
    pub(in crate::tui) fn resized(&mut self, th: u16) {
        self.lowest = self.lowest.min(th);
        self.grown = self.grown.saturating_add(th.saturating_sub(self.seen));
        self.seen = th;
    }

    /// Fold the resizes since the last paint into what is known about the
    /// screen, now `th` rows tall. Returns whether there were any, a resize
    /// and back included.
    fn settle_resizes(&mut self, th: u16) -> bool {
        self.resized(th);
        let resized = self.grown > 0 || self.lowest != self.height;
        // A terminal that got shorter may have pushed as many rows into
        // scrollback, out of the cursor's reach, and growing again does not
        // bring them back everywhere.
        let shown = self.above.len() - self.covered;
        let lost = shown.min(self.height.saturating_sub(self.lowest) as usize);
        self.above.drain(..lost);
        // Where growing does bring them back, they push the tail down.
        let last = self.lowest.saturating_sub(1 + self.cursor_row as u16);
        self.top = self.top.min(last).saturating_add(self.grown);
        self.height = th;
        self.lowest = th;
        self.grown = 0;
        resized
    }

    /// Whether `tw` differs from the width of the last paint. The terminal
    /// has then RE-WRAPPED every row it holds, and neither the diff model
    /// nor any cursor climb describes the screen any more: where the cursor
    /// lands after a re-wrap, and which rows the re-wrap pushed into
    /// scrollback, differ per terminal (iTerm2 keeps the cursor on its
    /// logical row; xterm.js shifts it and archives rows). The caller
    /// [`Self::hard_clear`]s and replays the transcript instead.
    pub(super) fn needs_reflow(&self, tw: u16) -> bool {
        self.width != 0 && tw != self.width
    }

    /// Paint one width-stable frame.
    ///
    /// `flush` is committed transcript lines to emit into scrollback (each
    /// exactly once); `tail` is the full live tail painted into a buffer;
    /// `cursor` is the composer's cursor within that buffer; `overlay` is how
    /// many of the tail's rows a palette or modal adds. Those take the empty
    /// rows below the tail, then cover committed rows instead of scrolling
    /// them away, and the covered rows are printed back in place as the
    /// overlay shrinks. Width-CHANGED frames follow a [`Self::hard_clear`]
    /// (see [`Self::needs_reflow`]).
    pub(super) fn draw<W: Write>(
        &mut self,
        w: &mut W,
        size: (u16, u16),
        flush: &[Line<'static>],
        tail: &Buffer,
        cursor: Option<Position>,
        overlay: usize,
    ) -> std::io::Result<()> {
        let (tw, th) = size;
        let (rows, cursor) = clip_rows(tail, th, cursor);

        let resized = self.settle_resizes(th);

        let mut above = self.above.clone();
        let shown = above.len() - self.covered;
        above.extend_from_slice(flush);
        // Where the tail would start with nothing covered, and the empty rows
        // it would leave below without the overlay.
        let start = self.top as usize + above.len() - shown;
        let empty = (th as usize).saturating_sub(start + rows.len().saturating_sub(overlay));
        let covered = overlay.saturating_sub(empty).min(above.len());
        let keep = above.len() - covered;

        let full = !flush.is_empty()
            || covered != self.covered
            || tw != self.width
            || resized
            || rows.len() != self.prev.len();

        if !full && rows == self.prev && cursor == self.last_cursor {
            return Ok(());
        }

        let mut out = String::new();
        out.push_str(esc::SYNC_BEGIN);
        out.push_str(esc::CURSOR_HIDE);
        out.push('\r');
        move_rows(&mut out, self.cursor_row + shown.saturating_sub(keep), 0);

        let cur = if full {
            // Wipe the old tail, emit committed lines (they scroll into the
            // terminal's history), then repaint the whole tail under them.
            out.push_str(esc::ERASE_BELOW);
            for line in &above[shown.min(keep)..keep] {
                out.push_str(&line_to_ansi(line, tw));
                out.push_str("\r\n");
            }
            emit_rows(&mut out, &rows)
        } else {
            let mut at = 0usize; // current row, tail-relative
            for (i, row) in rows.iter().enumerate() {
                if self.prev[i] == *row {
                    continue;
                }
                move_rows(&mut out, at, i);
                out.push('\r');
                out.push_str(esc::ERASE_ROW);
                out.push_str(row);
                at = i;
            }
            at
        };

        let room = (th as usize).saturating_sub(rows.len());
        self.park_and_store(&mut out, cur, rows, cursor, tw);
        w.write_all(out.as_bytes())?;
        w.flush()?;
        self.top = (self.top as usize + keep).saturating_sub(shown).min(room) as u16;
        above.drain(..keep.saturating_sub(room));
        self.above = above;
        self.covered = covered;
        Ok(())
    }

    /// Park the hardware cursor and store the frame state. `cur` is the
    /// tail-relative row the emit left the cursor on.
    ///
    /// With no composer cursor (clipped out of the tail) park on the last
    /// row and KEEP it hidden — the alt-screen surface hides it in exactly
    /// this case, and a visible cursor on the status line reads as a glitch.
    fn park_and_store(
        &mut self,
        out: &mut String,
        cur: usize,
        rows: Vec<String>,
        cursor: Option<Position>,
        tw: u16,
    ) {
        let park = cursor.unwrap_or(Position::new(0, rows.len().saturating_sub(1) as u16));
        move_rows(out, cur, park.y as usize);
        out.push('\r');
        if park.x > 0 {
            out.push_str(&esc::right(park.x as usize));
        }
        if cursor.is_some() {
            out.push_str(esc::CURSOR_SHOW);
        }
        out.push_str(esc::SYNC_END);

        self.cursor_row = park.y as usize;
        self.last_cursor = cursor;
        self.prev = rows;
        self.width = tw;
    }

    /// `/clear` and a width change: hard-wipe the terminal — visible screen
    /// AND scrollback — and forget the painted state. The sequence homes the cursor, so the
    /// next draw repaints from the top row with no climb.
    pub(in crate::tui) fn hard_clear<W: Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        w.write_all(esc::HARD_CLEAR.as_bytes())?;
        w.flush()?;
        self.reset();
        self.top = 0;
        Ok(())
    }

    /// Wipe the painted tail off the screen and print back the rows it
    /// covered, leaving the cursor right below the transcript.
    ///
    /// Used before flows that take the whole screen and come back (the session
    /// selector, login, editor, Ctrl+O) and when the session exits: leaving
    /// the tail behind would stamp the composer, the palette and the
    /// status line into real scrollback, where they would sit forever as a
    /// dead copy of a UI that has since moved on.
    pub(in crate::tui) fn erase_tail<W: Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        if self.prev.is_empty() {
            return Ok(());
        }
        self.settle_resizes(self.seen);
        let mut out = String::new();
        move_rows(&mut out, self.cursor_row, 0);
        out.push('\r');
        out.push_str(esc::ERASE_BELOW);
        for line in &self.above[self.above.len() - self.covered..] {
            out.push_str(&line_to_ansi(line, self.width));
            out.push_str("\r\n");
        }
        w.write_all(out.as_bytes())?;
        w.flush()?;
        // The cursor's row is on screen, so at most the rest are above it:
        // printing the covered rows may have scrolled the first ones off.
        let room = self.height.saturating_sub(1) as usize;
        self.top = (self.top as usize + self.covered).min(room) as u16;
        self.above.drain(..self.above.len().saturating_sub(room));
        self.prev.clear();
        self.cursor_row = 0;
        self.last_cursor = None;
        self.covered = 0;
        Ok(())
    }
}

/// Convert the tail buffer to painted rows, clipped to the screen height.
///
/// A tail taller than the screen keeps its BOTTOM rows (composer and status
/// live there). Never let tail rows scroll into history — that would leave
/// immutable junk copies above. The cursor shifts with the clip and drops
/// out when its row is cut.
fn clip_rows(tail: &Buffer, th: u16, cursor: Option<Position>) -> (Vec<String>, Option<Position>) {
    let mut rows: Vec<String> = (0..tail.area.height)
        .map(|y| row_to_ansi(tail, y, &[]))
        .collect();
    let max_rows = th.max(1) as usize;
    let mut cursor = cursor;
    if rows.len() > max_rows {
        let cut = rows.len() - max_rows;
        rows.drain(..cut);
        cursor = cursor
            .and_then(|p| (p.y as usize >= cut).then(|| Position::new(p.x, p.y - cut as u16)));
    }
    (rows, cursor)
}

/// Print the tail rows, `\r\n`-separated, assuming the cursor sits at the
/// tail's first row with everything below already cleared. Returns the
/// tail-relative row the cursor ends on.
fn emit_rows(out: &mut String, rows: &[String]) -> usize {
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(row);
    }
    rows.len().saturating_sub(1)
}

/// Emit a relative vertical cursor move from tail row `from` to `to`.
fn move_rows(out: &mut String, from: usize, to: usize) {
    if to > from {
        out.push_str(&esc::down(to - from));
    } else if from > to {
        out.push_str(&esc::up(from - to));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    fn tail_buf(rows: &[&str], width: u16) -> Buffer {
        let area = Rect::new(0, 0, width, rows.len() as u16);
        let mut buf = Buffer::empty(area);
        for (y, r) in rows.iter().enumerate() {
            buf.set_string(0, y as u16, r, Style::default());
        }
        buf
    }

    fn draw_str(
        screen: &mut Screen,
        size: (u16, u16),
        flush: &[Line<'static>],
        rows: &[&str],
        cursor: Option<Position>,
    ) -> String {
        let mut out = Vec::new();
        let buf = tail_buf(rows, size.0);
        screen.draw(&mut out, size, flush, &buf, cursor, 0).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// `/clear` hard-wipes the screen AND the scrollback in ONE write
    /// (Terminal.app and Warp drop scrollback unreliably across separate
    /// writes), then the next draw repaints from the homed cursor at the
    /// top — no climb from the stale anchor.
    #[test]
    fn hard_clear_purges_and_repaints_from_the_top() {
        let mut s = Screen::new();
        draw_str(
            &mut s,
            (40, 12),
            &[],
            &["live row", "composer", "status"],
            Some(Position::new(2, 1)),
        );
        let mut out = Vec::new();
        s.hard_clear(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[r\x1b[0m\x1b[H\x1b[2J\x1b[3J\x1b[H",
            "the exact Codex sequence, as one write"
        );
        let next = draw_str(&mut s, (40, 12), &[], &["fresh tail"], None);
        assert!(
            !next.contains("\x1b[1A") && !next.contains("\x1b[3A"),
            "no cursor climb — the painted state was forgotten"
        );
        assert!(next.contains("fresh tail"));
    }

    /// First frame: committed lines flush above, the tail paints below, and
    /// everything is wrapped in one synchronized update.
    #[test]
    fn first_frame_flushes_then_paints_tail() {
        let mut s = Screen::new();
        let flush = vec![Line::raw("banner line")];
        let out = draw_str(&mut s, (40, 12), &flush, &["fish row", "status row"], None);
        assert!(out.starts_with("\x1b[?2026h"), "sync begin");
        assert!(out.ends_with("\x1b[?2026l"), "sync end");
        assert!(out.contains("\x1b[0J"), "old tail wiped before flush");
        let flush_at = out.find("banner line").unwrap();
        let tail_at = out.find("fish row").unwrap();
        assert!(flush_at < tail_at, "committed lines land ABOVE the tail");
        assert!(out.contains("status row"));
    }

    /// An identical frame repaints nothing — no row text, no clears.
    #[test]
    fn unchanged_frame_writes_no_rows() {
        let mut s = Screen::new();
        draw_str(&mut s, (40, 12), &[], &["fish row", "status row"], None);
        let out = draw_str(&mut s, (40, 12), &[], &["fish row", "status row"], None);
        assert!(out.is_empty(), "unchanged frame must write zero bytes so terminal selection is preserved");
    }

    /// A one-row change rewrites exactly that row.
    #[test]
    fn single_row_change_rewrites_only_that_row() {
        let mut s = Screen::new();
        draw_str(&mut s, (40, 12), &[], &["fish row", "status row"], None);
        let out = draw_str(&mut s, (40, 12), &[], &["fish ROW2", "status row"], None);
        assert_eq!(out.matches("\x1b[2K").count(), 1, "one row cleared");
        assert!(out.contains("fish ROW2"));
        assert!(!out.contains("status row"), "unchanged row untouched");
    }

    /// Committed lines are emitted exactly once — the next frame does not
    /// repeat them.
    #[test]
    fn flush_lines_are_emitted_once() {
        let mut s = Screen::new();
        let flush = vec![Line::raw("committed once")];
        draw_str(&mut s, (40, 12), &flush, &["tail"], None);
        let out = draw_str(&mut s, (40, 12), &[], &["tail"], None);
        assert!(!out.contains("committed once"));
    }

    /// A width change forces a full repaint of the tail.
    #[test]
    fn width_change_repaints_everything() {
        let mut s = Screen::new();
        draw_str(&mut s, (40, 12), &[], &["fish row", "status row"], None);
        let out = draw_str(&mut s, (39, 12), &[], &["fish row", "status row"], None);
        assert!(out.contains("\x1b[0J"));
        assert!(out.contains("fish row") && out.contains("status row"));
    }

    /// A tail taller than the screen keeps its bottom rows; the top must
    /// never print (it would scroll immutable junk into the history).
    #[test]
    fn oversized_tail_is_clipped_to_its_bottom() {
        let mut s = Screen::new();
        let rows: Vec<String> = (0..10).map(|i| format!("row {i}")).collect();
        let refs: Vec<&str> = rows.iter().map(|s| s.as_str()).collect();
        let out = draw_str(&mut s, (40, 4), &[], &refs, None);
        assert!(!out.contains("row 0") && !out.contains("row 5"));
        assert!(out.contains("row 9"), "bottom row survives");
    }

    /// Without a composer cursor the hardware cursor stays HIDDEN — the
    /// alt-screen surface hides it in the same case, and a visible cursor
    /// parked on the status line reads as a glitch.
    #[test]
    fn no_cursor_position_keeps_the_cursor_hidden() {
        let mut s = Screen::new();
        let out = draw_str(&mut s, (40, 12), &[], &["live", "status"], None);
        assert!(out.contains("\x1b[?25l"), "hidden during repaint");
        assert!(!out.contains("\x1b[?25h"), "and left hidden");
    }

    /// `erase_tail` climbs back to the tail's first row, clears from there to
    /// the bottom of the screen, and forgets the painted state so the next
    /// draw (or the user's shell on exit) starts cleanly under the transcript.
    #[test]
    fn erase_tail_climbs_to_top_wipes_and_resets() {
        let mut s = Screen::new();
        draw_str(
            &mut s,
            (40, 12),
            &[],
            &["live", "composer", "status"],
            Some(Position::new(2, 1)),
        );
        let mut out = Vec::new();
        s.erase_tail(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out, "\x1b[1A\r\x1b[2K\x1b[1C\x1b[0J\r",
            "up from row 1 to row 0, then that row, then ED past its first cell"
        );

        let next = draw_str(&mut s, (40, 12), &[], &["live", "composer", "status"], None);
        assert!(next.contains("\x1b[0J"), "state forgotten: full repaint");
        assert!(next.contains("composer"), "rows repainted");
    }

    /// Rows a shrinking terminal may have scrolled away are not covered, even
    /// when it is back to full height by the next paint.
    #[test]
    fn a_shrink_between_paints_limits_what_an_overlay_covers() {
        let mut s = Screen::new();
        let flush: Vec<_> = (0..10).map(|i| Line::raw(format!("row {i}"))).collect();
        draw_str(&mut s, (40, 14), &flush, &["composer", "status"], None);
        s.resized(6);
        s.resized(14);
        let tail = tail_buf(&["1", "2", "3", "4", "5", "composer", "status"], 40);
        s.draw(&mut Vec::new(), (40, 14), &[], &tail, None, 5)
            .unwrap();
        assert_eq!(s.covered, 2, "10 rows, 8 of them maybe gone");
    }

    /// After foreign output an overlay covers nothing it cannot be sure of,
    /// and one already open still gives back what it covers.
    #[test]
    fn foreign_output_limits_an_overlay_to_the_rows_it_already_covers() {
        let mut s = Screen::new();
        let flush: Vec<_> = (0..10).map(|i| Line::raw(format!("row {i}"))).collect();
        let open = tail_buf(&["1", "2", "3", "composer"], 40);
        s.draw(&mut Vec::new(), (40, 14), &flush, &open, None, 3)
            .unwrap();
        s.forget_above();
        let closed = draw_str(&mut s, (40, 14), &[], &["composer"], None);
        assert!(closed.contains("row 7") && closed.contains("row 9"));
        assert!(!closed.contains("row 6"), "it is still on screen: {closed}");

        s.forget_above();
        s.draw(&mut Vec::new(), (40, 14), &[], &open, None, 3)
            .unwrap();
        assert_eq!(s.covered, 0);
    }

    /// The cursor parks at the composer position, relative to the tail.
    #[test]
    fn cursor_parks_at_composer() {
        let mut s = Screen::new();
        let out = draw_str(
            &mut s,
            (40, 12),
            &[],
            &["live", "composer", "status"],
            Some(Position::new(4, 1)),
        );
        // Ends parked on row 1 col 4: up from row 2 (last painted), then CUF 4.
        assert!(out.contains("\x1b[1A\r\x1b[4C\x1b[?25h"));
        assert_eq!(s.cursor_row, 1);
    }
}
