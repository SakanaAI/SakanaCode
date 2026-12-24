//! Terminal lifecycle + panic safety. `TerminalGuard` enters raw mode + the
//! alternate screen on construction and restores them on `Drop`, and a panic
//! hook runs the same restore before the default hook prints — so a panic can
//! never leave the terminal wedged in raw/alt-screen.
//!
//! While the alt screen is active, STDERR IS REDIRECTED to the log file
//! ([`crate::logger::path`]): any `eprintln!` from the core or a dependency
//! would otherwise write raw bytes over the TUI — and because ratatui diffs
//! against its own model of the screen, such corruption is never repainted.
//! Restore puts stderr back FIRST, so panic messages reach the user's
//! terminal, not the log file.

use std::io::{self, IsTerminal, Stdout, Write};

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
    EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::{Frame, Terminal};

pub type Tui = Terminal<CrosstermBackend<Stdout>>;

/// RAII guard: raw mode + alt screen on `new`, reversed on `Drop`.
pub struct TerminalGuard {
    pub terminal: Tui,
}

impl TerminalGuard {
    pub fn new() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        // Past this point raw mode is ON. If any later setup step fails we must
        // `restore()` before returning the error — the guard is never built, so
        // `Drop` won't run, and a bare `?` would otherwise leak raw mode + the
        // alt screen into the user's shell.
        match Self::setup() {
            Ok(terminal) => {
                redirect_stderr_to_log();
                Ok(Self { terminal })
            }
            Err(e) => {
                restore();
                Err(e)
            }
        }
    }

    fn setup() -> Result<Tui> {
        let mut stdout = io::stdout();
        // Bracketed paste delivers an OS paste as ONE atomic Paste event
        // instead of a burst of key events the composer would mis-read.
        enter_alt_screen(&mut stdout)?;
        execute!(stdout, EnableBracketedPaste)?;
        Ok(Terminal::new(CrosstermBackend::new(stdout))?)
    }

    /// Draw one frame (see [`draw_synced`]).
    pub fn draw<F: FnOnce(&mut Frame)>(&mut self, render: F) -> Result<()> {
        draw_synced(&mut self.terminal, render)
    }
}

/// Draw one frame wrapped in synchronized-output escapes (`CSI ?2026h/l`):
/// capable terminals buffer the whole update and apply it atomically, so a
/// large diff (resize, first paint) can never tear mid-write. Terminals
/// without support ignore the sequences harmlessly.
fn draw_synced<F: FnOnce(&mut Frame)>(terminal: &mut Tui, render: F) -> Result<()> {
    let mut stdout = io::stdout();
    let _ = execute!(stdout, BeginSynchronizedUpdate);
    let result = terminal.draw(render);
    // Always release the sync region, even when the draw failed — a stuck
    // ?2026h freezes some terminals until timeout.
    let _ = execute!(stdout, EndSynchronizedUpdate);
    result?;
    Ok(())
}

/// The alternate screen, borrowed by a view the session keeps running under
/// (Ctrl+O, Ctrl+T). Raw mode and bracketed paste stay as [`RawGuard`] set
/// them. The keyboard flags do not carry over: a terminal keeps them per
/// screen, so the view reads legacy key codes, which cover every key it
/// handles. Dropping it gives the mouse back to the terminal and returns to
/// the chat on the main screen.
pub struct AltScreen {
    terminal: Tui,
}

impl AltScreen {
    pub fn enter() -> Result<Self> {
        enter_alt_screen(&mut io::stdout())?;
        match Terminal::new(CrosstermBackend::new(io::stdout())) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(e) => {
                leave_alt_screen(&mut io::stdout());
                Err(e.into())
            }
        }
    }

    /// Read the mouse on this screen, or leave it to the terminal.
    ///
    /// Nothing is sent when that is how it is already.
    ///
    /// # Errors
    ///
    /// When the request to read the mouse cannot be written.
    pub fn capture_mouse(&mut self, on: bool) -> Result<()> {
        if on {
            take_mouse(&mut io::stdout())?;
        } else {
            release_mouse(&mut io::stdout());
        }
        Ok(())
    }

    /// Draw one frame (see [`draw_synced`]).
    pub fn draw<F: FnOnce(&mut Frame)>(&mut self, render: F) -> Result<()> {
        draw_synced(&mut self.terminal, render)
    }
}

impl Drop for AltScreen {
    fn drop(&mut self) {
        release_mouse(&mut io::stdout());
        leave_alt_screen(&mut io::stdout());
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// RAII guard for the session: raw mode + bracketed paste, but NO alternate
/// screen — the chat shares the main buffer with the shell so finalized
/// output lands in real scrollback. (`TerminalGuard` above remains for
/// onboarding, the one genuinely full-screen flow.) Stderr is redirected exactly as
/// for the alt screen; a stray `eprintln!` would corrupt real scrollback
/// permanently, which is worse, not better.
pub struct RawGuard;

impl RawGuard {
    pub fn new() -> Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        // Raw is ON: mirror TerminalGuard::new's failure discipline.
        match execute!(io::stdout(), EnableBracketedPaste) {
            Ok(()) => {
                push_keyboard_enhancement();
                redirect_stderr_to_log();
                Ok(Self)
            }
            Err(e) => {
                restore();
                Err(e.into())
            }
        }
    }

    /// Re-enter raw mode after an alt-screen flow's [`TerminalGuard`] dropped
    /// (its `Drop` restores the terminal). The caller repaints via
    /// `render::Screen::reset` — there is no screen to rebuild.
    ///
    /// Unlike `TerminalGuard::resume`, a failure here does NOT restore: the
    /// guard already exists, so its `Drop` covers the error path.
    pub fn resume(&mut self) -> Result<()> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnableBracketedPaste)?;
        push_keyboard_enhancement();
        redirect_stderr_to_log();
        Ok(())
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// Ask for the kitty keyboard protocol, so Shift+Enter and Ctrl+Enter arrive
/// as Enter with a modifier instead of a bare `\r`. Best-effort: terminals
/// without it ignore the sequence, and crossterm refuses it on Windows.
fn push_keyboard_enhancement() {
    use std::sync::atomic::Ordering;
    if KEYBOARD_PUSHED.swap(true, Ordering::SeqCst) {
        return; // already pushed
    }
    let _ = execute!(
        io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
}

/// Whether this process has a keyboard-flags push to pop. `restore` also runs
/// with none (onboarding before the session, a panic hook after a guard
/// drop), and a pop there would take the flags of whatever launched us.
static KEYBOARD_PUSHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the alternate screen (`CSI ? 1049 h`) is currently active.
///
/// `CSI ? 1049 l` (`DECRST 1049`) combines leaving the alternate screen with
/// restoring the saved cursor (`DECRC`). Emitting it while already on the
/// main buffer causes `tmux` and `xterm` to jump the cursor back to wherever
/// the last `EnterAlternateScreen` (e.g. the `sakana resume` picker) saved it.
static ALT_SCREEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn enter_alt_screen(stdout: &mut impl Write) -> io::Result<()> {
    execute!(stdout, EnterAlternateScreen)?;
    ALT_SCREEN.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// The swap claims the leave, so a restore racing this one (the panic hook
/// on another thread) cannot send a second; a failed write hands the flag
/// back for the next restore to retry.
fn leave_alt_screen(stdout: &mut impl Write) {
    use std::sync::atomic::Ordering;
    if ALT_SCREEN.swap(false, Ordering::SeqCst) && execute!(stdout, LeaveAlternateScreen).is_err() {
        ALT_SCREEN.store(true, Ordering::SeqCst);
    }
}

/// Whether the terminal reports the mouse to us. While it does, it neither
/// selects nor scrolls on its own, so no way out may leave it on.
static MOUSE_TAKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ask the terminal to report the mouse, unless it already does.
fn take_mouse(stdout: &mut impl Write) -> io::Result<()> {
    use std::sync::atomic::Ordering;
    if !MOUSE_TAKEN.load(Ordering::SeqCst) {
        // Set first: a write that failed halfway may have turned it on.
        MOUSE_TAKEN.store(true, Ordering::SeqCst);
        execute!(stdout, EnableMouseCapture)?;
    }
    Ok(())
}

/// Give the mouse back to the terminal, if it was taken.
///
/// A release that failed to write is sent again by the next call.
fn release_mouse(stdout: &mut impl Write) {
    use std::sync::atomic::Ordering;
    if MOUSE_TAKEN.swap(false, Ordering::SeqCst) && execute!(stdout, DisableMouseCapture).is_err() {
        MOUSE_TAKEN.store(true, Ordering::SeqCst);
    }
}

/// Reverse the terminal setup. Best-effort: ignore errors during teardown.
/// Stderr comes back FIRST so whatever prompted the restore (a panic message)
/// reaches the user's terminal, not the log file.
pub fn restore() {
    restore_stderr();
    // A tab left pulsing after exit or a panic would never clear.
    super::progress::set(false);
    super::status::rest();
    let mut stdout = io::stdout();
    release_mouse(&mut stdout);
    leave_alt_screen(&mut stdout);
    let _ = execute!(stdout, DisableBracketedPaste);
    // After leaving the alt screen: the flag stack is per screen, and the
    // push happened on the main one.
    if KEYBOARD_PUSHED.swap(false, std::sync::atomic::Ordering::SeqCst) {
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = crossterm::execute!(stdout, crossterm::cursor::Show);
}

/// Write a report sequence (an OSC the terminal acts on, not text) straight
/// to the terminal. Best-effort, and nothing when stdout is not one.
pub fn emit(sequence: &str) {
    let mut stdout = io::stdout().lock();
    if !stdout.is_terminal() {
        return;
    }
    let _ = stdout.write_all(sequence.as_bytes());
    let _ = stdout.flush();
}

/// Restore the terminal BEFORE the default panic hook prints, so the backtrace
/// is readable and the terminal isn't left raw.
fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        prev(info);
    }));
}

/// Saved dup of the real stderr fd while redirection is active; `-1` when not.
#[cfg(unix)]
static SAVED_STDERR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Point fd 2 at the log file (append; `/dev/null` fallback) so a
/// stray `eprintln!` from the core or any dependency can't paint over the alt
/// screen. Idempotent; best-effort.
#[cfg(unix)]
fn redirect_stderr_to_log() {
    use std::os::unix::io::IntoRawFd;
    use std::sync::atomic::Ordering;

    if SAVED_STDERR.load(Ordering::SeqCst) != -1 {
        return; // already redirected
    }
    let saved = unsafe { libc::dup(2) };
    if saved < 0 {
        return;
    }
    let target = log_file()
        .or_else(|| {
            std::fs::OpenOptions::new()
                .append(true)
                .open("/dev/null")
                .ok()
        })
        .map(|f| f.into_raw_fd());
    match target {
        Some(fd) => unsafe {
            libc::dup2(fd, 2);
            libc::close(fd);
        },
        None => {
            unsafe { libc::close(saved) };
            return;
        }
    }
    SAVED_STDERR.store(saved, Ordering::SeqCst);
}

/// Put the real stderr back (no-op when not redirected).
#[cfg(unix)]
fn restore_stderr() {
    use std::sync::atomic::Ordering;
    let saved = SAVED_STDERR.swap(-1, Ordering::SeqCst);
    if saved >= 0 {
        unsafe {
            libc::dup2(saved, 2);
            libc::close(saved);
        }
    }
}

#[cfg(unix)]
fn log_file() -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::logger::path()?)
        .ok()
}

#[cfg(not(unix))]
fn redirect_stderr_to_log() {}
#[cfg(not(unix))]
fn restore_stderr() {}

// Unix only: on a Windows console without VT processing crossterm runs these
// commands through WinAPI and writes nothing to the writer.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A terminal that takes no output right now.
    struct Refusing;

    impl Write for Refusing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Leaving the alternate screen emits `CSI ? 1049 l` (`DECRST 1049`),
    /// which also restores the saved cursor (`DECRC`) in `tmux` and `xterm`.
    /// On the main buffer (`RawGuard`), `leave_alt_screen` must be a no-op;
    /// a leave that failed to write is sent again by the next one.
    ///
    /// One test, because `ALT_SCREEN` is shared by every test thread.
    #[test]
    fn leave_alt_screen_emits_only_when_alt_screen_is_active() {
        ALT_SCREEN.store(false, std::sync::atomic::Ordering::SeqCst);

        let mut main_buf = Vec::new();
        leave_alt_screen(&mut main_buf);
        assert!(main_buf.is_empty());

        let mut entered = Vec::new();
        enter_alt_screen(&mut entered).unwrap();
        assert_eq!(String::from_utf8(entered).unwrap(), "\x1b[?1049h");

        leave_alt_screen(&mut Refusing);

        let mut left = Vec::new();
        leave_alt_screen(&mut left);
        assert_eq!(
            String::from_utf8(left).unwrap(),
            "\x1b[?1049l",
            "retried after the failed write"
        );

        let mut after = Vec::new();
        leave_alt_screen(&mut after);
        assert!(after.is_empty());
    }

    /// The mouse is released once, only when taken, and again if that failed.
    ///
    /// One test, because `MOUSE_TAKEN` is shared by every test thread.
    #[test]
    fn the_mouse_is_released_once_after_it_was_taken() {
        let sent = |act: &dyn Fn(&mut Vec<u8>)| {
            let mut out = Vec::new();
            act(&mut out);
            String::from_utf8(out).unwrap()
        };
        let take = |out: &mut Vec<u8>| take_mouse(out).unwrap();
        let release = |out: &mut Vec<u8>| release_mouse(out);

        assert_eq!(sent(&release), "", "never taken");
        assert!(sent(&take).contains("\x1b[?1002h"));
        assert_eq!(sent(&take), "", "every frame asks for it");
        release_mouse(&mut Refusing);
        assert!(sent(&release).contains("\x1b[?1002l"));
        assert_eq!(sent(&release), "", "already released");
    }
}
