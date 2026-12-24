//! Per-provider catalogs loaded from `models.json` and refreshed by `/models`.
//! A configured static catalog always takes precedence over the disk cache.
//!
//! Lookup is exact-id only: an id missing from the list falls back to
//! conservative defaults rather than inheriting a family's values.
//!
//! The auto-compaction limit leaves headroom below the window because the
//! compaction trigger only runs at turn boundaries — a tool-heavy turn grows
//! the context well past the point where the check last looked.

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Once, RwLock};

use serde::{Deserialize, Serialize};

use crate::client::LlmError;
use crate::constants::agent::{AUTO_COMPACT_WINDOW_PERCENT, FALLBACK_AUTO_COMPACT_TOKEN_LIMIT};
use crate::constants::path::MODELS_CACHE_FILE;
use crate::providers::{self, Account};

static MODELS: LazyLock<RwLock<CacheFile>> = LazyLock::new(|| {
    let mut file = cache_path().map_or_default(|path| CacheFile::read(&path));
    for account in Account::all() {
        if let Some(models) = account.provider().static_models() {
            file.replace(account.storage_id(), models);
        }
    }
    RwLock::new(file)
});

/// One model from `/models`, including local overrides, stored in `models.json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelMetadata {
    pub id: String,
    /// Context window the endpoint reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_representative: Option<bool>,
    /// Whether the model should appear first in the picker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_preferred: Option<bool>,
    /// If True, this model will not be registered in Sakana Code.
    #[serde(default)]
    pub disabled: bool,
}

impl ModelMetadata {
    /// One `/models` item. Metadata stays untyped so a malformed value only
    /// drops that field: failing the listing would also fail the GUI's API key
    /// check.
    pub(crate) fn from_json_value(value: serde_json::Value) -> serde_json::Result<Self> {
        #[derive(Deserialize)]
        struct Item {
            id: String,
            #[serde(default)]
            context_window: serde_json::Value,
            #[serde(default)]
            is_representative: serde_json::Value,
            #[serde(default)]
            is_preferred: serde_json::Value,
            #[serde(default)]
            disabled: serde_json::Value,
        }

        let item: Item = serde_json::from_value(value)?;
        Ok(Self {
            id: item.id.trim().to_owned(),
            context_window: item.context_window.as_u64().filter(|&w| w > 0),
            is_representative: item.is_representative.as_bool(),
            is_preferred: item.is_preferred.as_bool(),
            disabled: item.disabled.as_bool().unwrap_or_default(),
        })
    }
}

/// Compute the auto-compaction limit as a share of the context window.
///
/// Use `u128` so even `u64::MAX` cannot overflow during multiplication.
const fn limit_for_window(context_window: u64) -> u64 {
    (context_window as u128 * AUTO_COMPACT_WINDOW_PERCENT as u128 / 100) as u64
}

/// Resolve a bare model or a provider-qualified name to its account and wire ID.
///
/// Exact IDs in this account's catalog take precedence, including IDs with slashes.
///
/// # Errors
/// Returns an error for unknown providers, empty models or unlisted static models.
pub fn resolve_model_spec(account: Account, spec: &str) -> anyhow::Result<(Account, String)> {
    let spec = spec.trim();
    let (owner, model) = match spec.split_once('/') {
        Some((id, model)) if lookup_for(account, spec).is_none() => {
            let owner = Account::by_id(id)
                .ok_or_else(|| anyhow::anyhow!("unknown provider {id:?} in model {spec:?}"))?;
            (owner, model)
        }
        _ => (account, spec),
    };
    anyhow::ensure!(!model.trim().is_empty(), "missing model name");
    if let Some(models) = owner.provider().static_models() {
        anyhow::ensure!(
            models.iter().any(|m| m.id == model),
            "unknown model {model:?} for provider {}",
            owner.id()
        );
    }
    Ok((owner, model.to_string()))
}

/// Fetch the active provider's models, then store and cache them. Returns the
/// ids in listing order.
pub async fn refresh(api_key: &str) -> Result<Vec<String>, LlmError> {
    refresh_for(Account::active(), api_key).await
}

/// Fetch and cache only this account's models.
///
/// # Errors
/// Returns the provider's discovery error without falling back to cached IDs.
pub async fn refresh_for(account: Account, api_key: &str) -> Result<Vec<String>, LlmError> {
    if account.provider().static_models().is_some() {
        return Ok(model_ids_for(account));
    }
    let fetched = account.provider().list_models(api_key).await?;
    let ids = fetched.iter().map(|m| m.id.clone()).collect();
    store(vec![(account.storage_id(), fetched)]);
    Ok(ids)
}

/// Refresh signed-in providers concurrently and report each result in provider order.
///
/// Static catalogs need no network call. A failed provider retains its previous
/// catalog. All successful remote updates share one write to `models.json`.
pub async fn refresh_all() -> Vec<(Account, Result<Vec<String>, LlmError>)> {
    let requests = Account::all().filter_map(|account| {
        let key = account.api_key()?;
        Some(async move { (account, account.provider().list_models(&key).await) })
    });
    let mut updates = Vec::new();
    let mut results = Vec::new();
    for (account, result) in futures::future::join_all(requests).await {
        let ids = result.map(|models| {
            let ids = models.iter().map(|m| m.id.clone()).collect();
            if account.provider().static_models().is_none() {
                updates.push((account.storage_id(), models));
            }
            ids
        });
        results.push((account, ids));
    }
    store(updates);
    results
}

fn store(updates: Vec<(&str, Vec<ModelMetadata>)>) {
    if updates.is_empty() {
        return;
    }
    let mut cache = MODELS.write().unwrap();
    if let Some(path) = cache_path() {
        save(&path, &updates);
    }
    for (id, models) in updates {
        cache.replace(id, models);
    }
}

#[cfg(test)]
pub(crate) fn update(fetched: Vec<ModelMetadata>) {
    MODELS
        .write()
        .unwrap()
        .replace(Account::active().storage_id(), fetched);
}

/// The active provider's model ids, cached or fetched, in listing order.
pub fn model_ids() -> Vec<String> {
    model_ids_for(Account::active())
}

/// The cached model ids for an account, in the provider's listing order.
pub fn model_ids_for(account: Account) -> Vec<String> {
    MODELS
        .read()
        .unwrap()
        .models(account.storage_id())
        .iter()
        .map(|m| m.id.clone())
        .collect()
}

/// The efforts `model_id` accepts, from `providers.json`.
pub fn reasoning_efforts(model_id: &str) -> Vec<String> {
    providers::active().efforts_for(model_id).to_vec()
}

/// Whether a picker should list `model_id`: anything its provider doesn't mark
/// `false`, since only Sakana AI reports the flag.
pub fn is_representative(model_id: &str) -> bool {
    lookup(model_id)
        .and_then(|model| model.is_representative)
        .unwrap_or(true)
}

/// Look up an exact wire ID first, then a provider-qualified ID.
pub fn lookup(model_id: &str) -> Option<ModelMetadata> {
    lookup_for(Account::active(), model_id).or_else(|| {
        let (id, model) = model_id.split_once('/')?;
        lookup_for(Account::by_id(id)?, model)
    })
}

/// Look up an exact model ID in one account's catalog.
pub fn lookup_for(account: Account, model_id: &str) -> Option<ModelMetadata> {
    MODELS
        .read()
        .unwrap()
        .models(account.storage_id())
        .iter()
        .find(|m| m.id == model_id)
        .cloned()
}

/// Get the model's reported context window, or zero when it is unknown.
pub fn context_window(model_id: Option<&str>) -> u64 {
    context_window_for(Account::active(), model_id)
}

/// Context window in the session client's own catalog.
pub(crate) fn context_window_for(account: Account, model_id: Option<&str>) -> u64 {
    model_id
        .and_then(|id| lookup_for(account, id)?.context_window)
        .unwrap_or(0)
}

/// Whether `model_id` should appear first in the picker; absent means false.
pub fn is_preferred(model_id: &str) -> bool {
    lookup(model_id)
        .and_then(|model| model.is_preferred)
        .unwrap_or(false)
}

/// The default auto-compaction limit for a model: a share of its window, or the
/// conservative fallback when that's unknown.
fn default_auto_compact_limit(account: Account, model_id: &str) -> u64 {
    lookup_for(account, model_id)
        .and_then(|model| model.context_window.filter(|&w| w > 0))
        .map_or(FALLBACK_AUTO_COMPACT_TOKEN_LIMIT, limit_for_window)
}

/// The auto-compaction limit for a model, honoring an optional user override.
///
/// The override can lower the trigger but not raise it past the model's
/// default limit (warned when clamped): the compaction check runs at the turn
/// boundary against the *previous* request's size, so the headroom above the
/// default is what absorbs a turn's growth — a trigger at the window itself
/// would overflow instead of compacting. A `None` model id (a client with no
/// model notion) resolves to the conservative fallback.
pub fn auto_compact_limit(model_id: Option<&str>, user_override: Option<u64>) -> u64 {
    auto_compact_limit_for(Account::active(), model_id, user_override)
}

/// Auto-compaction threshold for this client's model.
pub(crate) fn auto_compact_limit_for(
    account: Account,
    model_id: Option<&str>,
    user_override: Option<u64>,
) -> u64 {
    static CLAMP_WARNING: Once = Once::new();

    let ceiling = model_id.map_or(FALLBACK_AUTO_COMPACT_TOKEN_LIMIT, |id| {
        default_auto_compact_limit(account, id)
    });
    match user_override {
        Some(n) if n > ceiling => {
            CLAMP_WARNING.call_once(|| {
                log::warn!(
                    "sakanacode: auto-compact limit {n} exceeds the {} limit; clamped to {ceiling}",
                    model_id.map_or_else(|| "default".to_owned(), |m| format!("model {m}")),
                );
            });
            ceiling
        }
        Some(n) => n,
        None => ceiling,
    }
}

fn cache_path() -> Option<PathBuf> {
    Some(crate::project_config::global_config_dir()?.join(MODELS_CACHE_FILE))
}

/// Replace only the refreshed providers, preserving other cached lists.
fn save(path: &Path, updates: &[(&str, Vec<ModelMetadata>)]) {
    let mut file = CacheFile::read(path);
    for (id, models) in updates {
        file.replace(id, models.clone());
    }
    if let Err(e) = file.write(path) {
        log::warn!("sakanacode: can't write {}: {e}", path.display());
    }
}

/// The `models.json` layout, mirroring `providers.json`.
#[derive(Default, Deserialize, Serialize)]
struct CacheFile {
    providers: Vec<CachedProvider>,
}

#[derive(Deserialize, Serialize)]
struct CachedProvider {
    id: String,
    models: Vec<ModelMetadata>,
}

impl CacheFile {
    fn models(&self, provider: &str) -> &[ModelMetadata] {
        self.providers
            .iter()
            .find(|p| p.id == provider)
            .map_or(&[], |p| &p.models)
    }

    fn replace(&mut self, provider: &str, models: Vec<ModelMetadata>) {
        self.take(provider);
        self.providers.push(CachedProvider {
            id: provider.to_owned(),
            models,
        });
    }

    /// The file at `path`; empty when missing, and logged when malformed.
    fn read(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_else(|e| {
            log::warn!("sakanacode: ignoring {}: {e}", path.display());
            Self::default()
        })
    }

    /// Remove and return `provider`'s models.
    fn take(&mut self, provider: &str) -> Vec<ModelMetadata> {
        match self.providers.iter().position(|p| p.id == provider) {
            Some(index) => self.providers.remove(index).models,
            None => Vec::new(),
        }
    }

    /// Atomic replace, so a crash or a second app never leaves a torn file.
    fn write(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        crate::ioutils::write_atomic(path, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::constants::agent::FALLBACK_CONTEXT_WINDOW;

    fn model(id: &str) -> ModelMetadata {
        ModelMetadata {
            id: id.to_owned(),
            context_window: Some(1_000_000),
            is_representative: None,
            is_preferred: None,
            disabled: false,
        }
    }

    #[test]
    fn limit_is_the_exact_share_of_the_window() {
        assert_eq!(limit_for_window(100), 85);
        assert_eq!(limit_for_window(1_000_000), 850_000);
        assert_eq!(limit_for_window(u64::MAX), 15_679_732_462_653_118_872);
    }

    #[test]
    fn save_replaces_the_providers_list_and_keeps_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(MODELS_CACHE_FILE);
        save(
            &path,
            &[
                ("openai", vec![model("gpt")]),
                ("sakana", vec![model("fugu"), model("retired")]),
            ],
        );
        save(&path, &[("sakana", vec![model("fugu"), model("new")])]);

        let mut file = CacheFile::read(&path);
        assert_eq!(file.take("sakana"), [model("fugu"), model("new")]);
        assert_eq!(file.take("openai"), [model("gpt")]);
    }

    /// Deleting the file, or the whole config dir, while the app runs only
    /// means the next fetch recreates them.
    #[test]
    fn save_recreates_a_deleted_cache_and_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sakana").join(MODELS_CACHE_FILE);
        save(&path, &[("sakana", vec![model("fugu")])]);

        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        save(&path, &[("sakana", vec![model("fugu")])]);
        assert_eq!(CacheFile::read(&path).take("sakana"), [model("fugu")]);
    }

    #[test]
    fn missing_or_malformed_cache_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(MODELS_CACHE_FILE);
        assert!(CacheFile::read(&path).providers.is_empty());
        std::fs::write(&path, "{ not json").unwrap();
        assert!(CacheFile::read(&path).providers.is_empty());
    }

    #[test]
    fn unknown_ids_fall_back_conservatively() {
        assert!(lookup("no-such-model").is_none(), "no prefix inheritance");
        assert_eq!(
            default_auto_compact_limit(Account::active(), "no-such-model"),
            FALLBACK_AUTO_COMPACT_TOKEN_LIMIT
        );
    }

    /// Override precedence and clamping of the auto-compaction limit.
    #[test]
    fn auto_compact_limit_resolution() {
        // No override: the catalog default (or the fallback).
        assert_eq!(
            auto_compact_limit(None, None),
            FALLBACK_AUTO_COMPACT_TOKEN_LIMIT
        );

        // An override can lower the trigger, but not raise it past the
        // catalog default.
        assert_eq!(auto_compact_limit(Some("fugu"), Some(100_000)), 100_000);
        assert_eq!(
            auto_compact_limit(Some("fugu-ultra"), Some(1_000_000)),
            FALLBACK_AUTO_COMPACT_TOKEN_LIMIT
        );
        assert_eq!(
            auto_compact_limit(Some("no-such-model"), Some(500_000)),
            FALLBACK_AUTO_COMPACT_TOKEN_LIMIT
        );
        // However large the override, the resolved limit keeps headroom below
        // every cataloged window.
        for m in [
            Some("fugu"),
            Some("fugu-ultra"),
            Some("fugu-ultra-v1.1"),
            Some("fugu-max"),
            Some("fugu-ultra-v2.0"),
            None,
        ] {
            let window = m
                .and_then(lookup)
                .and_then(|meta| meta.context_window)
                .unwrap_or(FALLBACK_CONTEXT_WINDOW);
            assert!(
                auto_compact_limit(m, Some(u64::MAX)) < window,
                "{m:?}: resolved limit must stay below the window"
            );
        }
    }
}
