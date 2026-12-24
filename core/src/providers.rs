//! The process-wide provider registry. User entries extend, override or
//! disable bundled entries in `~/.sakana/providers.json`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::OnceLock;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::client::LlmError;
use crate::constants::llm_api::{DEFAULT_PROVIDER_ID, LIST_MODELS_TIMEOUT, QUERY_QUOTA_TIMEOUT};
use crate::constants::path::PROVIDERS_FILE;
use crate::credentials::{self, KeyStore};
use crate::model_catalog::ModelMetadata;

const BUNDLED_FILE: &str = include_str!("../providers.json");

#[derive(Debug)]
struct ProvidersFile {
    providers: Vec<Provider>,
    legacy_console_safe: bool,
}

impl ProvidersFile {
    fn merge(bundled: &str, user: Option<&str>) -> anyhow::Result<Self> {
        // Keep field presence until after merging. Omission inherits a bundled
        // field, whereas explicit false or an empty list replaces it.
        #[derive(Deserialize)]
        struct Entries {
            providers: Vec<serde_json::Map<String, serde_json::Value>>,
        }
        let mut entries = serde_json::from_str::<Entries>(bundled)?.providers;
        for entry in &mut entries {
            if let Some(id) = entry.get("id").and_then(serde_json::Value::as_str) {
                let key = format!("api_key_{id}");
                entry.entry("credential_key").or_insert(key.into());
            }
        }
        let mut legacy_console_safe = true;
        if let Some(user) = user {
            let overrides = serde_json::from_str::<Entries>(user)?.providers;
            anyhow::ensure!(!overrides.is_empty(), "it lists no providers");
            // Older clients used system/api_key for the first entry, even
            // when it was a third-party endpoint. Never guess who owns it.
            if let Some(url) = overrides[0].get("base_url") {
                legacy_console_safe = entries.iter().any(|entry| {
                    entry.get("id").and_then(serde_json::Value::as_str) == Some(DEFAULT_PROVIDER_ID)
                        && entry.get("base_url") == Some(url)
                });
            }
            let mut seen = BTreeSet::new();
            for mut entry in overrides {
                let id = entry
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .context("missing provider id")?
                    .to_owned();
                validate_id(&id)?;
                anyhow::ensure!(seen.insert(id.clone()), "duplicate provider id {id:?}");
                let slot = entries
                    .iter()
                    .position(|e| e.get("id").and_then(serde_json::Value::as_str) == Some(&id));
                if entry
                    .remove("disabled")
                    .map(serde_json::from_value::<bool>)
                    .transpose()?
                    .unwrap_or(false)
                {
                    if let Some(index) = slot {
                        entries.remove(index);
                    }
                    continue;
                }
                // Vault addresses are never user-configurable. Changing the
                // endpoint also drops inherited browser login, quota and env.
                entry.remove("credential_key");
                if let Some(index) = slot {
                    let base = &mut entries[index];
                    if entry.contains_key("base_url")
                        && entry.get("base_url") != base.get("base_url")
                    {
                        *base = entry;
                    } else {
                        base.extend(entry);
                    }
                } else {
                    entries.push(entry);
                }
            }
        }
        anyhow::ensure!(!entries.is_empty(), "no enabled providers");
        let mut ids = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut providers = Vec::with_capacity(entries.len());
        for entry in entries {
            let mut provider: Provider = serde_json::from_value(serde_json::Value::Object(entry))?;
            validate_id(&provider.id)?;
            anyhow::ensure!(
                ids.insert(provider.id.clone()),
                "duplicate provider id {:?}",
                provider.id
            );
            provider.prepare()?;
            if let Some(key) = &provider.credential_key {
                anyhow::ensure!(
                    !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic() && b != b'/'),
                    "invalid credential key for {:?}",
                    provider.id
                );
                anyhow::ensure!(keys.insert(key.clone()), "duplicate credential key {key:?}");
            }
            providers.push(provider);
        }
        Ok(Self {
            providers,
            legacy_console_safe,
        })
    }
}

fn validate_id(id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
            && id != "."
            && id != "..",
        "invalid provider id {id:?}"
    );
    Ok(())
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(tag = "method", rename_all = "snake_case")]
enum Login {
    #[default]
    NotSupported,
    ApiKey {
        api_key_url: Option<String>,
    },
    Sakana {
        console_url: String,
    },
}

/// Struct contains environment variable keys for overriding variables.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
struct EnvKeys {
    base_url: Option<String>,
    api_key: Option<String>,
    sakana_console_url: Option<String>,
}

/// Method for model listing
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(tag = "method", rename_all = "snake_case")]
enum ModelListOp {
    Static {
        models: Vec<String>,
    },
    ModelsApi {
        #[serde(default)]
        extra_headers: Vec<(String, String)>,
        #[serde(default)]
        required: bool,
    },
}

impl Default for ModelListOp {
    fn default() -> Self {
        Self::ModelsApi {
            extra_headers: Vec::default(),
            required: false,
        }
    }
}

/// Method for querying the user's quota.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(tag = "method", rename_all = "snake_case")]
enum QuotaMethod {
    #[default]
    Unknown,
    Sakana,
}

/// Pay-as-you-go balance, in micro-USD.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PaygUsage {
    pub available_amount_micro_usd: i64,
}

/// A usage share of a limit that resets at `reset_at`. The Sakana AI API sends
/// no reset for a period without usage yet.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TimedLimit {
    pub usage_percent: f64,
    #[serde(default)]
    pub reset_at: Option<jiff::Timestamp>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingMode {
    Subscription,
    #[serde(rename = "subscription_then_payasyougo")]
    SubscriptionThenPayg,
    #[serde(rename = "payasyougo")]
    Payg,
    PostpaidInvoice,
    #[default]
    #[serde(other)]
    Unknown,
}

/// The user's quota as the provider reports it.
///
/// Every section is optional: a provider may report only some of them, and the
/// default (all `None`) means "no quota information".
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Quota {
    #[serde(default)]
    pub billing_mode: BillingMode,
    #[serde(default)]
    pub window_usage: Option<TimedLimit>,
    #[serde(default)]
    pub weekly_usage: Option<TimedLimit>,
    #[serde(default)]
    pub pay_as_you_go: Option<PaygUsage>,
}

impl Quota {
    /// Return a quota with no known usage or balance information.
    pub fn unknown() -> Self {
        Self {
            window_usage: None,
            weekly_usage: None,
            pay_as_you_go: None,
            billing_mode: BillingMode::Unknown,
        }
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self::unknown()
    }
}

/// One `providers.json` entry.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct Provider {
    pub id: String,
    display_name: Option<String>,
    /// Present only for original bundled endpoints.
    credential_key: Option<String>,
    #[serde(skip)]
    storage_id: String,
    #[serde(default)]
    web_search: bool,
    pub base_url: String,
    /// The efforts this provider's models accept.
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
    /// Local overrides for `/models` metadata, keyed by model id.
    #[serde(default)]
    model_override: BTreeMap<String, serde_json::Value>,
    /// Definition of overridable variables.
    #[serde(default)]
    env_keys: EnvKeys,
    /// Method for model listing
    #[serde(default)]
    model_list: ModelListOp,
    /// Method for obtaining a key.
    #[serde(default)]
    login: Login,
    /// Method for querying the user's quota.
    #[serde(default)]
    quota: QuotaMethod,
}

impl Provider {
    fn prepare(&mut self) -> anyhow::Result<()> {
        // Freeze the URL and its storage key together before any client starts.
        let resolved = self.resolved_base_url();
        let url = reqwest::Url::parse(&resolved).context("invalid provider base_url")?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "invalid base_url for {:?}",
            self.id
        );
        if resolved != self.base_url
            && self
                .env_keys
                .sakana_console_url
                .as_ref()
                .and_then(|key| std::env::var(key).ok())
                .is_none_or(|s| s.trim().is_empty())
        {
            self.login = Login::NotSupported;
        }
        self.storage_id = if self.credential_key.is_some() && resolved == self.base_url {
            self.id.clone()
        } else {
            format!("{}:{:x}", self.id, Sha256::digest(resolved.as_bytes()))
        };
        self.base_url = resolved;
        self.env_keys.base_url = None;
        if let ModelListOp::Static { models } = &self.model_list {
            anyhow::ensure!(
                !models.is_empty()
                    && models.iter().all(|m| !m.trim().is_empty())
                    && self.static_models().is_some_and(|m| !m.is_empty()),
                "invalid or empty static model list for {:?}",
                self.id
            );
        }
        Ok(())
    }

    /// Whether this provider enables web search by default.
    pub fn web_search(&self) -> bool {
        self.web_search
    }

    /// Return the configured static catalog without contacting the endpoint.
    pub fn static_models(&self) -> Option<Vec<ModelMetadata>> {
        let ModelListOp::Static { models } = &self.model_list else {
            return None;
        };
        let values = models
            .iter()
            .map(|id| serde_json::json!({"id":id}))
            .collect();
        self.parse_models(values).ok()
    }

    /// Return the provider's display name, falling back to its id.
    pub fn display_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.id)
    }

    /// Return the page where a user can create a manual API key, if configured.
    pub fn api_key_url(&self) -> Option<&str> {
        match &self.login {
            Login::ApiKey { api_key_url } => api_key_url.as_deref(),
            Login::NotSupported | Login::Sakana { .. } => None,
        }
    }

    /// Whether startup needs a live model list before choosing a model.
    pub fn requires_model_discovery(&self) -> bool {
        match self.model_list {
            ModelListOp::ModelsApi { required, .. } => required,
            ModelListOp::Static { .. } => false,
        }
    }

    /// Return the name of the environment variable used for the API key.
    pub fn api_key_env(&self) -> Option<&str> {
        self.env_keys.api_key.as_deref()
    }

    /// The efforts `model_id` accepts: its own list, else the provider's.
    pub fn efforts_for(&self, model_id: &str) -> Cow<'_, [String]> {
        self.model_override
            .get(model_id)
            .and_then(|d| d.get("reasoning_efforts"))
            .and_then(|value| value.as_array())
            .map(|arr| {
                Cow::Owned(
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect(),
                )
            })
            .unwrap_or(Cow::Borrowed(&self.reasoning_efforts))
    }

    /// Resolve this provider's URL, honoring the environment variable when set.
    pub fn resolved_base_url(&self) -> String {
        self.env_keys.base_url.as_ref().map_or_else(
            || self.base_url.clone(),
            |key| {
                std::env::var(key)
                    .ok()
                    .map(|url| url.trim().to_owned())
                    .filter(|url| !url.is_empty())
                    .unwrap_or_else(|| self.base_url.clone())
            },
        )
    }

    /// Fetch this provider's models, applying local metadata overrides.
    ///
    /// An empty key sends no Authorization header. An empty model list is allowed;
    /// the caller decides whether to fall back to its default choices.
    pub async fn list_models(&self, api_key: &str) -> Result<Vec<ModelMetadata>, LlmError> {
        match &self.model_list {
            ModelListOp::Static { .. } => self
                .static_models()
                .ok_or_else(|| LlmError::Transport("invalid static model list".into())),
            ModelListOp::ModelsApi { extra_headers, .. } => {
                self.list_models_by_models_api(api_key, extra_headers).await
            }
        }
    }

    fn new_request(&self, api_key: &str, rel_path: &str) -> reqwest::RequestBuilder {
        let url = format!(
            "{}/{}",
            self.resolved_base_url().trim_end_matches('/'),
            rel_path
        );
        let mut request = reqwest::Client::new().get(&url);
        if !api_key.trim().is_empty() {
            request = request.bearer_auth(api_key);
        }
        request
    }

    async fn list_models_by_models_api(
        &self,
        api_key: &str,
        extra_headers: &[(String, String)],
    ) -> Result<Vec<ModelMetadata>, LlmError> {
        #[derive(Deserialize, Debug)]
        struct ModelsResponse {
            data: Vec<serde_json::Value>,
        }

        let mut request = self
            .new_request(api_key, "models")
            .timeout(LIST_MODELS_TIMEOUT);
        for (name, value) in extra_headers {
            request = request.header(name, value);
        }

        let response = request
            .send()
            .await
            .map_err(|e| LlmError::Transport(format!("list models: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(LlmError::from_http_status(status.as_u16(), body, None));
        }
        let parsed: ModelsResponse = response
            .json()
            .await
            .map_err(|e| LlmError::Transport(format!("list models: bad response: {e}")))?;

        self.parse_models(parsed.data)
    }

    fn parse_models(&self, data: Vec<serde_json::Value>) -> Result<Vec<ModelMetadata>, LlmError> {
        let mut models: Vec<ModelMetadata> = Vec::with_capacity(data.len());
        for mut value in data {
            let updates = value
                .get("id")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| self.model_override.get(id.trim()))
                .and_then(serde_json::Value::as_object);
            if let (Some(base), Some(updates)) = (value.as_object_mut(), updates) {
                for (key, replacement) in updates {
                    base.insert(key.clone(), replacement.clone());
                }
            }
            let model = ModelMetadata::from_json_value(value)
                .map_err(|e| LlmError::Transport(format!("list models: bad response: {e}")))?;
            if !model.id.is_empty() && !model.disabled && !models.iter().any(|m| m.id == model.id) {
                models.push(model);
            }
        }
        Ok(models)
    }

    async fn quota_by_sakana_api(&self, api_key: &str) -> Result<Quota, LlmError> {
        let request = self
            .new_request(api_key, "usage")
            .timeout(QUERY_QUOTA_TIMEOUT);
        let response = request
            .send()
            .await
            .map_err(|e| LlmError::Transport(format!("query quota: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(LlmError::from_http_status(status.as_u16(), body, None));
        }
        let quota: Quota = response
            .json()
            .await
            .map_err(|e| LlmError::Transport(format!("query quota: bad response: {e}")))?;
        Ok(quota)
    }

    /// Return the Sakana AI console URL when this provider uses Sakana AI login.
    ///
    /// This URL can be overridden by the environmental variable `SAKANA_CONSOLE_URL`.
    pub fn sakana_console_url(&self) -> Option<Cow<'_, str>> {
        if let Login::Sakana { console_url } = &self.login {
            self.env_keys.sakana_console_url.as_ref().map_or(
                Some(Cow::Borrowed(console_url.as_str())),
                |key| {
                    Some(
                        std::env::var(key)
                            .ok()
                            .map(|url| url.trim().to_owned())
                            .filter(|url| !url.is_empty())
                            .map_or_else(|| Cow::Borrowed(console_url.as_str()), Cow::Owned),
                    )
                },
            )
        } else {
            None
        }
    }

    /// Return API key from the environment variable, if configured.
    pub fn api_key_from_env(&self) -> Option<String> {
        self.api_key_env()
            .and_then(|k| std::env::var(k).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    /// Return the user's quota, as reported by this provider.
    ///
    /// Quota is informational: a provider without a quota API, and a query
    /// that fails, both report the default (unknown) quota instead of an error.
    pub async fn quota(&self, api_key: &str) -> Quota {
        match self.quota {
            QuotaMethod::Unknown => Quota::unknown(),
            QuotaMethod::Sakana => self.quota_by_sakana_api(api_key).await.unwrap_or_else(|e| {
                log::warn!("sakanacode: can't query quota: {e}");
                Quota::unknown()
            }),
        }
    }
}

static SELECTED: OnceLock<Option<Account>> = OnceLock::new();
static REGISTRY: LazyLock<anyhow::Result<ProvidersFile>> = LazyLock::new(|| {
    file_path().map_or_else(
        || ProvidersFile::merge(BUNDLED_FILE, None),
        |path| load(&path),
    )
});

/// Enabled providers in configuration order. Call [`check`] first for configuration errors.
pub fn all() -> &'static [Provider] {
    REGISTRY
        .as_ref()
        .map_or(&[], |file| file.providers.as_slice())
}

/// An enabled provider account, independent of the process's startup selection.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Account(usize);

impl Account {
    /// Enumerate all enabled accounts in configuration order.
    pub fn all() -> impl Iterator<Item = Self> {
        (0..all().len()).map(Self)
    }

    /// Return the first enabled account after [`check`] succeeds.
    pub fn default_account() -> Self {
        Self(0)
    }

    /// Find an enabled account by id without selecting it.
    pub fn by_id(id: &str) -> Option<Self> {
        Self::all().find(|account| account.id() == id)
    }

    /// Return the explicitly selected account or the default.
    pub fn active() -> Self {
        SELECTED
            .get_or_init(|| None)
            .unwrap_or_else(Self::default_account)
    }

    /// Return this account's provider.
    pub fn provider(self) -> &'static Provider {
        // Legacy core callers may read the active provider before check().
        // An invalid registry cannot select a real endpoint or vault slot.
        static UNAVAILABLE: LazyLock<Provider> = LazyLock::new(Provider::default);
        all().get(self.0).unwrap_or(&UNAVAILABLE)
    }

    /// Return the account's configured identifier.
    pub fn id(self) -> &'static str {
        &self.provider().id
    }

    /// Stable identifier for endpoint-specific preferences and sessions.
    pub fn storage_id(self) -> &'static str {
        &self.provider().storage_id
    }

    /// Whether this is the bundled Console account.
    pub fn is_console(self) -> bool {
        self.id() == DEFAULT_PROVIDER_ID
            && self.provider().credential_key.is_some()
            && self.provider().sakana_console_url().is_some()
    }

    /// Resolve this account's environment key before its saved credential.
    pub fn api_key(self) -> Option<String> {
        self.provider()
            .api_key_from_env()
            .or_else(|| self.load_api_key())
    }

    fn vault_slot(self) -> (&'static str, &'static str) {
        match &self.provider().credential_key {
            Some(key) if self.storage_id() == self.id() && self.id() != DEFAULT_PROVIDER_ID => {
                ("system", key)
            }
            _ => ("provider", self.storage_id()),
        }
    }

    fn legacy_key(self) -> Option<&'static str> {
        if self.storage_id() == DEFAULT_PROVIDER_ID
            && REGISTRY.as_ref().is_ok_and(|file| file.legacy_console_safe)
        {
            self.provider().credential_key.as_deref()
        } else {
            None
        }
    }

    /// Read this account's saved key, ignoring environment overrides.
    pub fn load_api_key(self) -> Option<String> {
        let (namespace, key) = self.vault_slot();
        credentials::get(namespace, key).or_else(|| credentials::get("system", self.legacy_key()?))
    }

    /// Save a key for this account.
    ///
    /// # Errors
    /// When the store is not writable.
    pub fn store_api_key(self, value: &str) -> anyhow::Result<KeyStore> {
        let (namespace, key) = self.vault_slot();
        credentials::set(namespace, key, value)
    }

    /// Remove this account's saved key, returning whether it existed.
    ///
    /// # Errors
    /// When the store cannot be updated.
    pub fn delete_api_key(self) -> anyhow::Result<bool> {
        let (namespace, key) = self.vault_slot();
        // Delete the fallback first so a partial logout cannot restore it.
        let legacy = self
            .legacy_key()
            .map(|old| credentials::delete("system", old))
            .transpose()?;
        Ok(credentials::delete(namespace, key)? || legacy.unwrap_or_default())
    }
}

/// Select a provider by id before the first use of the client.
///
/// # Errors
/// An invalid configuration, unknown id or a provider already in use.
pub fn select(id: &str) -> anyhow::Result<()> {
    check()?;
    let account = Account::by_id(id).with_context(|| {
        let ids = Account::all().map(Account::id).collect::<Vec<_>>();
        format!(
            "unknown provider {id:?} (expected one of {})",
            ids.join(", ")
        )
    })?;
    SELECTED
        .set(Some(account))
        .map_err(|_| anyhow::anyhow!("provider already selected"))
}

/// The explicitly selected provider, if any.
pub fn selected_id() -> Option<&'static str> {
    SELECTED.get().copied().flatten().map(Account::id)
}

/// The active provider, read once per process.
pub fn active() -> &'static Provider {
    Account::active().provider()
}

/// The API-key variables of every provider in the user's file and the bundled
/// one, so what the shell tools hide does not depend on the active provider.
pub(crate) fn api_key_envs() -> &'static [String] {
    static NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
        let user = file_path().and_then(|path| std::fs::read_to_string(path).ok());
        [Some(BUNDLED_FILE), user.as_deref()]
            .into_iter()
            .flatten()
            .flat_map(api_key_envs_in)
            .collect()
    });
    &NAMES
}

/// The API-key variables named in `text`; none when it does not parse.
fn api_key_envs_in(text: &str) -> Vec<String> {
    let Ok(file) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    file["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["env_keys"]["api_key"].as_str().map(str::to_owned))
        .collect()
}

/// Validate the merged provider registry before accessing the active provider.
///
/// # Errors
/// A malformed file, no enabled providers or an unreadable configuration.
pub fn check() -> anyhow::Result<()> {
    REGISTRY
        .as_ref()
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("{e:#}"))
}

fn file_path() -> Option<PathBuf> {
    Some(crate::project_config::global_config_dir()?.join(PROVIDERS_FILE))
}

fn load(path: &Path) -> anyhow::Result<ProvidersFile> {
    let read = || {
        let file = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        ProvidersFile::merge(BUNDLED_FILE, file.as_deref())
    };
    read().with_context(|| {
        format!(
            "can't use {} (fix or delete it, then restart)",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn parse_first_provider(text: &str) -> anyhow::Result<Provider> {
        let file = ProvidersFile::merge(text, None)?;
        Ok(file.providers.into_iter().next().unwrap())
    }

    fn provider_for(server: &MockServer) -> Provider {
        let mut provider = Account::default_account().provider().clone();
        provider.env_keys.base_url = None;
        provider.base_url = server.uri();
        provider
    }

    fn write(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        let path = dir.path().join(PROVIDERS_FILE);
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn extra_bundled_provider_needs_only_a_json_entry() {
        let config = serde_json::json!({"providers": [
            {"id": "first", "base_url": "https://first.invalid", "reasoning_efforts": []},
            {"id": "second", "base_url": "https://second.invalid", "reasoning_efforts": []},
            {
                "id": "example",
                "base_url": "https://api.example.com/v1",
                "reasoning_efforts": ["high"],
                "env_keys": {"api_key": "EXAMPLE_API_KEY"},
                "login": {"method": "api_key", "api_key_url": "https://example.com/keys"},
                "model_list": {"method": "models_api", "required": true}
            }
        ]});
        let file = ProvidersFile::merge(&config.to_string(), None).unwrap();
        let provider = &file.providers[2];
        assert_eq!(provider.display_name(), "example");
        assert_eq!(provider.credential_key.as_deref(), Some("api_key_example"));
        assert_eq!(provider.api_key_env(), Some("EXAMPLE_API_KEY"));
        assert_eq!(provider.api_key_url(), Some("https://example.com/keys"));
        assert!(provider.requires_model_discovery());
        assert!(provider.sakana_console_url().is_none());
        let default = &file.providers[0];
        assert!(!default.requires_model_discovery());
        assert!(default.api_key_url().is_none());
    }

    #[test]
    fn bundled_accounts_reject_ambiguous_ids_and_credentials() {
        assert!(ProvidersFile::merge(r#"{"providers":[]}"#, None).is_err());
        for (id, key) in [
            ("a", "other_key"),
            ("b", "api_key_a"),
            ("../bad", "other_key"),
            ("b", "bad/key"),
        ] {
            let config = serde_json::json!({"providers": [
                {"id": "a", "base_url": "https://a.invalid", "reasoning_efforts": []},
                {"id": id, "base_url": "https://b.invalid", "reasoning_efforts": [],
                 "credential_key": key}
            ]});
            assert!(
                ProvidersFile::merge(&config.to_string(), None).is_err(),
                "{config}"
            );
        }
    }

    #[cfg(not(feature = "keychain"))]
    #[test]
    fn a_custom_first_entry_quarantines_only_the_unscoped_login() {
        const CASE: &str = "SAKANACODE_TEST_LEGACY_LOGIN";
        if let Ok(step) = std::env::var(CASE) {
            check().unwrap();
            let console = Account::default_account();
            assert_eq!(console.storage_id(), DEFAULT_PROVIDER_ID);
            match step.as_str() {
                "ambiguous" => {
                    credentials::set("system", "api_key", "unknown-owner").unwrap();
                    assert_eq!(console.load_api_key(), None);
                    assert_eq!(Account::by_id("local").unwrap().load_api_key(), None);
                    assert!(!console.delete_api_key().unwrap());
                    assert!(credentials::get("system", "api_key").is_some());
                }
                "sign-in" => {
                    console.store_api_key("new-console").unwrap();
                    assert_eq!(console.load_api_key().as_deref(), Some("new-console"));
                }
                "added" => {
                    assert_eq!(console.load_api_key().as_deref(), Some("new-console"));
                    assert!(console.delete_api_key().unwrap());
                    assert_eq!(console.load_api_key(), None);
                }
                _ => unreachable!(),
            }
            return;
        }

        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        for (step, home) in [("ambiguous", &old), ("sign-in", &new), ("added", &new)] {
            if step != "sign-in" {
                write(
                    home,
                    r#"{"providers":[{"id":"local","base_url":"https://local.invalid"}]}"#,
                );
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env_clear()
                .env(CASE, step)
                .env("SAKANA_HOME", home.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{step}: {output:?}");
        }
    }

    #[cfg(not(feature = "keychain"))]
    #[test]
    fn startup_and_credentials_are_scoped_by_account() {
        // Isolate the startup OnceLock, environment and file vault from other tests.
        const CASE: &str = "SAKANACODE_TEST_ACCOUNT_CASE";
        const CODE_ID: &str = "sakana";
        const PLATFORM_ID: &str = "sakana-platform";
        let Ok(case) = std::env::var(CASE) else {
            for case in ["default", "custom", CODE_ID, PLATFORM_ID, "override", "env"] {
                let home = tempfile::tempdir().unwrap();
                match case {
                    "custom" => {
                        write(
                            &home,
                            r#"{"providers":[{"id":"custom","base_url":"https://custom.invalid","credential_key":"api_key"}]}"#,
                        );
                    }
                    "override" => {
                        write(
                            &home,
                            r#"{"providers":[{"id":"sakana","base_url":"https://custom.invalid","credential_key":"api_key"}]}"#,
                        );
                    }
                    _ => {}
                }
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", std::thread::current().name().unwrap()])
                    .env_clear()
                    .env(CASE, case)
                    .env("SAKANA_HOME", home.path());
                match case {
                    "env" => {
                        child.env("SAKANA_BASE_URL", "https://override.invalid");
                    }
                    "override" => {
                        child.env("SAKANA_API_KEY", "console-only");
                    }
                    PLATFORM_ID => {
                        child.env("SAKANA_PLATFORM_API_KEY", " platform-env ");
                    }
                    _ => {}
                }
                let output = child.output().unwrap();
                assert!(output.status.success(), "{case}: {output:?}");
                let vault = home.path().join(crate::constants::path::CREDENTIALS_FILE);
                assert!(vault.is_file(), "{case}: child did not exercise the vault");
            }
            return;
        };

        check().unwrap();
        let code = Account::default_account();
        let platform = Account::by_id(PLATFORM_ID).unwrap();
        credentials::set("system", "api_key", "individual").unwrap();
        platform.store_api_key("workspace").unwrap();
        assert_eq!(
            credentials::get("system", "api_key_sakana_platform").as_deref(),
            Some("workspace")
        );
        let selection = match case.as_str() {
            "default" | "env" | "override" => None,
            id => Some(id),
        };
        assert!(select("unknown").is_err());
        if let Some(id) = selection {
            select(id).unwrap();
        }
        assert_eq!(selected_id(), selection);
        let account = Account::active();
        assert_eq!(account.id(), selection.unwrap_or(CODE_ID));
        assert!(select(PLATFORM_ID).is_err());
        match case.as_str() {
            "custom" | "override" | "env" => {
                assert_eq!(account.api_key(), None);
                assert!(account.provider().sakana_console_url().is_none());
            }
            PLATFORM_ID => assert_eq!(account.api_key().as_deref(), Some("platform-env")),
            _ => assert_eq!(account.api_key().as_deref(), Some("individual")),
        }
        credentials::store_api_key("replacement").unwrap();
        assert_eq!(credentials::load_api_key().as_deref(), Some("replacement"));
        assert!(credentials::delete_api_key().unwrap());
        assert_eq!(account.load_api_key(), None);
        if account.storage_id() != CODE_ID {
            assert_eq!(
                credentials::get("system", "api_key").as_deref(),
                Some("individual")
            );
        }
        if account != platform {
            assert_eq!(platform.load_api_key().as_deref(), Some("workspace"));
        }
        assert_eq!(code.id(), CODE_ID);
    }

    #[test]
    fn api_key_envs_cover_every_listed_provider() {
        let listed = r#"{"providers": [
            {"id": "a", "base_url": "https://a.invalid", "reasoning_efforts": [],
             "env_keys": {"api_key": "A_API_KEY"}},
            {"id": "b", "base_url": "https://b.invalid", "reasoning_efforts": [],
             "env_keys": {"api_key": "B_API_KEY"}},
            {"id": "c", "base_url": "https://c.invalid", "reasoning_efforts": []}
        ]}"#;
        assert_eq!(api_key_envs_in(listed), ["A_API_KEY", "B_API_KEY"]);
        let bundled = api_key_envs_in(BUNDLED_FILE);
        for account in Account::all() {
            if let Some(key) = account.provider().api_key_env() {
                assert!(bundled.iter().any(|name| name == key));
            }
        }
        assert!(api_key_envs_in("{ not json").is_empty());
    }

    #[test]
    fn user_entries_merge_in_place_and_do_not_replace_the_default() {
        let config = r#"{"providers":[
            {"id":"custom","base_url":"https://custom.invalid"},
            {"id":"sakana","web_search":false},
            {"id":"sakana-platform","disabled":true}
        ]}"#;
        let file = ProvidersFile::merge(BUNDLED_FILE, Some(config)).unwrap();
        let first = &file.providers[0];
        assert_eq!(first.id, DEFAULT_PROVIDER_ID);
        assert!(!first.web_search());
        assert_eq!(first.api_key_env(), Some("SAKANA_API_KEY"));
        assert_eq!(file.providers.len(), 2);
        assert_eq!(file.providers[1].id, "custom");
        let entries = r#"{"providers":[{"id":"sakana","disabled":true}]}"#;
        let file = ProvidersFile::merge(BUNDLED_FILE, Some(entries)).unwrap();
        assert_eq!(file.providers[0].id, "sakana-platform");
        assert_eq!(
            file.providers[0].credential_key.as_deref(),
            Some("api_key_sakana_platform")
        );
    }

    #[test]
    fn changing_a_custom_endpoint_cannot_reuse_its_saved_key() {
        let first = r#"{"providers":[{"id":"custom","base_url":"https://a.invalid"}]}"#;
        let second = r#"{"providers":[{"id":"custom","base_url":"https://b.invalid"}]}"#;
        let last = |entry| {
            ProvidersFile::merge(BUNDLED_FILE, Some(entry))
                .unwrap()
                .providers
                .pop()
                .unwrap()
        };
        assert_ne!(last(first).storage_id, last(second).storage_id);
        assert_eq!(last(first).storage_id, last(first).storage_id);
    }

    #[test]
    fn invalid_user_files_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(&dir.path().join("missing.json")).is_ok());
        for invalid in [
            "{not json",
            r#"{"providers":[]}"#,
            r#"{"providers":[{"id":"sakana"},{"id":"sakana","disabled":true}]}"#,
            r#"{"providers":[{"id":"sakana","disabled":true},{"id":"sakana-platform","disabled":true}]}"#,
            r#"{"providers":[{"id":"custom"}]}"#,
            r#"{"providers":[{"id":"custom","base_url":"bogus"}]}"#,
            r#"{"providers":[{"id":"sakana","model_list":{"method":"static","models":[]}}]}"#,
            r#"{"providers":[{"id":"a/b","base_url":"https://a.test"}]}"#,
        ] {
            let path = write(&dir, invalid);
            let error = load(&path).unwrap_err();
            assert!(
                error.to_string().contains(&path.display().to_string()),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn static_models_keep_wire_ids_and_apply_metadata_without_network() {
        let file = ProvidersFile::merge(
            BUNDLED_FILE,
            Some(
                r#"{"providers":[{
            "id":"local","base_url":"http://localhost:8000/v1",
            "model_list":{"method":"static","models":["org/coder","org/coder","hidden"]},
            "model_override":{"org/coder":{"context_window":12345},"hidden":{"disabled":true}}
        }]}"#,
            ),
        )
        .unwrap();
        let p = file.providers.last().unwrap();
        assert!(!p.requires_model_discovery());
        assert!(!p.web_search());
        let models = p.list_models("").await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "org/coder");
        assert_eq!(models[0].context_window, Some(12345));
    }

    #[test]
    fn a_models_own_efforts_win_over_the_providers() {
        let provider = parse_first_provider(
            r#"{"providers": [{
                "id": "openai",
                "base_url": "https://api.openai.com/v1",
                "reasoning_efforts": ["low", "high"],
                "model_override": {"gpt-5": {"reasoning_efforts": ["minimal"]}}
            }]}"#,
        )
        .unwrap();
        assert_eq!(provider.efforts_for("gpt-5").into_owned(), vec!["minimal"]);
        assert_eq!(
            provider.efforts_for("gpt-4o").into_owned(),
            vec!["low", "high"]
        );
    }

    #[test]
    fn login_method_controls_sakana_console_url() {
        let without_login = parse_first_provider(
            r#"{"providers": [{
                "id": "openai",
                "base_url": "https://api.openai.com/v1",
                "reasoning_efforts": []
            }]}"#,
        )
        .unwrap();
        assert_eq!(without_login.sakana_console_url(), None);

        let with_sakana_login = parse_first_provider(
            r#"{"providers": [{
                "id": "sakana",
                "base_url": "https://api.sakana.ai/v1",
                "reasoning_efforts": ["high"],
                "login": {
                    "method": "sakana",
                    "console_url": "https://console.example.test"
                }
            }]}"#,
        )
        .unwrap();
        assert_eq!(
            with_sakana_login.sakana_console_url().as_deref(),
            Some("https://console.example.test")
        );
    }

    #[tokio::test]
    async fn platform_lists_workspace_ids_without_code_overrides_or_fallbacks() {
        let server = MockServer::start().await;
        let mut platform = Account::by_id("sakana-platform")
            .unwrap()
            .provider()
            .clone();
        assert_eq!(platform.env_keys.base_url, None);
        platform.base_url = format!("{}/v1", server.uri());
        for (key, response) in [
            (
                "workspace",
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": [{"id": "workspace/model"}, {"id": "fugu"}]
                })),
            ),
            (
                "empty",
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})),
            ),
            ("denied", ResponseTemplate::new(403)),
        ] {
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .and(header("authorization", format!("Bearer {key}")))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
        }

        let models = platform.list_models("workspace").await.unwrap();
        let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["workspace/model", "fugu"]);
        assert!(platform.list_models("empty").await.unwrap().is_empty());
        assert!(matches!(
            platform.list_models("denied").await,
            Err(LlmError::Http { status: 403, .. })
        ));
    }

    #[tokio::test]
    async fn lists_deduped_ids_in_order_with_bearer_auth() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("authorization", "Bearer key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "testfugu"},
                    {"id": " testfugu-ultra "},
                    {"id": "testfugu"},
                    {"id": ""},
                ]
            })))
            .mount(&server)
            .await;

        let models = provider_for(&server)
            .list_models("key")
            .await
            .expect("list");
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["testfugu", "testfugu-ultra"],
            "trimmed, deduped, ordered"
        );
    }

    #[tokio::test]
    async fn reads_metadata_and_drops_malformed_values() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("X-Sakana-Include-Model-Metadata", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "listed", "context_window": 400_000, "is_representative": true},
                    {"id": "missing"},
                    {"id": "zero", "context_window": 0},
                    {"id": "text", "context_window": "1000000", "is_representative": "yes"},
                    {"id": "float", "context_window": 1.5},
                ]
            })))
            .mount(&server)
            .await;

        let models = provider_for(&server)
            .list_models("key")
            .await
            .expect("list");
        assert_eq!(models[0].context_window, Some(400_000));
        assert_eq!(models[0].is_representative, Some(true));
        assert_eq!(models.len(), 5, "every model stays listed");
        for model in &models[1..] {
            assert_eq!(model.context_window, None, "{}", model.id);
            assert_eq!(model.is_representative, None, "{}", model.id);
        }
    }

    #[tokio::test]
    async fn applies_provider_override_without_dropping_other_models() {
        let mut provider = parse_first_provider(
            r#"{"providers": [{
            "id": "sakana", "base_url": "https://example.invalid/v1", "reasoning_efforts": [],
            "model_override": {"preferred": {"is_preferred": true}}
        }]}"#,
        )
        .unwrap();
        let server = MockServer::start().await;
        provider.base_url = server.uri();
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": " preferred ", "is_representative": false},
                    {"id": "other-model", "is_preferred": false},
                ]
            })))
            .mount(&server)
            .await;

        let models = provider.list_models("").await.expect("list");
        assert_eq!(models[0].id, "preferred");
        assert_eq!(models[0].is_representative, Some(false));
        assert_eq!(models[0].is_preferred, Some(true));
        assert_eq!(models[1].is_preferred, Some(false));
    }

    #[tokio::test]
    async fn error_status_surfaces_as_http_error_and_empty_data_is_ok() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let err = provider_for(&server).list_models("").await.unwrap_err();
        assert!(matches!(err, LlmError::Http { status: 500, .. }));

        // The caller, rather than the provider, decides what an empty offering means.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&server)
            .await;
        assert_eq!(
            provider_for(&server).list_models("").await.expect("ok"),
            Vec::<ModelMetadata>::new()
        );
    }

    #[tokio::test]
    async fn an_item_with_a_bad_id_fails_the_listing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": [{"id": 1}]})),
            )
            .mount(&server)
            .await;

        let err = provider_for(&server).list_models("").await.unwrap_err();
        assert!(matches!(&err, LlmError::Transport(m) if m.contains("bad response")));
    }

    #[test]
    fn a_usage_response_parses_with_the_ignored_fields_dropped() {
        let quota: Quota = serde_json::from_str(
            r#"{
                "billing_mode": "subscription",
                "plan": null,
                "window_seconds": 18000,
                "window_usage": {
                    "usage_percent": 10.164691041666666,
                    "reset_at": "2026-11-20T10:43:32Z"
                },
                "weekly_usage": {
                    "usage_percent": 13.250057826086955,
                    "reset_at": "2026-11-23T00:00:00Z"
                },
                "pay_as_you_go": {"available_amount_micro_usd": 0}
            }"#,
        )
        .unwrap();

        let window = quota.window_usage.expect("window usage");
        assert_eq!(window.usage_percent, 10.164691041666666);
        assert_eq!(window.reset_at, "2026-11-20T10:43:32Z".parse().ok());
        let weekly = quota.weekly_usage.expect("weekly usage");
        assert_eq!(weekly.reset_at, "2026-11-23T00:00:00Z".parse().ok());
        assert_eq!(
            quota
                .pay_as_you_go
                .map(|payg| payg.available_amount_micro_usd),
            Some(0)
        );
    }

    #[test]
    fn a_negative_payg_balance_preserves_subscription_usage() {
        let quota: Quota = serde_json::from_str(
            r#"{
                "billing_mode": "subscription",
                "window_usage": {"usage_percent": 25.0},
                "pay_as_you_go": {"available_amount_micro_usd": -10000}
            }"#,
        )
        .unwrap();

        assert_eq!(quota.window_usage.unwrap().usage_percent, 25.0);
        assert_eq!(
            quota.pay_as_you_go.unwrap().available_amount_micro_usd,
            -10_000
        );
    }

    #[test]
    fn a_limit_without_a_reset_parses() {
        let quota: Quota = serde_json::from_str(
            r#"{
                "billing_mode": "subscription",
                "window_usage": {"usage_percent": 0.0, "reset_at": null},
                "weekly_usage": {"usage_percent": 100.0, "reset_at": "2026-11-30T00:00:00Z"}
            }"#,
        )
        .unwrap();

        let window = quota.window_usage.expect("window usage");
        assert_eq!((window.usage_percent, window.reset_at), (0.0, None));
        let weekly = quota.weekly_usage.expect("weekly usage");
        assert_eq!(weekly.reset_at, "2026-11-30T00:00:00Z".parse().ok());
    }

    #[test]
    fn absent_sections_read_as_unknown() {
        let quota: Quota =
            serde_json::from_str(r#"{"window_usage": null, "weekly_usage": null}"#).unwrap();
        assert_eq!(quota, Quota::default());
    }

    #[tokio::test]
    async fn quota_comes_from_the_usage_endpoint_of_the_bundled_provider() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .and(header("authorization", "Bearer key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "billing_mode": "subscription",
                "window_usage": {
                    "usage_percent": 10.5,
                    "reset_at": "2026-11-20T10:43:32Z"
                }
            })))
            .mount(&server)
            .await;

        let quota = provider_for(&server).quota("key").await;
        assert_eq!(
            quota.window_usage.expect("window usage").usage_percent,
            10.5
        );
        assert_eq!(quota.weekly_usage, None);
    }

    #[tokio::test]
    async fn a_provider_without_a_quota_api_answers_without_a_request() {
        let provider = parse_first_provider(
            r#"{"providers": [{
                "id": "openai", "base_url": "https://example.invalid/v1", "reasoning_efforts": []
            }]}"#,
        )
        .unwrap();
        assert_eq!(provider.quota("key").await, Quota::default());

        // A failed query is likewise reported as unknown, not as an error.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        assert_eq!(provider_for(&server).quota("key").await, Quota::default());
    }
}
