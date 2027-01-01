//! The Ctrl+R prompt history search: find an earlier prompt by any part of it.
//!
//! The selected match shows in the composer's place and the query takes the
//! status line's row. The draft underneath is never touched, so closing the
//! search is all it takes to have it back; only Enter replaces it.

use std::collections::HashSet;
use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use unicode_segmentation::UnicodeSegmentation;

use super::super::{theme, ui};
use super::composer::{Composer, Edit};
use super::App;

/// An open search: what was typed, and the prompts it finds.
#[derive(Clone, Debug, Default)]
pub(super) struct HistorySearch {
    query: String,
    /// The matching prompts as `(index into the history, byte range of the
    /// hit)`, newest first, each distinct prompt once.
    matches: Vec<(usize, Range<usize>)>,
    /// The match on screen, as an index into `matches`.
    selected: usize,
}

impl HistorySearch {
    /// Recompute the matches for the current query and select the newest.
    fn refilter(&mut self, entries: &[String]) {
        let mut seen = HashSet::new();
        self.matches = entries
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(at, entry)| Some((at, self.hit(entry)?)))
            .filter(|(at, _)| seen.insert(&entries[*at]))
            .collect();
        self.selected = 0;
    }

    /// Where the query hits `entry`; an empty one hits every entry.
    fn hit(&self, entry: &str) -> Option<Range<usize>> {
        if self.query.is_empty() {
            return Some(0..0);
        }
        ui::find_fold(entry, &self.query).map(|(start, end)| start..end)
    }

    /// Select the next older match, holding at the oldest.
    fn older(&mut self) {
        if self.selected + 1 < self.matches.len() {
            self.selected += 1;
        }
    }

    /// Paint the search row: the query, then the position and the keys at the
    /// right end. Returns where the cursor belongs, after the query.
    ///
    /// Too narrow for all of it, the keys go first, then the position; a
    /// query wider than the row shows its end.
    pub(super) fn render_into(&self, buf: &mut Buffer, area: Rect) -> Option<Position> {
        let dim = Style::default().fg(theme::dim());
        let (position, keys) = if self.matches.is_empty() {
            ("no match".to_string(), "esc cancel")
        } else {
            (
                format!("match {} of {}", self.selected + 1, self.matches.len()),
                "enter edit · ctrl+r older · esc cancel",
            )
        };

        let lead = ui::cols(ui::MARGIN) + ui::cols(ui::FIND);
        // The row's last column stays free, for the cursor after a full query.
        let room = (area.width as usize).saturating_sub(lead + 1);
        let query_w = ui::cols(&self.query);
        let right = [format!("{position}  {keys}"), position]
            .into_iter()
            .find(|text| query_w + 2 + ui::cols(text) <= room);

        let mut free = room;
        let from = self
            .query
            .grapheme_indices(true)
            .rev()
            .map_while(|(at, grapheme)| {
                free = free.checked_sub(ui::cols(grapheme))?;
                Some(at)
            })
            .last()
            .unwrap_or(self.query.len());
        let shown = &self.query[from..];
        Paragraph::new(Line::from(vec![
            Span::raw(ui::MARGIN),
            Span::styled(ui::FIND, dim),
            Span::styled(shown, Style::default().fg(theme::ink())),
        ]))
        .render(area, buf);
        if let Some(right) = right {
            let width = ui::cols(&right) as u16;
            let at = Rect {
                x: area.right() - width - 1,
                width,
                ..area
            };
            Paragraph::new(Span::styled(right, dim)).render(at, buf);
        }
        let x = area.x + (lead + ui::cols(shown)) as u16;
        (x < area.right()).then_some(Position::new(x, area.y))
    }
}

impl App {
    /// Ctrl+R: open the search on the newest prompt.
    pub(super) fn open_history_search(&mut self) {
        let mut search = HistorySearch::default();
        search.refilter(self.history.entries());
        self.history_search = Some(search);
    }

    /// Keys while the search is open: typing narrows it, Ctrl+R steps to an
    /// older match, Enter puts the match in the composer, Esc and Ctrl+C
    /// close it. Everything else is swallowed, and none of them touches a
    /// running turn.
    pub(super) fn on_history_search_key(&mut self, key: &KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let Some(search) = &mut self.history_search else {
            return;
        };
        if let Some(edit) = Edit::from_key(key) {
            match edit {
                Edit::Insert(c) if !c.is_control() => search.query.push(c),
                Edit::Backspace if !search.query.is_empty() => {
                    search.query.pop();
                }
                _ => return,
            }
            search.refilter(self.history.entries());
            return;
        }
        match key.code {
            KeyCode::Esc => self.history_search = None,
            KeyCode::Char('c') if ctrl => self.history_search = None,
            KeyCode::Char('r') if ctrl && !alt => search.older(),
            KeyCode::Enter => {
                if let Some((at, _)) = search.matches.get(search.selected) {
                    let entry = self.history.entries()[*at].clone();
                    self.history_search = None;
                    self.set_composer(entry);
                }
            }
            _ => {}
        }
    }

    /// Add a paste to the query, which is one line: line breaks are dropped.
    pub(super) fn on_history_search_paste(&mut self, text: &str) {
        if let Some(search) = &mut self.history_search {
            search
                .query
                .extend(text.chars().filter(|c| !c.is_control()));
            search.refilter(self.history.entries());
        }
    }

    /// The selected match as the composer area shows it, and the hit in it.
    /// `None` when no search is open or nothing matches.
    pub(super) fn history_match(&self) -> Option<(Composer, Range<usize>)> {
        let search = self.history_search.as_ref()?;
        let (at, hit) = search.matches.get(search.selected)?;
        let mut shown = Composer::new();
        shown.text = self.history.entries()[*at].clone();
        // The view scrolls to the cursor. On the hit's last character, it
        // brings a hit that wraps into view whole.
        shown.cursor = shown.text[hit.clone()]
            .char_indices()
            .next_back()
            .map_or(hit.start, |(last, _)| hit.start + last);
        Some((shown, hit.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::op::{Operation, TurnState};
    use super::super::test_support::*;
    use super::super::Block;
    use super::*;
    use crossterm::event::Event as CtEvent;
    use ratatui::style::Modifier;

    /// An app over a workspace of its own whose history holds `prompts`,
    /// oldest first. The directory lives as long as the returned guard.
    fn app_with(prompts: &[&str]) -> (App, tempfile::TempDir) {
        let ws = tempfile::tempdir().unwrap();
        let mut history = crate::history::History::load(ws.path());
        for prompt in prompts {
            history.remember(prompt);
        }
        (mk_in(ws.path().to_path_buf()), ws)
    }

    /// The painted tail, as the terminal shows it.
    #[derive(Debug, PartialEq)]
    struct Tail {
        /// The composer's rows, between its two rules.
        composer: Vec<String>,
        /// The rows above the composer's top rule.
        above: usize,
        /// The row under the composer: the search, or the status line.
        bottom: String,
        /// Everything underlined, across rows.
        marked: String,
        /// The hardware cursor as `(column, rows up from the bottom one)`.
        cursor: Option<(u16, u16)>,
    }

    /// Paint the tail into exactly the height it asks for. The composer's
    /// lower rule and the bottom row must land on the last two rows.
    fn paint(app: &mut App, width: u16) -> Tail {
        let height = app.tail_height(width, 40);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        let cursor = app.render_tail_into(&mut buf);
        let mut marked = String::new();
        let mut rows: Vec<String> = Vec::new();
        for y in 0..height {
            let mut row = String::new();
            let mut x = 0;
            while x < width {
                let cell = &buf[(x, y)];
                row.push_str(cell.symbol());
                if cell.modifier.contains(Modifier::UNDERLINED) {
                    marked.push_str(cell.symbol());
                }
                // The cell after a wide glyph is a filler, not a space.
                x += ui::cols(cell.symbol()).max(1) as u16;
            }
            rows.push(row.trim_end().to_string());
        }
        let bottom = rows.pop().unwrap();
        assert!(rows.pop().unwrap().starts_with('─'), "the lower rule");
        let above = rows.iter().position(|row| row.starts_with('─')).unwrap();
        Tail {
            composer: rows.split_off(above + 1),
            above,
            bottom,
            marked,
            cursor: cursor.map(|at| (at.x, height - 1 - at.y)),
        }
    }

    /// The number of the submission this makes. Two calls in a row are one
    /// apart; anything the app sent between them adds to that.
    fn submission(app: &App) -> u64 {
        let id = app.submitter.interrupt();
        id.trim_start_matches("sub-").parse().unwrap()
    }

    /// A draft with a paste label in it and the cursor in its middle.
    fn labelled_draft(app: &mut App) {
        typ(app, "see ");
        app.on_term_event(CtEvent::Paste(["line"; 12].join("\n")));
        typ(app, " and fix it");
        app.on_term_event(kmod(KeyCode::Left, KeyModifiers::ALT));
    }

    /// The draft as text, cursor and what sending it would send.
    fn draft(app: &App) -> (String, usize, String) {
        let composer = &app.composer;
        (composer.text.clone(), composer.cursor, composer.expanded())
    }

    const PROMPTS: &[&str] = &[
        "cargo test",
        "explain the Policy module",
        "cargo clippy",
        "cargo test",
    ];

    #[tokio::test]
    async fn a_word_from_the_middle_finds_the_prompt_in_any_case() {
        let (mut app, _ws) = app_with(PROMPTS);
        app.on_term_event(ctrl('r'));
        let tail = paint(&mut app, 80);
        assert_eq!(tail.composer, ["› cargo test"], "opens on the newest");
        assert_eq!(tail.marked, "");
        assert!(tail.bottom.contains("match 1 of 3"), "{tail:?}");

        typ(&mut app, "pOLICY");
        let tail = paint(&mut app, 80);
        assert_eq!(tail.composer, ["› explain the Policy module"]);
        assert_eq!(tail.marked, "Policy", "the hit is underlined");
        assert!(tail.bottom.starts_with("  Find  pOLICY  "), "{tail:?}");
        assert!(
            tail.bottom
                .ends_with("match 1 of 1  enter edit · ctrl+r older · esc cancel"),
            "{tail:?}"
        );
    }

    /// Ctrl+R steps back through the matches and holds at the oldest. A prompt
    /// sent twice is one match, at its newest position.
    #[tokio::test]
    async fn ctrl_r_steps_older_through_distinct_prompts() {
        let (mut app, _ws) = app_with(PROMPTS);
        app.on_term_event(ctrl('r'));
        typ(&mut app, "cargo");
        let mut seen = Vec::new();
        for _ in 0..3 {
            let tail = paint(&mut app, 80);
            let position = tail.bottom.split_whitespace().skip(2).take(4);
            seen.push((
                tail.composer[0].clone(),
                position.collect::<Vec<_>>().join(" "),
            ));
            app.on_term_event(ctrl('r'));
        }
        let shown = |text: &str, position: &str| (text.to_string(), position.to_string());
        assert_eq!(
            seen,
            [
                shown("› cargo test", "match 1 of 2"),
                shown("› cargo clippy", "match 2 of 2"),
                shown("› cargo clippy", "match 2 of 2"),
            ]
        );

        // A changed query starts over from its newest match.
        app.on_term_event(k(KeyCode::Backspace));
        assert_eq!(paint(&mut app, 80).composer, ["› cargo test"]);
    }

    /// Enter only fills the composer: nothing is sent or printed, and Ctrl+Z
    /// brings back the draft it replaced.
    #[tokio::test]
    async fn enter_fills_the_composer_and_sends_nothing() {
        let (mut app, _ws) = app_with(PROMPTS);
        labelled_draft(&mut app);
        let before = draft(&app);
        let sent = submission(&app);

        app.on_term_event(ctrl('r'));
        typ(&mut app, "policy");
        app.on_term_event(k(KeyCode::Enter));
        let entry = "explain the Policy module";
        assert_eq!(draft(&app), (entry.into(), entry.len(), entry.into()));
        assert!(!paint(&mut app, 80).bottom.contains("Find"), "closed");
        assert!(!app.is_busy(), "no turn started");
        assert_eq!(submission(&app), sent + 1, "nothing was sent");
        assert!(matches!(app.transcript.blocks(), [Block::Banner]));

        app.on_term_event(ctrl('z'));
        assert_eq!(draft(&app), before);

        // The next Enter is an ordinary one.
        app.on_term_event(k(KeyCode::Enter));
        assert!(app.is_busy());
    }

    /// Closing the search gives the draft back as it was, on screen too, and
    /// arms neither of the two-press keys.
    #[tokio::test]
    async fn closing_leaves_the_draft_as_it_was() {
        for close in [k(KeyCode::Esc), ctrl('['), ctrl('c')] {
            let (mut app, _ws) = app_with(PROMPTS);
            labelled_draft(&mut app);
            let (text, screen) = (draft(&app), paint(&mut app, 80));

            app.on_term_event(ctrl('r'));
            typ(&mut app, "cargo");
            app.on_term_event(ctrl('r'));
            assert_eq!(paint(&mut app, 80).composer, ["› cargo clippy"]);
            app.on_term_event(close);
            assert_eq!(draft(&app), text);
            assert_eq!(paint(&mut app, 80), screen);
            assert!(!app.clear_armed && !app.exit_armed && !app.should_quit);
        }
    }

    /// A draft scrolled by hand keeps its place through a search.
    #[tokio::test]
    async fn closing_leaves_the_draft_scrolled_where_it_was() {
        let (mut app, _ws) = app_with(PROMPTS);
        for i in 0..20 {
            typ(&mut app, &format!("line {i}"));
            app.on_term_event(ctrl('j'));
        }
        paint(&mut app, 80);
        for _ in 0..5 {
            app.on_term_event(k(KeyCode::Up));
        }
        let screen = paint(&mut app, 80);

        app.on_term_event(ctrl('r'));
        assert_eq!(paint(&mut app, 80).composer, ["› cargo test"]);
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(paint(&mut app, 80), screen);
    }

    /// With nothing found the draft stays on screen, the row says so, and
    /// Enter has nothing to do.
    #[tokio::test]
    async fn no_match_keeps_the_draft_and_the_search_open() {
        let (mut app, _ws) = app_with(PROMPTS);
        labelled_draft(&mut app);
        let (text, screen) = (draft(&app), paint(&mut app, 80));
        let sent = submission(&app);

        app.on_term_event(ctrl('r'));
        typ(&mut app, "zzz");
        app.on_term_event(k(KeyCode::Enter));
        let tail = paint(&mut app, 80);
        assert_eq!(tail.composer, screen.composer);
        assert!(tail.bottom.starts_with("  Find  zzz  "), "{tail:?}");
        assert!(tail.bottom.ends_with("  no match  esc cancel"), "{tail:?}");
        assert_eq!(draft(&app), text);
        assert_eq!(submission(&app), sent + 1, "nothing was sent");

        for _ in 0..3 {
            app.on_term_event(k(KeyCode::Backspace));
        }
        assert_eq!(paint(&mut app, 80).composer, ["› cargo test"]);
    }

    /// An empty draft is just its caret: the usual hint would promise that
    /// Enter sends.
    #[tokio::test]
    async fn no_match_over_an_empty_draft_paints_only_the_caret() {
        let (mut app, _ws) = app_with(&[]);
        app.on_term_event(ctrl('r'));
        let tail = paint(&mut app, 80);
        assert_eq!(tail.composer, ["›"]);
        assert!(tail.bottom.ends_with("  no match  esc cancel"), "{tail:?}");
    }

    /// The search opens and closes over a running turn without touching it.
    #[tokio::test]
    async fn closing_does_not_interrupt_a_running_turn() {
        for close in [k(KeyCode::Esc), ctrl('c')] {
            let (mut app, _ws) = app_with(PROMPTS);
            app.op = Operation::Turn(TurnState::new("t".into()));
            let sent = submission(&app);
            app.on_term_event(ctrl('r'));
            assert_eq!(paint(&mut app, 80).composer, ["› cargo test"]);
            app.on_term_event(close.clone());
            assert!(!paint(&mut app, 80).bottom.contains("Find"), "closed");
            assert_eq!(submission(&app), sent + 1, "nothing was sent");

            // With the search closed the same key does interrupt.
            app.on_term_event(close);
            assert_eq!(submission(&app), sent + 3);
        }
    }

    #[tokio::test]
    async fn a_paste_goes_to_the_query_as_one_line() {
        let (mut app, _ws) = app_with(PROMPTS);
        typ(&mut app, "draft");
        app.on_term_event(ctrl('r'));
        app.on_term_event(CtEvent::Paste("the\r\n pol\ticy\n".into()));
        let tail = paint(&mut app, 80);
        assert!(tail.bottom.starts_with("  Find  the policy  "), "{tail:?}");
        assert_eq!(tail.composer, ["› explain the Policy module"]);
        assert_eq!(app.composer.text, "draft");
    }

    /// Keys the search does not use do nothing, to it or underneath it.
    #[tokio::test]
    async fn other_keys_are_swallowed() {
        let (mut app, _ws) = app_with(PROMPTS);
        labelled_draft(&mut app);
        let (text, mode) = (draft(&app), app.mode());
        app.on_term_event(ctrl('r'));
        typ(&mut app, "cargo");
        app.on_term_event(ctrl('r'));
        let screen = paint(&mut app, 80);
        for key in [
            k(KeyCode::Up),
            k(KeyCode::Down),
            k(KeyCode::Left),
            k(KeyCode::Home),
            k(KeyCode::Delete),
            k(KeyCode::Tab),
            k(KeyCode::BackTab),
            kmod(KeyCode::Enter, KeyModifiers::SHIFT),
            ctrl('j'),
            ctrl('w'),
            ctrl('u'),
            ctrl('z'),
            ctrl('g'),
            ctrl('o'),
            ctrl('d'),
        ] {
            app.on_term_event(key.clone());
            assert_eq!(paint(&mut app, 80), screen, "{key:?}");
        }
        assert!(!app.tool_view_open() && !app.should_quit);
        assert_eq!(app.take_request(), None);
        assert_eq!((draft(&app), app.mode()), (text, mode));
    }

    /// The clipboard is asked for in the composer only.
    #[tokio::test]
    async fn the_paste_key_of_the_terminal_types_its_letter_into_the_query() {
        let (mut app, _ws) = app_with(PROMPTS);
        app.on_term_event(ctrl('r'));
        let paste_key = kmod(KeyCode::Char('v'), KeyModifiers::SUPER);
        for query in ["v", "vv"] {
            app.on_term_event(paste_key.clone());
            assert_eq!(app.history_search.as_ref().unwrap().query, query);
            assert_eq!(app.take_request(), None);
        }
    }

    /// The panels that own the keyboard keep it: Ctrl+R opens nothing there.
    /// Nor does Ctrl+Alt+R, which is how Windows reports AltGr+R.
    #[tokio::test]
    async fn it_opens_on_ctrl_r_in_the_chat_only() {
        let (mut app, _ws) = app_with(PROMPTS);
        app.on_term_event(kmod(
            KeyCode::Char('r'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert!(!paint(&mut app, 80).bottom.contains("Find"));
        app.composer.reset();

        typ(&mut app, "/help");
        app.on_term_event(k(KeyCode::Enter));
        app.on_term_event(ctrl('r'));
        app.on_term_event(k(KeyCode::Esc));
        assert!(!paint(&mut app, 80).bottom.contains("Find"));

        app.on_term_event(ctrl('o'));
        app.on_term_event(ctrl('r'));
        app.on_term_event(k(KeyCode::Esc));
        assert!(!paint(&mut app, 80).bottom.contains("Find"));
    }

    /// The palette over a slash draft steps aside and comes back with its
    /// selection.
    #[tokio::test]
    async fn the_slash_palette_is_hidden_while_searching() {
        let (mut app, _ws) = app_with(PROMPTS);
        let bare = paint(&mut app, 80).above;
        app.on_term_event(k(KeyCode::Char('/')));
        app.on_term_event(k(KeyCode::Down));
        let palette = paint(&mut app, 80);
        assert!(palette.above > bare);

        app.on_term_event(ctrl('r'));
        assert_eq!(paint(&mut app, 80).above, bare);
        typ(&mut app, "zzz");
        let tail = paint(&mut app, 80);
        assert_eq!((tail.above, &tail.composer[0][..]), (bare, "› /"));

        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(paint(&mut app, 80), palette);
    }

    /// A hit far down a long prompt is scrolled into view, whole even where
    /// it wraps, and the tail is as tall as what it paints.
    #[tokio::test]
    async fn a_hit_far_down_a_long_prompt_is_in_view() {
        let lines: Vec<String> = (0..40).map(|i| format!("line {i:02}")).collect();
        let words: Vec<String> = (0..80).map(|i| format!("word{i:02}")).collect();
        let (mut app, _ws) = app_with(&[&lines.join("\n"), "one\ntwo\nthree", &words.join(" ")]);
        app.on_term_event(ctrl('r'));
        let top = paint(&mut app, 30);
        assert_eq!(top.composer.len(), 10);
        assert!(top.composer[0].starts_with("› word00"), "{top:?}");

        let query = "word50 word51 word52 word53 word54";
        typ(&mut app, query);
        let tail = paint(&mut app, 30);
        assert_eq!(tail.composer.len(), 10);
        assert_eq!(tail.marked, query, "{tail:?}");

        app.on_term_event(k(KeyCode::Esc));
        app.on_term_event(ctrl('r'));
        typ(&mut app, "LINE 31");
        let tail = paint(&mut app, 30);
        assert_eq!(tail.composer.len(), 10);
        assert!(tail.composer.contains(&"  line 31".to_string()), "{tail:?}");
        assert_eq!(tail.marked, "line 31");

        app.on_term_event(k(KeyCode::Esc));
        app.on_term_event(ctrl('r'));
        typ(&mut app, "two");
        let tail = paint(&mut app, 30);
        assert_eq!(tail.composer, ["› one", "  two", "  three"]);
    }

    /// The hardware cursor follows the query in display columns, where an
    /// IME composes.
    #[tokio::test]
    async fn the_cursor_sits_after_a_wide_query() {
        let (mut app, _ws) = app_with(&["この日本語を直して"]);
        app.on_term_event(ctrl('r'));
        assert_eq!(paint(&mut app, 80).cursor, Some((8, 0)));
        typ(&mut app, "日本");
        let tail = paint(&mut app, 80);
        assert_eq!(tail.cursor, Some((12, 0)));
        assert_eq!(tail.marked, "日本");
    }

    /// Narrowing drops the keys, then the position, then the query's start.
    #[tokio::test]
    async fn a_narrow_row_sheds_parts_instead_of_overflowing() {
        let (mut app, _ws) = app_with(PROMPTS);
        app.on_term_event(ctrl('r'));
        typ(&mut app, "cargo");
        let mut row = |width| paint(&mut app, width).bottom;
        let keys = "enter edit · ctrl+r older · esc cancel";
        assert_eq!(row(68), format!("  Find  cargo  match 1 of 2  {keys}"));
        assert_eq!(row(67), format!("{:54}match 1 of 2", "  Find  cargo"));
        assert_eq!(row(28), "  Find  cargo  match 1 of 2");
        assert_eq!(row(27), "  Find  cargo");

        for query in [
            "cargo",
            "no such prompt anywhere",
            "過去の日本語のプロンプト",
        ] {
            let (mut app, _ws) = app_with(PROMPTS);
            app.on_term_event(ctrl('r'));
            typ(&mut app, query);
            for width in 11..100 {
                let tail = paint(&mut app, width);
                let field = tail.bottom.strip_prefix("  Find  ").unwrap();
                let shown = field.split("  ").next().unwrap();
                assert!(query.ends_with(shown), "{width}: {tail:?}");
                let rest = field[shown.len()..].trim_start();
                assert!(
                    ["", "match 1 of 2", "no match"].contains(&rest)
                        || rest == format!("match 1 of 2  {keys}")
                        || rest == "no match  esc cancel",
                    "{width}: {tail:?}"
                );
                assert!(rest.is_empty() || shown == query, "{width}: {tail:?}");
                // The cursor's own column is free, and on screen.
                let after = 8 + ui::cols(shown) as u16;
                assert!(after < width, "{width}: {tail:?}");
                assert_eq!(tail.cursor, Some((after, 0)), "{width}: {tail:?}");
            }
        }
    }
}
