//! Terminal input: the reader thread, and pastes from terminals without
//! bracketed paste.
//!
//! Such a terminal types a paste as key presses, so every line break in it
//! is an Enter that would submit the prompt. Keys that arrive faster than
//! anyone types are one burst, and a burst that reads as a paste is handed
//! on as a single `Paste` event — the same event a bracketed paste produces.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event as CtEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tokio::sync::mpsc;

/// Control handle for the terminal input reader thread.
///
/// External child processes that take over the terminal (such as `$VISUAL` /
/// `$EDITOR` for `/edit`) need exclusive access to the terminal; [`Self::pause`]
/// parks the reader thread outside `event::poll` / `event::read` until the
/// child process finishes and [`Self::resume`] wakes it.
#[derive(Clone, Default)]
pub(super) struct InputHandle {
    state: Arc<(Mutex<PauseState>, Condvar)>,
}

#[derive(Default)]
struct PauseState {
    want_pause: bool,
    paused: bool,
    alive: bool,
}

struct AliveGuard(Arc<(Mutex<PauseState>, Condvar)>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.alive = false;
        cvar.notify_all();
    }
}

impl InputHandle {
    /// Park the input thread and wait until it is no longer polling the terminal.
    ///
    /// Blocks for at most [`IDLE_POLL`] while the current poll cycle finishes.
    pub(super) fn pause(&self) {
        let (lock, cvar) = &*self.state;
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.want_pause = true;
        while !s.paused && s.alive {
            s = cvar.wait(s).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Wake the parked input thread so it resumes reading terminal events.
    pub(super) fn resume(&self) {
        let (lock, cvar) = &*self.state;
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.want_pause = false;
        cvar.notify_all();
    }
}

/// Terminal input on a dedicated BLOCKING thread, funneled to the async loop
/// through a channel. crossterm's async `EventStream` relies on mio
/// fd-readiness, which some terminals' PTYs (notably Warp) never drive —
/// freezing all input. A blocking `event::read()` on its own thread is the
/// portable path. The thread ends when the receiver drops (the TUI exited).
/// Spawn only after raw mode is enabled by a guard.
pub(super) fn spawn_thread(tx: mpsc::UnboundedSender<CtEvent>) -> InputHandle {
    let state = Arc::new((
        Mutex::new(PauseState {
            want_pause: false,
            paused: false,
            alive: true,
        }),
        Condvar::new(),
    ));
    let thread_state = Arc::clone(&state);
    std::thread::spawn(move || {
        let _alive = AliveGuard(Arc::clone(&thread_state));
        // Blocks on each read; ends when a read errors or the receiver drops.
        let mut pasted_at: Option<Instant> = None;
        loop {
            {
                let (lock, cvar) = &*thread_state;
                let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
                if s.want_pause {
                    s.paused = true;
                    cvar.notify_all();
                    while s.want_pause {
                        s = cvar.wait(s).unwrap_or_else(|e| e.into_inner());
                    }
                    s.paused = false;
                    cvar.notify_all();
                }
            }
            match event::poll(IDLE_POLL) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => break,
            }
            let Ok(ev) = event::read() else {
                break;
            };
            // Keys right behind a paste are the rest of it, arriving late.
            let continues = pasted_at.is_some_and(|at| at.elapsed() < PASTE_TAIL);
            let mut has_enter = false;
            let mut burst = vec![ev];
            while let Some(c) = burst.last().and_then(text_key) {
                has_enter |= c == '\n';
                // Once the burst reads as a paste, a pause in it is the
                // terminal catching up, not the end.
                let pasting =
                    continues || burst.len() >= MIN_KEYS || (has_enter && burst.len() > 1);
                if !event::poll(if pasting { PASTE_GAP } else { GAP }).unwrap_or(false) {
                    break;
                }
                match event::read() {
                    Ok(next) => burst.push(next),
                    Err(_) => break,
                }
            }
            // A bracketed paste arrives whole; only one put together from
            // keys can have a tail still on its way.
            let keys_only = burst.iter().all(|ev| matches!(ev, CtEvent::Key(_)));
            let out = regroup(burst, continues);
            pasted_at = (keys_only && out.iter().any(|ev| matches!(ev, CtEvent::Paste(_))))
                .then(Instant::now);
            for ev in out {
                if tx.send(ev).is_err() {
                    return;
                }
            }
        }
    });
    InputHandle { state }
}

/// Maximum idle wait before re-checking whether the main thread asked to pause
/// the input reader for an external process.
const IDLE_POLL: Duration = Duration::from_millis(20);

/// Longest wait for the next key of a burst. Every text key is held this
/// long, so it has to stay under what typing can feel.
const GAP: Duration = Duration::from_millis(8);

/// Longest pause inside a burst that already reads as a paste.
const PASTE_GAP: Duration = Duration::from_millis(40);

/// How long after a paste more keys still count as its tail. Shorter than
/// anyone can follow a paste with Enter.
const PASTE_TAIL: Duration = Duration::from_millis(150);

/// Keys in a burst without a line break before it counts as a paste. Fast
/// typing and IME commits stay below this and pass through as keys.
const MIN_KEYS: usize = 16;

/// Whether `key` is the terminal's own paste key, Cmd+V on macOS.
pub(super) fn is_terminal_paste_key(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('v')
        && key.modifiers.contains(KeyModifiers::SUPER)
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// The text a key press types, when it is one a paste could have produced.
fn text_key(ev: &CtEvent) -> Option<char> {
    if matches!(ev, CtEvent::Key(key) if is_terminal_paste_key(key)) {
        return None;
    }
    let CtEvent::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        ..
    }) = ev
    else {
        return None;
    };
    match code {
        KeyCode::Char(c) if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
            Some(*c)
        }
        KeyCode::Enter if modifiers.is_empty() => Some('\n'),
        KeyCode::Tab if modifiers.is_empty() => Some('\t'),
        _ => None,
    }
}

/// Turn one burst of events into what the UI should see: a `Paste` when the
/// text keys in it read as a paste, or `continues` one that just ended; the
/// events unchanged otherwise. Only the last event can be a non-text one; it
/// always passes through.
fn regroup(mut burst: Vec<CtEvent>, continues: bool) -> Vec<CtEvent> {
    let last = match burst.last() {
        Some(ev) if text_key(ev).is_none() => burst.pop(),
        _ => None,
    };
    let text: String = burst.iter().filter_map(text_key).collect();
    // One Enter at the end can be typed; any other line break cannot.
    let line = text.strip_suffix('\n').unwrap_or(&text);
    let mut out = if burst.is_empty() {
        burst
    } else if continues || line.contains('\n') {
        vec![CtEvent::Paste(text)]
    } else if burst.len() >= MIN_KEYS {
        // One line: an Enter after it was as likely typed as pasted (keys
        // batch up over a slow connection), so it still submits.
        let enter = burst.split_off(line.chars().count());
        let mut out = vec![CtEvent::Paste(line.to_string())];
        out.extend(enter);
        out
    } else {
        burst
    };
    out.extend(last);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(text: &str) -> Vec<CtEvent> {
        text.chars()
            .map(|c| match c {
                '\n' => key(KeyCode::Enter),
                c => key(KeyCode::Char(c)),
            })
            .collect()
    }

    fn regroup_fresh(burst: Vec<CtEvent>) -> Vec<CtEvent> {
        regroup(burst, false)
    }

    /// A paragraph and the blank line after it: the second Enter is what
    /// shows it was pasted, so neither submits.
    #[test]
    fn a_line_with_two_enters_is_a_paste() {
        assert_eq!(
            regroup_fresh(typed("one\n\n")),
            [CtEvent::Paste("one\n\n".into())]
        );
        assert_eq!(
            regroup_fresh(typed("\n\n")),
            [CtEvent::Paste("\n\n".into())]
        );
    }

    /// A paste that paused mid-way: what follows stays part of it, down to a
    /// lone Enter that would otherwise submit.
    #[test]
    fn keys_behind_a_paste_continue_it() {
        assert_eq!(
            regroup(typed("tail\n"), true),
            [CtEvent::Paste("tail\n".into())]
        );
        assert_eq!(regroup(typed("\n"), true), [CtEvent::Paste("\n".into())]);
        assert_eq!(
            regroup(vec![key(KeyCode::Left)], true),
            [key(KeyCode::Left)]
        );
    }

    #[test]
    fn a_multi_line_burst_is_one_paste() {
        assert_eq!(
            regroup_fresh(typed("one\ntwo\n")),
            [CtEvent::Paste("one\ntwo\n".into())]
        );
        // Short, but a line break mid-burst is never typing.
        assert_eq!(
            regroup_fresh(typed("a\nb")),
            [CtEvent::Paste("a\nb".into())]
        );
    }

    #[test]
    fn a_long_single_line_burst_is_a_paste_and_its_enter_still_submits() {
        let line = "x".repeat(MIN_KEYS);
        assert_eq!(
            regroup_fresh(typed(&format!("{line}\n"))),
            [CtEvent::Paste(line.clone()), key(KeyCode::Enter)]
        );
        assert_eq!(regroup_fresh(typed(&line)), [CtEvent::Paste(line)]);
    }

    #[test]
    fn short_bursts_pass_through_as_keys() {
        assert_eq!(regroup_fresh(typed("y\n")), typed("y\n"));
        assert_eq!(regroup_fresh(typed("日本語")), typed("日本語"));
        assert_eq!(regroup_fresh(typed("\n")), typed("\n"));
    }

    #[test]
    fn the_event_that_ends_a_burst_passes_through_after_it() {
        let mut burst = typed("one\ntwo");
        burst.push(key(KeyCode::Left));
        assert_eq!(
            regroup_fresh(burst),
            [CtEvent::Paste("one\ntwo".into()), key(KeyCode::Left)]
        );
        // Ctrl and Alt chords are commands, not text.
        let ctrl_c = CtEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(text_key(&ctrl_c), None);
        assert_eq!(regroup_fresh(vec![ctrl_c.clone()]), [ctrl_c]);
    }

    /// The paste key asks for the clipboard, so it must reach the app as a
    /// key, also right behind a paste.
    #[test]
    fn of_the_super_chords_only_the_paste_key_is_no_text() {
        let chord = |c| CtEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::SUPER));
        for continues in [false, true] {
            let burst = [typed("one\ntwo"), vec![chord('v')]].concat();
            assert_eq!(
                regroup(burst, continues),
                [CtEvent::Paste("one\ntwo".into()), chord('v')]
            );
            assert_eq!(regroup(vec![chord('v')], continues), [chord('v')]);

            let burst = [typed("one\ntwo"), vec![chord('c')]].concat();
            assert_eq!(
                regroup(burst, continues),
                [CtEvent::Paste("one\ntwoc".into())]
            );
        }
    }
}
