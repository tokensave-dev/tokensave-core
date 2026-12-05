# TokenSave Core extraction — implementation progress

Core extraction is merged in [PR #3](https://github.com/tokensave-dev/tokensave-core/pull/3).
[Core 0.1.0](https://crates.io/crates/tokensave-core/0.1.0) is published from
`97ae508` and includes the C#/.NET 11 port. The CLI integration is tracked
in [issue #1312](https://github.com/tokensave-dev/tokensave-cli/issues/1312).
It starts from current CLI master and pins the published registry crate.
The sections below record the earlier extraction prototype and its results.

## Repositories and branches

| Repo | Path (relative to `tokensave-dev/`) | Working branch | Base |
|---|---|---|---|
| tokensave-cli | `tokensave-cli/` | `feature/tokensave-core-integration` | `origin/master` @ `b498556c251e21f48d423fc7d2c0bbccb06bf39b` |
| tokensave-core | `tokensave-core/` | `feature/engine-extraction` | `chore/ignore-tokensave-state` @ `29d8d74` |

- CLI was on `fix/read-line-range-aliases` @ `685710fe` (clean tree, 0 commits
  ahead of its merge base). That branch and `stash@{0}` (autostash) are untouched.
- Local `master` (`da084eff`) is one commit behind `origin/master`; not modified.
- Baseline commit for all comparisons: **`b498556c`** ("chore: update star history").

## TokenSave tooling (development binary)

- Installed stable binary: `~/.cargo/bin/tokensave` **7.18.1** — never replaced.
  Experimental builds run only from `target/` with isolated `HOME`.
- The MCP server in the agent session is rooted at `tokensave-dev/.github`;
  every CLI/core query must pass `graph_root`.
- CLI index (`tokensave-cli/.tokensave/`):
  - The pre-existing `tokensave.db` failed `integrity-check` (`outcome: corrupt`,
    freelist/rowid damage), was built by 7.17.3 with a stale `root_dir`
    (`…/repository/tokensave`). With user approval it was **moved, not deleted**,
    to `.tokensave/backup-corrupt-20261204/` (with its `branch-meta.json`,
    `dirty`, WAL/SHM and a config copy). `.tokensave/beta/` left untouched.
  - `config.json` `root_dir` corrected to the current path.
  - Fresh index built with `tokensave init --no-git-hook` (1089 files, 35 207
    nodes, 86 445 edges, 14 s); default entry `master`; feature branch tracked
    with `tokensave branch add feature/tokensave-core-integration`.
- Core index (`tokensave-core/.tokensave/`): pre-existing, valid, tracks `main`
  and `chore/ignore-tokensave-state`. Track `feature/engine-extraction` with
  `tokensave branch add` once code lands, then `tokensave sync`.

### Fallbacks to non-TokenSave tools

| What | Why |
|---|---|
| `grep -oP 'crate::\w+'` module dependency matrix | Needs a regex over Rust paths; `tokensave_dsm` gives directory clusters, not module→module `crate::` edges. |
| `grep` for `env!(`/`include_str!(`/`clap::` audits | Regex over macro invocations. |
| `git archive` to copy modules | File move, not code intelligence. |

### TokenSave limitations observed (potential improvements, not in scope)

1. A corrupt project DB surfaces only as a raw SQLite error from the MCP
   (`database disk image is malformed (operation: refresh_trait_dispatch_callers)`)
   instead of a hint to run `integrity-check`/rebuild.
2. `.tokensave/config.json` keeps an absolute `root_dir` that silently goes
   stale when the repository is moved.

## Baseline (before any change, commit `b498556c`)

- `cargo test --workspace --locked --features test-transport --no-fail-fast`
  with `HOME=<scratch>` (real `CARGO_HOME`/`RUSTUP_HOME`):
  **5439 passed, 0 failed, 4 ignored**, 17 test binaries, wall 2m59s (warm target).

## Architecture decisions

1. **Boundary.** Module dependency analysis showed all 57 top-level modules form
   one strongly connected component, but only 37 references cross from the
   engine to application modules. Core = 46 modules (see `docs/ARCHITECTURE.md`);
   CLI keeps `mcp`, `agents`, `cloud`, `accounting`, `hooks`, `display`,
   `global_db`, `caveman`, `monitor`, `auto_init`, `bench`, `clean`, `doctor`,
   `index_scope`, `purge`, `upgrade`, `vulnerability`, and the binary modules.
2. **Path-preserving facade.** Core modules keep their names at the core crate
   root, so internal `crate::db::…` paths are unchanged. The CLI library
   re-exports them (`pub use tokensave_core::db;`), so every `tokensave::db::…`
   path used by `main.rs`, tests, and benches keeps compiling — no duplicate code.
3. **Back-edges cut** by moving tiny helpers into core:
   - `agents::home_dir`, `cloud::{is_beta, parse_version, is_newer_version,
     bump_kind, BumpKind}` → `tokensave_core::host` (CLI re-exports them).
   - `mcp::fs_watch::{MAX_PENDING_PATHS, MAX_WATCHED_DIRS}` →
     `tokensave_core::tokensave::watch` (CLI watcher imports them).
   - `profile::{export, sharing}` stay in the CLI (they need MCP tool
     definitions and HTTP); the CLI's `profile` module glob-re-exports core's.
   - `dotnet` unit tests that went through `mcp::handle_tool_call` keep their
     engine assertions in core; the MCP assertions move to a CLI test.
   - `env!` in persisted state → `host::version()`; `clap` derives optional.
4. **Version identity.** Engine code stamped `env!("CARGO_PKG_VERSION")` into
   persisted state (index metadata, `last_indexed_version`, server registry,
   dirty sentinel, state dir) and derived the beta channel from it. Inside core
   that would resolve to the core's version, so all such sites now call
   `host::version()`; the CLI calls `host::set_version(env!("CARGO_PKG_VERSION"))`
   at startup. The core is versioned independently (0.1.0 is the first
   crates.io release); the default stamp is `host::DEFAULT_HOST_VERSION`
   (7.18.1), so unregistered hosts write the same markers as that CLI
   release. The CLI's lockstep test must become a check that its version is
   not older than `DEFAULT_HOST_VERSION`.
5. **`clap`** is an optional core feature (`clap`) that only adds `ValueEnum`
   derives; the CLI enables it. Runtime name parsing no longer needs clap.
6. **MCP layer stays in the CLI** (protocol, tool schemas, accounting, agent
   integrations). Query logic still embedded in MCP handlers is tech debt to
   move into core APIs before plugins need it.
7. Vendored tree-sitter grammars move to core (the CLI must not also compile
   them, or the link sees duplicate symbols). `vendor/libsql` is **copied**:
   the CLI keeps its own (its root `[patch]` governs the CLI build and
   `tests/vendored_libsql_test.rs`, the `db-compat` benchmark and CI filters
   read it); core's copy serves standalone builds. Delete both together when
   upstream libsql ships the #704 fix.
8. `UserConfig` is `#[non_exhaustive]` by design; CLI test fixtures now build
   it from `default()` instead of removing the attribute.
9. Extraction isolation: subprocess workers run only when the executable is
   named `tokensave`; other hosts (plugins) get in-process extraction behind
   `catch_unwind`. Unchanged behaviour, documented for plugin authors.
10. No embedding model exists in TokenSave: the `vectors` table is a reserved,
    never-populated schema slot and search is lexical (FTS + ranking).
    "Semantic search", "embedding management" and "embedding initialization"
    are not applicable and were not invented.
11. `tokensave-core` is a **private** repository: CLI docs published to the
    wiki (`docs/guide/`) name source files in plain text instead of linking to
    it; repository docs link into the sibling checkout.

## Stages

| # | Stage | Status | Commit(s) |
|---|---|---|---|
| 1 | Inspect repos, record baseline | done | — |
| 2 | Rebuild corrupt CLI index (approved) | done | — |
| 3 | Baseline tests | done | — |
| 4 | Create branches | done | — |
| 5 | Copy engine modules to core (`git archive b498556c`) | done | core `164e8c7` |
| 6 | Cut back-edges in core (host, watch consts, profile, dotnet tests) | done | core `164e8c7` |
| 7 | Core Cargo.toml/build.rs/lib.rs, standalone build + tests | done | core `77b4eb1`, `801a487`, `0aa4340` |
| 8 | CLI: path dep, re-export facade, delete moved modules | done | CLI `ff0b45fd` |
| 9 | CLI regression suite (full, lite, medium) | done | — |
| 10 | Delegation/parity tests | done | CLI `7c295668` |
| 11 | Docs (core ARCHITECTURE, CLI TOKENSAVE-CORE, AGENTS, guide, QUERY-REPORT) | done | core `ef7e29b`, CLI `3b044ceb` |
| 12 | Benchmarks (baseline vs core vs CLI), open-latency investigation | done | core (this commit): `docs/BENCHMARKS.md`, `benchmarks/` |
| 13 | API docs + compiled quick start, README | done | core (this commit) |
| 14 | Final report, push check | done | — |

## Test results after migration

| Suite | Command | Result |
|---|---|---|
| Core (unit, doc, build constants, env policy) | `cargo test --locked` in core | 696 passed, 0 failed, 3 ignored |
| CLI full (CI command) | `cargo test --workspace --locked --features test-transport` | 4753 passed, 0 failed, 1 ignored |
| CLI lite | `cargo test --workspace --locked --no-default-features --features lite` | 3658 passed, 0 failed, 1 ignored |
| CLI medium check | `cargo check --workspace --all-targets --locked --no-default-features --features medium` | ok |
| Core lite check | `cargo check --all-targets --locked --no-default-features --features lite` | ok |
| rustfmt | `cargo fmt --all -- --check` (both) | clean |
| Wiki docs | `scripts/wiki/sync_wiki.py check` + unittest | clean / OK |

Test-name parity: every one of the 5 435 distinct baseline test names still
runs and passes, in the CLI or in the core. Two were renamed by the move
(`build_constants_test::vendored_grammar_sources_exist` → core
`vendored_grammar_sources_exist`; doc-test `cloud::bump_kind` → `host::bump_kind`).
New: 3 delegation tests, 2 dotnet MCP tests, 1 CLI profile network test,
4 core env-policy tests.

All test runs used `HOME=<scratch dir>` (real `CARGO_HOME`/`RUSTUP_HOME`), so
no user index, agent config or `~/.tokensave` state was touched.

## Benchmark results (summary; details in `docs/BENCHMARKS.md`)

- Result parity: identical graph counts and identical search, traversal and
  context digests across all implementations; `tool search`/`tool context`
  output byte-identical between the original and refactored binaries.
- No significant regression. Full index: in-process +0.7 %, binary −0.7 %.
  Search p50 within ±2 %, concurrent throughput +0.6 % / +4.3 %, `init` peak
  RSS −2.5 %, binary size +0.09 %.
- An apparent +12–22 % warm-open regression (9 samples) was investigated with
  1 000 alternated opens per implementation: 5.32 / 5.29 / 5.28 ms p50
  (original / core / refactored), i.e. no regression.
- Not applicable: embedding initialization and semantic search (no embedding
  model exists). Not measured: true cold start (needs root), macOS/Windows.
- Pre-existing, unrelated: syncing 10 changed files (~19.5 s) is slower than
  a full index (~11.5 s) in every implementation.

## Remaining CLI validation

- Run the full CLI CI matrix and a packaged install from the registry
  dependency. Validate an existing stable index and compare fixed search
  and context queries before and after the integration.
- Keep CLI integration tests near the CLI entry points. Move any remaining
  engine-only coverage to core as the relevant modules change.
- Publish future core and CLI releases in dependency order. Core keeps an
  independent version and the CLI pins the reviewed registry release.
