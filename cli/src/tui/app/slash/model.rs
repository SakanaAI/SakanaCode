//! `/model` and `/effort` — pick the session's model and reasoning effort.

use sakanacode_core::model_catalog;

use super::super::modal::{Modal, Panel};
use super::super::picker::{self, ModelPicker};
use super::super::Request;
use super::{App, Block};

/// Open the two-step picker (model, then effort).
///
/// Needs an idle session: applying a pick respawns it (the client binds at
/// spawn, like the policy), which would kill the running turn.
pub(super) fn run(app: &mut App, _args: &str) {
    app.modal = Some(Modal::new(Panel::Model(ModelPicker::new(
        &app.model,
        app.effort.as_deref(),
        app.known_models.as_deref(),
    ))));
}

/// `/effort`: bare opens the picker on the effort step for the live model;
/// `/effort <level>` applies the level without a picker.
pub(super) fn effort(app: &mut App, args: &str) {
    if args.is_empty() {
        app.modal = Some(Modal::new(Panel::Model(ModelPicker::for_effort(
            &app.model,
            app.effort.as_deref(),
        ))));
        return;
    }
    let level = args.to_ascii_lowercase();
    let offered = model_catalog::reasoning_efforts(&app.model);
    if !offered.contains(&level) {
        app.note(format!(
            "· {} doesn't take reasoning effort {level} — try {}",
            app.model,
            offered.join(", "),
        ));
        return;
    }
    let effort = Some(level);
    // An unchanged pick applies silently, which would read as a dropped command.
    if effort == app.effort {
        app.note(format!(
            "· Reasoning effort is already {}",
            picker::effort_label(effort.as_deref()),
        ));
        return;
    }
    app.apply_model_pick(app.model.clone(), effort);
}

impl App {
    /// Run the session on `model` and `effort`. The client binds at session
    /// spawn, so this asks for a respawn — the same dance as a mode change.
    pub(in crate::tui::app) fn switch_model(&mut self, model: String, effort: Option<String>) {
        if model != self.model {
            if let Some(context) = &mut self.context {
                context.forget_model();
            }
        }
        self.model = model;
        self.effort = effort;
        self.model_due = None;
        self.request = Some(Request::Restart);
        self.commit(Block::Raw(format!(
            "· Model → {} · effort {}",
            self.model,
            picker::effort_label(self.effort.as_deref()),
        )));
    }

    /// Apply a `/model` or `/effort` pick and save it.
    pub(in crate::tui::app) fn apply_model_pick(&mut self, model: String, effort: Option<String>) {
        if model == self.model && effort == self.effort {
            return;
        }
        self.switch_model(model, effort);
        // Also the default for future runs; a save failure degrades to
        // this-run-only.
        if let Err(e) = crate::prefs::save(&self.model, self.effort.as_deref()) {
            self.commit(Block::Raw(format!(
                "· The pick applies to this run only — saving the default failed: {e:#}"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::op::Operation;
    use super::super::super::test_support::*;

    /// Another model keeps the token count and drops the numbers that
    /// described the old one; `/compact` still knows there is enough to fold.
    #[tokio::test]
    async fn another_model_drops_the_old_ones_window_and_threshold() {
        let mut app = mk();
        app.cwd_label = "ws".to_string();
        app.on_core_event(token_usage(42_000, 200_000, 170_000));
        app.switch_model("fugu-ultra".to_string(), None);
        assert_eq!(
            status_row(&mut app, 200),
            " fugu-ultra · 42k context · ws · workspace-write  shift+tab change mode"
        );

        app.run_slash("status", "");
        assert!(painted(&mut app, 80).contains(&"    Context     42k tokens".to_string()));

        app.run_slash("compact", "");
        assert!(matches!(app.op, Operation::Compact(_)));
    }

    /// Another effort on the same model keeps the window and the threshold.
    #[tokio::test]
    async fn another_effort_keeps_the_whole_context_usage() {
        let mut app = mk();
        app.cwd_label = "ws".to_string();
        app.on_core_event(token_usage(42_000, 200_000, 170_000));
        app.switch_model("fugu".to_string(), Some("xhigh".to_string()));
        assert_eq!(
            status_row(&mut app, 200),
            " fugu · xhigh · 42k / 200k (21%) · ws · workspace-write  shift+tab change mode"
        );
    }
}
