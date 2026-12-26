//! Brand palette. The single decisive red (#E10600 — the lone fish) is the
//! whole personality; everything else is ink and slate, in a dark and a
//! light palette chosen once at startup ([`init`]). Only foregrounds are
//! painted; the terminal keeps its own background. ratatui resolves truecolor
//! when the terminal supports it and degrades on its own otherwise.
//!
//! Roles are added as the surfaces that paint them land; only colors with a
//! call site live here.

use std::sync::OnceLock;

use ratatui::style::Color;

/// One color per role. The inks are lifted on dark and deepened on light, so
/// the brand red stays the only loud color on either.
struct Palette {
    brand: Color,
    brand_soft: Color,
    ink: Color,
    muted: Color,
    dim: Color,
    tool: Color,
    link: Color,
    skill: Color,
    success: Color,
    error: Color,
    warn: Color,
    water: Color,
}

const DARK: Palette = Palette {
    brand: Color::Rgb(0xE1, 0x06, 0x00),
    brand_soft: Color::Rgb(0xE0, 0x40, 0x40),
    ink: Color::Rgb(0xF4, 0xF3, 0xEE),
    muted: Color::Rgb(0x9A, 0xA0, 0xAA),
    dim: Color::Rgb(0x6B, 0x72, 0x80),
    tool: Color::Rgb(0x7F, 0xA6, 0xDC),
    link: Color::Rgb(0x6E, 0x9B, 0xF2),
    skill: Color::Rgb(0x3B, 0x82, 0xF6),
    success: Color::Rgb(0x4F, 0xB4, 0x77),
    error: Color::Rgb(0xFF, 0x51, 0x47),
    warn: Color::Rgb(0xE0, 0xA3, 0x3C),
    water: Color::Rgb(0x5F, 0x9E, 0xE8),
};

/// Brand red and the dim slate read on both backgrounds and are shared.
const LIGHT: Palette = Palette {
    brand: DARK.brand,
    brand_soft: Color::Rgb(0xC9, 0x30, 0x2C),
    ink: Color::Rgb(0x1B, 0x1C, 0x1F),
    muted: Color::Rgb(0x4A, 0x52, 0x61),
    dim: DARK.dim,
    tool: Color::Rgb(0x2D, 0x5F, 0xA6),
    link: Color::Rgb(0x1D, 0x55, 0xD0),
    skill: Color::Rgb(0x0A, 0x66, 0xFF),
    success: Color::Rgb(0x1F, 0x7A, 0x45),
    error: Color::Rgb(0xB3, 0x16, 0x0D),
    warn: Color::Rgb(0x94, 0x62, 0x00),
    water: Color::Rgb(0x1A, 0x6D, 0xBF),
};

/// `NO_COLOR`: every role is the terminal's own foreground, so no screen
/// paints a color. Emphasis that must survive (the selected row) is carried
/// by modifiers and marks, never by color alone.
const PLAIN: Palette = Palette {
    brand: Color::Reset,
    brand_soft: Color::Reset,
    ink: Color::Reset,
    muted: Color::Reset,
    dim: Color::Reset,
    tool: Color::Reset,
    link: Color::Reset,
    skill: Color::Reset,
    success: Color::Reset,
    error: Color::Reset,
    warn: Color::Reset,
    water: Color::Reset,
};

static PALETTE: OnceLock<&'static Palette> = OnceLock::new();

/// Choose the palette for this run: none under `NO_COLOR`, else
/// `SAKANA_THEME` (`dark` / `light`) when set, else the terminal's own
/// background, else dark.
///
/// Call before anything reads the tty: the terminal's reply to the query
/// arrives as input, and typed-ahead keys are lost to it.
pub fn init() {
    let palette = if no_color() {
        &PLAIN
    } else {
        match std::env::var("SAKANA_THEME").as_deref() {
            Ok("dark") => &DARK,
            Ok("light") => &LIGHT,
            _ => detect(),
        }
    };
    let _ = PALETTE.set(palette);
}

/// Whether this run paints no color: a non-empty `NO_COLOR`, or a dumb
/// terminal.
fn no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("TERM").is_some_and(|t| t == "dumb")
}

/// The palette matching the terminal's background, asked over the tty.
#[cfg(unix)]
fn detect() -> &'static Palette {
    use terminal_colorsaurus::{theme_mode, QueryOptions, ThemeMode};
    match theme_mode(QueryOptions::default()) {
        Ok(ThemeMode::Light) => &LIGHT,
        _ => &DARK,
    }
}

/// The query is unverified against the Windows console, so it stays dark.
#[cfg(not(unix))]
fn detect() -> &'static Palette {
    &DARK
}

fn palette() -> &'static Palette {
    PALETTE.get().copied().unwrap_or(&DARK)
}

/// Brand red — the lone fish, the one highlighted thing.
pub fn brand() -> Color {
    palette().brand
}
/// Softer red for active accents — markdown list markers.
pub fn brand_soft() -> Color {
    palette().brand_soft
}
/// Body ink and headings, explicit so they read on either background.
pub fn ink() -> Color {
    palette().ink
}
/// Muted — quieter than body, louder than dim.
pub fn muted() -> Color {
    palette().muted
}
/// Quiet/dim text.
pub fn dim() -> Color {
    palette().dim
}
/// Tool accent — inline code.
pub fn tool() -> Color {
    palette().tool
}
/// Inline link; rendered underlined at the call site.
pub fn link() -> Color {
    palette().link
}
/// Name of a skill or another registered middleware command.
pub fn skill() -> Color {
    palette().skill
}
/// Success mark.
pub fn success() -> Color {
    palette().success
}
/// Error, a red apart from the brand's.
pub fn error() -> Color {
    palette().error
}
/// Warning accent — the read-only mode, a failed auto-update.
pub fn warn() -> Color {
    palette().warn
}
/// Compaction water-blue — the fish swims blue while the context is folding.
pub fn water() -> Color {
    palette().water
}

/// Glyph vocabulary shared by the render modules.
pub mod glyph {
    /// Blockquote gutter / table column rule / tool-result rail.
    pub const V: &str = "│";
    /// Horizontal rule / table header underline.
    pub const H: &str = "─";
    /// Truncation lead-in ("more content").
    pub const LEAD: &str = "…";
    /// Reply marker: the first row of an assistant message.
    pub const REPLY: &str = "●";
    /// A running tool call (pulsing).
    pub const CALL: &str = "○";
    /// A settled tool call; its color says how it ended (a failure also
    /// says so in words, so it reads without color).
    pub const CALL_DONE: &str = "●";
    pub const OK: &str = "✓";
    /// Something is weaker than asked for, and still runs.
    pub const WARN: &str = "▲";
    pub const FAIL: &str = "✗";
    /// Soft separator (durations, metadata).
    pub const DOT: &str = "·";
    /// User-message gutter bar.
    pub const GUTTER: &str = "▌";
    /// Right-swimming school fish.
    pub const FISH: &str = "><>";
    /// Left-swimming lone fish.
    pub const FISH_FREE: &str = "<><";
}

// ── tests ─────────────────────────────────────────────────────────────────
// Pins the brand values and, per palette, the roles that must not be
// mistaken for each other. Color-depth detection and ANSI-SGR emission are
// owned by ratatui/crossterm, so there is no Rust surface to assert for those.
#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG relative luminance.
    fn luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            panic!("palette colors are RGB")
        };
        let linear = |c: u8| {
            let c = f64::from(c) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    fn contrast(a: Color, b: Color) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn brand_red_pinned_in_both_palettes() {
        // The lone fish: #E10600.
        assert_eq!(DARK.brand, Color::Rgb(0xE1, 0x06, 0x00));
        assert_eq!(LIGHT.brand, DARK.brand);
    }

    #[test]
    fn an_unset_palette_is_dark() {
        // No test calls `init`, so every role assertion elsewhere is dark,
        // whatever `NO_COLOR` the suite runs under.
        assert_eq!(ink(), DARK.ink);
    }

    #[test]
    fn roles_stay_distinct_in_both_palettes() {
        for p in [&DARK, &LIGHT] {
            // Quiet text steps down from ink without merging.
            assert_ne!(p.ink, p.muted);
            assert_ne!(p.muted, p.dim);
            assert_ne!(p.brand, p.dim);
            // The soft accent is neither the loud brand nor an error.
            assert_ne!(p.brand_soft, p.brand);
            assert_ne!(p.brand_soft, p.error);
            // The in-flight amber never reads as settled success/error.
            assert_ne!(p.warn, p.success);
            assert_ne!(p.warn, p.error);
            assert_ne!(p.success, p.error);
            // The compacting fish reads as a different activity.
            assert_ne!(p.water, p.brand);
            assert_ne!(p.water, p.brand_soft);
            assert_ne!(p.water, p.tool);
            // A registered command is no other blue, nor the quiet text of
            // the names around it.
            for other in [p.tool, p.link, p.water, p.ink, p.muted] {
                assert_ne!(p.skill, other);
            }
        }
    }

    #[test]
    fn every_role_reads_on_its_background() {
        let black = Color::Rgb(0x00, 0x00, 0x00);
        let white = Color::Rgb(0xFF, 0xFF, 0xFF);
        for (p, background) in [(&DARK, black), (&LIGHT, white)] {
            let roles = [
                p.brand,
                p.brand_soft,
                p.ink,
                p.muted,
                p.dim,
                p.tool,
                p.link,
                p.skill,
                p.success,
                p.error,
                p.warn,
                p.water,
            ];
            for role in roles {
                let ratio = contrast(role, background);
                assert!(ratio >= 4.0, "{role:?} on {background:?}: {ratio:.1}");
            }
            // Body text clears the stricter bar.
            assert!(contrast(p.ink, background) >= 7.0);
            assert!(contrast(p.muted, background) >= 7.0);
        }
    }

    #[test]
    fn marks_differ() {
        assert_ne!(glyph::OK, glyph::FAIL);
        assert_ne!(glyph::REPLY, glyph::CALL);
        assert_ne!(glyph::CALL_DONE, glyph::CALL);
    }

    #[test]
    fn fish_swim_in_both_directions() {
        assert_ne!(glyph::FISH, glyph::FISH_FREE);
    }
}
