//! The transcript: committed blocks and their rendering.

use std::path::Path;
use std::time::Duration;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::super::notice::Notice;
use super::super::toolcard::{self, CardStatus, CardView, Detail};
use super::super::{banner, edits, fish, markdown, theme, ui, working};
use super::op::{Operation, TurnState};
use super::verbosity::Verbosity;
use super::{slash, App};
use crate::textutils::{clip_text, one_line};
use crate::tool_summary::{lead_field, summarize_args};

/// A committed scrollback entry, stored by SOURCE (not painted text) so it can
/// be re-rendered at any width. Variants grow as event kinds land.
pub enum Block {
    /// The startup banner: brand, school, facts line. Stored as a block so it
    /// scrolls away naturally with the transcript.
    Banner,
    /// The user's submitted prompt.
    User(String),
    /// A prompt submitted as a registered middleware command (`/name args`):
    /// a user prompt in every way, painted with its `/name` marked.
    Command(String),
    /// The assistant's reply.
    Assistant(String),
    /// A completed tool call, rendered as a compact activity row: header
    /// (mark + tool + input + duration) with the result folded underneath.
    Tool {
        tool: String,
        args: String,
        output: String,
        /// Whether the call failed or did not run to its end, decided at event
        /// time. The exit code itself lives in the output's first line
        /// (`exit code N`), so it isn't stored twice.
        is_error: bool,
        /// How long the call took. `None` for a replayed session: the
        /// transcript stores messages, not timings.
        duration: Option<Duration>,
        /// The call's place among the session's calls in the order they
        /// started. Parallel calls commit as they finish; the Ctrl+O view
        /// lists them by this, live and replayed alike.
        seq: usize,
    },
    /// A provider-run web search, rendered as an activity row with no body:
    /// the provider reports what it looked for, not what it found.
    WebSearch {
        /// The provider's action (`search`, `open_page`, `find_in_page`),
        /// when it reported one.
        action: Option<Value>,
        failed: bool,
        /// `None` for a replayed session, as for a tool call.
        duration: Option<Duration>,
    },
    /// Quiet notices — compaction, session lines, a rejected submission.
    Raw(String),
    /// Something we tell the user unasked, said once at launch.
    Notice(Notice),
    /// The note a turn stopped on short of a reply: its error, or
    /// `· Interrupted`. A notice in the chat; the Ctrl+O status row says it
    /// in place of `Finished`.
    Stopped(String),
}

impl Block {
    /// The block for a submitted prompt, `is_cmd` when it was sent as a
    /// registered middleware command.
    pub(super) fn prompt(text: String, is_cmd: bool) -> Self {
        if is_cmd {
            Self::Command(text)
        } else {
            Self::User(text)
        }
    }
}

/// A session id shortened to the part that actually tells sessions apart.
///
/// Ids are `<epoch millis>-<random>`, so every session started in the same
/// stretch of days shares its leading digits — a leading-8 abbreviation names
/// nothing. The random suffix is the distinguishing half, and it is what
/// `sakana resume <id>` accepts back.
pub(in crate::tui) fn short_id(id: &str) -> String {
    match id.rsplit_once('-') {
        Some((_, suffix)) if !suffix.is_empty() => suffix.to_string(),
        _ => id.chars().take(8).collect(),
    }
}

/// Paint one committed block, with its leading blank separator line.
///
/// `opens_reply` is whether an assistant block is the first of its reply: a
/// streamed reply commits one block per paragraph, and only the first
/// carries the reply marker.
fn render_block(
    block: &Block,
    opens_reply: bool,
    width: u16,
    recent: &[(String, String)],
    cwd: &Path,
    verbosity: &Verbosity,
) -> Vec<Line<'static>> {
    let mut out = vec![Line::raw("")];
    match block {
        Block::Banner => {
            out.extend(banner::render(
                width as usize,
                Some(crate::update::VERSION),
                recent,
            ));
        }
        Block::User(text) | Block::Command(text) => {
            // Every user line carries the brand gutter bar, so the user's
            // own words are findable at a glance. WRAP, never clip: painted
            // rows become immutable scrollback, so a clipped long prompt is
            // content lost forever.
            let wrap_w = (width as usize).saturating_sub(2).max(1);
            let ink = Style::default()
                .fg(theme::ink())
                .add_modifier(Modifier::BOLD);
            for (i, l) in text.split('\n').enumerate() {
                let line = ui::printable(l);
                // A narrow terminal wraps the command's name over rows.
                let mut name_bytes_left = match block {
                    Block::Command(_) if i == 0 => {
                        slash::name_range(&line).map_or(0, |name| name.end)
                    }
                    _ => 0,
                };
                for row in markdown::wrap_plain(&line, wrap_w) {
                    let (lead, rest) = row.split_at(name_bytes_left.min(row.len()));
                    name_bytes_left -= lead.len();
                    let mut spans = vec![Span::styled(
                        format!("{} ", theme::glyph::GUTTER),
                        Style::default().fg(theme::brand_soft()),
                    )];
                    if !lead.is_empty() {
                        spans.push(Span::styled(lead.to_owned(), ink.fg(theme::skill())));
                    }
                    spans.push(Span::styled(rest.to_owned(), ink));
                    out.push(Line::from(spans));
                }
            }
        }
        Block::Assistant(text) => {
            // Markdown wraps to the width left of the 2-col gutter; the
            // reply marker takes the gutter of the first row.
            let w = (width as usize).saturating_sub(2).max(1);
            let lines = markdown::render_markdown(text, w);
            if lines.is_empty() {
                // A comment-only block (a reply's trailing pragma) paints no
                // row, not even the separator.
                return Vec::new();
            }
            for (i, line) in lines.into_iter().enumerate() {
                let mut spans = vec![reply_gutter(opens_reply && i == 0)];
                spans.extend(line.spans);
                out.push(Line::from(spans));
            }
        }
        Block::Tool {
            tool,
            args,
            output,
            is_error,
            duration,
            ..
        } => {
            // The exit code isn't passed separately: the card reads it off
            // the bash output's first line.
            let status = if *is_error {
                CardStatus::Error
            } else {
                CardStatus::Ok
            };
            out.extend(tool_card(
                tool,
                args,
                Some(&verbosity.settled_output(tool, output)),
                status,
                *duration,
                width as usize,
                verbosity.settled_detail(tool, output, *is_error),
                cwd,
            ));
        }
        Block::WebSearch {
            action,
            failed,
            duration,
        } => {
            let status = if *failed {
                CardStatus::Error
            } else {
                CardStatus::Ok
            };
            out.extend(search_row(action.as_ref(), status, *duration, width));
        }
        // Notices wrap too — error messages can be long, and clipped
        // columns in scrollback are unrecoverable.
        Block::Notice(notice) => out.extend(notice.render(width as usize)),
        Block::Raw(text) | Block::Stopped(text) => {
            for l in text.split('\n') {
                for row in markdown::wrap_words(l, (width as usize).max(1)) {
                    out.push(Line::from(Span::styled(
                        row,
                        Style::default().fg(theme::dim()),
                    )));
                }
            }
        }
    }
    out
}

/// A provider web search as an activity row: the action's name and input.
fn search_row(
    action: Option<&Value>,
    status: CardStatus,
    duration: Option<Duration>,
    width: u16,
) -> Vec<Line<'static>> {
    let (name, input) = crate::web_search::describe(action);
    toolcard::render(CardView {
        tool: name,
        input: &input,
        input_is_path: false,
        result: None,
        diff: None,
        status,
        duration,
        width: width as usize,
        detail: Detail::Row,
    })
}

/// One tool call's card, at the [`Detail`] the caller shows: a transcript or
/// running row, or the Ctrl+O view's shut row or open call. A row names its
/// file relative to the workspace `cwd`. An edit's row without a diff, one
/// that failed or is a header alone, names what the edit does to the file.
#[allow(clippy::too_many_arguments)]
pub(super) fn tool_card(
    tool: &str,
    args: &str,
    result: Option<&str>,
    status: CardStatus,
    duration: Option<Duration>,
    width: usize,
    detail: Detail,
    cwd: &Path,
) -> Vec<Line<'static>> {
    let open = matches!(detail, Detail::Open);
    // The arguments arrive with `ToolCallBegin`, so an edit's diff is on
    // screen while it applies — not only once it lands. The open call's
    // diff is the whole edit: every line of both strings, under the path as
    // the model sent it.
    let (context, edit_cwd) = if open {
        (usize::MAX, None)
    } else {
        (edits::EDIT_CONTEXT, Some(cwd))
    };
    let edit = edits::preview(tool, args, context, edit_cwd);
    let has_diff = open || (matches!(detail, Detail::Row) && !matches!(status, CardStatus::Error));
    let (name, (input, input_is_path)) = match &edit {
        Some(edit) if !has_diff => (edit.change.verb, (edit.change.files.clone(), true)),
        Some(edit) => (row_name(tool), (edit.header.clone(), true)),
        None if open => (row_name(tool), (every_arg(args), false)),
        None => (row_name(tool), row_input(tool, args, cwd)),
    };
    toolcard::render(CardView {
        tool: name,
        input: &input,
        input_is_path,
        result,
        diff: edit.as_ref().map(|e| e.diff.as_str()),
        status,
        duration,
        width,
        detail,
    })
}

/// What a row says a call is about, and whether that is a file path.
fn row_input(tool: &str, args: &str, cwd: &Path) -> (String, bool) {
    match lead_path(args, cwd) {
        Some(path) => (one_line(&path), true),
        None => (summarize_args(tool, args), false),
    }
}

/// The 2-col gutter of a reply row: the reply marker where the reply opens,
/// blank on the rest, so a reply is findable among the tool rows around it.
fn reply_gutter(opens_reply: bool) -> Span<'static> {
    if opens_reply {
        Span::styled(
            format!("{} ", theme::glyph::REPLY),
            Style::default().fg(theme::ink()),
        )
    } else {
        Span::raw("  ")
    }
}

/// [`render_block`] bounded for tail-window use: an oversized source is
/// trimmed (fence-aware, see [`markdown::tail_source`]) before rendering,
/// so keeping a few rows never costs a whole-reply parse. WHICH blocks are
/// eligible is the caller's decision; HOW each variant renders efficiently
/// is decided here, beside the full renderer.
fn render_block_tail(
    block: &Block,
    opens_reply: bool,
    width: u16,
    max_rows: usize,
    recent: &[(String, String)],
    cwd: &Path,
    verbosity: &Verbosity,
) -> Vec<Line<'static>> {
    match block {
        Block::Assistant(text) => {
            // The margin covers blank source lines rendering to no row.
            let tail = markdown::tail_source(text, max_rows * 2 + 8);
            if tail.len() == text.len() {
                render_block(block, opens_reply, width, recent, cwd, verbosity)
            } else {
                // The trimmed tail starts mid-reply, so it opens nothing.
                render_block(
                    &Block::Assistant(tail.into_owned()),
                    false,
                    width,
                    recent,
                    cwd,
                    verbosity,
                )
            }
        }
        _ => render_block(block, opens_reply, width, recent, cwd, verbosity),
    }
}

/// Whether `block` is a successful `read_file` call. Consecutive ones share
/// a transcript row (see [`render_read_group`]).
fn is_ok_read_file(block: &Block) -> bool {
    matches!(
        block,
        Block::Tool {
            tool,
            is_error: false,
            ..
        } if tool == "read_file"
    )
}

/// Whether `block` shares a transcript row with the blocks around it that do
/// too (see [`render_run`]).
fn joins_run(block: &Block, verbosity: &Verbosity) -> bool {
    match block {
        Block::Tool {
            tool,
            output,
            is_error,
            ..
        } => verbosity.folds_settled(tool, output, *is_error),
        Block::WebSearch { failed, .. } => verbosity.folds_search(*failed),
        _ => false,
    }
}

/// A run of consecutive blocks that share one row: reads by their files, any
/// other calls by how many there are of each kind.
fn render_run(blocks: &[Block], width: u16, cwd: &Path) -> Vec<Line<'static>> {
    if blocks.iter().all(is_ok_read_file) {
        return render_read_group(blocks, width, cwd);
    }
    let labels = blocks.iter().filter_map(run_label);
    let input = (count_labels(labels), false);
    folded_row(blocks.len(), input, CardStatus::Ok, width)
}

/// The name a call's own row would carry; `None` for any other block.
fn run_label(block: &Block) -> Option<&str> {
    match block {
        Block::Tool { tool, .. } => Some(row_name(tool)),
        Block::WebSearch { action, .. } => Some(crate::web_search::describe(action.as_ref()).0),
        _ => None,
    }
}

/// `labels` counted, in the order each first came: `Read 2, Ran 1`.
fn count_labels<'a>(labels: impl Iterator<Item = &'a str>) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for label in labels {
        match counts.iter_mut().find(|(seen, _)| *seen == label) {
            Some((_, count)) => *count += 1,
            None => counts.push((label, 1)),
        }
    }
    let counts = counts
        .iter()
        .map(|(label, count)| format!("{label} {count}"));
    counts.collect::<Vec<_>>().join(", ")
}

/// The one row `calls` calls share: `● 3 tool calls  Read 2, Ran 1`. `input`
/// is what follows the count, and whether that is a file path.
fn folded_row(
    calls: usize,
    (input, input_is_path): (String, bool),
    status: CardStatus,
    width: u16,
) -> Vec<Line<'static>> {
    let mut out = vec![Line::raw("")];
    out.extend(toolcard::render(CardView {
        tool: &format!("{calls} tool calls"),
        input: &input,
        input_is_path,
        result: None,
        diff: None,
        status,
        // Parallel calls overlap, so their times do not add up.
        duration: None,
        width: width as usize,
        detail: Detail::Header,
    }));
    out
}

/// A run of consecutive successful `read_file` blocks as one activity row:
/// `● Read  3 files (a.rs, b.rs, c.rs)  120 lines`, or the one file a paged
/// read went through. The files go by name, so a directory they share does
/// not push the names off the row. No duration: parallel reads overlap, so
/// their times do not add up.
fn render_read_group(blocks: &[Block], width: u16, cwd: &Path) -> Vec<Line<'static>> {
    let mut paths: Vec<String> = Vec::new();
    let mut outputs: Vec<&str> = Vec::new();
    for block in blocks {
        if let Block::Tool { args, output, .. } = block {
            let path = lead_path(args, cwd).unwrap_or_else(|| summarize_args("read_file", args));
            if !paths.contains(&path) {
                paths.push(path);
            }
            // The card counts the lines; an empty read adds none.
            let output = output.trim_end();
            if !output.is_empty() {
                outputs.push(output);
            }
        }
    }
    let input = match paths.as_slice() {
        [path] => one_line(path),
        _ => {
            // Two files of one name say their directory too.
            let names = paths.iter().map(|path| {
                let name = path_tail(path, 1);
                let shared = paths
                    .iter()
                    .filter(|other| path_tail(other, 1) == name)
                    .count()
                    > 1;
                one_line(if shared { path_tail(path, 2) } else { name })
            });
            let names: Vec<String> = names.collect();
            format!("{} files ({})", paths.len(), names.join(", "))
        }
    };
    let combined = outputs.join("\n");
    let mut out = vec![Line::raw("")];
    out.extend(toolcard::render(CardView {
        tool: row_name("read_file"),
        input: &input,
        input_is_path: paths.len() == 1,
        result: Some(&combined),
        diff: None,
        status: CardStatus::Ok,
        duration: None,
        width: width as usize,
        detail: Detail::Row,
    }));
    out
}

/// The last `parts` components of `path`: its file name, or that under its
/// directory.
fn path_tail(path: &str, parts: usize) -> &str {
    path.rmatch_indices(['/', '\\'])
        .nth(parts - 1)
        .map_or(path, |(at, _)| &path[at + 1..])
}

/// One transactional batch of pending transcript lines, plus the cursor
/// that acknowledges their delivery. Only [`Transcript::unflushed_lines`]
/// mints a [`FlushCursor`], so a caller cannot acknowledge blocks that were
/// never handed to it — the type carries the protocol the old
/// `(Vec<Line>, usize)` pair left to convention.
pub(in crate::tui) struct FlushBatch {
    pub(in crate::tui) lines: Vec<Line<'static>>,
    pub(in crate::tui) cursor: FlushCursor,
}

/// Opaque watermark target; redeem with [`App::mark_flushed`] AFTER the
/// batch was successfully written.
pub(in crate::tui) struct FlushCursor(usize);

/// The committed transcript: blocks and the inline surface's flush
/// watermark.
///
/// Blocks are append-only and immutable once committed — the ONLY mutators
/// are [`Transcript::commit`] and [`Transcript::reset`]. That single funnel
/// is what makes the watermark ("everything before N belongs to the
/// terminal") trivially correct, instead of an invariant held together by
/// convention.
pub(super) struct Transcript {
    blocks: Vec<Block>,
    /// Tool calls started so far: the next one's number.
    calls_started: usize,
    /// Per block, the calls started before it was committed. A call commits
    /// when it ends, so this is what places a prompt among the calls in the
    /// order they started (the Ctrl+O view's order).
    started_before: Vec<usize>,
    /// Inline surface only: blocks already emitted into the terminal's real
    /// scrollback. Those are the terminal's rows now — never repainted. The
    /// alt-screen surface ignores this.
    flushed: usize,
    /// How much of each call the rows show.
    verbosity: Verbosity,
}

impl Transcript {
    pub(super) fn new() -> Self {
        Self {
            blocks: vec![Block::Banner],
            calls_started: 0,
            started_before: vec![0],
            flushed: 0,
            verbosity: Verbosity::default(),
        }
    }

    /// How much of each call the rows show.
    pub(super) fn verbosity(&self) -> &Verbosity {
        &self.verbosity
    }

    /// Render at `verbosity` from here on. Flushed rows stay as they are
    /// until a width change replays them.
    pub(super) fn set_verbosity(&mut self, verbosity: Verbosity) {
        self.verbosity = verbosity;
    }

    /// Append a block — the ONE way blocks enter the transcript (besides
    /// [`Transcript::reset`]), so anything that must observe every committed
    /// block hooks here, not at call sites.
    pub(super) fn commit(&mut self, block: Block) {
        self.blocks.push(block);
        self.started_before.push(self.calls_started);
    }

    /// Number a tool call that starts now.
    pub(super) fn next_call_seq(&mut self) -> usize {
        self.calls_started += 1;
        self.calls_started - 1
    }

    /// Each block with the number of calls started before it.
    pub(super) fn blocks_by_start(&self) -> impl Iterator<Item = (&Block, usize)> {
        self.blocks.iter().zip(self.started_before.iter().copied())
    }

    /// Whether assistant text at block index `at` (one past the end for the
    /// live stream) opens a reply rather than continuing the block before it.
    fn opens_reply(&self, at: usize) -> bool {
        !matches!(
            at.checked_sub(1).and_then(|prev| self.blocks.get(prev)),
            Some(Block::Assistant(_))
        )
    }

    /// Back to just the banner (`/clear`).
    ///
    /// `/clear` pairs this with a hard terminal wipe (Codex semantics):
    /// resetting the watermark re-flushes the banner, which the next draw
    /// paints as the fresh header at the top of the emptied screen.
    pub(super) fn reset(&mut self) {
        self.blocks.clear();
        self.blocks.push(Block::Banner);
        self.calls_started = 0;
        self.started_before = vec![0];
        self.flushed = 0;
    }

    /// Forget how long the calls from block `from` on took.
    pub(super) fn clear_durations(&mut self, from: usize) {
        for block in &mut self.blocks[from..] {
            if let Block::Tool { duration, .. } | Block::WebSearch { duration, .. } = block {
                *duration = None;
            }
        }
    }

    /// The committed blocks, oldest first: a replay counts what it added.
    /// Blocks keep each tool result whole; only the card's rendering windows
    /// it, so the Ctrl+O view reads them here.
    pub(super) fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Where the run a running turn may still add to starts: the trailing
    /// blocks that share a row and are not yet flushed. A flushed row is the
    /// terminal's, so these wait in the live region and a turn's run of calls
    /// is one row whatever frames were drawn between them.
    fn open_run_from(&self) -> usize {
        let open = self.run_ending_at(self.blocks.len());
        (self.blocks.len() - open).max(self.flushed)
    }

    /// How many consecutive blocks that share a row end just before block
    /// `end`.
    fn run_ending_at(&self, end: usize) -> usize {
        self.blocks[..end]
            .iter()
            .rev()
            .take_while(|block| joins_run(block, &self.verbosity))
            .count()
    }

    /// Paint-ready lines for blocks `from..to`, a run of calls as one row.
    fn lines(
        &self,
        from: usize,
        to: usize,
        width: u16,
        recent: &[(String, String)],
        cwd: &Path,
    ) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let mut at = from;
        while at < to {
            let run = self.blocks[at..to]
                .iter()
                .take_while(|block| joins_run(block, &self.verbosity))
                .count();
            if run > 1 {
                lines.extend(render_run(&self.blocks[at..at + run], width, cwd));
            } else {
                let opens_reply = self.opens_reply(at);
                lines.extend(render_block(
                    &self.blocks[at],
                    opens_reply,
                    width,
                    recent,
                    cwd,
                    &self.verbosity,
                ));
            }
            at += run.max(1);
        }
        lines
    }

    /// Paint-ready lines for the blocks not yet emitted into the terminal's
    /// real scrollback, plus the watermark target for
    /// [`Transcript::mark_flushed`]. Inspection does NOT advance the
    /// watermark — delivery is transactional, and a failed write must not
    /// mark blocks flushed.
    ///
    /// Each block renders exactly ONCE at the width in effect when it
    /// flushes — a render-once path has nothing to cache. A flushed row is
    /// the terminal's, so while a turn runs (`in_turn`) the run of calls it
    /// may still add to stays behind for the live region to paint.
    fn unflushed_lines(
        &self,
        width: u16,
        recent: &[(String, String)],
        cwd: &Path,
        in_turn: bool,
    ) -> FlushBatch {
        let end = if in_turn {
            self.open_run_from()
        } else {
            self.blocks.len()
        };
        FlushBatch {
            lines: self.lines(self.flushed.min(end), end, width, recent, cwd),
            cursor: FlushCursor(end),
        }
    }

    /// Advance the flush watermark — call ONLY after the batch's lines were
    /// successfully written.
    fn mark_flushed(&mut self, cursor: FlushCursor) {
        self.flushed = self.flushed.max(cursor.0.min(self.blocks.len()));
    }

    /// The LAST `max` paint-ready lines of the FLUSHED transcript at
    /// `width`.
    ///
    /// A width change clears the terminal and replays these, so the
    /// transcript re-wraps to the new width. Only flushed blocks qualify:
    /// unflushed ones are withheld so the pending flush still emits them,
    /// once, on the stable pass of the same frame. Blocks render from the
    /// tail BACKWARDS and stop as soon as enough lines exist — cost is
    /// bounded by `max`, not the session.
    fn recent_committed_lines(
        &self,
        width: u16,
        max: usize,
        recent: &[(String, String)],
        cwd: &Path,
    ) -> Vec<Line<'static>> {
        if max == 0 {
            return Vec::new();
        }
        let mut chunks: Vec<Vec<Line<'static>>> = Vec::new();
        let mut count = 0;
        let mut end = self.flushed.min(self.blocks.len());
        while end > 0 {
            let start = end - self.run_ending_at(end).max(1);
            let lines = if end - start > 1 {
                render_run(&self.blocks[start..end], width, cwd)
            } else {
                render_block_tail(
                    &self.blocks[start],
                    self.opens_reply(start),
                    width,
                    max,
                    recent,
                    cwd,
                    &self.verbosity,
                )
            };
            count += lines.len();
            chunks.push(lines);
            if count >= max {
                break;
            }
            end = start;
        }
        let mut out: Vec<Line<'static>> = chunks.into_iter().rev().flatten().collect();
        if out.len() > max {
            out.drain(..out.len() - max);
        }
        out
    }
}

impl App {
    /// See [`Transcript::unflushed_lines`] — inspect without mutating.
    pub(in crate::tui) fn peek_unflushed(&self, width: u16) -> FlushBatch {
        let in_turn = matches!(self.op, Operation::Turn(_));
        self.transcript
            .unflushed_lines(width, &self.recent_sessions, &self.cwd, in_turn)
    }

    /// See [`Transcript::mark_flushed`] — the write succeeded.
    pub(in crate::tui) fn mark_flushed(&mut self, cursor: FlushCursor) {
        self.transcript.mark_flushed(cursor);
    }

    /// Peek-and-mark in one step, for tests that only assert on content.
    #[cfg(test)]
    pub(in crate::tui) fn take_unflushed_lines(&mut self, width: u16) -> Vec<Line<'static>> {
        let batch = self.peek_unflushed(width);
        self.mark_flushed(batch.cursor);
        batch.lines
    }

    pub(in crate::tui) fn recent_committed_lines(
        &self,
        width: u16,
        max: usize,
    ) -> Vec<Line<'static>> {
        self.transcript
            .recent_committed_lines(width, max, &self.recent_sessions, &self.cwd)
    }

    /// The row a quiet turn's open run and its running calls share, naming
    /// what runs now. `None` when they do not share one: at another level,
    /// for a single call, or with nothing running.
    fn running_run(&self, turn: &TurnState, width: u16) -> Option<Vec<Line<'static>>> {
        let transcript = &self.transcript;
        let held = &transcript.blocks[transcript.open_run_from()..];
        let verbosity = &transcript.verbosity;
        let tools = || {
            turn.tools
                .iter()
                .filter(|t| verbosity.folds_running(&t.tool))
        };
        let searches = || {
            let live = turn.searches.live().iter();
            live.filter(|s| verbosity.folds_search(s.failed))
        };
        let live = tools().count() + searches().count();
        if live == 0 || held.len() + live < 2 {
            return None;
        }

        // The call the words line names (see `TurnState::activity`).
        let searching = searches().rfind(|s| s.took.is_none());
        let running = match (searching, tools().next_back()) {
            (Some(s), _) => Some((crate::web_search::describe(s.action.as_ref()).1, false)),
            (None, Some(t)) => Some(row_input(&t.tool, &t.args, &self.cwd)),
            (None, None) => None,
        };
        let status = match running {
            Some(_) => CardStatus::Running(self.anim_frame),
            // Only searches waiting for their action: they read as settled.
            None => CardStatus::Ok,
        };
        let input = running
            .filter(|(input, _)| !input.is_empty())
            .unwrap_or_else(|| {
                let labels = held
                    .iter()
                    .filter_map(run_label)
                    .chain(tools().map(|t| row_name(&t.tool)))
                    .chain(searches().map(|s| crate::web_search::describe(s.action.as_ref()).0));
                (count_labels(labels), false)
            });
        Some(folded_row(held.len() + live, input, status, width))
    }

    /// Rows of streamed text the INLINE surface shows while a reply streams.
    ///
    /// Bounding the live window keeps the repaint cost per token O(window)
    /// instead of O(reply) and keeps the tail from claiming the whole screen
    /// mid-stream; the full reply lands in the transcript on finalize.
    pub(in crate::tui) const LIVE_TEXT_ROWS: usize = 12;

    /// The live turn's paint: in-flight tool cards, the streamed text
    /// windowed to its last `text_rows` lines (a dim marker carries the
    /// hidden count), and the reserved two-line region (fish + words).
    pub(in crate::tui) fn live_lines_capped(
        &self,
        width: u16,
        text_rows: usize,
    ) -> Vec<Line<'static>> {
        let mut out = Vec::new();

        // The in-flight reply streams under the committed blocks, so it reads
        // as one continuous document that settles into place on TurnComplete.
        if let Operation::Turn(turn) = &self.op {
            // The calls held back from the flush: the row a next one joins.
            // Quiet counts the running ones in it too.
            let transcript = &self.transcript;
            let folded = self.running_run(turn, width);
            let folds = folded.is_some();
            out.extend(folded.unwrap_or_else(|| {
                transcript.lines(
                    transcript.open_run_from(),
                    transcript.blocks.len(),
                    width,
                    &self.recent_sessions,
                    &self.cwd,
                )
            }));
            for lt in &turn.tools {
                if folds && transcript.verbosity.folds_running(&lt.tool) {
                    continue;
                }
                out.push(Line::raw(""));
                out.extend(tool_card(
                    &lt.tool,
                    &lt.args,
                    None,
                    CardStatus::Running(self.anim_frame),
                    None,
                    width as usize,
                    transcript.verbosity.running_detail(),
                    &self.cwd,
                ));
            }
            for search in turn.searches.live() {
                if folds && transcript.verbosity.folds_search(search.failed) {
                    continue;
                }
                out.push(Line::raw(""));
                // One that ended is only waiting for its action: it reads
                // as settled, not as still searching.
                let status = match search.took {
                    _ if search.failed => CardStatus::Error,
                    Some(_) => CardStatus::Ok,
                    None => CardStatus::Running(self.anim_frame),
                };
                out.extend(search_row(
                    search.action.as_ref(),
                    status,
                    search.took,
                    width,
                ));
            }
            let live = markdown::visible_live(&turn.stream.live);
            if !live.trim().is_empty() {
                out.push(Line::raw(""));
                // WRAP the stream to the width — the buffer would otherwise
                // clip long lines at the right edge until finalize re-renders
                // them, which reads as text being cut mid-stream.
                let wrap_w = (width as usize).saturating_sub(2).max(1);
                let rows: Vec<String> = live
                    .split('\n')
                    .flat_map(|l| markdown::wrap_plain(&ui::printable(l), wrap_w))
                    .collect();
                let skip = rows.len().saturating_sub(text_rows.max(1));
                if skip > 0 {
                    out.push(Line::from(Span::styled(
                        format!("  … +{skip} lines streaming"),
                        Style::default().fg(theme::dim()),
                    )));
                }
                let opens_reply = self.transcript.opens_reply(self.transcript.blocks.len());
                for (i, l) in rows.iter().enumerate().skip(skip) {
                    out.push(Line::from(vec![
                        reply_gutter(opens_reply && i == 0),
                        Span::styled(l.clone(), Style::default().fg(theme::ink())),
                    ]));
                }
            }
        }
        // Sent but not read yet: one dim row each, under what the model reads
        // first. A row, not the full text, so a long paste can't overflow
        // the live region.
        for (_, text) in &self.steering {
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            out.push(Line::raw(""));
            out.push(Line::from(vec![
                Span::styled(
                    format!("{} ", theme::glyph::GUTTER),
                    Style::default().fg(theme::dim()),
                ),
                Span::styled(
                    clip_text(&flat, (width as usize).saturating_sub(2)),
                    Style::default().fg(theme::dim()),
                ),
            ]));
        }
        // The live region is ALWAYS two lines above the composer: the
        // fish's open water on top (coat and pace follow the operation), and
        // the words line under it — empty at rest. Reserved in every mode, so
        // a turn starting or ending never adds, removes, or shifts a line.
        let elapsed = self
            .op
            .started()
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        let coat = match &self.op {
            Operation::Compact(_) => theme::water(),
            Operation::Turn(_) => theme::brand(),
            Operation::Idle(_) => theme::brand_soft(),
        };
        out.push(Line::raw(""));
        out.push(fish::line_in(&self.swim, width, coat));
        out.push(match &self.op {
            Operation::Compact(_) => {
                working::compacting_line(elapsed, &["esc cancel"], self.anim_frame, width as usize)
            }
            Operation::Turn(t) => {
                // A running call is the one Ctrl+O can show in full.
                let hints: &[&str] = if t.tools.is_empty() {
                    &["esc interrupt"]
                } else {
                    &["esc interrupt", "ctrl+o tool calls"]
                };
                working::working_line(
                    elapsed,
                    t.activity().as_deref(),
                    hints,
                    self.anim_frame,
                    width as usize,
                )
            }
            // Not while a continuation or a steered message is about to
            // start a turn: Esc interrupts there.
            Operation::Idle(_) if self.clear_armed && !self.is_busy() => {
                Line::styled("esc again to clear ", Style::default().fg(theme::dim()))
                    .right_aligned()
            }
            Operation::Idle(_) => match self.transient_note {
                Some(note) => Line::styled(format!("{note} "), Style::default().fg(theme::dim()))
                    .right_aligned(),
                None => Line::raw(""),
            },
        });
        out
    }
}

/// The human-friendly label a tool's activity row carries.
pub(super) fn row_name(tool: &str) -> &str {
    match tool {
        "bash" | "powershell" => "Ran",
        "read_file" => "Read",
        "write_file" => "Wrote",
        "edit_file" | "apply_patch" => "Edited",
        "read_image" => "Read image",
        "read_skill" => "Read skill",
        "spawn_sub_agent" | "run_sub_agent" => "Agent",
        "wait_sub_tasks" => "Wait for agents",
        "continue" => "Continue",
        tool => tool,
    }
}

/// The file a call's row leads with, relative to the workspace `cwd`. Whole:
/// the card cuts a path to the room it has, keeping the filename.
fn lead_path(args: &str, cwd: &Path) -> Option<String> {
    let fields = serde_json::from_str::<Value>(args).ok()?;
    let (key, path) = lead_field(fields.as_object()?)?;
    matches!(key, "path" | "file_path").then(|| ui::relative_path(path, cwd).to_owned())
}

/// A tool's whole input, as the Ctrl+O view's open call shows it: the
/// summary's field first, then every other argument as `key: value`, so
/// calls that differ past their lead field read apart.
fn every_arg(args: &str) -> String {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(args) else {
        return args.trim().to_owned();
    };
    let lead = lead_field(&fields);
    let mut rows: Vec<String> = lead
        .map(|(_, value)| value.to_owned())
        .into_iter()
        .collect();
    for (key, value) in &fields {
        if lead.is_some_and(|(lead_key, _)| lead_key == key) {
            continue;
        }
        let value = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        rows.push(format!("{key}: {value}"));
    }
    if rows.is_empty() {
        return args.trim().to_owned();
    }
    rows.join("\n")
}

#[cfg(test)]
mod tests {
    use super::super::op::{Operation, TurnState};
    use super::super::test_support::*;
    use super::*;
    use ratatui::style::Color;
    use sakanacode_core::protocol::EventMsg;

    #[test]
    fn short_id_keeps_the_distinguishing_half() {
        // Two sessions from the same minute differ only in the suffix.
        assert_eq!(short_id("1786500123456-a7c3f10e"), "a7c3f10e");
        assert_eq!(short_id("1786500123999-b1d2e3f4"), "b1d2e3f4");
        // Ids from elsewhere (tests, hand-named files) fall back to a prefix.
        assert_eq!(short_id("0123456789abcdef"), "01234567");
        assert_eq!(short_id("abc"), "abc");
    }

    // ── transcript rendering of tool activity ──

    /// A settled tool block paints as the compact activity row: header line
    /// with the status circle, output folded behind the rail — no box frame.
    #[tokio::test]
    async fn settled_tool_renders_as_activity_row() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "bash".into(),
                args: r#"{"command":"ls"}"#.into(),
            },
        ));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: "c1".into(),
                output: "a\nb".into(),
                exit_code: Some(0),
                images: Vec::new(),
            },
        ));
        let text: String = app
            .take_unflushed_lines(80)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|sp| sp.content.as_ref())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(text.contains("● Ran  ls"), "header row: {text:?}");
        assert!(text.contains("│ a"), "the rail folds the output");
        assert!(!text.contains('╭'), "no box frame");
    }

    /// While a tool runs, the live region shows its running row.
    #[tokio::test]
    async fn running_tool_shows_a_running_row() {
        let mut app = mk();
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: "c1".into(),
                tool: "bash".into(),
                args: r#"{"command":"sleep 9"}"#.into(),
            },
        ));
        let text: String = app
            .live_lines_capped(80, usize::MAX)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|sp| sp.content.as_ref())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        assert!(
            text.contains("○ Ran  sleep 9"),
            "running row present: {text:?}"
        );
    }

    /// A web search paints as a tool row with no body: the action's name,
    /// what it looked for, and `failed` in words when it failed.
    #[test]
    fn a_web_search_renders_as_an_activity_row() {
        let row = |action: Value, failed: bool, width: u16| {
            let block = Block::WebSearch {
                action: Some(action),
                failed,
                duration: Some(Duration::from_millis(1800)),
            };
            flat(&render_block(
                &block,
                false,
                width,
                &[],
                Path::new("/w"),
                &Verbosity::Normal,
            ))
        };
        let search = serde_json::json!({"type": "search", "queries": ["fugu", "sakana ai"]});
        assert_eq!(
            row(search.clone(), false, 80),
            ["", "● Web search  fugu · sakana ai  1.8s"]
        );
        assert_eq!(
            row(search.clone(), true, 80),
            ["", "● Web search  failed  fugu · sakana ai  1.8s"]
        );
        // A long input gives way to the duration, never the other way.
        assert_eq!(
            row(search, false, 30),
            ["", "● Web search  fugu · sa…  1.8s"]
        );
        let page = serde_json::json!({"type": "open_page", "url": "https://sakana.ai/fugu"});
        assert_eq!(
            row(page, false, 80),
            ["", "● Open page  https://sakana.ai/fugu  1.8s"]
        );
    }

    /// A line break in a value is kept for the Ctrl+O view.
    #[test]
    fn every_arg_keeps_line_breaks() {
        assert_eq!(every_arg(r#"{"command":"a\nb"}"#), "a\nb");
    }

    /// The open call lists every argument, so two reads of one file at
    /// different ranges read apart.
    #[test]
    fn every_arg_lists_the_rest_after_the_lead_field() {
        let read = r#"{"path":"src/a.rs","offset":120,"limit":40}"#;
        assert_eq!(every_arg(read), "src/a.rs\nlimit: 40\noffset: 120");
        assert_eq!(
            every_arg(r#"{"subtask_ids":["a","b"]}"#),
            r#"subtask_ids: ["a","b"]"#
        );
        assert_eq!(every_arg("  plain  "), "plain");
        assert_eq!(every_arg("{}"), "{}");
    }

    /// The open call of an edit is the whole edit: a failed one shows every
    /// line of the string it could not match, where a row would keep three
    /// lines of context.
    #[test]
    fn the_open_edit_card_holds_both_strings_whole() {
        let shared = (1..=8)
            .map(|n| format!("l{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let args = serde_json::json!({
            "file_path": "a.rs",
            "old_string": format!("{shared}\nold"),
            "new_string": format!("{shared}\nnew"),
        })
        .to_string();
        let open: Vec<String> = tool_card(
            "edit_file",
            &args,
            Some("old_string not found"),
            CardStatus::Error,
            None,
            80,
            Detail::Open,
            Path::new("/w"),
        )
        .iter()
        .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
        for n in 1..=8 {
            assert!(
                open.iter().any(|row| row.ends_with(&format!(" l{n}"))),
                "{open:#?}"
            );
        }
        assert!(open.iter().any(|row| row.ends_with("-old")), "{open:#?}");
        assert!(open.iter().any(|row| row.ends_with("+new")), "{open:#?}");
        assert_eq!(open.last().unwrap(), "│ old_string not found");
    }

    #[test]
    fn rows_are_named_for_what_the_tool_did() {
        for tool in ["spawn_sub_agent", "run_sub_agent"] {
            assert_eq!(row_name(tool), "Agent");
        }
        assert_eq!(row_name("bash"), "Ran");
        assert_eq!(row_name("read_file"), "Read");
        assert_eq!(row_name("write_file"), "Wrote");
        assert_eq!(row_name("edit_file"), "Edited");
        assert_eq!(row_name("apply_patch"), "Edited");
        assert_eq!(row_name("read_image"), "Read image");
        assert_eq!(row_name("read_skill"), "Read skill");
    }

    /// A skill read names its skill in the skill color, running and done. A
    /// failed one stays plain: the id may be no skill at all.
    #[tokio::test]
    async fn a_skill_read_names_its_skill() {
        let mut app = mk_turn(Verbosity::Normal);
        let row = |lines: &[Line]| flat(lines).into_iter().find(|r| r.contains("Read skill"));

        let skill = serde_json::json!({ "id": "poteto-mode" });
        begin(&mut app, "c1", "read_skill", skill);
        let running = app.live_lines_capped(80, usize::MAX);
        assert_eq!(row(&running).unwrap(), "○ Read skill  poteto-mode");
        assert_eq!(in_skill_color(&running), ["  poteto-mode"]);

        end(&mut app, "c1", "", 0);
        let done = app.take_unflushed_lines(80);
        assert_eq!(row(&done).unwrap(), "● Read skill  poteto-mode  <0.1s");
        assert_eq!(in_skill_color(&done), ["  poteto-mode"]);

        let unknown = serde_json::json!({ "skill_id": "nope" });
        begin(&mut app, "c2", "read_skill", unknown);
        end(&mut app, "c2", "", 1);
        let failed = app.take_unflushed_lines(80);
        assert_eq!(row(&failed).unwrap(), "● Read skill  failed  nope  <0.1s");
        assert!(in_skill_color(&failed).is_empty());
    }

    // ── block cache ──

    /// Flatten rendered lines to plain text for comparison.
    fn flat(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// The resize replay bounds its work by SOURCE for huge blocks: the
    /// tail rows still arrive (with fence treatment intact) without
    /// rendering the whole reply.
    #[tokio::test]
    async fn recent_committed_lines_bounds_huge_blocks() {
        let mut app = mk();
        let code: String = (0..5000).map(|i| format!("code line {i}\n")).collect();
        app.commit(Block::Assistant(format!("```rust\n{code}```")));
        // The replay only serves FLUSHED blocks.
        let _ = app.take_unflushed_lines(80);

        let lines = app.recent_committed_lines(80, 20);
        assert_eq!(lines.len(), 20);
        let rows = flat(&lines);
        assert!(
            rows.iter().any(|l| l.contains("code line 4999")),
            "tail rows present: {rows:?}"
        );
        assert!(
            rows.iter().any(|l| l.contains('\u{2502}')),
            "fence gutter kept across the cut: {rows:?}"
        );
        assert!(
            !rows.iter().any(|l| l.contains("code line 0")),
            "early content not in the tail window"
        );
    }

    /// Long user prompts and notices WRAP into scrollback — no column may
    /// be clipped away (painted rows are immutable). Every wrapped user row
    /// keeps the gutter bar.
    #[tokio::test]
    async fn user_and_raw_blocks_wrap_without_losing_columns() {
        let mut app = mk();
        app.commit(Block::User("q".repeat(100)));
        app.commit(Block::Raw(format!("error: {}", "z".repeat(100))));
        let rows = flat(&app.take_unflushed_lines(40));
        let joined = rows.join("");
        assert_eq!(joined.matches('q').count(), 100, "prompt intact: {rows:?}");
        assert_eq!(joined.matches('z').count(), 100, "notice intact: {rows:?}");
        // Only the wrapped content rows — the banner's fixed-width art can
        // exceed very narrow widths (the paint-time clip covers it).
        assert!(rows
            .iter()
            .filter(|r| r.contains('q') || r.contains('z'))
            .all(|r| r.chars().count() <= 40));
        let user_rows: Vec<&String> = rows.iter().filter(|r| r.contains('q')).collect();
        assert!(user_rows.len() >= 3 && user_rows.iter().all(|r| r.contains('▌')));
    }

    /// Streamed live text WRAPS to the width — a long line must not be cut
    /// at the right edge while it streams.
    #[tokio::test]
    async fn live_text_wraps_to_width() {
        let mut app = mk();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.op.turn_mut().unwrap().stream.live = "y".repeat(100);
        let text = flat(&app.live_lines_capped(42, usize::MAX));
        assert_eq!(
            text.join("").matches('y').count(),
            100,
            "no streamed column lost: {text:?}"
        );
        // Only the streamed rows are wrapped; the fish/working lines are
        // sized by their own rules.
        assert!(text
            .iter()
            .filter(|l| l.contains('y'))
            .all(|l| l.chars().count() <= 42));
    }

    // ── flush watermark (inline surface) ──

    /// A streamed reply commits one block per paragraph; only the first one
    /// carries the reply marker, exactly as the replayed single block does.
    #[tokio::test]
    async fn a_reply_is_marked_once_however_it_was_committed() {
        let mut app = mk();
        app.commit(Block::User("hi".into()));
        app.commit(Block::Assistant("first paragraph".into()));
        app.commit(Block::Assistant("second paragraph".into()));
        app.commit(Block::Tool {
            tool: "bash".into(),
            args: "ls".into(),
            output: String::new(),
            is_error: false,
            duration: None,
            seq: 0,
        });
        app.commit(Block::Assistant("after the tool".into()));
        let rows = flat(&app.take_unflushed_lines(80));
        assert!(rows.contains(&"● first paragraph".to_string()));
        assert!(rows.contains(&"  second paragraph".to_string()));
        assert!(rows.contains(&"● after the tool".to_string()));
        // The resize replay re-renders the same blocks the same way.
        let replay = flat(&app.recent_committed_lines(80, 100));
        // (The settled tool row leads with a dot too; it is not a reply.)
        let replies = replay
            .iter()
            .filter(|r| r.starts_with('●') && !r.starts_with("● Ran"));
        assert_eq!(replies.count(), 2);
    }

    /// Each block flushes exactly once; `/clear` re-flushes the banner so the
    /// fresh session is delimited in the terminal's scrollback.
    #[tokio::test]
    async fn unflushed_lines_drain_once_and_reset_on_clear() {
        let mut app = mk();
        app.commit(Block::Raw("first note".into()));
        let text: String = flat(&app.take_unflushed_lines(80)).join("\n");
        assert!(
            text.contains("Sakana Code") && text.contains("first note"),
            "banner + note flush together"
        );

        // Drained: nothing new to flush.
        assert!(app.take_unflushed_lines(80).is_empty());

        // A new commit flushes ONLY itself.
        app.commit(Block::Raw("second note".into()));
        let text: String = flat(&app.take_unflushed_lines(80)).join("\n");
        assert!(text.contains("second note") && !text.contains("first note"));

        // `/clear` resets the watermark: the banner re-flushes.
        app.reset_transcript();
        let text: String = flat(&app.take_unflushed_lines(80)).join("\n");
        assert!(!text.contains("second note"));
        assert!(!text.trim().is_empty(), "banner re-flushed after /clear");
    }

    /// User lines carry the brand gutter bar on every line.
    #[tokio::test]
    async fn user_lines_carry_the_gutter_bar() {
        let mut app = mk();
        app.commit(Block::User("first\nsecond".into()));
        let text: Vec<String> = app
            .take_unflushed_lines(80)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let user_lines: Vec<&String> = text.iter().filter(|l| l.contains("▌")).collect();
        assert_eq!(user_lines.len(), 2, "both lines carry the bar");
        assert!(user_lines[0].starts_with("▌ first"));
        assert!(user_lines[1].starts_with("▌ second"));
    }

    /// The prompt rows of `lines` as `(text, color, bold)` spans, without
    /// the gutter bar.
    fn prompt_rows(lines: &[Line]) -> Vec<Vec<(String, Option<Color>, bool)>> {
        lines
            .iter()
            .filter(|line| line.spans.first().is_some_and(|s| s.content == "▌ "))
            .map(|line| {
                line.spans[1..]
                    .iter()
                    .filter(|span| !span.content.is_empty())
                    .map(|span| {
                        let bold = span.style.add_modifier.contains(Modifier::BOLD);
                        (span.content.to_string(), span.style.fg, bold)
                    })
                    .collect()
            })
            .collect()
    }

    /// A prompt sent as a registered command keeps its name marked in the
    /// transcript, as bold as the rest of the line. The name stays marked
    /// after the session's commands change, on a resize replay too.
    #[tokio::test]
    async fn a_submitted_command_marks_its_name() {
        let mut app = mk();
        app.set_ext_cmds(vec![middleware_command("deploy")]);
        typ(&mut app, "/deploy now");
        app.on_term_event(k(crossterm::event::KeyCode::Enter));
        let (ink, skill) = (Some(theme::ink()), Some(theme::skill()));
        let marked = vec![vec![
            ("/deploy".to_string(), skill, true),
            (" now".to_string(), ink, true),
        ]];
        assert_eq!(prompt_rows(&app.take_unflushed_lines(80)), marked);
        app.set_ext_cmds(Vec::new());
        assert_eq!(prompt_rows(&app.recent_committed_lines(80, 100)), marked);

        for text in ["/model fugu", "/nope now", "run /deploy"] {
            app.commit(Block::User(text.into()));
            assert_eq!(
                prompt_rows(&app.take_unflushed_lines(80)),
                [[(text.to_string(), ink, true)]]
            );
        }
    }

    /// A name longer than a row is marked on every row it wraps over, and
    /// nothing after it is: not the arguments, not a later line that begins
    /// with the same name.
    #[tokio::test]
    async fn a_wrapped_command_marks_its_name_on_every_row() {
        let mut app = mk();
        app.commit(Block::Command(
            "/poteto-mode 日本語 fix it\n/poteto-mode".into(),
        ));
        let (ink, skill) = (Some(theme::ink()), Some(theme::skill()));
        let run = |text: &str, fg| (text.to_string(), fg, true);
        assert_eq!(
            prompt_rows(&app.take_unflushed_lines(10)),
            [
                vec![run("/poteto-", skill)],
                vec![run("mode", skill), run(" 日", ink)],
                vec![run("本語 fix", ink)],
                vec![run(" it", ink)],
                vec![run("/poteto-", ink)],
                vec![run("mode", ink)],
            ]
        );
    }

    fn read(path: &str, output: &str, seq: usize) -> Block {
        Block::Tool {
            tool: "read_file".into(),
            args: serde_json::json!({ "path": path }).to_string(),
            output: output.into(),
            is_error: false,
            duration: Some(Duration::from_millis(100)),
            seq,
        }
    }

    /// A row names its file relative to the workspace and cuts a long path on
    /// the left, so the filename stays; the open call keeps the path as sent.
    #[test]
    fn a_row_shows_a_workspace_relative_path_and_keeps_the_filename() {
        let cwd = Path::new("/home/user/PerceptLens/.worktrees/gl-improvement");
        let card = |tool: &str, args: &str, width, detail| {
            let rows = tool_card(tool, args, None, CardStatus::Ok, None, width, detail, cwd);
            flat(&rows).join("\n")
        };
        let inside = r#"{"path":"/home/user/PerceptLens/.worktrees/gl-improvement/.scratch/ly-nine/experiment.py"}"#;
        assert_eq!(
            card("read_file", inside, 80, Detail::Row),
            "● Read  .scratch/ly-nine/experiment.py"
        );
        // Outside the workspace the path stays absolute, cut once.
        let outside = r#"{"path":"/home/user/work/alpha/src/components/widgets/panels/settings/advanced/network/proxy/configuration_form.rs"}"#;
        assert_eq!(
            card("read_file", outside, 60, Detail::Row),
            "● Read  …/advanced/network/proxy/configuration_form.rs"
        );
        let windows =
            r#"{"path":"C:\\Users\\dev\\alpha\\src\\components\\very_long_component_name.rs"}"#;
        assert_eq!(
            card("read_file", windows, 50, Detail::Row),
            "● Read  …\\components\\very_long_component_name.rs"
        );

        let edit = r#"{"file_path":"/home/user/PerceptLens/.worktrees/gl-improvement/src/main.rs","old_string":"a","new_string":"b"}"#;
        assert!(card("edit_file", edit, 80, Detail::Row).starts_with("● Edited  src/main.rs\n"));
        assert!(card("edit_file", edit, 80, Detail::Open)
            .contains("/home/user/PerceptLens/.worktrees/gl-improvement/src/main.rs"));
        // What the header says after the path stays after the cut.
        let every = r#"{"file_path":"/elsewhere/deeply/nested/dir/src/main.rs","old_string":"a","new_string":"b","replace_all":true}"#;
        assert!(card("edit_file", every, 44, Detail::Row)
            .starts_with("● Edited  …/src/main.rs (every occurrence)\n"));
    }

    /// Only a file path is cut on the left: a URL keeps its host, as any
    /// other input keeps its start.
    #[test]
    fn an_input_that_is_not_a_path_is_cut_on_the_right() {
        let args = r#"{"url":"https://docs.rs/tokio/latest/tokio/sync/struct.Semaphore.html#method.acquire_many_owned"}"#;
        let rows = tool_card(
            "fetch",
            args,
            None,
            CardStatus::Ok,
            None,
            50,
            Detail::Row,
            Path::new("/w"),
        );
        assert_eq!(
            flat(&rows),
            ["● fetch  https://docs.rs/tokio/latest/tokio/sync/…"]
        );
    }

    /// Consecutive successful `read_file` calls are one transcript row and
    /// stay separate calls in the Ctrl+O view.
    #[tokio::test]
    async fn consecutive_reads_share_a_row_and_stay_separate_calls() {
        use super::super::tool::tool_items;

        let mut app = mk();
        let file = |name: &str| app.cwd().join(name).to_string_lossy().into_owned();
        let (a, b) = (file("src/a.rs"), file("src/b.rs"));
        let same_name = [file("src/tui/mod.rs"), file("src/app/mod.rs")];
        let spaced = [file("a  b.rs"), file("a b.rs")];

        app.commit(Block::User("inspect both files".into()));
        let _ = app.take_unflushed_lines(80);
        // Blank lines are lines of the file.
        app.commit(read(&a, "line 1\n\nline 3", 0));
        app.commit(read(
            &b,
            "[read_file: lines 4-5; end of file]\nline 4\nline 5",
            1,
        ));
        assert_eq!(
            flat(&app.take_unflushed_lines(80)),
            ["", "● Read  2 files (a.rs, b.rs)  5 lines"]
        );
        let items = tool_items(&app.transcript, &app.op);
        assert_eq!(items.iter().filter(|item| item.is_call()).count(), 2);

        // One file read in pages is that file, not as many files.
        app.commit(Block::User("page through it".into()));
        app.commit(read(
            &a,
            "[read_file: lines 1-2; continue with offset 3]\none\ntwo",
            2,
        ));
        app.commit(read(&a, "[read_file: lines 3-3; end of file]\nthree", 3));
        let flushed = flat(&app.take_unflushed_lines(80));
        assert_eq!(flushed.last().unwrap(), "● Read  src/a.rs  3 lines");

        // Files of one name say their directory, and names that differ only
        // in their spaces are still two files.
        app.commit(Block::User("the rest".into()));
        for (seq, path) in same_name.iter().chain(&spaced).enumerate() {
            app.commit(read(path, "one", 4 + seq));
        }
        let flushed = flat(&app.take_unflushed_lines(80));
        assert_eq!(
            flushed.last().unwrap(),
            "● Read  4 files (tui/mod.rs, app/mod.rs, a b.rs, a b.rs)  4 lines"
        );
    }

    /// A flushed row is the terminal's, so a running turn keeps its latest
    /// reads in the live region: a read that follows joins their row however
    /// many frames were drawn in between.
    #[tokio::test]
    async fn a_running_turn_holds_its_reads_until_the_run_ends() {
        let mut app = mk();
        let file = |name: &str| app.cwd().join(name).to_string_lossy().into_owned();
        let (a, b) = (file("a.rs"), file("b.rs"));
        let _ = app.take_unflushed_lines(80);
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        let read_file = |app: &mut App, id: &str, path: &str| {
            app.on_core_event(ev(
                "s",
                EventMsg::ToolCallBegin {
                    call_id: id.into(),
                    tool: "read_file".into(),
                    args: serde_json::json!({ "path": path }).to_string(),
                },
            ));
            app.on_core_event(ev(
                "s",
                EventMsg::ToolCallEnd {
                    call_id: id.into(),
                    output: "one\ntwo".into(),
                    exit_code: Some(0),
                    images: Vec::new(),
                },
            ));
        };

        read_file(&mut app, "c1", &a);
        assert!(app.take_unflushed_lines(80).is_empty());
        let live = flat(&app.live_lines_capped(80, usize::MAX));
        assert!(live[1].starts_with("● Read  a.rs  2 lines"), "{live:#?}");

        read_file(&mut app, "c2", &b);
        assert!(app.take_unflushed_lines(80).is_empty());
        let live = flat(&app.live_lines_capped(80, usize::MAX));
        assert_eq!(live[1], "● Read  2 files (a.rs, b.rs)  4 lines");

        // Anything else ends the run, and the row flushes ahead of it.
        app.commit(Block::Raw("note".into()));
        let flushed = flat(&app.take_unflushed_lines(80));
        assert_eq!(flushed[1], "● Read  2 files (a.rs, b.rs)  4 lines");
        assert!(!flat(&app.live_lines_capped(80, usize::MAX)).contains(&flushed[1]));
    }

    // ── /verbosity ──

    /// An app in a running turn at `verbosity`, its banner flushed.
    fn mk_turn(verbosity: Verbosity) -> App {
        let mut app = mk();
        app.transcript.set_verbosity(verbosity);
        let _ = app.take_unflushed_lines(80);
        app.on_core_event(ev("s", EventMsg::TurnStarted));
        app
    }

    fn begin(app: &mut App, id: &str, tool: &str, args: Value) {
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallBegin {
                call_id: id.into(),
                tool: tool.into(),
                args: args.to_string(),
            },
        ));
    }

    fn end(app: &mut App, id: &str, output: &str, exit_code: i32) {
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: id.into(),
                output: output.into(),
                exit_code: Some(exit_code),
                images: Vec::new(),
            },
        ));
    }

    /// A command that ran to its end. Its result names the time it took, so
    /// the row does too.
    fn run_command(app: &mut App, command: &str, exit_code: i32) {
        begin(
            app,
            command,
            "bash",
            serde_json::json!({ "command": command }),
        );
        let output = format!("exit code {exit_code}\nelapsed 1.0s\nfirst\nlast");
        end(app, command, &output, exit_code);
    }

    fn read_file(app: &mut App, path: &str) {
        begin(app, path, "read_file", serde_json::json!({ "path": path }));
        end(app, path, "one\ntwo", 0);
    }

    fn begin_edit(app: &mut App, id: &str) {
        let args = serde_json::json!({
            "file_path": "src/a.rs",
            "old_string": "old",
            "new_string": "new\nmore",
        });
        begin(app, id, "edit_file", args);
    }

    fn reply(app: &mut App, text: &str) {
        let text = text.to_owned();
        app.on_core_event(ev(
            "s",
            EventMsg::AgentMessage {
                text,
                response_id: None,
            },
        ));
    }

    /// Text rows with the call durations cut off, which differ per run.
    fn rows(lines: &[Line]) -> Vec<String> {
        flat(lines)
            .into_iter()
            .filter(|row| !row.trim().is_empty())
            .map(|row| match row.rsplit_once("  ") {
                Some((row, time)) if time.ends_with('s') && time.starts_with(['<', '0']) => {
                    row.to_owned()
                }
                _ => row,
            })
            .collect()
    }

    /// The rows the live region shows for calls, above the fish.
    fn live_rows(app: &App) -> Vec<String> {
        let lines = app.live_lines_capped(80, usize::MAX);
        rows(&lines[..lines.len() - 3])
    }

    /// Quiet counts the calls between two replies on one row, and prints it
    /// once, when the run ends.
    #[tokio::test]
    async fn quiet_puts_calls_in_a_row_on_one_row() {
        let mut app = mk_turn(Verbosity::Quiet);
        read_file(&mut app, "a.rs");
        run_command(&mut app, "cargo build", 0);
        read_file(&mut app, "b.rs");
        app.commit(Block::WebSearch {
            action: None,
            failed: false,
            duration: None,
        });
        begin(&mut app, "d", "deploy", serde_json::json!({}));
        end(&mut app, "d", "done", 0);
        let run = ["● 5 tool calls  Read 2, Ran 1, Web search 1, deploy 1"];
        assert!(app.take_unflushed_lines(80).is_empty(), "the run is open");
        assert_eq!(live_rows(&app), run);

        reply(&mut app, "All done.");
        let printed = app.take_unflushed_lines(80);
        assert_eq!(flat(&printed)[1], run[0], "no duration");
        let printed = rows(&printed);
        assert_eq!(printed, [run[0], "● All done."]);
        assert!(live_rows(&app).is_empty());
        // A width change prints the same rows again.
        let replayed = rows(&app.recent_committed_lines(80, 1_000));
        assert!(replayed.ends_with(&printed), "{replayed:#?}");
    }

    /// One call says what it did, and reads alone keep the row that names
    /// their files.
    #[tokio::test]
    async fn quiet_names_a_single_call_and_a_run_of_reads() {
        let mut app = mk_turn(Verbosity::Quiet);
        run_command(&mut app, "cargo build", 0);
        app.commit(Block::WebSearch {
            action: None,
            failed: true,
            duration: None,
        });
        reply(&mut app, "Built.");
        read_file(&mut app, "a.rs");
        read_file(&mut app, "b.rs");
        reply(&mut app, "Read.");
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            [
                "● Ran  cargo build",
                "● Web search  failed",
                "● Built.",
                "● Read  2 files (a.rs, b.rs)  4 lines",
                "● Read.",
            ]
        );
    }

    /// Changed files and failures stay in sight: each has its own row, and
    /// ends the run. An exit code says enough; any other failure keeps its
    /// text.
    #[tokio::test]
    async fn quiet_keeps_edits_and_failures_on_their_own_rows() {
        let mut app = mk_turn(Verbosity::Quiet);
        run_command(&mut app, "ls", 0);
        run_command(&mut app, "pwd", 0);
        begin_edit(&mut app, "e");
        assert_eq!(
            live_rows(&app),
            ["● 2 tool calls  Ran 2", "○ Edited  src/a.rs"]
        );
        end(&mut app, "e", "edited", 0);
        run_command(&mut app, "cargo test", 101);
        begin(
            &mut app,
            "t",
            "bash",
            serde_json::json!({ "command": "sleep 9" }),
        );
        end(&mut app, "t", "command timed out after 5s", 1);
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            [
                "● 2 tool calls  Ran 2",
                "● Edited  src/a.rs",
                "● Ran  exit code 101  cargo test",
                "● Ran  failed  sleep 9",
                "│ command timed out after 5s",
            ]
        );
    }

    /// A finished call with no exit code.
    fn finish(app: &mut App, tool: &str, args: Value, output: &str) {
        begin(app, tool, tool, args);
        app.on_core_event(ev(
            "s",
            EventMsg::ToolCallEnd {
                call_id: tool.into(),
                output: output.into(),
                exit_code: None,
                images: Vec::new(),
            },
        ));
    }

    /// A call held back for approval reads as failed. It keeps its own row and
    /// its text, so it does not pass for one that ran.
    #[tokio::test]
    async fn quiet_shows_calls_that_need_approval() {
        let mut app = mk_turn(Verbosity::Quiet);
        let held = "tool call requires approval by middleware @x/guard: pushes";
        run_command(&mut app, "ls", 0);
        let push = serde_json::json!({ "command": "git push --force" });
        finish(&mut app, "bash", push, held);
        run_command(&mut app, "pwd", 0);
        finish(&mut app, "deploy", serde_json::json!({}), held);
        let write = serde_json::json!({ "path": "a.rs", "content": "" });
        finish(&mut app, "write_file", write, held);
        let edit = serde_json::json!({"file_path": "b.rs", "old_string": "a", "new_string": "b"});
        finish(&mut app, "edit_file", edit, held);
        read_file(&mut app, "c.rs");
        finish(
            &mut app,
            "read_file",
            serde_json::json!({ "path": "d.rs" }),
            held,
        );
        let text = format!("│ {held}");
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            [
                "● Ran  ls",
                "● Ran  failed  git push --force",
                &text,
                "● Ran  pwd",
                "● deploy  failed  {}",
                &text,
                "● Wrote  failed  a.rs",
                &text,
                "● Edited  failed  b.rs",
                &text,
                "● Read  c.rs  2 lines",
                "● Read  failed  d.rs",
                &text,
            ]
        );
    }

    /// In normal too, a call held back for approval reads as failed: no diff of
    /// an edit that never happened, and no place among the files that were read.
    #[tokio::test]
    async fn normal_shows_calls_that_need_approval() {
        let mut app = mk_turn(Verbosity::Normal);
        let held = "tool call requires approval by middleware @x/guard: deletes";
        let input = "*** Begin Patch\n*** Delete File: src/old.py\n*** End Patch";
        let delete = serde_json::json!({ "input": input });
        finish(&mut app, "apply_patch", delete, held);
        let edit = serde_json::json!({"file_path": "b.rs", "old_string": "a", "new_string": "b"});
        finish(&mut app, "edit_file", edit, held);
        let push = serde_json::json!({ "command": "git push --force" });
        finish(&mut app, "bash", push, held);
        read_file(&mut app, "c.rs");
        let read = serde_json::json!({ "path": "d.rs" });
        finish(&mut app, "read_file", read, held);
        read_file(&mut app, "e.rs");
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        let text = format!("│ {held}");
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            [
                "● Deleted  failed  src/old.py",
                &text,
                "● Edited  failed  b.rs",
                &text,
                "● Ran  failed  git push --force",
                &text,
                "● Read  c.rs  2 lines",
                "● Read  failed  d.rs",
                &text,
                "● Read  e.rs  2 lines",
            ]
        );
    }

    /// Agents stay in sight like edits, and a wait says how each one ended.
    #[tokio::test]
    async fn quiet_keeps_agents_and_how_they_ended() {
        let mut app = mk_turn(Verbosity::Quiet);
        run_command(&mut app, "ls", 0);
        let agent = |name: &str| serde_json::json!({ "name": name, "instruction": "Run them" });
        finish(&mut app, "spawn_sub_agent", agent("tests"), "spawned");
        finish(&mut app, "run_sub_agent", agent("docs"), "All good.");
        let ids = ["tests", "docs"].map(|name| format!("{name}-0123456789abcdef"));
        let wait = serde_json::json!({ "subtask_ids": ids });
        begin(&mut app, "w", "wait_sub_tasks", wait.clone());
        let names = "tests-0123456789abcdef, docs-0123456789abcdef";
        assert_eq!(live_rows(&app), [format!("○ Wait for agents  {names}")]);
        let report = serde_json::json!({
            &ids[0]: "aborted",
            &ids[1]: "completed",
        });
        end(&mut app, "w", &report.to_string(), 0);
        run_command(&mut app, "pwd", 0);
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            [
                "● Ran  ls",
                "● Agent  tests Run them",
                "● Agent  docs Run them",
                &format!("● Wait for agents  {names}"),
                "│ completed: docs",
                "│ aborted: tests",
                "● Ran  pwd",
            ]
        );
    }

    /// Without its diff, an edit's row still says what happened to the file.
    #[tokio::test]
    async fn quiet_tells_added_deleted_and_moved_files_apart() {
        let mut app = mk_turn(Verbosity::Quiet);
        for ops in [
            "*** Add File: src/app.py\n+x",
            "*** Delete File: src/app.py",
            "*** Update File: src/app.py\n*** Move to: src/main.py\n@@\n-a\n+b",
        ] {
            let input = format!("*** Begin Patch\n{ops}\n*** End Patch");
            let args = serde_json::json!({ "input": input });
            finish(&mut app, "apply_patch", args, "Success.");
        }
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            [
                "● Added  src/app.py",
                "● Deleted  src/app.py",
                "● Edited  src/app.py → src/main.py",
            ]
        );

        // One that did not happen says so.
        let input = "*** Begin Patch\n*** Delete File: src/old.py\n*** End Patch";
        let args = serde_json::json!({ "input": input });
        let held = "tool call requires approval by middleware @x/guard";
        finish(&mut app, "apply_patch", args, held);
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            ["● Deleted  failed  src/old.py", &format!("│ {held}")]
        );

        // Normal keeps the names, and its diffs tell them apart.
        app.transcript.set_verbosity(Verbosity::Normal);
        let normal = rows(&app.recent_committed_lines(80, 1_000));
        let names: Vec<_> = normal.iter().filter(|row| row.contains("app.py")).collect();
        assert_eq!(names[0], "● Edited  src/app.py");
        assert!(!normal.iter().any(|row| row.contains('→')), "{normal:#?}");
    }

    /// Calls running at once count in the open run's row, which names the
    /// newest of them and takes the same room from the first call to the last.
    #[tokio::test]
    async fn quiet_folds_running_calls_into_the_open_run() {
        let mut app = mk_turn(Verbosity::Quiet);
        let command = |command: &str| serde_json::json!({ "command": command });
        let height = |app: &App| app.live_lines_capped(80, usize::MAX).len();
        begin(&mut app, "a", "bash", command("make a"));
        assert_eq!(live_rows(&app), ["○ Ran  make a"]);
        let open = height(&app);

        begin(&mut app, "b", "bash", command("make b"));
        assert_eq!(live_rows(&app), ["○ 2 tool calls  make b"]);
        assert_eq!(height(&app), open);
        end(&mut app, "b", "exit code 0\nelapsed 1.0s\n", 0);
        assert_eq!(live_rows(&app), ["○ 2 tool calls  make a"]);
        assert_eq!(height(&app), open);
        app.on_core_event(ev(
            "s",
            EventMsg::WebSearchCall {
                item_id: "w".into(),
                status: "searching".into(),
                action: Some(serde_json::json!({"type": "search", "query": "fugu"})),
                output_index: 0,
            },
        ));
        assert_eq!(live_rows(&app), ["○ 3 tool calls  fugu"]);
        assert_eq!(height(&app), open);
        // A failed search is a failure like any other.
        app.on_core_event(ev(
            "s",
            EventMsg::WebSearchCall {
                item_id: "w".into(),
                status: "failed".into(),
                action: None,
                output_index: 0,
            },
        ));
        assert_eq!(
            live_rows(&app),
            ["○ 2 tool calls  make a", "● Web search  failed  fugu"]
        );
        // One that fails leaves the run, which prints ahead of it.
        end(&mut app, "a", "exit code 2\nelapsed 1.0s\n", 2);
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            ["● Ran  make b", "● Ran  exit code 2  make a"]
        );
    }

    /// A new level applies to what is not printed yet, a held run included,
    /// and neither loses nor repeats a call.
    #[tokio::test]
    async fn a_new_level_applies_to_the_held_run() {
        let _env = env_guard();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("SAKANA_HOME", home.path());
        let mut app = mk_turn(Verbosity::Quiet);
        run_command(&mut app, "one", 0);
        run_command(&mut app, "two", 0);
        assert!(app.take_unflushed_lines(80).is_empty());
        app.run_slash("verbosity", "normal");
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            [
                "● Ran  one",
                "│ first",
                "│ last",
                "● Ran  two",
                "│ first",
                "│ last",
                "· Verbosity → normal",
            ]
        );

        // The printed ones are the terminal's: the next run starts after them.
        app.run_slash("verbosity", "");
        app.on_term_event(k(crossterm::event::KeyCode::Down));
        app.on_term_event(k(crossterm::event::KeyCode::Enter));
        run_command(&mut app, "three", 0);
        assert_eq!(live_rows(&app), ["● Ran  three"]);
        app.on_core_event(ev("s", EventMsg::TurnComplete));
        assert_eq!(
            rows(&app.take_unflushed_lines(80)),
            ["· Verbosity → quiet", "● Ran  three"]
        );
    }
}
