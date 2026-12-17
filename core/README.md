# sakanacode-core

Frontend-agnostic runtime for Sakana Code. It owns the agent loop, sessions and
transcripts, the model client, built-in and Wasm tools, sandbox policy,
middleware and engine hooks, credentials, and configuration. Frontends drive it
in-process through `Conversation::spawn`; the `sakana` CLI is one such frontend
and contains no agent logic of its own.

This file is included as the crate's rustdoc (`src/lib.rs`), so it doubles as
the API landing page.

## Requirements

- Rust (stable) and a native C/C++ build toolchain.
- `cargo-component` (`cargo install cargo-component --locked`) and the
  `wasm32-wasip1` target (`rustup target add wasm32-wasip1`). `build.rs`
  compiles the Rust modules in `../std_modules` and embeds them, so both are
  build dependencies.
- macOS uses `/usr/bin/sandbox-exec` for sandboxed `bash`. Linux uses Landlock
  (kernel 6.2+) and, when available, bubblewrap for extra protection; older
  kernels cannot enforce the sandbox, so only Full Access works there.
- Windows has no kernel sandbox for child processes, so the confined modes
  refuse to run commands and the builtin shell tool is `powershell` instead of
  `bash`, under Full Access. Windows builds from a plain checkout: the
  components under `embedded_wasm/` are read through the links or through the
  path stubs a checkout without symlink support writes in their place.

## Build and test

```sh
cargo build --manifest-path core/Cargo.toml
cargo test --manifest-path core/Cargo.toml
cargo clippy --manifest-path core/Cargo.toml --tests -- -D warnings
cargo fmt --manifest-path core/Cargo.toml -- --check
```

The crate enables a broad set of Clippy lints, and CI treats warnings as
errors. Linux sandbox tests use bubblewrap when it is installed and fall back
to Landlock alone otherwise.

The `keychain` feature is off by default. It stores credentials in the OS
credential store instead of `$SAKANA_HOME/credentials.json`; unsigned macOS
builds prompt for the login password after every rebuild, so normal
development keeps it off and official releases enable it.

## Using it

One pattern for every frontend: build an `AgentState`, spawn a `Conversation`
once, submit `Op`s through its `Submitter`, and drain `Event`s.

```rust,no_run
use sakanacode_core::agent::AgentState;
use sakanacode_core::client::LlmClient;
use sakanacode_core::session::client::Conversation;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = LlmClient::from_env()?;
    let cwd = std::env::current_dir()?;
    let mut convo = Conversation::spawn(AgentState::new(client, &cwd))?;

    convo.submitter().user_input("Summarize this repository.");
    while let Some(event) = convo.next_event().await {
        if event.msg.ends_turn() {
            break;
        }
        println!("{:?}", event.msg);
    }
    convo.shutdown().await;
    Ok(())
}
```

Call `Conversation::spawn` and `Conversation::resume` from within a Tokio
runtime: they start the engine loop as a background task. The event channel is
unbounded, so drain it continuously. The crate logs through the `log` facade;
a frontend that does not install a logger silently drops these warnings.

Each turn emits exactly one `EventMsg::TurnStarted` followed by exactly one
terminal event (`TurnComplete`, `TurnAborted`, or `Error`);
`EventMsg::ends_turn` identifies the terminal ones, so a frontend can pair
events to track in-flight turns. `Event` also carries the submission id and
the agent id that emitted it.

`Conversation::spawn` checks whether the workspace's repository prompts are
trusted and returns `OpenSessionError::TrustRequired` until they are.
`Conversation::spawn_unchecked` skips that check for callers that have already
established trust. Use `Conversation::resume` to reopen a session by id.
Dropping a conversation ends it; `shutdown` waits for its engine loop and any
running turn to stop.

## Public surface

| Module or type | Role |
| --- | --- |
| `agent::AgentState` | Per-session configuration: client, working directory, system prompts, policy, tool and middleware activation, and engine. `AgentState::new` plus `with_*` builders. |
| `session::client::Conversation` | Spawns or resumes a session and exposes `submitter()`, `next_event()`, `session_id()`, and `shutdown()`. |
| `session::client::Submitter` | Sends `Op`s (`user_input`, `interrupt`, `compact`, `submit`); cloneable for multiple producers. |
| `protocol::{Op, Event, EventMsg}` | The duplex frontend protocol and its event payloads. |
| `client::LlmClient` | Streaming, OpenAI-compatible model client (`from_env`, `new_http`, `new_null`) with retry support. |
| `policy::{Policy, ReadMode, WriteMode}` | Filesystem and network policy enforced by the file tools and the `bash` sandbox. |
| `tools::{ToolRegistry, wasm}` | Built-in tools, tool capabilities, and the Wasm tool host. |
| `middleware` | Middleware host, hook points, and activation configuration. |
| `engine::EngineBuilder` | Selects the built-in agent loop or a Wasm engine. |
| `session::store::SessionStore` | SQLite index of sessions across workspaces (`$SAKANA_HOME/sessions.db`). |
| `project_config` | Global `$SAKANA_HOME/config.toml` and workspace `.sakana/config.toml`. |
| `credentials` | Credential vault: the OS keychain with the `keychain` feature, otherwise `$SAKANA_HOME/credentials.json`. |
| `sandbox` | Kernel confinement for the processes tools spawn. |
| `transcript`, `attachments` | JSONL session transcripts and files kept with a session. |

## Environment variables (excerpt)

| Variable | Effect |
| --- | --- |
| `SAKANA_HOME` | Base directory for config, sessions, and credentials (default `~/.sakana`). |
| `SAKANA_API_KEY` | API key override; `LlmClient::from_env` otherwise uses the key saved by `sakana login`. |
| `SAKANA_MODEL` | Default model id. |
| `SAKANA_REASONING_EFFORT` | Default reasoning effort. |
| `SAKANA_MAX_RETRIES` | Overrides the default retry budget. |

When building the core, `SAKANA_CODE_BUILD_EMBED_MODULES` (colon-separated
directories) adds prebuilt components to the embedded set; relative paths
resolve from the `core/` crate root, and absolute paths are used as they are.

## Embedded modules

`build.rs` embeds every `<name>.wasm` in `core/embedded_wasm/`, paired with
`<name>.toml` as `std_modules::MIDDLEWARE` or `std_modules::TOOLS`; a missing
pair or an unknown `kind` is a build error. The `*.wasm` entries are symlinks to
components built in `std_modules/`, so the embedded set changes as soon as a
module is rebuilt. A checkout that cannot create symlinks (Git's
`core.symlinks=false`, the default on Windows) writes each link out as a text
file holding its target, which `build.rs` follows; set the Git config
`core.symlinks=true` before checking out to get real links.


Build a module with `cargo component build --release` and copy
`target/wasm32-wasip1/release/<name>.wasm` next to its `manifest.toml` (some
modules ship a `compile.sh` that does this). Then link it into the embedded set:

```sh
for manifest in std_modules/*/Cargo.toml; do
  d=$(dirname "$manifest")
  n=$(basename "$d")
  ln -sf "../../std_modules/$n/$n.wasm" "core/embedded_wasm/$n.wasm"
  ln -sf "../../std_modules/$n/manifest.toml" "core/embedded_wasm/$n.toml"
done
```

The bundled modules are middleware and tool components; a frontend selects an
engine with `EngineBuilder`.

## TypeScript bindings

Rust types are the source of truth. Regenerate `bindings/*.ts` with:

```sh
rm -f core/bindings/*.ts
cargo test --manifest-path core/Cargo.toml export_bindings
```

ts-rs does not prune types that were removed, so clear the directory first (as
CI does). Do not edit `core/bindings/*.ts` by hand; commit the regenerated
files with the Rust change. TypeScript frontends import these types and switch
on the tagged `type` field.

## Protocol and WIT

- `../protocol/` holds the language-neutral v0 JSON Schemas shared with plugins
  and relay. Validate changes with `../protocol/check-contracts.sh` (needs
  `jsonschema-cli` and `jq`).
- `wit/tool`, `wit/middleware`, and `wit/engine` define the WebAssembly
  interfaces the host implements.
- Copied Wasmtime WIT files under `third_party/` retain their upstream license.

## License

First-party Sakana Code code is licensed under the
[Apache License, Version 2.0](https://github.com/SakanaAI/SakanaCode/blob/main/LICENSE).
Third-party code and assets keep their own licenses.
