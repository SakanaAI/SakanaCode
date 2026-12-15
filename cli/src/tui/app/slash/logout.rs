//! `/logout` — remove the stored API key.

use super::super::env_key_note;
use super::App;

/// Remove the stored key and close the app.
///
/// The live client holds its key in memory, so a session left running
/// would keep answering — closing is the only honest sign-out (and, like
/// `/exit`, allowed mid-turn). The notes print AFTER the terminal is restored
/// (`tui::run` drains [`App::take_exit_notes`]), so they land in the shell,
/// not the vanished alt screen. Touches the real credential vault, so no test
/// drives this path.
pub(super) fn run(app: &mut App, _args: &str) {
    match sakanacode_core::credentials::delete_api_key() {
        Ok(true) => {
            app.should_quit = true;
            app.exit_notes
                .push("Logged out. Key removed from this machine.".to_string());
            if let Some(console) = sakanacode_core::providers::active().sakana_console_url() {
                app.exit_notes.push(format!(
                    "To revoke the key server-side, delete it at {console}/api-keys"
                ));
            }
            if let Some(note) = env_key_note() {
                app.exit_notes.push(note);
            }
        }
        // Another process may have removed the stored key while this one was running.
        Ok(false) if env_key_note().is_none() => {
            app.should_quit = true;
            app.exit_notes
                .push("Logged out. No key was stored.".to_string());
        }
        Ok(false) => app.note("· Not signed in — no key is stored".to_string()),
        Err(e) => app.note(format!("· Sign-out failed: {e:#}")),
    }
}
