//! Permission-mode cycling and its status-line presentation.

use super::super::theme;
use super::{App, Block, Request};
use crate::cli::PermissionMode;

impl App {
    /// Shift+Tab: step between read-only and workspace-write. Full-access is
    /// intentionally OUT of the cycle — the unconfined mode must never be one
    /// keypress away (it is reachable only via `--yolo` / `--permission-mode`).
    pub(super) fn cycle_mode(&mut self) {
        let next = match self.mode {
            PermissionMode::WorkspaceWrite => PermissionMode::ReadOnly,
            PermissionMode::ReadOnly => PermissionMode::WorkspaceWrite,
            // Stepping from full-access lands in the safe pair.
            PermissionMode::FullAccess => PermissionMode::WorkspaceWrite,
        };
        self.set_mode(next);
    }

    /// Apply a mode change. The policy binds at session spawn, so this asks
    /// `tui::run` to respawn the session (resuming the same id — the transcript
    /// carries the context). Refused mid-turn: the respawn would kill the turn.
    fn set_mode(&mut self, mode: PermissionMode) {
        // A pending continuation counts as a turn in flight: the respawn
        // would abandon the session that owns it (leaving the new TUI waiting
        // on a turn that belongs to the old one).
        if self.is_busy() {
            self.commit(Block::Raw(format!(
                "{} Stop the response (esc) before changing the permission mode",
                theme::glyph::DOT
            )));
            return;
        }
        if mode == self.mode {
            return;
        }
        self.mode = mode;
        // The rows on screen passed the other mode's policy.
        self.refresh_mentions();
        self.request = Some(Request::Restart);
        self.commit(Block::Raw(format!(
            "{} Permission mode → {}",
            theme::glyph::DOT,
            mode_status(mode).0
        )));
    }
}

/// The status-line label and color for a mode — color-coded by how much
/// access it grants, so the active sandbox is never invisible.
pub(super) fn mode_status(mode: PermissionMode) -> (&'static str, ratatui::style::Color) {
    match mode {
        PermissionMode::ReadOnly => ("read-only", theme::warn()),
        PermissionMode::WorkspaceWrite => ("workspace-write", theme::muted()),
        PermissionMode::FullAccess => ("full-access", theme::error()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crossterm::event::{Event as CtEvent, KeyCode, KeyEvent, KeyModifiers};
    use sakanacode_core::protocol::EventMsg;

    // ── permission-mode cycling ──

    fn key(code: KeyCode, mods: KeyModifiers) -> CtEvent {
        CtEvent::Key(KeyEvent::new(code, mods))
    }

    /// Shift+Tab cycles read-only <-> workspace-write and asks for a respawn.
    #[tokio::test]
    async fn shift_tab_cycles_between_confined_modes() {
        let mut app = mk();
        assert_eq!(app.mode(), PermissionMode::WorkspaceWrite);
        app.on_term_event(key(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(app.mode(), PermissionMode::ReadOnly);
        assert_eq!(
            app.take_request(),
            Some(Request::Restart),
            "a mode change requests a respawn"
        );
        app.on_term_event(key(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(app.mode(), PermissionMode::WorkspaceWrite);
    }

    /// Full-access is NOT in the cycle; stepping from it lands in the safe pair.
    #[tokio::test]
    async fn cycle_never_reaches_full_access_and_exits_it_safely() {
        let mut app = mk();
        // Drive several cycles: full-access must never appear.
        for _ in 0..6 {
            app.on_term_event(key(KeyCode::BackTab, KeyModifiers::NONE));
            assert_ne!(app.mode(), PermissionMode::FullAccess);
        }
        // Starting IN full-access, one cycle steps to the safe pair.
        app.mode = PermissionMode::FullAccess;
        app.on_term_event(key(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(app.mode(), PermissionMode::WorkspaceWrite);
    }

    /// A mode change is refused mid-turn (the respawn would kill the turn).
    #[tokio::test]
    async fn mode_change_refused_while_running() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_term_event(key(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(
            app.mode(),
            PermissionMode::WorkspaceWrite,
            "unchanged mid-turn"
        );
        assert_eq!(app.take_request(), None, "no respawn mid-turn");
        assert!(app.transcript.blocks().iter().any(
            |b| matches!(b, Block::Raw(t) if t.contains("before changing the permission mode"))
        ));
    }

    /// Every mode has a distinct, color-coded status label.
    #[test]
    fn mode_status_labels_distinct() {
        let (ro, ro_c) = mode_status(PermissionMode::ReadOnly);
        let (ww, ww_c) = mode_status(PermissionMode::WorkspaceWrite);
        let (fa, fa_c) = mode_status(PermissionMode::FullAccess);
        assert!(ro.contains("read-only") && ww.contains("workspace") && fa.contains("full"));
        assert_ne!(ro_c, ww_c);
        assert_ne!(fa_c, ww_c);
    }
}
