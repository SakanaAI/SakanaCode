//! The `/usage` panel: each limit as a bar, with its share and its reset.
//! Shown in the bottom modal, which repaints and re-asks while it is open,
//! so a reset can count down.

use jiff::tz::TimeZone;
use jiff::Timestamp;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use sakanacode_core::providers::{BillingMode, Quota, TimedLimit};

use super::super::{markdown, theme};
use super::modal::{panel_is_aligned, panel_row, PANEL_LABEL_W};

/// Bar cells at full width: one cell per 5%.
const BAR_W: usize = 20;
/// The share at which a limit turns to the warning color, then the error one.
const WARN_PERCENT: f64 = 80.0;
const ERROR_PERCENT: f64 = 95.0;

/// The window and weekly limits, which only a subscription has: a plan
/// without one shows no bars even if the provider reports them.
fn limits(quota: &Quota) -> [(&'static str, Option<&TimedLimit>); 2] {
    let subscribed = matches!(
        quota.billing_mode,
        BillingMode::Subscription | BillingMode::SubscriptionThenPayg
    );
    [
        ("Window", quota.window_usage.as_ref().filter(|_| subscribed)),
        ("Week", quota.weekly_usage.as_ref().filter(|_| subscribed)),
    ]
}

/// Whether the quota has nothing the panel would show: an invoice plan or
/// one the CLI does not know has no usage to report, whatever came with it.
pub(super) fn is_empty(quota: &Quota) -> bool {
    matches!(
        quota.billing_mode,
        BillingMode::PostpaidInvoice | BillingMode::Unknown
    ) || quota.pay_as_you_go.is_none() && limits(quota).iter().all(|(_, limit)| limit.is_none())
}

/// The usage panel's rows. Resets are shown in `tz`, and counted from `now`.
pub(super) fn lines(
    quota: &Quota,
    tz: &TimeZone,
    now: Timestamp,
    width: usize,
) -> Vec<Line<'static>> {
    let value = Style::default().fg(theme::ink());
    let mut out = Vec::new();
    let plan = match quota.billing_mode {
        BillingMode::Subscription => "Subscription",
        BillingMode::SubscriptionThenPayg => "Subscription, then pay-as-you-go",
        BillingMode::Payg => "Pay-as-you-go",
        // Never shown: `is_empty` turns these plans away.
        BillingMode::PostpaidInvoice | BillingMode::Unknown => "",
    };
    out.extend(panel_row(width, "Plan", plan.to_string(), value));
    for (name, limit) in limits(quota) {
        if let Some(limit) = limit {
            out.extend(limit_rows(name, limit, tz, now, width));
        }
    }
    if let Some(payg) = &quota.pay_as_you_go {
        let cents = payg.available_amount_micro_usd / 10_000;
        let sign = if cents < 0 { "-" } else { "" };
        let cents = cents.unsigned_abs();
        let text = format!("{sign}${}.{:02}", cents / 100, cents % 100);
        out.extend(panel_row(width, "Balance", text, value));
    }
    out
}

/// One limit: bar and share, then the reset — beside them where it fits,
/// on a row of its own where it does not.
fn limit_rows(
    name: &str,
    limit: &TimedLimit,
    tz: &TimeZone,
    now: Timestamp,
    width: usize,
) -> Vec<Line<'static>> {
    let dim = Style::default().fg(theme::dim());
    let percent = limit.usage_percent.max(0.0);
    let level = Style::default().fg(level_color(percent));
    let aligned = panel_is_aligned(width);
    let indent = if aligned { PANEL_LABEL_W } else { 2 };

    // A sliver of usage is not "0%": the bar already shows a cell for it.
    let share = if percent > 0.0 && percent < 0.5 {
        "  <1%".to_string()
    } else {
        format!(" {percent:>3.0}%")
    };
    let bar_w = width.saturating_sub(indent + share.len()).clamp(1, BAR_W);
    let used = used_cells(percent, bar_w);
    let reset = limit.reset_at.map(|at| {
        let resets = resets(at, tz, now);
        if percent >= 100.0 {
            format!("limit reached · {resets}")
        } else {
            resets
        }
    });

    let mut out = Vec::new();
    let head = if aligned {
        Span::styled(format!("    {name:<12}"), dim)
    } else {
        out.push(Line::from(Span::styled(format!("  {name}"), dim)));
        Span::raw(" ".repeat(indent))
    };
    let mut row = vec![
        head,
        Span::styled("█".repeat(used), level),
        Span::styled("░".repeat(bar_w - used), dim),
        Span::styled(share.clone(), level),
    ];
    // A period without usage yet has no reset: the bar stands alone.
    let Some(reset) = reset else {
        out.push(Line::from(row));
        return out;
    };
    let tail = format!(" · {reset}");
    if indent + bar_w + share.len() + tail.chars().count() <= width {
        row.push(Span::styled(tail, dim));
        out.push(Line::from(row));
    } else {
        out.push(Line::from(row));
        let reset_w = width.saturating_sub(indent).max(1);
        out.extend(
            markdown::wrap_plain(&reset, reset_w)
                .into_iter()
                .map(|part| {
                    Line::from(vec![Span::raw(" ".repeat(indent)), Span::styled(part, dim)])
                }),
        );
    }
    out
}

/// `resets in 2h 14m (Fri 10:43)`, or just the clock under a minute away.
fn resets(at: Timestamp, tz: &TimeZone, now: Timestamp) -> String {
    let clock = at.to_zoned_datetime(tz.clone()).strftime("%a %H:%M");
    match time_left(at.as_second() - now.as_second()) {
        Some(left) => format!("resets in {left} ({clock})"),
        None => format!("resets {clock}"),
    }
}

/// The note for a turn stopped by a usage limit, built from the error's
/// fields rather than the server's sentence. A reset already past (a
/// replayed note) is left out.
pub(super) fn limit_note(params: &serde_json::Value, tz: &TimeZone, now: Timestamp) -> String {
    let mut note = "You've reached your usage limit.".to_string();
    let reset = params
        .get("resets_at")
        .and_then(serde_json::Value::as_str)
        .and_then(|at| at.parse::<Timestamp>().ok())
        .filter(|at| *at > now);
    if let Some(at) = reset {
        note.push_str(&format!(" It {}.", resets(at, tz, now)));
    }
    note
}

/// Filled cells for `percent` of a `width`-cell bar. Any usage shows a cell,
/// and only a reached limit fills the bar, so neither end reads as the other.
fn used_cells(percent: f64, width: usize) -> usize {
    if percent >= 100.0 {
        return width;
    }
    let cells = (percent / 100.0 * width as f64).round() as usize;
    let floor = usize::from(percent > 0.0);
    cells.clamp(floor, width.saturating_sub(1).max(floor))
}

/// `seconds` as its two largest units (`3d 4h`, `2h 14m`, `14m`); `None`
/// once under a minute, when the reset is about to happen or already has.
fn time_left(seconds: i64) -> Option<String> {
    let minutes = seconds / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours, minutes) {
        (..=0, ..=0, ..=0) => None,
        (0, 0, m) => Some(format!("{m}m")),
        (0, h, m) => Some(format!("{h}h {m}m")),
        (d, h, _) => Some(format!("{d}d {h}h")),
    }
}

fn level_color(percent: f64) -> Color {
    if percent >= ERROR_PERCENT {
        theme::error()
    } else if percent >= WARN_PERCENT {
        theme::warn()
    } else {
        theme::ink()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sakanacode_core::providers::PaygUsage;

    fn limit(usage_percent: f64, reset_at: &str) -> TimedLimit {
        TimedLimit {
            usage_percent,
            reset_at: reset_at.parse().ok(),
        }
    }

    fn subscription(window: f64, week: f64) -> Quota {
        Quota {
            billing_mode: BillingMode::Subscription,
            window_usage: Some(limit(window, "2026-11-20T10:43:32Z")),
            weekly_usage: Some(limit(week, "2026-11-23T00:00:00Z")),
            pay_as_you_go: Some(PaygUsage {
                available_amount_micro_usd: 0,
            }),
        }
    }

    /// The panel at `width`, in UTC, 2h 14m before the window resets.
    fn panel(quota: &Quota, width: usize) -> Vec<Line<'static>> {
        let now = "2026-11-20T08:29:00Z".parse().unwrap();
        lines(quota, &TimeZone::UTC, now, width)
    }

    fn flat(quota: &Quota, width: usize) -> Vec<String> {
        panel(quota, width)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// `/usage` opens the modal at once and asks for the quota; the answer
    /// fills the modal, and one that arrives after it closed is dropped.
    #[tokio::test]
    async fn the_modal_opens_waiting_and_takes_the_quota_when_it_lands() {
        use super::super::modal::{Modal, Panel};
        use super::super::test_support::*;
        use crossterm::event::KeyCode;

        let mut app = mk();
        typ(&mut app, "/usage");
        app.on_term_event(k(KeyCode::Enter));
        let blocks = app.transcript.blocks().len();
        assert!(matches!(
            app.modal,
            Some(Modal {
                panel: Panel::Usage(None),
                ..
            })
        ));
        assert_eq!(app.take_request(), Some(Request::Usage));
        assert_eq!(app.take_request(), None, "the request is consumed");

        app.show_usage(subscription(10.0, 13.0));
        assert!(matches!(
            app.modal,
            Some(Modal {
                panel: Panel::Usage(Some(_)),
                ..
            })
        ));

        app.on_term_event(k(KeyCode::Esc));
        app.show_usage(subscription(10.0, 13.0));
        assert!(app.modal.is_none(), "a late answer does not reopen it");
        assert_eq!(
            app.transcript.blocks().len(),
            blocks,
            "nothing is committed"
        );
    }

    #[test]
    fn a_subscription_shows_both_limits_as_bars_and_its_balance() {
        assert_eq!(
            flat(&subscription(10.2, 13.3), 80),
            [
                "    Plan        Subscription",
                "    Window      ██░░░░░░░░░░░░░░░░░░  10% · resets in 2h 14m (Fri 10:43)",
                "    Week        ███░░░░░░░░░░░░░░░░░  13% · resets in 2d 15h (Mon 00:00)",
                "    Balance     $0.00",
            ]
        );
    }

    /// Without a subscription there are no limits to draw, whatever the
    /// provider sends: the panel is the plan and the balance.
    #[test]
    fn a_plan_without_a_subscription_shows_its_balance_and_no_bars() {
        let quota = Quota {
            billing_mode: BillingMode::Payg,
            pay_as_you_go: Some(PaygUsage {
                available_amount_micro_usd: 12_345_678,
            }),
            ..subscription(40.0, 50.0)
        };
        assert_eq!(
            flat(&quota, 80),
            ["    Plan        Pay-as-you-go", "    Balance     $12.34"]
        );
    }

    #[test]
    fn a_negative_balance_shows_the_sign_before_the_dollar_amount() {
        let quota = Quota {
            pay_as_you_go: Some(PaygUsage {
                available_amount_micro_usd: -10_000,
            }),
            ..subscription(25.0, 10.0)
        };
        assert_eq!(flat(&quota, 80)[3], "    Balance     -$0.01");
    }

    #[test]
    fn a_quota_with_nothing_to_show_is_empty() {
        assert!(is_empty(&Quota::unknown()));
        assert!(!is_empty(&subscription(0.0, 0.0)));
        // An invoice plan, or one the CLI does not know, reports no usage
        // even when the provider sends limits and a balance with it.
        for billing_mode in [BillingMode::PostpaidInvoice, BillingMode::Unknown] {
            let quota = Quota {
                billing_mode,
                ..subscription(40.0, 50.0)
            };
            assert!(is_empty(&quota));
        }
    }

    /// The used part and the share warn from 80% and turn to the error color
    /// from 95%; the rest of the row stays dim.
    #[test]
    fn a_limit_changes_color_as_it_fills() {
        let fg = |percent: f64| -> Vec<_> {
            panel(&subscription(percent, 0.0), 80)[1]
                .spans
                .iter()
                .map(|s| s.style.fg)
                .collect()
        };
        let dim = Some(theme::dim());
        for (percent, color) in [
            (79.0, theme::ink()),
            (80.0, theme::warn()),
            (95.0, theme::error()),
        ] {
            assert_eq!(fg(percent), [dim, Some(color), dim, Some(color), dim]);
        }
    }

    #[test]
    fn the_bar_is_empty_only_at_zero_and_full_only_at_the_limit() {
        assert_eq!(used_cells(0.0, 20), 0);
        assert_eq!(used_cells(0.4, 20), 1);
        assert_eq!(used_cells(50.0, 20), 10);
        assert_eq!(used_cells(99.6, 20), 19);
        assert_eq!(used_cells(100.0, 20), 20);
        assert_eq!(used_cells(140.0, 20), 20);
        assert_eq!(used_cells(50.0, 1), 1);
    }

    #[test]
    fn a_sliver_of_usage_is_not_shown_as_zero() {
        let rows = flat(&subscription(0.3, 0.0), 80);
        assert!(rows[1].starts_with("    Window      █░░░░░░░░░░░░░░░░░░░  <1% · "));
        assert!(rows[2].starts_with("    Week        ░░░░░░░░░░░░░░░░░░░░   0% · "));
    }

    #[test]
    fn a_reset_counts_down_in_its_two_largest_units() {
        assert_eq!(
            time_left(3 * 86_400 + 4 * 3_600 + 59).as_deref(),
            Some("3d 4h")
        );
        assert_eq!(time_left(2 * 3_600 + 14 * 60).as_deref(), Some("2h 14m"));
        assert_eq!(time_left(3_600).as_deref(), Some("1h 0m"));
        assert_eq!(time_left(14 * 60 + 59).as_deref(), Some("14m"));
        // About to reset, or the clock is past it: only the time is shown.
        assert_eq!(time_left(59), None);
        assert_eq!(time_left(-7_200), None);
    }

    #[test]
    fn a_reached_limit_says_so() {
        assert_eq!(
            flat(&subscription(100.0, 0.0), 100)[1],
            "    Window      ████████████████████ 100% · limit reached · resets in 2h 14m (Fri 10:43)"
        );
    }

    #[test]
    fn a_limit_without_a_reset_is_its_bar_alone() {
        let mut quota = subscription(0.0, 100.0);
        quota.window_usage = Some(TimedLimit {
            usage_percent: 0.0,
            reset_at: None,
        });
        for width in [100, 30] {
            let rows = flat(&quota, width);
            let window = rows.iter().position(|row| row.contains('░')).unwrap();
            assert!(rows[window].ends_with("░   0%"), "{rows:?}");
            assert!(rows[window + 1].contains("Week"), "{rows:?}");
        }
    }

    /// The reset moves under the bar when it no longer fits beside it, and
    /// below the aligned threshold the label takes its own row; no row is
    /// ever wider than the terminal.
    #[test]
    fn narrow_terminals_stack_the_row_instead_of_clipping_it() {
        let quota = subscription(10.2, 13.3);
        assert_eq!(
            flat(&quota, 60)[1..3],
            [
                "    Window      ██░░░░░░░░░░░░░░░░░░  10%",
                "                resets in 2h 14m (Fri 10:43)",
            ]
        );

        let rows = flat(&quota, 20);
        let week = rows.iter().position(|row| row == "  Week").unwrap();
        assert_eq!(rows[week + 1], "  ██░░░░░░░░░░░  13%");
        let quota = subscription(100.0, 13.3);
        for width in [12, 20, 23, 24, 40, 50, 60, 80, 100] {
            for row in flat(&quota, width) {
                assert!(row.chars().count() <= width, "{width}: {row:?}");
            }
        }
    }

    /// A usage limit reads as our own sentence, with the reset as a
    /// countdown and a local clock.
    #[test]
    fn a_usage_limit_note_says_when_it_resets() {
        let params = serde_json::json!({ "resets_at": "2026-11-23T00:00:00Z" });
        let now = "2026-11-20T08:29:00Z".parse().unwrap();
        assert_eq!(
            limit_note(&params, &TimeZone::UTC, now),
            "You've reached your usage limit. It resets in 2d 15h (Mon 00:00)."
        );

        // Replayed after the reset, or without one: no reset sentence.
        let later = "2026-11-24T00:00:00Z".parse().unwrap();
        for (params, now) in [
            (params, later),
            (serde_json::json!({ "resets_at": null }), now),
        ] {
            assert_eq!(
                limit_note(&params, &TimeZone::UTC, now),
                "You've reached your usage limit."
            );
        }
    }
}
