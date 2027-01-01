//! How full the context is: the core's numbers, and the words for them.

use std::num::NonZeroU64;

use super::super::theme;

/// The context size the core last reported (`TokenUsage`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ContextUsage {
    tokens: u64,
    /// `None` when the core does not know the model's window, or the model
    /// changed since the report.
    window: Option<NonZeroU64>,
    /// `None` when the model changed since the report.
    compact_limit: Option<u64>,
}

impl ContextUsage {
    /// Take the numbers of one report; a zero `window` is an unknown one.
    pub(super) fn new(tokens: u64, window: u64, compact_limit: u64) -> Self {
        Self {
            tokens,
            window: NonZeroU64::new(window),
            compact_limit: Some(compact_limit),
        }
    }

    /// The tokens in the context.
    pub(super) fn tokens(&self) -> u64 {
        self.tokens
    }

    /// Drop the numbers that describe the model: its window and the
    /// auto-compaction threshold.
    pub(super) fn forget_model(&mut self) {
        self.window = None;
        self.compact_limit = None;
    }

    /// The status line's texts for this usage, longest first.
    pub(super) fn status_parts(&self) -> Vec<String> {
        let tokens = count(self.tokens);
        match self.share() {
            Some((window, percent)) => vec![
                format!("{tokens} / {window} ({percent}%)"),
                format!("{percent}% context"),
            ],
            None => vec![format!("{tokens} context")],
        }
    }

    /// The value of the `/status` panel's context row.
    pub(super) fn panel_value(&self) -> String {
        let tokens = count(self.tokens);
        let mut value = match self.share() {
            Some((window, percent)) => format!("{tokens} of {window} ({percent}%)"),
            None => format!("{tokens} tokens"),
        };
        if let Some(limit) = self.compact_limit {
            let dot = theme::glyph::DOT;
            value.push_str(&format!(" {dot} auto-compact at {}", count(limit)));
        }
        value
    }

    /// The model's window, and the whole percent of it in use.
    fn share(&self) -> Option<(String, u128)> {
        let window = self.window?.get();
        let percent = u128::from(self.tokens) * 100 / u128::from(window);
        Some((count(window), percent))
    }
}

/// A token count in its short form: `950`, `1.5k`, `42k`, `1M`.
fn count(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let n = u128::from(n);
    let rounded = |unit: u128| (n + unit / 2) / unit;
    let (unit, suffix) = if rounded(1_000) < 1_000 {
        (1_000, "k")
    } else {
        (1_000_000, "M")
    };
    let tenths = (n * 10 + unit / 2) / unit;
    match (tenths / 10, tenths % 10) {
        (whole, tenth) if whole < 10 && tenth != 0 => format!("{whole}.{tenth}{suffix}"),
        _ => format!("{}{suffix}", rounded(unit)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::ContextUsage;

    /// A count keeps one decimal below ten of its unit, and one that rounds
    /// up to a thousand thousands reads in millions.
    #[test]
    fn token_counts_are_short() {
        for (tokens, shown) in [
            (0, "0"),
            (950, "950"),
            (999, "999"),
            (1_000, "1k"),
            (1_500, "1.5k"),
            (9_949, "9.9k"),
            (9_950, "10k"),
            (42_000, "42k"),
            (108_800, "109k"),
            (999_499, "999k"),
            (999_500, "1M"),
            (1_000_000, "1M"),
            (1_500_000, "1.5M"),
            (12_000_000, "12M"),
        ] {
            assert_eq!(
                ContextUsage::new(tokens, 0, 0).status_parts(),
                [format!("{shown} context")],
                "{tokens}"
            );
        }
    }

    /// The percentage reaches 100% only at a full window, and never overflows.
    #[test]
    fn the_percentage_is_floored() {
        let short = |tokens, window| ContextUsage::new(tokens, window, 0).status_parts().pop();
        assert_eq!(short(199_999, 200_000).as_deref(), Some("99% context"));
        assert_eq!(short(200_000, 200_000).as_deref(), Some("100% context"));
        assert_eq!(short(u64::MAX, u64::MAX).as_deref(), Some("100% context"));
    }

    /// `/status` has a context row under the effort once the core has
    /// reported a size, with only the numbers the core knows.
    #[tokio::test]
    async fn the_status_panel_shows_what_the_core_reported() {
        let mut app = mk();
        app.run_slash("status", "");
        assert!(!painted(&mut app, 80).join("\n").contains("Context"));

        for (window, row) in [
            (
                200_000,
                "    Context     42k of 200k (21%) · auto-compact at 170k",
            ),
            (0, "    Context     42k tokens · auto-compact at 170k"),
        ] {
            app.on_core_event(token_usage(42_000, window, 170_000));
            app.run_slash("status", "");
            let rows = painted(&mut app, 80);
            let effort = rows.iter().position(|r| r.contains("Effort")).unwrap();
            assert_eq!(rows[effort + 1], row);
        }
    }
}
