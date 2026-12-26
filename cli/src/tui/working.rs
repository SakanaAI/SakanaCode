//! The working words — the bottom line of the live region.
//!
//! The live region above the composer is ALWAYS two lines: the fish's open
//! water on top, and this words line under it — empty at rest, so a turn
//! starting or ending never adds, removes, or shifts anything. While a turn
//! runs it says what is happening — `Working`, or `Running bash` while a
//! tool runs — with a band of light sweeping across it (the swimming fish
//! above is the decoration), and a dim metric tail — elapsed
//! time and the interrupt hint — at a fixed left margin. A narrow terminal
//! drops the hint, then the time, before it would cut the line. Compaction
//! wears water blue. The protocol has no token-count stream, so the tokens
//! segment is dropped.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::theme::{self, glyph};
use super::ui;

/// What the line says while the model works and no tool runs.
const WORKING: &str = "Working";

/// Format whole seconds compactly: `48s`, `2m 14s`.
pub(super) fn fmt_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

/// The working words: activity + elapsed + key hints.
/// `activity` says what runs (`Running bash`), or `None` while the model
/// works. `frame` is the UI animation frame driving the sweep.
pub fn working_line(
    elapsed_secs: u64,
    activity: Option<&str>,
    hints: &[&str],
    frame: u64,
    width: usize,
) -> Line<'static> {
    let verb = activity.filter(|a| !a.is_empty()).unwrap_or(WORKING);
    words_line(verb, theme::brand_soft(), elapsed_secs, hints, frame, width)
}

/// The compacting words, in water-blue so compaction reads as a different
/// activity from a model turn (the fish above wears the same blue).
pub fn compacting_line(
    elapsed_secs: u64,
    hints: &[&str],
    frame: u64,
    width: usize,
) -> Line<'static> {
    words_line(
        "Compacting the context",
        theme::water(),
        elapsed_secs,
        hints,
        frame,
        width,
    )
}

/// Cells of quiet between one pass of the sweep and the next.
const SWEEP_REST: usize = 10;

/// The color of the verb cell `distance` cells from the sweep's bright
/// center: ink at the center, the accent beside it, muted everywhere else.
fn sweep_color(distance: usize, accent: Color) -> Color {
    match distance {
        0 => theme::ink(),
        1 | 2 => accent,
        _ => theme::muted(),
    }
}

/// One words line: the verb with a band of light sweeping across it, then the
/// dim elapsed/hint tail — at the fixed margin, shared by working and
/// compacting so the two align glyph-for-glyph.
fn words_line(
    verb: &str,
    accent: Color,
    elapsed_secs: u64,
    hints: &[&str],
    frame: u64,
    width: usize,
) -> Line<'static> {
    let len = verb.chars().count();
    let center = (frame % (len + SWEEP_REST) as u64) as usize;
    let mut spans = vec![Span::raw(ui::MARGIN)];
    spans.extend(verb.chars().enumerate().map(|(i, c)| {
        Span::styled(
            c.to_string(),
            Style::default().fg(sweep_color(i.abs_diff(center), accent)),
        )
    }));
    spans.push(Span::styled("…", Style::default().fg(theme::dim())));
    let elapsed = fmt_elapsed(elapsed_secs);
    let room = width.saturating_sub(ui::MARGIN.len() + ui::cols(verb) + 1);
    // The last hint goes first, then the next, then the time.
    let tail = (0..=hints.len())
        .rev()
        .map(|n| {
            let mut tail = format!("  ({elapsed}");
            for hint in &hints[..n] {
                tail.push_str(&format!(" {} {hint}", glyph::DOT));
            }
            tail + ")"
        })
        .find(|tail| ui::cols(tail) <= room);
    if let Some(tail) = tail {
        spans.push(Span::styled(tail, Style::default().fg(theme::dim())));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// Both word lines share the fixed margin and carry their hints.
    #[test]
    fn words_share_the_margin_and_their_hints() {
        let work = flat(&working_line(12, None, &["esc interrupt"], 0, 80));
        let compact = flat(&compacting_line(3, &["esc cancel"], 0, 80));
        assert_eq!(work, "  Working…  (12s · esc interrupt)");
        assert!(compact.starts_with("  Compacting the context…"));
        assert!(compact.contains("esc cancel"));
    }

    /// A narrow terminal keeps the words and drops the hint, then the time.
    #[test]
    fn the_tail_sheds_the_hint_then_the_time() {
        let at = |width| {
            flat(&working_line(
                12,
                Some("Running bash"),
                &["esc interrupt"],
                0,
                width,
            ))
        };
        assert_eq!(at(38), "  Running bash…  (12s · esc interrupt)");
        assert_eq!(at(37), "  Running bash…  (12s)");
        assert_eq!(at(21), "  Running bash…");

        // Several hints drop from the last.
        let at = |width| {
            flat(&working_line(
                12,
                Some("Running bash"),
                &["esc interrupt", "ctrl+o tool calls"],
                0,
                width,
            ))
        };
        assert_eq!(
            at(80),
            "  Running bash…  (12s · esc interrupt · ctrl+o tool calls)"
        );
        assert_eq!(at(40), "  Running bash…  (12s · esc interrupt)");
    }

    /// What runs replaces the plain `Working`; it never cycles on its own.
    #[test]
    fn activity_replaces_working() {
        assert!(flat(&working_line(0, Some("Running bash"), &[], 0, 80)).contains("Running bash"));
        assert_eq!(
            flat(&working_line(5, None, &[], 0, 80)),
            flat(&working_line(55, None, &[], 0, 80)).replace("55s", "5s")
        );
    }

    /// The sweep is one ink cell flanked by the accent, moving a cell per
    /// frame; compacting sweeps in water-blue.
    #[test]
    fn the_sweep_moves_across_the_verb() {
        let colors =
            |l: Line| -> Vec<Option<Color>> { l.spans[1..5].iter().map(|s| s.style.fg).collect() };
        assert_eq!(
            colors(working_line(0, Some("bash"), &[], 0, 80)),
            [
                theme::ink(),
                theme::brand_soft(),
                theme::brand_soft(),
                theme::muted()
            ]
            .map(Some)
        );
        assert_eq!(
            colors(working_line(0, Some("bash"), &[], 3, 80)),
            [
                theme::muted(),
                theme::brand_soft(),
                theme::brand_soft(),
                theme::ink()
            ]
            .map(Some)
        );
        assert_eq!(
            compacting_line(3, &["esc cancel"], 0, 80).spans[2].style.fg,
            Some(theme::water())
        );
    }

    /// Elapsed formats as seconds, then minutes and seconds.
    #[test]
    fn elapsed_formats_compactly() {
        assert!(flat(&working_line(59, None, &[], 0, 80)).contains("(59s"));
        assert!(flat(&working_line(61, None, &[], 0, 80)).contains("(1m 01s"));
    }
}
