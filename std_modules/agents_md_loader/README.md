# AGENTS.md loader middleware

A Sakana Code WASM middleware (Rust) that appends the project's `AGENTS.md` to the
base system prompt **before every model call**.

## What it does

- Hook point: `model.before_call`.
- On each turn it reads `event.runtime.cwd` and tries to open `AGENTS.md` there
  and in each parent directory up to the top of the Git checkout. Outside a Git
  checkout, and on Windows, it reads only `${cwd}/AGENTS.md`.
- If a non-empty file exists, it reads the assembled request's first
  `system` message from the `model.before_call` payload, appends a short
  `AGENTS.md` provenance header plus the file contents, outermost file first,
  and returns a `model.system.replace` action with the combined prompt.
- The host then replaces only the leading/base system message content. User,
  assistant, tool messages, and tool calls are left untouched. If there is no
  system message, the host inserts one.
- If there is no `AGENTS.md` (or it is empty), it returns no actions.

## Build

Requires [`cargo component`](https://github.com/bytecodealliance/cargo-component).
Build through the manifest-driven CLI from the repository root:

```sh
cargo install cargo-component
sakana module build std_modules/agents_md_loader/manifest.toml
```

This produces `agents_md_loader.wasm` next to `manifest.toml`.

## Enable in a project

The middleware is registered by the process. Its project-local switch lives at
`<project>/.sakana/config.toml`:

```toml
[runtime.middleware]
enabled = true

[runtime.middleware.modules]
"@std/agents-md-loader" = true
```

## Capabilities / security

- The manifest sets `[links] wasi = true` so the module can read files.
- The host preopens the project cwd **read-only** and mounts it at the exact
  path passed via `event.runtime.cwd`, so the module can open `${cwd}/AGENTS.md`
  directly. No write access and no network access are granted.
- `wasi_project_root = true` in `[links]` does the same for the Git checkout
  around the cwd. Modules without it read only the cwd.
- Only `model.system.replace` is permitted; any other action the module might
  emit is dropped by the host permission gate.

## Notes / limits

- The combined replacement prompt must fit within the host rewrite cap and the
  module output cap (`limits.max_output_bytes`, 256 KiB by default). Raise the
  limit in `manifest.toml` if you need bigger files.
- If the files do not fit together, the outermost ones are left out with a
  warning in the log.
