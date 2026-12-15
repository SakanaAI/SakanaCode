//! Go and Rust plugin scaffolding.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{ensure, Context, Result};
use sakanacode_core::middleware::{is_known_middleware_action, is_standard_middleware_hook};

use crate::cli::{PluginKind, PluginLanguage};

use super::build::find_repo_root;
use super::SOURCE_TREE_REQUIRED;

const RUST_SDK_CRATES_IO_VERSION: &str = "0.2.0";

/// Create a plugin directory without installing it.
pub fn run(
    cwd: &Path,
    name: &str,
    kind: PluginKind,
    language: PluginLanguage,
    hooks: &[String],
    actions: &[String],
    rust_sdk_path: Option<&Path>,
) -> Result<()> {
    let (scope, slug) = parse_plugin_name(name)?;
    let hooks = unique_values(hooks, "hook")?;
    let actions = unique_values(actions, "action")?;
    validate_options(kind, &hooks, &actions)?;
    ensure!(
        language == PluginLanguage::Rust || rust_sdk_path.is_none(),
        "--rust-sdk-path can only be used with --language rust"
    );

    let cwd = cwd
        .canonicalize()
        .with_context(|| format!("resolve cwd {}", cwd.display()))?;
    let repo_root = find_repo_root(&cwd).context(SOURCE_TREE_REQUIRED)?;
    let module_dir = cwd.join(slug);
    ensure!(
        !module_dir.exists(),
        "refusing to overwrite existing path {}",
        module_dir.display()
    );

    let go_sdk_path = relative_path(&module_dir, &repo_root.join("sdk/go"));
    let rust_sdk_path = if let Some(path) = rust_sdk_path {
        let sdk_root = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        let sdk_root = sdk_root
            .canonicalize()
            .with_context(|| format!("resolve Rust SDK path {}", sdk_root.display()))?;
        ensure!(
            sdk_root.join("Cargo.toml").is_file(),
            "Rust SDK path {} does not contain Cargo.toml",
            sdk_root.display()
        );
        Some(relative_path(&module_dir, &sdk_root))
    } else {
        None
    };
    let wit_root_path = relative_path(&module_dir, &repo_root.join("core/wit"));
    let spec = ScaffoldSpec {
        name,
        scope,
        slug,
        kind,
        hooks: &hooks,
        actions: &actions,
    };
    let paths = ScaffoldPaths {
        go_sdk: &go_sdk_path,
        rust_sdk: rust_sdk_path.as_deref(),
        wit_root: &wit_root_path,
    };
    let files = render_files(&spec, language, &paths);
    fs::create_dir(&module_dir)
        .with_context(|| format!("create plugin directory {}", module_dir.display()))?;
    for (file_name, contents) in &files {
        let file_path = module_dir.join(file_name);
        if let Some(parent) = file_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create directory {}", parent.display()))?;
        }
        fs::write(&file_path, contents)
            .with_context(|| format!("write {}/{}", module_dir.display(), file_name))?;
    }

    println!("created: {}", module_dir.display());
    for (file_name, _) in files {
        println!("  {file_name}");
    }
    Ok(())
}

fn parse_plugin_name(name: &str) -> Result<(&str, &str)> {
    let Some(rest) = name.strip_prefix('@') else {
        anyhow::bail!("plugin name must use @scope/name form");
    };
    let mut parts = rest.split('/');
    let scope = parts.next().unwrap_or_default();
    let slug = parts.next().unwrap_or_default();
    ensure!(
        !scope.is_empty() && !slug.is_empty() && parts.next().is_none(),
        "plugin name must use @scope/name form"
    );
    ensure!(valid_segment(scope), "invalid plugin scope {scope:?}");
    ensure!(valid_segment(slug), "invalid plugin name {slug:?}");
    Ok((scope, slug))
}

fn valid_segment(segment: &str) -> bool {
    segment
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn unique_values(values: &[String], label: &str) -> Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut result = Vec::with_capacity(values.len());
    for value in values {
        let value = value.trim();
        ensure!(!value.is_empty(), "{label} must not be empty");
        ensure!(seen.insert(value), "duplicate {label} {value:?}");
        result.push(value.to_owned());
    }
    Ok(result)
}

fn validate_options(kind: PluginKind, hooks: &[String], actions: &[String]) -> Result<()> {
    if kind == PluginKind::Middleware {
        ensure!(
            !hooks.is_empty(),
            "middleware plugins require at least one --hooks value"
        );
        for hook in hooks {
            ensure!(
                is_standard_middleware_hook(hook),
                "unknown middleware hook {hook:?}"
            );
        }
        for action in actions {
            ensure!(
                is_known_middleware_action(action),
                "unknown middleware action {action:?}"
            );
        }
    } else {
        ensure!(
            hooks.is_empty() && actions.is_empty(),
            "--hooks and --actions apply only to middleware plugins"
        );
    }
    Ok(())
}

struct ScaffoldSpec<'a> {
    name: &'a str,
    scope: &'a str,
    slug: &'a str,
    kind: PluginKind,
    hooks: &'a [String],
    actions: &'a [String],
}

struct ScaffoldPaths<'a> {
    go_sdk: &'a Path,
    rust_sdk: Option<&'a Path>,
    wit_root: &'a Path,
}

fn render_files(
    spec: &ScaffoldSpec<'_>,
    language: PluginLanguage,
    paths: &ScaffoldPaths<'_>,
) -> Vec<(&'static str, String)> {
    match language {
        PluginLanguage::Go => render_go_files(spec, paths.go_sdk),
        PluginLanguage::Rust => render_rust_files(spec, paths.rust_sdk, paths.wit_root),
    }
}

fn render_go_files(spec: &ScaffoldSpec<'_>, sdk_path: &Path) -> Vec<(&'static str, String)> {
    let manifest = render_manifest(spec, spec.slug, "tinygo");
    let main = match spec.kind {
        PluginKind::Middleware => MIDDLEWARE_MAIN.to_owned(),
        PluginKind::Tool => TOOL_MAIN.replace("{{TOOL_NAME}}", spec.slug),
        PluginKind::Engine => ENGINE_MAIN.to_owned(),
    };
    let abi = match spec.kind {
        PluginKind::Middleware => MIDDLEWARE_ABI,
        PluginKind::Tool => TOOL_ABI,
        PluginKind::Engine => ENGINE_ABI,
    };
    let kind_name = kind_name(spec.kind);
    let go_mod = format!(
        "module sakanacode.plugin/{}/{}\n\ngo 1.22\n\nrequire github.com/SakanaAI/sakanacode/sdk/go v0.0.0\n\nreplace github.com/SakanaAI/sakanacode/sdk/go => {}\n",
        spec.scope,
        spec.slug,
        portable_path(sdk_path)
    );
    let readme = format!(
        concat!(
            "# {name}\n\n",
            "Sakana Code {kind_name} plugin scaffolded with `sakana module new`.\n\n",
            "## Develop\n\n",
            "```sh\n",
            "go test ./...\n",
            "sakana module build manifest.toml\n",
            "```\n\n",
            "Keep plugin logic in `main.go`. `sakanacode_abi.go` is generated glue and normally does not need editing.\n\n",
            "This scaffold is currently linked to the containing Sakana Code source checkout through the local SDK replacement in `go.mod`. Keep it inside that checkout.\n"
        ),
        name = spec.name,
        kind_name = kind_name
    );
    vec![
        ("manifest.toml", manifest),
        ("main.go", main),
        ("sakanacode_abi.go", abi.to_owned()),
        ("go.mod", go_mod),
        ("README.md", readme),
    ]
}

fn render_rust_files(
    spec: &ScaffoldSpec<'_>,
    rust_sdk_path: Option<&Path>,
    wit_root_path: &Path,
) -> Vec<(&'static str, String)> {
    let crate_name = rust_identifier(spec.slug);
    let manifest = render_manifest(spec, &crate_name, "cargo-component");
    let main = match spec.kind {
        PluginKind::Middleware => RUST_MIDDLEWARE_MAIN,
        PluginKind::Tool => RUST_TOOL_MAIN,
        PluginKind::Engine => RUST_ENGINE_MAIN,
    }
    .replace("{{TOOL_NAME}}", spec.slug);
    let abi = match spec.kind {
        PluginKind::Middleware => RUST_MIDDLEWARE_ABI,
        PluginKind::Tool => RUST_TOOL_ABI,
        PluginKind::Engine => RUST_ENGINE_ABI,
    };
    let cargo_toml = rust_cargo_toml(
        spec.scope,
        spec.slug,
        &crate_name,
        spec.kind,
        rust_sdk_path,
        wit_root_path,
    );
    let kind_name = kind_name(spec.kind);
    let readme = format!(
        concat!(
            "# {name}\n\n",
            "Sakana Code {kind_name} plugin scaffolded with `sakana module new`.\n\n",
            "## Develop\n\n",
            "```sh\n",
            "cargo test\n",
            "sakana module build manifest.toml\n",
            "```\n\n",
            "Keep typed plugin logic in `src/lib.rs`. `src/sakanacode_abi.rs` is generated glue and normally does not need editing.\n\n",
            "The Rust SDK dependency uses crates.io by default; pass `--rust-sdk-path sdk/rust` to `sakana module new` to use the local SDK when running from the repository root. The component WIT target still points into the Sakana Code source checkout, so keep this scaffold there unless you update that WIT path.\n"
        ),
        name = spec.name,
        kind_name = kind_name
    );
    vec![
        ("manifest.toml", manifest),
        ("src/lib.rs", main),
        ("src/sakanacode_abi.rs", abi.to_owned()),
        ("Cargo.toml", cargo_toml),
        ("README.md", readme),
        (
            ".gitignore",
            "/target\n/.sakana-plugin-build-*\n/src/bindings.rs\nCargo.lock\n".to_string(),
        ),
    ]
}

fn render_manifest(spec: &ScaffoldSpec<'_>, artifact_stem: &str, toolchain: &str) -> String {
    match spec.kind {
        PluginKind::Middleware => middleware_manifest(
            spec.name,
            artifact_stem,
            spec.hooks,
            spec.actions,
            toolchain,
        ),
        PluginKind::Tool => tool_manifest(spec.name, spec.slug, artifact_stem, toolchain),
        PluginKind::Engine => engine_manifest(spec.name, artifact_stem, toolchain),
    }
}

fn middleware_manifest(
    name: &str,
    artifact_stem: &str,
    hooks: &[String],
    actions: &[String],
    toolchain: &str,
) -> String {
    let links = wasi_link(toolchain);
    format!(
        "name = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"TODO: describe this middleware.\"\nkind = \"middleware.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"./{artifact_stem}.wasm\"\ntrust = \"sandboxed-runtime\"\n{links}\n[build]\ntoolchain = \"{toolchain}\"\n\n[contributes]\nhooks = [{}]\n\n[permissions]\nmiddleware_actions = [{}]\n\n[limits]\ntimeout_ms = 1000\nmemory_mb = 16\nmax_output_bytes = 65536\n",
        toml_list(hooks),
        toml_list(actions)
    )
}

fn tool_manifest(name: &str, slug: &str, artifact_stem: &str, toolchain: &str) -> String {
    let links = wasi_link(toolchain);
    format!(
        "name = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"TODO: describe this tool.\"\nkind = \"tool.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"./{artifact_stem}.wasm\"\ntrust = \"sandboxed-runtime\"\n{links}\n[build]\ntoolchain = \"{toolchain}\"\n\n[[tools]]\ntype = \"function\"\nname = \"{slug}\"\ndescription = \"TODO: describe this tool.\"\n\n[tools.parameters]\ntype = \"object\"\n\n[tools.parameters.properties]\n\n[limits]\ntimeout_ms = 5000\nmemory_mb = 32\nmax_output_bytes = 65536\n"
    )
}

fn engine_manifest(name: &str, artifact_stem: &str, toolchain: &str) -> String {
    let links = wasi_link(toolchain);
    format!(
        "name = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"TODO: describe this engine.\"\nkind = \"engine.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"./{artifact_stem}.wasm\"\n{links}\n[build]\ntoolchain = \"{toolchain}\"\n"
    )
}

fn wasi_link(toolchain: &str) -> &'static str {
    if toolchain == "cargo-component" {
        "\n[links]\nwasi = true\n"
    } else {
        ""
    }
}

fn rust_cargo_toml(
    scope: &str,
    slug: &str,
    crate_name: &str,
    kind: PluginKind,
    rust_sdk_path: Option<&Path>,
    wit_root_path: &Path,
) -> String {
    let (wit_path, world) = match kind {
        PluginKind::Middleware => (
            wit_root_path.join("middleware/middleware.wit"),
            "middleware-module",
        ),
        PluginKind::Tool => (wit_root_path.join("tool/tool.wit"), "tool-module"),
        PluginKind::Engine => (wit_root_path.join("engine/engine.wit"), "engine-module"),
    };
    let component_package = format!("{}:{}", wit_identifier(scope), wit_identifier(slug));
    let rust_sdk_dependency = rust_sdk_path.map_or_else(
        || format!("sakanacode-sdk = \"{RUST_SDK_CRATES_IO_VERSION}\""),
        |path| format!("sakanacode-sdk = {{ path = \"{}\" }}", portable_path(path)),
    );
    format!(
        concat!(
            "[package]\n",
            "name = \"{crate_name}\"\n",
            "version = \"0.1.0\"\n",
            "edition = \"2021\"\n",
            "publish = false\n\n",
            "[lib]\n",
            "crate-type = [\"cdylib\"]\n\n",
            "[dependencies]\n",
            "serde = {{ version = \"1\", features = [\"derive\"] }}\n",
            "serde_json = \"1\"\n",
            "{rust_sdk_dependency}\n",
            "wit-bindgen-rt = {{ version = \"0.44\", features = [\"bitflags\"] }}\n\n",
            "[package.metadata.component]\n",
            "package = \"{component_package}\"\n\n",
            "[package.metadata.component.target]\n",
            "path = \"{wit_path}\"\n",
            "world = \"{world}\"\n\n",
            "[profile.release]\n",
            "opt-level = \"s\"\n",
            "lto = true\n",
            "strip = true\n",
            "codegen-units = 1\n"
        ),
        crate_name = crate_name,
        component_package = component_package,
        rust_sdk_dependency = rust_sdk_dependency,
        wit_path = portable_path(&wit_path),
        world = world,
    )
}

fn kind_name(kind: PluginKind) -> &'static str {
    match kind {
        PluginKind::Middleware => "middleware",
        PluginKind::Tool => "tool",
        PluginKind::Engine => "engine",
    }
}

fn rust_identifier(slug: &str) -> String {
    let mut identifier = normalized_identifier(slug, '_');
    if identifier
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_digit)
        || is_rust_keyword(&identifier)
    {
        identifier.insert_str(0, "plugin_");
    }
    identifier
}

fn wit_identifier(segment: &str) -> String {
    let mut identifier = normalized_identifier(segment, '-');
    if identifier
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_digit)
    {
        identifier.insert_str(0, "plugin-");
    }
    identifier
}

fn normalized_identifier(segment: &str, separator: char) -> String {
    let mut normalized = String::new();
    for character in segment.chars() {
        if character.is_ascii_alphanumeric() {
            normalized.push(character.to_ascii_lowercase());
        } else if !normalized.is_empty() && !normalized.ends_with(separator) {
            normalized.push(separator);
        }
    }
    while normalized.ends_with(separator) {
        normalized.pop();
    }
    if normalized.is_empty() {
        normalized.push_str("plugin");
    }
    normalized
}

fn is_rust_keyword(identifier: &str) -> bool {
    matches!(
        identifier,
        "as" | "async"
            | "await"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
    )
}

fn portable_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn toml_list(values: &[String]) -> String {
    values
        .iter()
        .map(|value| format!("\"{value}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from = from.components().collect::<Vec<_>>();
    let to = to.components().collect::<Vec<_>>();
    let common = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    let mut relative = PathBuf::new();
    for component in &from[common..] {
        if matches!(component, Component::Normal(_)) {
            relative.push("..");
        }
    }
    for component in &to[common..] {
        relative.push(component.as_os_str());
    }
    relative
}

const RUST_MIDDLEWARE_MAIN: &str = r#"#[cfg(target_arch = "wasm32")]
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;
#[cfg(target_arch = "wasm32")]
mod sakanacode_abi;

pub use sakanacode_sdk::middleware as protocol;

use protocol::{MiddlewareAction, MiddlewareEventEnvelope};

/// Handle one validated middleware event.
pub fn handle(_event: &MiddlewareEventEnvelope) -> Vec<MiddlewareAction> {
    // TODO: inspect the typed event payload and return permitted actions.
    Vec::new()
}
"#;

const RUST_TOOL_MAIN: &str = r#"#[cfg(target_arch = "wasm32")]
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;
#[cfg(target_arch = "wasm32")]
mod sakanacode_abi;

pub use sakanacode_sdk::tool as protocol;

use protocol::ToolWasmModuleResponse;

/// Invoke one tool declared by the plugin manifest.
pub fn invoke(tool_name: &str, _args_json: &str) -> ToolWasmModuleResponse {
    if tool_name != "{{TOOL_NAME}}" {
        return response(format!("unknown tool: {tool_name}"), 1);
    }
    // TODO: decode args_json and implement the tool.
    response("{{TOOL_NAME}} is not implemented", 1)
}

fn response(output: impl Into<String>, exit_code: i32) -> ToolWasmModuleResponse {
    serde_json::from_value(serde_json::json!({
        "plugin_api": "sakanacode.tool.v0",
        "output": output.into(),
        "exit_code": exit_code,
    }))
    .expect("tool responses follow the generated protocol")
}
"#;

const RUST_ENGINE_MAIN: &str = r#"#[cfg(target_arch = "wasm32")]
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;
#[cfg(target_arch = "wasm32")]
mod sakanacode_abi;

pub use sakanacode_sdk::engine as protocol;

use protocol::EngineSubmission;

/// Handle one validated frontend submission. Return false to stop the engine.
pub fn handle_submission(_submission: &EngineSubmission) -> bool {
    // TODO: match typed variants such as EngineSubmission::UserInput or ::End.
    true
}

/// Run one model turn for a validated submission.
pub fn invoke_single_turn(_submission: &EngineSubmission) {
    // TODO: run one model turn.
}

/// Run one named engine sub-task.
pub fn invoke_sub_task(_function_name: &str, _parameters_json: &str) {
    // TODO: run a named engine sub-task.
}
"#;

const RUST_MIDDLEWARE_ABI: &str = r#"// Code generated by `sakana module new`; DO NOT EDIT.

use crate::protocol::{MiddlewareEventEnvelope, MiddlewareModuleResponse};

use crate::bindings::{self, Guest};

struct Component;

impl Guest for Component {
    fn handle(event_json: String) -> String {
        let event: MiddlewareEventEnvelope = match serde_json::from_str(&event_json) {
            Ok(event) => event,
            Err(error) => {
                bindings::sakanacode::middleware::host::log(
                    "warn",
                    &format!("invalid middleware event: {error}"),
                );
                return response("", Vec::new());
            }
        };
        response(&event.invocation_id, crate::handle(&event))
    }

    fn slash_commands(_context_json: String) -> String {
        crate::protocol::no_slash_commands()
    }
}

fn response(invocation_id: &str, actions: Vec<crate::protocol::MiddlewareAction>) -> String {
    let response: MiddlewareModuleResponse = serde_json::from_value(serde_json::json!({
        "plugin_api": "sakanacode.middleware.v0",
        "invocation_id": invocation_id,
        "actions": actions,
        "diagnostics": [],
    }))
    .expect("middleware responses follow the generated protocol");
    serde_json::to_string(&response).expect("middleware responses are JSON-serializable")
}

bindings::export!(Component with_types_in bindings);
"#;

const RUST_TOOL_ABI: &str = r#"// Code generated by `sakana module new`; DO NOT EDIT.

use crate::bindings::{self, Guest};

struct Component;

impl Guest for Component {
    fn invoke(tool_name: String, args_json: String) -> String {
        let response = crate::invoke(&tool_name, &args_json);
        serde_json::to_string(&response).expect("tool responses are JSON-serializable")
    }
}

bindings::export!(Component with_types_in bindings);
"#;

const RUST_ENGINE_ABI: &str = r#"// Code generated by `sakana module new`; DO NOT EDIT.

use crate::protocol::EngineSubmission;

use crate::bindings::{self, Guest};

struct Component;

impl Guest for Component {
    fn handle_submission(submission_json: String) -> bool {
        match decode_submission(&submission_json) {
            Some(submission) => crate::handle_submission(&submission),
            None => true,
        }
    }

    fn invoke_single_turn(submission_json: String) {
        if let Some(submission) = decode_submission(&submission_json) {
            crate::invoke_single_turn(&submission);
        }
    }

    fn invoke_sub_task(function_name: String, parameters_json: String) {
        crate::invoke_sub_task(&function_name, &parameters_json);
    }
}

fn decode_submission(submission_json: &str) -> Option<EngineSubmission> {
    serde_json::from_str(submission_json)
        .map_err(|error| {
            bindings::sakanacode::engine::host::log(
                "error",
                &format!("invalid engine submission: {error}"),
            );
        })
        .ok()
}

bindings::export!(Component with_types_in bindings);
"#;

const MIDDLEWARE_MAIN: &str = r#"package main

import "github.com/SakanaAI/sakanacode/sdk/go/middleware"

func handle(event *middleware.Event) []middleware.Action {
	// TODO: inspect the typed event payload and return permitted actions.
	return nil
}

// main is intentionally empty; TinyGo requires a main package entrypoint.
func main() {}
"#;

const TOOL_MAIN: &str = r#"package main

import "github.com/SakanaAI/sakanacode/sdk/go/tool"

func invoke(toolName, argsJSON string) tool.Response {
	if toolName != "{{TOOL_NAME}}" {
		return tool.Errorf("unknown tool: %s", toolName)
	}
	// TODO: decode argsJSON and implement the tool.
	return tool.Errorf("{{TOOL_NAME}} is not implemented")
}

func main() {}
"#;

const ENGINE_MAIN: &str = r#"package main

import "github.com/SakanaAI/sakanacode/sdk/go/engine"

var handlers = engine.Handlers{
	Submission: handleSubmission,
	SingleTurn: invokeSingleTurn,
	SubTask:    invokeSubTask,
}

func handleSubmission(submission engine.Submission) bool {
	// TODO: switch on typed variants such as engine.UserInput or engine.End.
	// Return false to stop the engine.
	return true
}

func invokeSingleTurn(submission engine.Submission) {
	// TODO: run one model turn.
}

func invokeSubTask(functionName, parametersJSON string) {
	// TODO: run a named engine sub-task.
}

func main() {}
"#;

const MIDDLEWARE_ABI: &str = r#"package main

// Code generated by `sakana module new`; DO NOT EDIT.

import (
	"unsafe"

	"github.com/SakanaAI/sakanacode/sdk/go/middleware"
)

var allocations [][]byte

//export cabi_realloc
func cabiRealloc(oldPointer *byte, oldSize uint32, _ uint32, newSize uint32) *byte {
	buffer := make([]byte, newSize)
	if oldPointer != nil && oldSize > 0 {
		copy(buffer, unsafe.Slice(oldPointer, int(oldSize)))
	}
	allocations = append(allocations, buffer)
	return unsafe.SliceData(buffer)
}

//export handle
func wasmexportHandle(eventData *byte, eventLength uint32) *string {
	result := middleware.Dispatch(
		string(unsafe.Slice(eventData, int(eventLength))),
		handle,
	)
	return &result
}

//export cabi_post_handle
func wasmexportHandlePost(_ *string) { allocations = nil }

//export slash-commands
func wasmexportSlashCommands(_ *byte, _ uint32) *string {
	result := middleware.NoSlashCommands()
	return &result
}

//export cabi_post_slash-commands
func wasmexportSlashCommandsPost(_ *string) { allocations = nil }
"#;

const TOOL_ABI: &str = r#"package main

// Code generated by `sakana module new`; DO NOT EDIT.

import (
	"unsafe"

	"github.com/SakanaAI/sakanacode/sdk/go/tool"
)

var allocations [][]byte

//export cabi_realloc
func cabiRealloc(oldPointer *byte, oldSize uint32, _ uint32, newSize uint32) *byte {
	buffer := make([]byte, newSize)
	if oldPointer != nil && oldSize > 0 {
		copy(buffer, unsafe.Slice(oldPointer, int(oldSize)))
	}
	allocations = append(allocations, buffer)
	return unsafe.SliceData(buffer)
}

//export invoke
func wasmexportInvoke(nameData *byte, nameLength uint32, argsData *byte, argsLength uint32) *string {
	result := tool.Dispatch(
		string(unsafe.Slice(nameData, int(nameLength))),
		string(unsafe.Slice(argsData, int(argsLength))),
		invoke,
	)
	return &result
}

//export cabi_post_invoke
func wasmexportInvokePost(_ *string) { allocations = nil }
"#;

const ENGINE_ABI: &str = r#"package main

// Code generated by `sakana module new`; DO NOT EDIT.

import (
	"unsafe"

	"github.com/SakanaAI/sakanacode/sdk/go/engine"
)

var allocations [][]byte

//export cabi_realloc
func cabiRealloc(oldPointer *byte, oldSize uint32, _ uint32, newSize uint32) *byte {
	buffer := make([]byte, newSize)
	if oldPointer != nil && oldSize > 0 {
		copy(buffer, unsafe.Slice(oldPointer, int(oldSize)))
	}
	allocations = append(allocations, buffer)
	return unsafe.SliceData(buffer)
}

//export handle-submission
func wasmexportHandleSubmission(submissionJSON string) bool {
	defer func() { allocations = nil }()
	return engine.DispatchSubmission(submissionJSON, handlers)
}

//export invoke-single-turn
func wasmexportInvokeSingleTurn(submissionJSON string) {
	defer func() { allocations = nil }()
	engine.DispatchSingleTurn(submissionJSON, handlers)
}

//export invoke-sub-task
func wasmexportInvokeSubTask(functionName, parametersJSON string) {
	defer func() { allocations = nil }()
	engine.DispatchSubTask(functionName, parametersJSON, handlers)
}
"#;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::super::build::PluginBuildManifest;
    use super::*;

    static NEXT_TEST: AtomicU64 = AtomicU64::new(0);

    fn workspace(tag: &str) -> PathBuf {
        let id = NEXT_TEST.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "sakanacode-scaffold-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("core/wit")).unwrap();
        fs::create_dir_all(root.join("sdk/go")).unwrap();
        fs::create_dir_all(root.join("protocol")).unwrap();
        fs::write(root.join("sdk/go/go.mod"), "module sdk\n").unwrap();
        for schema in [
            "middleware-api.v0.json",
            "tool-api.v0.json",
            "engine-api.v0.json",
        ] {
            fs::write(root.join("protocol").join(schema), "{}\n").unwrap();
        }
        root
    }

    #[test]
    fn middleware_scaffold_creates_buildable_project_without_config() {
        let root = workspace("middleware");
        run(
            &root,
            "@me/guard",
            PluginKind::Middleware,
            PluginLanguage::Go,
            &["tool.before_execute".to_owned()],
            &["tool.decision".to_owned()],
            None,
        )
        .unwrap();

        let manifest = fs::read_to_string(root.join("guard/manifest.toml")).unwrap();
        let parsed = PluginBuildManifest::from_toml(&manifest).unwrap();
        assert_eq!(parsed.toolchain(), "tinygo");
        assert_eq!(parsed.kind(), "middleware.wasm_module");
        assert!(manifest.contains("hooks = [\"tool.before_execute\"]"));
        assert!(manifest.contains("middleware_actions = [\"tool.decision\"]"));

        let go_mod = fs::read_to_string(root.join("guard/go.mod")).unwrap();
        assert!(go_mod.contains("replace github.com/SakanaAI/sakanacode/sdk/go => ../sdk/go"));
        assert!(!root.join("config.toml").exists());
        assert!(run(
            &root,
            "@me/guard",
            PluginKind::Middleware,
            PluginLanguage::Go,
            &["tool.before_execute".to_owned()],
            &[],
            None,
        )
        .is_err());
        assert!(run(
            &root,
            "@me/local-sdk",
            PluginKind::Tool,
            PluginLanguage::Go,
            &[],
            &[],
            Some(Path::new("sdk/rust")),
        )
        .is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rust_scaffold_uses_crates_io_sdk_by_default() {
        let root = workspace("rust-sdk");
        run(
            &root,
            "@me/hello",
            PluginKind::Tool,
            PluginLanguage::Rust,
            &[],
            &[],
            None,
        )
        .unwrap();

        let cargo_toml = fs::read_to_string(root.join("hello/Cargo.toml")).unwrap();
        assert!(cargo_toml.contains(&format!(
            "sakanacode-sdk = \"{RUST_SDK_CRATES_IO_VERSION}\""
        )));
        assert!(!cargo_toml.contains("sakanacode-sdk = { path ="));
        let lib = fs::read_to_string(root.join("hello/src/lib.rs")).unwrap();
        assert!(lib.contains("pub use sakanacode_sdk::tool as protocol;"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rust_sdk_path_overrides_the_crates_io_dependency() {
        let root = workspace("rust-sdk-path");
        let local_sdk = root.join("sdk/rust");
        fs::create_dir_all(&local_sdk).unwrap();
        fs::write(
            local_sdk.join("Cargo.toml"),
            "[package]\nname = \"sakanacode-sdk\"\n",
        )
        .unwrap();

        run(
            &root,
            "@me/local-sdk",
            PluginKind::Middleware,
            PluginLanguage::Rust,
            &["model.before_call".to_owned()],
            &["model.system.append".to_owned()],
            Some(Path::new("sdk/rust")),
        )
        .unwrap();

        let cargo_toml = fs::read_to_string(root.join("local-sdk/Cargo.toml")).unwrap();
        assert!(cargo_toml.contains("sakanacode-sdk = { path = \"../sdk/rust\" }"));
        assert!(!cargo_toml.contains(&format!(
            "sakanacode-sdk = \"{RUST_SDK_CRATES_IO_VERSION}\""
        )));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tool_and_engine_scaffolds_use_their_sdk_packages() {
        let sdk = Path::new("../sdk/go");
        let wit = Path::new("../core/wit");
        let paths = ScaffoldPaths {
            go_sdk: sdk,
            rust_sdk: None,
            wit_root: wit,
        };
        let tool_spec = ScaffoldSpec {
            name: "@me/weather",
            scope: "me",
            slug: "weather",
            kind: PluginKind::Tool,
            hooks: &[],
            actions: &[],
        };
        let engine_spec = ScaffoldSpec {
            name: "@me/loop",
            scope: "me",
            slug: "loop",
            kind: PluginKind::Engine,
            hooks: &[],
            actions: &[],
        };
        let tool = render_files(&tool_spec, PluginLanguage::Go, &paths);
        let engine = render_files(&engine_spec, PluginLanguage::Go, &paths);
        assert!(tool
            .iter()
            .any(|(name, body)| *name == "main.go" && body.contains("sdk/go/tool")));
        assert!(engine
            .iter()
            .any(|(name, body)| *name == "main.go" && body.contains("sdk/go/engine")));

        let tool_manifest = tool
            .iter()
            .find(|(name, _)| *name == "manifest.toml")
            .unwrap();
        let parsed_tool = PluginBuildManifest::from_toml(&tool_manifest.1).unwrap();
        assert_eq!(parsed_tool.toolchain(), "tinygo");

        let engine_manifest = engine
            .iter()
            .find(|(name, _)| *name == "manifest.toml")
            .unwrap();
        let parsed_engine = PluginBuildManifest::from_toml(&engine_manifest.1).unwrap();
        assert_eq!(parsed_engine.kind(), "engine.wasm_module");
        assert_eq!(parsed_engine.toolchain(), "tinygo");
    }

    #[test]
    fn rust_scaffolds_use_protocol_types_and_cargo_component() {
        let sdk = Path::new("../sdk/go");
        let wit = Path::new("../core/wit");
        let paths = ScaffoldPaths {
            go_sdk: sdk,
            rust_sdk: None,
            wit_root: wit,
        };

        for (kind, expected_world, expected_type, expected_module) in [
            (
                PluginKind::Middleware,
                "middleware-module",
                "MiddlewareEventEnvelope",
                "middleware",
            ),
            (
                PluginKind::Tool,
                "tool-module",
                "ToolWasmModuleResponse",
                "tool",
            ),
            (
                PluginKind::Engine,
                "engine-module",
                "EngineSubmission",
                "engine",
            ),
        ] {
            let hooks = if kind == PluginKind::Middleware {
                vec!["model.before_call".to_owned()]
            } else {
                Vec::new()
            };
            let spec = ScaffoldSpec {
                name: "@me/my-plugin",
                scope: "me",
                slug: "my-plugin",
                kind,
                hooks: &hooks,
                actions: &[],
            };
            let files = render_files(&spec, PluginLanguage::Rust, &paths);
            let manifest = files
                .iter()
                .find(|(name, _)| *name == "manifest.toml")
                .unwrap();
            let parsed = PluginBuildManifest::from_toml(&manifest.1).unwrap();
            assert_eq!(parsed.toolchain(), "cargo-component");
            assert_eq!(parsed.source(), "./my_plugin.wasm");
            assert!(parsed.wasi());

            let cargo_toml = files
                .iter()
                .find(|(name, _)| *name == "Cargo.toml")
                .unwrap();
            assert!(cargo_toml.1.contains(&format!(
                "sakanacode-sdk = \"{RUST_SDK_CRATES_IO_VERSION}\""
            )));
            assert!(!cargo_toml.1.contains("typify"));
            assert!(cargo_toml
                .1
                .contains(&format!("world = \"{expected_world}\"")));

            let lib = files
                .iter()
                .find(|(name, _)| *name == "src/lib.rs")
                .unwrap();
            assert!(lib.1.contains(expected_type));
            assert!(lib.1.contains(&format!(
                "pub use sakanacode_sdk::{expected_module} as protocol;"
            )));
            assert!(!lib.1.contains("typify::import_types!"));
            assert!(!files.iter().any(|(name, _)| *name == "build.rs"));
            assert!(files
                .iter()
                .any(|(name, body)| *name == "src/sakanacode_abi.rs"
                    && body.contains("Code generated")));
        }

        assert_eq!(rust_identifier("type"), "plugin_type");
        assert_eq!(rust_identifier("42-tools"), "plugin_42_tools");
    }

    #[test]
    fn fixture_abi_shims_match_the_generator() {
        assert_eq!(
            MIDDLEWARE_ABI,
            include_str!("../../../test_modules/counter/sakanacode_abi.go")
        );
        assert_eq!(
            TOOL_ABI,
            include_str!("../../../test_modules/weather_tool/sakanacode_abi.go")
        );
        assert_eq!(
            ENGINE_ABI,
            include_str!("../../../test_modules/std_engine/sakanacode_abi.go")
        );
    }

    #[test]
    fn invalid_names_and_kind_specific_options_are_rejected() {
        assert!(parse_plugin_name("guard").is_err());
        assert!(parse_plugin_name("@me/../guard").is_err());
        assert!(validate_options(PluginKind::Middleware, &[], &[]).is_err());
        assert!(
            validate_options(PluginKind::Tool, &["model.before_call".to_owned()], &[]).is_err()
        );
        assert!(validate_options(PluginKind::Engine, &[], &["tool.decision".to_owned()]).is_err());
    }
}
