//! How much of the tool calls the chat shows, picked with `/verbosity`.

use std::borrow::Cow;
use std::collections::BTreeMap;

use super::super::toolcard::{self, Detail};

/// How the result starts when a call did not run to its end: a middleware held
/// it back for approval, the turn was interrupted, or the session was cut off.
// Core reports these without an exit code, so the text is the only sign.
const UNFINISHED: [&str; 3] = [
    "tool call requires approval by middleware ",
    "tool call aborted",
    r#"{"error":{"code":"agent_aborted","#,
];

/// A level of tool call detail in the chat.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum Verbosity {
    /// Each call with part of its output.
    #[default]
    Normal,
    /// Successful calls in a row on one row.
    Quiet,
}

impl Verbosity {
    /// Every level, most detail first.
    pub(super) const ALL: [Self; 2] = [Self::Normal, Self::Quiet];

    /// The name the user types and `state.json` keeps.
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Quiet => "quiet",
        }
    }

    /// One-line explanation shown beside the name in the picker.
    pub(super) fn desc(&self) -> &'static str {
        match self {
            Self::Normal => "Tool calls with part of their output",
            Self::Quiet => "Calls in a row share one row",
        }
    }

    /// The level called `name`, in any letter case.
    pub(super) fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(name))
    }

    /// How much of a running call its row shows.
    pub(super) fn running_detail(&self) -> Detail {
        match self {
            Self::Normal => Detail::Row,
            // A body would flash by and go once the call settles without it.
            Self::Quiet => Detail::Header,
        }
    }

    /// How much of a finished call its transcript row shows.
    pub(super) fn settled_detail(&self, tool: &str, output: &str, is_error: bool) -> Detail {
        match self {
            Self::Quiet if header_says_enough(tool, output, is_error) => Detail::Header,
            Self::Normal | Self::Quiet => Detail::Row,
        }
    }

    /// Whether a finished call's row shows it as failed. In quiet, one that did
    /// not run to its end does too.
    pub(super) fn shows_failed(&self, output: &str, is_error: bool) -> bool {
        is_error || (*self == Self::Quiet && is_unfinished(output))
    }

    /// The text a finished call's transcript row has for its `output`.
    pub(super) fn settled_output<'a>(&self, tool: &str, output: &'a str) -> Cow<'a, str> {
        match self {
            Self::Quiet if tool == "wait_sub_tasks" => {
                agents_by_status(output).map_or(Cow::Borrowed(output), Cow::Owned)
            }
            Self::Normal | Self::Quiet => Cow::Borrowed(output),
        }
    }

    /// Whether a running call of `tool` shares a row with its neighbors. An
    /// edit has a row of its own, which names its file, and so has an agent.
    pub(super) fn folds_running(&self, tool: &str) -> bool {
        *self == Self::Quiet
            && !matches!(
                tool,
                "edit_file"
                    | "apply_patch"
                    | "write_file"
                    | "spawn_sub_agent"
                    | "run_sub_agent"
                    | "wait_sub_tasks"
            )
    }

    /// Whether a finished call shares a row with its neighbors: a file read,
    /// and in quiet any call that folds while it runs, succeeded, and has
    /// nothing more to say.
    pub(super) fn folds_settled(&self, tool: &str, output: &str, is_error: bool) -> bool {
        !is_error
            && match self {
                Self::Normal => tool == "read_file",
                Self::Quiet => {
                    self.folds_running(tool) && header_says_enough(tool, output, is_error)
                }
            }
    }

    /// Whether a provider web search, running or finished, shares a row with
    /// its neighbors.
    pub(super) fn folds_search(&self, failed: bool) -> bool {
        *self == Self::Quiet && !failed
    }
}

/// Whether a finished call's header tells how it ended without its `output`.
fn header_says_enough(tool: &str, output: &str, is_error: bool) -> bool {
    if toolcard::is_shell_tool(tool) {
        // Failing tests and greps are routine, so the exit code in the header
        // has to do. A command without one timed out or never ran, which only
        // its text says.
        return toolcard::header_says_exit_code(tool, output);
    }
    // A wait succeeds even when the agents it reports on were aborted.
    !is_error && tool != "wait_sub_tasks" && !is_unfinished(output)
}

/// Whether `output` says that the call did not run to its end.
fn is_unfinished(output: &str) -> bool {
    UNFINISHED.iter().any(|start| output.starts_with(start))
}

/// The agents a wait reports on, a line per status: `aborted: tests, docs`.
/// `None` when `output` is not such a report.
fn agents_by_status(output: &str) -> Option<String> {
    let report: BTreeMap<String, String> = serde_json::from_str(output).ok()?;
    let mut agents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, status) in &report {
        agents.entry(status).or_default().push(agent_name(id));
    }
    let mut lines: Vec<_> = agents.into_iter().collect();
    // A row cuts a long output from the top, and those that completed are the
    // least of it.
    lines.sort_by_key(|(status, _)| *status != "completed");
    let lines = lines
        .iter()
        .map(|(status, names)| format!("{status}: {}", names.join(", ")));
    Some(lines.collect::<Vec<_>>().join("\n"))
}

/// An agent's name: its `id` without the random suffix.
fn agent_name(id: &str) -> &str {
    // The suffix is long enough to push the other agents off the row.
    match id.rsplit_once('-') {
        Some((name, suffix))
            if suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            name
        }
        _ => id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only calls whose row can lose their output without hiding how they
    /// ended share one, and only in quiet.
    #[test]
    fn quiet_folds_only_calls_that_ran_and_have_nothing_to_say() {
        let folds = |tool: &str, output: &str, is_error: bool| {
            Verbosity::Quiet.folds_settled(tool, output, is_error)
        };
        assert!(folds("bash", "exit code 0\nelapsed 0.1s\nok", false));
        // A notice above the exit code, as a shortened result has.
        assert!(folds(
            "bash",
            "[shortened]\n\nexit code 0\nelapsed 0.1s\nok",
            false
        ));
        assert!(folds("deploy", "done", false));

        assert!(!folds("bash", "exit code 1\nelapsed 0.1s\nno", true));
        assert!(!folds("bash", "", false), "no exit code");
        assert!(!folds("powershell", "held back", false), "no exit code");
        for start in UNFINISHED {
            assert!(!folds("deploy", &format!("{start} and more"), false));
        }
        assert!(!folds("deploy", "no", true));
        for tool in [
            "edit_file",
            "apply_patch",
            "write_file",
            "spawn_sub_agent",
            "run_sub_agent",
            "wait_sub_tasks",
        ] {
            assert!(!folds(tool, "done", false), "{tool}");
            assert!(!Verbosity::Quiet.folds_running(tool), "{tool}");
        }
        assert!(!Verbosity::Normal.folds_settled("deploy", "done", false));
        assert!(!Verbosity::Normal.folds_running("deploy"));
        assert!(Verbosity::Normal.folds_settled("read_file", "text", false));
    }

    /// A wait names every agent under how it ended, the ones that completed
    /// first; anything else it says stays as it is.
    #[test]
    fn quiet_groups_the_agents_of_a_wait_by_status() {
        let report = r#"{"a-0123456789abcdef":"aborted","b-0123456789abcdef":"completed","c-1":"completed"}"#;
        let shown = |level: Verbosity, output| level.settled_output("wait_sub_tasks", output);
        assert_eq!(
            shown(Verbosity::Quiet, report),
            "completed: b, c-1\naborted: a"
        );
        assert_eq!(shown(Verbosity::Normal, report), report);
        assert_eq!(shown(Verbosity::Quiet, "timed out"), "timed out");
        assert_eq!(Verbosity::Quiet.settled_output("deploy", report), report);
    }
}
