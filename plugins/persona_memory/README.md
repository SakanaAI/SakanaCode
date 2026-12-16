# Persona Memory Middleware

[日本語](README_JA.md)

`@moruku36/persona-memory` is an optional Sakana Code user middleware that injects persistent persona and memory files into model requests. It uses the plugin API and does not change the core or CLI.

## Features

- Reads the user-wide `~/.sakana/persona.md` and workspace-root `PERSONA.md` before each model call.
- Adds `/persona`, `/persona set <text>`, `/persona clear`, `/remember <text>`, and `/forget <text>`.
- Slash commands ask the main agent to edit only the project `PERSONA.md` through its normal file tools. The current permission mode and approval flow still apply.
- Does not learn from conversations automatically; only explicit user requests should update saved files.

## Build and install

Requires the official `sakana` CLI, Rust, `cargo-component`, and the `wasm32-wasip1` target. Run from the Sakana Code repository root; no core or CLI rebuild is needed:

```sh
sakana module build plugins/persona_memory/manifest.toml
sakana module check plugins/persona_memory/manifest.toml
cargo build --release --manifest-path plugins/persona_memory/manage/Cargo.toml
```

Copy the generated `persona_memory.wasm`, `manifest.toml`, and the native `persona-memory-manage` helper into `ai.sakana.sakanacode/wasm_middleware/persona-memory/` under the OS config directory (macOS: `~/Library/Application Support`; Linux: `${XDG_CONFIG_HOME:-~/.config}`). Then check the module with `sakana module list` and restart Sakana Code if it was already running.

```sh
# macOS
dest="$HOME/Library/Application Support/ai.sakana.sakanacode/wasm_middleware/persona-memory"
mkdir -p "$dest"
cp plugins/persona_memory/manifest.toml plugins/persona_memory/persona_memory.wasm "$dest/"
cp plugins/persona_memory/manage/target/release/persona-memory-manage "$dest/"

# Linux
dest="${XDG_CONFIG_HOME:-$HOME/.config}/ai.sakana.sakanacode/wasm_middleware/persona-memory"
mkdir -p "$dest"
cp plugins/persona_memory/manifest.toml plugins/persona_memory/persona_memory.wasm "$dest/"
cp plugins/persona_memory/manage/target/release/persona-memory-manage "$dest/"
```

User middleware is enabled by default. To disable it in one workspace, add this to that workspace's `.sakana/config.toml`:

```toml
[runtime.middleware_activation.modules]
"@moruku36/persona-memory" = false
```

To uninstall, remove only the `persona-memory` directory created above and restart Sakana Code. If you added the workspace opt-out, you can remove just this module's entry. Your saved profiles are separate and will not be deleted.

## Usage

In Sakana Code:

```text
/persona
/persona set Answer in Japanese and put the main point first.
/remember Run the tests after changing this repository.
/forget Run the tests after changing this repository.
```

`/persona` only summarizes the saved files. The other commands ask the agent to edit the relevant section of the workspace-root `PERSONA.md`. Because this file can be committed, add `PERSONA.md` to `.gitignore` or `.git/info/exclude` if its contents should stay local.

### User-wide profile

The middleware can read but cannot write the user-wide file. Use the included Rust helper instead:

```sh
manage=plugins/persona_memory/manage/target/release/persona-memory-manage
$manage --scope global edit
$manage --scope global remember "Answer in Japanese"
$manage --scope global show
$manage --scope global clear
```

Use `--scope project` (the default) to manage `PERSONA.md` from the helper. If you copied the helper during installation, it can also be run as `"$dest/persona-memory-manage" ...`. A starter template is in [`PERSONA.md.example`](PERSONA.md.example).

## Storage and privacy

- Global: `~/.sakana/persona.md`; newly created global files are stored with `0600` permissions.
- Project: `<workspace>/PERSONA.md`; the user decides whether to commit it.
- Each file is limited to 16 KiB. Oversized files, symlinks, and invalid files are skipped. The model is told to prefer the project profile when saved preferences conflict.
- Saved content is included in model requests and sent to the configured provider. Do not store passwords, API keys, credentials, or sensitive personal information. `/forget` edits the profile; it does not erase past conversations or logs.
- WASI preopens are read-only roots, not file-level grants: the host exposes the workspace, `~/.sakana`, and `~/.agents` to middleware using WASI. This implementation opens only `PERSONA.md` and `~/.sakana/persona.md`; it does not link WASI networking, use the host's optional extra-LLM-call import, or write files. Install only middleware whose source you trust.
- A custom `SAKANA_HOME` is not exposed to this module; it reads the standard `~/.sakana` path.

Run the Rust helper tests with:

```sh
cargo test --manifest-path plugins/persona_memory/manage/Cargo.toml
```
