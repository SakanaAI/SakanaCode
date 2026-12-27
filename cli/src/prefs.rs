//! The persisted `/model` and `/verbosity` picks, in `$SAKANA_HOME/state.json`.
//!
//! Not in `config.toml`: that file is hand-authored, and rewriting it on every
//! pick would destroy its comments and formatting.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const STATE_FILE_NAME: &str = "state.json";

/// The persisted CLI state.
#[derive(Debug, Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Prefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Absent means the model's first level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// How much of the tool calls the chat shows.
    // Text, so a level this version does not know leaves the rest of the file
    // readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<String>,
}

fn state_file_path() -> Option<PathBuf> {
    // The config path helper owns the `$SAKANA_HOME` resolution.
    let config = sakanacode_core::project_config::global_config_path()?;
    Some(config.parent()?.join(STATE_FILE_NAME))
}

/// The saved defaults; a missing or malformed file reads as empty rather than
/// failing startup.
pub fn load() -> Prefs {
    state_file_path()
        .map(|path| load_from(&path))
        .unwrap_or_default()
}

/// Persist a `/model` pick as the default for future runs.
pub fn save(model: &str, effort: Option<&str>) -> Result<()> {
    save_to(&state_file_to_write()?, model, effort)
}

/// Persist a `/verbosity` pick as the default for future runs.
pub fn save_verbosity(level: &str) -> Result<()> {
    save_verbosity_to(&state_file_to_write()?, level)
}

fn state_file_to_write() -> Result<PathBuf> {
    state_file_path().context("no home directory for the state file")
}

fn load_from(path: &Path) -> Prefs {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_to(path: &Path, model: &str, effort: Option<&str>) -> Result<()> {
    write_to(
        path,
        &Prefs {
            model: Some(model.to_owned()),
            reasoning_effort: effort.map(str::to_owned),
            ..load_from(path)
        },
    )
}

fn save_verbosity_to(path: &Path, level: &str) -> Result<()> {
    write_to(
        path,
        &Prefs {
            verbosity: Some(level.to_owned()),
            ..load_from(path)
        },
    )
}

/// Atomic write (temp file + rename): a crash mid-write must not leave an
/// unparseable state file.
fn write_to(path: &Path, prefs: &Prefs) -> Result<()> {
    let json = serde_json::to_string_pretty(prefs).context("serialize the saved picks")?;
    let parent = path.parent().context("state file has no parent dir")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create state dir {}", parent.display()))?;
    // Another terminal may save at the same time: one name for both would mix
    // their writes.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let saved = std::fs::write(&tmp, json)
        .with_context(|| format!("write {}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, path).with_context(|| format!("rename into {}", path.display()))
        });
    if saved.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    saved
}

#[cfg(test)]
mod tests {
    //! Path-parametrized internals only — no env mutation, so these run
    //! safely in parallel.

    use super::*;

    fn temp_state() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("sakanacode-prefs-test-{nanos}-{seq}/state.json"))
    }

    #[test]
    fn round_trips_model_and_effort() {
        let path = temp_state();
        save_to(&path, "fugu-ultra", Some("xhigh")).expect("save");
        let prefs = load_from(&path);
        assert_eq!(prefs.model.as_deref(), Some("fugu-ultra"));
        assert_eq!(prefs.reasoning_effort.as_deref(), Some("xhigh"));

        // Re-saving with no effort drops the key entirely.
        save_to(&path, "fugu", None).expect("re-save");
        let prefs = load_from(&path);
        assert_eq!(prefs.model.as_deref(), Some("fugu"));
        assert_eq!(prefs.reasoning_effort, None);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("reasoningEffort"), "absent key stays absent");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn missing_or_malformed_state_reads_as_empty() {
        let path = temp_state();
        assert_eq!(load_from(&path), Prefs::default(), "missing file");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not valid json ]").unwrap();
        assert_eq!(load_from(&path), Prefs::default(), "malformed file");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The name every process used to share can be another one's: a save does
    /// not touch it, and leaves no file of its own behind.
    #[test]
    fn a_save_writes_through_a_file_of_its_own() {
        let path = temp_state();
        let dir = path.parent().unwrap();
        let shared = path.with_extension("json.tmp");
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(&shared, "half of a").unwrap();
        save_to(&path, "fugu", None).expect("save");
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), "half of a");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 2);

        // A directory in the way fails the rename.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        save_to(&path, "fugu", None).expect_err("not a file");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Each command saves its own pick and keeps the other's.
    #[test]
    fn the_model_and_the_verbosity_are_saved_side_by_side() {
        let path = temp_state();
        save_verbosity_to(&path, "quiet").expect("save");
        save_to(&path, "fugu", Some("high")).expect("save");
        assert_eq!(load_from(&path).verbosity.as_deref(), Some("quiet"));

        save_verbosity_to(&path, "normal").expect("save");
        let prefs = load_from(&path);
        assert_eq!(prefs.verbosity.as_deref(), Some("normal"));
        assert_eq!(prefs.model.as_deref(), Some("fugu"));
        assert_eq!(prefs.reasoning_effort.as_deref(), Some("high"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Saving a pick must never rewrite the hand-authored config.toml.
    #[test]
    fn saving_never_touches_the_config_file() {
        let path = temp_state();
        let config = path.parent().unwrap().join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let hand_edited = "# my middleware setup\n[runtime.middleware]\nenabled = false\n";
        std::fs::write(&config, hand_edited).unwrap();

        save_to(&path, "fugu", Some("xhigh")).expect("save");

        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            hand_edited,
            "config.toml must stay byte-identical, comments included"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
