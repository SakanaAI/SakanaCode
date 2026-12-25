//! How much of the tool calls the chat shows, picked with `/verbosity`.

/// A level of tool call detail in the chat.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum Verbosity {
    /// Each call with part of its output.
    #[default]
    Normal,
    /// Each call without its output; a failure keeps its error.
    Brief,
    /// Successful calls in a row on one row.
    Quiet,
}

impl Verbosity {
    /// Every level, most detail first.
    pub(super) const ALL: [Self; 3] = [Self::Normal, Self::Brief, Self::Quiet];

    /// The name the user types and `state.json` keeps.
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Brief => "brief",
            Self::Quiet => "quiet",
        }
    }

    /// One-line explanation shown beside the name in the picker.
    pub(super) fn desc(&self) -> &'static str {
        match self {
            Self::Normal => "Tool calls with part of their output",
            Self::Brief => "Tool calls without their output",
            Self::Quiet => "Calls in a row share one row",
        }
    }

    /// The level called `name`, in any letter case.
    pub(super) fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|level| level.name().eq_ignore_ascii_case(name))
    }
}
