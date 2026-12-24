//! The `/model` picker groups models by account. Arrows move between choices,
//! skipping group headings. Applying the effort keeps the current chat.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use sakanacode_core::model_catalog;
use sakanacode_core::providers::Account;

use super::super::{theme, ui};

/// Fallback models when discovery hasn't answered. Mirrors the GUI's fallback
/// list (`src/lib/state.ts`).
const FALLBACK_MODELS: &[&str] = &["fugu", "fugu-ultra"];

/// Which list the arrows currently drive.
enum Step {
    Model,
    Effort,
}

/// The picker can request authentication or discovery without applying a pick.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pick {
    Login(Account),
    Retry(Account),
    Apply(Account, String, Option<String>),
}

/// The current contents of one account's section.
#[derive(Clone, Debug)]
pub(crate) enum ProviderModels {
    Loading,
    SignedOut,
    Ready(Vec<String>),
    Failed(String),
}

impl ProviderModels {
    fn choices(&self) -> usize {
        match self {
            Self::Ready(models) => models.len(),
            Self::SignedOut => 0,
            _ => 1,
        }
    }
}

struct Group {
    account: Account,
    models: ProviderModels,
}

/// One-line explanation shown beside each effort row.
fn effort_desc(effort: &str) -> &'static str {
    match effort {
        "high" => "thorough reasoning",
        "xhigh" => "deeper reasoning",
        _ => "",
    }
}

/// The label an effort renders as (`None` is a model that offers no efforts).
pub(super) fn effort_label(effort: Option<&str>) -> &str {
    effort.unwrap_or("none")
}

/// The models `/model` lists: preferred ones first, then representative ones
/// and the session's own, each in endpoint order.
fn listed_models(
    known: &[String],
    current: &str,
    preferred: impl Fn(&str) -> bool,
    representative: impl Fn(&str) -> bool,
) -> Vec<String> {
    let (mut models, rest): (Vec<String>, Vec<String>) = known
        .iter()
        .filter(|m| preferred(m) || representative(m) || *m == current)
        .cloned()
        .partition(|m| preferred(m));
    models.extend(rest);
    models
}

impl Group {
    fn ready(account: Account, known: &[String], current: Option<&str>) -> Self {
        let metadata = |model: &str| model_catalog::lookup_for(account, model);
        let listed = listed_models(
            known,
            current.unwrap_or_default(),
            |id| metadata(id).and_then(|m| m.is_preferred).unwrap_or(false),
            |id| {
                metadata(id)
                    .and_then(|m| m.is_representative)
                    .unwrap_or(true)
            },
        );
        let models = if known.is_empty() {
            ProviderModels::Failed("No models available".into())
        } else if listed.is_empty() {
            ProviderModels::Ready(known.to_vec())
        } else {
            ProviderModels::Ready(listed)
        };
        Self { account, models }
    }

    fn position(&self, id: &str) -> usize {
        match &self.models {
            ProviderModels::Ready(models) => models.iter().position(|m| m == id).unwrap_or(0),
            _ => 0,
        }
    }
}

/// Indices refer to selectable rows within a group. Inserting another group's
/// discovery results therefore cannot change the account under the cursor.
pub(in crate::tui) struct ModelPicker {
    step: Step,
    current: Account,
    current_model: String,
    current_effort: Option<String>,
    groups: Vec<Group>,
    group_idx: usize,
    model_idx: usize,
    efforts: Vec<String>,
    effort_idx: usize,
}

impl ModelPicker {
    /// Open on the live account and progressively populate the other groups.
    pub(in crate::tui) fn grouped(
        account: Account,
        current_model: &str,
        current_effort: Option<&str>,
        known_models: Option<&[String]>,
    ) -> Self {
        let mut picker = Self::single(account, current_model, current_effort, known_models);
        for (index, other) in Account::all().enumerate() {
            if other == account {
                picker.group_idx = index;
            } else {
                picker.groups.insert(
                    index,
                    Group {
                        account: other,
                        models: ProviderModels::Loading,
                    },
                );
            }
        }
        picker
    }

    /// Open a standalone picker for the default account in modal tests.
    #[cfg(test)]
    pub(super) fn new(
        current_model: &str,
        current_effort: Option<&str>,
        known_models: Option<&[String]>,
    ) -> Self {
        Self::single(
            Account::default_account(),
            current_model,
            current_effort,
            known_models,
        )
    }

    fn single(
        account: Account,
        current_model: &str,
        current_effort: Option<&str>,
        known_models: Option<&[String]>,
    ) -> Self {
        let group = match known_models {
            Some(known) if !known.is_empty() => Group::ready(account, known, Some(current_model)),
            _ => {
                let mut fallback = if account.is_console() {
                    FALLBACK_MODELS.iter().map(|m| (*m).to_owned()).collect()
                } else {
                    model_catalog::model_ids_for(account)
                };
                if !fallback.iter().any(|m| m == current_model) {
                    fallback.insert(0, current_model.to_owned());
                }
                Group {
                    account,
                    models: ProviderModels::Ready(fallback),
                }
            }
        };
        Self {
            step: Step::Model,
            current: account,
            current_model: current_model.to_owned(),
            current_effort: current_effort.map(str::to_owned),
            model_idx: group.position(current_model),
            groups: vec![group],
            group_idx: 0,
            efforts: Vec::new(),
            effort_idx: 0,
        }
    }

    /// Open directly on the requested model's efforts for `/model ID` or `/effort`.
    pub(super) fn for_effort(
        current: Account,
        account: Account,
        model: &str,
        effort: Option<&str>,
    ) -> Self {
        let mut picker = Self::single(account, model, effort, None);
        picker.current = current;
        picker.choose_model(account, model);
        picker
    }

    /// Update a single group without moving the user's selection.
    pub(in crate::tui) fn set_models(&mut self, account: Account, state: ProviderModels) {
        let Some(index) = self.groups.iter().position(|g| g.account == account) else {
            return;
        };
        let selected = index == self.group_idx;
        // The choice is fixed once the user enters the effort step.
        if selected && !matches!(self.step, Step::Model) {
            return;
        }
        let active = (account == self.current).then_some(self.current_model.as_str());
        let updated = match state {
            ProviderModels::Ready(models) => Group::ready(account, &models, active),
            models => Group { account, models },
        };
        if selected {
            let prior = match &self.groups[index].models {
                ProviderModels::Ready(models) => Some(models[self.model_idx].as_str()),
                _ => active,
            };
            self.model_idx = prior.map_or(0, |id| updated.position(id));
        }
        self.groups[index] = updated;
    }

    /// Return to the given account's model list after sign-in.
    pub(in crate::tui) fn focus(&mut self, account: Account) {
        if let Some(index) = self.groups.iter().position(|g| g.account == account) {
            self.step = Step::Model;
            self.group_idx = index;
            self.model_idx = if account == self.current {
                self.group().position(&self.current_model)
            } else {
                0
            };
        }
    }

    fn group(&self) -> &Group {
        &self.groups[self.group_idx]
    }

    fn model(&self) -> &str {
        let ProviderModels::Ready(models) = &self.group().models else {
            unreachable!("the effort step requires a model")
        };
        &models[self.model_idx]
    }

    fn choose_model(&mut self, account: Account, model: &str) {
        let selected = if account == self.current {
            self.current_effort.clone()
        } else {
            crate::prefs::load_for(account).reasoning_effort
        };
        self.efforts = account.provider().efforts_for(model).into_owned();
        self.effort_idx = self
            .efforts
            .iter()
            .position(|e| Some(e) == selected.as_ref())
            .unwrap_or(0);
        self.step = Step::Effort;
    }

    /// Move the current list's selection by `delta`, skipping group headings.
    pub(super) fn move_sel(&mut self, delta: isize) {
        let wrap =
            |index: usize, len: usize| (index as isize + delta).rem_euclid(len as isize) as usize;
        match &mut self.step {
            Step::Model => {
                // Every signed-out provider shares a single trailing navigation row.
                let more = self
                    .groups
                    .iter()
                    .position(|g| matches!(g.models, ProviderModels::SignedOut));
                let total = self
                    .groups
                    .iter()
                    .map(|g| g.models.choices())
                    .sum::<usize>()
                    + usize::from(more.is_some());
                let mut target = wrap(self.choice_index(), total);
                for (index, group) in self.groups.iter().enumerate() {
                    if target < group.models.choices() {
                        self.group_idx = index;
                        self.model_idx = target;
                        return;
                    }
                    target -= group.models.choices();
                }
                if let Some(index) = more {
                    self.group_idx = index;
                    self.model_idx = 0;
                }
            }
            Step::Effort => self.effort_idx = wrap(self.effort_idx, self.efforts.len()),
        }
    }

    /// Advance one step or return the action requested by the selected row.
    pub(super) fn advance(&mut self) -> Option<Pick> {
        let account = self.group().account;
        match self.step {
            Step::Model => match &self.group().models {
                ProviderModels::Loading => None,
                ProviderModels::SignedOut => Some(Pick::Login(account)),
                ProviderModels::Failed(_) => Some(Pick::Retry(account)),
                ProviderModels::Ready(models) => {
                    let model = models[self.model_idx].clone();
                    if account.provider().efforts_for(&model).is_empty() {
                        return Some(Pick::Apply(account, model, None));
                    }
                    self.choose_model(account, &model);
                    None
                }
            },
            Step::Effort => Some(Pick::Apply(
                account,
                self.model().to_owned(),
                Some(self.efforts[self.effort_idx].clone()),
            )),
        }
    }

    /// Keep the provider visible when its heading has scrolled offscreen.
    pub(super) fn title_at(&self, top: usize) -> String {
        let name = self.group().account.provider().display_name();
        match self.step {
            Step::Model if matches!(self.group().models, ProviderModels::SignedOut) => {
                "Model".to_owned()
            }
            Step::Model if self.groups.len() > 1 && top > self.selected() - self.model_idx - 1 => {
                format!("Model · {name}")
            }
            Step::Model => "Model".to_owned(),
            Step::Effort if self.group().account != self.current => {
                format!("Reasoning effort for {} · {name}", self.model())
            }
            Step::Effort => format!("Reasoning effort for {}", self.model()),
        }
    }

    /// What Enter does on this step, for the key hints.
    pub(super) fn enter_verb(&self) -> &'static str {
        match self.step {
            Step::Model => match self.group().models {
                ProviderModels::SignedOut => "open",
                ProviderModels::Failed(_) => "retry",
                ProviderModels::Loading => "wait",
                ProviderModels::Ready(_) => {
                    if self
                        .group()
                        .account
                        .provider()
                        .efforts_for(self.model())
                        .is_empty()
                    {
                        "apply"
                    } else {
                        "next"
                    }
                }
            },
            Step::Effort => "apply",
        }
    }

    fn preceding_groups(&self) -> &[Group] {
        if matches!(self.group().models, ProviderModels::SignedOut) {
            &self.groups
        } else {
            &self.groups[..self.group_idx]
        }
    }

    fn choice_index(&self) -> usize {
        self.preceding_groups()
            .iter()
            .map(|g| g.models.choices())
            .sum::<usize>()
            + self.model_idx
    }

    /// The current row's index in the rendered list, including headings.
    pub(super) fn selected(&self) -> usize {
        match self.step {
            Step::Model if self.groups.len() > 1 => {
                let headings = self
                    .preceding_groups()
                    .iter()
                    .filter(|g| g.models.choices() > 0)
                    .count();
                self.choice_index() + headings + usize::from(self.group().models.choices() > 0)
            }
            Step::Model => self.choice_index(),
            Step::Effort => self.effort_idx,
        }
    }

    /// Render the current step, keeping group labels out of the navigation.
    pub(super) fn rows(&self) -> Vec<Line<'static>> {
        match self.step {
            Step::Model => {
                let mut lines = Vec::new();
                let mut more = false;
                for (idx, group) in self.groups.iter().enumerate() {
                    let provider = group.account.provider().display_name();
                    if self.groups.len() > 1 && group.models.choices() > 0 {
                        let id = group.account.id();
                        let heading = if id == provider {
                            provider.to_owned()
                        } else {
                            format!("{provider} · {id}/")
                        };
                        lines.push(ui::caption(heading));
                    }
                    let on = self.group_idx == idx;
                    match &group.models {
                        ProviderModels::Ready(models) => {
                            for (i, model) in models.iter().enumerate() {
                                let mut line = choice(model.clone(), on && self.model_idx == i);
                                if group.account == self.current && *model == self.current_model {
                                    line.spans.push(Span::styled(
                                        "  current",
                                        Style::default().fg(theme::success()),
                                    ));
                                }
                                lines.push(line);
                            }
                        }
                        ProviderModels::SignedOut => more = true,
                        ProviderModels::Loading => lines.push(choice("Loading models…".into(), on)),
                        ProviderModels::Failed(reason) => {
                            lines.push(choice(format!("Retry · {reason}"), on))
                        }
                    }
                }
                if more {
                    lines.push(choice(
                        "More providers…".into(),
                        matches!(self.group().models, ProviderModels::SignedOut),
                    ));
                }
                lines
            }
            Step::Effort => {
                let width = self
                    .efforts
                    .iter()
                    .map(String::len)
                    .max()
                    .unwrap_or_default();
                self.efforts
                    .iter()
                    .enumerate()
                    .map(|(i, effort)| {
                        let on = i == self.effort_idx;
                        let mut line = choice(format!("{effort:<width$}"), on);
                        line.spans.push(Span::styled(
                            format!("   {}", effort_desc(effort)),
                            ui::desc_style(on),
                        ));
                        line
                    })
                    .collect()
            }
        }
    }
}

fn choice(label: String, selected: bool) -> Line<'static> {
    Line::from(vec![
        ui::marker(selected),
        Span::styled(label, ui::name_style(selected)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn accounts() -> (Account, Account) {
        let mut accounts = Account::all();
        (accounts.next().unwrap(), accounts.next().unwrap())
    }

    #[test]
    fn shared_model_names_switch_providers_on_effort_selection() {
        let (first, second) = accounts();
        let shared = vec![String::from("test-shared")];
        let mut picker = ModelPicker::grouped(first, &shared[0], None, Some(&shared));
        picker.set_models(second, ProviderModels::Ready(shared.clone()));
        let lines = flat(&picker.rows());
        assert!(lines[0].contains(first.provider().display_name()));
        assert!(lines[2].contains(second.provider().display_name()));
        assert!(lines[1].contains("current"));
        assert!(!lines[3].contains("current"));
        assert_eq!(picker.selected(), 1);
        picker.move_sel(1);
        assert_eq!(picker.selected(), 3, "skips the second header");
        assert!(picker
            .title_at(3)
            .contains(second.provider().display_name()));
        assert_eq!(picker.advance(), None);
        let offered = second.provider().efforts_for(&shared[0]);
        assert_eq!(picker.rows().len(), offered.len().max(1));
        assert_eq!(picker.enter_verb(), "apply");
        assert!(picker
            .title_at(0)
            .contains(second.provider().display_name()));
        assert!(matches!(
            picker.advance(),
            Some(Pick::Apply(account, model, effort)) if account == second && model == shared[0]
                && effort.as_ref().map_or(offered.is_empty(), |e| offered.contains(e))
        ));
    }

    #[test]
    fn switching_back_to_the_first_provider_also_applies_immediately() {
        let (first, second) = accounts();
        let mut picker = ModelPicker::grouped(second, "live", None, Some(&["live".into()]));
        picker.set_models(first, ProviderModels::Ready(vec!["other".into()]));
        picker.move_sel(-1);
        assert_eq!(picker.advance(), None);
        assert!(
            matches!(picker.advance(), Some(Pick::Apply(account, model, _))
            if account == first && model == "other")
        );
    }

    #[test]
    fn signed_out_groups_share_one_trailing_row_even_before_the_current_group() {
        let (first, second) = accounts();
        let mut picker = ModelPicker::grouped(second, "live", None, Some(&["live".into()]));
        picker.set_models(first, ProviderModels::SignedOut);
        picker.groups.push(Group {
            account: first,
            models: ProviderModels::SignedOut,
        });
        let lines = flat(&picker.rows());
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains(second.id()));
        assert!(lines[1].contains("current"));
        assert!(lines[2].contains("More providers"));
        assert_eq!(picker.selected(), 1);
        picker.move_sel(-1);
        assert_eq!(picker.selected(), 2);
        assert_eq!(picker.title_at(2), "Model");
        assert_eq!(picker.advance(), Some(Pick::Login(first)));
        picker.move_sel(1);
        assert_eq!(picker.selected(), 1);
    }

    #[test]
    fn sign_in_and_retry_do_not_apply_a_model_or_shift_focus_when_lists_arrive() {
        let (first, second) = accounts();
        let mut picker = ModelPicker::grouped(first, "live", None, Some(&["live".into()]));
        picker.move_sel(1);
        assert_eq!(picker.advance(), None);
        picker.set_models(second, ProviderModels::SignedOut);
        assert_eq!(picker.advance(), Some(Pick::Login(second)));
        picker.set_models(second, ProviderModels::Ready(Vec::new()));
        assert_eq!(picker.advance(), Some(Pick::Retry(second)));
        picker.set_models(second, ProviderModels::Failed("unavailable".into()));
        assert!(flat(&picker.rows())[picker.selected()].contains("unavailable"));
        assert_eq!(picker.advance(), Some(Pick::Retry(second)));
        picker.set_models(second, ProviderModels::Ready(vec!["a".into(), "b".into()]));
        picker.move_sel(1);
        picker.set_models(
            first,
            ProviderModels::Ready(vec!["a".into(), "live".into()]),
        );
        assert_eq!(picker.selected(), 5);
        assert_eq!(picker.model(), "b");
        picker.set_models(second, ProviderModels::Ready(vec!["b".into()]));
        assert_eq!(picker.model(), "b");
        picker.move_sel(-(picker.choice_index() as isize));
        assert_eq!(picker.selected(), 1);
    }

    #[test]
    fn preselects_the_live_model_and_effort() {
        let offered = model_catalog::reasoning_efforts("fugu-ultra");
        let last = offered.last().unwrap();
        let mut picker = ModelPicker::new("fugu-ultra", Some(last), None);
        assert!(picker.advance().is_none(), "first Enter steps to effort");
        let Some(Pick::Apply(_, model, effort)) = picker.advance() else {
            panic!("second Enter finishes")
        };
        assert_eq!(model, "fugu-ultra");
        assert_eq!(effort.as_ref(), Some(last));
    }

    #[test]
    fn unknown_live_model_is_added_and_selected() {
        let mut picker = ModelPicker::new("fugu-pro", None, None);
        picker.advance();
        let Some(Pick::Apply(_, model, effort)) = picker.advance() else {
            panic!("expected pick")
        };
        assert_eq!(model, "fugu-pro", "the live model leads the list");
        let offered = model_catalog::reasoning_efforts("fugu-pro");
        assert_eq!(effort.as_ref(), offered.first(), "first effort preselected");
    }

    /// A discovered list replaces the fallback pair; an empty one does not.
    #[test]
    fn discovered_models_replace_the_fallback() {
        // Ids no model list has, so the machine's cached metadata can't hide them.
        let discovered = vec!["test-model-a".to_string(), "test-model-b".to_string()];
        let picker = ModelPicker::new("test-model-b", None, Some(&discovered));
        let rows = flat(&picker.rows());
        assert!(rows.iter().any(|r| r.contains("test-model-a")));
        assert!(!rows.iter().any(|r| r.contains("fugu-ultra")));

        let picker = ModelPicker::new("fugu", None, Some(&[]));
        let rows = flat(&picker.rows());
        assert!(rows.iter().any(|r| r.contains("fugu-ultra")), "fallback");
    }

    /// A discovered list without the live model drops it and selects the first
    /// listed one.
    #[test]
    fn a_model_the_discovered_list_lacks_is_not_offered() {
        let discovered = vec!["test-model-a".to_string(), "test-model-b".to_string()];
        let mut picker = ModelPicker::new("retired", None, Some(&discovered));
        assert!(!flat(&picker.rows()).iter().any(|r| r.contains("retired")));
        picker.advance();
        assert!(
            matches!(picker.advance(), Some(Pick::Apply(_, model, _)) if discovered.contains(&model))
        );
    }

    #[test]
    fn lists_preferred_models_first_and_hides_the_other_pinned_versions() {
        let known = ["fugu", "fugu-v1", "fugu-v2", "fugu-ultra", "fugu-ultra-v1"].map(String::from);
        let listed =
            |current| listed_models(&known, current, |m| m == "fugu-v2", |m| !m.contains("-v"));
        assert_eq!(listed("fugu"), ["fugu-v2", "fugu", "fugu-ultra"]);
        // The session's own pinned version stays listed, in endpoint order.
        assert_eq!(
            listed("fugu-ultra-v1"),
            ["fugu-v2", "fugu", "fugu-ultra", "fugu-ultra-v1"]
        );
    }

    /// `/effort` skips the model list: the first Enter already finishes.
    #[test]
    fn for_effort_opens_on_the_live_models_efforts() {
        let offered = model_catalog::reasoning_efforts("fugu");
        let mut picker = ModelPicker::for_effort(
            Account::default_account(),
            Account::default_account(),
            "fugu",
            offered.last().map(String::as_str),
        );
        assert_eq!(picker.title_at(0), "Reasoning effort for fugu");
        assert_eq!(
            picker.selected(),
            offered.len() - 1,
            "live effort preselected"
        );
        // Down from the last row wraps to the first effort.
        picker.move_sel(1);
        assert_eq!(
            picker.advance(),
            Some(Pick::Apply(
                Account::default_account(),
                "fugu".to_string(),
                offered.first().cloned()
            ))
        );
    }

    #[test]
    fn selection_moves_and_wraps_per_step() {
        let mut picker = ModelPicker::new("fugu", None, None);
        // Model list: fugu, fugu-ultra. Up from the top wraps to the bottom.
        picker.move_sel(-1);
        picker.advance();
        // Effort list: only the model's efforts; Down selects the second.
        picker.move_sel(1);
        let Some(Pick::Apply(_, model, effort)) = picker.advance() else {
            panic!("expected pick")
        };
        assert_eq!(model, "fugu-ultra");
        let offered = model_catalog::reasoning_efforts("fugu-ultra");
        assert_eq!(effort.as_ref(), offered.get(1));
    }

    #[test]
    fn render_shows_the_step_and_marks_the_selection() {
        let mut picker = ModelPicker::new("fugu", None, None);
        let rows = flat(&picker.rows());
        assert_eq!(picker.title_at(0), "Model");
        assert!(rows
            .iter()
            .any(|r| r.contains(ui::MARKER) && r.contains("fugu")));

        picker.advance();
        let rows = flat(&picker.rows());
        assert_eq!(picker.title_at(0), "Reasoning effort for fugu");
        assert_eq!(picker.enter_verb(), "apply");
        let offered = model_catalog::reasoning_efforts("fugu");
        assert!(rows
            .iter()
            .any(|r| r.contains(ui::MARKER) && r.contains(&offered[0])));
        // Only the efforts the model accepts are offered, with no "default".
        assert_eq!(rows.len(), offered.len());
        assert!(!rows.iter().any(|r| r.contains("default")));
        for effort in offered {
            assert!(rows.iter().any(|r| r.contains(&effort)), "missing {effort}");
        }
    }
}
