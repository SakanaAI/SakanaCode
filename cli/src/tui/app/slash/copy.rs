//! `/copy` — copy the last assistant response to the system clipboard.

use std::io::Write;
use std::process::{Command, Stdio};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

use super::super::App;
use crate::pragma::without_pragmas;
use crate::tui::terminal::emit;

/// Copy the latest reply to the clipboard, as the model wrote it.
pub(super) fn run(app: &mut App, _args: &str) {
    run_with(app, copy_to_clipboard);
}

fn run_with(app: &mut App, copy: impl FnOnce(&str) -> Result<(), String>) {
    let reply = app.last_reply.as_deref().map(without_pragmas);
    let reply = trim_blank(reply.as_deref().unwrap_or_default());
    if reply.is_empty() {
        app.transient_note = Some("No response to copy yet");
        return;
    }
    match copy(reply) {
        Ok(()) => app.transient_note = Some("✓ Copied last response to clipboard"),
        // Stays in the transcript: the reason is worth reading back, and
        // the terminal does not say whether it took the OSC 52.
        Err(err) => app.note(format!(
            "· Sent to the terminal as OSC 52; no clipboard tool worked: {err}"
        )),
    }
}

/// `text` without its leading blank lines and trailing whitespace. The first
/// line keeps its indentation: in Markdown that is an indented code block.
fn trim_blank(text: &str) -> &str {
    let text = text.trim_end();
    let indent = text.len() - text.trim_start().len();
    &text[text[..indent].rfind('\n').map_or(0, |at| at + 1)..]
}

/// Hand `text` to the platform's clipboard program; `Err` when none took it.
/// It also goes out as OSC 52, the one route to the clipboard of a terminal
/// reached over SSH.
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    emit(&format!("\x1b]52;c;{}\x1b\\", BASE64.encode(text)));

    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(target_os = "windows") {
        &[("clip", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };

    let mut failures = Vec::new();
    for (program, args) in candidates {
        match pipe_to_command(program, args, text) {
            Ok(()) => return Ok(()),
            Err(err) => failures.push(err),
        }
    }
    Err(failures.join("; "))
}

fn pipe_to_command(program: &str, args: &[&str], text: &str) -> Result<(), String> {
    // No pipe on stdout or stderr: xclip and wl-copy leave a process behind
    // that holds the clipboard, and it would keep a pipe open for as long.
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(text.as_bytes()),
        None => Ok(()),
    };
    let status = child.wait().map_err(|e| format!("{program}: {e}"))?;
    if !status.success() {
        return Err(format!("{program} exited with {status}"));
    }
    written.map_err(|e| format!("{program}: {e}"))
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use sakanacode_core::protocol::EventMsg;

    use super::super::super::test_support::{ev, k, mk, turn_id, typ};
    use super::super::super::Block;
    use super::*;

    fn last_note(app: &App) -> &str {
        match app.transcript.blocks().last() {
            Some(Block::Raw(text)) => text,
            _ => "",
        }
    }

    /// Send `prompt` and return the id of the turn it started.
    fn send(app: &mut App, prompt: &str) -> String {
        typ(app, prompt);
        app.on_term_event(k(KeyCode::Enter));
        turn_id(app).expect("turn id tracked")
    }

    /// What `/copy` hands the clipboard, if it copies at all.
    fn copied(app: &mut App) -> Option<String> {
        let mut copied = None;
        run_with(app, |text| {
            copied = Some(text.to_owned());
            Ok(())
        });
        copied
    }

    fn delta(text: &str) -> EventMsg {
        EventMsg::AgentMessageDelta { delta: text.into() }
    }

    fn message(text: &str) -> EventMsg {
        EventMsg::AgentMessage {
            text: text.into(),
            response_id: None,
        }
    }

    #[tokio::test]
    async fn copy_reports_when_no_assistant_response_exists() {
        let mut app = mk();
        assert_eq!(copied(&mut app), None);
        assert_eq!(app.transient_note, Some("No response to copy yet"));
    }

    /// The reply is committed as trimmed paragraphs; the copy keeps the
    /// indentation they lost, and drops the host's pragma.
    #[tokio::test]
    async fn copy_takes_the_reply_as_written_without_pragmas() {
        let mut app = mk();
        let id = send(&mut app, "list it");
        let reply = "- a\n\n  - nested\n\n- c";
        let sent = format!("{reply}\n\n<!--pragma[@std/session-title] {{\"title\":\"T\"}}-->");
        for part in sent.split_inclusive("\n\n") {
            app.on_core_event(ev(&id, delta(part)));
        }
        app.on_core_event(ev(&id, message(&sent)));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));
        assert!(app
            .transcript
            .blocks()
            .iter()
            .any(|b| matches!(b, Block::Assistant(t) if t == "- nested")));

        assert_eq!(copied(&mut app).as_deref(), Some(reply));
    }

    /// The confirmation is a note on the words line, not a transcript line,
    /// and the next key clears it.
    #[tokio::test]
    async fn copy_confirms_without_writing_to_the_transcript() {
        let mut app = mk();
        app.on_core_event(ev("other", message("hello")));
        let blocks = app.transcript.blocks().len();
        assert!(copied(&mut app).is_some());
        assert_eq!(
            app.transient_note,
            Some("✓ Copied last response to clipboard")
        );
        assert_eq!(app.transcript.blocks().len(), blocks);

        app.on_term_event(k(KeyCode::Char('x')));
        assert_eq!(app.transient_note, None);
    }

    /// A message that arrives outside a turn is trimmed for its block only.
    #[tokio::test]
    async fn copy_keeps_the_indentation_of_an_injected_reply() {
        let mut app = mk();
        let reply = "    let x = 1;\n    let y = 2;";
        app.on_core_event(ev("other", message(reply)));
        assert!(matches!(
            app.transcript.blocks().last(),
            Some(Block::Assistant(t)) if t.starts_with("let x")
        ));
        assert_eq!(copied(&mut app).as_deref(), Some(reply));
    }

    /// A web search splits the reply into two runs of blocks; it is still
    /// one reply.
    #[tokio::test]
    async fn copy_keeps_the_text_before_a_web_search() {
        let mut app = mk();
        let id = send(&mut app, "who");
        app.on_core_event(ev(&id, delta("Searching.")));
        app.on_core_event(ev(
            &id,
            EventMsg::WebSearchCall {
                item_id: "ws_1".into(),
                output_index: 0,
                status: "completed".into(),
                action: None,
            },
        ));
        app.on_core_event(ev(&id, delta("**Answer.**")));
        app.on_core_event(ev(&id, message("Searching.**Answer.**")));
        app.on_core_event(ev(&id, EventMsg::TurnComplete));

        assert_eq!(copied(&mut app).as_deref(), Some("Searching.**Answer.**"));
    }

    /// A reply cut short is what there is to copy, and it stays the last
    /// reply when the next prompt gets none.
    #[tokio::test]
    async fn copy_keeps_the_last_reply_across_an_unanswered_prompt() {
        let mut app = mk();
        let id = send(&mut app, "first");
        app.on_core_event(ev(&id, delta("Half a rep")));
        app.on_core_event(ev(&id, EventMsg::TurnAborted));
        assert_eq!(copied(&mut app).as_deref(), Some("Half a rep"));

        let id = send(&mut app, "second");
        app.on_core_event(ev(&id, EventMsg::TurnAborted));
        assert_eq!(copied(&mut app).as_deref(), Some("Half a rep"));

        app.reset_transcript();
        assert_eq!(copied(&mut app), None);
    }

    /// A reply that opens with an indented code block keeps the indent on
    /// its first line; blank lines around it go.
    #[test]
    fn the_first_line_keeps_its_indentation() {
        assert_eq!(
            trim_blank("\n  \n    let x = 1;\n    let y = 2;\n\nDone.\n\n"),
            "    let x = 1;\n    let y = 2;\n\nDone."
        );
        assert_eq!(trim_blank("plain"), "plain");
        assert_eq!(trim_blank(" \n\t\n"), "");
    }

    #[tokio::test]
    async fn copy_says_when_no_clipboard_tool_took_the_text() {
        let mut app = mk();
        let id = send(&mut app, "hi");
        app.on_core_event(ev(&id, message("hello")));
        run_with(&mut app, |_| Err("xsel exited with exit status: 1".into()));
        assert_eq!(
            last_note(&app),
            "· Sent to the terminal as OSC 52; no clipboard tool worked: xsel exited with exit status: 1"
        );
    }
}
