---
name: sakanacode
description: User guide and reference for Sakana Code (Desktop app, interactive CLI, headless execution, slash commands, shortcuts, permissions, skills, and plugins). Use this when a user asks what Sakana Code is or how to use its CLI or features.
description_localized:
  ja: Sakana Codeのユーザーガイドおよびリファレンス（デスクトップアプリ、インタラクティブCLI、ヘッドレス実行、スラッシュコマンド、ショートカット、権限、スキル、プラグイン）。ユーザーがSakana Codeとは何か、またはそのCLIや機能の使い方を尋ねた際に使用する。
user-invocable: false
---

# Sakana Code

Sakana Code is a customizable AI coding and knowledge agent developed by Sakana AI, available as a **macOS Desktop App (GUI)** and a **Terminal CLI (`sakana`)** for macOS and Linux. Both surfaces share the same Rust core (`sakanacode-core`).

(When running in the Desktop GUI, also read `builtin:sakanacode_gui` for GUI-specific navigation, localization, and shortcuts.)

## Key facts

- **Platforms:** The Desktop app runs on macOS (universal binary). The terminal CLI (`sakana`) runs on macOS and Linux.
- **Sign-in:** Authenticate via browser (`sakana login` in CLI, or **Settings → Account → Sign in** in the GUI) or paste an API key (`sakana login --manual`, `SAKANA_API_KEY`, or the API Key field in **Settings → Account**). Signed macOS builds share credentials via the macOS Keychain (`sakanacode`).
- **UI language:** English and Japanese (follows OS language by default; configurable in **Settings → General → Language**).
- **Models & Effort:** Defaults to Sakana AI's `Fugu Max` model optimized for agentic coding and tool use, with selectable reasoning effort (`high`, `xhigh`).

## Interactive CLI (`sakana` TUI)

- `sakana` — Launch interactive TUI in the current directory (`-C <dir>` to specify workspace).
- `sakana resume` — Open interactive picker to reopen a past session (`sakana resume --last` for most recent, or `sakana resume "<name or id>"`).
- `sakana doctor` — Verify configuration, credentials, and sandbox support.
- `sakana update` — Update to the latest CLI release.

### CLI Slash Commands

| Command | Description |
| --- | --- |
| `/help` | List all slash commands and keyboard shortcuts |
| `/status` | Show active session, model, effort, workspace, permission mode, network, and web search state |
| `/usage` | Show plan usage percentages and window/weekly reset timers |
| `/model [name]` | Open the model and reasoning effort picker |
| `/effort [level]` | Switch reasoning effort (`high`, `xhigh`) |
| `/compact` | Compact the conversation history to free up context |
| `/copy` | Copy the last response to the clipboard |
| `/edit [seed]` | Edit the prompt draft in `$VISUAL` or `$EDITOR` |
| `/clear` | Clear the screen and start a fresh chat session |
| `/resume` | Reopen a past session in this workspace |
| `/rename <name>` | Name the current session so `/resume` can find it |
| `/login` / `/logout` | Sign in or remove the stored API key |
| `/exit` (or `/quit`) | Quit Sakana Code |

### CLI Keyboard Shortcuts

- `Enter`: Submit prompt (or insert newline after trailing `\`).
- `Shift+Enter` / `Alt+Enter` / `Ctrl+Enter` / `Ctrl+J`: Insert newline without sending.
- `Up` / `Down`: Recall previous / next prompt from history (at top/bottom edge of draft).
- `Shift+Tab`: Switch permission mode between `workspace-write` and `read-only` (from `full-access`, back to `workspace-write`).
- `Ctrl+G`: Edit current prompt in `$VISUAL` or `$EDITOR`.
- `Ctrl+O`: Open the tool call view: every tool call this session, the selected one with its full command and output (`Esc` returns to the chat; the turn keeps running).
- `Ctrl+Z`: Undo last composer edit.
- `Alt+Left` / `Alt+Right` (`Alt+B` / `Alt+F`): Move cursor by word.
- `Ctrl+A` / `Ctrl+E`: Jump to start / end of line.
- `Ctrl+W` / `Ctrl+U` / `Ctrl+K`: Delete word backward / kill to start or end of line.
- `Esc`: Interrupt running response, close modal, or clear draft.
- `Ctrl+C`: Interrupt running turn, clear non-empty input, or press twice on empty input to quit.
- `Ctrl+D`: Interrupt running turn, or quit immediately when composer is empty.

## Headless & Scripting (`sakana exec` / `-p`)

- `sakana exec "<prompt>"` or `sakana -p "<prompt>"`: Run one turn non-interactively and print the final response to `stdout`.
- `echo "review the current git diff" | sakana -p` (or `cat prompt.txt | sakana exec -`): Read the prompt from `stdin` when `PROMPT` is omitted or `-`.
- `--json`: Emit machine-readable JSONL event stream on `stdout`.
- `-o, --output-last-message <PATH>`: Save the final assistant message to `<PATH>`.
- `--permission-mode <read-only|workspace-write|full-access>` (or `--yolo` for `full-access`).
- `--deny-network`: Block network access in sandboxed shell commands (allowed by default).
- `--model <NAME>`, `--effort <high|xhigh>`, `--no-web-search`, `-C / --cwd <DIR>`.

## Configuration & Storage Paths (`$SAKANA_HOME`, default `~/.sakana`)

| Item | Path |
| --- | --- |
| User config | `~/.sakana/config.toml` |
| Session transcripts | `<project>/.sakana/sessions/<id>.jsonl` |
| User skills | `~/.sakana/skills/<name>/SKILL.md` |
| Shared user skills | `~/.agents/skills/<name>/SKILL.md` |
| Project skills | `<project>/.sakana/skills/<name>/SKILL.md` |
| Shared project skills | `<project>/.agents/skills/<name>/SKILL.md` |
| Project instructions | `<project>/AGENTS.md`, and in a Git repository on macOS and Linux also those of the parent directories up to its top |
| Custom GUI CSS | `~/.sakana/custom.css` |
| Application log | `~/.sakana/application-log.txt` |
| CLI log | `~/.sakana/cli-log.txt` |

### Configuration Reference (`config.toml`)

Sakana Code accepts hand-authored TOML configuration at the global level (`~/.sakana/config.toml` or `$SAKANA_HOME/config.toml`) and the project level (`<workspace>/.sakana/config.toml`). Secrets such as API keys are stored in the OS Keychain or `~/.sakana/credentials.json` and are **never** stored in `config.toml`.

**Precedence:**
For settings available from multiple sources: explicit CLI flags > environment variables > the applicable config file > built-in defaults. Project configuration controls middleware activation only; it does not override global settings.

**Supported sections and keys:**
- `[runtime.client]` (Global)
  - `web_search = true|false`: Enable/disable server-side web search tool by default in the CLI (default: `true`; overridden by `--no-web-search`).
- `[runtime.context]` (Global)
  - `auto_compact_tokens = <int>`: Custom token threshold triggering automatic conversation history compaction.
- `[runtime.tool_activation.modules]` (Global)
  - `"<module-id>" = true|false`: Enable or disable specific tool modules (e.g., `"@std/fs" = true`, `"@std/continue" = false`).
- `[runtime.tool_services."<module-id>"]` (Global)
  - `"<service-id>" = true|false`: Granular service toggles for multi-service modules (e.g. Google Workspace).
- `[runtime.component_parameters.components."<module-id>"]` (Global)
  - Overrides for extension manifest `[parameters]` (e.g., `max_bytes = 40000` for `@std/output-limit`).
- `[runtime.middleware_activation]` (Project: `<workspace>/.sakana/config.toml`)
  - `enabled = true|false`: Master switch for all middleware in the workspace.
  - `[runtime.middleware_activation.modules]`: `"<module-id>" = true|false` (projects are opt-out; omitted modules stay enabled).

**Example `~/.sakana/config.toml` (Global):**
```toml
[runtime.client]
web_search = true

[runtime.context]
auto_compact_tokens = 272000

[runtime.tool_activation.modules]
"@std/fs" = true
"@std/shell" = true
"@std/continue" = false

[runtime.component_parameters.components."@std/output-limit"]
max_bytes = 40000
```

**Example `<workspace>/.sakana/config.toml` (Project, committed to git):**
```toml
[runtime.middleware_activation]
enabled = true

[runtime.middleware_activation.modules]
"@std/agents-md-loader" = true
"@std/read-before-write" = true
"@std/output-limit" = false
```

## Extending Sakana Code

- **Middleware** (`middleware.wasm_module`): Runs at hooks (`model.before_call`, `tool.before_execute`, etc.) to inspect/modify prompts, inject tools, or gate tool execution.
- **Tools** (`tool.wasm_module`): Add portable Wasm tools callable by the model.
- **Engine** (`engine.wasm_module`): Customizes the agent turn loop.
- **UI plugins** (`ui.plugin`): Render sandboxed HTML/JS in designated Desktop UI slots.
- **Skills**: Markdown files under `skills/<name>/SKILL.md` in either `.sakana` or `.agents`, in your home or project directory. Project skills override user skills with the same name; within each scope, `.agents` wins.
- **Reporting issues**: In the Desktop app, open **Settings → Contact us** to send feedback with optional diagnostics and logs attached.
