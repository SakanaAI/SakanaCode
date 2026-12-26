//! Voice input (`/voice`, Ctrl+T): speak, and the transcript goes in at the
//! cursor for the user to edit and send.

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::super::voice::{Dictation, Phase, Progress};
use super::super::{theme, ui};
use super::App;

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

impl App {
    /// Name the user-level config that can turn voice input on. Must never be
    /// a workspace's.
    pub fn set_voice_config(&mut self, path: Option<PathBuf>) {
        // A cloned repository must not get to run a command.
        self.voice_config = path;
    }

    /// Turn the microphone on, or say why it stays off.
    pub(super) fn start_dictation(&mut self) {
        match Dictation::start(self.voice_config.as_deref()) {
            Ok(dictation) => self.dictation = Some(dictation),
            Err(notice) => self.note(notice),
        }
    }

    /// Keys during a dictation: Ctrl+T finishes it, Esc and Ctrl+C drop it.
    /// Everything else is swallowed, and none of them touches a running turn.
    pub(super) fn on_dictation_key(&mut self, key: &KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => self.dictation = None,
            KeyCode::Char('c') if ctrl => self.dictation = None,
            KeyCode::Char('t') if ctrl && !alt => {
                if let Some(dictation) = &mut self.dictation {
                    dictation.finish();
                }
            }
            // Enter too: if it finished, one press too many would send the
            // transcript before the user has read it.
            _ => {}
        }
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
        match result {
            Ok(transcript) => {
                self.composer.insert_step(&transcript);
                self.palette_selected = 0;
            }
            Err(notice) => self.note(notice),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use crossterm::event::Event as CtEvent;

    use super::super::composer::PASTE_BLOCK_CHARS;
    use super::super::op::{Operation, TurnState};
    use super::super::test_support::*;
    use super::super::Block;
    use super::*;

    const REPEAT: &str = "cat \"$SAKANA_VOICE_FILE\"";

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
            let heard = session.workspace.path().join("heard");
            // Nothing runs in the foreground once the trap is set. bash 3.2,
            // the `sh` of macOS, now and then misses an interrupt that arrives
            // while a script loops over foreground commands.
            let record = format!(
                "trap 'exit 0' INT; printf %s \"{speech}\" >\"$SAKANA_VOICE_FILE\"; \
                 echo \"$SAKANA_VOICE_FILE\" >'{}'; \
                 while :; do sleep 0.02 & wait $!; done",
                heard.display()
            );
            let config = config(&record, REPEAT);
            std::fs::write(session.home.path().join("config.toml"), config).unwrap();
            session
        }

        async fn heard(&self) -> PathBuf {
            let heard = self.workspace.path().join("heard");
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let written = std::fs::read_to_string(&heard).unwrap_or_default();
                // The line break says that the shell has written all of it.
                if let Some(path) = written.strip_suffix('\n') {
                    return PathBuf::from(path);
                }
                assert!(Instant::now() < deadline, "nothing recorded");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        fn press(&mut self, key: CtEvent) {
            self.app.on_term_event(key);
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
            self.drive_while(|app| {
                let row = status_row(app, 80);
                row.contains(theme::glyph::MIC_ON) || row.contains(theme::glyph::MIC_OFF)
            })
            .await;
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
        s.heard().await;

        s.press(ctrl('t'));
        let shown = status_row(&mut s.app, 80);
        assert!(shown.contains("Finishing the recording"), "{shown}");
        s.press(ctrl('t'));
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
        s.press(ctrl('t'));
        s.drive_past("Finishing").await;
        s.drive_past("Transcribing").await;
        assert_eq!(s.app.composer.text, "hello");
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
        let mut s = Session::hearing("hello");
        // How Windows reports AltGr+T.
        s.press(kmod(
            KeyCode::Char('t'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        s.press(ctrl('r'));
        s.press(ctrl('t'));
        s.press(k(KeyCode::Esc));
        s.press(ctrl('o'));
        s.press(ctrl('t'));
        s.press(k(KeyCode::Esc));
        assert!(!status_row(&mut s.app, 80).contains(theme::glyph::MIC_ON));
        assert_eq!(s.notes(), [""; 0]);
    }
}
