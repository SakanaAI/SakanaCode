//! The CLI's log file, `$SAKANA_HOME/cli-log.txt`: `log` records from this
//! crate and the core, panics with a backtrace, and stderr while the TUI owns
//! the screen. One file a user can send when a run goes wrong.

use std::fmt::Display;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::update::VERSION;

/// `None` without a home folder.
pub fn path() -> Option<PathBuf> {
    Some(sakanacode_core::project_config::global_config_dir()?.join("cli-log.txt"))
}

/// Start logging. Best-effort: a run that cannot open the file logs nothing.
pub fn init() {
    let Some(path) = path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    keep_panics(path.clone());
    if let Ok(dispatch) = dispatch(&path) {
        let _ = dispatch.apply();
    }
    log::info!(
        "sakana {VERSION} on {} {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
}

/// Lines shaped like the GUI's application log: `[date][time][target][LEVEL]`.
fn dispatch(path: &Path) -> std::io::Result<fern::Dispatch> {
    Ok(fern::Dispatch::new()
        .level(log::LevelFilter::Info)
        .format(|out, message, record| {
            out.finish(format_args!(
                "[{}][{}][{}] {message}",
                now(),
                record.target(),
                record.level()
            ))
        })
        .chain(fern::log_file(path)?))
}

/// UTC, as the GUI's log is.
fn now() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%d][%H:%M:%S")
        .to_string()
}

/// Record a panic before the default hook prints it: the terminal's copy is
/// gone once the window closes, and has no backtrace unless one was asked for.
fn keep_panics(path: PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let saved = record_panic(&path, panic);
        default_hook(panic);
        if saved.is_ok() {
            // A closed stderr must not cause a second panic in this hook.
            let _ = writeln!(
                std::io::stderr(),
                "sakana: crash details saved to {}",
                path.display()
            );
        }
    }));
}

/// Written straight to the file: a panic may happen while the logger's own
/// locks are held.
fn record_panic(path: &Path, panic: &dyn Display) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(
        file,
        "[{}][panic][ERROR] sakana {VERSION}: {panic}\n{}",
        now(),
        std::backtrace::Backtrace::force_capture()
    )
}

#[cfg(test)]
mod tests {
    use super::{dispatch, record_panic};

    #[test]
    fn records_at_info_and_above_carry_time_target_and_level() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cli-log.txt");
        let (_, logger) = dispatch(&path).unwrap().into_log();
        let record = |level, message| {
            logger.log(
                &log::Record::builder()
                    .level(level)
                    .target("sakanacode_core::session")
                    .args(format_args!("{message}"))
                    .build(),
            );
        };
        record(log::Level::Debug, "left out");
        record(log::Level::Warn, "llm call failed");
        logger.flush();

        let log = std::fs::read_to_string(&path).unwrap();
        let (stamp, rest) = log.trim_end().split_at("[2026-01-01][00:00:00]".len());
        assert_eq!(rest, "[sakanacode_core::session][WARN] llm call failed");
        assert!(stamp.starts_with("[20") && stamp.ends_with(']'), "{stamp}");
    }

    #[test]
    fn a_panic_is_appended_with_its_backtrace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cli-log.txt");
        std::fs::write(&path, "earlier line\n").unwrap();
        record_panic(&path, &"index out of bounds").unwrap();

        let log = std::fs::read_to_string(&path).unwrap();
        let mut lines = log.lines();
        assert_eq!(lines.next(), Some("earlier line"));
        let panic = lines.next().unwrap();
        assert!(panic.contains("[panic][ERROR] sakana "), "{panic}");
        assert!(panic.ends_with(": index out of bounds"), "{panic}");
        assert!(
            log.contains("a_panic_is_appended_with_its_backtrace"),
            "no backtrace frame for this test in:\n{log}"
        );
    }
}
