# 2026-12-18: Decision on Rust Crate Versions

## Background

This project currently consists of three open-source crates (`sakanacode-core`,
the `sakanacode` CLI, and `sakanacode-sdk`) and one proprietary crate for the
GUI. All four crates follow Semantic Versioning (SemVer) and use `0.Y.Z`
versions because the project is still in beta.

## Existing Policy

For each release, we increment either `Y` or `Z`: `Z` when there are no 
backward-incompatible changes, and `Y` otherwise.

## Question

The question is how the versions of the four crates should be synchronized.

One option is to version each crate independently. For example, if 
`sakanacode-core` has a backward-incompatible change, we would increment its `Y`
version while incrementing the other crates' `Z` versions. However, the version
numbers would drift apart, making it harder in practice to determine which
versions of the crates are compatible.

## Decision

Keep the version numbers of all four crates synchronized. Whenever any crate is
released, update all four in the same release cycle. Determine the increment
based on the most significant change across the crates: increment `Y` if any
crate has a backward-incompatible change; otherwise, increment `Z`.

This means that a crate with no code changes may still receive a version
increment. The trade-off is intentional: keeping the versions aligned makes it
easier to identify compatible versions of the crates and avoids the overhead of
managing version drift.
