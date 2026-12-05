# TokenSave Core public API

Status: **unstable** (0.x). The surface below mirrors the modules extracted
from the `tokensave` CLI 7.18.1 and is what the CLI uses today. Generated reference
documentation: `cargo doc --no-deps --open`.

## Quick start

```rust,no_run
use std::path::Path;

use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::BuildContextOptions;

#[tokio::main]
async fn main() -> tokensave_core::errors::Result<()> {
    let root = Path::new("/path/to/repo");

    // No `host::set_version` call: only the `tokensave` CLI registers its
    // version. Other hosts stamp `host::DEFAULT_HOST_VERSION`.

    // Create `.tokensave/` and build the full index, or open an existing one.
    let project = match TokenSave::open(root).await {
        Ok(project) => project,
        Err(_) => {
            let project = TokenSave::init(root).await?;
            project.index_all().await?;
            project
        }
    };

    // Keep the index fresh: hashes files and re-extracts only what changed.
    let sync = project.sync().await?;
    println!("{} files changed", sync.files_added + sync.files_modified + sync.files_removed);

    // Lexical symbol search (FTS + ranking).
    for hit in project.search("Database", 10).await? {
        println!("{} {}:{}", hit.node.name, hit.node.file_path, hit.node.start_line);
    }

    // Graph traversal from a node ID.
    if let Some(hit) = project.search("open", 1).await?.into_iter().next() {
        let callers = project.get_callers(&hit.node.id, 2).await?;
        let impact = project.get_impact_radius(&hit.node.id, 2).await?;
        println!("{} callers, {} impacted", callers.len(), impact.nodes.len());
    }

    // AI-ready context for a task, rendered as Markdown.
    let context = project
        .build_context("how are migrations applied", &BuildContextOptions::default())
        .await?;
    println!("{}", tokensave_core::context::format_context_as_markdown(&context));
    Ok(())
}
```

## Supported entry points

| Item | Purpose |
|---|---|
| `tokensave::TokenSave::{init, init_with_cpu_usage, open, open_read_only}` | Create or open the engine for one project (runs the DB compatibility preflight and migrations). |
| `TokenSave::{index_all, index_all_with_progress, sync}` | Full and incremental indexing. Writers serialize on a cross-process sync lock. |
| `TokenSave::{search, get_node, get_callers, get_callees, get_impact_radius, get_stats, build_context, build_module_import_graph}` | Queries. All take `&self`; share one handle across concurrent requests. |
| `tokensave::{try_acquire_sync_lock, acquire_branch_operation_lock, sync_in_progress}` | Coordination with other processes. |
| `tokensave::{BranchRuntime, BranchLease}`, `branch`, `branch_meta`, `worktree` | Multi-branch indexes and git worktree detection. |
| `context::{ContextBuilder, format_context_as_markdown, format_context_as_json}` | Context assembly and rendering. |
| `graph::{GraphTraverser, ...}` | Lower-level graph algorithms. |
| `db::Database`, `db::compatibility::preflight` | Storage; every new open path must run the preflight first. |
| `config::{load_config, save_config, get_tokensave_dir, TokenSaveConfig}` | Project configuration and state layout. |
| `user_config::UserConfig` | Machine settings (`~/.tokensave`); `#[non_exhaustive]`, build with `load()`/`default()`. |
| `host::{set_version, version, is_beta, home_dir, bump_kind, is_newer_version}` | Host identity and version policy. |
| `profile::{Profiler, set_flush_hook, ...}` | Opt-in profiling; the engine never touches the network. |
| `cancel` | Process-wide cancellation flag polled by long operations. |
| `errors::{TokenSaveError, Result}` | Error type for every fallible call. |
| `search_fallback::SearchFallback` | Agent-independent native-search fallback policy for hooks, the MCP server and plugins: one-shot per-query grants, bounded retries, circuit breaker with automatic recovery (#1258). See below. |

Everything else is public because the CLI's MCP layer uses it, not because it
is a stable contract: `extraction::*` internals, `resolution::*`,
`db::queries`, `redundancy::tokenize`, `cpu::CpuUsage::run`, and the
`#[doc(hidden)]` `debug_log`.

## Native-search fallback

`search_fallback` decides when an agent may use native `grep`/`rg` instead
of TokenSave, so integrations do not depend on the agent following prompts.
State lives in the project state directory (`config::get_tokensave_dir`), so
it is per repository and per worktree, and is shared by the short-lived hook
processes through a lock file.

```rust
use std::time::SystemTime;
use tokensave_core::search_fallback::{NativeDecision, SearchFallback, SearchOutcome};

let fallback = SearchFallback::new(tokensave_core::config::get_tokensave_dir(root));

// Producer (MCP server, or a hook that probes the index) after a query:
fallback.record(session, "handle_request", SearchOutcome::Empty, SystemTime::now())?;

// Hook, before denying a native search it would steer to TokenSave:
match fallback.decide_native(session, "handle_request", SystemTime::now())? {
    NativeDecision::AllowNative { .. } => { /* let the native search run */ }
    NativeDecision::PreferTokensave { .. } => { /* normal redirect policy */ }
}
```

- `Hit` clears the query's grant. `Empty`, `Unsupported`, `TransientError`
  and `PersistentError` store a **one-shot** grant for that query (TTL
  `Policy::grant_ttl`). The next native search for it is allowed once. After
  that, the query goes back to TokenSave whether the native search worked or
  not.
- Grants match the normalized query (`normalize_query`) and, when one was
  given, the session id. A grant recorded without a session id matches any
  session in the same repository.
- `SearchFallback::retry` allows at most `Policy::max_attempts` attempts, and
  only for `TransientError`. It never retries while the breaker is open.
- `Policy::failure_threshold` consecutive transient errors, or a single
  persistent error, open the breaker. While it is open, native search is
  allowed for every query. The cooldown starts at 30 s, doubles on each
  consecutive trip and is capped at 10 min. After the cooldown, the next query
  probes TokenSave (`PreferTokensave { probing: true }`). Any answer from the
  provider closes the breaker; another error reopens it.
- `SearchFallback::snapshot` returns the breaker, the active grants and the
  recent `Granted`/`FallbackUsed`/`CooldownFallback`/`Tripped`/`Recovered`
  events for diagnostics. Decisions are also logged under the
  `search_fallback` `debug_log` subsystem.

## Host contract

1. Call `host::set_version` once, before any other call, **only** when the
   host is the `tokensave` CLI (or ships in lockstep with it), passing the
   CLI version. Otherwise leave it: `host::DEFAULT_HOST_VERSION` is stamped
   into index state, and the CLI's reindex policy (`bump_kind`) is defined
   against CLI versions. Never pass `host::CORE_VERSION`: the core is
   versioned independently.
2. Hold one `TokenSave` per project for the life of the process.
3. Extraction runs in-process unless the executable is named `tokensave` and
   implements the hidden `extract-worker` subcommand (the CLI does).
   `TOKENSAVE_DISABLE_SUBPROCESS=1` forces in-process.
4. Environment variables owned by the engine start with `TOKENSAVE_`
   (enforced by `tests/env_var_namespace_test.rs`).

## Features

`default = ["full"]`; `lite`, `medium`, `full` and `lang-*` select languages.
`clap` adds `clap::ValueEnum` derives for command-line front ends.
