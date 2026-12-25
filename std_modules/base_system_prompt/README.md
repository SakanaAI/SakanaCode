# base_system_prompt

`base_system_prompt` is an embedded Sakana Code middleware that renders the leading
system prompt from a MiniJinja template before every model call. The rendered
template is authoritative: the previous base system prompt is not appended.

It runs at `model.before_call` with `priority = 100`, before the embedded
`agents_md_loader` module (default priority `0`). The loader therefore receives
the rendered prompt and appends project `AGENTS.md` instructions to it.

## Template parameter

The manifest supplies the template through:

```toml
[parameters]
template = """
You are a coding agent working in {{ project_name }} at {{ cwd }}.
"""
```

Available variables:

- `cwd`: workspace path
- `project_name`: last component of `cwd`
- `active_model`: active model name when the host provides one, otherwise `""`
- `active_model_metadata`: the active model's catalog entry (`id`,
  `context_window`, `is_representative`, `is_preferred`, `disabled`). A catalog
  miss carries the id alone; it is null only when the host has no model
- `reasoning_effort`: the reasoning effort sent with model requests, or `""`
  when the model accepts none
- `is_subagent`: whether the current session is a nested agent
- `original_system_prompt`: leading system prompt before this module runs
- `session_id`, `turn_id`, `timestamp_ms`
- `current_date`: today's date in UTC (`YYYY-MM-DD`); it changes once a day,
  so the rendered prompt stays cacheable
- `user_message`: most recent user-role message content
- `messages`: model messages (`role`, `content`, `tool_calls`, `tool_call_id`)
- `tools`: available tool summaries (`name`)

Missing or empty templates are silent no-ops. Invalid parameters, undefined
variables, invalid templates, or empty rendered results emit a warning and
leave the current system prompt unchanged.

## Per-project override using the embedded binary

The host registers project modules after embedded modules, and re-registering
the same `name` replaces the embedded manifest while retaining its compiled
WASM bytes. A project can therefore customize only the manifest and template:

```toml
# .sakana/base_system_prompt.toml
name = "base_system_prompt"
version = "0.1.0"
kind = "middleware.wasm_module"
api_version = "1.0.0"
source = "embedded:base_system_prompt.wasm"
trust = "sandboxed-runtime"
priority = 100

[links]
wasi = true

[contributes]
hooks = ["model.before_call"]

[permissions]
middleware_actions = ["model.system.replace"]

[parameters]
template = "You are a coding agent working in {{ cwd }}."
```

Then enable it for the project in `.sakana/config.toml`:

```toml
[runtime.middleware]
enabled = true

[runtime.middleware.modules]
"@std/base-system-prompt" = true
```

When the entire middleware subsystem is disabled, neither this module nor
`agents_md_loader` runs, so the host's built-in minimal system prompt remains
the fallback.
