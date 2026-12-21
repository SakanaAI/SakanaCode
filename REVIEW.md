# Review Guidelines

This repository contains three subprojects: `core`, `cli`, and `sdk`.

## Common

Check whether each commit (or PR) is sufficiently focused. If needed, suggest
splitting it into several meaningful, smaller changes.

When a commit adds new functions or data types, check whether similar
functionality or types already exist in the codebase. If they do, suggest
reusing the existing infrastructure.

If a commit prepares for a larger feature, check whether the commit message
clearly explains the motivation.

See also the "Rust Style Guides" section in `AGENTS.md`.

## High-risk and shared surfaces

Changes to permissions, sandboxing, credential handling, public APIs, or wire
formats require an explicit review of their security and compatibility
implications by the relevant code owner.

Because `core` is also consumed by the desktop app, passing CLI tests alone is
not sufficient evidence that a shared behavior or contract is safe to change.
Identify affected consumers, run the relevant contract and binding checks, and
document any remaining verification gaps.
