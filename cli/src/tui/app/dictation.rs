//! Voice input (`/voice`, Ctrl+T): speak, and the transcript goes in at the
//! cursor for the user to edit and send.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::super::voice::{spaced, Dictation, Phase, Progress};
use super::super::{theme, ui};
use super::App;

/// Two Ctrl+T presses closer together than this are one held key.
// The terminal sends a held key as press after press: the first repeat after
// the keyboard's repeat delay, which is about half a second by default, and
// the next ones much faster. The gap is longer than that delay.
const HELD_KEY_GAP: Duration = Duration::from_millis(750);

/// How long after a dictation ended by itself an Esc or Ctrl+C is still taken
/// as meant for it.
const LATE_CANCEL: Duration = Duration::from_millis(500);

const OPENING: [char; 6] = ['(', '[', '{', '“', '‘', '«'];
const CLOSING: [char; 13] = [
    '.', ',', ';', ':', '!', '?', '…', ')', ']', '}', '”', '’', '»',
];
const STRAIGHT_QUOTES: [char; 3] = ['"', '\'', '`'];

/// Paint the dictation's row: what it is doing and for how long, then the
/// keys at the right end while there is room for them.
pub(super) fn render_into(dictation: &Dictation, buf: &mut Buffer, area: Rect) {
    let dim = Style::default().fg(theme::dim());
    let (glyph, color, label, keys) = match dictation.phase() {
        // The microphone may open at any moment, so the mark is already on.
        Phase::Recording if !dictation.has_begun() => (
            theme::glyph::MIC_ON,
            theme::brand(),
            "Starting the recorder",
            "ctrl+t finish · esc cancel",
        ),
        Phase::Recording => (
            theme::glyph::MIC_ON,
            theme::brand(),
            "Recording",
            "ctrl+t finish · esc cancel",
        ),
        Phase::Stopping { .. } => (
            theme::glyph::MIC_ON,
            theme::brand(),
            "Finishing the recording",
            "esc cancel",
        ),
        Phase::Transcribing => (
            theme::glyph::MIC_OFF,
            theme::muted(),
            "Transcribing",
            "esc cancel",
        ),
    };
    let secs = dictation.elapsed().as_secs();
    let left = Line::from(vec![
        Span::raw(ui::MARGIN),
        Span::styled(format!("{glyph} "), Style::default().fg(color)),
        Span::styled(label, Style::default().fg(theme::ink())),
        Span::styled(format!("  {}:{:02}", secs / 60, secs % 60), dim),
    ]);
    let used = left.width() as u16;
    Paragraph::new(left).render(area, buf);
    let width = ui::cols(keys) as u16;
    if used + 2 + width < area.width {
        let at = Rect {
            x: area.right() - width - 1,
            width,
            ..area
        };
        Paragraph::new(Span::styled(keys, dim)).render(at, buf);
    }
}

/// Whether `key` cancels a dictation: Esc or Ctrl+C.
fn is_cancel(key: &KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') && ctrl)
}

/// `transcript` with the spaces that set it off from the draft `before` and
/// `after` the cursor.
fn set_off(transcript: &str, before: &str, after: &str) -> String {
    let space = |left, right| if needs_space(left, right) { " " } else { "" };
    format!(
        "{}{transcript}{}",
        space(before, transcript),
        space(transcript, after)
    )
}

/// Whether `left` and `right` need a space between them to read as two words.
fn needs_space(left: &str, right: &str) -> bool {
    let (Some(before), Some(after)) = (left.chars().next_back(), right.chars().next()) else {
        return false;
    };
    let apart = before.is_whitespace() || after.is_whitespace();
    !apart && spaced(before, after) && !ends_open(left) && !starts_closed(right)
}

/// Whether `text` ends in an opening bracket or quote.
fn ends_open(text: &str) -> bool {
    // A straight quote looks the same on both sides, so what stands before it
    // tells: it closes the word that it follows.
    match text.strip_suffix(STRAIGHT_QUOTES) {
        Some(rest) => !rest.ends_with(|c: char| c.is_alphanumeric() || CLOSING.contains(&c)),
        None => text.ends_with(OPENING),
    }
}

/// Whether `text` starts with closing punctuation, a closing quote included.
fn starts_closed(text: &str) -> bool {
    match text.strip_prefix(STRAIGHT_QUOTES) {
        Some(rest) => rest
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || CLOSING.contains(&c)),
        None => text.starts_with(CLOSING),
    }
}

impl App {
    /// Name the user-level config that can turn voice input on. Must never be
    /// a workspace's. A path that is not absolute leaves voice input off.
    pub fn set_voice_config(&mut self, path: Option<PathBuf>) {
        // A cloned repository must not get to run a command, and a relative
        // path can lead into it.
        self.voice_config = path.filter(|path| path.is_absolute());
    }

    /// Start a dictation or finish the one in progress. Does nothing for the
    /// repeats of a held key.
    pub(super) fn on_ctrl_t(&mut self) {
        let last = self.held_key_from.replace(Instant::now());
        if last.is_some_and(|at| at.elapsed() < HELD_KEY_GAP) {
            return;
        }
        match &mut self.dictation {
            Some(dictation) => dictation.finish(),
            None => self.start_dictation(),
        }
    }

    /// Turn the microphone on, or say why it stays off.
    pub(super) fn start_dictation(&mut self) {
        match Dictation::start(self.voice_config.as_deref()) {
            Ok(dictation) => {
                self.dictation = Some(dictation);
                self.held_key_from = Some(Instant::now());
            }
            Err(notice) => self.note(notice),
        }
    }

    /// Keys during a dictation: Ctrl+T finishes it, Esc and Ctrl+C drop it.
    /// Everything else is swallowed, and none of them touches a running turn.
    pub(super) fn on_dictation_key(&mut self, key: &KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            _ if is_cancel(key) => self.dictation = None,
            KeyCode::Char('t') if ctrl && !alt => self.on_ctrl_t(),
            // Enter too: if it finished, one press too many would send the
            // transcript before the user has read it.
            _ => {}
        }
    }

    /// Whether `key` was meant to cancel a dictation that has just ended by
    /// itself.
    pub(super) fn is_late_cancel(&self, key: &KeyEvent) -> bool {
        let ended = self.dictation_ended;
        is_cancel(key) && ended.is_some_and(|at| at.elapsed() < LATE_CANCEL)
    }

    /// Wait for the dictation to move on and fold the result: a transcript
    /// goes in at the cursor, a failure is noted. Cancel safe, and pending
    /// for as long as there is no dictation.
    pub async fn drive_dictation(&mut self) {
        let Some(dictation) = &mut self.dictation else {
            return std::future::pending().await;
        };
        let Progress::Ended(result) = dictation.next().await else {
            return;
        };
        self.dictation = None;
        self.dictation_ended = Some(Instant::now());
        match result {
            Ok(transcript) => {
                let (before, after) = self.composer.text.split_at(self.composer.cursor);
                let transcript = set_off(&transcript, before, after);
                self.composer.insert_step(&transcript);
                self.palette_selected = 0;
            }
            Err(notice) => self.note(notice),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;

    use crossterm::event::Event as CtEvent;

    use super::super::composer::PASTE_BLOCK_CHARS;
    use super::super::op::{Operation, TurnState};
    use super::super::test_support::*;
    use super::super::Block;
    use super::*;

    const REPEAT: &str = "cat \"$SAKANA_VOICE_FILE\"";

    /// A gap that still reads as a held key, with a quarter of a second to
    /// spare for a slow test run.
    const KEY_REPEAT: Duration = HELD_KEY_GAP.saturating_sub(Duration::from_millis(250));

    struct Session {
        app: App,
        workspace: tempfile::TempDir,
        home: tempfile::TempDir,
    }

    impl Session {
        fn new(config: &str) -> Self {
            let workspace = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            std::fs::write(home.path().join("config.toml"), config).unwrap();
            let mut app = mk_in(workspace.path().to_path_buf());
            app.set_voice_config(Some(home.path().join("config.toml")));
            Self {
                app,
                workspace,
                home,
            }
        }

        fn with(record: &str, transcribe: &str) -> Self {
            Self::new(&config(record, transcribe))
        }

        fn hearing(speech: &str) -> Self {
            let session = Self::new("");
            let dir = session.workspace.path();
            // Nothing runs in the foreground once the trap is set. bash 3.2,
            // the `sh` of macOS, now and then misses an interrupt that arrives
            // while a script loops over foreground commands.
            let record = format!(
                "trap 'exit 0' INT; printf %s \"{speech}\" >\"$SAKANA_VOICE_FILE\"; \
                 printf %s \"$SAKANA_VOICE_FILE\" >'{dir}/heard'; : >'{dir}/up'; \
                 while :; do sleep 0.02 & wait $!; done",
                dir = dir.display()
            );
            let config = config(&record, REPEAT);
            std::fs::write(session.home.path().join("config.toml"), config).unwrap();
            session
        }

        async fn heard(&self) -> PathBuf {
            let dir = self.workspace.path();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !dir.join("up").exists() {
                assert!(Instant::now() < deadline, "nothing recorded");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            std::fs::read_to_string(dir.join("heard")).unwrap().into()
        }

        fn press(&mut self, key: CtEvent) {
            self.app.on_term_event(key);
        }

        fn press_ctrl_t_after(&mut self, gap: Duration) {
            self.app.held_key_from = earlier(self.app.held_key_from, gap);
            self.press(ctrl('t'));
        }

        async fn drive_while(&mut self, mut running: impl FnMut(&mut App) -> bool) {
            let app = &mut self.app;
            tokio::time::timeout(Duration::from_secs(30), async {
                while running(app) {
                    app.drive_dictation().await;
                }
            })
            .await
            .expect("the dictation moves on");
        }

        async fn drive_past(&mut self, label: &str) {
            self.drive_while(|app| status_row(app, 80).contains(label))
                .await;
        }

        async fn drive_until(&mut self, label: &str) {
            self.drive_while(|app| !status_row(app, 80).contains(label))
                .await;
        }

        async fn drive_to_end(&mut self) {
            self.drive_while(is_on).await;
        }

        fn notes(&self) -> Vec<&str> {
            self.app
                .transcript
                .blocks()
                .iter()
                .filter_map(|block| match block {
                    Block::Raw(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect()
        }
    }

    fn earlier(at: Option<Instant>, by: Duration) -> Option<Instant> {
        at.and_then(|at| at.checked_sub(by))
    }

    fn config(record: &str, transcribe: &str) -> String {
        format!("[runtime.voice]\nrecord = '''{record}'''\ntranscribe = '''{transcribe}'''\n")
    }

    fn tail_rows(app: &mut App, width: u16) -> Vec<String> {
        let height = app.tail_height(width, 40);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, height));
        app.render_tail_into(&mut buf);
        let row = |y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>();
        (0..height).map(|y| row(y).trim_end().to_string()).collect()
    }

    fn status_row(app: &mut App, width: u16) -> String {
        tail_rows(app, width).pop().unwrap()
    }

    fn is_on(app: &mut App) -> bool {
        let row = status_row(app, 80);
        row.contains(theme::glyph::MIC_ON) || row.contains(theme::glyph::MIC_OFF)
    }

    fn draft(app: &App) -> (&str, usize) {
        (&app.composer.text, app.composer.cursor)
    }

    fn type_draft(app: &mut App) {
        typ(app, "fix please");
        app.on_term_event(kmod(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(draft(app), ("fix please", 4));
    }

    /// Send an interrupt and return its submission number. Two calls in a row
    /// are one apart; anything the app sent between them adds to that.
    fn next_submission_number(app: &App) -> u64 {
        let id = app.submitter.interrupt();
        id.trim_start_matches("sub-").parse().unwrap()
    }

    #[tokio::test]
    async fn it_is_off_until_the_user_config_sets_it_up() {
        for by_command in [false, true] {
            let mut s = Session::new("[runtime.client]\nweb_search = true\n");
            let ran = s.workspace.path().join("ran");
            let project = s.workspace.path().join(".sakana");
            std::fs::create_dir_all(&project).unwrap();
            let touch = format!("touch '{}'", ran.display());
            std::fs::write(project.join("config.toml"), config(&touch, &touch)).unwrap();

            if by_command {
                typ(&mut s.app, "/voice");
                s.press(k(KeyCode::Enter));
            } else {
                s.press(ctrl('t'));
            }
            let notes = s.notes();
            assert_eq!(notes.len(), 1);
            assert!(notes[0].contains("Voice input is off"), "{notes:?}");
            assert!(notes[0].contains("[runtime.voice]"), "{notes:?}");
            let path = s.home.path().join("config.toml");
            assert!(notes[0].contains(path.to_str().unwrap()), "{notes:?}");
            assert!(!ran.exists());

            typ(&mut s.app, "still typing");
            assert_eq!(s.app.composer.text, "still typing");
        }
    }

    #[tokio::test]
    async fn a_relative_config_path_leaves_it_off() {
        let mut s = Session::new("");
        let ran = s.workspace.path().join("ran");
        let project = s.workspace.path().join("config.toml");
        let touch = format!("touch '{}'", ran.display());
        std::fs::write(&project, config(&touch, &touch)).unwrap();
        let up = std::env::current_dir().unwrap().components().count() - 1;
        let relative = Path::new(&"../".repeat(up)).join(project.strip_prefix("/").unwrap());
        assert!(relative.exists());

        s.app.set_voice_config(Some(relative));
        s.press(ctrl('t'));
        assert!(!is_on(&mut s.app));
        let notes = s.notes();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("Voice input is off"), "{notes:?}");
        assert!(notes[0].contains("$SAKANA_HOME"), "{notes:?}");
        assert!(notes[0].contains("absolute"), "{notes:?}");
        assert!(!ran.exists());
    }

    #[tokio::test]
    async fn a_broken_config_is_one_line_that_names_the_file() {
        for (config, says) in [
            ("[runtime.voice]\nrecord = 'rec'\n", "transcribe"),
            ("[runtime.voice\n", "parse error"),
        ] {
            let mut s = Session::new(config);
            s.press(ctrl('t'));
            let notes = s.notes();
            assert_eq!(notes.len(), 1);
            assert!(!notes[0].contains('\n'), "{notes:?}");
            assert!(notes[0].contains("config.toml"), "{notes:?}");
            assert!(notes[0].contains(says), "{notes:?}");
        }
    }

    #[tokio::test]
    async fn the_transcript_goes_in_at_the_cursor_and_is_not_sent() {
        let mut s = Session::hearing("認証の login bug を ");
        s.app.op = Operation::Turn(TurnState::new("t".into()));
        type_draft(&mut s.app);
        let sent = next_submission_number(&s.app);

        s.press(ctrl('t'));
        s.heard().await;
        let shown = status_row(&mut s.app, 80);
        assert!(shown.starts_with("  ● Recording  0:0"), "{shown}");
        assert!(shown.ends_with("  ctrl+t finish · esc cancel"), "{shown}");

        s.press_ctrl_t_after(HELD_KEY_GAP);
        let shown = status_row(&mut s.app, 80);
        assert!(shown.contains("Finishing the recording"), "{shown}");
        s.press_ctrl_t_after(HELD_KEY_GAP);
        s.drive_past("Finishing").await;
        let shown = status_row(&mut s.app, 80);
        assert!(shown.starts_with("  ○ Transcribing  0:0"), "{shown}");
        assert_eq!(draft(&s.app), ("fix please", 4), "untouched until the end");
        s.drive_past("Transcribing").await;

        let heard = "認証の login bug を";
        let text = format!("fix {heard}please");
        assert_eq!(draft(&s.app), (&text[..], 4 + heard.len()));
        assert_eq!(next_submission_number(&s.app), sent + 1, "nothing was sent");
        assert_eq!(s.notes(), [""; 0]);

        s.app.on_term_event(ctrl('z'));
        assert_eq!(draft(&s.app), ("fix please", 4));
    }

    #[tokio::test]
    async fn the_command_starts_it_too() {
        let mut s = Session::hearing("hello");
        s.app.op = Operation::Turn(TurnState::new("t".into()));
        typ(&mut s.app, "/voice");
        s.press(k(KeyCode::Enter));
        s.heard().await;
        s.press_ctrl_t_after(HELD_KEY_GAP);
        s.drive_past("Finishing").await;
        s.drive_past("Transcribing").await;
        assert_eq!(s.app.composer.text, "hello");
    }

    #[tokio::test]
    async fn a_held_ctrl_t_never_finishes_the_recording_it_started() {
        for by_command in [false, true] {
            let mut s = Session::hearing("hello");
            if by_command {
                typ(&mut s.app, "/voice");
                s.press(k(KeyCode::Enter));
            } else {
                s.press(ctrl('t'));
            }
            for _ in 0..10 {
                s.press_ctrl_t_after(KEY_REPEAT);
                let shown = status_row(&mut s.app, 80);
                assert!(shown.ends_with("  ctrl+t finish · esc cancel"), "{shown}");
            }
            s.press_ctrl_t_after(HELD_KEY_GAP);
            let shown = status_row(&mut s.app, 80);
            assert!(shown.contains("Finishing the recording"), "{shown}");
        }
    }

    #[tokio::test]
    async fn a_held_ctrl_t_that_starts_nothing_says_so_once() {
        let mut s = Session::new("");
        s.press(ctrl('t'));
        for _ in 0..10 {
            s.press_ctrl_t_after(KEY_REPEAT);
        }
        assert_eq!(s.notes().len(), 1);
        s.press_ctrl_t_after(HELD_KEY_GAP);
        assert_eq!(s.notes().len(), 2);
    }

    #[tokio::test]
    async fn a_space_joins_the_transcript_to_the_draft() {
        for (before, transcript, after) in [
            ("|", "Fix it.", "Fix it.|"),
            (
                "Fix the login bug.|",
                "Then run the tests.",
                "Fix the login bug. Then run the tests.|",
            ),
            ("|Run the tests.", "Fix it.", "Fix it. |Run the tests."),
            ("fix|please", "the bug", "fix the bug |please"),
            ("fix |please", "it", "fix it |please"),
            ("one\n|\ntwo", "and", "one\nand|\ntwo"),
            ("Is it|?", "broken", "Is it broken|?"),
            ("Fix it (|).", "see above", "Fix it (see above|)."),
            ("see [|", "above", "see [above|"),
            ("say \"|\" twice", "hello", "say \"hello|\" twice"),
            ("the \"old\"|", "one", "the \"old\" one|"),
            ("use|\"new\"", "the", "use the |\"new\""),
            ("say “|”", "hello", "say “hello|”"),
            (
                "認証を直して。|",
                "テストも実行して。",
                "認証を直して。テストも実行して。|",
            ),
            ("認証の|を直して", "処理", "認証の処理|を直して"),
            ("認証の|を直して", "login bug", "認証のlogin bug|を直して"),
            ("Policy|を直して", "module", "Policy module|を直して"),
            ("Fix it.|", "次に進んで。", "Fix it.次に進んで。|"),
            ("고쳐 줘|", "지금", "고쳐 줘 지금|"),
        ] {
            let transcribe = format!("printf %s '{transcript}'");
            let mut s = Session::with("echo hi >\"$SAKANA_VOICE_FILE\"", &transcribe);
            let cursor = before.find('|').unwrap();
            s.app.composer.set(before.replace('|', ""));
            s.app.composer.cursor = cursor;
            s.press(ctrl('t'));
            s.drive_to_end().await;
            let mut shown = s.app.composer.text.clone();
            shown.insert(s.app.composer.cursor, '|');
            assert_eq!(shown, after, "{transcript:?} into {before:?}");

            s.press(ctrl('z'));
            assert_eq!(draft(&s.app), (&before.replace('|', "")[..], cursor));
        }
    }

    #[tokio::test]
    async fn a_long_transcript_stays_editable_text() {
        let speech = "word ".repeat(PASTE_BLOCK_CHARS / 5 + 1);
        let mut s = Session::with(
            &format!("printf %s '{speech}' >\"$SAKANA_VOICE_FILE\""),
            REPEAT,
        );
        s.press(ctrl('t'));
        s.drive_to_end().await;
        assert_eq!(s.app.composer.text, speech.trim());
    }

    #[tokio::test]
    async fn cancelling_leaves_the_draft_and_a_running_turn_alone() {
        for cancel in [k(KeyCode::Esc), ctrl('c')] {
            let mut s = Session::hearing("never mind");
            type_draft(&mut s.app);
            s.app.op = Operation::Turn(TurnState::new("t".into()));
            let sent = next_submission_number(&s.app);
            s.press(ctrl('t'));
            let recording = s.heard().await;
            assert!(recording.exists());

            s.press(cancel.clone());
            assert!(!status_row(&mut s.app, 80).contains(theme::glyph::MIC_ON));
            assert!(!recording.exists(), "the recording is deleted");
            assert_eq!(draft(&s.app), ("fix please", 4));
            assert_eq!(s.notes(), [""; 0]);
            assert!(!s.app.should_quit && !s.app.clear_armed && !s.app.exit_armed);
            assert_eq!(next_submission_number(&s.app), sent + 1, "nothing was sent");

            s.press(cancel);
            assert_eq!(
                next_submission_number(&s.app),
                sent + 3,
                "now it interrupts"
            );
        }
    }

    #[tokio::test]
    async fn a_cancel_just_after_the_end_does_nothing() {
        for cancel in [k(KeyCode::Esc), ctrl('c')] {
            for (transcribe, text) in [("echo it", "fix it please"), ("exit 1", "fix please")] {
                for in_a_turn in [false, true] {
                    let mut s = Session::with("echo hi >\"$SAKANA_VOICE_FILE\"", transcribe);
                    type_draft(&mut s.app);
                    if in_a_turn {
                        s.app.op = Operation::Turn(TurnState::new("t".into()));
                    }
                    let sent = next_submission_number(&s.app);
                    s.press(ctrl('t'));
                    s.drive_to_end().await;

                    // Twice, because one Esc only offers to clear the draft.
                    s.press(cancel.clone());
                    s.press(cancel.clone());
                    assert_eq!(s.app.composer.text, text);
                    assert_eq!(next_submission_number(&s.app), sent + 1, "nothing was sent");

                    s.app.dictation_ended = earlier(s.app.dictation_ended, LATE_CANCEL);
                    s.press(cancel.clone());
                    s.press(cancel.clone());
                    if in_a_turn {
                        assert_eq!(s.app.composer.text, text);
                        assert_eq!(next_submission_number(&s.app), sent + 4, "it interrupts");
                    } else {
                        assert_eq!(s.app.composer.text, "", "it clears the draft");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_slow_transcription_can_be_cancelled() {
        let mut s = Session::with("echo hi >\"$SAKANA_VOICE_FILE\"", "sleep 600");
        type_draft(&mut s.app);
        s.press(ctrl('t'));
        s.drive_until("Transcribing").await;
        assert!(status_row(&mut s.app, 80).ends_with("  esc cancel"));
        s.press(k(KeyCode::Esc));
        assert!(!status_row(&mut s.app, 80).contains("Transcribing"));
        assert_eq!(draft(&s.app), ("fix please", 4));
    }

    #[tokio::test]
    async fn other_keys_are_swallowed() {
        let mut s = Session::hearing("hello");
        type_draft(&mut s.app);
        let mode = s.app.mode();
        let sent = next_submission_number(&s.app);
        s.press(ctrl('t'));
        s.heard().await;
        for key in [
            k(KeyCode::Enter),
            k(KeyCode::Char('x')),
            k(KeyCode::Backspace),
            k(KeyCode::Up),
            k(KeyCode::Left),
            k(KeyCode::Tab),
            k(KeyCode::BackTab),
            ctrl('d'),
            ctrl('g'),
            ctrl('o'),
            ctrl('r'),
            ctrl('u'),
            ctrl('z'),
            CtEvent::Paste("pasted".into()),
        ] {
            s.press(key.clone());
            assert!(
                status_row(&mut s.app, 80).contains("● Recording"),
                "{key:?}"
            );
            assert_eq!(draft(&s.app), ("fix please", 4), "{key:?}");
        }
        assert!(!s.app.tool_view_open() && !s.app.should_quit && !s.app.is_busy());
        assert_eq!(s.app.take_request(), None);
        assert_eq!(s.app.mode(), mode);
        assert_eq!(next_submission_number(&s.app), sent + 1, "nothing was sent");
    }

    #[tokio::test]
    async fn the_slash_palette_is_closed_while_it_has_the_keys() {
        let shows_palette = |rows: &[String]| rows.iter().any(|row| row.contains("/voice"));
        let mut s = Session::hearing("hello");
        typ(&mut s.app, "/vo");
        assert!(shows_palette(&tail_rows(&mut s.app, 80)));

        s.press(ctrl('t'));
        let rows = tail_rows(&mut s.app, 80);
        assert!(!shows_palette(&rows), "{rows:?}");
        assert_eq!(s.app.overlay_height(80, 40), 0);

        s.press(k(KeyCode::Esc));
        assert!(shows_palette(&tail_rows(&mut s.app, 80)));
    }

    #[tokio::test]
    async fn a_failure_is_one_note_and_leaves_the_draft() {
        let mut s = Session::with("echo 'no default input device' >&2; exit 1", REPEAT);
        type_draft(&mut s.app);
        s.press(ctrl('t'));
        s.drive_to_end().await;
        let notes = s.notes();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("no default input device"), "{notes:?}");
        assert_eq!(draft(&s.app), ("fix please", 4));
        typ(&mut s.app, "it ");
        assert_eq!(s.app.composer.text, "fix it please");
    }

    #[tokio::test]
    async fn the_row_says_recording_once_the_recorder_writes() {
        let gate = tempfile::tempdir().unwrap();
        let go = gate.path().join("go");
        let record = format!(
            "while [ ! -e '{}' ]; do sleep 0.02; done; printf hello >\"$SAKANA_VOICE_FILE\"; \
             while :; do sleep 0.02; done",
            go.display()
        );
        let mut s = Session::with(&record, REPEAT);
        s.press(ctrl('t'));
        let shown = status_row(&mut s.app, 80);
        assert!(
            shown.starts_with("  ● Starting the recorder  0:0"),
            "{shown}"
        );
        assert!(shown.ends_with("  ctrl+t finish · esc cancel"), "{shown}");

        std::fs::write(&go, "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !status_row(&mut s.app, 80).starts_with("  ● Recording  0:0") {
            assert!(Instant::now() < deadline, "the row never said Recording");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_narrow_row_keeps_the_indicator() {
        let mut s = Session::hearing("hello");
        s.press(ctrl('t'));
        s.heard().await;
        for width in 14..100 {
            let shown = status_row(&mut s.app, width);
            assert!(shown.starts_with("  ● Recording"), "{width}: {shown}");
            assert!(
                shown.ends_with("  ctrl+t finish · esc cancel") || !shown.contains("ctrl"),
                "{width}: {shown}"
            );
        }
    }

    #[tokio::test]
    async fn it_starts_on_ctrl_t_in_the_chat_only() {
        // Not set up, so an attempt to start leaves a notice at once, also
        // where another view covers the row.
        let mut s = Session::new("");
        // How Windows reports AltGr+T.
        s.press(kmod(
            KeyCode::Char('t'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(s.notes(), [""; 0]);
        for view in [ctrl('r'), ctrl('o')] {
            s.press(view.clone());
            s.press(ctrl('t'));
            assert_eq!(s.notes(), [""; 0], "{view:?}");
            s.press(k(KeyCode::Esc));
        }
        s.press(ctrl('t'));
        assert_eq!(s.notes().len(), 1);
    }
}
