//! `~/.sakana/credentials.json`, owner-only (0600) and on the sandbox
//! secret floor ([`crate::policy`]'s `SECRET_SUBPATHS`).
//!
//! A single JSON map of qualified name -> blob, replaced atomically on
//! every write. A malformed file reads as empty (same posture as
//! `appstate.json`: never brick startup over a torn file) — the next write
//! replaces it wholesale.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::KeyStore;
use crate::constants::path::CREDENTIALS_FILE;
use crate::ioutils::write_atomic_private;

/// Envelope version; bump on layout changes.
const FILE_VERSION: u64 = 1;

#[derive(serde::Deserialize)]
struct Vault {
    #[allow(dead_code)]
    version: u64,
    credentials: BTreeMap<String, String>,
}

pub fn get(qualified: &str) -> Option<String> {
    get_at(&vault_path()?, qualified)
}

pub fn set(qualified: &str, value: &str) -> Result<KeyStore> {
    let path = vault_path().context("no home directory for credentials file")?;
    set_at(&path, qualified, value)?;
    Ok(KeyStore::File(path))
}

pub fn delete(qualified: &str) -> Result<bool> {
    let path = vault_path().context("no home directory for credentials file")?;
    delete_at(&path, qualified)
}

fn vault_path() -> Option<PathBuf> {
    Some(crate::project_config::global_config_dir()?.join(CREDENTIALS_FILE))
}

fn get_at(path: &Path, qualified: &str) -> Option<String> {
    read(path).remove(qualified)
}

fn set_at(path: &Path, qualified: &str, value: &str) -> Result<()> {
    let mut map = read(path);
    map.insert(qualified.to_owned(), value.to_owned());
    write(path, &map)
}

fn delete_at(path: &Path, qualified: &str) -> Result<bool> {
    let mut map = read(path);
    if map.remove(qualified).is_none() {
        return Ok(false);
    }
    write(path, &map)?;
    Ok(true)
}

fn read(path: &Path) -> BTreeMap<String, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<Vault>(&text).map_or_default(|v| v.credentials)
}

/// Atomic replace: a 0600 temp file in the same directory, then rename
/// over the target, so a crash never leaves a torn vault on disk.
fn write(path: &Path, map: &BTreeMap<String, String>) -> Result<()> {
    let body = serde_json::json!({ "version": FILE_VERSION, "credentials": map }).to_string();
    write_atomic_private(path, body.as_bytes())
        .with_context(|| format!("replace credentials file {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique per-test vault path under the OS temp dir (no env mutation —
    /// other tests read `SAKANA_HOME`-derived paths concurrently).
    fn temp_vault() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("sakanacode-vault-test-{}-{n}", std::process::id()))
            .join("credentials.json")
    }

    #[test]
    fn file_store_roundtrip_and_namespace_isolation() {
        let path = temp_vault();
        set_at(&path, "system/api_key", "k-sys").unwrap();
        set_at(&path, "gws/oauth", r#"{"refresh":"r1"}"#).unwrap();

        assert_eq!(get_at(&path, "system/api_key").as_deref(), Some("k-sys"));
        assert_eq!(
            get_at(&path, "gws/oauth").as_deref(),
            Some(r#"{"refresh":"r1"}"#)
        );
        assert_eq!(get_at(&path, "gws/api_key"), None);

        // Overwrite replaces, delete removes only its own entry.
        set_at(&path, "gws/oauth", "v2").unwrap();
        assert_eq!(get_at(&path, "gws/oauth").as_deref(), Some("v2"));
        assert!(delete_at(&path, "gws/oauth").unwrap());
        assert!(!delete_at(&path, "gws/oauth").unwrap());
        assert_eq!(get_at(&path, "system/api_key").as_deref(), Some("k-sys"));
    }

    #[test]
    fn malformed_file_reads_empty_and_recovers_on_write() {
        let path = temp_vault();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json {").unwrap();

        assert_eq!(get_at(&path, "system/api_key"), None);
        assert!(!delete_at(&path, "system/api_key").unwrap());

        set_at(&path, "system/api_key", "k").unwrap();
        assert_eq!(get_at(&path, "system/api_key").as_deref(), Some("k"));
    }

    #[cfg(unix)]
    #[test]
    fn vault_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_vault();
        set_at(&path, "system/api_key", "k").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
