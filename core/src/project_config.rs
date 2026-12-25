//! Sakana Code runtime config is split by scope.
//!
//! Middleware implementations are discovered in the OS config directory's
//! `ai.sakana.sakanacode/wasm_middleware` subdirectory. The user-level
//! `$SAKANA_HOME/config.toml` (default `~/.sakana/config.toml`) stores
//! global settings; `[runtime.middleware]` manifest paths are no longer
//! loaded.
//!
//! A workspace's `<workspace>/.sakana/config.toml` only controls activation.
//! Omitted module ids are enabled, so project configuration is opt-out:
//!
//! ```toml
//! [runtime.middleware_activation]
//! enabled = true
//!
//! [runtime.middleware_activation.modules]
//! "@std/agents-md-loader" = false
//! ```
//!
//! Both locations use `[runtime.<section>]` tables so unrelated subsystems can
//! share the document. Saving one section preserves its siblings.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::pathutils::resolve_relative;

/// The per-workspace config path: `<cwd>/.sakana/config.toml`.
pub fn project_config_path(cwd: &Path) -> PathBuf {
    cwd.join(".sakana").join("config.toml")
}

/// Project-local middleware activation.
#[derive(Debug, Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct MiddlewareActivation {
    /// Global switch. `false` loads nothing.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, rename = "modules")]
    pub module_activation_flags: BTreeMap<String, bool>,
}

/// Which services each module's connected account was actually granted.
///
/// Stored in the user config as `[runtime.tool_service_grants]`, written by
/// the host when a connect succeeds and cleared on disconnect. Comparing this
/// against [`ToolServiceActivation`] is how a UI can tell "enabled but the
/// account was never asked for it" from "granted".
#[derive(Debug, Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolServiceGrants {
    /// module id -> service ids covered by the current connection.
    #[serde(default, flatten)]
    pub modules: BTreeMap<String, Vec<String>>,
}

impl ToolServiceGrants {
    /// Load from `path`; a missing file or section reads as empty, not an error.
    ///
    /// # Errors
    /// When the file exists but cannot be parsed.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Ok(load_runtime_section(path, "tool_service_grants")?.unwrap_or_default())
    }

    /// Persist to `path`, leaving every sibling section untouched.
    ///
    /// # Errors
    /// When the file cannot be read or written.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        save_runtime_section(path, "tool_service_grants", self)
    }

    /// Load from the global config; unreadable reads as default with a log.
    #[must_use]
    pub fn load_global() -> Self {
        load_global_or_default("tool service grants", Self::load)
    }
}

/// Load a runtime config section from the global config, defaulting on a
/// missing path and warning (never failing, never silent) on a malformed
/// file — the shared policy of every `load_global`.
fn load_global_or_default<T: Default>(
    what: &str,
    load: impl FnOnce(&Path) -> Result<T, ConfigError>,
) -> T {
    global_config_path().map_or_else(T::default, |path| {
        load(&path).unwrap_or_else(|error| {
            log::warn!("{what} config {}: {error}; using defaults", path.display());
            T::default()
        })
    })
}

/// Which tool-module services the user has turned on.
///
/// Stored in the user config as `[runtime.tool_services]`. A module absent
/// from the map uses its manifest defaults, so a newly installed module works
/// without any config at all.
#[derive(Debug, Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolServiceActivation {
    /// module id -> (service id -> enabled).
    #[serde(default, flatten)]
    pub modules: BTreeMap<String, BTreeMap<String, bool>>,
}

impl ToolServiceActivation {
    /// Load from `path`; a missing file or section reads as empty, not an error.
    ///
    /// # Errors
    /// When the file exists but cannot be parsed.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Ok(load_runtime_section(path, "tool_services")?.unwrap_or_default())
    }

    /// Persist to `path`, leaving every sibling section untouched.
    ///
    /// # Errors
    /// When the file cannot be read or written.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        save_runtime_section(path, "tool_services", self)
    }

    /// Load from the global config; unreadable reads as default with a log,
    /// mirroring [`ToolActivation::load_global`].
    #[must_use]
    pub fn load_global() -> Self {
        load_global_or_default("tool services", Self::load)
    }

    /// Enabled services for `module`, falling back to `defaults` when the user
    /// has never expressed a preference for it.
    #[must_use]
    pub fn enabled_for(
        &self,
        module: &str,
        defaults: &std::collections::BTreeSet<String>,
    ) -> std::collections::BTreeSet<String> {
        self.modules.get(module).map_or_else(
            || defaults.clone(),
            |flags| {
                let mut on: std::collections::BTreeSet<String> = defaults.clone();
                for (id, enabled) in flags {
                    if *enabled {
                        on.insert(id.clone());
                    } else {
                        on.remove(id);
                    }
                }
                on
            },
        )
    }

    /// Record an explicit choice for one service.
    pub fn set(&mut self, module: &str, service: &str, enabled: bool) {
        self.modules
            .entry(module.to_owned())
            .or_default()
            .insert(service.to_owned(), enabled);
    }
}

/// Legacy middleware manifest list retained for reading older config files.
///
/// The runtime no longer loads manifests from this section.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct UserMiddlewareConfig {
    #[serde(default)]
    pub manifests: Vec<PathBuf>,
}

/// Process-wide wasm tool installations stored in the user config.
///
/// Tools installed before this section existed are still found by the legacy
/// directory scan.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct UserWasmToolsConfig {
    #[serde(default)]
    pub manifests: Vec<PathBuf>,
}

/// TOML-compatible user overrides for manifest `[parameters]`, keyed by
/// middleware module id or a host-qualified UI module id. Defaults remain in
/// the installed manifest; this table is merged over them.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ComponentParametersConfig {
    #[serde(default)]
    pub components: BTreeMap<String, BTreeMap<String, toml::Value>>,
}

impl ComponentParametersConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Ok(load_runtime_section(path, "component_parameters")?.unwrap_or_default())
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        save_runtime_section(path, "component_parameters", self)
    }

    pub fn get(&self, component: &str) -> Option<&BTreeMap<String, toml::Value>> {
        self.components.get(component)
    }

    pub fn set(&mut self, component: String, parameters: BTreeMap<String, toml::Value>) {
        self.components.insert(component, parameters);
    }

    pub fn reset(&mut self, component: &str) {
        self.components.remove(component);
    }
}

/// `[runtime.context]` in the user config: context-budget overrides shared by
/// every surface (GUI and CLI read the same file).
///
/// ```toml
/// [runtime.context]
/// auto_compact_tokens = 272000
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ContextConfig {
    /// Context size at which auto-compaction triggers. Unset means "derive
    /// from the model catalog". Read-only from sakanacode's side: the file is
    /// hand-authored.
    #[serde(default)]
    pub auto_compact_tokens: Option<u64>,
}

impl ContextConfig {
    /// Load from the user config path. Missing file or section is not an
    /// error; both mean "no override".
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Ok(load_runtime_section(path, "context")?.unwrap_or_default())
    }
}

/// Tool gating: enable or disable tool modules by id.
///
/// `[runtime.tool_activation]` in the user config, mirroring
/// `[runtime.middleware_activation]`. It only records explicit overrides; an
/// omitted id keeps the module's own default (see `tools::builtins::modules`
/// for builtins; wasm modules default on), so a dangerous module can ship
/// default-off under the same knob:
///
/// ```toml
/// [runtime.tool_activation.modules]
/// "@std/continue" = false
/// ```
///
/// This is a value, not a global: callers load it (usually via
/// [`ToolActivation::load_global`]) and hand it to the agent, which filters
/// the shared tool registry with it. Tests and hosts can thus construct an
/// agent with an explicit activation instead of whatever the config file on
/// disk says.
#[derive(Debug, Clone, Default, Deserialize, Serialize, Eq, PartialEq)]
pub struct ToolActivation {
    #[serde(default, rename = "modules")]
    pub module_activation_flags: BTreeMap<String, bool>,
    /// Tools turned off for one agent regardless of their module
    ///
    /// E.g. a sub-agent is not allowed to spawn further sub-agents.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    disabled_tools: BTreeSet<String>,
}

impl ToolActivation {
    /// Load from the user config path. Missing file or section means "no
    /// overrides" — every module keeps its default.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Ok(load_runtime_section(path, "tool_activation")?.unwrap_or_default())
    }

    /// Load from the user-level config, the way the default agent does.
    ///
    /// Nonfatal by design — the registry is built at startup and a typo must
    /// not take the app down — but never silent: a malformed or unreadable
    /// file warns with the path and error, then falls back to defaults (the
    /// same policy as the middleware activation config). Under `cfg(test)`
    /// there is no global config dir, so tests always get the defaults.
    pub fn load_global() -> Self {
        load_global_or_default("tool activation", Self::load)
    }

    /// Write this section back to `path`, leaving sibling sections untouched.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        save_runtime_section(path, "tool_activation", self)
    }

    /// Whether module `id` is enabled: the explicit override if present, else
    /// the module's own default.
    pub fn module_enabled(&self, id: &str, default_enabled: bool) -> bool {
        self.module_activation_flags
            .get(id)
            .copied()
            .unwrap_or(default_enabled)
    }

    /// Record an explicit override for `id`. Returns whether anything changed.
    pub fn set_module_enabled(&mut self, id: String, enabled: bool) -> bool {
        self.module_activation_flags.insert(id, enabled) != Some(enabled)
    }

    /// Turn off the tool named `name`, whatever its module's activation.
    pub(crate) fn disable_tool(&mut self, name: &str) {
        self.disabled_tools.insert(name.to_owned());
    }

    /// Whether the tool named `name` was turned off by [`Self::disable_tool`].
    pub(crate) fn tool_disabled(&self, name: &str) -> bool {
        self.disabled_tools.contains(name)
    }
}

impl Default for MiddlewareActivation {
    fn default() -> Self {
        Self {
            enabled: true,
            module_activation_flags: BTreeMap::new(),
        }
    }
}

/// Get the user-level sakanacode directory.
///
/// Uses `$SAKANA_HOME`, defaulting to `~/.sakana`.
///
/// A crate test that has not redirected `$SAKANA_HOME` gets `None`, so it can
/// never reach the developer's installed middleware or credentials. Setting
/// the variable is the sanctioned way to opt a test into a scratch directory.
pub fn global_config_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("SAKANA_HOME") {
        return Some(PathBuf::from(dir));
    }
    if cfg!(test) {
        return None;
    }
    Some(std::env::home_dir()?.join(".sakana"))
}

/// The user-level config path, shared by every workspace. Relative manifests in
/// it resolve against [`global_config_dir`].
pub fn global_config_path() -> Option<PathBuf> {
    Some(global_config_dir()?.join("config.toml"))
}

/// Get the copy-only middleware installation directory in the OS config dir.
///
/// Each direct child may contain a `manifest.toml`. Crate tests use a
/// process-specific temporary root instead of scanning real user installs.
pub fn wasm_middleware_dir() -> PathBuf {
    let config_dir = if cfg!(test) {
        std::env::temp_dir().join(format!("sakanacode-core-test-{}", std::process::id()))
    } else {
        dirs::config_dir().unwrap_or_else(|| {
            dirs::home_dir().unwrap_or_else(|| {
                std::env::current_dir().expect("cannot access the current directory.")
            })
        })
    };
    config_dir.join("ai.sakana.sakanacode/wasm_middleware")
}

impl MiddlewareActivation {
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        Ok(runtime_section_from_toml(text, "middleware_activation")?.unwrap_or_default())
    }

    /// Load from a config file path. A missing file is *not* an error; it uses
    /// the enabled middleware defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Ok(load_runtime_section(path, "middleware_activation")?.unwrap_or_default())
    }

    pub const fn is_active(&self) -> bool {
        self.enabled
    }

    pub fn set_module_enabled(&mut self, id: String, enabled: bool) -> bool {
        let changed = self.module_activation_flags.insert(id, enabled) != Some(enabled);
        if enabled {
            self.enabled = true;
        }
        changed
    }

    /// Middleware is enabled unless the project explicitly disables its id.
    pub fn module_enabled(&self, id: &str) -> bool {
        self.module_activation_flags
            .get(id)
            .copied()
            .unwrap_or(true)
    }

    /// Write this section back to `path`, leaving sibling sections untouched.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        save_runtime_section(path, "middleware_activation", self)
    }
}

impl UserMiddlewareConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Ok(load_runtime_section(path, "middleware")?.unwrap_or_default())
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        save_runtime_section(path, "middleware", self)
    }

    pub fn resolved_manifests(&self, base_dir: &Path) -> Vec<PathBuf> {
        self.manifests
            .iter()
            .map(|manifest| resolve_manifest_path(base_dir, manifest))
            .collect()
    }

    pub fn add(&mut self, manifest: PathBuf) -> bool {
        if self.manifests.contains(&manifest) {
            return false;
        }
        self.manifests.push(manifest);
        true
    }

    pub fn remove(&mut self, manifest: &Path) -> bool {
        let before = self.manifests.len();
        self.manifests.retain(|candidate| candidate != manifest);
        self.manifests.len() != before
    }
}

impl UserWasmToolsConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Ok(load_runtime_section(path, "wasm_tools")?.unwrap_or_default())
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        save_runtime_section(path, "wasm_tools", self)
    }

    pub fn resolved_manifests(&self, base_dir: &Path) -> Vec<PathBuf> {
        self.manifests
            .iter()
            .map(|manifest| resolve_manifest_path(base_dir, manifest))
            .collect()
    }

    pub fn add(&mut self, manifest: PathBuf) -> bool {
        if self.manifests.contains(&manifest) {
            return false;
        }
        self.manifests.push(manifest);
        true
    }

    pub fn remove(&mut self, manifest: &Path) -> bool {
        let before = self.manifests.len();
        self.manifests.retain(|candidate| candidate != manifest);
        self.manifests.len() != before
    }
}

/// Why config loading failed (parse vs. unreadable file). A *missing* file is
/// not an error; see [`MiddlewareActivation::load`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Parse(String),
    Io(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "config parse error: {e}"),
            Self::Io(e) => write!(f, "config io error: {e}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Parse `[runtime.<key>]` out of a TOML document into a caller-defined type.
///
/// `Ok(None)` when the document has no such table. The rest of the document is
/// never interpreted, so any layer can keep its own section here.
pub fn runtime_section_from_toml<T: serde::de::DeserializeOwned>(
    text: &str,
    key: &str,
) -> Result<Option<T>, ConfigError> {
    let root: toml::Table = toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
    take_runtime_section(root, key)
}

/// Read `[runtime.<key>]` from a config file. A missing file reads as a
/// missing section, *not* an error.
pub fn load_runtime_section<T: serde::de::DeserializeOwned>(
    path: &Path,
    key: &str,
) -> Result<Option<T>, ConfigError> {
    take_runtime_section(read_root_table(path)?, key)
}

/// Write `[runtime.<key>]` back to `path`, preserving every sibling key in the
/// document — including sections this crate knows nothing about.
pub fn save_runtime_section<T: Serialize>(
    path: &Path,
    key: &str,
    value: &T,
) -> Result<(), ConfigError> {
    let value = toml::Value::try_from(value).map_err(|e| ConfigError::Parse(e.to_string()))?;
    let mut root = read_root_table(path)?;
    let runtime = root
        .entry("runtime")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(runtime) = runtime else {
        return Err(ConfigError::Parse(
            "config key \"runtime\" is not a table".to_owned(),
        ));
    };
    runtime.insert(key.to_owned(), value);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ConfigError::Io(e.to_string()))?;
    }
    let text = toml::to_string_pretty(&root).map_err(|e| ConfigError::Parse(e.to_string()))?;
    std::fs::write(path, text).map_err(|e| ConfigError::Io(e.to_string()))
}

/// Resolve a config-relative manifest path against `base_dir`; absolute paths
/// pass through.
pub fn resolve_manifest_path(base_dir: &Path, manifest: &Path) -> PathBuf {
    resolve_relative(base_dir, manifest)
}

/// The whole document as one table; a missing file is an empty document.
fn read_root_table(path: &Path) -> Result<toml::Table, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| ConfigError::Parse(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(ConfigError::Io(e.to_string())),
    }
}

fn take_runtime_section<T: serde::de::DeserializeOwned>(
    mut root: toml::Table,
    key: &str,
) -> Result<Option<T>, ConfigError> {
    let Some(toml::Value::Table(mut runtime)) = root.remove("runtime") else {
        return Ok(None);
    };
    let Some(section) = runtime.remove(key) else {
        return Ok(None);
    };
    section
        .try_into()
        .map(Some)
        .map_err(|e| ConfigError::Parse(e.to_string()))
}

const fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn middleware_directory_uses_isolated_config_root_in_tests() {
        let directory = wasm_middleware_dir();
        assert!(directory.starts_with(
            std::env::temp_dir().join(format!("sakanacode-core-test-{}", std::process::id()))
        ));
        assert!(directory.ends_with("ai.sakana.sakanacode/wasm_middleware"));
    }

    #[test]
    fn middleware_config_contains_only_activation() {
        let config = MiddlewareActivation::from_toml(
            r#"
[runtime.middleware_activation]
enabled = true

[runtime.middleware_activation.modules]
"@std/agents-md-loader" = false
"@std/skills-loader" = true
"#,
        )
        .unwrap();

        assert!(config.enabled);
        assert!(!config.module_enabled("@std/agents-md-loader"));
        assert!(config.module_enabled("@std/skills-loader"));
        assert!(config.module_enabled("@std/base-system-prompt"));
    }

    #[test]
    fn save_preserves_other_runtime_sections() {
        let dir = std::env::temp_dir().join(format!("sakanacode-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[runtime.ui_plugins]\nenabled = false\n").unwrap();

        let mut config = MiddlewareActivation::default();
        config.set_module_enabled("@std/agents-md-loader".into(), false);
        config.save(&path).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[runtime.middleware_activation.modules]"));
        assert!(text.contains("[runtime.ui_plugins]"));
        assert!(!MiddlewareActivation::load(&path)
            .unwrap()
            .module_enabled("@std/agents-md-loader"));
    }

    #[test]
    fn user_middleware_round_trips_installations_and_resolves_relative_paths() {
        let dir = std::env::temp_dir().join(format!(
            "sakanacode-user-middleware-config-{}",
            std::process::id()
        ));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_file(&path);

        let mut config = UserMiddlewareConfig::default();
        assert!(config.add(PathBuf::from("./middleware/example.toml")));
        assert!(!config.add(PathBuf::from("./middleware/example.toml")));
        config.save(&path).unwrap();

        let loaded = UserMiddlewareConfig::load(&path).unwrap();
        assert_eq!(loaded.manifests, config.manifests);
        assert_eq!(
            loaded.resolved_manifests(&dir),
            vec![dir.join("./middleware/example.toml")]
        );
        assert!(config.remove(Path::new("./middleware/example.toml")));
        assert!(config.manifests.is_empty());
    }

    #[test]
    fn saving_the_wasm_tool_section_keeps_the_middleware_section() {
        let dir =
            std::env::temp_dir().join(format!("sakanacode-user-wasm-tools-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_file(&path);

        let mut middleware = UserMiddlewareConfig::default();
        middleware.add(PathBuf::from("./middleware/example.toml"));
        middleware.save(&path).unwrap();

        let mut tools = UserWasmToolsConfig::default();
        tools.add(PathBuf::from("./tools/weather/manifest.toml"));
        tools.save(&path).unwrap();

        assert_eq!(
            UserWasmToolsConfig::load(&path)
                .unwrap()
                .resolved_manifests(&dir),
            vec![dir.join("./tools/weather/manifest.toml")]
        );
        assert_eq!(
            UserMiddlewareConfig::load(&path).unwrap().manifests.len(),
            1
        );
    }

    #[test]
    fn component_parameters_round_trip_without_touching_siblings() {
        let dir = std::env::temp_dir().join(format!(
            "sakanacode-component-parameters-{}",
            std::process::id()
        ));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_file(&path);
        let mut config = ComponentParametersConfig::default();
        config.set(
            "@test/example".into(),
            BTreeMap::from([("enabled".into(), toml::Value::Boolean(true))]),
        );
        config.save(&path).unwrap();
        let loaded = ComponentParametersConfig::load(&path).unwrap();
        assert_eq!(loaded.get("@test/example"), config.get("@test/example"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
