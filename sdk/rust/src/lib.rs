//! Rust SDK for Sakana Code plugins.
//!
//! Protocol types are generated from the repository's JSON schemas here, so
//! plugins can share the same Rust types without generating their own copies.

/// Session paths, write-scope checks, and file operations for tool plugins.
pub mod scoped_fs;

/// The checked channel between Sakana Code and a plugin's native helper.
#[cfg(target_os = "macos")]
pub mod sidecar;

/// Types for middleware events and actions.
#[allow(clippy::all, missing_docs)]
pub mod middleware {
    typify::import_types!("protocol/middleware-api.v0.json");

    /// Serialize a `SlashCommandsResponse` that offers no slash commands.
    ///
    /// Middleware that adds no commands returns this from `slash-commands`.
    pub fn no_slash_commands() -> String {
        serde_json::to_string(&SlashCommandsResponse {
            commands: Vec::new(),
        })
        .expect("SlashCommandsResponse must always be serializable")
    }
}

/// Types for tool responses.
#[allow(clippy::all, missing_docs)]
pub mod tool {
    typify::import_types!("protocol/tool-api.v0.json");
}

/// Types for engine submissions and responses.
#[allow(clippy::all, missing_docs)]
pub mod engine {
    typify::import_types!("protocol/engine-api.v0.json");
}
