//! `/agents`: the session's sub-agents on the alternate screen, and the log
//! of the one opened.
//!
//! Like the Ctrl+O view, it takes a screen of its own while the session keeps
//! running under it. What it shows comes from the logs the agents write (see
//! [`crate::agents`]), read again every [`REFRESH`] while it is open. It only
//! watches: no key here touches an agent or the turn.

use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use sakanacode_core::protocol::EventMsg;

use super::super::toolcard::{clip_row, CardStatus, Detail, PULSE_TICKS};
use super::super::{markdown, session_picker, theme, ui, working};
use super::events::{call_failed, compacted_note, error_note};
use super::tool_view::first_line;
use super::transcript::{is_ok_read_file, tool_card, Transcript};
use super::{App, Block};
use crate::agents::{Agent, AgentLogs, Status};
use crate::textutils::clip_text;

/// How often the logs are read again.
const REFRESH: Duration = Duration::from_secs(1);
/// Columns an agent's name takes at most, its indent included.
const NAME_MAX: usize = 28;

/// Where the reader is, and what was last read.
pub(super) struct AgentsView {
    /// The reader, or `None` while it is out with [`Self::reading`].
    logs: Option<AgentLogs>,
    /// A read in progress. Long logs take a while, so it has its own thread.
    reading: Option<Receiver<(AgentLogs, Vec<Agent>)>>,
    /// When the last read ended; `None` before the first one has.
    read_at: Option<Instant>,
    agents: Vec<Agent>,
    /// The selected agent, by id: one that starts above it does not move it.
    selected: Option<String>,
    /// First list row on screen.
    top: usize,
    /// The log being read, over the list.
    open: Option<LogView>,
}

/// The reader's place in one agent's log.
struct LogView {
    id: String,
    /// First row on screen.
    top: usize,
    /// The last `top` that still fills the screen, as of the last frame.
    max_top: usize,
    /// Stay at the end as the log grows, until the reader scrolls up.
    follow: bool,
    /// Show each tool call whole rather than as a row.
    whole: bool,
    /// Rows the last frame showed, the size of a page.
    page: usize,
    /// The log's rows as last wrapped: the redraw every tick reuses them.
    wrapped: Option<Wrapped>,
}

/// A log wrapped for one width and detail.
struct Wrapped {
    key: WrapKey,
    /// The finished entries' rows.
    rows: Vec<Line<'static>>,
    /// The row each entry starts at.
    starts: Vec<usize>,
    /// The calls still running, as `(tool, args)`: their mark moves with the
    /// frame, so they are painted each time.
    running: Vec<(String, String)>,
}

/// What the rows of a log depend on.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WrapKey {
    events: usize,
    running: bool,
    width: usize,
    whole: bool,
}

impl AgentsView {
    /// Take in a read that ended, or start the next one when it is due.
    fn refresh(&mut self, cwd: &Path, session_id: &str) {
        if let Some(reading) = &self.reading {
            match reading.try_recv() {
                Ok((logs, agents)) => {
                    self.logs = Some(logs);
                    self.agents = agents;
                }
                Err(TryRecvError::Empty) => return,
                // The reader panicked. The next read starts from nothing.
                Err(TryRecvError::Disconnected) => {}
            }
            self.reading = None;
            self.read_at = Some(Instant::now());
        } else if self.read_at.is_none_or(|at| at.elapsed() >= REFRESH) {
            let mut logs = self.logs.take().unwrap_or_else(|| AgentLogs::new(cwd));
            let session_id = session_id.to_owned();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let agents = logs.list(&session_id);
                let _ = tx.send((logs, agents));
            });
            self.reading = Some(rx);
        }
    }

    /// The selected agent's place in the list, the first one's by default.
    fn current(&self) -> usize {
        let selected = self.selected.as_ref();
        self.agents
            .iter()
            .position(|agent| Some(&agent.id) == selected)
            .unwrap_or(0)
    }

    fn select(&mut self, at: usize) {
        let last = self.agents.len().saturating_sub(1);
        self.selected = self.agents.get(at.min(last)).map(|agent| agent.id.clone());
    }

    /// The `h` list rows on screen, the selected one among them.
    fn rows(&mut self, frame: u64, width: usize, h: usize) -> Vec<Line<'static>> {
        let current = self.current();
        let max_top = self.agents.len().saturating_sub(h);
        let first = (current + 1).saturating_sub(h);
        self.top = self.top.clamp(first, current.max(first)).min(max_top);
        let label = |agent: &Agent| format!("{}{}", "  ".repeat(agent.depth), agent.name);
        let name_w = self
            .agents
            .iter()
            .map(|agent| ui::cols(&label(agent)))
            .max()
            .unwrap_or(0)
            .min(NAME_MAX);
        self.agents
            .iter()
            .enumerate()
            .skip(self.top)
            .take(h)
            .map(|(at, agent)| {
                let selected = at == current;
                let name = clip_text(&label(agent), name_w);
                let pad = " ".repeat(name_w - ui::cols(&name));
                let (mark, word) = status_spans(agent.status, frame);
                let took = format!("{:>7}", elapsed(agent));
                let task = first_line(&agent.task).unwrap_or_default();
                // The time is what a watcher reads, so the task gives way.
                let used = ui::MARKER_W + 2 + name_w + 2 + ui::cols(&word.content) + 2;
                let room = width.saturating_sub(used + ui::cols(&took) + 2);
                let spans = vec![
                    ui::marker(selected),
                    mark,
                    Span::raw(" "),
                    Span::styled(format!("{name}{pad}  "), ui::name_style(selected)),
                    word,
                    Span::styled(format!("  {took}  "), Style::default().fg(theme::dim())),
                    Span::styled(
                        clip_text(&ui::printable(task), room),
                        ui::desc_style(selected),
                    ),
                ];
                clip_row(spans, width)
            })
            .collect()
    }
}

impl LogView {
    /// The `h` log rows on screen.
    fn rows(
        &mut self,
        agent: &Agent,
        frame: u64,
        width: usize,
        h: usize,
        cwd: &Path,
    ) -> Vec<Line<'static>> {
        let key = WrapKey {
            events: agent.events.len(),
            running: agent.status == Status::Running,
            width,
            whole: self.whole,
        };
        let last = self.wrapped.take_if(|wrapped| wrapped.key != key);
        let wrapped = self
            .wrapped
            .get_or_insert_with(|| wrap(&agent.events, key, cwd));
        // Every entry changed height: stay on the one being read.
        if let Some(last) = last.filter(|last| !last.same_layout(wrapped)) {
            let next = last.starts.partition_point(|start| *start <= self.top);
            let shown = next.checked_sub(1).map_or(0, |at| last.starts[at]);
            // Reads that share a row start together: the first of them.
            let entry = last.starts.partition_point(|start| *start < shown);
            self.top = wrapped.starts.get(entry).copied().unwrap_or(self.top);
        }

        let mut running = Vec::new();
        for (tool, args) in &wrapped.running {
            running.push(Line::raw(""));
            let status = CardStatus::Running(frame);
            let detail = detail(self.whole);
            running.extend(tool_card(
                tool, args, None, status, None, width, detail, cwd,
            ));
        }
        self.max_top = (wrapped.rows.len() + running.len()).saturating_sub(h);
        self.top = if self.follow {
            self.max_top
        } else {
            self.top.min(self.max_top)
        };
        self.page = h;
        wrapped
            .rows
            .iter()
            .chain(&running)
            .skip(self.top)
            .take(h)
            .map(plain)
            .collect()
    }

    fn scroll_up(&mut self, rows: usize) {
        self.top = self.top.saturating_sub(rows);
        // A log that fits the screen has nowhere to scroll to.
        self.follow &= self.max_top == 0;
    }

    /// Reaching the end follows the log again.
    fn scroll_down(&mut self, rows: usize) {
        self.top = self.top.saturating_add(rows);
        self.follow |= self.top >= self.max_top;
    }
}

impl Wrapped {
    /// Whether `other` wraps an entry to the same rows as this does.
    fn same_layout(&self, other: &Self) -> bool {
        self.key.width == other.key.width && self.key.whole == other.key.whole
    }
}

/// `line` as a cell buffer can hold it: a link by its label alone, and no
/// control characters.
fn plain(line: &Line<'_>) -> Line<'static> {
    let spans = line.spans.iter().map(|span| {
        let (label, _) = markdown::split_link(span);
        Span::styled(label.replace(char::is_control, " "), span.style)
    });
    Line::from(spans.collect::<Vec<_>>())
}

fn detail(whole: bool) -> Detail {
    if whole {
        Detail::Open
    } else {
        Detail::Row
    }
}

/// A log as the blocks the chat would show for it, and the calls still
/// without a result as `(tool, args)`.
///
/// Once the agent has ended those calls never get one, so they count as
/// failed.
fn fold(events: &[(u64, EventMsg)], running: bool) -> (Transcript, Vec<(&str, &str)>) {
    let mut blocks = Transcript::new();
    let mut open: Vec<(&str, &str, &str)> = Vec::new();
    let settle = |blocks: &mut Transcript, tool: &str, args: &str, output: &str, is_error| {
        let seq = blocks.next_call_seq();
        blocks.commit(Block::Tool {
            tool: tool.to_owned(),
            args: args.to_owned(),
            output: output.to_owned(),
            is_error,
            duration: None,
            seq,
        });
    };
    for (_, msg) in events {
        match msg {
            EventMsg::UserMessage(input) => blocks.commit(Block::User(input.text().to_owned())),
            EventMsg::AgentMessage { text, .. } => blocks.commit(Block::Assistant(text.clone())),
            EventMsg::ToolCallBegin {
                call_id,
                tool,
                args,
            } => open.push((call_id, tool, args)),
            EventMsg::ToolCallEnd {
                call_id,
                output,
                exit_code,
                ..
            } => {
                if let Some(at) = open.iter().position(|(id, ..)| id == call_id) {
                    let (_, tool, args) = open.remove(at);
                    let is_error = call_failed(output, *exit_code);
                    settle(&mut blocks, tool, args, output, is_error);
                }
            }
            EventMsg::WebSearchCall { status, action, .. } => blocks.commit(Block::WebSearch {
                action: action.clone(),
                failed: status == "failed",
                duration: None,
            }),
            EventMsg::Error {
                message,
                error_code,
                params,
            } => blocks.commit(Block::Stopped(error_note(message, error_code, params))),
            EventMsg::Compacted {
                tokens_before,
                tokens_after,
            } => blocks.commit(Block::Raw(compacted_note(*tokens_before, *tokens_after))),
            _ => {}
        }
    }
    let mut live = Vec::new();
    for (_, tool, args) in open {
        if running {
            live.push((tool, args));
        } else {
            let output = "the agent ended before a result";
            settle(&mut blocks, tool, args, output, true);
        }
    }
    (blocks, live)
}

/// Wrap a log: its finished entries as the chat paints them at its `normal`
/// verbosity, or with every tool call whole.
fn wrap(events: &[(u64, EventMsg)], key: WrapKey, cwd: &Path) -> Wrapped {
    let (log, open) = fold(events, key.running);
    let blocks = log.blocks();
    let mut rows = Vec::new();
    let mut starts = Vec::new();
    // The first block is the banner every transcript opens with.
    let mut at = 1;
    while at < blocks.len() {
        let mut next = at + 1;
        match &blocks[at] {
            Block::Tool {
                tool,
                args,
                output,
                is_error,
                ..
            } if key.whole => {
                let status = if *is_error {
                    CardStatus::Error
                } else {
                    CardStatus::Ok
                };
                starts.push(rows.len());
                rows.push(Line::raw(""));
                rows.extend(tool_card(
                    tool,
                    args,
                    Some(output),
                    status,
                    None,
                    key.width,
                    Detail::Open,
                    cwd,
                ));
            }
            block => {
                // The chat paints a run of reads as one row.
                if is_ok_read_file(block) {
                    next = at
                        + blocks[at..]
                            .iter()
                            .take_while(|b| is_ok_read_file(b))
                            .count();
                }
                starts.resize(next - 1, rows.len());
                rows.extend(log.lines(at, next, key.width as u16, &[], cwd));
            }
        }
        at = next;
    }
    let running = open
        .into_iter()
        .map(|(tool, args)| (tool.to_owned(), args.to_owned()))
        .collect();
    Wrapped {
        key,
        rows,
        starts,
        running,
    }
}

/// An agent's status as its mark and its word, padded to one width.
fn status_spans(status: Status, frame: u64) -> (Span<'static>, Span<'static>) {
    let (mark, word, color) = match status {
        Status::Running if (frame / PULSE_TICKS).is_multiple_of(2) => {
            (theme::glyph::CALL, "running", theme::ink())
        }
        Status::Running => (theme::glyph::CALL, "running", theme::dim()),
        Status::Done => (theme::glyph::OK, "done   ", theme::success()),
        Status::Stopped => (theme::glyph::FAIL, "stopped", theme::error()),
    };
    (
        Span::styled(mark, Style::default().fg(color)),
        Span::styled(word, Style::default().fg(theme::muted())),
    )
}

/// How long an agent has run, or took to reply. Empty for a stopped one: its
/// log does not say when that was.
fn elapsed(agent: &Agent) -> String {
    let until = match agent.status {
        Status::Running => session_picker::now_millis(),
        Status::Done => agent.updated_ms,
        Status::Stopped => return String::new(),
    };
    working::fmt_elapsed(until.saturating_sub(agent.started_ms) / 1000)
}

/// `N agents · M running`, after a heading.
fn counts(agents: &[Agent]) -> String {
    let noun = if agents.len() == 1 { "agent" } else { "agents" };
    let dot = theme::glyph::DOT;
    let mut text = format!("  {dot}  {} {noun}", agents.len());
    let running = agents
        .iter()
        .filter(|agent| agent.status == Status::Running)
        .count();
    if running > 0 {
        text.push_str(&format!(" {dot} {running} running"));
    }
    text
}

impl App {
    /// `/agents`: open the view on the list.
    pub(super) fn open_agents_view(&mut self) {
        let mut view = AgentsView {
            logs: None,
            reading: None,
            read_at: None,
            agents: Vec::new(),
            selected: None,
            top: 0,
            open: None,
        };
        view.refresh(&self.cwd, &self.session_id);
        self.agents_view = Some(view);
    }

    /// Keep the open view's agents up to date.
    pub(super) fn tick_agents_view(&mut self) {
        if let Some(view) = &mut self.agents_view {
            view.refresh(&self.cwd, &self.session_id);
        }
    }

    /// The view owns the keyboard while it is open. Esc, q and Ctrl+C go
    /// back one step: from a log to the list, from the list to the chat.
    pub(super) fn on_agents_view_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let back = matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
            || (ctrl && key.code == KeyCode::Char('c'));
        let Some(view) = &mut self.agents_view else {
            return;
        };
        if let Some(log) = &mut view.open {
            let page = log.page.saturating_sub(1).max(1);
            match key.code {
                _ if back => view.open = None,
                KeyCode::Up => log.scroll_up(1),
                KeyCode::Down => log.scroll_down(1),
                KeyCode::PageUp => log.scroll_up(page),
                KeyCode::PageDown => log.scroll_down(page),
                KeyCode::Home => log.scroll_up(usize::MAX),
                KeyCode::End => log.follow = true,
                KeyCode::Enter => log.whole = !log.whole,
                // The key a shortened call's row names.
                KeyCode::Char('o') if ctrl => log.whole = !log.whole,
                _ => {}
            }
            return;
        }
        let current = view.current();
        match key.code {
            _ if back => self.agents_view = None,
            KeyCode::Up => view.select(current.saturating_sub(1)),
            KeyCode::Down => view.select(current + 1),
            KeyCode::Home => view.select(0),
            KeyCode::End => view.select(usize::MAX),
            KeyCode::Enter => {
                view.select(current);
                view.open = view.selected.clone().map(|id| LogView {
                    id,
                    top: 0,
                    max_top: 0,
                    follow: true,
                    whole: false,
                    page: 0,
                    wrapped: None,
                });
            }
            _ => {}
        }
    }

    /// Paint the view over the whole screen: a heading, the list or the open
    /// log, the keys.
    pub(super) fn render_agents_view(&mut self, area: Rect, buf: &mut Buffer) {
        let Some(view) = &mut self.agents_view else {
            return;
        };
        let width = area.width as usize;
        let hints = match &view.open {
            Some(log) => ui::hints(
                &[
                    ("↑↓", "scroll"),
                    ("pgup/pgdn", "page"),
                    ("end", "latest"),
                    ("enter", if log.whole { "short" } else { "full output" }),
                    ("esc", "back to list"),
                ],
                width,
            ),
            None => ui::hints(
                &[
                    ("↑↓", "select"),
                    ("enter", "open log"),
                    ("esc", "back to chat"),
                ],
                width,
            ),
        };
        let chunks = Layout::vertical([
            Constraint::Length(1), // blank
            Constraint::Length(1), // heading
            Constraint::Length(1), // blank
            Constraint::Min(1),    // the list or the log
            Constraint::Length(1), // blank
            Constraint::Length(hints.len() as u16),
        ])
        .split(area);
        let h = chunks[3].height as usize;
        let dim = Style::default().fg(theme::dim());

        let opened = view.open.as_mut().and_then(|log| {
            let agent = view.agents.iter().find(|agent| agent.id == log.id)?;
            Some((log, agent))
        });
        let (heading, rows) = match opened {
            Some((log, agent)) => {
                let (mark, word) = status_spans(agent.status, self.anim_frame);
                let mut heading = ui::heading(&agent.name);
                let took = elapsed(agent);
                heading.spans.extend([
                    Span::raw("  "),
                    mark,
                    Span::raw(" "),
                    Span::styled(word.content.trim_end().to_owned(), word.style),
                ]);
                if !took.is_empty() {
                    let took = format!(" {} {took}", theme::glyph::DOT);
                    heading.spans.push(Span::styled(took, dim));
                }
                let rows = log.rows(agent, self.anim_frame, width, h, &self.cwd);
                (heading, rows)
            }
            None if view.agents.is_empty() => {
                let empty = match view.read_at {
                    None => "reading the agents' logs",
                    Some(_) => "no agents in this session yet",
                };
                (ui::heading("Agents"), vec![ui::caption(empty.to_owned())])
            }
            None => {
                let mut heading = ui::heading("Agents");
                heading.spans.push(Span::styled(counts(&view.agents), dim));
                (heading, view.rows(self.anim_frame, width, h))
            }
        };
        Paragraph::new(heading).render(chunks[1], buf);
        Paragraph::new(rows).render(chunks[3], buf);
        Paragraph::new(hints).render(chunks[5], buf);
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{ctrl, mk_in, typ};
    use super::*;
    use crate::agents::fixture::{end, hold, release, seed_agent, spawned, start};
    use crate::sessions::fixture::{message_at, write};
    use crossterm::event::Event as CtEvent;

    const REVIEWER: &str = "reviewer-00000000000000aa";
    const TESTER: &str = "tester-00000000000000bb";

    fn screen(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        app.render_full_screen(area, &mut buf);
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn row<'a>(rows: &'a [String], text: &str) -> &'a str {
        rows.iter()
            .find(|row| row.contains(text))
            .unwrap_or_else(|| panic!("no {text:?} in {rows:#?}"))
    }

    fn press(app: &mut App, code: KeyCode) {
        app.on_term_event(CtEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    /// Wait for the read in progress.
    fn settle(app: &mut App) {
        while app.agents_view.as_ref().unwrap().reading.is_some() {
            std::thread::sleep(Duration::from_millis(1));
            app.on_tick();
        }
    }

    /// Read the logs again now.
    fn refresh(app: &mut App) {
        settle(app);
        app.agents_view.as_mut().unwrap().read_at = None;
        app.on_tick();
        settle(app);
    }

    /// A `bash` call the agent makes.
    fn bash(id: &str, command: &str) -> String {
        crate::sessions::fixture::calls(
            "",
            id,
            "bash",
            &serde_json::json!({ "command": command }).to_string(),
        )
    }

    fn reviewer_log(steps: usize) -> Vec<String> {
        let mut lines = vec![
            message_at(12, "system", "p"),
            message_at(12, "user", "review the auth changes"),
        ];
        lines.extend((0..steps).map(|i| message_at(13, "assistant", &format!("step {i} done"))));
        lines
    }

    /// An app whose session spawned a reviewer and a tester.
    fn session(cwd: &Path) -> App {
        let app = mk_in(cwd.to_owned());
        let lines = [
            message_at(1, "user", "go"),
            start(
                10,
                "c1",
                "spawn_sub_agent",
                "reviewer",
                "review the auth changes",
            ),
            end(11, "c1", &spawned(REVIEWER)),
            start(10, "c2", "spawn_sub_agent", "tester", "run the tests"),
            end(11, "c2", &spawned(TESTER)),
        ];
        write(cwd, &app.session_id, &lines);
        seed_agent(cwd, REVIEWER, &reviewer_log(1));
        seed_agent(
            cwd,
            TESTER,
            &[
                message_at(12, "system", "p"),
                message_at(12, "user", "run the tests"),
            ],
        );
        app
    }

    fn open(app: &mut App) {
        typ(app, "/agents");
        press(app, KeyCode::Enter);
        assert!(app.full_screen_open());
        settle(app);
    }

    /// `/agents` lists each agent with its status and task, and a refresh
    /// says when a running one ended.
    #[tokio::test]
    async fn lists_the_agents_and_how_they_are_doing() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session(dir.path());
        let held = hold(dir.path(), REVIEWER);
        open(&mut app);

        let rows = screen(&mut app, 80, 12);
        assert!(row(&rows, "Agents").contains("2 agents · 1 running"));
        let reviewer = row(&rows, "reviewer");
        assert!(reviewer.contains("><> ") && reviewer.contains("running"));
        assert!(reviewer.contains("review the auth changes"), "{reviewer}");
        let tester = row(&rows, "tester");
        assert!(tester.contains("stopped") && !tester.contains("0s"));

        release(dir.path(), REVIEWER, held);
        refresh(&mut app);
        let rows = screen(&mut app, 80, 12);
        assert!(row(&rows, "reviewer").contains("done"));
        assert!(!row(&rows, "Agents").contains("running"));
    }

    /// Enter opens the selected agent's log: its task, what it said and its
    /// calls, one still running included. Esc goes back one step at a time.
    #[tokio::test]
    async fn opens_the_log_of_the_selected_agent() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session(dir.path());
        let _held = hold(dir.path(), TESTER);
        let output: String = (0..9).map(|i| format!("line {i}\n")).collect();
        seed_agent(
            dir.path(),
            TESTER,
            &[
                message_at(12, "system", "p"),
                message_at(12, "user", "run the tests"),
                message_at(13, "assistant", "Starting with the unit tests."),
                bash("t1", "cargo test"),
                end(14, "t1", &output),
                bash("t2", "cargo clippy"),
            ],
        );
        open(&mut app);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);

        let rows = screen(&mut app, 80, 30);
        assert!(row(&rows, "tester").contains("running"));
        for text in ["run the tests", "Starting with", "cargo test", "line 8"] {
            row(&rows, text);
        }
        assert!(row(&rows, "cargo clippy").contains('○'), "still running");
        assert!(!rows.iter().any(|r| r.contains("line 0")), "windowed");
        assert!(!rows.iter().any(|r| r.contains("review the auth")));

        press(&mut app, KeyCode::Enter);
        row(&screen(&mut app, 80, 30), "line 0");

        press(&mut app, KeyCode::Esc);
        assert!(row(&screen(&mut app, 80, 12), "tester").contains("><> "));
        press(&mut app, KeyCode::Esc);
        assert!(!app.full_screen_open());
        assert!(!app.should_quit);
    }

    /// An open log stays on its newest rows as it grows, holds still once
    /// the reader scrolls up, and follows again from the end.
    #[tokio::test]
    async fn an_open_log_follows_until_scrolled_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session(dir.path());
        let _held = hold(dir.path(), REVIEWER);
        seed_agent(dir.path(), REVIEWER, &reviewer_log(20));
        open(&mut app);
        press(&mut app, KeyCode::Enter);
        row(&screen(&mut app, 60, 14), "step 19 done");

        press(&mut app, KeyCode::PageUp);
        let before = screen(&mut app, 60, 14);
        assert!(!before.iter().any(|r| r.contains("step 19 ")));
        seed_agent(dir.path(), REVIEWER, &reviewer_log(30));
        refresh(&mut app);
        let after = screen(&mut app, 60, 14);
        assert_eq!(before[3..11], after[3..11], "the place is held");

        press(&mut app, KeyCode::End);
        row(&screen(&mut app, 60, 14), "step 29 done");
        press(&mut app, KeyCode::Home);
        row(&screen(&mut app, 60, 14), "review the auth changes");
        for _ in 0..20 {
            press(&mut app, KeyCode::PageDown);
            screen(&mut app, 60, 14);
        }
        seed_agent(dir.path(), REVIEWER, &reviewer_log(40));
        refresh(&mut app);
        row(&screen(&mut app, 60, 14), "step 39 done");
    }

    /// Showing the output in full keeps the entry being read on screen, and
    /// does not send a reader who scrolled up to the end.
    #[tokio::test]
    async fn full_output_keeps_the_place() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session(dir.path());
        let mut lines = reviewer_log(0);
        for i in 0..20 {
            let output: String = (0..50).map(|n| format!("out {i}.{n}\n")).collect();
            lines.push(bash(&format!("t{i}"), &format!("command-{i:02}")));
            lines.push(end(14, &format!("t{i}"), &output));
        }
        seed_agent(dir.path(), REVIEWER, &lines);
        open(&mut app);
        press(&mut app, KeyCode::Enter);
        screen(&mut app, 60, 20);
        for _ in 0..30 {
            press(&mut app, KeyCode::Up);
        }
        let rows = screen(&mut app, 60, 20);
        let top = rows[3..]
            .iter()
            .find_map(|r| r.split_once("command-").map(|(_, n)| n[..2].to_owned()))
            .unwrap();
        // The entry at the top may show only its last rows there.
        let near = |rows: &[String]| {
            let at: usize = top.parse().unwrap();
            [at, at - 1]
                .iter()
                .any(|n| rows.iter().any(|r| r.contains(&format!("command-{n:02}"))))
        };
        app.on_term_event(ctrl('o'));
        let rows = screen(&mut app, 60, 20);
        assert!(near(&rows), "{top}: {rows:#?}");
        press(&mut app, KeyCode::Enter);
        let rows = screen(&mut app, 60, 20);
        assert!(near(&rows), "{top}: {rows:#?}");
        assert!(
            !app.agents_view
                .as_ref()
                .unwrap()
                .open
                .as_ref()
                .unwrap()
                .follow
        );
    }

    /// Reads that share a row open on the first of them, not the last.
    #[tokio::test]
    async fn full_output_opens_a_run_of_reads_on_its_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session(dir.path());
        let output: String = (0..30).map(|n| format!("text {n}\n")).collect();
        let mut lines = reviewer_log(0);
        for name in ["first.rs", "second.rs", "third.rs"] {
            let args = serde_json::json!({ "path": name }).to_string();
            lines.push(crate::sessions::fixture::calls(
                "",
                name,
                "read_file",
                &args,
            ));
            lines.push(end(14, name, &output));
        }
        lines.extend((0..30).map(|i| message_at(15, "assistant", &format!("step {i} done"))));
        seed_agent(dir.path(), REVIEWER, &lines);
        open(&mut app);
        press(&mut app, KeyCode::Enter);
        screen(&mut app, 60, 14);
        press(&mut app, KeyCode::Home);
        screen(&mut app, 60, 14);
        for _ in 0..2 {
            press(&mut app, KeyCode::Down);
        }
        let rows = screen(&mut app, 60, 14);
        assert!(rows[3..5].concat().contains("3 files"), "{rows:#?}");

        press(&mut app, KeyCode::Enter);
        let rows = screen(&mut app, 60, 14);
        assert!(rows[3..6].concat().contains("first.rs"), "{rows:#?}");
    }

    /// Links show their label once, and nothing raw reaches the terminal.
    #[tokio::test]
    async fn a_log_paints_links_and_control_characters_plainly() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session(dir.path());
        let mut lines = reviewer_log(0);
        let reply = "See [docs](https://example.org/x) or https://example.org/bare now\n\n```\n\ttabbed\n```";
        lines.push(message_at(13, "assistant", reply));
        lines.push(bash("t1", "ls"));
        lines.push(end(14, "t1", "\u{1b}[31mred\u{1b}[0m"));
        seed_agent(dir.path(), REVIEWER, &lines);
        open(&mut app);
        press(&mut app, KeyCode::Enter);
        let rows = screen(&mut app, 80, 24);
        row(&rows, "See docs or https://example.org/bare now");
        row(&rows, "tabbed");
        row(&rows, "red");
        assert!(!rows.concat().contains(char::is_control), "{rows:#?}");
    }

    /// A failed agent's log ends on the note the chat would show.
    #[tokio::test]
    async fn a_failure_reads_as_in_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session(dir.path());
        let mut lines = reviewer_log(0);
        lines.push(
            serde_json::json!({
                "type": "turn_failed", "ts": 14, "turn_id": "", "message": "no route",
                "error_code": "llm.other", "params": {},
            })
            .to_string(),
        );
        seed_agent(dir.path(), REVIEWER, &lines);
        open(&mut app);
        assert!(row(&screen(&mut app, 80, 12), "reviewer").contains("stopped"));
        press(&mut app, KeyCode::Enter);
        row(&screen(&mut app, 80, 12), "Error: no route");
    }

    /// A call that was blocked or interrupted did nothing, and its row says so
    /// as it does in the chat, short and in full.
    #[tokio::test]
    async fn a_call_that_did_not_run_reads_as_failed() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session(dir.path());
        let mut lines = reviewer_log(0);
        lines.push(bash("t1", "git push"));
        let blocked = "tool call requires approval by middleware guard: git push";
        lines.push(end(14, "t1", blocked));
        lines.push(bash("t2", "make clean"));
        lines.push(end(15, "t2", "tool call aborted"));
        seed_agent(dir.path(), REVIEWER, &lines);
        open(&mut app);
        press(&mut app, KeyCode::Enter);
        for _ in 0..2 {
            let rows = screen(&mut app, 80, 24);
            let failed = rows.iter().filter(|r| r.starts_with("● Ran  failed"));
            assert_eq!(failed.count(), 2, "{rows:#?}");
            press(&mut app, KeyCode::Enter);
        }
    }

    /// A session without agents says so, and the list fits a small screen:
    /// the selection stays in view and no row runs past the edge.
    #[tokio::test]
    async fn an_empty_and_a_crowded_list_fit() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = mk_in(dir.path().to_owned());
        open(&mut app);
        row(&screen(&mut app, 60, 10), "no agents in this session yet");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Esc);

        let mut lines = Vec::new();
        for i in 0..20 {
            let id = format!("worker_{i:02}-{i:016x}");
            let name = format!("worker_{i:02}");
            let task = "a long task ".repeat(20);
            lines.push(start(10, &id, "spawn_sub_agent", &name, &task));
            lines.push(end(11, &id, &spawned(&id)));
            seed_agent(dir.path(), &id, &[message_at(12, "user", &task)]);
        }
        write(dir.path(), &app.session_id, &lines);
        open(&mut app);
        for (at, name) in [(KeyCode::End, "worker_19"), (KeyCode::Home, "worker_00")] {
            press(&mut app, at);
            for (w, h) in [(60, 6), (24, 3), (8, 1)] {
                let rows = app.agents_view.as_mut().unwrap().rows(0, w, h);
                assert_eq!(rows.len(), h);
                assert!(rows.iter().all(|row| row.width() <= w), "{w}: {rows:?}");
                let marked = rows.iter().find(|r| r.spans[0].content.contains("><>"));
                let marked = marked.expect("the selection is on screen").to_string();
                assert!(w < 24 || marked.contains(name), "{marked}");
            }
            for (w, h) in [(60, 10), (24, 8), (8, 6), (1, 1)] {
                screen(&mut app, w, h);
            }
        }
    }

    /// The keys and pastes that reach the view leave the draft alone.
    #[tokio::test]
    async fn the_view_owns_the_input() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = session(dir.path());
        open(&mut app);
        press(&mut app, KeyCode::Char('x'));
        app.on_term_event(CtEvent::Paste("pasted".into()));
        app.on_term_event(ctrl('o'));
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.full_screen_open());
        assert!(app.composer.is_empty());
    }
}
