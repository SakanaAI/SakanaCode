//! User-only `/model` defaults. A confirmed switch and its pick must commit
//! together, without rewriting the hand-authored `config.toml`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use sakanacode_core::project_config::global_config_dir;
use sakanacode_core::providers::Account;
use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "state-providers.json";

/// The persisted model and effort for one account.
#[derive(Debug, Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPrefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Absent means the model's first level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(flatten)]
    other: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct State {
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(default)]
    picks: BTreeMap<String, ModelPrefs>,
    #[serde(flatten)]
    other: BTreeMap<String, serde_json::Value>,
}

/// The last confirmed switch, if any. Never guess a route on read errors.
pub fn confirmed_provider() -> Result<Option<String>> {
    let Some(home) = global_config_dir() else {
        return Ok(None);
    };
    Ok(read_state(&home)?.provider)
}

/// The saved defaults for the startup account.
pub fn load() -> ModelPrefs {
    load_for(Account::active())
}

/// The saved defaults for one account, or empty if unavailable.
pub fn load_for(account: Account) -> ModelPrefs {
    global_config_dir()
        .and_then(|home| read_state(&home).ok())
        .and_then(|mut state| state.picks.remove(account.storage_id()))
        .unwrap_or_default()
}

/// Save a pick without changing which provider the next run uses.
pub fn save_for(account: Account, model: &str, effort: Option<&str>) -> Result<()> {
    let home = global_config_dir().context("no home directory for the state file")?;
    save_to(&home, account, model, effort, false)
}

/// Remember a provider chosen at sign-in without changing its saved model.
pub fn select_provider(account: Account) -> Result<()> {
    let home = global_config_dir().context("no home directory for the state file")?;
    update_state(&home, |state| {
        state.provider = Some(account.id().to_owned())
    })
}

/// Save the new account and its selected model together.
pub fn save_switch(account: Account, model: &str, effort: Option<&str>) -> Result<()> {
    let home = global_config_dir().context("no home directory for the state file")?;
    save_to(&home, account, model, effort, true)
}

fn read_state(home: &Path) -> Result<State> {
    let path = home.join(STATE_FILE);
    match fs::read(&path) {
        Ok(bytes) => {
            return serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", path.display()));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    }

    // Before provider switching, state.json belonged to the first provider
    // in the user file (or Console with no user file). Never reassign it.
    let mut state = State::default();
    let Some(pick) = fs::read(home.join("state.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    else {
        return Ok(state);
    };
    let legacy = match fs::read(home.join("providers.json")) {
        Ok(bytes) => {
            let file: serde_json::Value = serde_json::from_slice(&bytes)?;
            file["providers"][0]["id"].as_str().and_then(Account::by_id)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Account::all().find(|a| a.is_console())
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(account) = legacy {
        state.picks.insert(account.storage_id().to_owned(), pick);
    }
    Ok(state)
}

fn save_to(
    home: &Path,
    account: Account,
    model: &str,
    effort: Option<&str>,
    switch: bool,
) -> Result<()> {
    update_state(home, |state| {
        if switch {
            state.provider = Some(account.id().to_owned());
        }
        let pick = state
            .picks
            .entry(account.storage_id().to_owned())
            .or_default();
        pick.model = Some(model.to_owned());
        pick.reasoning_effort = effort.map(str::to_owned);
    })
}

fn update_state(home: &Path, update: impl FnOnce(&mut State)) -> Result<()> {
    fs::create_dir_all(home).with_context(|| format!("create state dir {}", home.display()))?;
    let path = home.join(STATE_FILE);
    // Lock a stable sibling, not the inode replaced by rename: concurrent
    // sessions must not undo another account's pick or confirmed switch.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut state = read_state(home)?;
    update(&mut state);

    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    let result = serde_json::to_writer_pretty(file, &state)
        .with_context(|| format!("write {}", tmp.display()))
        .and_then(|()| {
            fs::rename(&tmp, &path).with_context(|| format!("rename into {}", path.display()))
        });
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_picks_keep_the_confirmed_provider_and_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let path = home.join(STATE_FILE);
        fs::write(&path, r#"{"future":42,"picks":{"sakana":{"option":true}}}"#).unwrap();
        save_to(
            home,
            Account::by_id("sakana-platform").unwrap(),
            "shared",
            Some("high"),
            true,
        )
        .unwrap();
        save_to(
            home,
            Account::default_account(),
            "shared",
            Some("xhigh"),
            false,
        )
        .unwrap();
        let state = read_state(home).unwrap();
        assert_eq!(state.provider.as_deref(), Some("sakana-platform"));
        assert_eq!(
            state.picks["sakana"].reasoning_effort.as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            state.picks["sakana-platform"].reasoning_effort.as_deref(),
            Some("high")
        );

        save_to(home, Account::default_account(), "other", None, true).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(saved["provider"], "sakana");
        assert_eq!(saved["future"], 42);
        assert_eq!(
            saved["picks"]["sakana"],
            serde_json::json!({"model":"other", "option":true})
        );
        assert_eq!(saved["picks"]["sakana-platform"]["model"], "shared");
    }

    #[test]
    fn legacy_picks_stay_scoped_and_original_files_are_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let files = [
            (
                "config.toml",
                "# my settings\n[runtime.client]\nweb_search = false\n",
            ),
            (
                "state.json",
                r#"{"model":"legacy","reasoningEffort":"xhigh"}"#,
            ),
        ];
        for (file, text) in files {
            fs::write(home.join(file), text).unwrap();
        }
        assert_eq!(
            read_state(home).unwrap().picks["sakana"].model.as_deref(),
            Some("legacy")
        );
        fs::write(
            home.join("providers.json"),
            r#"{"providers":[{"id":"sakana-platform"}]}"#,
        )
        .unwrap();
        let state = read_state(home).unwrap();
        assert!(!state.picks.contains_key("sakana"));
        assert_eq!(
            state.picks["sakana-platform"].model.as_deref(),
            Some("legacy")
        );
        assert!(!home.join(STATE_FILE).exists());
        save_to(home, Account::default_account(), "individual", None, false).unwrap();
        let state = read_state(home).unwrap();
        assert_eq!(state.provider, None);
        assert_eq!(
            state.picks["sakana-platform"].reasoning_effort.as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            state.picks["sakana-platform"].model.as_deref(),
            Some("legacy")
        );
        for (file, text) in files {
            assert_eq!(fs::read_to_string(home.join(file)).unwrap(), text);
        }
    }

    #[test]
    fn failed_switch_keeps_both_provider_and_pick() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let path = home.join(STATE_FILE);
        save_to(home, Account::default_account(), "original", None, true).unwrap();
        let before = fs::read(&path).unwrap();
        fs::create_dir(path.with_extension(format!("{}.tmp", std::process::id()))).unwrap();
        assert!(save_to(
            home,
            Account::by_id("sakana-platform").unwrap(),
            "new",
            None,
            true
        )
        .is_err());
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn missing_or_malformed_legacy_pick_is_empty_but_bad_routing_state_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert!(read_state(home).unwrap().picks.is_empty());
        fs::write(home.join("state.json"), "{").unwrap();
        assert!(read_state(home).unwrap().picks.is_empty());
        let path = home.join(STATE_FILE);
        fs::write(&path, "{").unwrap();
        assert!(save_to(home, Account::default_account(), "new", None, false).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "{");
    }
}
