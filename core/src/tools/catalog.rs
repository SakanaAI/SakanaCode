//! The tools catalog: every tool module the agent could load, as one uniform
//! list — the read model behind a "Tools" settings screen or `sakanacode tools`.
//!
//! Native builtins (`tools::builtins`) and wasm modules (`tools::wasm`) look
//! the same here: id, name, description, activation, and the tool names the
//! module contributes. Nothing in the UI needs to know which is which beyond
//! [`ToolModuleKind`], and a module never needs UI code of its own — a wasm
//! module's card comes entirely from its manifest.
//!
//! Building the catalog is cheap and side-effect free: builtins list their
//! tools directly, and wasm modules are read from their manifests without
//! compiling a component. A wasm module whose manifest
//! fails to load is still listed, with the error, so a typo shows up on the
//! screen instead of only in a log.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::builtins::BUILTIN_MODULES;
use super::wasm::{
    discover_wasm_tool_modules, enabled_services, granted_services, DiscoveredWasmToolModule,
    WasmToolAuthInput, WasmToolManifest,
};
use crate::project_config::ToolActivation;
use crate::wasm_runtime::WasmManifest;

/// How a tool module runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ToolModuleKind {
    /// Compiled into core; full process rights.
    Native,
    /// A wasm component loaded from a manifest; sandboxed.
    Wasm,
}

/// One credential requirement a module declares.
///
/// Reduced to what a settings screen needs: which flows exist, not how they
/// work. The host only routes to the module's own tools; it never interprets
/// the credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ToolModuleAuth {
    /// Logical credential source, e.g. `google-workspace`.
    pub provider: String,
    /// `oauth2` or `api_key`.
    pub kind: String,
    /// Access the module will request across its enabled services.
    pub scopes: Vec<String>,
    pub can_connect: bool,
    pub can_disconnect: bool,
    pub can_check_status: bool,
    /// Fields to ask for before connecting; empty when Connect needs none.
    pub inputs: Vec<WasmToolAuthInput>,
}

/// One independently switchable surface of a module's account.
///
/// Drive and Docs of a single Google Workspace login, say. A module that
/// exposes everything at once declares none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ToolModuleService {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Access this surface alone needs.
    pub scopes: Vec<String>,
    pub enabled: bool,
    /// Whether the module's current connection covers this surface. `false`
    /// with `enabled` means the account must be reconnected to grant it.
    pub granted: bool,
    /// Product this surface belongs to; a UI merges same-product services
    /// into one row with an access-level control. Absent means a flat toggle.
    pub product: Option<String>,
    /// `read` or `write` — the surface's position in that level control.
    pub access: Option<String>,
}

/// One OS permission a module's sidecar helper needs.
///
/// Declared in the manifest, so a settings screen can render the rows before
/// the helper runs; live grant state comes from
/// `ToolAuthReport::granted_scopes`, matched by `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ToolModuleSidecarPermission {
    /// Stable id the helper reports back when granted, e.g. `screen_recording`.
    pub id: String,
    pub name: String,
    pub description: String,
}

/// What an auth action reported, reduced to what a UI acts on.
///
/// One boolean for state, the module's own words for people. Facts a module
/// did not report stay `None` (a legacy prose-only module), never guessed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields = nullable)]
pub struct ToolAuthReport {
    pub connected: Option<bool>,
    /// Provider scopes — or, for a sidecar module, granted OS permission ids —
    /// the module reported holding. `None` when it reported none.
    pub granted_scopes: Option<Vec<String>>,
    pub detail: String,
    /// Whatever else the module reported for the host, passed through.
    #[ts(type = "Record<string, unknown> | null")]
    pub data: Option<serde_json::Value>,
}

/// One tool module as the catalog sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, optional_fields = nullable)]
pub struct ToolModuleInfo {
    /// Stable id: `@std/…` for builtins, the manifest `name` for wasm modules.
    pub id: String,
    /// Human-facing name; a settings card leads with this.
    pub name: String,
    pub description: String,
    pub kind: ToolModuleKind,
    /// The manifest's `trust` for wasm modules; `"native-process"` for builtins.
    pub trust: Option<String>,
    /// Activation when the config says nothing about this id.
    pub default_enabled: bool,
    /// Activation as resolved against the given [`ToolActivation`].
    pub enabled: bool,
    /// Names of the tools this module registers when enabled.
    pub tools: Vec<String>,
    /// Manifest path for wasm modules; `None` for builtins.
    pub source: Option<String>,
    /// Why this module cannot load, when its manifest failed to parse. Such a
    /// module is never enabled and registers nothing.
    pub error: Option<String>,
    /// Credential requirements; empty when the module needs none.
    pub auth: Vec<ToolModuleAuth>,
    /// Switchable surfaces; empty when the module exposes everything at once.
    pub services: Vec<ToolModuleService>,
    /// OS permissions the module's sidecar helper needs; empty for modules
    /// without a sidecar.
    pub sidecar_permissions: Vec<ToolModuleSidecarPermission>,
    /// Where the sidecar helper binary was found; `None` without a sidecar or
    /// when the helper is missing. Permission setup has the user drag it into
    /// System Settings.
    pub sidecar_path: Option<String>,
    /// The manifest's `[host]` table, untouched: configuration for the host
    /// application (an attachment provider's hooks, say). Empty for builtins.
    #[ts(type = "Record<string, unknown>")]
    pub host: serde_json::Map<String, serde_json::Value>,
}

/// Every tool module, builtins first (in registration order) then wasm
/// modules (in discovery order), resolved against `activation`.
pub fn tool_modules(activation: &ToolActivation) -> Vec<ToolModuleInfo> {
    let mut out = Vec::new();

    for module in BUILTIN_MODULES {
        let spec = module.spec();
        out.push(ToolModuleInfo {
            id: spec.id().to_owned(),
            name: spec.name().to_owned(),
            description: spec.description().to_owned(),
            kind: ToolModuleKind::Native,
            trust: Some("native-process".to_owned()),
            default_enabled: spec.default_enabled(),
            enabled: activation.module_enabled(spec.id(), spec.default_enabled()),
            // The same list the registry registers, so the two cannot drift.
            tools: module
                .tools()
                .iter()
                .map(|(tool, _, _)| tool.name().to_owned())
                .collect(),
            source: None,
            error: None,
            auth: Vec::new(),
            services: Vec::new(),
            sidecar_permissions: Vec::new(),
            sidecar_path: None,
            host: serde_json::Map::new(),
        });
    }

    // Embedded tool modules (compiled into sakanacode-core), listed like disk
    // modules but with no manifest path. A broken embedded manifest is a
    // build defect; it is skipped with a warning rather than shown as
    // installable.
    for embedded in crate::std_modules::TOOLS {
        match WasmToolManifest::from_toml_str(embedded.manifest_toml) {
            Ok(manifest) => out.push(wasm_manifest_info(manifest, None, activation)),
            Err(e) => log::warn!("embedded tool module manifest: {e:#}"),
        }
    }

    for discovered in discover_wasm_tool_modules() {
        out.push(wasm_module_info(discovered, activation));
    }

    out
}

/// One discovered wasm module as a catalog row.
///
/// A module whose manifest failed to parse is still listed — with the error
/// and nothing enabled — so a typo shows up on the screen instead of only in
/// a log line.
fn wasm_module_info(
    discovered: DiscoveredWasmToolModule,
    activation: &ToolActivation,
) -> ToolModuleInfo {
    let source = Some(discovered.manifest_path.display().to_string());
    let manifest = match discovered.manifest {
        Ok(manifest) => manifest,
        Err(error) => {
            return ToolModuleInfo {
                // No manifest means no id; the path is the only stable handle.
                id: discovered.manifest_path.display().to_string(),
                name: discovered
                    .manifest_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map_or_else(
                        || discovered.manifest_path.display().to_string(),
                        |n| n.to_string_lossy().into_owned(),
                    ),
                description: String::new(),
                kind: ToolModuleKind::Wasm,
                trust: None,
                default_enabled: true,
                enabled: false,
                tools: Vec::new(),
                source,
                error: Some(error),
                auth: Vec::new(),
                services: Vec::new(),
                sidecar_permissions: Vec::new(),
                sidecar_path: None,
                host: serde_json::Map::new(),
            };
        }
    };

    wasm_manifest_info(manifest, source, activation)
}

/// The catalog row for one parsed wasm manifest; `source` is its path on
/// disk, or `None` for a module embedded in the binary.
fn wasm_manifest_info(
    manifest: WasmToolManifest,
    source: Option<String>,
    activation: &ToolActivation,
) -> ToolModuleInfo {
    let enabled = enabled_services(&manifest);
    let granted = granted_services(&manifest);
    ToolModuleInfo {
        id: manifest.name().to_owned(),
        name: manifest.display_name().to_owned(),
        description: manifest.description().to_owned(),
        kind: ToolModuleKind::Wasm,
        trust: manifest.trust().map(str::to_owned),
        default_enabled: manifest.default_enabled,
        enabled: activation.module_enabled(manifest.name(), manifest.default_enabled),
        tools: manifest
            .tools
            .iter()
            .map(|spec| spec.name().to_owned())
            .collect(),
        source,
        error: None,
        auth: manifest
            .auth
            .iter()
            .map(|auth| ToolModuleAuth {
                provider: auth.provider.clone(),
                kind: auth.kind.clone(),
                scopes: auth.scopes.clone(),
                can_connect: auth.connect_tool.is_some(),
                can_disconnect: auth.disconnect_tool.is_some(),
                can_check_status: auth.status_tool.is_some(),
                inputs: auth.inputs.clone(),
            })
            .collect(),
        services: manifest
            .services
            .iter()
            .map(|service| ToolModuleService {
                id: service.id.clone(),
                name: service.name.clone(),
                description: service.description.clone(),
                scopes: service.scopes.clone(),
                enabled: enabled.contains(&service.id),
                granted: granted.contains(&service.id),
                product: service.product.clone(),
                access: service.access.clone(),
            })
            .collect(),
        sidecar_permissions: manifest.sidecar.first().map_or_default(|sidecar| {
            sidecar
                .os_permissions
                .iter()
                .map(|p| ToolModuleSidecarPermission {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    description: p.description.clone(),
                })
                .collect()
        }),
        sidecar_path: manifest
            .sidecar
            .first()
            .and_then(|sidecar| super::sidecar_host::resolve_binary(&sidecar.binary).ok())
            .map(|path| path.to_string_lossy().into_owned()),
        host: manifest.host.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every builtin module is listed with the tools it really registers, and
    /// activation is resolved per id.
    #[test]
    fn builtins_are_listed_with_their_tools_and_resolved_activation() {
        let mut activation = ToolActivation::default();
        activation.set_module_enabled("@std/continue".to_owned(), false);

        let catalog = tool_modules(&activation);
        let by_id = |id: &str| {
            catalog
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("{id} missing from {catalog:?}"))
        };

        let fs = by_id("@std/fs");
        assert_eq!(fs.kind, ToolModuleKind::Native);
        assert_eq!(fs.name, "Files");
        assert!(fs.enabled && fs.default_enabled);
        assert_eq!(fs.tools, vec!["read_file", "read_image", "write_file"]);
        assert_eq!(fs.trust.as_deref(), Some("native-process"));
        assert!(fs.error.is_none() && fs.source.is_none());

        let cont = by_id("@std/continue");
        assert!(cont.default_enabled, "continue ships on");
        assert!(!cont.enabled, "but the override turned it off");
        assert_eq!(cont.tools, vec!["continue"]);
    }

    /// The catalog's builtin set is exactly what the registry registers by
    /// default — the two can never disagree about which modules exist.
    #[test]
    fn catalog_builtins_match_the_registry_modules() {
        let catalog_ids: Vec<String> = tool_modules(&ToolActivation::default())
            .into_iter()
            .filter(|m| m.kind == ToolModuleKind::Native)
            .map(|m| m.id)
            .collect();
        let module_ids: Vec<String> = BUILTIN_MODULES
            .iter()
            .map(|m| m.spec().id().to_owned())
            .collect();
        assert_eq!(catalog_ids, module_ids);
    }

    /// The wire shape the UI binds to: camelCase keys, snake_case kind.
    #[test]
    fn info_serializes_in_the_frontend_shape() {
        let info = &tool_modules(&ToolActivation::default())[0];
        let json = serde_json::to_value(info).unwrap();
        assert_eq!(json["kind"], "native");
        assert!(json.get("defaultEnabled").is_some());
        assert!(json.get("default_enabled").is_none());
    }
}
