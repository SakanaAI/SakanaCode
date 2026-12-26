//! GFM tables: a header row, a `|---|` delimiter row, then body rows.
//!
//! Columns are sized by display width and long cells wrap inside their
//! column. A table that cannot give every column [`MIN_COL`] renders each row
//! as a labelled block instead, so no cell is squeezed to a sliver.

use ratatui::text::{Line, Span};

use super::block::{dim, opens_block};
use super::inline::{parse_inline, InlineSpan};
use super::line_width;
use super::wrap::{cw, wrap_inline, Indent};
use crate::tui::rows::Rows;
use crate::tui::theme::glyph;

/// Narrowest a column may get before the grid gives way to labelled rows.
const MIN_COL: usize = 10;
/// Between two columns: ` │ `.
const SEP_W: usize = 3;

#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}

/// Whether `lines` opens with a table: a row, then a delimiter row with as
/// many cells.
pub(super) fn starts(lines: &[&str]) -> bool {
    match lines {
        [head, delim, ..] => {
            is_row(head) && delimiter(delim).is_some_and(|a| a.len() == cells(head).len())
        }
        _ => false,
    }
}

/// Render the table [`starts`] found at the front of `lines`; returns its
/// rows and how many source lines it consumed.
pub(super) fn render(lines: &[&str], width: usize) -> (Rows, usize) {
    let header: Vec<Vec<InlineSpan>> = cells(lines[0])
        .iter()
        .map(|cell| {
            let mut spans = parse_inline(cell);
            spans.iter_mut().for_each(|s| s.bold = true);
            spans
        })
        .collect();
    let aligns = delimiter(lines[1]).unwrap_or_default();
    let mut used = 2;
    let mut body: Vec<Vec<Vec<InlineSpan>>> = Vec::new();
    // GFM: the body ends at a blank line or where another block starts.
    while let Some(line) = lines.get(used).filter(|l| is_row(l) && !opens_block(l)) {
        // GFM: a short row gets empty cells, a long one loses its extras.
        let mut row = cells(line);
        row.resize(header.len(), String::new());
        body.push(row.iter().map(|c| parse_inline(c)).collect());
        used += 1;
    }

    let ncols = header.len();
    let natural: Vec<usize> = (0..ncols)
        .map(|c| {
            std::iter::once(&header)
                .chain(&body)
                .map(|row| text_width(&row[c]))
                .max()
                .unwrap_or(0)
                .max(1)
        })
        .collect();
    let room = width.saturating_sub(SEP_W * (ncols - 1));
    let out = if natural.iter().sum::<usize>() > room && room < ncols * MIN_COL {
        labelled(&header, &body, width)
    } else {
        // As displayed: a wrapped cell sits beside its neighbours.
        Rows::from_lines(grid(&header, &body, &aligns, &fit(&natural, room)), 0)
    };
    (out, used)
}

fn is_row(line: &str) -> bool {
    !line.trim().is_empty() && line.contains('|')
}

/// A row's cells, trimmed: outer pipes are optional and `\|` is a literal
/// pipe.
fn cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = match t.strip_suffix('|') {
        Some(rest) if !rest.ends_with('\\') => rest,
        _ => t,
    };
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = t.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '|' => out.push(std::mem::take(&mut cur).trim().to_owned()),
            _ => cur.push(ch),
        }
    }
    out.push(cur.trim().to_owned());
    out
}

/// The alignments of a delimiter row (`---`, `:--`, `--:`, `:-:` per cell).
fn delimiter(line: &str) -> Option<Vec<Align>> {
    if !line.contains('-') {
        return None;
    }
    cells(line)
        .iter()
        .map(|cell| {
            let dashes = cell.trim_matches(':');
            (!dashes.is_empty() && dashes.chars().all(|c| c == '-')).then_some(
                match (cell.starts_with(':'), cell.ends_with(':')) {
                    (true, true) => Align::Center,
                    (false, true) => Align::Right,
                    _ => Align::Left,
                },
            )
        })
        .collect()
}

fn text_width(spans: &[InlineSpan]) -> usize {
    spans
        .split(|span| span.text == "\n")
        .map(|line| line.iter().map(|span| cw(&span.text)).sum())
        .max()
        .unwrap_or(0)
}

/// Column widths within `room`: the natural widths when they fit; otherwise
/// each column starts at an equal share (or its natural width, if less) and
/// the rest goes, a column at a time, to the one furthest short.
fn fit(natural: &[usize], room: usize) -> Vec<usize> {
    if natural.iter().sum::<usize>() <= room {
        return natural.to_vec();
    }
    let share = room / natural.len();
    let mut widths: Vec<usize> = natural.iter().map(|&n| n.min(share).max(1)).collect();
    let mut left = room.saturating_sub(widths.iter().sum());
    while left > 0 {
        let short = (0..widths.len())
            .filter(|&c| widths[c] < natural[c])
            .max_by_key(|&c| natural[c] - widths[c]);
        let Some(c) = short else { break };
        widths[c] += 1;
        left -= 1;
    }
    widths
}

/// The header, a rule under it, and the body. When a body row wraps, rules
/// also part the body rows, so a wrapped cell can't read as the next row.
fn grid(
    header: &[Vec<InlineSpan>],
    body: &[Vec<Vec<InlineSpan>>],
    aligns: &[Align],
    widths: &[usize],
) -> Vec<Line<'static>> {
    let wrap_row = |row: &[Vec<InlineSpan>]| -> Vec<Rows> {
        row.iter()
            .zip(widths)
            .map(|(cell, &w)| wrap_inline(cell, w, &Indent::default(), &Indent::default()))
            .collect()
    };
    let body: Vec<_> = body.iter().map(|row| wrap_row(row)).collect();
    let ruled = body.iter().any(|row| row.iter().any(|cell| cell.len() > 1));
    let rule = Line::from(dim(widths
        .iter()
        .map(|&w| glyph::H.repeat(w))
        .collect::<Vec<_>>()
        .join(&format!("{0}┼{0}", glyph::H))));

    let mut out = grid_rows(&wrap_row(header), aligns, widths);
    for (i, row) in body.iter().enumerate() {
        if i == 0 || ruled {
            out.push(rule.clone());
        }
        out.extend(grid_rows(row, aligns, widths));
    }
    out
}

/// One table row as terminal lines: each column padded to its width (no
/// trailing pad on a left-aligned last column), joined by ` │ `.
fn grid_rows(row: &[Rows], aligns: &[Align], widths: &[usize]) -> Vec<Line<'static>> {
    let height = row.iter().map(|cell| cell.len()).max().unwrap_or(1);
    (0..height)
        .map(|k| {
            let mut spans = Vec::new();
            for (c, cell) in row.iter().enumerate() {
                if c > 0 {
                    spans.push(dim(format!(" {} ", glyph::V)));
                }
                let line = cell.get(k);
                let used = line.map_or(0, line_width);
                let pad = widths[c].saturating_sub(used);
                let (before, mut after) = match aligns.get(c).copied().unwrap_or(Align::Left) {
                    Align::Left => (0, pad),
                    Align::Right => (pad, 0),
                    Align::Center => (pad / 2, pad - pad / 2),
                };
                if c + 1 == row.len() {
                    after = 0;
                }
                if before > 0 {
                    spans.push(Span::raw(" ".repeat(before)));
                }
                if let Some(line) = line {
                    spans.extend(line.spans.iter().cloned());
                }
                if after > 0 {
                    spans.push(Span::raw(" ".repeat(after)));
                }
            }
            Line::from(spans)
        })
        .collect()
}

/// Each body row as `Header: value` lines, rows parted by a blank line; a
/// table with no body rows lists its column names.
fn labelled(header: &[Vec<InlineSpan>], body: &[Vec<Vec<InlineSpan>>], width: usize) -> Rows {
    let cont = Indent {
        spans: vec![Span::raw("  ")],
        width: 2,
    };
    let mut out = Rows::default();
    if body.is_empty() {
        for label in header {
            out.append(wrap_inline(label, width, &Indent::default(), &cont));
        }
    }
    for (i, row) in body.iter().enumerate() {
        if i > 0 {
            out.push(Line::raw(""));
        }
        for (label, cell) in header.iter().zip(row) {
            let mut spans = label.clone();
            spans.push(InlineSpan::plain(":".to_owned(), true, false, false));
            spans.push(InlineSpan::plain(" ".to_owned(), false, false, false));
            spans.extend(cell.iter().cloned());
            out.append(wrap_inline(&spans, width, &Indent::default(), &cont));
        }
    }
    out
}
