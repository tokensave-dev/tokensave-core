# Contributing to TokenSave Core

TokenSave Core owns code extraction, resolution, database and graph queries,
context, sync, watch scoping and grep annotation. Implement new features and
bug fixes here by default, with regression tests alongside the engine code.
MCP server and agent hook changes belong in
[tokensave-mcp](https://github.com/tokensave-dev/tokensave-mcp). Reserve
changes in the CLI repository for the CLI, agent integration installation, git
hooks, accounting, upgrades, telemetry and packaging. For work that crosses
these boundaries, land the core change and its tests first, then update
tokensave-mcp and the CLI with their dependencies and integration coverage.

Keep the public API and host behavior consistent with [docs/API.md](docs/API.md).
Changes to persisted state must preserve schema and channel compatibility or
provide an explicit migration. Constrain resource use on indexing and query
paths, and cover error paths for changes to locks, files or native code.

Run the relevant checks from the core checkout before opening a PR.

```sh
cargo fmt --all -- --check
cargo test --locked
cargo test --locked --no-default-features --features lite
cargo check --locked --all-targets --no-default-features --features medium
cargo audit --deny unsound --deny yanked
```

The required CI check runs a focused semantic graph suite on version-only
release PRs. Code changes exercise the same tests through the regular test
matrix. Keep new regression cases with their existing fixture suites.

| Regression | Integration test |
| --- | --- |
| Ambiguous call ownership and removal | `ambiguous_call_integrity_test` |
| Java method targets and superclass dispatch | `java_call_resolution_test` |
| Import aliases, cross-module calls, and external namesakes | `python_import_alias_test` |
| Rust crate boundaries and external receiver false positives | `rust_crate_boundaries_test` |
| Stale relationships and incremental versus full indexing | `sync_stale_edges_test` |

Releases are published to crates.io only; GitHub carries no release binaries
or other release assets (see [AGENTS.md](AGENTS.md)). Core and the CLI have
independent version numbers. Publish the tested core crate first, then update
the CLI's exact version requirement and lockfile. Validate the CLI's packaged
installation before releasing the CLI.

## Rust coding style

For Rust changes, follow the [Rust style guide in AGENTS.md](AGENTS.md#rust-style-guide). It covers which sources are in scope, which rules take precedence, and what authors and reviewers check.
