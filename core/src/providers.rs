//! Select a bundled provider at startup, or use the first entry of
//! `~/.sakana/providers.json` (the bundled default when missing).
//!
//! The app never writes that file, so a change to the bundled default still
//! reaches everyone who didn't make one.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::OnceLock;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::client::LlmError;
use crate::constants::llm_api::{LIST_MODELS_TIMEOUT, QUERY_QUOTA_TIMEOUT};
use crate::constants::path::PROVIDERS_FILE;
use crate::credentials::{self, KeyStore};
use crate::model_catalog::ModelMetadata;

const BUNDLED_FILE: &str = include_str!("../providers.json");

#[derive(Deserialize)]
struct ProvidersFile {
    providers: Vec<Provider>,
}

impl ProvidersFile {
    fn bundled(text: &str) -> anyhow::Result<Self> {
        let mut file: Self = serde_json::from_str(text)?;
        anyhow::ensure!(!file.providers.is_empty(), "missing default provider");
        let mut ids = BTreeSet::new();
        let mut keys = BTreeSet::new();
        for provider in &mut file.providers {
            let id = &provider.id;
            anyhow::ensure!(
                !id.is_empty()
                    && id != "custom"
                    && id.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                    }),
                "invalid bundled provider id {id:?}"
            );
            anyhow::ensure!(ids.insert(id.as_str()), "duplicate provider id {id:?}");
            // Legacy vault slots must survive provider reordering and renames.
            let key = provider
                .credential_key
                .get_or_insert_with(|| format!("api_key_{id}"));
            anyhow::ensure!(
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic() && b != b'/'),
                "invalid credential key for {id:?}"
            );
            anyhow::ensure!(
                keys.insert(key.as_str()),
                "duplicate credential key {key:?}"
            );
        }
        Ok(file)
    }

    fn index_for(&self, id: &str) -> Option<usize> {
        self.providers.iter().position(|provider| provider.id == id)
    }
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
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Provider {
    pub id: String,
    display_name: Option<String>,
    /// Bundled providers only. User-file entries always use the legacy slot.
    credential_key: Option<String>,
    pub base_url: String,
    /// The efforts this provider's models accept.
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

        let mut models: Vec<ModelMetadata> = Vec::with_capacity(parsed.data.len());
        for mut value in parsed.data {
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

const SYSTEM_NAMESPACE: &str = "system";

// None locks in the original user-file/default resolution, not an explicit pick.
static SELECTED: OnceLock<Option<Account>> = OnceLock::new();
static CUSTOM: LazyLock<Option<Provider>> =
    LazyLock::new(|| file_path().and_then(|path| first_provider(&path).ok()));
static BUNDLED: LazyLock<ProvidersFile> =
    LazyLock::new(|| ProvidersFile::bundled(BUNDLED_FILE).expect("valid bundled providers.json"));

/// An account to use without changing the process's startup selection.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Account {
    /// A provider resolved from the bundled registry.
    #[non_exhaustive]
    Bundled(usize),
    /// The first user-file entry, even when its id matches a bundled provider.
    Custom,
}

impl Account {
    /// All bundled accounts in configuration order.
    pub fn bundled() -> impl Iterator<Item = Self> {
        (0..BUNDLED.providers.len()).map(Self::Bundled)
    }

    /// Return the first bundled account.
    pub fn default_bundled() -> Self {
        Self::Bundled(0)
    }

    /// Find a bundled account by id without selecting it.
    pub fn by_id(id: &str) -> Option<Self> {
        BUNDLED.index_for(id).map(Self::Bundled)
    }

    /// Return the selected account, user-file account or bundled default.
    pub fn active() -> Self {
        match SELECTED.get_or_init(|| None) {
            Some(account) => *account,
            None if CUSTOM.is_some() => Self::Custom,
            None => Self::default_bundled(),
        }
    }

    /// Return this account's provider, independent of the startup selection.
    ///
    /// # Panics
    /// For `Custom` without a usable user file. Use `active()` to resolve it.
    pub fn provider(self) -> &'static Provider {
        match self {
            Self::Bundled(index) => &BUNDLED.providers[index],
            Self::Custom => CUSTOM.as_ref().expect("Custom requires a user provider"),
        }
    }

    /// Return the id accepted by `select_bundled`, or None for a user file.
    pub fn bundled_id(self) -> Option<&'static str> {
        match self {
            Self::Bundled(_) => Some(&self.provider().id),
            Self::Custom => None,
        }
    }

    /// Resolve this account's environment key before its saved credential.
    pub fn api_key(self) -> Option<String> {
        self.provider()
            .api_key_from_env()
            .or_else(|| self.load_api_key())
    }

    fn system_key(self) -> &'static str {
        match self {
            // User files predate separate accounts and retain the original slot.
            Self::Custom => "api_key",
            Self::Bundled(_) => self
                .provider()
                .credential_key
                .as_deref()
                .expect("validated bundled credential key"),
        }
    }

    /// Read this account's saved key, ignoring environment overrides.
    pub fn load_api_key(self) -> Option<String> {
        credentials::get(SYSTEM_NAMESPACE, self.system_key())
    }

    /// Save a key for this account.
    ///
    /// # Errors
    /// When the store is not writable.
    pub fn store_api_key(self, key: &str) -> anyhow::Result<KeyStore> {
        credentials::set(SYSTEM_NAMESPACE, self.system_key(), key)
    }

    /// Remove this account's saved key, returning whether it existed.
    ///
    /// # Errors
    /// When the store cannot be updated.
    pub fn delete_api_key(self) -> anyhow::Result<bool> {
        credentials::delete(SYSTEM_NAMESPACE, self.system_key())
    }
}

/// Select a bundled provider by id before the first use of the client.
///
/// # Errors
/// An unknown id or a provider already in use.
pub fn select_bundled(id: &str) -> anyhow::Result<()> {
    let account = Account::by_id(id).with_context(|| {
        let ids = BUNDLED
            .providers
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>();
        format!(
            "unknown bundled provider {id:?} (expected one of {})",
            ids.join(", ")
        )
    })?;
    SELECTED
        .set(Some(account))
        .map_err(|_| anyhow::anyhow!("provider already selected"))
}

/// The explicitly selected bundled provider, if any.
pub fn selected_id() -> Option<&'static str> {
    SELECTED
        .get()
        .copied()
        .flatten()
        .and_then(Account::bundled_id)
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
    serde_json::from_str::<ProvidersFile>(text)
        .map_or_else(|_| Vec::new(), |file| file.providers)
        .into_iter()
        .filter_map(|provider| provider.env_keys.api_key)
        .collect()
}

/// Errors if `~/.sakana/providers.json` exists but can't be used. Clients stop
/// on this at startup: falling back to the bundled provider would send the
/// user's key to the wrong endpoint.
pub fn check() -> anyhow::Result<()> {
    file_path().map_or(Ok(()), |path| check_at(&path))
}

fn file_path() -> Option<PathBuf> {
    Some(crate::project_config::global_config_dir()?.join(PROVIDERS_FILE))
}

fn check_at(path: &Path) -> anyhow::Result<()> {
    if path.exists() {
        first_provider(path).with_context(|| {
            format!(
                "can't use {} (fix or delete it, then restart)",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// The first entry of the file at `path`.
fn first_provider(path: &Path) -> anyhow::Result<Provider> {
    parse_first_provider(&std::fs::read_to_string(path)?)
}

fn parse_first_provider(text: &str) -> anyhow::Result<Provider> {
    let file: ProvidersFile = serde_json::from_str(text)?;
    file.providers
        .into_iter()
        .next()
        .context("it lists no providers")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn provider_for(server: &MockServer) -> Provider {
        let mut provider = Account::default_bundled().provider().clone();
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
        let file = ProvidersFile::bundled(&config.to_string()).unwrap();
        let provider = &file.providers[file.index_for("example").unwrap()];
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
        assert!(ProvidersFile::bundled(r#"{"providers":[]}"#).is_err());
        for (id, key) in [
            ("a", "other_key"),
            ("b", "api_key_a"),
            ("custom", "other_key"),
            ("../bad", "other_key"),
            ("b", "bad/key"),
        ] {
            let config = serde_json::json!({"providers": [
                {"id": "a", "base_url": "https://a.invalid", "reasoning_efforts": []},
                {"id": id, "base_url": "https://b.invalid", "reasoning_efforts": [],
                 "credential_key": key}
            ]});
            assert!(
                ProvidersFile::bundled(&config.to_string()).is_err(),
                "{config}"
            );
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
            for case in ["default", "custom", CODE_ID, PLATFORM_ID] {
                let home = tempfile::tempdir().unwrap();
                if case != "default" {
                    write(
                        &home,
                        r#"{"providers":[{"id":"sakana-platform","base_url":"https://custom.invalid","reasoning_efforts":[],"credential_key":"api_key_sakana_platform"}]}"#,
                    );
                }
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", std::thread::current().name().unwrap()])
                    .env_clear()
                    .env(CASE, case)
                    .env("SAKANA_HOME", home.path())
                    .env("SAKANA_BASE_URL", "https://code.invalid")
                    .env("SAKANA_API_KEY", "code-env");
                if case == PLATFORM_ID {
                    child.env("SAKANA_PLATFORM_API_KEY", " platform-env ");
                }
                let output = child.output().unwrap();
                assert!(output.status.success(), "{case}: {output:?}");
                let vault = home.path().join(crate::constants::path::CREDENTIALS_FILE);
                assert!(vault.is_file(), "{case}: child did not exercise the vault");
            }
            return;
        };

        let code = Account::default_bundled();
        let platform = Account::by_id(PLATFORM_ID).unwrap();
        let (selection, expected) = match case.as_str() {
            "default" => (None, code),
            "custom" => (None, Account::Custom),
            CODE_ID => (Some(CODE_ID), code),
            PLATFORM_ID => (Some(PLATFORM_ID), platform),
            _ => panic!("unexpected account case"),
        };
        assert!(select_bundled("unknown").is_err());
        if let Some(id) = selection {
            select_bundled(id).unwrap();
        }
        assert_eq!(Account::active(), expected);
        assert_eq!(selected_id(), selection);
        assert!(select_bundled(PLATFORM_ID).is_err());
        assert_eq!(code.provider().resolved_base_url(), "https://code.invalid");
        assert_eq!(
            platform.provider().resolved_base_url(),
            "https://api.platform.sakana.ai/v1"
        );

        code.store_api_key("individual").unwrap();
        assert_eq!(code.api_key().as_deref(), Some("code-env"));
        assert_eq!(
            credentials::get("system", "api_key").as_deref(),
            Some("individual")
        );
        if expected == Account::Custom {
            assert_eq!(active().base_url, "https://custom.invalid");
            assert_eq!(expected.bundled_id(), None);
            assert_eq!(expected.api_key().as_deref(), Some("individual"));
        }
        let platform_env = (expected == platform).then_some("platform-env");
        assert_eq!(platform.api_key().as_deref(), platform_env);
        platform.store_api_key("workspace").unwrap();
        assert_eq!(
            credentials::get("system", "api_key_sakana_platform").as_deref(),
            Some("workspace")
        );
        assert_eq!(
            platform.api_key().as_deref(),
            platform_env.or(Some("workspace"))
        );
        assert_eq!(Account::active(), expected);
        credentials::store_api_key("replacement").unwrap();
        assert_eq!(credentials::load_api_key().as_deref(), Some("replacement"));
        assert!(credentials::delete_api_key().unwrap());
        assert_eq!(expected.load_api_key(), None);
        if expected == platform {
            assert_eq!(code.load_api_key().as_deref(), Some("individual"));
        } else {
            assert_eq!(platform.load_api_key().as_deref(), Some("workspace"));
        }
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
        for account in Account::bundled() {
            if let Some(key) = account.provider().api_key_env() {
                assert!(bundled.iter().any(|name| name == key));
            }
        }
        assert!(api_key_envs_in("{ not json").is_empty());
    }

    #[test]
    fn first_entry_wins_and_bad_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(first_provider(&dir.path().join("missing.json")).is_err());
        assert!(first_provider(&write(&dir, "{ not json")).is_err());
        assert!(first_provider(&write(&dir, r#"{"providers": []}"#)).is_err());
        let no_efforts =
            r#"{"providers": [{"id": "openai", "base_url": "https://api.openai.com/v1"}]}"#;
        assert!(first_provider(&write(&dir, no_efforts)).is_err());

        let path = write(
            &dir,
            r#"{"providers": [
                {"id": "openai", "base_url": "https://api.openai.com/v1", "reasoning_efforts": []},
                {"id": "sakana", "base_url": "https://api.sakana.ai/v1", "reasoning_efforts": ["high"]}
            ]}"#,
        );
        let provider = first_provider(&path).unwrap();
        assert_eq!(provider.id, "openai");
        assert_eq!(provider.base_url, "https://api.openai.com/v1");
        assert!(provider.reasoning_efforts.is_empty());
    }

    #[test]
    fn check_allows_a_missing_file_and_names_a_bad_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check_at(&dir.path().join("missing.json")).is_ok());

        let path = write(&dir, "{ not json");
        let message = format!("{:#}", check_at(&path).unwrap_err());
        assert!(message.contains(&path.display().to_string()), "{message}");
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
