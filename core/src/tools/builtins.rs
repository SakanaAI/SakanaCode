//! Builtin tool modules: the native, in-process tools compiled into core.
//!
//! Each tool is its own module under `builtins/`, self-contained (spec, impl,
//! tests) and identified in the same `@std/…` namespace as the embedded wasm
//! std modules, so both kinds render as one uniform list. This file is the
//! only place that knows which modules exist; nothing outside `builtins/`
//! references a specific tool.
//!
//! A module ships with its own default activation and the user overrides per
//! id via `[runtime.tool_activation]`; see
//! [`ToolActivation`](crate::project_config::ToolActivation). That is the
//! whole extension seam: adding a tool is a new file implementing
//! `BuiltinModule`, plus one line in [`modules`]. It is also what lets a
//! dangerous module ship default-off under the same knob as the always-on
//! ones.
//!
//! Native modules run with full process rights (no sandbox). Sandboxed,
//! runtime-installable tools are the wasm tool-module path (`tools::wasm`),
//! not this one.

mod cont;
mod fs;
#[cfg(target_os = "windows")]
mod powershell;
#[cfg(not(target_os = "windows"))]
mod shell;
mod sub_agent;
#[cfg(test)]
mod testing;

#[cfg(not(windows))]
pub(crate) use shell::jobs::{stop_turn_jobs, turn_jobs_reminder, with_turn_scope};

#[cfg(windows)]
pub(crate) async fn with_turn_scope<F: std::future::Future>(turn: F) -> F::Output {
    turn.await
}

#[cfg(windows)]
pub(crate) async fn stop_turn_jobs() {}

#[cfg(windows)]
pub(crate) fn turn_jobs_reminder() -> Option<String> {
    None
}

use std::sync::Arc;

use super::registry::{ModuleSpec, ToolRegistry};
use super::tooldefs::ToolImpl;
use super::ToolCapability;
use crate::client::protocol::ToolSpec;

/// Builtin tool module.
pub(crate) trait BuiltinModule {
    /// Identity, settings-card text, and default activation (ids live in the
    /// std namespace, e.g. `"@std/fs"`).
    fn spec(&self) -> ModuleSpec;

    /// The tools this module provides: each one's wire spec, implementation,
    /// and declared capability set.
    fn tools(&self) -> Vec<(ToolSpec, Arc<ToolImpl>, Vec<ToolCapability>)>;
}

pub use crate::ioutils::OutputSink;

/// Name of the platform's shell tool, which also labels a user's own run.
pub const SHELL_TOOL: &str = if cfg!(target_os = "windows") {
    "powershell"
} else {
    "bash"
};

/// Run a command the user typed in the platform shell, as the shell tool would.
///
/// `sink` receives stdout and stderr text as it arrives, interleaved.
///
/// # Errors
///
/// Fails when the shell cannot start, and after 30 minutes. Then, and when
/// the returned future is dropped, the command and everything it started are
/// killed.
pub async fn run_user_shell(
    policy: &crate::policy::Policy,
    cwd: &std::path::Path,
    command: &str,
    sink: OutputSink<'_>,
) -> anyhow::Result<crate::tools::tooldefs::ToolOutput> {
    #[cfg(target_os = "windows")]
    use powershell::run;
    #[cfg(not(target_os = "windows"))]
    use shell::run;
    let timeout = std::time::Duration::from_secs(1800);
    let never = tokio_util::sync::CancellationToken::new();
    run(policy, cwd, command, timeout, &never, sink).await
}

/// Every builtin tool module, in registration order.
pub(crate) const BUILTIN_MODULES: &[&dyn BuiltinModule] = &[
    #[cfg(not(target_os = "windows"))]
    &shell::ShellModule,
    #[cfg(target_os = "windows")]
    &powershell::PowerShellModule,
    &fs::FsModule,
    &sub_agent::SubAgentModule,
    &cont::ContinueModule,
];

/// Register every builtin module into `r`, enabled or not, each under its id.
///
/// Which of them an agent may use is decided later from its
/// [`ToolActivation`](crate::project_config::ToolActivation).
pub fn register_builtin_tools(r: &mut ToolRegistry) {
    for module in BUILTIN_MODULES {
        let spec = Arc::new(module.spec());
        for (tool_spec, tool_impl, declared) in module.tools() {
            r.register(&spec, tool_spec, tool_impl, declared);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::project_config::{ToolActivation, ToolServiceActivation};

    /// The default activation offers every default-on module — the same tool
    /// set the flat builtins provided before the module split.
    #[test]
    fn defaults_offer_every_default_on_module() {
        let mut reg = ToolRegistry::default();
        register_builtin_tools(&mut reg);
        let activation = ToolActivation::default();
        let services = ToolServiceActivation::default();
        let names: Vec<&str> = reg
            .specs(&activation, &services)
            .map(ToolSpec::name)
            .collect();
        for expected in [
            #[cfg(not(target_os = "windows"))]
            "bash",
            #[cfg(not(target_os = "windows"))]
            "bash_poll",
            #[cfg(target_os = "windows")]
            "powershell",
            "read_file",
            "read_image",
            "write_file",
            "spawn_sub_agent",
            "wait_sub_tasks",
            "run_sub_agent",
            "continue",
        ] {
            assert!(names.contains(&expected), "missing {expected}: {names:?}");
        }
        #[cfg(target_os = "windows")]
        assert!(
            !names.contains(&"bash"),
            "bash must not be registered on Windows: {names:?}"
        );
        #[cfg(not(target_os = "windows"))]
        assert!(!names.contains(&"powershell"));
    }

    /// An explicit override flips a default-on module off and a default-off
    /// module on, by id; untouched ids keep their own default.
    #[test]
    fn activation_overrides_apply_per_module_id() {
        let activation: ToolActivation =
            toml::from_str("[modules]\n\"@std/continue\" = false\n\"@std/opt-in\" = true\n")
                .unwrap();
        assert!(!activation.module_enabled("@std/continue", true));
        assert!(activation.module_enabled("@std/opt-in", false));
        assert!(activation.module_enabled("@std/fs", true));
        assert!(!activation.module_enabled("@std/never-mentioned", false));
    }

    /// A malformed activation file is reported as an error by `load` — never
    /// quietly coerced into defaults — so `ToolActivation::load_global` can warn
    /// about it instead of letting a typo silently drop a module.
    #[test]
    fn malformed_activation_config_is_an_error_not_a_silent_default() {
        let dir =
            std::env::temp_dir().join(format!("sakanacode_tool_activation_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[runtime.tool_activation.modules]\n\"@std/fs\" = \n").unwrap();

        let err = ToolActivation::load(&path).expect_err("malformed TOML must not load");
        assert!(
            matches!(err, crate::project_config::ConfigError::Parse(_)),
            "{err}"
        );

        // A well-formed file still loads its overrides.
        std::fs::write(
            &path,
            "[runtime.tool_activation.modules]\n\"@std/fs\" = false\n",
        )
        .unwrap();
        assert!(!ToolActivation::load(&path)
            .unwrap()
            .module_enabled("@std/fs", true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Module ids are unique and all in the std namespace.
    #[test]
    fn module_ids_are_unique_std_ids() {
        let ids: Vec<String> = BUILTIN_MODULES
            .iter()
            .map(|m| m.spec().id().to_owned())
            .collect();
        let mut dedup = ids.clone();
        dedup.sort_unstable();
        dedup.dedup();
        assert_eq!(dedup.len(), ids.len(), "duplicate module id in {ids:?}");
        assert!(ids.iter().all(|id| id.starts_with("@std/")), "{ids:?}");
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn user_shell_streams_output() {
        let cwd = tempfile::tempdir().unwrap();
        let policy = crate::policy::Policy::full_access();
        let seen = std::sync::Mutex::new(String::new());
        let sink = |text: &str| seen.lock().unwrap().push_str(text);

        let ran = super::run_user_shell(&policy, cwd.path(), "echo out; echo err >&2", &sink)
            .await
            .unwrap();
        assert_eq!(ran.exit_code, Some(0));
        assert!(ran.output.starts_with("exit code 0\n"), "{}", ran.output);
        let seen = seen.into_inner().unwrap();
        assert!(seen.contains("out\n") && seen.contains("err\n"), "{seen}");
    }
}
