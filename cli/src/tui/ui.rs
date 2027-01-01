//! The shared vocabulary every screen speaks.
//!
//! The colour roles in [`theme`] say what things MEAN; this module says how
//! they are SPELLED — the selection marker, the key hints, the headings, and
//! the indent scale. Each surface used to decide those locally, so the same
//! action was called `move` in one picker, `choose` in another and `browse` in
//! a third, and a selected row was a red caret here and a blue one there.
//!
//! The rules, in one place so they cannot drift again:
//!
//! - **Selection is a lone fish.** The brand's own statement — one fish
//!   breaking from the school, the only loud thing on screen — and it looks
//!   identical in every list.
//! - **Hints read `key verb`,** lowercase, `·` separated: `↑↓ browse`,
//!   `enter resume`, `esc cancel`. Never `Esc`, never `Enter`, never a verb
//!   before its key.
//! - **One verb per key.** ↑↓ browses. Enter does the thing (resume, apply,
//!   save). Esc leaves (cancel, back, start new). Ctrl+C quits.
//! - **Two-column margin, four-column rows.** Headings and notices sit at
//!   [`MARGIN`]; the rows under them at [`ROW`].
//! - **Lowercase, unpunctuated.** The house voice, from `· not logged in` to
//!   `no sessions in this workspace yet`.

use std::path::Path;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::theme;

/// Left margin for headings, notices, and hint rows.
pub(super) const MARGIN: &str = "  ";
/// Indent for rows under a heading (`/help` items, `/status` labels).
pub(super) const ROW: &str = "    ";
/// A search field's label, gap included; the caret sits past it.
pub(super) const FIND: &str = "Find  ";
/// The selection marker: a fish pointing at the row, its head (`>`) on the
/// right like an arrow.
pub(super) const MARKER: &str = "><>";
/// Columns a selection marker occupies, selected or not — margin, fish, gap.
/// Every list's first content column starts here.
pub(super) const MARKER_W: usize = 6;

/// The selection marker for a row, or the blank that holds its place.
///
/// Both are [`MARKER_W`] columns, so a list does not shift as the selection
/// moves through it.
pub(super) fn marker(selected: bool) -> Span<'static> {
    if selected {
        Span::styled(
            format!("{MARGIN}{MARKER} "),
            Style::default()
                .fg(theme::brand())
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::raw(" ".repeat(MARKER_W))
    }
}

/// The style a selected row's own text takes: body ink, bold. The brand's
/// red is for marks only — the fish of [`marker`] — never for words: red
/// text is hard to read on a dark background. The mark and the weight carry
/// the selection on their own, with or without color, so no unselected row
/// in a list may be bold.
pub(super) fn selected_style() -> Style {
    Style::default()
        .fg(theme::ink())
        .add_modifier(Modifier::BOLD)
}

/// The style of a list row's name. Weight alone is a weak difference, so
/// the rows that are not selected sink a step, to muted: the selected one
/// is the only bright, bold name in the list.
pub(super) fn name_style(selected: bool) -> Style {
    if selected {
        selected_style()
    } else {
        Style::default().fg(theme::muted())
    }
}

/// The style of a list row's description: ink beside the selected name,
/// dim beside the others — a step below their names.
pub(super) fn desc_style(selected: bool) -> Style {
    Style::default().fg(if selected { theme::ink() } else { theme::dim() })
}

/// A panel heading — `/status`, `/help`, and the pickers all open with one.
pub(super) fn heading(text: &str) -> Line<'static> {
    Line::from(vec![
        Span::raw(MARGIN),
        Span::styled(
            text.to_string(),
            Style::default()
                .fg(theme::ink())
                .add_modifier(Modifier::BOLD),
        ),
    ])
}

/// A quiet line under a heading: the subtitle, the caption, the explanation.
pub(super) fn caption(text: String) -> Line<'static> {
    Line::from(vec![
        Span::raw(MARGIN),
        Span::styled(text, Style::default().fg(theme::dim())),
    ])
}

/// Key hints packed into as many rows as `width` needs.
///
/// Greedy rather than a fixed split: a hint clipped mid-word teaches the
/// wrong key, so the packer wraps instead. Pairs are `(key, verb)` and are
/// rendered in the one grammar — `esc cancel`, never `Esc` and never
/// `cancel (esc)`.
pub(super) fn hints(pairs: &[(&str, &str)], width: usize) -> Vec<Line<'static>> {
    let sep = format!(" {} ", theme::glyph::DOT);
    let mut rows: Vec<String> = Vec::new();
    let mut row = String::from(MARGIN);
    for (key, verb) in pairs {
        let hint = format!("{key} {verb}");
        if row.len() > MARGIN.len() && cols(&row) + cols(&sep) + cols(&hint) > width {
            rows.push(std::mem::replace(&mut row, format!("{MARGIN}{hint}")));
        } else {
            if row.len() > MARGIN.len() {
                row.push_str(&sep);
            }
            row.push_str(&hint);
        }
    }
    rows.push(row);
    rows.into_iter()
        .map(|row| Line::from(Span::styled(row, Style::default().fg(theme::dim()))))
        .collect()
}

/// Terminal columns a string occupies (CJK glyphs are two).
pub(super) fn cols(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// The byte range of `query` inside `text`, matched case-insensitively.
///
/// Both offsets are boundaries in `text` itself, so the caller can cut it
/// there even where lowercasing changes byte lengths (`İ` becomes two chars).
/// `None` when nothing matches or the query is empty.
pub(super) fn find_fold(text: &str, query: &str) -> Option<(usize, usize)> {
    let needle: Vec<char> = fold(query).collect();
    if needle.is_empty() {
        return None;
    }
    // Folded a character at a time, up to the first mismatch: a history entry
    // can hold a 100 KB paste, and this runs over all of them on every key.
    text.char_indices().find_map(|(start, _)| {
        let mut left = needle.as_slice();
        for (offset, ch) in text[start..].char_indices() {
            let end = start + offset + ch.len_utf8();
            for c in fold(&text[start + offset..end]) {
                left = left.strip_prefix(&[c])?;
            }
            if left.is_empty() {
                return Some((start, end));
            }
        }
        None
    })
}

/// The characters of `text` in lowercase, every Greek sigma as `σ`.
pub(super) fn fold(text: &str) -> impl Iterator<Item = char> + '_ {
    // `Σ` lowercases to `ς` only at the end of a word, which one character
    // on its own cannot tell.
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ς' { 'σ' } else { c })
}

/// `path` as a row names it: relative to the workspace `cwd` when inside it.
pub(super) fn relative_path<'a>(path: &'a str, cwd: &Path) -> &'a str {
    match Path::new(path)
        .strip_prefix(cwd)
        .ok()
        .and_then(Path::to_str)
    {
        Some("") => ".",
        Some(relative) => relative,
        None => path,
    }
}

/// Columns between tab stops, as a terminal sets them.
const TAB_STOP: usize = 8;

/// One line of raw output as a terminal would leave it, in characters that
/// each have a width, so the row can be measured before it is printed.
///
/// A tab is spaced out to its stop: left alone it has no width, and the row
/// runs past the edge it was clipped to. A carriage return restarts the
/// line, the way a progress bar redraws itself, so only what follows the
/// last one is kept: printed raw it sends the cursor back over the rail.
pub(super) fn printable(text: &str) -> String {
    // A trailing one is a CRLF line ending, not a redraw.
    let text = text.trim_end_matches('\r');
    let text = text.rsplit('\r').next().unwrap_or(text);
    let mut out = String::with_capacity(text.len());
    let mut col = 0;
    for ch in text.chars() {
        if ch == '\t' {
            let pad = TAB_STOP - col % TAB_STOP;
            out.extend(std::iter::repeat_n(' ', pad));
            col += pad;
        } else {
            out.push(ch);
            col += UnicodeWidthChar::width(ch).unwrap_or(0);
        }
    }
    out
}

/// Fewest characters kept either side of a middle cut; a shorter stub no
/// longer tells two workspaces apart.
const LABEL_SIDE_MIN: usize = 6;

/// A `dir (branch)` label in at most `max` columns: whole, else without the
/// branch, else the name cut in the middle (its two ends are what tell
/// worktrees apart). `None` when even that does not fit.
pub(super) fn fit_label(label: &str, max: usize) -> Option<String> {
    if cols(label) <= max {
        return Some(label.to_string());
    }
    let name = label.rsplit_once(" (").map_or(label, |(name, _)| name);
    if cols(name) <= max {
        return Some(name.to_string());
    }
    let chars: Vec<char> = name.chars().collect();
    let keep = max.saturating_sub(1);
    let (head, tail) = (keep.div_ceil(2), keep / 2);
    if tail < LABEL_SIDE_MIN {
        return None;
    }
    let cut: String = chars[..head]
        .iter()
        .chain(['…'].iter())
        .chain(&chars[chars.len() - tail..])
        .collect();
    (cols(&cut) <= max).then_some(cut)
}

// ── tests ─────────────────────────────────────────────────────────────────
// Pins the vocabulary itself: these assertions are what stops a surface from
// inventing its own spelling again.
#[cfg(test)]
mod tests {
    use super::*;

    fn flat(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// Selected and unselected rows are the same width, so a list does not
    /// jitter sideways as the selection moves.
    /// A label too long for its row loses the branch, then its middle, then
    /// goes entirely — never a cut at the edge.
    #[test]
    fn a_label_sheds_the_branch_then_its_middle() {
        let label = "apple-sign-key-bundled-app-71afa2 (feat/tui)";
        assert_eq!(fit_label(label, 60).as_deref(), Some(label));
        assert_eq!(
            fit_label(label, 40).as_deref(),
            Some("apple-sign-key-bundled-app-71afa2")
        );
        assert_eq!(
            fit_label(label, 20).as_deref(),
            Some("apple-sign…pp-71afa2")
        );
        assert_eq!(fit_label(label, 13).as_deref(), Some("apple-…71afa2"));
        assert_eq!(fit_label(label, 12), None, "under six a side");
        assert_eq!(fit_label("ponsu (main)", 5).as_deref(), Some("ponsu"));
    }

    #[test]
    fn the_marker_holds_its_column() {
        assert_eq!(cols(marker(true).content.as_ref()), MARKER_W);
        assert_eq!(cols(marker(false).content.as_ref()), MARKER_W);
        assert!(marker(true).content.contains(MARKER));
        assert_eq!(marker(true).style.fg, Some(theme::brand()));
    }

    /// Red is for the mark only: the selected row's words are ink, bold.
    #[test]
    fn only_the_marker_is_red() {
        let words = selected_style();
        assert_eq!(words.fg, Some(theme::ink()));
        assert!(words.add_modifier.contains(Modifier::BOLD));
        assert_ne!(words.fg, marker(true).style.fg);
    }

    /// The rows that are not selected sink a step: muted names, dim
    /// descriptions. The selected row is ink — its name bold — and only it.
    #[test]
    fn the_rows_not_selected_sink_a_step() {
        assert_eq!(name_style(true), selected_style());
        assert_eq!(desc_style(true).fg, Some(theme::ink()));
        assert_eq!(name_style(false).fg, Some(theme::muted()));
        assert_eq!(desc_style(false).fg, Some(theme::dim()));
        for style in [desc_style(true), name_style(false), desc_style(false)] {
            assert!(!style.add_modifier.contains(Modifier::BOLD));
        }
    }

    #[test]
    fn tabs_space_out_to_their_stops() {
        assert_eq!(printable("no tabs"), "no tabs");
        assert_eq!(printable("    15\tx"), "    15  x");
        assert_eq!(printable("\ta\tb"), "        a       b");
        // A wide glyph takes two of the columns before the stop.
        assert_eq!(printable("面\tx"), "面      x");
    }

    #[test]
    fn a_carriage_return_keeps_the_last_redraw() {
        assert_eq!(printable(" 10%\r 50%\r100%"), "100%");
        // A CRLF ending is not a redraw, even after one.
        assert_eq!(printable("done\r"), "done");
        assert_eq!(printable(" 10%\r100%\r"), "100%");
        assert_eq!(printable("\r"), "");
    }

    /// A hit is cut out of the original text, wherever lowercasing would have
    /// moved its offsets.
    #[test]
    fn find_fold_returns_a_slice_of_the_original() {
        let found = |text: &'static str, query: &str| {
            find_fold(text, query).map(|(start, end)| &text[start..end])
        };
        assert_eq!(found("cat README.md", "readme"), Some("README"));
        assert_eq!(found("cat readme.md", "README"), Some("readme"));
        assert_eq!(found("aaab", "aab"), Some("aab"), "a false start");
        assert_eq!(found("cat readme.md", "zzz"), None);
        assert_eq!(found("cat readme.md", ""), None);
        assert_eq!(found("日本語のセッション", "セッ"), Some("セッ"));

        // `İ` lowercases to two chars, one byte longer than it was.
        assert_eq!(found("İİİ Ankara", "ankara"), Some("Ankara"));
        assert_eq!(found("İzmir", "i\u{307}z"), Some("İz"));
        assert_eq!(found("İ", "i"), None, "half of a character");
        assert_eq!(found("STRAẞE 1", "ße"), Some("ẞE"));
    }

    /// A Greek word is found by its first letters as well as in whole: the
    /// three sigmas are one letter.
    #[test]
    fn find_fold_treats_every_sigma_alike() {
        let text = "Η ΟΔΟΣ και η οδος";
        let upper = text.find("ΟΔΟΣ").unwrap();
        for query in ["οδος", "οδοσ", "ΟΔΟΣ"] {
            assert_eq!(find_fold(text, query), Some((upper, upper + 8)), "{query}");
        }
        assert_eq!(find_fold("οδος", "ΟΔΟΣ"), Some((0, 8)));
    }

    #[test]
    fn hints_read_key_then_verb() {
        let rows = flat(&hints(&[("↑↓", "browse"), ("enter", "resume")], 80));
        assert_eq!(rows, vec!["  ↑↓ browse · enter resume"]);
    }

    /// A narrow screen wraps rather than clipping a hint mid-word.
    #[test]
    fn hints_wrap_instead_of_clipping() {
        let rows = flat(&hints(
            &[
                ("↑↓", "browse"),
                ("enter", "resume"),
                ("ctrl+e", "hide preview"),
                ("esc", "cancel"),
            ],
            30,
        ));
        assert!(rows.len() > 1, "{rows:?}");
        for row in &rows {
            assert!(cols(row) <= 30, "{row:?}");
            assert!(row.starts_with(MARGIN), "{row:?}");
        }
        // Every hint survives the wrap.
        let joined = rows.join(" ");
        for hint in [
            "↑↓ browse",
            "enter resume",
            "ctrl+e hide preview",
            "esc cancel",
        ] {
            assert!(joined.contains(hint), "{joined:?}");
        }
    }

    #[test]
    fn headings_and_captions_share_the_margin() {
        assert!(flat(&[heading("status")])[0].starts_with("  status"));
        assert!(flat(&[caption("6 sessions".into())])[0].starts_with("  6 sessions"));
    }
}
