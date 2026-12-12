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

Releases are published to crates.io only; GitHub carries no release binaries
or other release assets (see [AGENTS.md](AGENTS.md)). Core and the CLI have
independent version numbers. Publish the tested core crate first, then update
the CLI's exact version requirement and lockfile. Validate the CLI's packaged
installation before releasing the CLI.
