//! Painted rows that remember the text they were wrapped from.
//!
//! [`Rows`] keeps, beside the painted lines, how each row follows the one
//! above and which columns are a gutter, so a stretch of the rows can be read
//! back as the text it shows.

use std::ops::{Deref, Range};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use super::{markdown, ui};

/// How a row follows the one above it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Seam {
    /// It starts a line of its own.
    Line,
    /// It goes on with the line above. The wrap between them dropped this
    /// many spaces.
    Wrap(usize),
}

impl Seam {
    /// The seam of a wrapped line's row `at`, `spaces` dropped before it.
    pub(super) fn nth(at: usize, spaces: usize) -> Self {
        if at == 0 {
            Self::Line
        } else {
            Self::Wrap(spaces)
        }
    }
}

/// What a row's paint does not say.
#[derive(Clone, Debug)]
struct Origin {
    seam: Seam,
    /// Columns at the left that are a gutter, a margin or an indent.
    gutter: usize,
}

/// A cell of the rows: where it is in the content, not on the screen.
/// Ordered as text is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Cell {
    pub(super) row: usize,
    pub(super) col: usize,
}

/// Painted lines, each with the [`Seam`] and the gutter its renderer gave it.
#[derive(Clone, Debug, Default)]
pub(super) struct Rows {
    lines: Vec<Line<'static>>,
    /// One per line.
    origins: Vec<Origin>,
}

impl Rows {
    /// Rows that are each a line of their own behind the same `gutter`
    /// columns.
    pub(super) fn from_lines(lines: Vec<Line<'static>>, gutter: usize) -> Self {
        let origin = Origin {
            seam: Seam::Line,
            gutter,
        };
        Self {
            origins: vec![origin; lines.len()],
            lines,
        }
    }

    /// Add a row that is a line of its own, text from the first column.
    pub(super) fn push(&mut self, line: Line<'static>) {
        self.push_row(line, 0, Seam::Line);
    }

    /// Add a row whose first `gutter` columns are not text.
    pub(super) fn push_row(&mut self, line: Line<'static>, gutter: usize, seam: Seam) {
        self.lines.push(line);
        self.origins.push(Origin { seam, gutter });
    }

    /// Add the rows of `other` below.
    pub(super) fn append(&mut self, mut other: Rows) {
        self.lines.append(&mut other.lines);
        self.origins.append(&mut other.origins);
    }

    /// Keep the first `len` rows.
    pub(super) fn truncate(&mut self, len: usize) {
        self.lines.truncate(len);
        self.origins.truncate(len);
    }

    /// Each row behind one more gutter: `gutter` makes it for the row's
    /// index.
    pub(super) fn behind(mut self, gutter: impl Fn(usize) -> Span<'static>) -> Self {
        let rows = self.lines.iter_mut().zip(&mut self.origins);
        for (at, (line, origin)) in rows.enumerate() {
            let span = gutter(at);
            origin.gutter += span.width();
            line.spans.insert(0, span);
        }
        self
    }

    /// Each span's style as `style` changes it.
    pub(super) fn restyled(mut self, style: impl Fn(Style) -> Style) -> Self {
        for span in self.lines.iter_mut().flat_map(|line| &mut line.spans) {
            span.style = style(span.style);
        }
        self
    }

    /// The painted lines alone.
    pub(super) fn into_lines(self) -> Vec<Line<'static>> {
        self.lines
    }

    /// The columns of `row` that the cells `from` through `to` take, gutter
    /// left out.
    fn taken(&self, row: usize, from: Cell, to: Cell) -> Range<usize> {
        if row < from.row || row > to.row {
            return 0..0;
        }
        let start = if row == from.row { from.col } else { 0 };
        let end = if row == to.row {
            to.col + 1
        } else {
            usize::MAX
        };
        start.max(self.origins[row].gutter)..end
    }

    /// The text the cells `from` through `to` show.
    ///
    /// Whole rows between the two, wrapped lines joined as they were, no
    /// gutter, no trailing blanks and no blank lines before or after.
    pub(super) fn text(&self, from: Cell, to: Cell) -> String {
        let mut out = String::new();
        for row in from.row..self.lines.len().min(to.row + 1) {
            let seam = &self.origins[row].seam;
            if *seam == Seam::Line {
                let line_end = |c: char| c != '\n' && c.is_whitespace();
                out.truncate(out.trim_end_matches(line_end).len());
            }
            // Nothing above to join to, before the first text.
            if !out.is_empty() {
                match seam {
                    Seam::Line => out.push('\n'),
                    Seam::Wrap(spaces) => out.extend(std::iter::repeat_n(' ', *spaces)),
                }
            }
            let taken = self.taken(row, from, to);
            let glyphs = glyphs(&self.lines[row]).filter(|glyph| glyph.touches(&taken));
            out.extend(glyphs.map(|glyph| glyph.text));
        }
        out.truncate(out.trim_end().len());
        out
    }

    /// Paint the rows from `top` down into `area`, the cells `selected`
    /// takes in reverse video.
    pub(super) fn paint(
        &self,
        top: usize,
        selected: Option<(Cell, Cell)>,
        area: Rect,
        buf: &mut Buffer,
    ) {
        for (y, row) in (area.top()..area.bottom()).zip(top..self.lines.len()) {
            let line = &self.lines[row];
            let taken = selected.map_or(0..0, |(from, to)| self.taken(row, from, to));
            for glyph in glyphs(line) {
                if glyph.cols.end > area.width as usize {
                    break;
                }
                let mut style = line.style.patch(glyph.style);
                if glyph.touches(&taken) {
                    // Toggled: a badge is reversed already.
                    style = if style.add_modifier.contains(Modifier::REVERSED) {
                        style.remove_modifier(Modifier::REVERSED)
                    } else {
                        style.add_modifier(Modifier::REVERSED)
                    };
                }
                let x = area.x + glyph.cols.start as u16;
                buf[(x, y)].set_symbol(if glyph.text == "\t" { " " } else { glyph.text });
                buf.set_style(Rect::new(x, y, glyph.cols.len() as u16, 1), style);
            }
        }
    }
}

impl Deref for Rows {
    type Target = [Line<'static>];

    fn deref(&self) -> &Self::Target {
        &self.lines
    }
}

impl<'a> IntoIterator for &'a Rows {
    type Item = &'a Line<'static>;
    type IntoIter = std::slice::Iter<'a, Line<'static>>;

    fn into_iter(self) -> Self::IntoIter {
        self.lines.iter()
    }
}

/// One character as the terminal shows it.
struct Glyph<'a> {
    cols: Range<usize>,
    text: &'a str,
    style: Style,
}

impl Glyph<'_> {
    /// Whether any of its columns is in `cols`.
    ///
    /// A wide character is taken whole, by either half.
    fn touches(&self, cols: &Range<usize>) -> bool {
        self.cols.start < cols.end && self.cols.end > cols.start
    }
}

/// The characters `line` shows, a link by its label.
///
/// A control character comes as a blank, except a tab, which keeps its text.
fn glyphs<'a>(line: &'a Line<'static>) -> impl Iterator<Item = Glyph<'a>> {
    let mut col = 0;
    line.spans
        .iter()
        .flat_map(|span| {
            let label = markdown::split_link(span).0;
            label.graphemes(true).map(|text| (text, span.style))
        })
        .filter_map(move |(text, style)| {
            let width = ui::cols(text);
            if width == 0 {
                return None;
            }
            let start = col;
            col += width;
            let blank = text != "\t" && text.contains(char::is_control);
            Some(Glyph {
                cols: start..col,
                text: if blank { " " } else { text },
                style,
            })
        })
}
