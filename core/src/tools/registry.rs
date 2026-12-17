use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use super::builtins::register_builtin_tools;
use super::tooldefs::ToolImpl;
use super::wasm::register_wasm_tools;
use super::ToolCapability;

use crate::client::protocol::ToolSpec;
use crate::project_config::{ToolActivation, ToolServiceActivation};

/// Metadata of a tool module: identity, what a settings card shows, and
/// default activation.
///
/// A module is the unit the user switches on and off in [`ToolActivation`].
/// Every tool of a module shares one `Arc<ModuleSpec>`.
#[derive(Debug)]
pub struct ModuleSpec {
    /// Stable id, e.g. `"@std/fs"`.
    id: String,
    /// Human-facing name, e.g. `"Files"`.
    name: String,
    description: String,
    /// Activation when [`ToolActivation`] says nothing about `id`.
    default_enabled: bool,
}

impl ModuleSpec {
    pub fn new(id: &str, name: &str, description: &str, default_enabled: bool) -> Self {
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            description: description.to_owned(),
            default_enabled,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub const fn default_enabled(&self) -> bool {
        self.default_enabled
    }
}

/// One registered tool: its wire spec, implementation, declared capability
/// set, and the module it belongs to.
#[derive(Clone, Debug)]
struct Registered {
    spec: ToolSpec,
    tool_impl: Arc<ToolImpl>,
    declared: Vec<ToolCapability>,
    /// Shared by every tool of the module.
    module: Arc<ModuleSpec>,
}

impl Registered {
    /// Whether an agent running with `activation` and `services` may see and
    /// call this tool.
    fn is_enabled(&self, activation: &ToolActivation, services: &ToolServiceActivation) -> bool {
        !activation.tool_disabled(self.spec.name())
            && activation.module_enabled(&self.module.id, self.module.default_enabled)
            && self.tool_impl.is_offered(services)
    }
}

/// Every known tool, enabled or not; which ones an agent may use is decided
/// per query from that agent's [`ToolActivation`] and [`ToolServiceActivation`].
#[derive(Clone, Debug, Default)]
pub struct ToolRegistry {
    /// Tool name -> every module's tool of that name, in registration order.
    ///
    /// Same-named tools from different modules are kept side by side so that
    /// disabling one module never hides another module's tool of that name.
    all_tools: BTreeMap<String, Vec<Registered>>,
}

impl ToolRegistry {
    /// Specs of the tools `activation` and `services` enable, in name order.
    pub fn specs<'a>(
        &'a self,
        activation: &'a ToolActivation,
        services: &'a ToolServiceActivation,
    ) -> impl Iterator<Item = &'a ToolSpec> {
        self.all_tools
            .values()
            .filter_map(|entries| enabled_entry(entries, activation, services))
            .map(|entry| &entry.spec)
    }

    /// The implementation of `name`, if `activation` and `services` enable it.
    pub fn get_impl(
        &self,
        name: &str,
        activation: &ToolActivation,
        services: &ToolServiceActivation,
    ) -> Option<Arc<ToolImpl>> {
        self.get(name, activation, services)
            .map(|entry| Arc::clone(&entry.tool_impl))
    }

    /// The capabilities `name` declared at registration — what a call MAY
    /// exercise. A tool that is unknown or not enabled (or one that declared
    /// nothing) returns an empty set.
    pub fn declared_for(
        &self,
        name: &str,
        activation: &ToolActivation,
        services: &ToolServiceActivation,
    ) -> Vec<ToolCapability> {
        self.get(name, activation, services)
            .map_or_default(|entry| entry.declared.clone())
    }

    fn get(
        &self,
        name: &str,
        activation: &ToolActivation,
        services: &ToolServiceActivation,
    ) -> Option<&Registered> {
        enabled_entry(self.all_tools.get(name)?, activation, services)
    }

    /// Register a tool of `module` with its declared capability set — the
    /// union a call MAY exercise, surfaced to middleware at
    /// `tool.before_execute`.
    ///
    /// The declaration is required, never defaulted: a tool with no gated
    /// capability must say so with an empty `Vec` rather than leave it
    /// unstated.
    pub fn register<T>(
        &mut self,
        module: &Arc<ModuleSpec>,
        spec: ToolSpec,
        impl_: T,
        declared: Vec<ToolCapability>,
    ) where
        T: Into<Arc<ToolImpl>>,
    {
        log::debug!("Tool [{}] of [{}] registered.", spec.name(), module.id);
        let entries = self.all_tools.entry(spec.name().to_owned()).or_default();
        // Registering a module's tool again replaces it; other modules' tools
        // of the same name stay.
        entries.retain(|other| other.module.id != module.id);
        entries.push(Registered {
            spec,
            tool_impl: impl_.into(),
            declared,
            module: Arc::clone(module),
        });
    }
}

/// The entry an agent gets for one tool name: the last registered among the
/// enabled ones, so a later module still overrides an earlier one.
fn enabled_entry<'a>(
    entries: &'a [Registered],
    activation: &ToolActivation,
    services: &ToolServiceActivation,
) -> Option<&'a Registered> {
    entries
        .iter()
        .rev()
        .find(|entry| entry.is_enabled(activation, services))
}

/// Built once per process. Each agent filters it by its own activation.
static ROOT_REGISTRY: OnceLock<Mutex<ToolRegistry>> = OnceLock::new();

/// Register only the named bundled modules without discovering external tools.
pub fn init_builtin_only_registry(module_ids: &[&str]) -> anyhow::Result<()> {
    let mut reg = ToolRegistry::default();
    register_builtin_tools(&mut reg);
    super::wasm::register_embedded_tools(&mut reg);
    for entries in reg.all_tools.values_mut() {
        entries.retain(|entry| module_ids.contains(&entry.module.id()));
    }
    ROOT_REGISTRY
        .set(Mutex::new(reg))
        .map_err(|_| anyhow::anyhow!("tool registry already initialized"))
}

/// Lock the process-wide registry, defaulting to all builtin and Wasm modules.
///
/// Hold the guard only briefly: never across an `.await`.
pub(crate) fn root_registry() -> MutexGuard<'static, ToolRegistry> {
    // The registry is only mutated by plain inserts, so a panic elsewhere
    // while holding the lock cannot leave it half-updated in a harmful way.
    ROOT_REGISTRY
        .get_or_init(|| {
            let mut reg = ToolRegistry::default();
            register_builtin_tools(&mut reg);
            register_wasm_tools(&mut reg);
            Mutex::new(reg)
        })
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::tools::tooldefs::{ToolArgs, ToolOutput};

    fn spec(name: &str) -> ToolSpec {
        serde_json::from_value(serde_json::json!({
            "type": "function",
            "name": name,
            "description": "test",
            "parameters": { "type": "object", "properties": {} },
        }))
        .unwrap()
    }

    fn module(id: &'static str, default_enabled: bool) -> Arc<ModuleSpec> {
        Arc::new(ModuleSpec::new(id, "Test", "test", default_enabled))
    }

    fn text_tool(text: &'static str) -> Arc<ToolImpl> {
        ToolImpl::from_async_fn(move |_args: ToolArgs| async move { Ok(ToolOutput::text(text)) })
    }

    fn names(reg: &ToolRegistry, activation: &ToolActivation) -> Vec<String> {
        reg.specs(activation, &ToolServiceActivation::default())
            .map(|spec| spec.name().to_owned())
            .collect()
    }

    /// The registration declaration is queryable per enabled tool ("may use").
    #[test]
    fn declaration_is_queryable() {
        let mut reg = ToolRegistry::default();
        reg.register(
            &module("@test/capture", true),
            spec("capture"),
            text_tool("ok"),
            vec![ToolCapability::ScreenCapture, ToolCapability::HostInput],
        );
        let activation = ToolActivation::default();
        let services = ToolServiceActivation::default();

        assert_eq!(
            reg.declared_for("capture", &activation, &services),
            vec![ToolCapability::ScreenCapture, ToolCapability::HostInput]
        );
        assert!(reg
            .declared_for("unknown", &activation, &services)
            .is_empty());
    }

    /// A module's tools are registered even when the module is off, but an
    /// agent whose activation turns it off can neither see nor call them.
    #[test]
    fn disabled_module_tools_are_registered_but_neither_offered_nor_callable() {
        let mut reg = ToolRegistry::default();
        reg.register(
            &module("@test/off-by-default", false),
            spec("opt_in"),
            text_tool("ok"),
            Vec::new(),
        );
        let services = ToolServiceActivation::default();

        let default = ToolActivation::default();
        assert!(names(&reg, &default).is_empty());
        assert!(reg.get_impl("opt_in", &default, &services).is_none());

        let mut enabled = ToolActivation::default();
        enabled.set_module_enabled("@test/off-by-default".to_owned(), true);
        assert_eq!(names(&reg, &enabled), vec!["opt_in"]);
        assert!(reg.get_impl("opt_in", &enabled, &services).is_some());
    }

    /// Two modules may register the same tool name; turning the later one
    /// off falls back to the earlier one instead of losing the tool.
    #[tokio::test]
    async fn disabled_module_does_not_hide_a_same_named_tool() {
        let mut reg = ToolRegistry::default();
        for (id, text) in [("@test/first", "first"), ("@test/second", "second")] {
            reg.register(
                &module(id, true),
                spec("shared"),
                text_tool(text),
                Vec::new(),
            );
        }
        let services = ToolServiceActivation::default();
        let output = |activation: &ToolActivation| {
            let tool = reg.get_impl("shared", activation, &services).unwrap();
            async move {
                let cwd = std::env::current_dir().unwrap();
                let args = ToolArgs::new(
                    "{}",
                    &cwd,
                    &crate::policy::Policy::full_access(),
                    &tokio_util::sync::CancellationToken::new(),
                    crate::agent::AgentState::test_default(crate::client::LlmClient::new_null()),
                    "s",
                )
                .unwrap();
                tool.invoke(args).await.unwrap().output
            }
        };

        assert_eq!(output(&ToolActivation::default()).await, "second");

        let mut second_off = ToolActivation::default();
        second_off.set_module_enabled("@test/second".to_owned(), false);
        assert_eq!(output(&second_off).await, "first");
    }

    /// One tool can be turned off for an agent without touching its module.
    #[test]
    fn single_tool_can_be_disabled_within_an_enabled_module() {
        let mut reg = ToolRegistry::default();
        let pair = module("@test/pair", true);
        reg.register(&pair, spec("keep"), text_tool("ok"), Vec::new());
        reg.register(&pair, spec("drop"), text_tool("ok"), Vec::new());

        let mut activation = ToolActivation::default();
        activation.disable_tool("drop");

        assert_eq!(names(&reg, &activation), vec!["keep"]);
    }

    /// The root registry holds every builtin module, so a module turned off
    /// by activation is still there for an agent that turns it back on.
    #[test]
    fn root_registry_keeps_modules_the_activation_turns_off() {
        let mut continue_off = ToolActivation::default();
        continue_off.set_module_enabled("@std/continue".to_owned(), false);

        let reg = root_registry();
        assert!(init_builtin_only_registry(&[]).is_err());
        assert!(names(&reg, &ToolActivation::default()).contains(&"continue".to_owned()));
        assert!(!names(&reg, &continue_off).contains(&"continue".to_owned()));
    }
}
