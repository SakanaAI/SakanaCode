//! AGENTS.md loader middleware.
//!
//! A Sakana Code WASM middleware component (`sakanacode:middleware` world) that runs at the
//! `model.before_call` hook. On each turn it looks for `AGENTS.md` in the
//! project working directory (`event.runtime.cwd`) and in its parents up to the
//! top of the Git checkout. It appends the non-empty ones, outermost first, to
//! the existing base system prompt via `model.system.replace`. This keeps the
//! project instructions in the leading system message instead of adding them as
//! a detached context block.
//!
//! Security / capability notes:
//! - The module only *reads* files at known paths.
//! - Reading requires the host to link WASI (`links.wasi = true` in the
//!   manifest) and to preopen the project cwd read-only. The host mounts the
//!   cwd at the exact path handed to us via `event.runtime.cwd`, so we can open
//!   `{cwd}/AGENTS.md` directly. `links.wasi_project_root = true` does the same
//!   for the Git checkout around it.

#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::sakanacode::middleware::host;
use bindings::Guest;
use protocol::{MiddlewareEventEnvelope, MiddlewareEventPayload};
use sakanacode_sdk::middleware as protocol;
use serde_json::{json, Value};

/// The file we look for in each directory.
const AGENTS_FILE: &str = "AGENTS.md";

struct Component;

impl Guest for Component {
    /// Handle one serialized `MiddlewareEventEnvelope`, returning a serialized
    /// `MiddlewareModuleResponse`.
    fn handle(event_json: String) -> String {
        handle_inner(&event_json)
    }

    /// Offer no slash commands.
    fn slash_commands(_context_json: String) -> String {
        protocol::no_slash_commands()
    }
}

/// A valid, action-free response.
fn empty_response(invocation_id: &str) -> String {
    response(invocation_id, Vec::new())
}

fn response(invocation_id: &str, actions: Vec<Value>) -> String {
    json!({
        "plugin_api": "sakanacode.middleware.v0",
        "invocation_id": invocation_id,
        "actions": actions,
    })
    .to_string()
}

fn handle_inner(event_json: &str) -> String {
    let event: MiddlewareEventEnvelope = match serde_json::from_str(event_json) {
        Ok(event) => event,
        Err(error) => {
            host::log("warn", &format!("agents_md_loader: invalid event: {error}"));
            return empty_response("");
        }
    };

    // We need the assembled request messages so we can preserve the existing
    // base system prompt while adding AGENTS.md to it.
    let MiddlewareEventPayload::ModelBeforeCallPayload(payload) = &event.payload else {
        return empty_response(&event.invocation_id);
    };

    let cwd = event.runtime.cwd.trim_end_matches('/');
    if cwd.is_empty() {
        host::log(
            "debug",
            "agents_md_loader: no cwd in runtime context; skipping",
        );
        return empty_response(&event.invocation_id);
    }

    let mut files: Vec<(String, String)> = instruction_dirs(cwd, |dir| {
        std::fs::symlink_metadata(format!("{dir}/.git")).is_ok()
    })
    .into_iter()
    .map(|dir| format!("{dir}/{AGENTS_FILE}"))
    .filter_map(|path| {
        // A missing file (or no read access) is the common, non-error case.
        let size = std::fs::metadata(&path).ok()?.len();
        if size > event.limits.max_output_bytes {
            host::log(
                "warn",
                &format!("agents_md_loader: skipping {path}: over the module output limit"),
            );
            return None;
        }
        let content = std::fs::read_to_string(&path).ok()?;
        let content = content.trim();
        (!content.is_empty()).then(|| (path, content.to_owned()))
    })
    .collect();

    let existing_system_prompt = payload
        .messages
        .iter()
        .find(|message| message.role == "system")
        .and_then(|message| message.content.as_deref())
        .unwrap_or("");

    while !files.is_empty() {
        let output = response(
            &event.invocation_id,
            vec![json!({
                "type": "model.system.replace",
                "content": append_section(existing_system_prompt, &agents_section(cwd, &files)),
            })],
        );
        // The host drops an oversized response as a whole. Give up the
        // outermost file first, so that the nearest instructions stay.
        if files.len() > 1 && output.len() as u64 > event.limits.max_output_bytes {
            let (path, _) = files.remove(0);
            host::log(
                "warn",
                &format!("agents_md_loader: skipping {path}: over the module output limit"),
            );
            continue;
        }
        for (path, content) in &files {
            host::log(
                "info",
                &format!(
                    "agents_md_loader: adding {} bytes from {path} to the base system prompt",
                    content.len()
                ),
            );
        }
        return output;
    }
    host::log(
        "debug",
        &format!("agents_md_loader: no readable {AGENTS_FILE} for {cwd}"),
    );
    empty_response(&event.invocation_id)
}

/// List the directories from the nearest one that `is_checkout` down to `cwd`.
///
/// This is only `cwd` when no parent is a Git checkout. The host hides parents
/// outside the checkout, and all parents on Windows, so `is_checkout` finds
/// nothing there.
fn instruction_dirs(cwd: &str, is_checkout: impl Fn(&str) -> bool) -> Vec<&str> {
    let mut dirs = vec![cwd];
    while let Some(dir) = dirs.last().copied().filter(|dir| !is_checkout(dir)) {
        match dir.rsplit_once('/') {
            Some((parent, _)) if !parent.is_empty() => dirs.push(parent),
            _ => return vec![cwd],
        }
    }
    dirs.reverse();
    dirs
}

/// Introduce the contents of `files`, given as (path, content) from the
/// outermost to the nearest.
fn agents_section(cwd: &str, files: &[(String, String)]) -> String {
    if let [(path, content)] = files {
        if path.strip_suffix(AGENTS_FILE) == Some(&format!("{cwd}/")) {
            return format!(
                "The following project-specific instructions come from the workspace's AGENTS.md file:\n\n{content}"
            );
        }
    }
    let mut section = String::from(
        "The following project-specific instructions come from the workspace's AGENTS.md files. \
         Each file applies to its directory and everything below it. \
         Where two files disagree, follow the one nearer to the working directory.",
    );
    for (path, content) in files {
        section.push_str(&format!("\n\nFrom {path}:\n\n{content}"));
    }
    section
}

fn append_section(existing_system_prompt: &str, section: &str) -> String {
    let existing = existing_system_prompt.trim_end();
    if existing.is_empty() {
        section.to_owned()
    } else {
        format!("{existing}\n\n{section}")
    }
}

#[cfg(test)]
mod tests {
    use super::{agents_section, append_section, instruction_dirs};

    #[test]
    fn directories_run_from_the_checkout_down_to_the_cwd() {
        let dirs = |checkout| instruction_dirs("/w/repo/a/b", move |dir| dir == checkout);

        assert_eq!(dirs("/w/repo"), ["/w/repo", "/w/repo/a", "/w/repo/a/b"]);
        assert_eq!(dirs("/w/repo/a/b"), ["/w/repo/a/b"]);
        assert_eq!(dirs("none"), ["/w/repo/a/b"]);
        assert_eq!(instruction_dirs("/", |_| false), ["/"]);
    }

    #[test]
    fn only_files_of_parent_directories_change_the_introduction() {
        let file = |path: &str| (path.to_owned(), "rule".to_owned());

        let own = agents_section("/repo/a", &[file("/repo/a/AGENTS.md")]);
        assert!(own.ends_with("AGENTS.md file:\n\nrule"));
        let parent = agents_section("/repo/a", &[file("/repo/AGENTS.md")]);
        assert!(parent.ends_with("From /repo/AGENTS.md:\n\nrule"));
    }

    #[test]
    fn append_section_preserves_existing_prompt() {
        assert_eq!(
            append_section("base prompt", "agents"),
            "base prompt\n\nagents"
        );
    }

    #[test]
    fn append_section_becomes_prompt_when_existing_is_empty() {
        assert_eq!(append_section("   ", "agents"), "agents");
    }
}

bindings::export!(Component with_types_in bindings);
