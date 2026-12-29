# TokenSave Core architecture

`tokensave-core` is the single implementation of TokenSave's code intelligence
engine. It was extracted from the `tokensave` CLI at commit `b498556c`
(7.18.1). The CLI, future plugins and other integrations consume it; it
depends on none of them.

## Dependency direction

```mermaid
flowchart LR
    CLI["tokensave (CLI + MCP server)"] --> CORE["tokensave-core"]
    PLUGINS["tokensave-plugins"] -.->|"planned: via tokensave serve or the crate"| CORE
    FUTURE["future integrations"] -.-> CORE
    CORE --> LIBSQL["libsql (patched)"]
    CORE --> TS["tree-sitter + grammars"]
```

The core has no dependency on `tokensave`, its MCP layer or agent integrations.
That is checked mechanically: the core builds and tests standalone
(`cargo test` in this repository), and none of its sources name a CLI module.

## Before and after

```mermaid
flowchart TB
    subgraph before["Before: one crate (tokensave 7.18.1)"]
        direction TB
        B_MAIN["main.rs / cli.rs / commands"] --> B_MCP["mcp, agents, hooks, accounting, cloud, ..."]
        B_MCP --> B_ENGINE["tokensave, db, extraction, resolution, graph, context, sync, config, ..."]
        B_ENGINE -.->|"37 back-references"| B_MCP
    end
    subgraph after["After: two crates"]
        direction TB
        A_MAIN["tokensave: main.rs / cli.rs / commands"] --> A_APP["tokensave: mcp, agents, hooks, accounting, cloud, ..."]
        A_APP --> A_FACADE["tokensave lib: pub use tokensave_core::{db, graph, ...}"]
        A_FACADE --> A_CORE["tokensave-core"]
    end
```

Before the split, the 57 top-level modules formed one strongly connected
component. Only 37 references crossed from engine modules into application
modules. They were cut as follows:

| Back-reference | Resolution |
|---|---|
| `agents::home_dir` (config, state_dir, user_config) | moved to `host::home_dir` |
| `cloud::is_beta` (db compatibility, config) | moved to `host::is_beta`, driven by the host version |
| `cloud::is_newer_version` (user_config) | moved to `host` with `parse_version`, `bump_kind`, `BumpKind` |
| `mcp::fs_watch::{MAX_PENDING_PATHS, MAX_WATCHED_DIRS}` | defined in `tokensave::watch`; the CLI watcher imports them |
| `profile::sharing::after_flush` (flush thread) | `profile::set_flush_hook`; the CLI registers sharing |
| `profile::export` → `mcp::tools::get_tool_definitions` | `export` stays in the CLI |
| `dotnet` tests → `mcp::handle_tool_call` | engine half stays; MCP half is a CLI test |
| `env!("CARGO_PKG_VERSION")` in persisted state | `host::version()` (see below) |

## Module map

| Area | Modules |
|---|---|
| Engine facade | `tokensave` (`TokenSave`: init/open, index, sync, search, graph queries, rename, watch planning, branch runtime) |
| Parsing | `extraction` (50+ language extractors, feature-gated), `extraction_worker` (subprocess pool), `language_detection`, `project_manifest`, `go_import` |
| Resolution | `resolution` (cross-file references, frameworks) |
| Storage | `db` (libSQL connection, migrations, compatibility preflight, queries), `db_integrity`, `integrity`, `verify` |
| Graph and context | `graph` (traversal, SCC/cycles, health, queries), `context` (builder, ranking, formatting), `redundancy`, `blame_engine`, `edge_audit`, `quality_diff`, `derive_table` |
| Sync | `sync` (hashing, stale/new/removed detection), `cancel` |
| Configuration and state | `config` (project config, state dir layout), `user_config` (machine settings), `state_dir`, `docs`, `branch`, `branch_meta`, `worktree` |
| Resources | `cpu`, `memory`, `hardware`, `global_benchmark`, `memstats`, `runtime_telemetry`, `servers` |
| Diagnostics and profiling | `diagnostics` (compiler diagnostics drivers), `diagnose`, `profile` (recorder, storage, reports), `debug_log` |
| Interchange (experimental) | `graphify`, `scip`, `okf`, `grep_annotate`, `dotnet` |
| Agent integration policy | `search_fallback` (scoped native-search fallback, retry and cooldown) |
| Host identity | `host` |

The CLI keeps `mcp`, `agents`, `hooks`, `accounting`, `cloud`, `global_db`,
`display`, `monitor`, `caveman`, `auto_init`, `bench`, `clean`, `doctor`,
`index_scope`, `purge`, `upgrade`, `vulnerability`, `profile::{export,
sharing}` and the binary modules.

## Engine lifecycle

- **One handle per project.** `TokenSave::open`/`init` loads configuration,
  runs the database compatibility preflight and migrations, and opens one
  libSQL connection pool. Query methods take `&self`, so one handle serves
  concurrent requests (share it by reference or behind an `Arc`; it is not
  `Clone`). The MCP server owns one per served graph and `BranchRuntime`
  caches handles for other tracked branches. Nothing creates a new engine per
  request.
- **Multiple repositories** are independent `TokenSave` handles, each with its
  own `.tokensave/` state (or a relocated state dir, see `state_dir`).
  `graph_root` queries in the MCP layer open them on demand.
- **Writers** are serialized by the sync lock (`try_acquire_sync_lock`) and the
  branch operation lock, both cross-process. Readers do not take them.
- **Extraction changes and existing indexes.** A sync skips files whose content
  is unchanged, so their rows stay as an older extractor or grammar wrote them.
  Where that matters, the language has a revision in `tokensave::indexing`
  (such as `JS_EXTRACTION_REVISION`); raising it makes the next sync re-extract
  that language's files. Swift has none: an existing index gets the results of
  a new Swift grammar or extractor file by file as the files change, or all at
  once from a forced reindex (`tokensave sync --force`).
- **Extraction isolation.** When the running executable is named `tokensave`,
  extraction runs in `tokensave extract-worker` subprocesses so a crashing
  grammar cannot take the host down. Any other host gets in-process extraction
  guarded by `catch_unwind` (the existing defense in depth).
  `TOKENSAVE_DISABLE_SUBPROCESS=1` forces in-process mode.
- **Shared caches and pools.** CPU pools (`cpu::CpuUsage`) are process-wide and
  lazily created per profile; the profiler recorder is a process-wide
  singleton.
- **Shutdown.** `cancel` holds the process-wide cancellation flag that long
  operations poll; dropping `TokenSave` closes its connections. The core starts
  no background tasks of its own except the profiler flush thread
  (`profile::Profiler`), which stops on `shutdown`/drop.
- **No daemon.** The extraction added no daemon or transport. Long-lived serving
  remains `tokensave serve` (MCP over stdio), which owns the handles above.

## Host identity and versions

The engine stamps a version into persisted state: `last_full_index_version`
metadata, `last_indexed_version` in `.tokensave/config.json`, the dirty
sentinel, server registrations and the state-dir manifest. It also derives the
update channel from that version: prerelease versions use `.tokensave/beta/`.
`last_indexed_version` is compared with the running version (`bump_kind`) to
decide on forced reindexes, so writer and reader must agree.

- `host::version()` returns the version registered with `host::set_version`,
  or `DEFAULT_HOST_VERSION` (7.18.1, the CLI release whose state format the
  engine writes) when none was registered.
- The CLI registers `env!("CARGO_PKG_VERSION")` first thing in `main`.
- The core has its own version (`CORE_VERSION`, starting at 0.1.0),
  independent of the CLI. It is never stamped into persisted state, so
  library callers that never register a version (tests, embedders) write the
  same markers as the CLI release they match.

## Features

`default = ["full"]`, with the same `lite`, `medium`, `full` and `lang-*`
features as the CLI; the CLI forwards each of its features here. `clap` adds
`clap::ValueEnum` derives to `CpuUsage`, `debug_log::Level`, `dotnet::Query`
and `profile::Mode` for command-line front ends.

## Build

`build.rs` compiles the vendored WGSL, ActionScript and GDScript grammars when
their features are enabled; only this crate may compile them, or the final
link would see each symbol twice. `vendor/libsql` is the patched libsql 0.10.0
(#367, #704); `[patch.crates-io]` applies it to standalone builds, and the CLI
applies its own identical copy as the root package.

## Plugin integration plan

The plugins in `tokensave-plugins` are still at the planning stage (agent
guidance only, no code), so nothing there needs to change yet. Planned
integration, by plugin:

| Plugin | Consumes the engine through | Notes |
|---|---|---|
| Claude Code | `tokensave serve` (MCP over stdio), configured by the plugin manifest | Hooks call `tokensave` subcommands; no in-process engine. |
| Codex | `tokensave serve` via Codex MCP config | Same tool names and schemas as today. |
| GitHub Copilot CLI | `tokensave serve` via Copilot MCP config | |
| Cursor | `tokensave serve` via `.cursor/mcp.json` | |
| OpenCode | `tokensave serve` via OpenCode MCP config | |
| Pi | `tokensave serve`; optionally a native helper linking `tokensave-core` | Pi extensions run in Node; an in-process engine would need a native addon or a Rust sidecar. |
| `shared` | Version/compatibility checks via `tokensave --version` and `host::bump_kind` semantics | A Rust shared layer can depend on `tokensave-core` directly. |

Plugins that need the engine in-process should depend on `tokensave-core`,
hold one `TokenSave` per project for the life of the process, and call
`host::set_version` only if they ship in lockstep with the CLI (otherwise the
default `DEFAULT_HOST_VERSION` is correct). They should not start a second engine per
request.

## Decisions

- [ADR 0001: Repository-scoped engine, worktree isolation and multi-agent
  concurrency](adr/0001-repository-scoped-engine.md): one independent index
  per checkout, no implicit cross-checkout serving, an embedded engine with
  no daemon, and the constraints that worktree overlays must meet.
