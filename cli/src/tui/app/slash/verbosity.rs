//! `/verbosity` — pick how much of the tool calls the chat shows.

use super::super::super::verbosity::Verbosity;
use super::super::modal::{Modal, Panel};
use super::super::picker::VerbosityPicker;
use super::{App, Block};

/// Bare opens the picker; `/verbosity <level>` applies the level without one.
///
/// Fine mid-turn: only what the chat prints from here on changes.
pub(super) fn run(app: &mut App, args: &str) {
    if args.is_empty() {
        let picker = VerbosityPicker::new(app.transcript.verbosity());
        app.modal = Some(Modal::new(Panel::Verbosity(picker)));
        return;
    }
    let Some(level) = Verbosity::parse(args) else {
        let names = Verbosity::ALL.map(|level| level.name());
        app.note(format!(
            "· No verbosity level {args} — try {}",
            names.join(", ")
        ));
        return;
    };
    // An unchanged pick applies silently, which would read as a dropped command.
    if level == *app.transcript.verbosity() {
        app.note(format!("· Verbosity is already {}", level.name()));
        return;
    }
    app.apply_verbosity(level);
}

impl App {
    /// Start on the `saved` level; one this version does not know is normal.
    pub(in crate::tui) fn restore_verbosity(&mut self, saved: Option<&str>) {
        let level = saved.and_then(Verbosity::parse).unwrap_or_default();
        self.transcript.set_verbosity(level);
    }

    /// Apply a `/verbosity` pick and save it.
    pub(in crate::tui::app) fn apply_verbosity(&mut self, level: Verbosity) {
        if level == *self.transcript.verbosity() {
            return;
        }
        let name = level.name();
        self.transcript.set_verbosity(level);
        self.commit(Block::Raw(format!("· Verbosity → {name}")));
        // Also the default for future runs; a save failure degrades to
        // this-run-only.
        if let Err(e) = crate::prefs::save_verbosity(name) {
            self.commit(Block::Raw(format!(
                "· The pick applies to this run only — saving the default failed: {e:#}"
            )));
        }
    }
}
