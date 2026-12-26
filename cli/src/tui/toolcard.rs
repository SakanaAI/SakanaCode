//! The tool activity row.
//!
//! A compact, frameless renderer for a single tool invocation: one header line
//! carrying the status mark (a pulsing circle while running, a green dot once
//! done, a red dot and the word for it on failure), the tool name, the
//! summarized input, and the dim facts with their units (line count,
//! duration) — then
//! the result folded underneath behind a `│` rail in the marker column. The
//! body is only what the header cannot say: an edit's diff in full, the last
//! lines of a command (where a build or test prints its verdict), nothing at
//! all for a file read. The exit code and timing the shell tool writes into
//! its output for the model are said in the header, not repeated in the body. A `… +N earlier lines` note keeps the full size honest.
//! The Ctrl+O view renders the same card opened or shut (see [`Detail`]).
//!
//! Widths are computed in terminal DISPLAY columns (CJK/emoji are 2 wide) and
//! every row is clipped to `width` without ever splitting a wide glyph, so the
//! surrounding transcript wrapper never re-wraps a row.

use std::time::Duration;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use super::rows::{Rows, Seam};
use super::theme::{self, glyph};
use super::{markdown, ui};

/// Lifecycle status — drives the header mark.
pub enum CardStatus {
    /// Running; carries the animation frame that pulses the circle.
    Running(u64),
    Ok,
    Error,
}

/// How much of a call the card shows.
#[derive(Clone, Copy)]
pub enum Detail {
    /// The header alone: a shut row of the Ctrl+O view.
    Header,
    /// The transcript row: the header, then the body windowed and clipped.
    Row,
    /// The Ctrl+O view's open call, as the model sent and read it: the whole
    /// input under the header, then the body whole and wrapped.
    Open,
}

/// A snapshot to render. `result == None` while running (no body yet).
pub struct CardView<'a> {
    pub tool: &'a str,
    /// The input: summarized to one line by the caller, or whole for
    /// [`Detail::Open`].
    pub input: &'a str,
    /// Whether `input` is a file path (an edit's header counts): a long one
    /// is cut on the left, so the row keeps the filename.
    pub input_is_path: bool,
    pub result: Option<&'a str>,
    /// Unified diff derived from the CALL's arguments (see [`super::edits`]).
    /// When present it is the body of a running or successful card: the change
    /// itself reviews better than a dialect's "wrote it" acknowledgement, and
    /// it is on screen from `ToolCallBegin` rather than only once the write
    /// lands. A failed call shows its `result` instead — there, the error text
    /// is the whole point. The open call shows both, failed or not: the diff,
    /// then the `result` under it.
    pub diff: Option<&'a str>,
    pub status: CardStatus,
    pub duration: Option<Duration>,
    /// Maximum row width in columns; rows are clipped, never padded.
    pub width: usize,
    pub detail: Detail,
}

/// Result cap for the edit preview: the diff IS the review surface,
/// so it gets the taller window — a hunk with its context runs past ten rows,
/// and half a hunk is not something anyone can review.
const RESULT_CAP_DIFF: usize = 24;
/// Result cap for plain bodies (bash & friends): the header already says what
/// ran, so the body is just the closing lines; Ctrl+O reaches the rest.
const RESULT_CAP_PLAIN: usize = 3;
/// Result cap for a FAILED call. A failure is the one result a reader always
/// stops on, so it gets room the successes do not need.
const RESULT_CAP_ERROR: usize = 10;
/// The taller diff window is the whole reason a change is reviewable in the
/// card; pinned here so the two caps can never be edited into agreement.
const _: () = assert!(RESULT_CAP_DIFF > RESULT_CAP_PLAIN);

/// Tools whose result is the content the model asked for, not a report of
/// what happened: the header counts its lines and the body stays folded.
const CONTENT_TOOLS: [&str; 4] = ["read_file", "read_image", "Read", "Read image"];
/// The tool whose result carries `exit code N` and `elapsed N.Ns` lines.
const SHELL_TOOLS: [&str; 4] = ["bash", "powershell", "Ran", "Command"];

/// Columns of the card's own gutter: the status mark, or the rail under it.
const MARK_W: usize = 2;

/// UI ticks the running circle spends bright, then dim (the 90ms cadence).
const PULSE_TICKS: u64 = 6;

/// `line` or `lines` — a skipped-lines note nobody has to read twice.
const fn plural(n: usize) -> &'static str {
    if n == 1 {
        "line"
    } else {
        "lines"
    }
}

/// Format a duration compactly, always in seconds so every row reads the
/// same way: `<0.1s`, `0.4s`, `1.4s`, `2m 3s`.
fn fmt_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 100 {
        "<0.1s".to_string()
    } else if ms < 60_000 {
        let s = ms as f64 / 1000.0;
        let str = format!("{s:.1}");
        if let Some(stripped) = str.strip_suffix(".0") {
            format!("{stripped}s")
        } else {
            format!("{str}s")
        }
    } else {
        let total = (ms as f64 / 1000.0).round() as u64;
        format!("{}m {}s", total / 60, total % 60)
    }
}

/// The shell tool's `elapsed 1.4s` line as a duration.
fn parse_elapsed(line: &str) -> Option<Duration> {
    let secs = line.strip_prefix("elapsed ")?.strip_suffix('s')?;
    Duration::try_from_secs_f64(secs.parse().ok()?).ok()
}

/// Render the activity row(s), one per visual row.
pub(super) fn render(view: CardView) -> Rows {
    let width = view.width;
    let mut out = Rows::default();

    // ── header: status mark + tool + input + dim facts ──
    // A running call pulses its circle; a settled one fills it, green when
    // done and red when failed, and a done one recedes to muted words so the
    // running one (and a failure) is what the eye lands on. The dots differ
    // only in color, so a failure also says so in words (below).
    let failed = matches!(view.status, CardStatus::Error);
    let (mark, mark_color, text_color) = match view.status {
        CardStatus::Running(f) if (f / PULSE_TICKS).is_multiple_of(2) => {
            (glyph::CALL, theme::ink(), theme::ink())
        }
        CardStatus::Running(_) => (glyph::CALL, theme::dim(), theme::ink()),
        CardStatus::Ok => (glyph::CALL_DONE, theme::success(), theme::muted()),
        CardStatus::Error => (glyph::CALL_DONE, theme::error(), theme::ink()),
    };
    let open = matches!(view.detail, Detail::Open);
    // The open call is the one being read: its words stay bright.
    let text_color = if open { theme::ink() } else { text_color };
    let dim = Style::default().fg(theme::dim());
    let mut head: Vec<Span<'static>> = vec![
        Span::styled(mark.to_string(), Style::default().fg(mark_color)),
        Span::raw(" "),
        Span::styled(
            view.tool.to_string(),
            Style::default()
                .fg(theme::ink())
                .add_modifier(Modifier::BOLD),
        ),
    ];

    // The edit preview colorizes its +/-/@@ lines and shows a line-number
    // gutter. A diff a command printed is output like any other. A failed
    // call's row answers with its error; its open call keeps the attempt.
    let is_diff = view.diff.is_some() && (!failed || open);
    let body = if is_diff { view.diff } else { view.result };
    let lines: Vec<&str> = body
        .map(str::trim_end)
        .filter(|b| !b.is_empty())
        .map(|b| b.split('\n').collect())
        .unwrap_or_default();
    let content = !failed && CONTENT_TOOLS.contains(&view.tool);
    let folded = content && !open;

    // The shell tool's result carries `exit code N` and `elapsed N.Ns`, which
    // the header says instead. They lead the result unless a layer that
    // shortened it put a notice above them: there the pair is what tells them
    // from output, and the notice stays in the body. Any other tool's result
    // is its own, whatever lines it holds.
    let shell_head = lines
        .iter()
        .enumerate()
        .position(|(at, l)| {
            l.starts_with("exit code ")
                && (at == 0
                    || lines
                        .get(at + 1)
                        .is_some_and(|l| parse_elapsed(l).is_some()))
        })
        .filter(|_| SHELL_TOOLS.contains(&view.tool));
    let exit_code = shell_head.map(|at| lines[at]);
    let elapsed = shell_head
        .and_then(|at| lines.get(at + 1))
        .and_then(|l| parse_elapsed(l));
    // A row's body: the result without the lines its header says.
    let mut output = lines.clone();
    if let Some(at) = shell_head {
        output.drain(at..at + 1 + usize::from(elapsed.is_some()));
    }

    // A failure says its exit code in the header, ahead of the input: a long
    // command is clipped at the right edge, the code never. Any other failure
    // says `failed` there, so it reads without color. A command that passed
    // says neither.
    if failed {
        head.push(Span::styled(
            format!("  {}", exit_code.unwrap_or("failed")),
            Style::default().fg(theme::error()),
        ));
    }
    // The facts — line count, duration — carry their units and
    // end the row; a long input gives way to them rather than pushing them
    // off the edge.
    let mut facts: Vec<Span<'static>> = Vec::new();
    if content && matches!(view.tool, "read_file" | "Read") {
        // A partial read leads with a `[read_file: lines a-b; …]` notice,
        // which is not one of the file's lines.
        let read = output
            .iter()
            .filter(|l| !l.starts_with("[read_file:"))
            .count();
        if read > 0 {
            facts.push(Span::styled(format!("  {read} {}", plural(read)), dim));
        }
    }
    // A replayed call was never timed here; the shell tool's own figure
    // stands in, so a command always says how long it took.
    if let Some(d) = view.duration.or(elapsed) {
        facts.push(Span::styled(format!("  {}", fmt_duration(d)), dim));
    }
    let input = view.input.trim();
    let used: usize = head.iter().chain(&facts).map(|s| s.width()).sum();
    // Two columns of gap, then at least a few characters of the input.
    let room = width.saturating_sub(used + 2);
    if !open && !input.is_empty() && room >= 4 {
        head.push(Span::styled(
            format!("  {}", clip_input(input, view.input_is_path, room)),
            Style::default().fg(text_color),
        ));
    }
    head.extend(facts);
    out.push_row(clip_row(head, width), MARK_W, Seam::Line);
    if matches!(view.detail, Detail::Header) {
        return out;
    }

    // ── the whole input, under the tool name ──
    let whole = view.input.trim_end();
    if open && !whole.is_empty() {
        for l in whole.split('\n') {
            let room = width.saturating_sub(MARK_W);
            for (seam, row) in markdown::wrap_words_seamed(&ui::printable(l), room) {
                let row = Line::from(vec![
                    Span::raw("  "),
                    Span::styled(row, Style::default().fg(theme::ink())),
                ]);
                out.push_row(row, MARK_W, seam);
            }
        }
    }

    // ── body: the folded result behind the `│` rail ──
    // A row leaves the lines its header said out of the body. The open call
    // is the result as the model read it, so nothing is taken from it.
    let lines = if open { &lines[..] } else { &output[..] };
    if lines.is_empty() && open && view.result.is_none() {
        let row = Line::from(Span::styled(
            format!("{} output arrives when the call ends", glyph::V),
            dim,
        ));
        out.push_row(row, MARK_W, Seam::Line);
    }
    if folded || lines.is_empty() {
        return out;
    }
    let gutters = if is_diff {
        diff_line_gutters(lines)
    } else {
        Vec::new()
    };
    let cap = if open {
        usize::MAX
    } else if is_diff {
        RESULT_CAP_DIFF
    } else if failed {
        RESULT_CAP_ERROR
    } else {
        RESULT_CAP_PLAIN
    };
    // A command's verdict is at the END of its output — a build prints pages
    // of progress before the line that matters — so plain output keeps the
    // TAIL and says what it skipped above. A diff reads from the top.
    let kept = lines.len().min(cap);
    let skipped = lines.len() - kept;
    let window = if is_diff {
        0..kept
    } else {
        lines.len() - kept..lines.len()
    };

    // Each with its seam and the columns of its line-number gutter.
    let mut rows: Vec<(Seam, usize, Vec<Span<'static>>)> = Vec::new();
    let note = |text: String| (Seam::Line, 0, vec![Span::styled(text, dim)]);
    if skipped > 0 && window.start > 0 {
        rows.push(note(format!(
            "{} +{skipped} earlier {} · ctrl+o to view all",
            glyph::LEAD,
            plural(skipped)
        )));
    }
    // A failure's output is the one body printed at full brightness.
    let body_style = Style::default().fg(if failed { theme::ink() } else { theme::muted() });
    for i in window.clone() {
        let (style, gutter) = if is_diff {
            (diff_line_style(lines[i]), gutters.get(i))
        } else {
            (body_style, None)
        };
        let gutter_w = gutter.map_or(0, |g| g.len() + 1);
        let text = ui::printable(lines[i]);
        // The open call wraps what the transcript row clips.
        let pieces = if open {
            markdown::wrap_words_seamed(&text, width.saturating_sub(MARK_W + gutter_w))
        } else {
            vec![(Seam::Line, text)]
        };
        for (n, (seam, piece)) in pieces.into_iter().enumerate() {
            let mut row: Vec<Span<'static>> = Vec::new();
            if let Some(g) = gutter {
                let lead = if n == 0 {
                    format!("{g} ")
                } else {
                    " ".repeat(gutter_w)
                };
                row.push(Span::styled(lead, dim));
            }
            row.push(Span::styled(piece, style));
            rows.push((seam, gutter_w, row));
        }
    }
    if skipped > 0 && window.start == 0 {
        rows.push(note(format!(
            "{} +{skipped} more {} · ctrl+o to view all",
            glyph::LEAD,
            plural(skipped)
        )));
    }
    // The open call keeps the tool's own answer under the diff: the diff is
    // the change, the answer is what the tool and any middleware said of it.
    let answer = view
        .result
        .filter(|_| is_diff && open)
        .map(str::trim_end)
        .filter(|r| !r.is_empty());
    if let Some(answer) = answer {
        rows.push((Seam::Line, 0, Vec::new()));
        for l in answer.split('\n') {
            let room = width.saturating_sub(MARK_W);
            for (seam, piece) in markdown::wrap_words_seamed(&ui::printable(l), room) {
                rows.push((seam, 0, vec![Span::styled(piece, body_style)]));
            }
        }
    }

    for (seam, gutter_w, row) in rows {
        let mut full = vec![Span::styled(format!("{} ", glyph::V), dim)];
        full.extend(row);
        out.push_row(clip_row(full, width), MARK_W + gutter_w, seam);
    }
    out
}

/// The color of a unified-diff line: `+` green, `-` error-red, `@@` brandSoft,
/// `+++`/`---` headers dim.
fn diff_line_style(line: &str) -> Style {
    let color = if line.starts_with("+++") || line.starts_with("---") {
        theme::dim()
    } else if line.starts_with("@@") {
        theme::brand_soft()
    } else if line.starts_with('+') {
        theme::success()
    } else if line.starts_with('-') {
        theme::error()
    } else {
        theme::dim()
    };
    Style::default().fg(color)
}

/// Old/new line-number gutters for a unified diff. Added/context lines show the
/// NEW number, removed lines the OLD number; non-line rows get blank padding.
/// All gutters share one width so columns align.
fn diff_line_gutters(lines: &[&str]) -> Vec<String> {
    let (mut old_ln, mut new_ln) = (0u32, 0u32);
    let mut in_hunk = false;
    let nums: Vec<Option<u32>> = lines
        .iter()
        .map(|line| {
            if let Some((o, n)) = parse_hunk(line) {
                old_ln = o;
                new_ln = n;
                in_hunk = true;
                return None;
            }
            if !in_hunk {
                return None;
            }
            if line.starts_with('+') {
                let n = new_ln;
                new_ln += 1;
                Some(n)
            } else if line.starts_with('-') {
                let o = old_ln;
                old_ln += 1;
                Some(o)
            } else if line.starts_with('\\') {
                None
            } else if line.starts_with(' ') {
                let n = new_ln;
                old_ln += 1;
                new_ln += 1;
                Some(n)
            } else {
                None
            }
        })
        .collect();
    // A dialect that locates hunks by context rather than by line number
    // (V4A's `@@ fn preview`) yields no numbers at all. Returning nothing then
    // drops the column entirely, rather than indenting every row behind a
    // gutter that would only ever hold spaces.
    if nums.iter().all(Option::is_none) {
        return Vec::new();
    }
    let width = nums
        .iter()
        .map(|n| n.map(|v| v.to_string().len()).unwrap_or(0))
        .max()
        .unwrap_or(1)
        .max(1);
    nums.iter()
        .map(|n| match n {
            Some(v) => format!("{v:>width$}"),
            None => " ".repeat(width),
        })
        .collect()
}

/// Parse `@@ -<old>[,n] +<new>[,n] @@` → `(old, new)`.
fn parse_hunk(line: &str) -> Option<(u32, u32)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old_part, after) = rest.split_once(" +")?;
    let old: u32 = old_part.split(',').next()?.parse().ok()?;
    let new_part = after.split_once(" @@").map(|(a, _)| a).unwrap_or(after);
    let new: u32 = new_part.split(',').next()?.parse().ok()?;
    Some((old, new))
}

/// The header's input in at most `max` columns.
fn clip_input(input: &str, is_path: bool, max: usize) -> String {
    if is_path {
        clip_path(input, max)
    } else {
        clip_text(input, max)
    }
}

/// A file path in at most `max` columns, cut on the left so the row keeps
/// the filename and what an edit's header says after it: `…/src/main.rs`.
/// The cut falls on a separator while the filename fits.
fn clip_path(path: &str, max: usize) -> String {
    if ui::cols(path) <= max {
        return path.to_string();
    }
    let fits = |tail: &&str| ui::cols(tail) < max;
    let tail = path
        .match_indices(['/', '\\'])
        .map(|(at, _)| &path[at..])
        .find(fits)
        .or_else(|| path.char_indices().map(|(at, _)| &path[at..]).find(fits))
        .unwrap_or_default();
    format!("…{tail}")
}

/// `text` in at most `max` display columns, cut with an ellipsis when longer.
/// A wide glyph that would straddle the edge is dropped whole.
pub(in crate::tui) fn clip_text(text: &str, max: usize) -> String {
    let full: usize = text
        .chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum();
    if full <= max {
        return text.to_string();
    }
    let room = max.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > room {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push('…');
    out
}

/// Clip `content` to `width` DISPLAY columns without splitting a wide glyph:
/// a 2-wide CJK char that doesn't fit in the last remaining column is dropped.
/// No padding — rows are only as wide as their content.
///
/// Shared with the pickers: any row painted into the fixed-size inline tail
/// has to be clipped the same way, or it smears the frame.
pub(in crate::tui) fn clip_row(content: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for sp in content {
        if used >= width {
            break;
        }
        let avail = width - used;
        let mut text = String::new();
        let mut text_w = 0usize;
        for ch in sp.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if text_w + cw > avail {
                break;
            }
            text.push(ch);
            text_w += cw;
        }
        used += text_w;
        if !text.is_empty() {
            out.push(Span::styled(text, sp.style));
        }
    }
    Line::from(out)
}

// ── tests ─────────────────────────────────────────────────────────────────
// Asserts on visible text rebuilt from spans; width is measured in DISPLAY
// columns. ratatui owns SGR emission, so role colors are asserted on the span
// style rather than raw escapes.
#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;
    use unicode_width::UnicodeWidthStr;

    fn plain(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn flat(lines: &[Line]) -> String {
        lines.iter().map(plain).collect::<Vec<_>>().join("\n")
    }

    fn display_width_of(line: &Line) -> usize {
        plain(line).width()
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn ok_card<'a>(input: &'a str, result: Option<&'a str>, width: usize) -> CardView<'a> {
        CardView {
            tool: "bash",
            input,
            input_is_path: false,
            result,
            diff: None,
            status: CardStatus::Ok,
            duration: Some(ms(1200)),
            width,
            detail: Detail::Row,
        }
    }

    #[test]
    fn fmt_duration_sub_second_in_seconds() {
        assert_eq!(fmt_duration(ms(1)), "<0.1s");
        assert_eq!(fmt_duration(ms(99)), "<0.1s");
        assert_eq!(fmt_duration(ms(400)), "0.4s");
    }

    #[test]
    fn fmt_duration_seconds_one_decimal_trimmed() {
        assert_eq!(fmt_duration(ms(1200)), "1.2s");
        assert_eq!(fmt_duration(ms(2000)), "2s");
    }

    #[test]
    fn fmt_duration_minutes_and_seconds() {
        assert_eq!(fmt_duration(ms(123_000)), "2m 3s");
    }

    // A finished command with no output costs exactly ONE transcript line.
    #[test]
    fn success_without_output_is_a_single_line() {
        let lines = render(ok_card("cargo build", Some(""), 80));
        assert_eq!(lines.len(), 1);
        let head = plain(&lines[0]);
        assert_eq!(head, "● bash  cargo build  1.2s");
        // A settled call says it passed: the bold tool label stays ink while
        // the input summary recedes to muted.
        assert_eq!(lines[0].spans[0].style.fg, Some(theme::success()));
        assert_eq!(lines[0].spans[2].style.fg, Some(theme::ink()));
        assert_eq!(lines[0].spans[3].style.fg, Some(theme::muted()));
    }

    // A long input gives way: the line count and duration keep their units
    // at the end of the row.
    #[test]
    fn a_long_input_never_pushes_the_facts_off_the_row() {
        let command = format!("wc -c {}", "x".repeat(120));
        let lines = render(ok_card(&command, Some(""), 80));
        let head = plain(&lines[0]);
        assert!(head.ends_with("…  1.2s"), "{head}");
        assert!(display_width_of(&lines[0]) <= 80);

        let lines = render(CardView {
            tool: "read_file",
            ..ok_card(&command, Some("a\nb"), 60)
        });
        assert!(plain(&lines[0]).ends_with("…  2 lines  1.2s"));
    }

    // Every body row hangs off the rail in the marker column, so the text
    // starts in the same column as the header's.
    #[test]
    fn output_rows_hang_off_the_rail() {
        let lines = render(ok_card("ls", Some("one\ntwo"), 80));
        assert_eq!(lines.len(), 3);
        assert_eq!(plain(&lines[1]), "│ one");
        assert_eq!(plain(&lines[2]), "│ two");
    }

    // Plain output keeps its last lines, under an honest note of the rest.
    #[test]
    fn plain_output_keeps_the_tail_under_a_note() {
        let body = (1..=9)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let lines = render(ok_card("cat big", Some(&body), 80));
        // header + note + capped body
        assert_eq!(lines.len(), 2 + RESULT_CAP_PLAIN);
        assert!(plain(&lines[1]).contains("+6 earlier lines"));
        assert_eq!(plain(lines.last().unwrap()), "│ l9");
    }

    // A file read is content, not a report: the header counts it and no
    // body is echoed.
    #[test]
    fn a_read_folds_to_its_line_count() {
        let lines = render(CardView {
            tool: "read_file",
            ..ok_card("src/a.rs", Some("one\ntwo\nthree"), 80)
        });
        assert_eq!(lines.len(), 1);
        assert_eq!(plain(&lines[0]), "● read_file  src/a.rs  3 lines  1.2s");
    }

    // The count is of file lines: a partial read's notice is not one, an
    // image has none, and a patch file is content like any other.
    #[test]
    fn a_fold_counts_only_file_lines() {
        let head = |tool, result| {
            let lines = render(CardView {
                tool,
                ..ok_card("f", Some(result), 80)
            });
            assert_eq!(lines.len(), 1, "folded");
            plain(&lines[0])
        };
        assert_eq!(
            head("read_file", "[read_file: lines 2-3; end of file]\nb\nc"),
            "● read_file  f  2 lines  1.2s"
        );
        assert_eq!(
            head("read_file", "[read_file: offset 9 is past the end]"),
            "● read_file  f  1.2s"
        );
        assert_eq!(
            head("read_image", "Image: /tmp/a.png"),
            "● read_image  f  1.2s"
        );
        assert_eq!(
            head("read_file", "@@ -1 +1 @@\n-old\n+new"),
            "● read_file  f  3 lines  1.2s"
        );
    }

    #[test]
    fn running_pulses_the_circle_and_shows_no_duration() {
        let lines = render(CardView {
            tool: "bash",
            input: "sleep 5",
            input_is_path: false,
            result: None,
            diff: None,
            status: CardStatus::Running(0),
            duration: None,
            width: 80,
            detail: Detail::Row,
        });
        assert_eq!(lines.len(), 1);
        let head = plain(&lines[0]);
        assert_eq!(head, "○ bash  sleep 5");
        let circle = |frame| {
            render(CardView {
                tool: "bash",
                input: "sleep 5",
                input_is_path: false,
                result: None,
                diff: None,
                status: CardStatus::Running(frame),
                duration: None,
                width: 80,
                detail: Detail::Row,
            })[0]
                .spans[0]
                .style
                .fg
        };
        assert_eq!(circle(0), Some(theme::ink()));
        assert_eq!(circle(PULSE_TICKS), Some(theme::dim()));
    }

    #[test]
    fn error_header_is_red_and_carries_the_exit_code() {
        let lines = render(CardView {
            tool: "bash",
            input: "exit 3",
            input_is_path: false,
            result: Some("exit code 3\nboom"),
            diff: None,
            status: CardStatus::Error,
            duration: Some(ms(80)),
            width: 80,
            detail: Detail::Row,
        });
        // The dot is red; the exit code says it failed without color, once.
        assert_eq!(plain(&lines[0]), "● bash  exit code 3  exit 3  <0.1s");
        assert_eq!(lines[0].spans[0].style.fg, Some(theme::error()));
        assert_eq!(lines.len(), 2);
        assert_eq!(plain(&lines[1]), "│ boom");
        // The failure's output is printed at full brightness.
        assert_eq!(lines[1].spans[1].style.fg, Some(theme::ink()));
    }

    // A command too long for the row is clipped; the exit code is not.
    #[test]
    fn a_long_failed_command_still_shows_its_exit_code() {
        let command = "x".repeat(120);
        let lines = render(CardView {
            tool: "bash",
            input: &command,
            input_is_path: false,
            result: Some("exit code 101"),
            diff: None,
            status: CardStatus::Error,
            duration: Some(ms(80)),
            width: 80,
            detail: Detail::Row,
        });
        assert_eq!(lines.len(), 1);
        let head = plain(&lines[0]);
        assert!(head.starts_with("● bash  exit code 101  xxx"), "{head}");
        assert!(head.ends_with("…  <0.1s"), "{head}");
    }

    // Diff bodies keep the +/- colors and the aligned line-number gutter.
    #[test]
    fn diff_colorized_with_gutters() {
        let diff = "@@ -1,2 +1,2 @@\n-old line\n+new line\n context";
        let lines = render(CardView {
            diff: Some(diff),
            ..ok_card("edit f.rs", None, 80)
        });
        let body = flat(&lines[1..]);
        assert!(body.contains("-old line"));
        assert!(body.contains("+new line"));
        // Gutter: removed shows OLD number, added shows NEW number.
        assert!(plain(&lines[2]).contains("1 -old line"));
        assert!(plain(&lines[3]).contains("1 +new line"));
        // Colors: + SUCCESS, - ERROR, @@ BRAND_SOFT.
        let find_style = |needle: &str| {
            lines
                .iter()
                .flat_map(|l| l.spans.iter())
                .find(|s| s.content.contains(needle))
                .map(|s| s.style.fg)
                .unwrap_or(None)
        };
        assert_eq!(find_style("+new"), Some(theme::success()));
        assert_eq!(find_style("-old"), Some(theme::error()));
        assert_eq!(find_style("@@"), Some(theme::brand_soft()));
        assert_ne!(find_style("+new"), Some(Color::Reset));
    }

    /// A context-located hunk (V4A's `@@ fn preview`) carries no line numbers,
    /// so the gutter column is dropped rather than padded with spaces.
    #[test]
    fn a_diff_without_line_numbers_drops_the_gutter() {
        let diff = "--- a.rs\n+++ a.rs\n@@ fn preview @@\n-old line\n+new line";
        let lines = render(CardView {
            diff: Some(diff),
            ..ok_card("edit a.rs", None, 80)
        });
        assert!(plain(&lines[4]).ends_with("-old line"));
        // Body rows sit right behind the rail — no gutter width added.
        assert_eq!(plain(&lines[4]), "│ -old line");
    }

    #[test]
    fn diff_cap_is_taller_than_plain() {
        // The hunk header counts toward the cap, so the body carries one line
        // fewer than the total the cap is measured against.
        let overflow = 6;
        let mut diff = String::from("@@ -1,40 +1,40 @@");
        for i in 1..RESULT_CAP_DIFF + overflow {
            diff.push_str(&format!("\n+line {i}"));
        }
        let lines = render(CardView {
            diff: Some(&diff),
            ..ok_card("edit f.rs", None, 80)
        });
        // header + capped body + note
        assert_eq!(lines.len(), 1 + RESULT_CAP_DIFF + 1);
        assert!(plain(&lines[RESULT_CAP_DIFF + 1]).contains(&format!("+{overflow} more lines")));
    }

    /// The shell tool's exit code and timing are for the model; the row says
    /// them in its header — the code only on failure — and the body is the
    /// command's own output.
    #[test]
    fn the_shell_preamble_leaves_the_body() {
        let lines = render(ok_card("ls", Some("exit code 0\nelapsed 0.1s\na\nb"), 80));
        assert_eq!(
            flat(&lines),
            "● bash  ls  1.2s\n│ a\n│ b",
            "a pass says no exit code"
        );
        // Nothing but the preamble: no body at all.
        let lines = render(ok_card("true", Some("exit code 0\nelapsed 0.0s\n"), 80));
        assert_eq!(flat(&lines), "● bash  true  1.2s");

        // A replayed call has no measured time; the tool's own stands in.
        let replayed = |result, status| {
            flat(&render(CardView {
                result: Some(result),
                status,
                duration: None,
                ..ok_card("make", None, 80)
            }))
        };
        assert_eq!(
            replayed("exit code 0\nelapsed 12.3s\ndone", CardStatus::Ok),
            "● bash  make  12.3s\n│ done"
        );
        assert_eq!(
            replayed("exit code 2\nelapsed 0.4s\nboom", CardStatus::Error),
            "● bash  exit code 2  make  0.4s\n│ boom"
        );
    }

    /// A notice some layer put above the shell tool's lines stays in the
    /// body and does not hide the exit code behind it.
    #[test]
    fn a_notice_above_the_shell_lines_stays_in_the_body() {
        let out = "note: output shortened\nexit code 1\nelapsed 0.1s\nboom";
        let lines = render(CardView {
            status: CardStatus::Error,
            ..ok_card("make", Some(out), 80)
        });
        assert_eq!(
            flat(&lines),
            "● bash  exit code 1  make  1.2s\n│ note: output shortened\n│ boom"
        );
    }

    /// An `exit code` line further down, with no `elapsed` under it, is the
    /// command's own output.
    // A file that holds a shell result is still a file: every line counts.
    #[test]
    fn shell_lines_in_a_read_are_the_files_lines() {
        let lines = render(CardView {
            tool: "read_file",
            ..ok_card("run.log", Some("make\nexit code 1\nelapsed 2.0s\nboom"), 80)
        });
        assert_eq!(plain(&lines[0]), "● read_file  run.log  4 lines  1.2s");
    }

    #[test]
    fn an_exit_code_line_in_the_output_is_output() {
        let lines = render(ok_card("make", Some("Build log\nexit code 1"), 80));
        assert_eq!(
            flat(&lines),
            "● bash  make  1.2s\n│ Build log\n│ exit code 1"
        );
    }

    /// A tab has no width until the terminal spaces it out, so the body
    /// spaces it out first: the row is clipped at the width it will show at.
    /// A progress bar's carriage returns never reach the terminal either.
    #[test]
    fn control_characters_in_the_output_cannot_break_a_row() {
        let out = format!("    15\t{}", "x".repeat(40));
        let lines = render(ok_card("nl f", Some(&out), 30));
        assert_eq!(plain(&lines[1]), format!("│     15  {}", "x".repeat(20)));

        let lines = render(ok_card("curl", Some(" 10%\r 50%\r100%\r\nsaved"), 30));
        assert_eq!(flat(&lines), "● bash  curl  1.2s\n│ 100%\n│ saved");
    }

    /// A diff a command printed is output like any other: the short tail, no
    /// gutter. Only an edit's own preview gets the tall window.
    #[test]
    fn a_printed_diff_is_plain_output() {
        let mut out = String::from("exit code 0\nelapsed 0.1s\n@@ -1,40 +1,40 @@");
        for i in 1..30 {
            out.push_str(&format!("\n+line {i}"));
        }
        let lines = render(ok_card("git diff", Some(&out), 80));
        assert_eq!(lines.len(), 1 + 1 + RESULT_CAP_PLAIN);
        assert_eq!(
            plain(&lines[1]),
            "│ … +27 earlier lines · ctrl+o to view all"
        );
        assert_eq!(plain(&lines[4]), "│ +line 29");
        assert_eq!(lines[4].spans[1].style.fg, Some(theme::muted()));
    }

    /// A failure keeps the END of its output: a build prints pages of progress
    /// before the error that stopped it, so the head is the useless half.
    #[test]
    fn a_failed_call_keeps_the_tail_and_says_what_it_skipped() {
        let mut out = String::from("Compiling one v0.1.0");
        for i in 1..RESULT_CAP_ERROR + 5 {
            out.push_str(&format!("\nline {i}"));
        }
        out.push_str("\nerror: could not compile `one`");
        let lines = render(CardView {
            tool: "bash",
            input: "cargo build",
            input_is_path: false,
            result: Some(&out),
            diff: None,
            status: CardStatus::Error,
            duration: Some(ms(900)),
            width: 80,
            detail: Detail::Row,
        });
        let body = flat(&lines[1..]);
        assert!(body.contains("error: could not compile"), "{body}");
        assert!(
            !body.contains("Compiling one"),
            "head dropped, not tail: {body}"
        );
        // The skipped note leads the body, behind the rail.
        assert!(plain(&lines[1]).contains("earlier lines"), "{body}");
        assert!(plain(&lines[1]).starts_with(glyph::V));
    }

    /// A successful call keeps its tail too: a test run or build prints its
    /// verdict last.
    #[test]
    fn a_successful_call_keeps_the_tail() {
        let out = (1..=20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let lines = render(ok_card("ls", Some(&out), 80));
        let body = flat(&lines[1..]);
        assert!(plain(&lines[1]).contains("+17 earlier lines"), "{body}");
        assert_eq!(plain(&lines[2]), "│ line 18");
        assert_eq!(plain(lines.last().unwrap()), "│ line 20");
    }

    /// Every windowed body names the way to the rest.
    #[test]
    fn a_windowed_body_points_at_the_full_result() {
        let out = (1..=40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(flat(&render(ok_card("ls", Some(&out), 80))).contains("ctrl+o"));
    }

    /// A running or successful edit shows the diff derived from its arguments;
    /// the dialect's own acknowledgement is not what a reviewer needs.
    #[test]
    fn diff_body_wins_over_the_result() {
        let lines = render(CardView {
            tool: "edit_file",
            input: "src/a.rs",
            input_is_path: false,
            result: Some("The file src/a.rs has been updated."),
            diff: Some("--- src/a.rs\n+++ src/a.rs\n@@ @@\n-old\n+new"),
            status: CardStatus::Ok,
            duration: Some(ms(40)),
            width: 80,
            detail: Detail::Row,
        });
        let body = flat(&lines);
        assert!(body.contains("-old") && body.contains("+new"), "{body}");
        assert!(!body.contains("has been updated"), "{body}");
    }

    /// A failed edit shows the failure instead: there the error text is the
    /// whole outcome, and the diff never happened.
    #[test]
    fn a_failed_edit_shows_its_error_not_the_diff() {
        let lines = render(CardView {
            tool: "edit_file",
            input: "src/a.rs",
            input_is_path: false,
            result: Some("old_string not found in src/a.rs"),
            diff: Some("--- src/a.rs\n+++ src/a.rs\n@@ @@\n-old\n+new"),
            status: CardStatus::Error,
            duration: Some(ms(40)),
            width: 80,
            detail: Detail::Row,
        });
        let body = flat(&lines);
        assert!(body.contains("not found"), "{body}");
        assert!(!body.contains("+new"), "{body}");
        assert_eq!(plain(&lines[0]), "● edit_file  failed  src/a.rs  <0.1s");
    }

    /// Done and failed share the dot and differ in its color, which NO_COLOR
    /// takes away — so a failed row always says so in words: the exit code
    /// for a command, `failed` for anything else (a command that never
    /// exited included). The text alone is what NO_COLOR leaves.
    #[test]
    fn a_failure_reads_without_color() {
        let card = |tool, result, status| {
            plain(
                &render(CardView {
                    tool,
                    input: "x",
                    input_is_path: false,
                    result: Some(result),
                    diff: None,
                    status,
                    duration: None,
                    width: 80,
                    detail: Detail::Row,
                })[0],
            )
        };
        assert_eq!(card("bash", "", CardStatus::Ok), "● bash  x");
        assert_eq!(
            card("bash", "exit code 2\nboom", CardStatus::Error),
            "● bash  exit code 2  x"
        );
        assert_eq!(
            card("bash", "timed out after 120s", CardStatus::Error),
            "● bash  failed  x"
        );
        assert_eq!(
            card("read_file", "no such file", CardStatus::Error),
            "● read_file  failed  x"
        );
        let word = render(CardView {
            tool: "read_file",
            input: "x",
            input_is_path: false,
            result: Some("no such file"),
            diff: None,
            status: CardStatus::Error,
            duration: None,
            width: 80,
            detail: Detail::Row,
        })[0]
            .spans[3]
            .clone();
        assert_eq!(word.content, "  failed");
        assert_eq!(word.style.fg, Some(theme::error()));
    }

    // Every row stays within the requested width, measured in display columns.
    #[test]
    fn rows_never_exceed_width_with_cjk() {
        let wide = "面".repeat(60);
        let lines = render(ok_card(&wide, Some(&wide), 40));
        for l in &lines {
            assert!(display_width_of(l) <= 40, "row overflows: {:?}", plain(l));
        }
    }

    // A 2-wide glyph that doesn't fit in the last column is dropped whole,
    // never split into a broken half. (`render` floors width at 20, so the
    // boundary is engineered at exactly column 20.)
    #[test]
    fn wide_glyph_never_split_at_clip_boundary() {
        // Header prefix "● bash  " is 8 columns, leaving 12 for the input:
        // 10 'a's and a 2-wide 面 would need 13 with the ellipsis, so the 面
        // is dropped whole, not mangled.
        let input = format!("{}面面", "a".repeat(10));
        let lines = render(CardView {
            tool: "bash",
            input: &input,
            input_is_path: false,
            result: None,
            diff: None,
            status: CardStatus::Ok,
            duration: None,
            width: 20,
            detail: Detail::Row,
        });
        let head = plain(&lines[0]);
        assert!(!head.contains('面'), "{head}");
        assert!(head.ends_with("a…"), "{head}");
        assert!(display_width_of(&lines[0]) <= 20);
    }

    /// The open card moves the input under the header, whole and wrapped,
    /// and shows every result line, wrapped rather than clipped.
    #[test]
    fn the_open_card_shows_the_whole_input_and_result() {
        let command = format!("cargo test {}\n  --nocapture", "x".repeat(50));
        let out = (1..=40)
            .map(|i| format!("line {i} {}", "y".repeat(i)))
            .collect::<Vec<_>>()
            .join("\n");
        let lines = render(CardView {
            detail: Detail::Open,
            ..ok_card(&command, Some(&out), 40)
        });
        assert_eq!(plain(&lines[0]), "● bash  1.2s", "no clipped input");
        let text = flat(&lines);
        assert!(text.contains("x".repeat(38).as_str()), "{text}");
        assert!(text.contains("  --nocapture"), "{text}");
        assert!(
            text.contains("line 1 y") && text.contains("line 40"),
            "{text}"
        );
        assert!(!text.contains("ctrl+o"), "nothing is left to reach: {text}");
        // Wrapped, never wider than the card.
        assert!(text.contains(&"y".repeat(36)), "{text}");
        assert!(lines.iter().all(|l| display_width_of(l) <= 40));
    }

    /// A file read opens its content in the open card, and a running call
    /// says its output is still to come.
    #[test]
    fn the_open_card_opens_reads_and_waits_on_running_calls() {
        let read = render(CardView {
            tool: "read_file",
            detail: Detail::Open,
            ..ok_card("src/a.rs", Some("one\ntwo"), 80)
        });
        assert_eq!(
            flat(&read),
            "● read_file  2 lines  1.2s\n  src/a.rs\n│ one\n│ two"
        );

        let running = render(CardView {
            status: CardStatus::Running(0),
            detail: Detail::Open,
            ..ok_card("sleep 5", None, 80)
        });
        assert_eq!(
            flat(&running),
            "○ bash  1.2s\n  sleep 5\n│ output arrives when the call ends"
        );
    }

    /// The open card is the result as the model read it: the lines a row
    /// leaves to its header stay in the body.
    #[test]
    fn the_open_card_takes_nothing_from_the_result() {
        let out = "exit code 1\nelapsed 2.5s\nboom";
        let card = |detail| {
            flat(&render(CardView {
                status: CardStatus::Error,
                duration: None,
                detail,
                ..ok_card("make", Some(out), 80)
            }))
        };
        assert_eq!(card(Detail::Row), "● bash  exit code 1  make  2.5s\n│ boom");
        assert_eq!(
            card(Detail::Open),
            format!(
                "● bash  exit code 1  2.5s\n  make\n│ {}",
                out.replace('\n', "\n│ ")
            )
        );
    }

    /// A shut row of the Ctrl+O view is the header alone, with the same
    /// facts as the transcript row's.
    #[test]
    fn the_header_card_is_the_rows_first_line() {
        let card = |detail| {
            render(CardView {
                detail,
                ..ok_card("make", Some("exit code 0\nelapsed 2.5s\nbuilt\nok"), 80)
            })
        };
        let header = card(Detail::Header);
        assert_eq!(header.len(), 1);
        assert_eq!(plain(&header[0]), plain(&card(Detail::Row)[0]));
    }

    /// The card keeps to the width it is given, however narrow: the Ctrl+O
    /// view hands it what the selection marker leaves of a small pane.
    #[test]
    fn a_narrow_card_stays_inside_its_width() {
        let (command, out) = ("x".repeat(40), "y".repeat(40));
        for detail in [Detail::Header, Detail::Row, Detail::Open] {
            let lines = render(CardView {
                detail,
                ..ok_card(&command, Some(&out), 12)
            });
            assert!(
                lines.iter().all(|l| display_width_of(l) <= 12),
                "{}",
                flat(&lines)
            );
        }
    }

    /// An edit's open card keeps the tool's answer under the diff; the
    /// transcript row shows the diff alone.
    #[test]
    fn the_open_card_keeps_an_edits_answer_under_its_diff() {
        let diff = "--- a.rs\n+++ a.rs\n@@ fn f @@\n-old\n+new";
        let answer = "Edited a.rs\n[note: a.rs was not read first]";
        let edit = |detail| {
            flat(&render(CardView {
                tool: "edit_file",
                diff: Some(diff),
                detail,
                ..ok_card("a.rs", Some(answer), 80)
            }))
        };
        let open = edit(Detail::Open);
        assert!(
            open.ends_with("│ +new\n│ \n│ Edited a.rs\n│ [note: a.rs was not read first]"),
            "{open}"
        );
        assert!(!edit(Detail::Row).contains("Edited a.rs"));
    }

    /// A failed edit's row is its error, but its open call keeps the attempt:
    /// two failures on one file with the same error still read apart.
    #[test]
    fn a_failed_edits_open_card_keeps_the_attempt() {
        let diff = "--- a.rs\n+++ a.rs\n@@ fn f @@\n-old\n+new";
        let edit = |detail| {
            flat(&render(CardView {
                tool: "edit_file",
                diff: Some(diff),
                status: CardStatus::Error,
                detail,
                ..ok_card("a.rs", Some("old_string not found"), 80)
            }))
        };
        let open = edit(Detail::Open);
        assert!(
            open.ends_with("│ +new\n│ \n│ old_string not found"),
            "{open}"
        );
        let row = edit(Detail::Row);
        assert!(row.contains("old_string not found"), "{row}");
        assert!(!row.contains("+new"), "{row}");
    }
}
