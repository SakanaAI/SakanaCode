//! Block-level rendering: fences, rules, headings, quotes, lists, tables,
//! paragraphs.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::fence::{is_closing_fence, is_markdown_lang, parse_fence};
use super::inline::{comment_only_lines, parse_inline};
use super::line_width;
use super::table;
use super::wrap::{cw, wrap_inline, wrap_plain, Indent};
use crate::tui::rows::{Rows, Seam};
use crate::tui::theme::{self, glyph};

/// Render Markdown `src` into styled, hard-wrapped rows at `width`
/// columns. Blocks are separated by a single blank line.
pub(super) fn render(src: &str, width: usize) -> Rows {
    let normalized = src.replace("\r\n", "\n").replace('\r', "\n");
    BlockRenderer {
        lines: normalized.split('\n').collect(),
        i: 0,
        width: width.max(1),
        out: Rows::default(),
        prev_block: false,
    }
    .run()
}

/// Owns the output, the cursor over source lines, and the between-blocks
/// separator state, so each block kind is a method instead of an arm in a
/// 255-line dispatcher.
struct BlockRenderer<'a> {
    lines: Vec<&'a str>,
    i: usize,
    width: usize,
    out: Rows,
    prev_block: bool,
}

impl<'a> BlockRenderer<'a> {
    fn run(mut self) -> Rows {
        while self.i < self.lines.len() {
            let raw = self.lines[self.i];
            if raw.trim().is_empty() {
                self.i += 1;
                continue;
            }
            let comments = comment_only_lines(&self.lines[self.i..]);
            if comments > 0 {
                self.i += comments;
                continue;
            }
            self.sep();
            if let Some((fence_char, lang)) = parse_fence(raw) {
                self.fence(fence_char, lang);
            } else if is_hr(raw.trim()) {
                self.rule();
            } else if let Some((level, text)) = parse_heading(raw) {
                self.heading(level, text);
            } else if parse_quote(raw).is_some() {
                self.quote();
            } else if parse_ul(raw).is_some() || parse_ol(raw).is_some() {
                self.list();
            } else if table::starts(&self.lines[self.i..]) {
                self.table();
            } else {
                self.paragraph();
            }
            self.prev_block = true;
        }
        self.out
    }

    /// One blank line between blocks.
    fn sep(&mut self) {
        if self.prev_block {
            self.out.push(Line::raw(""));
        }
    }

    fn fence(&mut self, fence_char: char, lang: &str) {
        self.i += 1;
        let body_start = self.i;
        while self.i < self.lines.len() && !is_closing_fence(self.lines[self.i], fence_char) {
            self.i += 1;
        }
        let body = &self.lines[body_start..self.i];
        if self.i < self.lines.len() {
            self.i += 1; // consume the closing fence
        }

        if is_markdown_lang(lang) {
            // A markdown-tagged fence is CONTENT, not code — models wrap
            // whole documents in one (`cat README.md` answers). Render it
            // like any other prose instead of quoting it into a code
            // gutter. Terminates: the body is strictly smaller than the
            // input, so nested fences bottom out.
            let body = body.join("\n");
            self.out.append(render(&body, self.width));
        } else {
            if !lang.is_empty() {
                self.out.push(Line::from(dim(lang)));
            }
            let gutter_w = 2; // "│ "
            let code_max = self.width.saturating_sub(gutter_w).max(1);
            for line in body {
                // WRAP, never truncate: painted output can end up in
                // immutable terminal scrollback, so a clipped code line is
                // content lost forever, not just content hidden.
                for (at, row) in wrap_plain(line, code_max).into_iter().enumerate() {
                    let row = Line::from(vec![
                        dim(format!("{} ", glyph::V)),
                        Span::styled(row, Style::default().fg(theme::muted())),
                    ]);
                    self.out.push_row(row, gutter_w, Seam::nth(at, 0));
                }
            }
        }
    }

    fn rule(&mut self) {
        self.out.push(Line::from(dim(glyph::H.repeat(self.width))));
        self.i += 1;
    }

    fn heading(&mut self, level: usize, text: &str) {
        let spans = parse_inline(text);
        let head_lines = wrap_inline(&spans, self.width, &Indent::default(), &Indent::default());
        let first_w = head_lines.first().map_or(0, line_width);
        // Re-paint each span heading-colored + bold.
        self.out.append(head_lines.restyled(|style| {
            Style::default()
                .fg(theme::ink())
                .add_modifier(Modifier::BOLD | (style.add_modifier & Modifier::UNDERLINED))
        }));
        if level == 1 {
            let ulen = first_w.min(self.width).max(1);
            self.out.push(Line::from(Span::styled(
                glyph::H.repeat(ulen),
                Style::default()
                    .fg(theme::ink())
                    .add_modifier(Modifier::UNDERLINED),
            )));
        }
        self.i += 1;
    }

    /// Consume consecutive quote lines into one wrapped, dim block.
    fn quote(&mut self) {
        let mut quote_lines: Vec<String> = Vec::new();
        while self.i < self.lines.len() {
            match parse_quote(self.lines[self.i]) {
                Some(q) => {
                    quote_lines.push(q);
                    self.i += 1;
                }
                None => break,
            }
        }
        let spans = parse_inline(&quote_lines.join(" "));
        let wrapped = wrap_inline(
            &spans,
            self.width.saturating_sub(2).max(1),
            &Indent::default(),
            &Indent::default(),
        );
        let quoted = wrapped.restyled(|style| {
            Style::default()
                .fg(theme::dim())
                .add_modifier(style.add_modifier & Modifier::UNDERLINED)
        });
        let rail = dim(format!("{} ", glyph::V));
        self.out.append(quoted.behind(|_| rail.clone()));
    }

    /// Consume the contiguous list region (unordered, ordered, tasks).
    fn list(&mut self) {
        while self.i < self.lines.len() {
            let ll = self.lines[self.i];
            // A LOOSE list: models routinely pad every item with a blank
            // line ("1. a\n\n2. b"). Blank lines are swallowed while the
            // next non-blank line is still a list item, so the list stays
            // tight — one row per item — instead of one gap per bullet.
            if ll.trim().is_empty() {
                let mut j = self.i + 1;
                while j < self.lines.len() && self.lines[j].trim().is_empty() {
                    j += 1;
                }
                if j < self.lines.len()
                    && (parse_ul(self.lines[j]).is_some() || parse_ol(self.lines[j]).is_some())
                {
                    self.i = j;
                    continue;
                }
                break;
            }
            let ul = parse_ul(ll);
            let ol = parse_ol(ll);
            if ul.is_none() && ol.is_none() {
                break;
            }
            let (indent_str, body) = match (&ul, &ol) {
                (Some((ind, b)), _) => (ind.clone(), b.clone()),
                (_, Some((ind, _, b))) => (ind.clone(), b.clone()),
                _ => unreachable!(),
            };
            let level = indent_str.replace('\t', "  ").chars().count() / 2;
            let pad = "  ".repeat(level);

            // Task-list items: "- [ ] todo" / "- [x] done".
            let task = ul.as_ref().and_then(|_| parse_task(&body));
            let content = match &task {
                Some((_, c)) => c.clone(),
                None => body.clone(),
            };

            let marker: Span<'static> = if let Some((checked, _)) = &task {
                if *checked {
                    Span::styled("☑ ".to_string(), Style::default().fg(theme::success()))
                } else {
                    Span::styled("☐ ".to_string(), Style::default().fg(theme::dim()))
                }
            } else if ul.is_some() {
                Span::styled("• ".to_string(), Style::default().fg(theme::brand_soft()))
            } else {
                let num = ol.as_ref().map(|(_, n, _)| n.clone()).unwrap_or_default();
                Span::styled(format!("{num}. "), Style::default().fg(theme::brand_soft()))
            };
            let marker_w = cw(marker.content.as_ref());

            let mut first_spans = Vec::new();
            if !pad.is_empty() {
                first_spans.push(Span::raw(pad.clone()));
            }
            first_spans.push(marker);
            let first = Indent {
                width: cw(&pad) + marker_w,
                spans: first_spans,
            };
            let cont = Indent {
                width: cw(&pad) + marker_w,
                spans: vec![Span::raw(format!("{}{}", pad, " ".repeat(marker_w)))],
            };
            let spans = parse_inline(&content);
            self.out
                .append(wrap_inline(&spans, self.width, &first, &cont));
            self.i += 1;
        }
    }

    fn table(&mut self) {
        let (lines, used) = table::render(&self.lines[self.i..], self.width);
        self.out.append(lines);
        self.i += used;
    }

    /// Gather consecutive non-blank, non-special lines into one paragraph.
    fn paragraph(&mut self) {
        let mut para: Vec<String> = Vec::new();
        while self.i < self.lines.len() {
            let pl = self.lines[self.i];
            if pl.trim().is_empty() || opens_block(pl) || table::starts(&self.lines[self.i..]) {
                break;
            }
            para.push(pl.trim().to_string());
            self.i += 1;
        }
        let spans = parse_inline(&para.join(" "));
        let plain = Indent::default();
        self.out
            .append(wrap_inline(&spans, self.width, &plain, &plain));
    }
}

pub(super) fn dim(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), Style::default().fg(theme::dim()))
}

// ── block matchers (regex-free) ────────────────────────────────────────────

/// Whether `line` opens a heading, fence, rule, quote or list: where a
/// paragraph or a table's body ends.
pub(super) fn opens_block(line: &str) -> bool {
    parse_heading(line).is_some()
        || parse_fence(line).is_some()
        || is_hr(line.trim())
        || parse_quote(line).is_some()
        || parse_ul(line).is_some()
        || parse_ol(line).is_some()
}

fn is_hr(s: &str) -> bool {
    let c = s.chars().next();
    matches!(c, Some('-') | Some('*') | Some('_'))
        && s.len() >= 3
        && s.chars().all(|ch| Some(ch) == c)
}

fn parse_heading(s: &str) -> Option<(usize, &str)> {
    let hashes = s.chars().take_while(|&c| c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &s[hashes..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    Some((hashes, rest.trim_start()))
}

fn parse_quote(s: &str) -> Option<String> {
    let rest = s.strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest).to_string())
}

/// `(indent, body)` for an unordered-list item.
fn parse_ul(s: &str) -> Option<(String, String)> {
    let indent: String = s.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
    let rest = &s[indent.len()..];
    let marker = rest.chars().next()?;
    if marker != '-' && marker != '*' && marker != '+' {
        return None;
    }
    let after = &rest[1..];
    if !after.starts_with(' ') {
        return None;
    }
    Some((indent, after.trim_start().to_string()))
}

/// `(indent, number, body)` for an ordered-list item.
fn parse_ol(s: &str) -> Option<(String, String, String)> {
    let indent: String = s.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
    let rest = &s[indent.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = &rest[digits.len()..];
    let after = after.strip_prefix('.')?;
    if !after.starts_with(' ') {
        return None;
    }
    Some((indent, digits, after.trim_start().to_string()))
}

/// `(checked, content)` for a task-list body like `[ ] todo` / `[x] done`.
fn parse_task(body: &str) -> Option<(bool, String)> {
    let rest = body.strip_prefix('[')?;
    let mark = rest.chars().next()?;
    let rest = &rest[mark.len_utf8()..];
    let rest = rest.strip_prefix(']')?;
    if !rest.starts_with(' ') {
        return None;
    }
    let checked = mark == 'x' || mark == 'X';
    if mark != ' ' && !checked {
        return None;
    }
    Some((checked, rest.trim_start().to_string()))
}
