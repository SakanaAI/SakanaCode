//! Named escape sequences for the inline surface, so the renderer reads as
//! prose instead of hex. Tests assert against the RAW sequences on purpose:
//! the wire format is the contract with the terminal, and a renamed constant
//! must not silently change it.
//!
//! A bare ED 2 (`\x1b[2J`) never appears alone: iTerm2 and VTE implement
//! it as "push the screen into scrollback, then blank", which archives
//! stale rows instead of erasing them. Its only sanctioned use is inside
//! [`HARD_CLEAR`], where ED 3 purges the archive in the same write.

/// Begin synchronized update (DEC 2026): the terminal applies everything up
/// to [`SYNC_END`] atomically, so a frame can never tear.
pub(super) const SYNC_BEGIN: &str = "\x1b[?2026h";
pub(super) const SYNC_END: &str = "\x1b[?2026l";

pub(super) const CURSOR_HIDE: &str = "\x1b[?25l";
pub(super) const CURSOR_SHOW: &str = "\x1b[?25h";

/// Erase the cursor's row and every row below it, leaving the cursor at the
/// row's start. The row goes first and ED 0 starts one column in: tmux
/// archives the whole screen when ED 0 arrives at the first cell.
pub(super) const ERASE_BELOW: &str = "\x1b[2K\x1b[1C\x1b[0J\r";

/// Erase the cursor's whole row (EL 2).
pub(super) const ERASE_ROW: &str = "\x1b[2K";

/// Reset all SGR attributes.
pub(super) const RESET: &str = "\x1b[0m";

/// Hard reset of the WHOLE terminal: scroll region + SGR reset, home,
/// erase the visible screen (ED 2), purge scrollback (ED 3), home — the
/// shell's `clear && printf '\e[3J']` as ONE write, because Terminal.app
/// and Warp drop scrollback unreliably when purge and clear arrive as
/// separate writes (Codex ships this exact sequence). The embedded ED 2 is
/// safe ONLY because ED 3 purges whatever it archived, in the same write.
pub(super) const HARD_CLEAR: &str = "\x1b[r\x1b[0m\x1b[H\x1b[2J\x1b[3J\x1b[H";

pub(super) fn up(n: usize) -> String {
    format!("\x1b[{n}A")
}

pub(super) fn down(n: usize) -> String {
    format!("\x1b[{n}B")
}

pub(super) fn right(n: usize) -> String {
    format!("\x1b[{n}C")
}
