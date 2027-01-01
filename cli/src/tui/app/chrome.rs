//! Frame layout and painting: transcript area, palette, composer, status.
//!
//! Painting is Buffer-based at the core so BOTH surfaces share it: the
//! alt-screen path renders through a ratatui `Frame`, and the inline surface
//! renders the same widgets into a bare `Buffer` it then diffs itself.

use std::ops::Range;
use std::path::Path;

use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WidgetBlock, Borders, Paragraph, Widget};

use super::super::{theme, ui};
use super::modes::mode_status;
use super::slash;
use super::App;
use crate::update::Status;

/// Composer text rows on screen at once; a longer prompt scrolls.
const COMPOSER_MAX_ROWS: usize = 10;

/// Slash palette rows on screen at once, the count of the rest included; a
/// longer list follows the selection.
const PALETTE_MAX_ROWS: usize = 8;

impl App {
    /// The composer area's text as wrapped rows at terminal `width`: the
    /// draft, or the history match shown in its place. The caret and the
    /// continuation indent take two columns; a third stays free so the cursor
    /// after a full row is still on screen.
    pub(super) fn composer_rows(&self, width: u16) -> Vec<Range<usize>> {
        let found = self.history_match();
        let shown = found.as_ref().map_or(&self.composer, |(entry, _)| entry);
        shown.rows((width as usize).saturating_sub(3).max(1))
    }

    /// The slash palette's rows in a tail or terminal of `height` rows, `live`
    /// of them above it (none while it is closed, or while a history search
    /// has the keys). A list that does not fit ends in the count of the rest.
    fn palette_lines(&self, live: usize, height: u16) -> Vec<Line<'static>> {
        if self.history_search.is_some() {
            return Vec::new();
        }
        let rows = slash::render(&self.composer.text, self.palette_selected, &self.ext_cmds);
        // Two composer rules, one row of text and the status line stay.
        let room = (height as usize).saturating_sub(live + 4);
        let room = room.clamp(1, PALETTE_MAX_ROWS);
        if rows.len() <= room {
            return rows;
        }
        let shown = (room - 1).max(1);
        let selected = self.palette_selected.min(rows.len() - 1);
        let top = (selected + 1).saturating_sub(shown);
        let more = Line::from(Span::styled(
            format!(
                "{}{} {} more",
                " ".repeat(ui::MARKER_W),
                theme::glyph::LEAD,
                rows.len() - shown
            ),
            Style::default().fg(theme::dim()),
        ));
        let window = rows.into_iter().skip(top).take(shown);
        window.chain((room > 1).then_some(more)).collect()
    }

    /// Rows the inline tail occupies at `width`: live region + palette +
    /// composer + status, or live region + modal while one is open. The inline surface sizes its repaint window from
    /// this BEFORE building the buffer.
    ///
    /// The composer shows up to `COMPOSER_MAX_ROWS` wrapped rows, fewer when
    /// the terminal is only `height` rows tall: a tail taller than the screen
    /// loses its top rows, and the composer's with them.
    pub(in crate::tui) fn tail_height(&self, width: u16, height: u16) -> u16 {
        let live = self.live_lines_capped(width, Self::LIVE_TEXT_ROWS).len() as u16;
        if let Some(modal) = &self.modal {
            return live + modal.lines(width, height.saturating_sub(live)).len() as u16;
        }
        // Two composer rules and the status line.
        let palette = self.palette_lines(live as usize, height).len() as u16;
        let fixed = live + palette + 3;
        let text_rows = self.composer_rows(width).len().min(COMPOSER_MAX_ROWS) as u16;
        fixed + text_rows.min(height.saturating_sub(fixed)).max(1)
    }

    /// Rows of [`Self::tail_height`] that the open palette or modal adds.
    pub(in crate::tui) fn overlay_height(&self, width: u16, height: u16) -> u16 {
        let live = self.live_lines_capped(width, Self::LIVE_TEXT_ROWS).len();
        if self.modal.is_none() && self.palette_lines(live, height).is_empty() {
            return 0;
        }
        let text_rows = self.composer_rows(width).len().min(COMPOSER_MAX_ROWS);
        self.tail_height(width, height)
            .saturating_sub((live + 3 + text_rows) as u16)
    }

    /// Paint the inline tail (live region, palette, composer, status)
    /// into `buf`, which must be sized `width x tail_height(width, height)`.
    /// The composer takes the rows the other parts leave. Returns the
    /// composer's cursor position within the buffer, when visible.
    pub(in crate::tui) fn render_tail_into(&mut self, buf: &mut Buffer) -> Option<Position> {
        let area = buf.area;
        self.last_width = area.width;

        let live = self.live_lines_capped(area.width, Self::LIVE_TEXT_ROWS);
        // The modal stands in for the palette, the composer and the status
        // line; with no composer on screen there is no cursor to place.
        if let Some(modal) = &self.modal {
            let chunks =
                Layout::vertical([Constraint::Length(live.len() as u16), Constraint::Min(0)])
                    .split(area);
            let lines = modal.lines(area.width, chunks[1].height);
            Paragraph::new(live).render(chunks[0], buf);
            Paragraph::new(lines).render(chunks[1], buf);
            return None;
        }
        let palette = self.palette_lines(live.len(), area.height);

        let chunks = Layout::vertical([
            Constraint::Length(live.len() as u16),
            Constraint::Length(palette.len() as u16),
            Constraint::Min(0),    // composer
            Constraint::Length(1), // status line
        ])
        .split(area);

        Paragraph::new(live).render(chunks[0], buf);
        Paragraph::new(palette).render(chunks[1], buf);
        let cursor = self.render_composer_into(buf, chunks[2]);
        // An open search has the status line's row, and typing goes there.
        if let Some(search) = &self.history_search {
            return search.render_into(buf, chunks[3]);
        }
        self.render_status_into(buf, chunks[3]);
        cursor
    }

    /// The always-on status line under the composer: model · cwd (branch) ·
    /// permission mode, and the update notice at the right end.
    ///
    /// Too narrow for all of it, the key hint goes first, then the cwd
    /// shortens and drops out; the model and the mode always stay.
    fn render_status_into(&self, buf: &mut Buffer, area: Rect) {
        let dim = Style::default().fg(theme::dim());
        let muted = Style::default().fg(theme::muted());
        let dotsep = Span::styled(format!(" {} ", theme::glyph::DOT), dim);
        let (mode_text, mode_color) = mode_status(self.mode);
        let mut left = vec![Span::styled(format!(" {}", self.model), muted)];
        if let Some(effort) = &self.effort {
            left.push(dotsep.clone());
            left.push(Span::styled(effort.clone(), muted));
        }
        if !self.web_search {
            left.push(dotsep.clone());
            left.push(Span::styled("no web search", muted));
        }
        // The key hint names what it changes while there is room; the bare
        // key comes next, and the cwd keeps its room before either.
        const HINTS: [&str; 2] = ["  shift+tab change mode", "  shift+tab"];
        let sep = dotsep.width();
        let fixed = left.iter().map(Span::width).sum::<usize>() + sep + ui::cols(mode_text);
        let room = (area.width as usize).saturating_sub(fixed + sep);
        let hint = HINTS
            .into_iter()
            .find(|hint| ui::cols(&self.cwd_label) + ui::cols(hint) <= room);
        if let Some(cwd) = ui::fit_label(&self.cwd_label, room) {
            left.extend([dotsep.clone(), Span::styled(cwd, dim)]);
        }
        left.extend([
            dotsep,
            Span::styled(
                mode_text,
                Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
            ),
        ]);
        if let Some(hint) = hint {
            left.push(Span::styled(hint, dim));
        }
        let left = Line::from(left);
        let used = left.width() as u16;
        Paragraph::new(left).render(area, buf);
        // The left side always wins: the notice shortens, then drops out.
        if let Some(status) = &self.update {
            for short in [false, true] {
                let notice = update_notice(status, short);
                let width = notice.width() as u16;
                if used + 2 + width < area.width {
                    let at = Rect {
                        x: area.right() - width - 1,
                        width,
                        ..area
                    };
                    Paragraph::new(notice).render(at, buf);
                    break;
                }
            }
        }
    }

    /// The parts of the draft that read apart from the typed text, in text
    /// order, each with its style: the registered command it begins with,
    /// then its paste labels.
    fn draft_marks(&self) -> Vec<(Range<usize>, Style)> {
        let labels = self.composer.label_ranges();
        let command = slash::command_range(&self.composer.text, &self.ext_cmds)
            .filter(|name| labels.iter().all(|label| name.end <= label.start));
        // The palette closes once an argument is typed, so from there the
        // name alone says it is registered: by weight where there is no color.
        let name = Style::default()
            .fg(theme::skill())
            .add_modifier(Modifier::BOLD);
        let chip = Style::default().fg(theme::muted());
        command
            .into_iter()
            .map(|part| (part, name))
            .chain(labels.into_iter().map(|part| (part, chip)))
            .collect()
    }

    /// Paint the composer between its two rules; returns where the hardware
    /// cursor belongs (both surfaces place the REAL terminal cursor there).
    /// A history match paints in the draft's place, its hit underlined.
    ///
    /// Rules, not a box: with no side borders the caret sits in the marker
    /// column.
    fn render_composer_into(&mut self, buf: &mut Buffer, outer: Rect) -> Option<Position> {
        let boxed = WidgetBlock::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(Style::default().fg(theme::dim()));
        let area = boxed.inner(outer);
        boxed.render(outer, buf);

        let caret = Span::styled("› ", Style::default().fg(theme::brand()));
        let ink = Style::default().fg(theme::ink());
        let found = self.history_match();
        // The parts that read apart from the typed text, in text order: a
        // match's hit, or the draft's registered command and its paste
        // labels, which show as chips.
        let (composer, marks) = match &found {
            Some((entry, hit)) => (
                entry,
                vec![(hit.clone(), ink.add_modifier(Modifier::UNDERLINED))],
            ),
            None => (&self.composer, self.draft_marks()),
        };
        if composer.is_empty() {
            // The longest hint that fits beside the caret. Enter sends
            // nothing during a history search, so none of them holds there.
            let hint = if self.history_search.is_some() {
                ""
            } else if self.exit_armed {
                "ctrl+c again to quit"
            } else {
                [
                    "Ask Sakana Code  ·  enter send  ·  ctrl+c quit",
                    "Ask Sakana Code  ·  enter send",
                ]
                .into_iter()
                .find(|hint| 2 + ui::cols(hint) <= area.width as usize)
                .unwrap_or("Ask Sakana Code")
            };
            Paragraph::new(Line::from(vec![
                caret,
                Span::styled(hint, Style::default().fg(theme::dim())),
            ]))
            .render(area, buf);
            return Some(Position::new(area.x + 2, area.y));
        }

        // Scroll only as far as it takes to keep the cursor's row in view. A
        // match scrolls from its own top and leaves the draft's place alone.
        let rows = self.composer_rows(outer.width);
        let cursor_row = composer.cursor_row(&rows);
        let visible = area.height as usize;
        let from = if found.is_some() {
            0
        } else {
            self.composer_top
        };
        let top = from
            .min(cursor_row)
            .max((cursor_row + 1).saturating_sub(visible))
            .min(rows.len().saturating_sub(visible));
        if found.is_none() {
            self.composer_top = top;
        }

        // The first row carries the caret; the rest indent to match.
        let lines: Vec<Line> = (top..rows.len().min(top + visible))
            .map(|i| {
                let lead = if i == 0 {
                    caret.clone()
                } else {
                    Span::raw("  ")
                };
                let row = &rows[i];
                let mut spans = vec![lead];
                let mut at = row.start;
                for (part, mark) in marks
                    .iter()
                    .filter(|(m, _)| m.start < row.end && row.start < m.end)
                {
                    let (start, end) = (part.start.max(at), part.end.min(row.end));
                    spans.push(Span::styled(&composer.text[at..start], ink));
                    spans.push(Span::styled(&composer.text[start..end], *mark));
                    at = end;
                }
                spans.push(Span::styled(&composer.text[at..row.end], ink));
                Line::from(spans)
            })
            .collect();
        Paragraph::new(lines).render(area, buf);

        // Real terminal cursor at the composer offset (caret and continuation
        // indent are both 2 columns, so the base column is constant). The
        // column is DISPLAY width, not chars — CJK input is two columns per
        // glyph, and the hardware cursor is the primary caret.
        let before = &composer.text[rows[cursor_row].start..composer.cursor];
        let col = 2 + unicode_width::UnicodeWidthStr::width(before) as u16;
        let (x, y) = (area.x + col, area.y + (cursor_row - top) as u16);
        (x < area.x + area.width && y < area.y + area.height).then_some(Position::new(x, y))
    }
}

/// The status line's update notice, in full or in the short form a narrow
/// terminal still fits.
fn update_notice(status: &Status, short: bool) -> Line<'static> {
    let muted = Style::default().fg(theme::muted());
    let dot = theme::glyph::DOT;
    match status {
        Status::Installed(version) => Line::from(vec![
            Span::styled(
                format!("{} ", theme::glyph::OK),
                Style::default().fg(theme::success()),
            ),
            Span::styled(
                if short {
                    "restart to update".to_string()
                } else {
                    format!("updated to {version} {dot} restart to apply")
                },
                muted,
            ),
        ]),
        Status::Available(version) => Line::from(Span::styled(
            if short {
                "update available".to_string()
            } else {
                format!("{version} available")
            },
            muted,
        )),
        Status::Failed => {
            let mut spans = vec![Span::styled(
                format!("{} auto-update failed", theme::glyph::FAIL),
                Style::default().fg(theme::warn()),
            )];
            if !short {
                spans.push(Span::styled(
                    format!(" {dot} sakana update"),
                    Style::default().fg(theme::dim()),
                ));
            }
            Line::from(spans)
        }
    }
}

/// `dir (branch)` — the workspace name plus the git branch when there is one.
pub(super) fn cwd_label(cwd: &Path) -> String {
    let name = cwd
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.display().to_string());
    match git_branch(cwd) {
        Some(branch) => format!("{name} ({branch})"),
        None => name,
    }
}

fn git_branch(cwd: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!branch.is_empty()).then_some(branch)
}

#[cfg(test)]
mod tests {
    use super::super::op::{CompactState, Operation, TurnState};
    use super::super::test_support::*;
    use super::*;
    use ratatui::style::Color;

    /// `tail_height` and `render_tail_into` agree: painting into a buffer of
    /// exactly that height lands the status line on the BOTTOM row. Drift
    /// here silently clips the status line on the inline surface.
    #[tokio::test]
    async fn tail_height_matches_tail_layout() {
        let mut app = mk();
        let h = app.tail_height(80, u16::MAX);
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 80, h));
        app.render_tail_into(&mut buf);
        let row = |y: u16| -> String {
            (0..80)
                .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                .collect()
        };
        assert!(row(h - 1).contains("shift+tab"), "status on the bottom row");
        assert!(row(h - 2).starts_with('─'), "composer bottom rule above it");
    }

    /// A prompt longer than the composer wraps at the terminal width and
    /// scrolls with the cursor; no row is cut off at the right edge.
    #[tokio::test]
    async fn a_long_prompt_wraps_and_scrolls_with_the_cursor() {
        let mut app = mk();
        let words: Vec<String> = (0..40).map(|i| format!("word{i:02}")).collect();
        app.composer.set(words.join(" "));
        let paint = |app: &mut super::App,
                     height: u16|
         -> (Vec<String>, ratatui::layout::Position) {
            let h = app.tail_height(30, height);
            assert!(h <= height, "the tail fits the terminal");
            let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 30, h));
            let cursor = app
                .render_tail_into(&mut buf)
                .expect("cursor stays on screen");
            let rows = (0..h)
                .map(|y| {
                    (0..30)
                        .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            assert!(
                rows[h as usize - 1].contains("workspace-write"),
                "status on the bottom row"
            );
            (rows, cursor)
        };

        // Cursor at the end: the last rows show, the cursor on the last one.
        let (rows, cursor) = paint(&mut app, 40);
        let text: Vec<&String> = rows.iter().filter(|r| r.contains("word")).collect();
        assert_eq!(text.len(), super::COMPOSER_MAX_ROWS);
        assert!(text.last().unwrap().trim_end().ends_with("word39"));
        assert!(rows[cursor.y as usize].contains("word39"));
        assert!(!rows.iter().any(|r| r.contains("word00")));

        // Cursor back at the start: the view follows it to the first row.
        app.composer.cursor = 0;
        let (rows, cursor) = paint(&mut app, 40);
        assert!(rows[cursor.y as usize].starts_with("› word00"));
        assert_eq!(cursor.x, 2);
        assert!(!rows.iter().any(|r| r.contains("word39")));

        // A short terminal shows fewer rows rather than losing the top ones.
        let (rows, cursor) = paint(&mut app, 8);
        assert_eq!(rows.len(), 8);
        assert_eq!(rows.iter().filter(|r| r.contains("word")).count(), 2);
        assert!(rows[cursor.y as usize].starts_with("› word00"));
    }

    /// The composer's text at `width` as `(text, color, bold)` runs, without
    /// the caret. The rows of a wrapped prompt join into one text.
    fn composer_runs(app: &mut super::App, width: u16) -> Vec<(String, Color, bool)> {
        let h = app.tail_height(width, u16::MAX);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, h));
        app.render_tail_into(&mut buf);
        let text_rows = app.composer_rows(width).len() as u16;
        let mut runs: Vec<(String, Color, bool)> = Vec::new();
        // The bottom rule and the status line are under the text.
        for y in h - 2 - text_rows..h - 2 {
            for x in 2..width {
                let cell = buf.cell((x, y)).unwrap();
                // Past the text, a cell keeps the terminal's own color.
                if cell.fg == Color::Reset {
                    continue;
                }
                let bold = cell.modifier.contains(Modifier::BOLD);
                match runs.last_mut() {
                    Some((text, fg, b)) if (*fg, *b) == (cell.fg, bold) => {
                        text.push_str(cell.symbol());
                    }
                    _ => runs.push((cell.symbol().to_string(), cell.fg, bold)),
                }
            }
        }
        runs
    }

    /// A registered command's name reads apart from the moment it is whole,
    /// and still does when an argument has closed the palette. Its weight
    /// says so where there is no color.
    #[tokio::test]
    async fn the_composer_marks_a_registered_command() {
        let mut app = mk();
        app.set_ext_cmds(vec![middleware_command("deploy")]);
        let (ink, skill) = (theme::ink(), theme::skill());
        let plain = |text: &str| vec![(text.to_string(), ink, false)];
        let name = |text: &str| (text.to_string(), skill, true);

        typ(&mut app, "/deplo");
        assert_eq!(composer_runs(&mut app, 40), plain("/deplo"));
        typ(&mut app, "y");
        assert_eq!(composer_runs(&mut app, 40), [name("/deploy")]);
        typ(&mut app, " now");
        assert_eq!(
            app.overlay_height(40, u16::MAX),
            0,
            "the argument closed it"
        );
        let now = (" now".to_string(), ink, false);
        assert_eq!(composer_runs(&mut app, 40), [name("/deploy"), now]);
        // Split over rows of five columns, the whole name is marked.
        app.composer.set("/deploy".to_string());
        assert_eq!(app.composer_rows(8).len(), 2);
        assert_eq!(composer_runs(&mut app, 8), [name("/deploy")]);

        // A built-in, a name nobody registered, and a mention mid-prompt.
        for text in ["/model fugu", "/nope now", "run /deploy now"] {
            app.composer.set(text.to_string());
            assert_eq!(composer_runs(&mut app, 40), plain(text));
        }
    }

    /// Paste labels stay chips beside a command, and a name that runs into
    /// one is not marked, even when something is registered under it.
    #[tokio::test]
    async fn the_composer_keeps_paste_labels_apart_from_the_command() {
        let mut app = mk();
        app.set_ext_cmds(vec![
            middleware_command("deploy"),
            middleware_command("deploy[pasted"),
        ]);
        let (ink, skill, muted) = (theme::ink(), theme::skill(), theme::muted());
        let run = |text: &str, fg, bold| (text.to_string(), fg, bold);
        let label = "[Pasted text #1 +11 lines]";

        typ(&mut app, "/deploy ");
        app.composer.paste(&"line\n".repeat(11));
        assert_eq!(
            composer_runs(&mut app, 60),
            [
                run("/deploy", skill, true),
                run(" ", ink, false),
                run(label, muted, false),
            ]
        );

        app.composer.clear_submitted();
        typ(&mut app, "/deploy");
        app.composer.paste(&"line\n".repeat(11));
        assert_eq!(
            composer_runs(&mut app, 60),
            [run("/deploy", ink, false), run(label, muted, false)]
        );
    }

    /// A narrow terminal shortens the composer hint and the status line a
    /// part at a time; neither is ever cut at the edge.
    #[tokio::test]
    async fn narrow_chrome_sheds_parts_instead_of_overflowing() {
        use unicode_width::UnicodeWidthStr;

        let mut app = mk();
        app.cwd_label = "apple-sign-key-bundled-app-71afa2 (feat/tui)".into();
        let full_status = format!(
            " {} · {} · workspace-write  shift+tab change mode",
            app.model, app.cwd_label
        );
        let mut rows = |width: u16| -> (String, String) {
            let h = app.tail_height(width, u16::MAX);
            let mut buf =
                ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, width, h));
            app.render_tail_into(&mut buf);
            let row = |y: u16| -> String {
                (0..width)
                    .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            };
            (row(h - 3), row(h - 1))
        };

        let wide = full_status.width() as u16;
        assert_eq!(
            rows(wide),
            (
                "› Ask Sakana Code  ·  enter send  ·  ctrl+c quit".into(),
                full_status.clone()
            )
        );

        let (_, status) = rows(wide - 1);
        assert!(
            status.ends_with("(feat/tui) · workspace-write  shift+tab"),
            "the hint shortens first: {status:?}"
        );
        let short = wide - " change mode".len() as u16;
        let (_, status) = rows(short - 1);
        assert!(
            status.ends_with("(feat/tui) · workspace-write"),
            "then the hint goes: {status:?}"
        );
        let (hint, status) = rows(44);
        assert_eq!(hint, "› Ask Sakana Code  ·  enter send");
        assert!(
            status.contains('…') && status.ends_with("71afa2 · workspace-write"),
            "{status:?}"
        );
        let (hint, status) = rows(30);
        assert_eq!(hint, "› Ask Sakana Code");
        assert!(
            !status.contains("71afa2") && status.ends_with("· workspace-write"),
            "{status:?}"
        );
        for width in 30..wide {
            let (hint, status) = rows(width);
            assert!(hint.width() <= width as usize && status.width() < width as usize + 1);
            assert!(
                status.ends_with("workspace-write")
                    || status.ends_with("workspace-write  shift+tab"),
                "{width}: {status:?}"
            );
        }
    }

    /// The update notice hugs the status line's right end, shortens as the
    /// terminal narrows, and drops out before it would crowd the left side.
    #[tokio::test]
    async fn the_update_notice_gives_way_to_the_status_line() {
        use crate::update::Status;
        use unicode_width::UnicodeWidthStr;

        let mut app = mk();
        app.set_update(Status::Installed("0.2.0-nightly.7.1".into()));
        let status_row = |app: &mut super::App, width: u16| -> String {
            let h = app.tail_height(width, u16::MAX);
            let mut buf =
                ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, width, h));
            app.render_tail_into(&mut buf);
            (0..width)
                .map(|x| buf.cell((x, h - 1)).unwrap().symbol().to_string())
                .collect()
        };

        let wide = status_row(&mut app, 200);
        assert!(
            wide.trim_end()
                .ends_with("✓ updated to 0.2.0-nightly.7.1 · restart to apply"),
            "{wide:?}"
        );
        let end = wide.find("shift+tab change mode").unwrap() + "shift+tab change mode".len();
        let left = wide[..end].width() as u16;

        let short = super::update_notice(&Status::Installed(String::new()), true).width() as u16;
        let snug = status_row(&mut app, left + 2 + short + 1);
        assert!(snug.trim_end().ends_with("✓ restart to update"), "{snug:?}");
        assert!(snug.contains("shift+tab"));

        let cramped = status_row(&mut app, left + 2 + short);
        assert!(!cramped.contains('✓'), "{cramped:?}");
        assert!(cramped.contains("shift+tab"));
    }

    /// The live region is two RESERVED lines: going busy fills the words
    /// line in place — the live paint's footprint does not change, so the
    /// composer cannot shift at a turn boundary.
    #[tokio::test]
    async fn the_live_region_is_reserved_across_turn_boundaries() {
        let mut app = mk();
        let idle_lines = app.live_lines_capped(80, usize::MAX);
        app.op = Operation::Turn(TurnState::new("t".into()));
        let busy_lines = app.live_lines_capped(80, usize::MAX);
        assert_eq!(
            idle_lines.len(),
            busy_lines.len(),
            "turn boundaries must not change the live footprint"
        );
        // Idle: fish line present, words line blank. Busy: words fill in.
        let flat = |l: &ratatui::text::Line| -> String {
            l.spans.iter().map(|s| s.content.clone()).collect()
        };
        assert!(flat(&idle_lines[idle_lines.len() - 2]).contains("><>"));
        assert!(flat(idle_lines.last().unwrap()).trim().is_empty());
        assert!(flat(busy_lines.last().unwrap()).contains("esc interrupt"));

        app.op = Operation::Compact(CompactState::new("c".into()));
        let folding = app.live_lines_capped(80, usize::MAX);
        assert_eq!(folding.len(), idle_lines.len());
        assert!(flat(folding.last().unwrap()).contains("Compacting the context"));
    }
}
