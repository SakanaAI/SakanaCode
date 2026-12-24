//! The system clipboard, for `/copy` and the transcript view.

use std::io::Write;
use std::process::{Command, Stdio};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

use super::terminal::emit;

/// Puts text on a clipboard: [`copy`], or a test's stand-in for it.
pub(super) type Clipboard = fn(&str) -> Result<(), String>;

/// What the user reads when [`copy`] failed with `err`.
pub(super) fn not_taken(err: &str) -> String {
    format!("· Sent to the terminal as OSC 52; no clipboard tool worked: {err}")
}

/// Hand `text` to the platform's clipboard program; `Err` when none took it.
/// It also goes out as OSC 52, the one route to the clipboard of a terminal
/// reached over SSH.
///
/// # Errors
///
/// What each program tried said, when none of them took the text.
pub(super) fn copy(text: &str) -> Result<(), String> {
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
