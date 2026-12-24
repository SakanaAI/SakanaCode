//! Terminal Markdown renderer.
//!
//! Turns a Markdown source string into styled, hard-wrapped ratatui `Line`s.
//! It covers the block and inline constructs an assistant actually emits and
//! nothing more — no real syntax highlighting. Each concern lives in its own
//! module: styled spans in [`inline`], block dispatch in [`block`], GFM
//! tables in [`table`], column-aware wrapping in [`wrap`], fence primitives
//! (shared by rendering, streaming, and the resize tail cut) in [`fence`],
//! and stream-commit boundaries in [`stream`].
//!
//! Wrapping measures terminal display columns. Inline parsing produces
//! plain-text `Span`s carrying styles; wrapping happens on the plain text,
//! so a wrapped `**bold**` span stays bold on every line it spans.

mod block;
mod fence;
mod inline;
mod stream;
mod table;
mod wrap;

pub(in crate::tui) use fence::tail_source;
#[cfg(test)]
pub(in crate::tui) use stream::stream_commit_boundary;
pub(in crate::tui) use stream::{visible_live, BoundaryScanner};
#[cfg(test)]
pub(in crate::tui) use wrap::wrap_words;
pub(in crate::tui) use wrap::{wrap_plain, wrap_words_seamed};

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use super::rows::Rows;

// Inline words cannot contain newlines. The terminal unpacks this after wrapping.
pub(super) fn split_link<'a>(span: &'a Span<'_>) -> (&'a str, Option<&'a str>) {
    let text = span.content.as_ref();
    text.strip_prefix('\n')
        .filter(|_| span.style.add_modifier.contains(Modifier::UNDERLINED))
        .and_then(|text| text.split_once('\n'))
        .map_or((text, None), |(url, label)| (label, Some(url)))
}

fn line_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| wrap::cw(split_link(span).0))
        .sum()
}

/// Render Markdown `src` into styled, hard-wrapped rows at `width`
/// columns. Blocks are separated by a single blank line.
pub(super) fn render_markdown(src: &str, width: usize) -> Rows {
    block::render(src, width)
}

// ────────────────────────────────────────────────────────────────────────────
// Tests.
//
// ratatui renders styled `Line`s, so the suite rebuilds plain text from spans
// (`plain`/`lines_plain`) and measures terminal display columns (`line_width`),
// mirroring `cw`. Style assertions read `Span.style` / `span_style` directly.
#[cfg(test)]
mod tests {
    use ratatui::style::Modifier;
    use ratatui::text::Span;
    use unicode_width::UnicodeWidthStr;

    use super::inline::{parse_inline, span_style, InlineSpan};
    use super::wrap::{cw, wrap_inline, Indent};
    use super::*;
    use crate::tui::theme::{self, glyph};

    /// Rebuild a line's visible text from its spans.
    fn plain(line: &Line) -> String {
        line.spans.iter().map(|span| split_link(span).0).collect()
    }
    fn lines_plain(lines: &[Line]) -> Vec<String> {
        lines.iter().map(plain).collect()
    }
    fn assert_fits(lines: &[Line], width: usize) {
        for l in lines {
            assert!(
                line_width(l) <= width,
                "line {:?} exceeds width {width}",
                plain(l)
            );
        }
    }

    /// `tail_source` bounds by source lines and re-opens a fence the cut
    /// landed inside, so the trimmed tail keeps its code treatment.
    #[test]
    fn tail_source_keeps_fence_context() {
        let src = "intro\n\n```rust\na\nb\nc\nd\n```\ntail";
        let whole = tail_source(src, 100);
        assert!(matches!(whole, std::borrow::Cow::Borrowed(_)));
        assert_eq!(whole.len(), src.len(), "small blocks pass through");

        let t = tail_source(src, 3);
        assert!(t.starts_with("```rust\n"), "fence re-opened: {t:?}");
        assert!(t.contains("d\n```") && t.ends_with("tail"));
        assert!(!t.contains("intro"), "prefix dropped");

        // A cut OUTSIDE any fence is a plain borrowed slice.
        let t = tail_source("one\ntwo\nthree", 1);
        assert_eq!(t.as_ref(), "three");
    }

    /// The stream-commit boundary sits after the LAST blank line outside a
    /// fence; blanks inside an open fence are not boundaries.
    #[test]
    fn stream_boundary_respects_fences() {
        assert_eq!(stream_commit_boundary("no blanks yet"), 0);
        assert_eq!(stream_commit_boundary("para\n\ntail"), 6);
        assert_eq!(
            stream_commit_boundary("```\ncode\n\nmore\n```\ntail"),
            0,
            "a blank inside a fence must not split it"
        );
        assert_eq!(stream_commit_boundary("```\ncode\n```\n\ntail"), 14);
        // A trailing blank not yet newline-terminated is not a boundary —
        // the stream may still be mid-way through the separator.
        assert_eq!(stream_commit_boundary("para\n\n"), 6);
    }

    /// A `markdown` fence is transparent to the scanner — models wrap whole
    /// replies in one, and an opaque guard would starve the incremental
    /// commit for the entire message.
    #[test]
    fn stream_boundary_sees_through_markdown_fences() {
        let s = "```markdown\n# Title\n\ntail";
        assert_eq!(stream_commit_boundary(s), 21);
        // ...but a real code fence inside still guards its blanks.
        let s = "```markdown\nintro\n\n```bash\na\n\nb\n```\ntail";
        assert_eq!(stream_commit_boundary(s), 19);
    }

    /// The two render properties the transparent scanner relies on: an
    /// UNCLOSED md opener renders its body as content, and a stray bare
    /// closer renders as nothing.
    #[test]
    fn md_fence_chunk_render_properties() {
        let lines = render_markdown("```markdown\n# Title", 40);
        let flat = lines_plain(&lines).join("\n");
        assert!(flat.contains("Title") && !flat.contains("# Title"));
        assert!(!flat.contains("```"));

        let lines = render_markdown("```", 40);
        let flat = lines_plain(&lines).join("\n");
        assert!(flat.trim().is_empty(), "stray closer invisible: {flat:?}");
    }

    /// A `markdown`/`md` fence is CONTENT, not code: rendered like prose —
    /// headings styled, paragraphs word-wrapped, no gutter, no label.
    #[test]
    fn markdown_fence_renders_as_content() {
        for lang in ["markdown", "md"] {
            let src = format!("```{lang}\n# Title\n\nsome paragraph here\n```");
            let lines = render_markdown(&src, 40);
            let flat = lines_plain(&lines).join("\n");
            assert!(
                flat.contains("Title") && !flat.contains("# Title"),
                "heading rendered, hash stripped: {flat}"
            );
            assert!(flat.contains("some paragraph here"));
            assert!(
                !flat.contains(&format!("{} ", glyph::V)),
                "no code gutter: {flat}"
            );
            assert!(
                !lines_plain(&lines).iter().any(|l| l.trim() == lang),
                "no language label: {flat}"
            );
        }
    }

    // ── fenced code wrapping ───────────────────────────────────────────────

    /// A code line longer than the width WRAPS across gutter rows — no `…`,
    /// no lost columns. Clipped code in immutable scrollback is content
    /// lost forever.
    #[test]
    fn fenced_code_wraps_instead_of_truncating() {
        let long = "x".repeat(50);
        let src = format!("```\n{long}\n```");
        let lines = render_markdown(&src, 24);
        let flat = lines_plain(&lines).join("\n");
        assert!(!flat.contains('…'), "no truncation marker: {flat}");
        assert_eq!(
            flat.matches('x').count(),
            50,
            "every column survives: {flat}"
        );
        assert_fits(&lines, 24);
        // Continuation rows keep the code gutter.
        let gutters = lines_plain(&lines)
            .iter()
            .filter(|l| l.starts_with(&format!("{} ", glyph::V)))
            .count();
        assert!(gutters >= 3, "wrapped rows carry the gutter: {flat}");
    }

    /// `wrap_plain` is display-width aware and never drops characters.
    #[test]
    fn wrap_plain_preserves_content_and_width() {
        assert_eq!(wrap_plain("", 10), vec![""]);
        assert_eq!(wrap_plain("short", 10), vec!["short"]);
        let rows = wrap_plain(&"ab".repeat(12), 10);
        assert_eq!(rows.join(""), "ab".repeat(12));
        assert!(rows.iter().all(|r| r.width() <= 10));
        // CJK: two columns per glyph — rows still fit.
        let rows = wrap_plain(&"日本語のテキスト".repeat(3), 10);
        assert!(rows.iter().all(|r| r.width() <= 10));
        assert_eq!(rows.join(""), "日本語のテキスト".repeat(3));
    }

    /// `wrap_words` breaks at spaces, hard-breaking only a word wider than
    /// a row, and keeps every other character.
    #[test]
    fn wrap_words_breaks_at_spaces() {
        assert_eq!(wrap_words("", 10), vec![""]);
        assert_eq!(
            wrap_words("try again later", 10),
            vec!["try again", "later"]
        );
        assert_eq!(wrap_words("a  b", 10), vec!["a  b"], "inner runs kept");
        assert_eq!(
            wrap_words("see https://x.example/billing now", 12),
            vec!["see", "https://x.ex", "ample/billin", "g now"],
        );
    }

    // ── cw (visible width) ─────────────────────────────────────────────────
    #[test]
    fn cw_counts_visible_width() {
        // Span text carries no ANSI; width is terminal display columns.
        assert_eq!(cw("hi"), 2);
        assert_eq!(cw("plain"), 5);
        assert_eq!(cw("日本"), 4);
    }

    // ── parse_inline ───────────────────────────────────────────────────────
    #[test]
    fn parse_inline_bold() {
        for src in ["**hi**", "__hi__"] {
            let spans = parse_inline(src);
            assert_eq!(spans.len(), 1, "{src}");
            assert_eq!(spans[0].text, "hi");
            assert!(spans[0].bold && !spans[0].italic && !spans[0].code, "{src}");
        }
    }

    #[test]
    fn parse_inline_italic() {
        for src in ["*hi*", "_hi_"] {
            let spans = parse_inline(src);
            assert_eq!(spans.len(), 1, "{src}");
            assert_eq!(spans[0].text, "hi");
            assert!(spans[0].italic && !spans[0].bold, "{src}");
        }
    }

    #[test]
    fn parse_inline_code() {
        let spans = parse_inline("`code`");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "code");
        assert!(spans[0].code);
    }

    #[test]
    fn parse_inline_strike() {
        let spans = parse_inline("~~no~~");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "no");
        assert!(spans[0].strike);
    }

    #[test]
    fn parse_inline_link() {
        let spans = parse_inline("[t](http://x)");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "t");
        assert_eq!(spans[0].link.as_deref(), Some("http://x"));
    }

    #[test]
    fn bare_urls_keep_prose_punctuation_and_markdown_styles() {
        let src = "**(https://example.com/a_(b)).** _HTTP://example.org_ `https://example.net`";
        let spans = parse_inline(src);
        let links: Vec<_> = spans.iter().filter(|span| span.link.is_some()).collect();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].link.as_deref(), Some("https://example.com/a_(b)"));
        assert!(links[0].bold);
        assert_eq!(links[1].link.as_deref(), Some("HTTP://example.org"));
        assert!(links[1].italic);
        assert!(spans.last().is_some_and(|span| span.code));
        let visible: String = spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(
            visible,
            "(https://example.com/a_(b)). HTTP://example.org https://example.net"
        );
    }

    #[test]
    fn parse_inline_code_no_nesting() {
        // Backtick contents stay literal — no nested bold/italic parsing.
        let spans = parse_inline("`a *b* c`");
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "a *b* c");
        assert!(spans[0].code && !spans[0].bold && !spans[0].italic);
    }

    #[test]
    fn parse_inline_unmatched_literal() {
        let spans = parse_inline("a [b](c");
        let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert!(joined.contains("[b](c"), "got {joined:?}");
    }

    #[test]
    fn parse_inline_unmatched_emphasis_markers_are_literal() {
        for src in ["2 * 3 = 6", "a **b", "a _ b _", "snake_case_ident"] {
            let spans = parse_inline(src);
            let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(joined, src, "text changed for {src:?}");
            assert!(
                spans.iter().all(|s| !s.bold && !s.italic && !s.strike),
                "unmatched markers must not leak style for {src:?}"
            );
        }
    }

    #[test]
    fn invalid_image_keeps_bang_literal() {
        let spans = parse_inline("![missing close");
        let joined: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "![missing close");
    }

    // ── span styling ─────────────────────────────────────────────────────────
    #[test]
    fn span_styles_by_kind() {
        let code = span_style(&InlineSpan {
            text: "x".into(),
            bold: false,
            italic: false,
            code: true,
            strike: false,
            link: None,
        });
        assert_eq!(code.fg, Some(theme::tool()));

        let link = span_style(&InlineSpan {
            text: "x".into(),
            bold: false,
            italic: false,
            code: false,
            strike: false,
            link: Some("https://example.com".into()),
        });
        assert_eq!(link.fg, Some(theme::link()));
        assert!(link.add_modifier.contains(Modifier::UNDERLINED));

        let strike = span_style(&InlineSpan::plain("x".into(), false, false, true));
        assert_eq!(strike.fg, Some(theme::dim()));
        assert!(strike.add_modifier.contains(Modifier::CROSSED_OUT));

        let bold = span_style(&InlineSpan::plain("x".into(), true, false, false));
        assert!(bold.add_modifier.contains(Modifier::BOLD));
    }

    // ── render_markdown — inline styling ─────────────────────────────────────
    #[test]
    fn render_strips_markers_keeps_text() {
        let lines = render_markdown("**hi** _there_ `code`", 80);
        let joined = lines_plain(&lines).join("\n");
        assert!(joined.contains("hi"));
        assert!(joined.contains("there"));
        assert!(joined.contains("code"));
        assert!(!joined.contains("**hi**"));
        assert!(!joined.contains("`code`"));
    }

    /// A pragma a module asked for (`@std/session-title`) never reaches the
    /// screen, wherever in the reply it lands; code keeps its comments.
    #[test]
    fn html_comments_are_hidden_outside_code() {
        let pragma = r#"<!--pragma[@std/session-title] {"title":"Rust errors"}-->"#;
        let own_block = render_markdown(&format!("Done.\n\n{pragma}"), 80);
        assert_eq!(lines_plain(&own_block), ["Done."]);
        let inline = render_markdown(&format!("Done. {pragma}"), 80);
        assert_eq!(lines_plain(&inline)[0].trim_end(), "Done.");
        assert!(render_markdown(pragma, 80).is_empty());
        let split = "Done.\n\n<!-- pragma[@std/session-title]\n{\"title\":\"Rust\"} -->";
        assert_eq!(lines_plain(&render_markdown(split, 80)), ["Done."]);
        let gapped =
            "Done.\n\n<!-- pragma[@std/session-title]\n\n{\"title\":\"Rust\"} -->\n\nMore.";
        assert_eq!(
            lines_plain(&render_markdown(gapped, 80)),
            ["Done.", "", "More."]
        );

        let code = lines_plain(&render_markdown("`<!-- a -->`\n\n```\n<!-- b -->\n```", 80));
        assert!(code[0].contains("<!-- a -->"));
        assert!(code.last().unwrap().contains("<!-- b -->"));
        // Unclosed, it is ordinary text.
        let open = render_markdown("see <!-- here", 80);
        assert_eq!(lines_plain(&open), ["see <!-- here"]);
    }

    #[test]
    fn render_link_keeps_url_out_of_visible_text() {
        let lines = render_markdown("see [docs](http://example.com)", 80);
        let joined = lines_plain(&lines).join("\n");
        assert!(joined.contains("docs"));
        assert!(!joined.contains("http://example.com"));
    }

    // ── headings ────────────────────────────────────────────────────────────
    #[test]
    fn heading_strips_hash() {
        let lines = render_markdown("## Section Title", 80);
        assert_eq!(plain(&lines[0]), "Section Title");
        assert!(!plain(&lines[0]).contains('#'));
        assert_eq!(lines[0].spans[0].style.fg, Some(theme::ink()));
        assert!(lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
    }

    #[test]
    fn h1_underline_rule() {
        let lines = render_markdown("# Big", 80);
        assert_eq!(plain(&lines[0]), "Big");
        let rule = plain(&lines[1]);
        assert!(!rule.is_empty() && rule.chars().all(|c| c == '─'));
        assert_eq!(rule.chars().count(), line_width(&lines[0]));
    }

    // ── lists ───────────────────────────────────────────────────────────────
    #[test]
    fn unordered_bullets() {
        let lines = render_markdown("- one\n- two", 80);
        assert_eq!(plain(&lines[0]), "• one");
        assert_eq!(plain(&lines[1]), "• two");
    }

    #[test]
    fn ordered_kept() {
        let lines = render_markdown("1. first\n2. second", 80);
        assert_eq!(plain(&lines[0]), "1. first");
        assert_eq!(plain(&lines[1]), "2. second");
    }

    #[test]
    fn nested_list_indent() {
        let lines = render_markdown("- top\n  - nested", 80);
        assert_eq!(plain(&lines[0]), "• top");
        assert_eq!(plain(&lines[1]), "  • nested");
    }

    #[test]
    fn list_wrap_continuation_aligns() {
        let lines = render_markdown("- alpha beta gamma delta", 12);
        assert!(plain(&lines[0]).starts_with("• "));
        assert!(plain(&lines[1]).starts_with("  "));
        assert!(!plain(&lines[1]).contains('•'));
        assert_fits(&lines, 12);
    }

    // ── blockquote ──────────────────────────────────────────────────────────
    #[test]
    fn blockquote_gutter() {
        let lines = render_markdown("> quoted text", 80);
        assert!(plain(&lines[0]).starts_with("│ "));
        assert!(plain(&lines[0]).contains("quoted text"));
    }

    // ── fenced code ─────────────────────────────────────────────────────────
    #[test]
    fn fence_no_inline_parse() {
        let lines = render_markdown("```\nconst x = `code`;\n```", 80);
        let texts = lines_plain(&lines);
        assert!(texts.iter().any(|l| l.contains("`code`")), "{texts:?}");
        assert!(texts[0].starts_with("│ "));
    }

    #[test]
    fn fence_lang_label() {
        let lines = render_markdown("```ts\nlet a = 1;\n```", 80);
        assert_eq!(plain(&lines[0]), "ts");
        assert!(plain(&lines[1]).starts_with("│ "));
    }

    #[test]
    fn fence_long_line_wraps_full_content() {
        let long = "x".repeat(200);
        let lines = render_markdown(&format!("```\n{long}\n```"), 20);
        assert_fits(&lines, 20);
        let flat = lines_plain(&lines).join("");
        assert_eq!(flat.matches('x').count(), 200, "no column dropped");
        assert!(!flat.contains('…'));
    }

    // ── horizontal rule ─────────────────────────────────────────────────────
    #[test]
    fn hr_full_width() {
        assert_eq!(plain(&render_markdown("---", 30)[0]), "─".repeat(30));
        assert_eq!(plain(&render_markdown("***", 10)[0]), "─".repeat(10));
        assert_eq!(plain(&render_markdown("___", 10)[0]), "─".repeat(10));
    }

    // ── wrapping width invariants ───────────────────────────────────────────
    #[test]
    fn paragraph_wraps_to_width() {
        let para = "the quick brown fox jumps over the lazy dog repeatedly today";
        let lines = render_markdown(para, 20);
        assert_fits(&lines, 20);
        assert!(lines.len() > 1);
    }

    #[test]
    fn hard_wraps_single_long_word() {
        let word = "supercalifragilisticexpialidocious";
        let lines = render_markdown(word, 10);
        assert_fits(&lines, 10);
        assert!(lines.len() > 1);
        assert_eq!(lines_plain(&lines).join(""), word);
    }

    #[test]
    fn wraps_wide_characters_by_display_columns() {
        let text = "日本語のテキストを長く書く";
        let lines = render_markdown(text, 8);
        assert!(lines.len() > 1);
        assert_fits(&lines, 8);
        assert_eq!(lines_plain(&lines).join(""), text);
    }

    #[test]
    fn code_wrapping_respects_wide_characters() {
        let lines = render_markdown("```\n日本語日本語日本語\n```", 8);
        assert_fits(&lines, 8);
        let flat = lines_plain(&lines).join("");
        assert_eq!(flat.matches('日').count(), 3, "no glyph dropped");
        assert!(!flat.contains('…'));
    }

    #[test]
    fn blocks_blank_separated() {
        let lines = render_markdown("para one\n\npara two", 80);
        assert_eq!(lines_plain(&lines), vec!["para one", "", "para two"]);
    }

    // ── loose lists stay tight ──────────────────────────────────────────────
    // Models pad every list item with a blank line; rendering one gap per
    // bullet read as huge whitespace. Blank lines INSIDE a list collapse.
    #[test]
    fn loose_list_renders_tight() {
        let lines = render_markdown("1. first\n\n2. second\n\n3. third", 80);
        assert_eq!(
            lines_plain(&lines),
            vec!["1. first", "2. second", "3. third"]
        );
        let ul = render_markdown("- a\n\n- b\n\n\n- c", 80);
        assert_eq!(lines_plain(&ul), vec!["• a", "• b", "• c"]);
    }

    #[test]
    fn loose_list_still_separates_from_following_paragraph() {
        let lines = render_markdown("- a\n\n- b\n\nafter the list", 80);
        assert_eq!(
            lines_plain(&lines),
            vec!["• a", "• b", "", "after the list"]
        );
    }

    #[test]
    fn mixed_content_all_lines_fit() {
        let src = [
            "# Title",
            "",
            "A paragraph with **bold** and a [link](http://x.com) and some words.",
            "",
            "- list item that is fairly long and should wrap nicely here",
            "- second",
            "",
            "> a quoted blockquote line that also wraps across the width budget okay",
            "",
            "```js",
            "const reallyLongVariableNameThatExceedsWidth = 12345678901234567890;",
            "```",
            "",
            "---",
        ]
        .join("\n");
        assert_fits(&render_markdown(&src, 24), 24);
    }

    // ── wrap_inline ─────────────────────────────────────────────────────────
    #[test]
    fn wrap_inline_preserves_indent() {
        let spans = parse_inline("alpha beta gamma");
        let first = Indent {
            spans: vec![Span::raw(">> ")],
            width: 3,
        };
        let cont = Indent {
            spans: vec![Span::raw("   ")],
            width: 3,
        };
        let lines = wrap_inline(&spans, 8, &first, &cont);
        assert!(plain(&lines[0]).starts_with(">> "));
        for l in &lines[1..] {
            assert!(plain(l).starts_with("   "));
        }
    }

    #[test]
    fn wrap_inline_long_ascii_preserves_every_column() {
        let word = "abcdefgh".repeat(3_200);
        let lines = render_markdown(&word, 80);
        assert_eq!(lines.len(), 320);
        assert_fits(&lines, 80);
        assert_eq!(lines_plain(&lines).concat(), word);
    }

    #[test]
    fn wrap_inline_long_link_keeps_indents_and_metadata() {
        let href = "https://example.com";
        let spans = parse_inline(&format!("[abcdefghij]({href})"));
        let first = Indent {
            spans: vec![Span::raw("> ")],
            width: 2,
        };
        let cont = Indent {
            spans: vec![Span::raw(" ")],
            width: 1,
        };
        let lines = wrap_inline(&spans, 6, &first, &cont);
        assert_eq!(lines_plain(&lines), vec!["> abcd", " efghi", " j"]);
        for line in &lines {
            let link = &line.spans[1];
            assert_eq!(split_link(link).1, Some(href));
            assert!(link.style.add_modifier.contains(Modifier::UNDERLINED));
        }
    }

    #[test]
    fn wrap_inline_preserves_nonadditive_unicode_and_overwide_first_glyph() {
        assert_eq!(lines_plain(&render_markdown("a👩‍💻", 3)), vec!["a👩‍💻"]);
        assert_eq!(lines_plain(&render_markdown("界á", 1)), vec!["界", "á"]);
    }

    // ── coverage extras ─────────────────────────────────────────────────────
    #[test]
    fn task_list_checkboxes() {
        let lines = render_markdown("- [ ] todo\n- [x] done", 40);
        let joined = lines_plain(&lines).join("\n");
        assert!(joined.contains("☐ todo"));
        assert!(joined.contains("☑ done"));
        assert!(!joined.contains("[ ] todo"));
    }

    #[test]
    fn backslash_escapes_literal() {
        let lines = render_markdown("Not \\*bold\\* here", 40);
        let joined = lines_plain(&lines).join("\n");
        assert!(joined.contains("Not *bold* here"));
        assert!(!joined.contains("\\*"));
    }

    #[test]
    fn image_alt_text_and_autolink_url() {
        assert!(lines_plain(&render_markdown("![a pic](x.png)", 40))
            .join("\n")
            .contains("a pic"));
        assert!(lines_plain(&render_markdown("see <https://x.com>", 40))
            .join("\n")
            .contains("https://x.com"));
    }

    #[test]
    fn empty_input_empty_vec() {
        assert!(render_markdown("", 80).is_empty());
    }

    #[test]
    fn crlf_normalized() {
        let crlf = render_markdown("# Title\r\n\r\n- one\r\n- two", 80);
        let lf = render_markdown("# Title\n\n- one\n- two", 80);
        assert_eq!(lines_plain(&crlf), lines_plain(&lf));
    }

    // ── tables ──────────────────────────────────────────────────────────

    const REVIEW: &str = "| Priority | Finding | Why it matters |\n\
        |---|---|---|\n\
        | P1 | write_file checks a lexical path, then writes through ordinary filesystem calls. | Breaks the intended write boundary. |\n\
        | P2 | A failed model call emits two terminal events. | Consumers can classify one failure twice. |";

    /// A table that fits keeps its natural widths, honours the delimiter's
    /// alignment, and puts a rule under the header.
    #[test]
    fn table_renders_aligned_columns() {
        let lines = render_markdown("| a | bb |\n|---|---:|\n| 1 | 2 |", 40);
        assert_eq!(lines_plain(&lines), ["a │ bb", "──┼───", "1 │  2"]);
        assert!(lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
    }

    #[test]
    fn table_breaks_split_cells_without_changing_column_alignment() {
        let src = "| A | B |\n|---|---:|\n| top<BR />bottom | ok<br>end |\n| `<br>` | done |";
        let lines = render_markdown(src, 40);
        assert_eq!(
            lines_plain(&lines),
            [
                "A      │    B",
                "───────┼─────",
                "top    │   ok",
                "bottom │  end",
                "───────┼─────",
                "<br>   │ done"
            ]
        );
    }

    /// Long cells wrap inside their column; rules then part the body rows,
    /// and no word is lost.
    #[test]
    fn table_wraps_long_cells_within_columns() {
        let lines = render_markdown(REVIEW, 60);
        assert_fits(&lines, 60);
        let rows = lines_plain(&lines);
        assert!(rows[0].starts_with("Priority │ Finding"), "{rows:?}");
        assert!(rows[1].starts_with("─────────┼─"), "{rows:?}");
        let rules = rows.iter().filter(|r| r.contains('┼')).count();
        assert_eq!(rules, 2, "under the header and between the rows: {rows:?}");
        let text = rows.join(" ");
        for word in ["lexical", "filesystem", "boundary.", "twice."] {
            assert!(text.contains(word), "{word} lost: {rows:?}");
        }
    }

    /// Too narrow for every column to get its minimum: each row becomes a
    /// labelled block instead of a squeezed grid.
    #[test]
    fn narrow_table_falls_back_to_labelled_rows() {
        let lines = render_markdown(REVIEW, 24);
        assert_fits(&lines, 24);
        let rows = lines_plain(&lines);
        assert_eq!(rows[0], "Priority: P1");
        assert!(rows.iter().any(|r| r.is_empty()), "rows parted: {rows:?}");
        assert!(rows.iter().any(|r| r == "Priority: P2"), "{rows:?}");
    }

    /// A table right after a paragraph line starts its own block; text
    /// without a delimiter row stays a paragraph.
    #[test]
    fn table_needs_a_delimiter_and_interrupts_a_paragraph() {
        let lines = render_markdown("Intro\n| a | b |\n|---|---|\n| 1 | 2 |", 40);
        assert_eq!(
            lines_plain(&lines),
            ["Intro", "", "a │ b", "──┼──", "1 │ 2"]
        );

        let lines = render_markdown("a | b\nc | d", 40);
        assert_eq!(lines_plain(&lines), ["a | b c | d"]);
    }

    /// A table's body ends where another block starts: a heading or list
    /// item with pipes stays itself, with nothing dropped.
    #[test]
    fn table_body_stops_at_the_next_block() {
        let src = "| a | b |\n|---|---|\n| 1 | 2 |\n# Next | section | KEEP\n- item | x";
        let rows = lines_plain(&render_markdown(src, 40));
        assert_eq!(&rows[..3], ["a │ b", "──┼──", "1 │ 2"]);
        let rest = rows[3..].join("\n");
        assert!(rest.contains("Next | section | KEEP"), "{rows:?}");
        assert!(rest.contains("item | x"), "{rows:?}");
    }

    /// A header-only table too wide for the terminal lists its column names
    /// instead of overflowing.
    #[test]
    fn header_only_table_fits_a_narrow_terminal() {
        let names = [
            "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
        ];
        let src = format!("| {} |\n|{}", names.join(" | "), "---|".repeat(9));
        let lines = render_markdown(&src, 20);
        assert_fits(&lines, 20);
        assert_eq!(lines_plain(&lines), names);
    }

    /// `\|` is a literal pipe; short rows get empty cells and long rows lose
    /// their extras, as in GFM.
    #[test]
    fn table_cells_escape_pipes_and_even_out_rows() {
        let lines = render_markdown("| a \\| b | c |\n|---|---|\n| 1 |\n| 1 | 2 | 3 |", 40);
        let rows: Vec<String> = lines_plain(&lines)
            .iter()
            .map(|r| r.trim_end().to_owned())
            .collect();
        assert_eq!(rows, ["a | b │ c", "──────┼──", "1     │", "1     │ 2"]);
    }
}
