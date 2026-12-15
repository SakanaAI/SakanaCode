#!/usr/bin/env sh
#
# Build the read_before_write WASM component and place the artifact next to the
# manifest. Requires `cargo component` (https://github.com/bytecodealliance/cargo-component).
#
#   cargo install cargo-component
#
set -eu

cd "$(dirname "$0")"

if command -v wasm-tools >/dev/null 2>&1; then
  # if wasm-tools is available, rebuild wit.
  # this is not always necessary because wit files are checked-in in the repo.
  wasm-tools component wit ../../core/wit/middleware/middleware.wit --out-dir ./wit
fi

cargo component build --release

# Copy the produced component next to the manifest as the source path expects.
cp target/wasm32-wasip1/release/read_before_write.wasm ./read_before_write.wasm

echo "built: $(pwd)/read_before_write.wasm"
