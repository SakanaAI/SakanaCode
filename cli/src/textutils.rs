//! Text helpers every frontend shares: flattening to one line and clipping
//! to a display width.

use unicode_width::UnicodeWidthChar;

/// `text` in at most `max` display columns, cut with an ellipsis when longer.
/// A wide glyph that would straddle the edge is dropped whole.
pub(crate) fn clip_text(text: &str, max: usize) -> String {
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

/// `s` on one line: each run of whitespace is one space.
pub(crate) fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Flatten whitespace and clip to `max` chars, appending `…` on overflow.
pub(crate) fn one_line_clip(s: &str, max: usize) -> String {
    clip_text(&one_line(s), max)
}

#[cfg(test)]
mod tests {
    use super::one_line_clip;

    #[test]
    fn one_line_clip_flattens_and_clips() {
        assert_eq!(one_line_clip("a b   c", 80), "a b c");
        let clipped = one_line_clip(&"x".repeat(200), 10);
        assert_eq!(clipped.chars().count(), 10);
        assert!(clipped.ends_with('…'));
    }
}
