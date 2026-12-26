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

/// How long a key stays claimed after a dictation has acted on it.
// Covers the delay before a held key starts to repeat. With a longer delay,
// the first repeat counts as a second press.
const FIRST_REPEAT: Duration = Duration::from_millis(750);

/// How long a claimed key stays claimed, at least, after it has arrived again.
// Covers the gap between two repeats of a held key. A repeat after a longer
// gap counts as a new press.
const NEXT_REPEAT: Duration = Duration::from_millis(250);

/// How long the keys stay claimed after a dictation has ended by itself.
const LATE_KEY: Duration = Duration::from_millis(500);

/// A key that a dictation can claim. A claimed key does nothing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum VoiceKey {
    /// Ctrl+T, which starts a dictation and finishes it.
    Toggle,
    /// Esc, which cancels it.
    Esc,
    /// Ctrl+C, which cancels it too.
    CtrlC,
    /// The Enter that sends the draft. With a modifier it is a line break.
    Send,
}

impl VoiceKey {
    fn from_key(key: &KeyEvent) -> Option<Self> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Char('t') if ctrl && !alt => Some(Self::Toggle),
            KeyCode::Char('c') if ctrl => Some(Self::CtrlC),
            KeyCode::Esc => Some(Self::Esc),
            KeyCode::Enter if !(ctrl || alt || shift) => Some(Self::Send),
            _ => None,
        }
    }
}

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

/// `transcript` with the spaces that keep it apart from the words of the draft
/// `before` and `after` the cursor.
fn set_off(transcript: &str, before: &str, after: &str) -> String {
    let space = |left, right| if needs_space(left, right) { " " } else { "" };
    format!(
        "{}{transcript}{}",
        space(before, transcript),
        space(transcript, after)
    )
}

/// Whether `left` ends a word and `right` starts one, in a language that puts
/// a space between the two.
fn needs_space(left: &str, right: &str) -> bool {
    let (Some(before), Some(after)) = (left.chars().next_back(), right.chars().next()) else {
        return false;
    };
    // Not after other punctuation: in a prompt it is often inside a path, a
    // flag, or code, where a space would break it.
    let ends_word = before.is_alphanumeric() || matches!(before, '.' | ',' | ';' | ':' | '!' | '?');
    ends_word && after.is_alphanumeric() && spaced(before, after)
}

impl App {
    /// Name the user-level config that can turn voice input on. Must never be
    /// a workspace's. A path that is not absolute leaves voice input off.
    pub fn set_voice_config(&mut self, path: Option<PathBuf>) {
        // A cloned repository must not get to run a command, and a relative
        // path can lead into it.
        self.voice_config = path.filter(|path| path.is_absolute());
    }

    /// Start a dictation, or finish the recording in progress.
    pub(super) fn on_ctrl_t(&mut self) {
        match &mut self.dictation {
            None => self.start_dictation(),
            Some(dictation) if matches!(dictation.phase(), Phase::Recording) => {
                dictation.finish();
                self.claim([VoiceKey::Toggle], FIRST_REPEAT);
            }
            Some(_) => {}
        }
    }

    /// Turn the microphone on, or say why it stays off.
    pub(super) fn start_dictation(&mut self) {
        match Dictation::start(self.voice_config.as_deref()) {
            Ok(dictation) => self.dictation = Some(dictation),
            Err(notice) => self.note(notice),
        }
        self.claim([VoiceKey::Toggle], FIRST_REPEAT);
    }

    /// Keys during a dictation: Ctrl+T finishes it, Esc and Ctrl+C drop it.
    /// Everything else is swallowed, and none of them touches a running turn.
    pub(super) fn on_dictation_key(&mut self, key: &KeyEvent) {
        match VoiceKey::from_key(key) {
            Some(VoiceKey::Toggle) => self.on_ctrl_t(),
            Some(key @ (VoiceKey::Esc | VoiceKey::CtrlC)) => {
                self.dictation = None;
                self.claim([key], FIRST_REPEAT);
            }
            // Enter too: if it finished, one press too many would send the
            // transcript before the user has read it.
            Some(VoiceKey::Send) | None => {}
        }
    }

    /// Claim `keys` for `time`. A key that is claimed for longer stays so.
    fn claim(&mut self, keys: impl IntoIterator<Item = VoiceKey>, time: Duration) {
        let until = Instant::now() + time;
        for key in keys {
            // The later of the two: a dictation can end by itself before the
            // Ctrl+T that started or finished it repeats for the first time.
            let claimed = self.claims.entry(key).or_insert(until);
            *claimed = until.max(*claimed);
        }
    }

    /// Whether `key` is claimed and must do nothing. A key that is not claimed
    /// ends every claim.
    pub(super) fn swallow_claimed(&mut self, key: &KeyEvent) -> bool {
        let now = Instant::now();
        let claimed = VoiceKey::from_key(key).and_then(|key| self.claims.get_mut(&key));
        if let Some(until) = claimed.filter(|until| now < **until) {
            *until = (now + NEXT_REPEAT).max(*until);
            return true;
        }
        self.claims.clear();
        false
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
        let keys = [
            VoiceKey::Toggle,
            VoiceKey::Esc,
            VoiceKey::CtrlC,
            VoiceKey::Send,
        ];
        self.claim(keys, LATE_KEY);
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
    const RECORD: &str = "echo hi >\"$SAKANA_VOICE_FILE\"";

    struct Session {
        app: App,
        /// When the last key was handled or the dictation ended.
        last: Instant,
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
                last: Instant::now(),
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
            self.last = Instant::now();
        }

        /// Go on as if `millis` had passed since the last key or the end of the
        /// dictation. The time that the test took is part of them.
        fn wait(&mut self, millis: u64) {
            let rest = Duration::from_millis(millis).saturating_sub(self.last.elapsed());
            for until in self.app.claims.values_mut() {
                *until -= rest;
            }
        }

        fn press_after(&mut self, millis: u64, key: CtEvent) {
            self.wait(millis);
            self.press(key);
        }

        /// Hold `key` for two and a half seconds, on a keyboard that repeats
        /// it every 100 ms after half a second.
        fn hold(&mut self, key: CtEvent) {
            self.press(key.clone());
            self.press_after(500, key.clone());
            for _ in 0..20 {
                self.press_after(100, key.clone());
            }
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
            self.last = Instant::now();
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

    /// Check that `cancel`, `millis` after the last key or the end, stops the
    /// turn or clears the draft.
    fn assert_cancel_works(s: &mut Session, millis: u64, cancel: &CtEvent, in_a_turn: bool) {
        let sent = next_submission_number(&s.app);
        s.press_after(millis, cancel.clone());
        if in_a_turn {
            assert_eq!(next_submission_number(&s.app), sent + 2, "it interrupts");
            return;
        }
        if *cancel == k(KeyCode::Esc) {
            s.press(cancel.clone());
        }
        assert_eq!(s.app.composer.text, "", "it clears the draft");
    }

    /// A transcript and a failure, each with the draft that it leaves.
    const ENDS: [(&str, &str); 2] = [("echo it", "fix it please"), ("exit 1", "fix please")];

    async fn just_ended(transcribe: &str, in_a_turn: bool) -> Session {
        let mut s = Session::with(RECORD, transcribe);
        type_draft(&mut s.app);
        if in_a_turn {
            s.app.op = Operation::Turn(TurnState::new("t".into()));
        }
        s.press(ctrl('t'));
        s.wait(1000);
        s.drive_to_end().await;
        s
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

        s.press_after(1000, ctrl('t'));
        let shown = status_row(&mut s.app, 80);
        assert!(shown.contains("Finishing the recording"), "{shown}");
        s.press_after(1000, ctrl('t'));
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
        s.press_after(1000, ctrl('t'));
        s.drive_past("Finishing").await;
        s.drive_past("Transcribing").await;
        assert_eq!(s.app.composer.text, "hello");
    }

    #[tokio::test]
    async fn a_held_ctrl_t_counts_once() {
        let mut s = Session::hearing("hello");
        s.hold(ctrl('t'));
        let shown = status_row(&mut s.app, 80);
        assert!(shown.ends_with("  ctrl+t finish · esc cancel"), "{shown}");
        s.heard().await;

        s.press_after(500, ctrl('t'));
        let shown = status_row(&mut s.app, 80);
        assert!(shown.contains("Finishing the recording"), "{shown}");
        s.press_after(500, ctrl('t'));
        s.drive_to_end().await;
        for _ in 0..20 {
            s.press_after(100, ctrl('t'));
        }
        assert!(!is_on(&mut s.app));
        assert_eq!(s.app.composer.text, "hello");
        assert_eq!(s.notes(), [""; 0]);
    }

    #[tokio::test]
    async fn a_held_ctrl_t_that_starts_nothing_says_so_once() {
        let mut s = Session::new("");
        s.hold(ctrl('t'));
        assert_eq!(s.notes().len(), 1);
        s.press_after(500, ctrl('t'));
        assert_eq!(s.notes().len(), 2);
    }

    #[tokio::test]
    async fn a_held_ctrl_t_counts_once_when_the_dictation_ends_at_once() {
        let mut failing = Session::with("exit 1", REPEAT);
        failing.press(ctrl('t'));

        let mut finished = Session::hearing("hello");
        finished.press(ctrl('t'));
        finished.heard().await;
        finished.press_after(1000, ctrl('t'));

        for mut s in [failing, finished] {
            let pressed = s.last;
            s.drive_to_end().await;
            s.last = pressed;
            // From a keyboard that is slow to repeat.
            s.press_after(700, ctrl('t'));
            assert!(!is_on(&mut s.app));
        }
    }

    #[tokio::test]
    async fn taps_half_a_second_apart_finish_the_recording() {
        for by_command in [false, true] {
            let mut s = Session::hearing("hello");
            if by_command {
                typ(&mut s.app, "/voice");
                s.press(k(KeyCode::Enter));
            } else {
                s.press(ctrl('t'));
            }
            // It cannot be told from the first repeat of a held key.
            s.press_after(500, ctrl('t'));
            let shown = status_row(&mut s.app, 80);
            assert!(shown.ends_with("  ctrl+t finish · esc cancel"), "{shown}");
            s.press_after(500, ctrl('t'));
            let shown = status_row(&mut s.app, 80);
            assert!(shown.contains("Finishing the recording"), "{shown}");
        }
    }

    #[tokio::test]
    async fn two_taps_within_half_a_second_of_the_start_do_nothing() {
        let mut s = Session::hearing("hello");
        s.press(ctrl('t'));
        for millis in [100, 400] {
            s.press_after(millis, ctrl('t'));
            let shown = status_row(&mut s.app, 80);
            assert!(shown.ends_with("  ctrl+t finish · esc cancel"), "{shown}");
        }
    }

    #[tokio::test]
    async fn ctrl_t_soon_after_a_cancel_starts_again() {
        for cancel in [k(KeyCode::Esc), ctrl('c')] {
            let mut s = Session::hearing("hello");
            s.press(ctrl('t'));
            s.press_after(200, cancel);
            assert!(!is_on(&mut s.app));
            s.press_after(200, ctrl('t'));
            assert!(is_on(&mut s.app));
        }
    }

    #[tokio::test]
    async fn ctrl_t_during_the_transcription_does_nothing() {
        let mut s = Session::with(RECORD, "echo it");
        s.press(ctrl('t'));
        s.drive_until("Transcribing").await;
        s.press_after(1000, ctrl('t'));
        let shown = status_row(&mut s.app, 80);
        assert!(shown.contains("Transcribing"), "{shown}");
        s.drive_to_end().await;
        assert_eq!(s.app.composer.text, "it");
        s.press_after(600, ctrl('t'));
        assert!(is_on(&mut s.app), "only the end counts for the next one");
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
            ("say “|”", "hello", "say “hello|”"),
            ("cat src/|", "main.rs", "cat src/main.rs|"),
            ("--model=|", "gpt", "--model=gpt|"),
            ("read @|", "README", "read @README|"),
            ("well-|", "known", "well-known|"),
            ("fix Alice|", "'s login bug", "fix Alice's login bug|"),
            ("print(f\"|\")", "hello", "print(f\"hello|\")"),
            ("run `|`", "cargo test", "run `cargo test|`"),
            ("👍|", "ship it", "👍ship it|"),
            ("Files:|", "2 of them", "Files: 2 of them|"),
            ("Fix it,|", "then test", "Fix it, then test|"),
            ("Fix it;|", "then test", "Fix it; then test|"),
            ("Stop!|", "Fix it", "Stop! Fix it|"),
            ("Is it broken?|", "Fix it", "Is it broken? Fix it|"),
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
            let transcribe = format!("printf %s \"{transcript}\"");
            let mut s = Session::with(RECORD, &transcribe);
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
            for held in [false, true] {
                for in_a_turn in [false, true] {
                    let mut s = Session::hearing("never mind");
                    type_draft(&mut s.app);
                    if in_a_turn {
                        s.app.op = Operation::Turn(TurnState::new("t".into()));
                    }
                    let sent = next_submission_number(&s.app);
                    s.press(ctrl('t'));
                    let recording = s.heard().await;
                    assert!(recording.exists());

                    if held {
                        s.hold(cancel.clone());
                    } else {
                        s.press(cancel.clone());
                        s.press_after(150, cancel.clone());
                    }
                    assert!(!is_on(&mut s.app));
                    assert!(!recording.exists(), "the recording is deleted");
                    assert_eq!(draft(&s.app), ("fix please", 4));
                    assert_eq!(s.notes(), [""; 0]);
                    assert!(!s.app.should_quit && !s.app.clear_armed && !s.app.exit_armed);
                    assert_eq!(next_submission_number(&s.app), sent + 1, "nothing was sent");

                    assert_cancel_works(&mut s, 1000, &cancel, in_a_turn);
                }
            }
        }
    }

    #[tokio::test]
    async fn the_other_cancel_key_works_soon_after_a_cancel() {
        let (esc, ctrl_c) = (k(KeyCode::Esc), ctrl('c'));
        for (cancel, other) in [(&esc, &ctrl_c), (&ctrl_c, &esc)] {
            for in_a_turn in [false, true] {
                let mut s = Session::hearing("never mind");
                type_draft(&mut s.app);
                if in_a_turn {
                    s.app.op = Operation::Turn(TurnState::new("t".into()));
                }
                s.press(ctrl('t'));
                s.press(cancel.clone());
                assert!(!is_on(&mut s.app));
                assert_cancel_works(&mut s, 300, other, in_a_turn);
            }
        }
    }

    #[tokio::test]
    async fn a_key_that_comes_just_after_the_end_does_nothing() {
        for (transcribe, text) in ENDS {
            for in_a_turn in [false, true] {
                for key in [k(KeyCode::Esc), ctrl('c'), k(KeyCode::Enter), ctrl('t')] {
                    let mut s = just_ended(transcribe, in_a_turn).await;
                    let notices = s.notes().len();
                    let sent = next_submission_number(&s.app);

                    // Twice, because one Esc only offers to clear the draft.
                    s.press_after(400, key.clone());
                    s.press_after(50, key.clone());
                    assert!(!is_on(&mut s.app), "{key:?}");
                    assert_eq!(s.app.composer.text, text, "{key:?}");
                    assert_eq!(s.notes().len(), notices, "{key:?}");
                    assert_eq!(next_submission_number(&s.app), sent + 1, "{key:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_key_a_second_after_the_end_works_as_usual() {
        for (transcribe, _) in ENDS {
            for in_a_turn in [false, true] {
                for cancel in [k(KeyCode::Esc), ctrl('c')] {
                    let mut s = just_ended(transcribe, in_a_turn).await;
                    assert_cancel_works(&mut s, 1000, &cancel, in_a_turn);
                }

                let mut s = just_ended(transcribe, in_a_turn).await;
                s.press_after(1000, ctrl('t'));
                assert!(is_on(&mut s.app));

                let mut s = just_ended(transcribe, in_a_turn).await;
                let sent = next_submission_number(&s.app);
                s.press_after(1000, k(KeyCode::Enter));
                assert_eq!(s.app.composer.text, "");
                assert!(next_submission_number(&s.app) > sent + 1, "it sends");
            }
        }
    }

    #[tokio::test]
    async fn enter_works_soon_after_a_recorder_that_fails_at_once() {
        let mut s = Session::with("exit 1", REPEAT);
        typ(&mut s.app, "fix it");
        s.press(ctrl('t'));
        s.drive_to_end().await;
        s.press_after(600, k(KeyCode::Enter));
        assert_eq!(s.app.composer.text, "", "it sends");
    }

    #[tokio::test]
    async fn enter_works_at_once_after_an_edit() {
        let edits = [
            k(KeyCode::Char('!')),
            kmod(KeyCode::Enter, KeyModifiers::SHIFT),
        ];
        for edit in edits {
            let mut s = just_ended("echo it", false).await;
            let sent = next_submission_number(&s.app);
            s.press(edit);
            assert_ne!(s.app.composer.text, "fix it please");
            s.press(k(KeyCode::Enter));
            assert_eq!(s.app.composer.text, "");
            assert!(next_submission_number(&s.app) > sent + 1, "it sends");
        }
    }

    #[tokio::test]
    async fn a_slow_transcription_can_be_cancelled() {
        let mut s = Session::with(RECORD, "sleep 600");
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
            k(KeyCode::Char('c')),
            k(KeyCode::Char('t')),
            // How Windows reports AltGr+T.
            kmod(
                KeyCode::Char('t'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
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
