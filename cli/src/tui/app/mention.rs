//! The `@` path completion: type part of a name, pick the workspace path.
//!
//! The list paints above the composer, where the slash palette does. Typing,
//! deleting or pasting in a mention opens it; moving the cursor into one does
//! not. A worker thread walks the workspace; this side ranks what it found and
//! asks the read policy about the rows in view, so the list follows the typing
//! in a large workspace too.

mod index;
mod token;

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::{Line, Span};
use sakanacode_core::policy::Policy;
use tokio::sync::oneshot;
use unicode_segmentation::UnicodeSegmentation;

use super::super::ui;
use super::App;
use crate::cli::PermissionMode;
use index::{Bounds, Index};
use token::Token;

/// Matches on screen at once; the list scrolls through the rest.
const MAX_ROWS: usize = 8;

/// Completed paths remembered for this session.
const MAX_RECENT: usize = 16;

/// How long an index, or an answer of the policy, serves before the next use
/// asks again.
const MAX_AGE: Duration = Duration::from_secs(30);

/// Where a walk of the workspace, or of one directory in it, stops.
const WALK_BOUNDS: Bounds = Bounds {
    entries: 20_000,
    depth: 32,
};

/// What the row under the matches says when a bound cut the walk short,
/// longest first. The row takes the first that fits, else the last.
const PARTIAL_NOTES: [&str; 3] = [
    "not every file is listed · type a directory prefix, like @src/",
    "type a directory prefix, like @src/",
    "type a directory prefix",
];

/// Everything the completion keeps between keys.
#[derive(Debug)]
pub(super) struct Mentions {
    view: View,
    /// Completed paths, newest first.
    recent: Vec<String>,
    /// The walks and what they found. `None` until the first mention is
    /// typed.
    indexes: Option<Indexes>,
    bounds: Bounds,
    /// Builds the policy that decides which paths are listed.
    policy: fn(PermissionMode, &Path, bool) -> Policy,
}

/// Whether the list is on screen, and for which mention.
#[derive(Clone, Debug, Default)]
enum View {
    #[default]
    Closed,
    /// Nothing to show yet, but a walk under way may bring it.
    Awaiting(Token),
    Open(Open),
}

impl View {
    fn token(&self) -> Option<&Token> {
        match self {
            Self::Closed => None,
            Self::Awaiting(token) | Self::Open(Open { token, .. }) => Some(token),
        }
    }
}

/// An open list. It has rows, or is partial, or both, and the policy allows
/// every row in view.
#[derive(Clone, Debug)]
struct Open {
    token: Token,
    /// The matching paths, best first.
    rows: Vec<String>,
    /// The selected path, as an index into `rows`.
    selected: usize,
    /// Whether the index behind `rows` misses files.
    partial: bool,
}

impl Open {
    /// The rows on a screen with room for `height` of them.
    fn in_view(&self, height: usize) -> Range<usize> {
        let shown = self.rows.len().min(MAX_ROWS).min(height);
        let top = (self.selected + 1).saturating_sub(shown);
        top..top + shown
    }
}

/// What to walk, and how far.
#[derive(Clone, Debug)]
struct Workspace<'a> {
    cwd: &'a Path,
    bounds: &'a Bounds,
}

/// Answers whether the session may read a path of the workspace.
#[derive(Clone, Debug)]
struct Reader {
    policy: Policy,
    root: PathBuf,
    /// The answers given since `since`.
    verdicts: HashMap<String, bool>,
    since: Instant,
}

impl Reader {
    fn new(policy: Policy, root: &Path) -> Self {
        Self {
            policy,
            root: root.to_path_buf(),
            verdicts: HashMap::new(),
            since: Instant::now(),
        }
    }

    fn allows(&mut self, path: &str) -> bool {
        if self.since.elapsed() >= MAX_AGE {
            self.verdicts.clear();
            self.since = Instant::now();
        }
        // The policy goes to the disk for each path it is asked about.
        if let Some(&known) = self.verdicts.get(path) {
            return known;
        }
        let allowed = self.policy.check_read(&self.root.join(path));
        self.verdicts.insert(path.to_string(), allowed);
        allowed
    }
}

/// A policy that answers reads in `cwd` as the session's file tools do.
fn read_policy(mode: PermissionMode, cwd: &Path, allow_network: bool) -> Policy {
    let policy = crate::spawn::policy_for(mode, cwd, allow_network);
    if policy.check_read(cwd) {
        policy
    } else {
        // A policy that denies the workspace denies all in it, too. `strict`
        // gives that answer without going to the disk for each path.
        Policy::strict()
    }
}

/// A finished index and when its walk ended.
#[derive(Clone, Debug)]
struct Walked {
    index: Index,
    at: Instant,
}

/// A walk's life: the first one, then a result that newer ones replace.
///
/// Dropping it cancels the walk that is under way.
#[derive(Debug)]
enum Walk {
    First(oneshot::Receiver<Walked>),
    Done(Walked),
    /// The old result serves until the new one is in.
    Again(Walked, oneshot::Receiver<Walked>),
}

impl Walk {
    /// Start walking `prefix` on a thread of its own.
    fn start(workspace: &Workspace, prefix: &str) -> oneshot::Receiver<Walked> {
        let (done, walked) = oneshot::channel();
        let (cwd, prefix) = (workspace.cwd.to_path_buf(), prefix.to_string());
        let bounds = workspace.bounds.clone();
        // Not on the runtime's blocking pool, which quitting would wait for.
        // A thread that does not start drops `done`, which `advance` reads as
        // a walk with nothing new.
        let _ = std::thread::Builder::new()
            .name("mention-walk".into())
            .spawn(move || {
                let index = Index::walk(&cwd, &prefix, &bounds, || done.is_closed());
                let _ = done.send(Walked {
                    index,
                    at: Instant::now(),
                });
            });
        walked
    }

    /// Take in a finished walk, and start the next when the result is old.
    fn advance(self, workspace: &Workspace, prefix: &str) -> Self {
        use oneshot::error::TryRecvError::{Closed, Empty};
        let latest = match self {
            Self::First(mut rx) => match rx.try_recv() {
                Ok(walked) => walked,
                Err(Empty) => return Self::First(rx),
                Err(Closed) => Walked {
                    index: Index::default(),
                    at: Instant::now(),
                },
            },
            Self::Again(old, mut rx) => match rx.try_recv() {
                Ok(walked) => walked,
                Err(Empty) => return Self::Again(old, rx),
                Err(Closed) => Walked {
                    index: old.index,
                    at: Instant::now(),
                },
            },
            Self::Done(walked) => walked,
        };
        if latest.at.elapsed() < MAX_AGE {
            Self::Done(latest)
        } else {
            Self::Again(latest, Self::start(workspace, prefix))
        }
    }

    fn index(&self) -> Option<&Index> {
        match self {
            Self::First(_) => None,
            Self::Done(walked) | Self::Again(walked, _) => Some(&walked.index),
        }
    }
}

/// The indexes built under one permission mode, and its policy.
#[derive(Debug)]
struct Indexes {
    mode: PermissionMode,
    reader: Reader,
    /// The whole workspace.
    whole: Walk,
    /// One directory of it, by its prefix, for when `whole` is partial.
    inside: Option<(String, Walk)>,
}

impl Indexes {
    fn new(workspace: &Workspace, mode: PermissionMode, policy: Policy) -> Self {
        Self {
            mode,
            reader: Reader::new(policy, workspace.cwd),
            whole: Walk::First(Walk::start(workspace, "")),
            inside: None,
        }
    }

    /// Bring the indexes up to date for `query`, starting the walks it needs.
    fn advance(self, workspace: &Workspace, query: &str) -> Self {
        let whole = self.whole.advance(workspace, "");
        let prefix = query.rfind('/').map_or("", |at| &query[..=at]);
        let cut = whole.index().is_some_and(|index| index.partial);
        let inside = (cut && !prefix.is_empty()).then(|| match self.inside {
            Some((walked, walk)) if covers(&walked, &walk, prefix) => {
                let walk = walk.advance(workspace, &walked);
                (walked, walk)
            }
            _ => (
                prefix.to_string(),
                Walk::First(Walk::start(workspace, prefix)),
            ),
        });
        Self {
            whole,
            inside,
            ..self
        }
    }

    /// The index to search: the typed directory's own, or the whole one
    /// while that has nothing.
    fn current(&self) -> Option<&Index> {
        self.inside
            .as_ref()
            .and_then(|(_, walk)| walk.index())
            // A query with a `/` in it need not name a directory, and the
            // whole index may still hold a match for it.
            .filter(|index| !index.paths.is_empty())
            .or_else(|| self.whole.index())
    }

    fn walks(&self) -> impl Iterator<Item = &Walk> {
        let inside = self.inside.as_ref().map(|(_, walk)| walk);
        std::iter::once(&self.whole).chain(inside)
    }

    /// Whether a walk has a result that nobody has taken in yet.
    fn delivered(&self) -> bool {
        self.walks().any(|walk| match walk {
            Walk::First(rx) | Walk::Again(_, rx) => !rx.is_empty(),
            Walk::Done(_) => false,
        })
    }

    /// Whether a walk has yet to hand over what it finds.
    fn walking(&self) -> bool {
        self.walks().any(|walk| !matches!(walk, Walk::Done(_)))
    }
}

/// Whether the walk of `walked` answers for `prefix` too: the same directory,
/// or one below it that a complete walk went through.
fn covers(walked: &str, walk: &Walk, prefix: &str) -> bool {
    walked == prefix
        || (prefix.starts_with(walked) && walk.index().is_some_and(|index| !index.partial))
}

impl Mentions {
    /// A completion with its list closed and nothing walked yet.
    pub(super) fn new() -> Self {
        Self {
            view: View::Closed,
            recent: Vec::new(),
            indexes: None,
            bounds: WALK_BOUNDS,
            policy: read_policy,
        }
    }

    /// Open the list for `token`, or await its index, or close it when there
    /// is nothing to list.
    fn list(&mut self, token: Token, cwd: &Path, mode: PermissionMode, allow_network: bool) {
        let workspace = Workspace {
            cwd,
            bounds: &self.bounds,
        };
        let indexes = self
            .indexes
            .take()
            .filter(|indexes| indexes.mode == mode)
            .unwrap_or_else(|| {
                Indexes::new(&workspace, mode, (self.policy)(mode, cwd, allow_network))
            });
        let indexes = self
            .indexes
            .insert(indexes.advance(&workspace, &token.query));
        let Some(index) = indexes.current() else {
            self.view = View::Awaiting(token);
            return;
        };

        // A line reference after a file's whole path: the mention is written,
        // and the arrows and Tab must not go to a file of a similar name.
        let is_file = !token.query.ends_with('/') && index.paths.contains(&token.query);
        if is_file && !token.suffix.is_empty() {
            self.view = View::Closed;
            return;
        }

        // A partial index cannot tell a deleted path from one it missed.
        let cut = indexes.whole.index().is_some_and(|whole| whole.partial);
        let recent: Vec<_> = self
            .recent
            .iter()
            .filter(|path| cut || index.paths.contains(path))
            .map(String::as_str)
            .collect();
        let rows = index.rank(&token.query, &recent);
        // A fresh index must not move the selection off its path.
        let selected = match &self.view {
            View::Open(open) if open.token.query == token.query => open
                .rows
                .get(open.selected)
                .and_then(|path| rows.iter().position(|row| row == path)),
            _ => None,
        };
        let awaited = indexes.walking().then(|| token.clone());
        self.view = View::Open(Open {
            token,
            rows,
            selected: selected.unwrap_or(0),
            partial: index.partial,
        });
        self.drop_denied();
        // The walk under way may list a file the old index has not seen.
        if let (View::Closed, Some(token)) = (&self.view, awaited) {
            self.view = View::Awaiting(token);
        }
    }

    /// Drop the rows the policy denies until none is in view, and close a
    /// list that is left with nothing to show.
    ///
    /// Call it after anything that brings other rows into view.
    fn drop_denied(&mut self) {
        let (View::Open(open), Some(indexes)) = (&mut self.view, &mut self.indexes) else {
            return;
        };
        while let Some(denied) = open
            .in_view(MAX_ROWS)
            .find(|&row| !indexes.reader.allows(&open.rows[row]))
        {
            open.rows.remove(denied);
            // The selection keeps its path. When that is the row dropped, the
            // next one takes its place, or the one before it at the end.
            if denied < open.selected || open.selected == open.rows.len() {
                open.selected = open.selected.saturating_sub(1);
            }
        }
        if open.rows.is_empty() && !open.partial {
            self.view = View::Closed;
        }
    }

    /// Remember a completed path, the newest first.
    fn remember(&mut self, path: String) {
        self.recent.retain(|known| *known != path);
        self.recent.insert(0, path);
        self.recent.truncate(MAX_RECENT);
    }

    /// The list's rows for a room of `height` rows (none while it is closed).
    ///
    /// A room too small still gets one match and, when the index is partial,
    /// the row that says so.
    pub(super) fn render(&self, width: u16, height: usize) -> Vec<Line<'static>> {
        let View::Open(open) = &self.view else {
            return Vec::new();
        };
        let height = height.saturating_sub(usize::from(open.partial));
        let room = usize::from(width).saturating_sub(ui::MARKER_W);
        let mut lines: Vec<_> = open
            .in_view(height.max(1))
            .map(|row| {
                let selected = row == open.selected;
                Line::from(vec![
                    ui::marker(selected),
                    Span::styled(path_tail(&open.rows[row], room), ui::name_style(selected)),
                ])
            })
            .collect();
        if open.partial {
            let [.., shortest] = PARTIAL_NOTES;
            let note = PARTIAL_NOTES.into_iter().find(|n| ui::cols(n) <= room);
            lines.push(Line::from(vec![
                ui::marker(false),
                Span::styled(note.unwrap_or(shortest), ui::desc_style(false)),
            ]));
        }
        lines
    }
}

/// `path` in at most `max` columns. The end stays, where the file name is.
fn path_tail(path: &str, max: usize) -> String {
    if ui::cols(path) <= max {
        return path.to_string();
    }
    let mut free = max.saturating_sub(1);
    let from = path
        .grapheme_indices(true)
        .rev()
        .map_while(|(at, grapheme)| {
            free = free.checked_sub(ui::cols(grapheme))?;
            Some(at)
        })
        .last()
        .unwrap_or(path.len());
    format!("…{}", &path[from..])
}

impl App {
    /// The mention the cursor is in, if its list may be on screen.
    ///
    /// `None` while something else has the keys (a panel, a view, a search, a
    /// history walk), and for a mention that runs into a paste label.
    fn mention_at_cursor(&self) -> Option<Token> {
        if self.modal.is_some()
            || self.tool_view.is_some()
            || self.history_search.is_some()
            || self.history.walking()
        {
            return None;
        }
        let token = Token::at(&self.composer.text, self.composer.cursor)?;
        let apart = |l: &Range<usize>| l.end <= token.span.start || token.span.end <= l.start;
        let labels = self.composer.label_ranges();
        labels.iter().all(apart).then_some(token)
    }

    /// Open the list for the mention under the cursor, or close it when
    /// there is none.
    ///
    /// Call it after an edit of the draft.
    pub(super) fn mention_typed(&mut self) {
        match self.mention_at_cursor() {
            Some(token) => self
                .mentions
                .list(token, &self.cwd, self.mode, self.allow_network),
            None => self.mentions.view = View::Closed,
        }
    }

    /// Close the list unless the cursor is still in the mention it is for.
    ///
    /// Never opens one. Call it after anything that may have changed the
    /// draft, the cursor, or who has the keys.
    pub(super) fn settle_mentions(&mut self) {
        if self.mentions.view.token() != self.mention_at_cursor().as_ref() {
            self.mentions.view = View::Closed;
        }
    }

    /// Recompute a list that is open or awaited; a closed one stays closed.
    ///
    /// Call it when the index or the permission mode changed.
    pub(super) fn refresh_mentions(&mut self) {
        if !matches!(self.mentions.view, View::Closed) {
            self.mention_typed();
        }
    }

    /// Time tick: recompute an open or awaited list when a walk has finished.
    pub(super) fn tick_mentions(&mut self) {
        let indexes = self.mentions.indexes.as_ref();
        if indexes.is_some_and(Indexes::delivered) {
            self.refresh_mentions();
        }
    }

    /// Keys the open list takes: the arrows move through it, Tab completes,
    /// Esc closes it. False for every other key, and while it is closed. A
    /// list without a match takes only Esc.
    ///
    /// Esc also gives up on a list that is still awaited, and stays the
    /// caller's to act on.
    pub(super) fn on_mention_key(&mut self, key: &KeyEvent) -> bool {
        if key.code == KeyCode::Esc {
            let view = std::mem::take(&mut self.mentions.view);
            return matches!(view, View::Open(_));
        }
        let View::Open(open) = &mut self.mentions.view else {
            return false;
        };
        let count = open.rows.len();
        match key.code {
            // The row about missing files, alone: nothing to pick.
            _ if count == 0 => return false,
            KeyCode::Up => open.selected = (open.selected + count - 1) % count,
            KeyCode::Down => open.selected = (open.selected + 1) % count,
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.complete_mention();
                return true;
            }
            _ => return false,
        }
        self.mentions.drop_denied();
        true
    }

    /// Put the selected path in the draft. A directory's list goes on with
    /// what is in it; a file's is done.
    fn complete_mention(&mut self) {
        let View::Open(mut open) = std::mem::take(&mut self.mentions.view) else {
            return;
        };
        let path = open.rows.swap_remove(open.selected);
        let written = open.token.completed(&path);
        self.composer.replace(open.token.span, &written);
        let is_dir = path.ends_with('/');
        self.mentions.remember(path);
        if is_dir {
            self.mention_typed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::op::{Operation, TurnState};
    use super::super::test_support::*;
    use super::super::Block;
    use super::*;
    use crossterm::event::Event as CtEvent;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use sakanacode_core::policy::ReadMode;
    use sakanacode_core::policy::WriteMode;

    /// An app over a workspace holding `files`; a name ending in `/` is a
    /// directory. The workspace lives as long as the returned guard.
    fn app_with(files: &[&str]) -> (App, tempfile::TempDir) {
        let ws = tempfile::tempdir().unwrap();
        for file in files {
            create(&ws, file);
        }
        (mk_in(ws.path().to_path_buf()), ws)
    }

    fn create(ws: &tempfile::TempDir, file: &str) {
        let at = ws.path().join(file);
        if file.ends_with('/') {
            std::fs::create_dir_all(at).unwrap();
        } else {
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, "").unwrap();
        }
    }

    /// The painted list on a `width` by `height` terminal: the rows between
    /// the live region and the composer.
    fn list_at(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let live = app.live_lines_capped(width, App::LIVE_TEXT_ROWS).len();
        let mut buf = Buffer::empty(Rect::new(0, 0, width, app.tail_height(width, height)));
        app.render_tail_into(&mut buf);
        (0..buf.area.height)
            .map(|y| {
                let row: String = (0..width).map(|x| buf[(x, y)].symbol()).collect();
                row.trim_end().to_string()
            })
            .skip(live)
            .take_while(|row| !row.starts_with('─'))
            .collect()
    }

    fn list(app: &mut App) -> Vec<String> {
        list_at(app, 80, 40)
    }

    /// Tick until the list is as `done` wants it, for at most ten seconds.
    fn wait(app: &mut App, done: impl Fn(&[String]) -> bool) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            app.on_tick();
            let rows = list(app);
            if done(&rows) {
                return rows;
            }
            assert!(Instant::now() < deadline, "the list stayed {rows:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// [`app_with`], its index already built, so that the list follows each
    /// key at once. The draft is empty.
    fn ready(files: &[&str]) -> (App, tempfile::TempDir) {
        let (mut app, ws) = app_with(files);
        index(&mut app);
        (app, ws)
    }

    fn index(app: &mut App) {
        typ(app, "@");
        wait(app, |rows| !rows.is_empty());
        press(app, KeyCode::Backspace);
    }

    /// [`app_with`], its first walk on the way. Sending what [`landed`] makes
    /// through the returned end delivers it.
    fn awaiting(files: &[&str]) -> (App, tempfile::TempDir, oneshot::Sender<Walked>) {
        let (mut app, ws) = app_with(files);
        let (land, walk) = oneshot::channel();
        app.mentions.indexes = Some(Indexes {
            mode: app.mode,
            reader: Reader::new(Policy::full_access(), ws.path()),
            whole: Walk::First(walk),
            inside: None,
        });
        (app, ws, land)
    }

    fn landed(ws: &tempfile::TempDir) -> Walked {
        Walked {
            index: Index::walk(ws.path(), "", &WALK_BOUNDS, || false),
            at: Instant::now(),
        }
    }

    fn press(app: &mut App, code: KeyCode) {
        app.on_term_event(k(code));
    }

    /// The draft with `|` at the cursor.
    fn draft(app: &App) -> String {
        let mut text = app.composer.text.clone();
        text.insert(app.composer.cursor, '|');
        text
    }

    /// The number of the submission this makes. Two calls in a row are one
    /// apart; anything the app sent between them adds to that.
    fn submission(app: &App) -> u64 {
        let id = app.submitter.interrupt();
        id.trim_start_matches("sub-").parse().unwrap()
    }

    const FILES: &[&str] = &["src/main.rs", "src/tui/keys.rs", "README.md"];

    #[tokio::test]
    async fn typing_part_of_a_name_and_tab_writes_the_path() {
        let (mut app, _ws) = app_with(FILES);
        typ(&mut app, "fix @KEY");
        let rows = wait(&mut app, |rows| !rows.is_empty());
        assert_eq!(rows, ["  ><> src/tui/keys.rs"]);

        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "fix @src/tui/keys.rs|");
        assert_eq!(list(&mut app), [""; 0], "a file closes the list");

        // One undo step takes the completion back, the next one the typing.
        app.on_term_event(ctrl('z'));
        assert_eq!(draft(&app), "fix @KEY|");
        app.on_term_event(ctrl('z'));
        assert_eq!(draft(&app), "|");
    }

    /// With the index there, each key's own frame has its matches.
    #[tokio::test]
    async fn the_list_follows_each_key() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "@");
        assert_eq!(
            list(&mut app),
            [
                "  ><> README.md",
                "      src/",
                "      src/main.rs",
                "      src/tui/",
                "      src/tui/keys.rs"
            ]
        );
        typ(&mut app, "ma");
        assert_eq!(list(&mut app), ["  ><> src/main.rs"]);
        typ(&mut app, "zz");
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(list(&mut app), ["  ><> src/main.rs"]);
    }

    /// The list stays while the cursor moves inside its mention, selection
    /// included, and goes when the cursor leaves.
    #[tokio::test]
    async fn the_list_lasts_as_long_as_the_cursor_is_in_its_mention() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "see @src");
        press(&mut app, KeyCode::Down);
        let rows = list(&mut app);
        assert_eq!(rows[..2], ["      src/", "  ><> src/tui/"]);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        assert_eq!(list(&mut app), rows);
        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "see @src/tui/|");

        assert_ne!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Home);
        assert_eq!(list(&mut app), [""; 0]);
    }

    #[tokio::test]
    async fn moving_into_a_mention_opens_nothing() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "@src x");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        assert_eq!(draft(&app), "@src| x");
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Right);
        assert_eq!(draft(&app), "@|src x");
        app.on_tick();
        assert_eq!(list(&mut app), [""; 0]);

        // Typing there does.
        typ(&mut app, "s");
        press(&mut app, KeyCode::Backspace);
        assert_ne!(list(&mut app), [""; 0]);
    }

    #[tokio::test]
    async fn the_arrows_cross_the_lines_of_a_draft_with_a_mention() {
        let (mut app, _ws) = ready(FILES);
        app.history.remember("@src\nab earlier");
        typ(&mut app, "@src");
        app.on_term_event(ctrl('j'));
        typ(&mut app, "ab");
        press(&mut app, KeyCode::Up);
        assert_eq!(draft(&app), "@s|rc\nab");
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Up);
        assert_eq!(draft(&app), "@src\nab earlier|");
    }

    #[tokio::test]
    async fn a_list_typed_before_the_first_walk_lands_opens_with_it() {
        let (mut app, ws, land) = awaiting(FILES);
        typ(&mut app, "@ma");
        app.on_tick();
        assert_eq!(list(&mut app), [""; 0]);
        land.send(landed(&ws)).unwrap();
        app.on_tick();
        assert_eq!(list(&mut app), ["  ><> src/main.rs"]);
    }

    /// Esc gives up on a list that is not there yet, and is an Esc as ever.
    #[tokio::test]
    async fn esc_before_the_first_walk_lands_keeps_the_list_closed() {
        let (mut app, ws, land) = awaiting(FILES);
        typ(&mut app, "@ma");
        press(&mut app, KeyCode::Esc);
        land.send(landed(&ws)).unwrap();
        app.on_tick();
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app), "|");

        let (mut app, _ws, _land) = awaiting(FILES);
        typ(&mut app, "@ma");
        app.op = Operation::Turn(TurnState::new("t".into()));
        let sent = submission(&app);
        press(&mut app, KeyCode::Esc);
        assert_eq!(submission(&app), sent + 2, "interrupted");
    }

    /// The list that was on its way is for the mention that was typed.
    #[tokio::test]
    async fn an_awaited_list_opens_for_no_other_mention() {
        let (mut app, ws, land) = awaiting(FILES);
        typ(&mut app, "@ma");
        app.set_composer("see @src".into());
        land.send(landed(&ws)).unwrap();
        app.on_tick();
        assert_eq!(list(&mut app), [""; 0]);

        let (mut app, ws, land) = awaiting(FILES);
        typ(&mut app, "@src @ma");
        app.on_term_event(kmod(KeyCode::Left, KeyModifiers::ALT));
        press(&mut app, KeyCode::Left);
        assert_eq!(draft(&app), "@src| @ma");
        land.send(landed(&ws)).unwrap();
        app.on_tick();
        assert_eq!(list(&mut app), [""; 0]);
    }

    /// Text that is no mention, or matches nothing, leaves every key alone.
    #[tokio::test]
    async fn without_a_match_the_keys_do_what_they_did() {
        for text in ["me@src", "@nobody", "@/src", "@~/src", "@src/../src"] {
            let (mut app, _ws) = ready(FILES);
            app.history.remember(&format!("{text} earlier"));
            typ(&mut app, text);
            assert_eq!(list(&mut app), [""; 0], "{text}");
            press(&mut app, KeyCode::Tab);
            assert_eq!(app.composer.text, text);
            press(&mut app, KeyCode::Up);
            assert_eq!(app.composer.text, format!("{text} earlier"));
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Esc);
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.composer.text, "", "{text}");
        }
    }

    #[tokio::test]
    async fn the_arrows_wrap_and_the_selection_stays_in_view() {
        let files: Vec<String> = (0..12).map(|i| format!("f{i:02}.rs")).collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let (mut app, _ws) = ready(&files);
        typ(&mut app, "@");
        let shown = |app: &mut App| {
            let rows = list(app);
            assert_eq!(rows.len(), MAX_ROWS);
            let at = rows.iter().position(|row| row.contains("><>")).unwrap();
            (rows[0][6..].to_string(), rows[at][6..].to_string())
        };
        let row = |top: &str, selected: &str| (top.to_string(), selected.to_string());
        assert_eq!(shown(&mut app), row("f00.rs", "f00.rs"));
        press(&mut app, KeyCode::Up);
        assert_eq!(shown(&mut app), row("f04.rs", "f11.rs"));
        press(&mut app, KeyCode::Down);
        assert_eq!(shown(&mut app), row("f00.rs", "f00.rs"));
        for _ in 0..8 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(shown(&mut app), row("f01.rs", "f08.rs"));

        // A short terminal shows fewer rows, the selected one among them.
        let rows = list_at(&mut app, 80, 9);
        assert!(rows.len() < MAX_ROWS);
        assert!(rows.contains(&"  ><> f08.rs".to_string()), "{rows:?}");

        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "@f08.rs|");
    }

    #[tokio::test]
    async fn a_narrow_row_keeps_the_file_name() {
        let (mut app, _ws) = ready(&["some/long/way/down/日本語.rs"]);
        typ(&mut app, "@.rs");
        assert_eq!(
            list_at(&mut app, 34, 40)[0],
            "  ><> some/long/way/down/日 本 語 .rs"
        );
        let row = list_at(&mut app, 24, 40).remove(0);
        assert_eq!(row, "  ><> …ay/down/日 本 語 .rs");
        for width in 16..40 {
            let row = list_at(&mut app, width, 40).remove(0);
            assert!(row.ends_with("日 本 語 .rs"), "{width}: {row:?}");
        }
    }

    /// Esc closes the list and does nothing else; the next one is an Esc as
    /// ever.
    #[tokio::test]
    async fn esc_closes_the_list_and_nothing_more() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "@src");
        app.op = Operation::Turn(TurnState::new("t".into()));
        let sent = submission(&app);
        press(&mut app, KeyCode::Esc);
        assert_eq!(submission(&app), sent + 1, "the turn goes on");
        assert_eq!(list(&mut app), [""; 0]);
        assert_eq!(draft(&app), "@src|");
        press(&mut app, KeyCode::Esc);
        assert_eq!(submission(&app), sent + 3, "interrupted");

        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "@src");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app), "@src|", "one press after the list's own");
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app), "|");
    }

    #[tokio::test]
    async fn a_dismissed_list_stays_closed_until_the_mention_is_typed_in() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "see @src");
        press(&mut app, KeyCode::Esc);

        // Not by moving, nor by edits after or before it.
        press(&mut app, KeyCode::Left);
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::End);
        typ(&mut app, " now");
        press(&mut app, KeyCode::Home);
        typ(&mut app, "please ");
        app.on_term_event(kmod(KeyCode::Right, KeyModifiers::ALT));
        app.on_term_event(kmod(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(draft(&app), "please see @src| now");
        assert_eq!(list(&mut app), [""; 0]);

        typ(&mut app, "/");
        assert_ne!(list(&mut app), [""; 0]);
    }

    /// Enter sends the draft as typed, even while the list is open.
    #[tokio::test]
    async fn enter_submits_the_mention_as_plain_text() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "read @main");
        assert_ne!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Enter);
        assert!(app.is_busy());
        assert!(
            matches!(app.transcript.blocks().last(), Some(Block::User(t)) if t == "read @main")
        );
        assert_eq!((draft(&app).as_str(), list(&mut app).len()), ("|", 0));
    }

    /// Shift+Tab and the editing chords act as they do without a list.
    #[tokio::test]
    async fn other_keys_act_on_the_draft_and_the_app() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "@main");
        for shift_tab in [k(KeyCode::BackTab), kmod(KeyCode::Tab, KeyModifiers::SHIFT)] {
            let mode = app.mode();
            app.on_term_event(shift_tab);
            assert_ne!(app.mode(), mode);
            wait(&mut app, |rows| !rows.is_empty());
        }
        app.on_term_event(ctrl('j'));
        assert_eq!(draft(&app), "@main\n|");
        press(&mut app, KeyCode::Backspace);
        app.on_term_event(ctrl('w'));
        assert_eq!(draft(&app), "|");
    }

    #[tokio::test]
    async fn completing_replaces_the_whole_mention_and_keeps_the_lines() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "see @mainx:120-160 now");
        app.on_term_event(kmod(KeyCode::Left, KeyModifiers::ALT));
        press(&mut app, KeyCode::Left);
        for _ in 0..":120-160".len() {
            press(&mut app, KeyCode::Left);
        }
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Left);
        assert_eq!(draft(&app), "see @mai|n:120-160 now");
        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "see @src/main.rs:120-160| now");
        assert_eq!(list(&mut app), [""; 0]);
    }

    #[tokio::test]
    async fn a_directory_goes_on_and_whitespace_is_quoted() {
        let (mut app, _ws) = ready(&["my docs/read me.md", "my docs/other.md"]);
        typ(&mut app, "@docs:7");
        assert_eq!(list(&mut app)[0], "  ><> my docs/");
        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "@\"my docs/\":7|");
        assert_eq!(
            list(&mut app),
            ["  ><> my docs/other.md", "      my docs/read me.md"]
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "@\"my docs/read me.md\":7|");
        assert_eq!(list(&mut app), [""; 0]);

        // Typing on after a completed directory narrows inside it.
        app.composer.reset();
        typ(&mut app, "@\"my docs/\"rea");
        assert_eq!(list(&mut app), ["  ><> my docs/read me.md"]);
    }

    /// Not even the list of the other files with that name.
    #[tokio::test]
    async fn a_line_reference_after_a_completed_file_opens_nothing() {
        for files in [&["src/main.rs"][..], &["src/main.rs", "src/x/main.rs"]] {
            let (mut app, _ws) = ready(files);
            typ(&mut app, "@main");
            press(&mut app, KeyCode::Tab);
            for c in [":", "1", "2", "0", "-", "1", "6", "0"] {
                typ(&mut app, c);
                assert_eq!(list(&mut app), [""; 0], "{}", draft(&app));
            }
            assert_eq!(draft(&app), "@src/main.rs:120-160|");
        }
    }

    /// A reference still being typed is kept, too.
    #[tokio::test]
    async fn a_half_typed_line_reference_does_not_hide_the_matches() {
        let (mut app, _ws) = ready(FILES);
        for suffix in [":", ":120-"] {
            typ(&mut app, &format!("@ma{suffix}"));
            assert_eq!(list(&mut app), ["  ><> src/main.rs"], "{suffix}");
            press(&mut app, KeyCode::Tab);
            assert_eq!(draft(&app), format!("@src/main.rs{suffix}|"));
            app.composer.reset();
        }
    }

    #[tokio::test]
    async fn a_path_typed_in_full_lists_nothing() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "@src/main.r");
        assert_eq!(list(&mut app), ["  ><> src/main.rs"]);
        typ(&mut app, "s");
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(list(&mut app), ["  ><> src/main.rs"]);
    }

    #[tokio::test]
    async fn a_mention_that_runs_into_a_paste_label_has_no_list() {
        let (mut app, _ws) = ready(&["src/main.rs", "[Pasted.rs"]);
        typ(&mut app, "@[Pasted");
        assert_eq!(list(&mut app), ["  ><> [Pasted.rs"]);
        app.composer.reset();

        // The same words, but a label's.
        typ(&mut app, "@");
        app.on_term_event(CtEvent::Paste(["line"; 12].join("\n")));
        press(&mut app, KeyCode::Left);
        assert!(draft(&app).starts_with("@|[Pasted text"));
        assert_eq!(list(&mut app), [""; 0]);

        // Apart from the label it completes, and the label stays whole.
        typ(&mut app, "mai ");
        press(&mut app, KeyCode::Left);
        typ(&mut app, "n");
        press(&mut app, KeyCode::Tab);
        assert!(draft(&app).starts_with("@src/main.rs| [Pasted text"));
        assert!(app.composer.expanded().ends_with("line\nline"));
    }

    #[tokio::test]
    async fn the_list_closes_when_something_else_has_the_keys() {
        // The tool view and the search hand the draft back without its list.
        for key in ['o', 'r'] {
            let (mut app, _ws) = ready(FILES);
            typ(&mut app, "@src");
            assert_ne!(list(&mut app), [""; 0]);
            app.on_term_event(ctrl(key));
            app.on_tick();
            assert_eq!(list(&mut app), [""; 0], "ctrl+{key}");
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Tab);
            press(&mut app, KeyCode::Esc);
            assert_eq!(draft(&app), "@src|");
            assert_eq!(list(&mut app), [""; 0], "ctrl+{key}");
            typ(&mut app, "/");
            assert_ne!(list(&mut app), [""; 0], "ctrl+{key}");
        }

        // A panel opened over a draft that arrives under it.
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "/help");
        press(&mut app, KeyCode::Enter);
        app.set_composer("@src".into());
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app), "@src|");
        assert_eq!(list(&mut app), [""; 0]);
    }

    /// A draft that arrives whole ends in a mention nobody is typing.
    #[tokio::test]
    async fn a_draft_from_the_editor_or_the_search_opens_nothing() {
        let (mut app, _ws) = ready(FILES);
        app.set_composer("read @src".into());
        app.on_tick();
        assert_eq!(list(&mut app), [""; 0]);
        app.composer.reset();

        app.history.remember("read @src");
        app.on_term_event(ctrl('r'));
        typ(&mut app, "read");
        press(&mut app, KeyCode::Enter);
        app.on_tick();
        assert_eq!(draft(&app), "read @src|");
        assert_eq!(list(&mut app), [""; 0]);
    }

    /// A paste is typing.
    #[tokio::test]
    async fn a_pasted_mention_opens_the_list() {
        let (mut app, _ws) = ready(FILES);
        app.on_term_event(CtEvent::Paste("read @ma".into()));
        assert_eq!(list(&mut app), ["  ><> src/main.rs"]);
    }

    /// A recalled prompt that ends in a mention does not trap the walk, nor
    /// the two presses that clear it.
    #[tokio::test]
    async fn a_history_walk_passes_through_a_mention() {
        let (mut app, _ws) = ready(FILES);
        for prompt in ["first", "read @src"] {
            app.history.remember(prompt);
        }
        press(&mut app, KeyCode::Up);
        assert_eq!(draft(&app), "read @src|");
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Up);
        assert_eq!(draft(&app), "first|");
        press(&mut app, KeyCode::Down);
        assert_eq!(draft(&app), "read @src|");

        // Moving inside it ends the walk, and still opens nothing.
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Right);
        app.on_tick();
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Esc);
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app), "|");
    }

    #[tokio::test]
    async fn recent_paths_come_first_and_sixteen_are_kept() {
        let files: Vec<String> = (0..20).map(|i| format!("deep/f{i:02}.rs")).collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let (mut app, ws) = ready(&files);
        for i in 0..=MAX_RECENT {
            typ(&mut app, &format!("@f{i:02}"));
            press(&mut app, KeyCode::Tab);
            typ(&mut app, " ");
        }
        typ(&mut app, "@");
        assert_eq!(
            list(&mut app)[..2],
            ["  ><> deep/f16.rs", "      deep/f15.rs"]
        );
        // The first one completed is out, so the shallowest entry follows.
        for _ in 0..MAX_RECENT {
            press(&mut app, KeyCode::Down);
        }
        let rows = list(&mut app);
        assert_eq!(rows[6..], ["      deep/f01.rs", "  ><> deep/"]);

        // A deleted file leaves with the next index.
        std::fs::remove_file(ws.path().join("deep/f16.rs")).unwrap();
        age(&mut app);
        typ(&mut app, "f");
        assert_eq!(list(&mut app)[0], "  ><> deep/f16.rs");
        wait(&mut app, |rows| rows[0] == "  ><> deep/f15.rs");
    }

    /// Make the index of the whole workspace old enough to be replaced.
    fn age(app: &mut App) {
        let indexes = app.mentions.indexes.as_mut().unwrap();
        let Walk::Done(walked) = &mut indexes.whole else {
            panic!("still walking");
        };
        walked.at = walked.at.checked_sub(MAX_AGE).unwrap();
    }

    #[tokio::test]
    async fn an_old_index_serves_until_the_next_one_is_in() {
        let (mut app, ws) = ready(&["a1.rs", "a2.rs"]);
        create(&ws, "a0.rs");
        typ(&mut app, "@a");
        press(&mut app, KeyCode::Down);
        let old = ["      a1.rs", "  ><> a2.rs"];
        assert_eq!(list(&mut app), old, "young enough");

        age(&mut app);
        typ(&mut app, ":");
        let rows = wait(&mut app, |rows| {
            assert!(rows == old || rows.len() == 3, "{rows:?}");
            rows.len() == 3
        });
        // The selection stays on its path.
        assert_eq!(rows, ["      a0.rs", "      a1.rs", "  ><> a2.rs"]);
    }

    /// A file made since the last walk is listed when the walk that replaces
    /// an old index lands, without another key.
    #[tokio::test]
    async fn an_old_index_without_a_match_waits_for_the_next_one() {
        let (mut app, ws) = ready(&["a1.rs"]);
        create(&ws, "new.rs");
        typ(&mut app, "@new");
        assert_eq!(list(&mut app), [""; 0], "young enough");

        age(&mut app);
        press(&mut app, KeyCode::Backspace);
        let rows = wait(&mut app, |rows| !rows.is_empty());
        assert_eq!(rows, ["  ><> new.rs"]);
    }

    /// The read policy the tests list `open/` under, and nothing else.
    fn only_open(_: PermissionMode, cwd: &Path, _: bool) -> Policy {
        Policy::new(ReadMode::Workspace, WriteMode::Denied, [cwd.join("open")])
    }

    #[tokio::test]
    async fn a_path_the_policy_denies_is_never_shown_nor_written() {
        // The denied paths rank before the others, and after them.
        let files: Vec<String> = [("no", 5), ("open", 12), ("denied", 12)]
            .into_iter()
            .flat_map(|(dir, count)| (0..count).map(move |i| format!("{dir}/f{i:02}.rs")))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let (mut app, _ws) = app_with(&files);
        app.mentions.policy = only_open;
        index(&mut app);

        let row = |selected: bool, i: usize| {
            let marker = if selected { "  ><> " } else { "      " };
            format!("{marker}open/f{i:02}.rs")
        };
        typ(&mut app, "@f");
        let first: Vec<_> = (0..8).map(|i| row(i == 0, i)).collect();
        assert_eq!(list(&mut app), first, "a full view");
        press(&mut app, KeyCode::Up);
        let last: Vec<_> = (4..12).map(|i| row(i == 11, i)).collect();
        assert_eq!(list(&mut app), last);
        press(&mut app, KeyCode::Down);
        assert_eq!(list(&mut app), first);
        for i in 1..12 {
            press(&mut app, KeyCode::Down);
            let rows = list(&mut app);
            assert!(rows.contains(&row(true, i)), "{rows:?}");
            assert!(rows.iter().all(|row| row.contains("open/")), "{rows:?}");
        }
        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "@open/f11.rs|");

        // With nothing but denied matches the keys stay the draft's.
        app.composer.reset();
        typ(&mut app, "@no/f0");
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "@no/f0|");
    }

    /// A row that one mode may read goes when the next mode may not.
    #[tokio::test]
    async fn a_mode_change_asks_the_new_policy() {
        let (mut app, _ws) = app_with(&["open/a.rs", "no/a.rs"]);
        app.mentions.policy = |mode, cwd, network| match mode {
            PermissionMode::ReadOnly => only_open(mode, cwd, network),
            _ => Policy::full_access(),
        };
        index(&mut app);
        typ(&mut app, "@.rs");
        assert_eq!(list(&mut app), ["  ><> no/a.rs", "      open/a.rs"]);
        press(&mut app, KeyCode::BackTab);
        let rows = wait(&mut app, |rows| {
            assert!(!rows.iter().any(|row| row.contains("no/")), "{rows:?}");
            !rows.is_empty()
        });
        assert_eq!(rows, ["  ><> open/a.rs"]);
    }

    /// An app whose walks stop after `entries` paths.
    fn bounded(entries: usize, files: &[&str]) -> (App, tempfile::TempDir) {
        let (mut app, ws) = app_with(files);
        app.mentions.bounds.entries = entries;
        index(&mut app);
        (app, ws)
    }

    fn hint() -> String {
        format!("      {}", PARTIAL_NOTES[0])
    }

    #[tokio::test]
    async fn a_cut_index_says_so_and_a_directory_gets_its_own_walk() {
        let (mut app, _ws) = bounded(3, &["core/src/policy.rs", "a.rs", "b.rs", "c.rs"]);
        typ(&mut app, "@b");
        assert_eq!(list(&mut app), ["  ><> b.rs".to_string(), hint()]);
        for width in 29..100 {
            let note = list_at(&mut app, width, 40).remove(1);
            let whole = PARTIAL_NOTES.iter().any(|n| note == format!("      {n}"));
            assert!(whole, "{width}: {note:?}");
        }
        assert_eq!(
            list_at(&mut app, 40, 40)[1],
            "      type a directory prefix"
        );
        app.composer.reset();
        typ(&mut app, "@policy");
        assert_eq!(list(&mut app), [hint()]);
        app.composer.reset();
        typ(&mut app, "@core/src/po");
        // That walk was not cut, so the row is gone.
        let found = ["  ><> core/src/policy.rs"];
        wait(&mut app, |rows| rows == found);
        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "@core/src/policy.rs|");

        // The whole index still misses it; the list remembers it.
        typ(&mut app, " @");
        assert_eq!(list(&mut app)[0], "  ><> core/src/policy.rs");
    }

    /// Alone, the row takes Esc and leaves the other keys be.
    #[tokio::test]
    async fn the_row_about_missing_files_takes_only_esc() {
        let (mut app, _ws) = bounded(1, &["a.rs", "b.rs"]);
        app.history.remember("@zz earlier");
        typ(&mut app, "@zz");
        assert_eq!(list(&mut app), [hint()]);
        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "@zz|");
        press(&mut app, KeyCode::Up);
        assert_eq!(draft(&app), "@zz earlier|");
        press(&mut app, KeyCode::Down);
        assert_eq!(draft(&app), "@zz|");

        press(&mut app, KeyCode::Backspace);
        assert_eq!(list(&mut app), [hint()]);
        press(&mut app, KeyCode::Esc);
        assert_eq!(list(&mut app), [""; 0]);
        press(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app), "@z|", "one press after the list's own");
    }

    /// The slash palette is as it was, and never shares the screen.
    #[tokio::test]
    async fn the_slash_palette_keeps_its_place() {
        let (mut app, _ws) = ready(FILES);
        typ(&mut app, "/hel");
        assert!(list(&mut app)[0].starts_with("  ><> /help"));
        press(&mut app, KeyCode::Tab);
        assert_eq!(draft(&app), "/help|");
        typ(&mut app, " @main");
        assert_eq!(list(&mut app), ["  ><> src/main.rs"]);
    }
}
