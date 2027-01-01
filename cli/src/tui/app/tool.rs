//! The session's tool calls as a list, finished or still running, under the
//! prompts that led to them.

use std::path::Path;
use std::time::Duration;

use ratatui::text::Line;
use sakanacode_core::tools::builtins::SHELL_TOOL;

use super::super::toolcard::{CardStatus, Detail};
use super::op::Operation;
use super::transcript::{tool_card, Transcript};
use super::{Block, ShellRun};

/// One list item: a prompt heading the calls it led to, or a tool call.
pub(super) enum Item<'a> {
    Prompt(&'a str),
    Tool {
        tool: &'a str,
        args: &'a str,
        /// `None` while the call runs.
        output: Option<&'a str>,
        is_error: bool,
        duration: Option<Duration>,
    },
}

impl Item<'_> {
    pub(super) fn is_call(&self) -> bool {
        !matches!(self, Item::Prompt(_))
    }

    pub(super) fn is_running(&self) -> bool {
        matches!(self, Item::Tool { output: None, .. })
    }

    /// The call's card, the whole call for [`Detail::Open`]. A prompt has
    /// none.
    pub(super) fn card(
        &self,
        frame: u64,
        width: usize,
        detail: Detail,
        cwd: &Path,
    ) -> Vec<Line<'static>> {
        match *self {
            Item::Prompt(_) => Vec::new(),
            Item::Tool {
                tool,
                args,
                output,
                is_error,
                duration,
                ..
            } => {
                let status = match output {
                    None => CardStatus::Running(frame),
                    Some(_) if is_error => CardStatus::Error,
                    Some(_) => CardStatus::Ok,
                };
                tool_card(tool, args, output, status, duration, width, detail, cwd)
            }
        }
    }
}

/// The session's calls under the prompts that led to them, in the order
/// they started. A prompt no call followed heads nothing and is left out.
///
/// A call commits when it ends, which can be after a later prompt landed
/// (parallel calls, a steered message). So each item is placed by the calls
/// started before it: a call's own number, and for a prompt the count when
/// it landed. In that order the list only grows, so the selection stays on
/// its call.
pub(super) fn tool_items<'a>(
    transcript: &'a Transcript,
    op: &'a Operation,
    shell: Option<&'a ShellRun>,
) -> Vec<Item<'a>> {
    let mut items = Vec::new();
    for (block, started) in transcript.blocks_by_start() {
        match block {
            Block::User(text) => items.push((started, Item::Prompt(text))),
            Block::Tool {
                tool,
                args,
                output,
                is_error,
                duration,
                seq,
            } => items.push((
                *seq,
                Item::Tool {
                    tool,
                    args,
                    output: Some(output),
                    is_error: *is_error,
                    duration: *duration,
                },
            )),
            _ => {}
        }
    }
    if let Operation::Turn(turn) = op {
        items.extend(turn.tools.iter().map(|t| {
            let tool = Item::Tool {
                tool: &t.tool,
                args: &t.args,
                output: None,
                is_error: false,
                duration: Some(t.started.elapsed()),
            };
            (t.seq, tool)
        }));
    }
    if let Some(run) = shell {
        let tool = Item::Tool {
            tool: SHELL_TOOL,
            args: &run.args,
            output: None,
            is_error: false,
            duration: Some(run.started.elapsed()),
        };
        items.push((run.seq, tool));
    }
    // A prompt comes ahead of the call that started next.
    items.sort_by_key(|(started, item)| (*started, item.is_call()));
    let mut kept = Vec::with_capacity(items.len());
    let mut items = items.into_iter().map(|(_, item)| item).peekable();
    while let Some(item) = items.next() {
        let heads_nothing = !item.is_call() && !items.peek().is_some_and(Item::is_call);
        if !heads_nothing {
            kept.push(item);
        }
    }
    kept
}
