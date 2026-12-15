# Sakana Code plugin protocols

This directory is the language-neutral source of truth for JSON exchanged
between Sakana Code and Wasm plugins. Schemas use JSON Schema Draft 2020-12 and are
versioned independently for each plugin API.

WIT and JSON Schema have separate responsibilities:

- `core/wit` defines component exports, host imports, and their primitive
  ABI parameters.
- `protocol` defines the JSON carried in parameters whose WIT type is
  `string`.
- Each language uses its ecosystem's schema generator and adds only
  language-specific runtime behavior around the generated DTOs.

## Maintainer commands

```sh
./protocol/check-contracts.sh
```

The script requires `jsonschema-cli` and `jq`. It validates every positive and
negative example against the matching API contract. Language-specific
generators are intentionally separate from this language-neutral validation
command.

Each crate that generates DTOs at compile time carries a copy of the schemas it
reads, because its generator takes a crate-relative path and a published crate
carries only its own directory: `core/protocol/` and `sdk/rust/protocol/`. The
script fails when a copy differs from the schema above, so change a schema here
and copy it over every copy.

## Compatibility policy

The `v0` schemas describe the existing wire format. Readers should tolerate
unknown object properties so fields can be added compatibly. Required fields,
discriminator values, and existing field types cannot change without a new
protocol version.

The schemas intentionally describe protocol-owned JSON only. Tool arguments,
plugin parameters, middleware state, engine sub-task parameters, and tool
results may be application-defined JSON and therefore remain unconstrained.
