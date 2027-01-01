//! `sessions` subcommands: delete one past session of the workspace.

use std::io::{IsTerminal, Write};
use std::path::Path;

use anyhow::{Context, Result};
use jiff::tz::TimeZone;
use sakanacode_core::session::store::SessionStore;

use crate::sessions::{self, Match, SessionSummary};
use crate::spawn;

/// `sessions delete`: delete the session of `cwd` that `needle` names.
///
/// Shows the session and asks first. `yes` skips the question, and `needle`
/// must then be the full id, or an exact name that only one session has.
///
/// # Errors
///
/// When `needle` names no single session, when the user declines or cannot be
/// asked, and when the session is open or cannot be removed. Success therefore
/// always means that the session is gone.
pub fn delete(cwd: &Path, needle: &str, yes: bool) -> Result<()> {
    // No in-memory fallback, unlike the commands that only list or record
    // sessions: with one the files would go while the title stayed in the
    // real index.
    let path = SessionStore::default_path().context("no home folder for $SAKANA_HOME")?;
    let store = SessionStore::open(&path)?;
    let (session, matched) = sessions::find_deletable(&store, cwd, needle)?;
    let id = &session.transcript.id;
    // Every error is written to the log file, where a name or the first
    // prompt of an unnamed session would outlive the session. So the errors
    // name the session by its id alone and do not repeat the argument.
    if yes {
        // A script that runs the same command twice must not go on to delete
        // a session with a similar name.
        anyhow::ensure!(
            matched == Match::Exact,
            "`--yes` does not take this argument for session {id}: it needs the full id \
             or an exact name, and the argument must name no other session. \
             Without `--yes` the command asks first, in a terminal."
        );
    } else {
        anyhow::ensure!(
            std::io::stdin().is_terminal(),
            "cannot ask before deleting session {id}: stdin is not a terminal. \
             Pass `--yes` with the full id, or an exact name that only one session has, \
             to delete without asking."
        );
        let mut stderr = std::io::stderr().lock();
        write!(stderr, "{}", question(&session, &TimeZone::system()))?;
        stderr.flush()?;
        drop(stderr);

        let mut answer = String::new();
        std::io::stdin()
            .read_line(&mut answer)
            .context("read the answer")?;
        anyhow::ensure!(
            spawn::is_yes(&answer),
            "cancelled; session {id} was not deleted"
        );
    }
    sessions::delete_session(&store, cwd, id)?;
    eprintln!("Deleted session \"{}\" ({id}).", label(&session));
    Ok(())
}

/// The question asked before deleting `session`, under what tells it apart
/// from similar sessions. Times are in `tz`.
fn question(session: &SessionSummary, tz: &TimeZone) -> String {
    format!(
        "Session:       {}\n\
         ID:            {}\n\
         User messages: {}\n\
         Last active:   {}\n\
         Delete it? This cannot be undone. [y/N] ",
        label(session),
        session.transcript.id,
        session.transcript.turns,
        last_active(session, tz)
    )
}

fn label(session: &SessionSummary) -> String {
    // Pasted text or model output: an escape sequence would reach the terminal.
    session.label().replace(char::is_control, " ")
}

/// When `session` last had a record appended, to the minute in `tz`.
fn last_active(session: &SessionSummary, tz: &TimeZone) -> String {
    // Zero is a session with no time on record, not the year 1970.
    let Some(at) = i64::try_from(session.transcript.updated_ms)
        .ok()
        .filter(|&ms| ms != 0)
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
    else {
        return "unknown".to_owned();
    };
    at.to_zoned_datetime(tz.clone())
        .strftime("%Y-%m-%d %H:%M %Z")
        .to_string()
}

#[cfg(test)]
mod tests {
    use sakanacode_core::transcript::TranscriptSummary;

    use super::*;

    fn session(updated: &str) -> SessionSummary {
        let updated: jiff::Timestamp = updated.parse().unwrap();
        SessionSummary {
            name: None,
            transcript: TranscriptSummary {
                id: "0000000001000-aaaaaaaa".to_owned(),
                created_ms: 1000,
                updated_ms: u64::try_from(updated.as_millisecond()).unwrap(),
                turns: 3,
                title: "fix the flaky test".to_owned(),
                preview: Vec::new(),
                compacted: false,
                damaged: false,
            },
        }
    }

    #[test]
    fn the_question_shows_the_last_activity_in_the_local_time_zone() {
        let session = session("2027-01-08T12:34:56.789Z");
        assert_eq!(
            question(&session, &TimeZone::get("Asia/Tokyo").unwrap()),
            "Session:       fix the flaky test\n\
             ID:            0000000001000-aaaaaaaa\n\
             User messages: 3\n\
             Last active:   2027-01-08 21:34 JST\n\
             Delete it? This cannot be undone. [y/N] "
        );
    }

    #[test]
    fn a_session_without_a_timestamp_has_an_unknown_last_activity() {
        let asked = question(&session("1970-01-01T00:00:00Z"), &TimeZone::UTC);
        assert!(asked.contains("Last active:   unknown\n"), "{asked:?}");
    }
}
