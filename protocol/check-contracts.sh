#!/usr/bin/env bash
#
# Validate protocol/testdata against the JSON Schema contracts.
#
# Every JSON under protocol/testdata/<valid|invalid>/<api>/<version>/**.json is
# validated with jsonschema-cli against a contract defined in
# protocol/<api>-api.<version>.contracts.json. Files under `valid/` must pass and
# files under `invalid/` must fail; either expectation being violated fails CI.
#
# Both an invalid instance and an operational error produce a non-zero exit,
# so parse the machine-readable `--output flag` payload with jq to distinguish
# an expected negative example from a broken validation command.
set -euo pipefail

protocol_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$protocol_dir"

# Map a testdata file to the contract that should validate it. The key is
# "<api>:<path below the version directory>"; only this mapping is
# hand-maintained, everything else is derived from the path.
contract_name_for() {
  case "$1:$2" in
    engine:submissions/*)           echo submission ;;
    engine:llm-result/*)            echo llm-result ;;
    engine:tool-call*.json)         echo tool-call ;;
    engine:compaction-params*.json) echo compaction-params ;;
    middleware:events/*)            echo event ;;
    middleware:responses/*)         echo response ;;
    middleware:message*.json)       echo message ;;
    tool:*)                         echo response ;;
    *) return 1 ;;
  esac
}

# The wrapper must live beside the contracts files so that its relative
# $ref (e.g. "engine-api.v0.contracts.json#/$defs/...") resolves locally
# instead of being fetched over the network.
wrapper="$(mktemp "$protocol_dir/.contract-wrapper.XXXXXX")"
trap 'rm -f "$wrapper"' EXIT

valid_count=0
invalid_count=0

for kind in valid invalid; do
  base="testdata/$kind"
  [ -d "$base" ] || continue
  while IFS= read -r file; do
    rel="${file#"$base/"}"          # <api>/<version>/<subpath>
    api="${rel%%/*}"
    rest="${rel#*/}"                # <version>/<subpath>
    version="${rest%%/*}"
    subpath="${rest#*/}"            # path below the version directory

    if ! contract="$(contract_name_for "$api" "$subpath")"; then
      echo "::error file=$file::no contract mapped for this path"
      exit 1
    fi

    contracts_file="${api}-api.${version}.contracts.json"
    if [ ! -f "$contracts_file" ]; then
      echo "::error file=$file::missing contracts file $protocol_dir/$contracts_file"
      exit 1
    fi

    # jsonschema-cli cannot target a subschema on the command line, so point a
    # tiny wrapper schema at the chosen contract.
    printf '{"$schema":"https://json-schema.org/draft/2020-12/schema","$ref":"%s#/$defs/%s"}\n' \
      "$contracts_file" "$contract" > "$wrapper"

    output="$(jsonschema-cli validate --output flag "$wrapper" -i "$file" 2>&1 || true)"
    if ! verdict="$(printf '%s' "$output" | jq -r 'if (.payload.valid | type) == "boolean" then .payload.valid else error("missing boolean verdict") end' 2>/dev/null)"; then
      echo "::error file=$file::jsonschema-cli did not return a verdict: $output"
      exit 1
    fi

    expected=$([ "$kind" = valid ] && echo true || echo false)
    if [ "$verdict" != "$expected" ]; then
      echo "::error file=$file::expected $kind (valid=$expected) against contract '$contract' but got valid=$verdict"
      exit 1
    fi

    if [ "$kind" = valid ]; then
      valid_count=$((valid_count + 1))
    else
      invalid_count=$((invalid_count + 1))
    fi
  done < <(find "$base" -type f -name '*.json' | sort)
done

# Each crate compiles against a copy of the schemas beside it, because its
# schema generator takes a crate-relative path and a published crate carries
# only what is under its own directory. Keeping the copies real files (rather
# than symlinks, which a Windows checkout writes out as text stubs) means they
# can drift from the source of truth; that fails here.
for copy in ../core/protocol/*.json ../sdk/rust/protocol/*.json; do
  name="$(basename "$copy")"
  if ! cmp -s "$copy" "$name"; then
    echo "::error file=$copy::stale copy of protocol/$name; copy the schema over it again"
    exit 1
  fi
done

echo "protocol contracts hold: $valid_count positive and $invalid_count negative examples validated"
