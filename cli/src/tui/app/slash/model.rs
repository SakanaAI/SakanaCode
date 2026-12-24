//! `/model` and `/effort` — pick the session's model and reasoning effort.

use sakanacode_core::providers::Account;

use super::super::modal::{Modal, Panel};
use super::super::picker::{self, ModelPicker};
use super::super::Request;
use super::{App, Block};

/// Open the two-step picker (model, then effort).
///
/// Needs an idle session: applying a pick respawns it (the client binds at
/// spawn, like the policy), which would kill the running turn.
pub(super) fn run(app: &mut App, _args: &str) {
    app.open_model_picker();
    if app.account != Account::Custom {
        app.request = Some(Request::DiscoverProviders);
    }
}

/// `/effort`: bare opens the picker on the effort step for the live model;
/// `/effort <level>` applies the level without a picker.
pub(super) fn effort(app: &mut App, args: &str) {
    if args.is_empty() {
        app.modal = Some(Modal::new(Panel::Model(ModelPicker::for_effort(
            app.account,
            &app.model,
            app.effort.as_deref(),
        ))));
        return;
    }
    let level = args.to_ascii_lowercase();
    let offered = app.account.provider().efforts_for(&app.model);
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
        if let Err(e) = crate::prefs::save_for(self.account, &self.model, self.effort.as_deref()) {
            self.commit(Block::Raw(format!(
                "· The pick applies to this run only — saving the default failed: {e:#}"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::picker::ProviderModels;
    use crate::tui::app::test_support::{k, mk};
    use crossterm::event::KeyCode;

    #[tokio::test]
    async fn login_focuses_the_connected_provider_until_effort_is_applied() {
        let mut app = mk();
        let current = app.account;
        let other = Account::bundled().nth(1).unwrap();
        let model = "workspace-model".to_owned();
        app.run_slash("login", "");
        assert_eq!(app.take_request(), Some(Request::Login));
        assert!(app.modal.is_none());
        app.show_provider_models(other, ProviderModels::Ready(vec![model.clone()]), true);

        app.on_term_event(k(KeyCode::Enter)); // model
        assert!(app.take_request().is_none());
        assert_eq!(app.account, current);

        app.on_term_event(k(KeyCode::Enter)); // effort
        let effort = other.provider().efforts_for(&model).first().cloned();
        assert_eq!(
            app.take_request(),
            Some(Request::SwitchProvider(other, model, effort))
        );
    }

    #[tokio::test]
    async fn late_discovery_after_cancelling_login_picker_does_not_reopen_it() {
        let mut app = mk();
        let other = Account::bundled().nth(1).unwrap();
        app.show_provider_models(other, ProviderModels::Loading, true);
        assert!(app.modal.is_some());
        app.on_term_event(k(KeyCode::Esc));
        app.show_provider_models(other, ProviderModels::Ready(vec!["late".into()]), false);
        assert!(app.modal.is_none());
        assert!(app.take_request().is_none());
        assert_eq!(app.account, Account::default_bundled());
    }
}
