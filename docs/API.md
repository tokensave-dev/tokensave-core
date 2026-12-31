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
| `TokenSave::{index_all, index_all_with_progress, sync}` | Full and incremental indexing. Writers serialize on a cross-process sync lock. `IndexResult::partly_indexed` and `SyncResult::partly_indexed` list, as `(path, reason)`, the files read in this run that miss a declaration the parser could not read. They are not stored: a sync does not repeat unchanged files. The debug log has one warning per run with their number. |
| `TokenSave::tracked_file_skip_report` | Read-only coverage diagnostics for existing Git-tracked files missing from the current checkout's index. |
| `TokenSave::{search, get_node, get_callers, get_callees, get_impact_radius, get_stats, build_context, build_module_import_graph}` | Queries. All take `&self`; share one handle across concurrent requests. |
| `tokensave::{try_acquire_sync_lock, acquire_branch_operation_lock, sync_in_progress}` | Coordination with other processes. |
| `tokensave::{BranchRuntime, BranchLease}`, `branch`, `branch_meta`, `worktree` | Multi-branch indexes and git worktree detection. |
| `context::{ContextBuilder, format_context_as_markdown, format_context_as_json}` | Context assembly and rendering. |
| `graph::{GraphTraverser, ...}` | Lower-level graph algorithms. |
| `db::Database`, `db::compatibility::preflight` | Graph storage. Every new graph database open path must run the preflight first. |
| `issues::{IssueArchive, IssueProvider, IssueWriter}` | Local issue storage and tracker adapter contracts. See below. |
| `config::{load_config, save_config, get_tokensave_dir, TokenSaveConfig}` | Project configuration and state layout. |
| `user_config::UserConfig` | Machine settings (`~/.tokensave`); `#[non_exhaustive]`, build with `load()`/`default()`. |
| `host::{set_version, version, is_beta, home_dir, bump_kind, is_newer_version}` | Host identity and version policy. |
| `profile::{Profiler, set_flush_hook, ...}` | Opt-in profiling; the engine never touches the network. |
| `cancel` | Process-wide cancellation flag polled by long operations. |
| `errors::{TokenSaveError, Result}` | Engine errors. |
| `search_fallback::SearchFallback` | Agent-independent native-search fallback policy for hooks, the MCP server and plugins: one-shot per-query grants, bounded retries, circuit breaker with automatic recovery (#1258). See below. |

Everything else is public because the CLI's MCP layer uses it, not because it
is a stable contract: `extraction::*` internals, `resolution::*`,
`db::queries`, `redundancy::tokenize`, `cpu::CpuUsage::run`, and the
`#[doc(hidden)]` `debug_log`.

## Local issue storage

Open `IssueArchive` with an existing project state directory. The archive uses
its own versioned `issues.db`. Open it with `open_read_only` to use `get` and
`recent` offline. Issues are keyed by provider, project scope, and stable
external ID. Set the project scope to a stable key that includes the tracker
instance, remote project, and any filters that change the imported set.

A host implements `IssueProvider::fetch_page` and calls `sync_next_page` for one
page at a time. Each commit includes issue changes and the checkpoint. While
the committed checkpoint has a page token, call again to continue the sync.
The final page clears the token and replaces the incremental cursor. If a
provider or database call fails, retry from the stored checkpoint. If another
caller commits first, the archive returns `StaleCheckpoint` and the next call
fetches using the current checkpoint.

When applying pages directly, pair `archive.checkpoint(&source).await?` with
`archive.apply(&source, &checkpoint, &page).await?` for the same provider and
project. A checkpoint from a different source returns `TokenSaveError::Config`
without writing the page. Check the source mapping before fetching a new page.
Retrying the original page with a fresh checkpoint could import the wrong data.

Adapters report confirmed deletions in `deleted_ids`. An issue omitted from a
page remains in the archive. Older upserts for an existing issue are ignored.
Adapters handle expiry of their continuation tokens, for example by restarting
the fetch from the last completed incremental cursor. Store credentials in the
host and keep them out of scope keys, cursor values, and page tokens.

Hosts can enable remote mutations through the optional `IssueWriter` contract
after authorizing writes. Archive sync only calls the read provider. The next
import can bring the authoritative remote issue into the archive.

## Checkout index lifecycle

After indexing or syncing, hosts can request `tracked_file_skip_report(false)`
for counts by reason. The same call works for status. Pass `true` for details
such as the matching exclude pattern or the actual size and configured limit.
The report uses the current checkout and scan policy and is available on demand.

`TokenSave::ensure_initialized(root)` opens the index of a checkout (the
main one or a linked worktree), creating it first when the checkout has none
(#34, ADR 0001). Hosts call it after deciding that `root` should be
initialized: the user setting, temp and home guards, and size limits stay
host policy.

```rust
use tokensave_core::tokensave::{EnsureOutcome, TokenSave};

let (project, outcome) = TokenSave::ensure_initialized(checkout_root).await?;
if let EnsureOutcome::Seeded { from } = &outcome {
    eprintln!("indexed from {}", from.display());
}
```

- **Idempotent and safe across processes.** One caller takes the
  checkout's `init.lock`, which is PID-checked like `sync.lock`, and builds
  the index. The others wait (`EnsureOptions::lock_wait`) and then open it.
  `init_in_progress(root)` reports a live build.
- **Seeding.** The index is copied as a consistent snapshot from an
  initialized checkout of the same repository (the main checkout first),
  then synced with this checkout. When no checkout qualifies, or the copy
  fails, it is built from scratch. `EnsureOptions::seed_from_siblings`
  turns seeding off.
- **Crash safety.** The lock is removed only once the index is complete. A
  build left by a dead process is completed with a sync
  (`EnsureOutcome::Completed`). A failed build removes its database, so it
  never looks complete.
- **Removal and recreation.** A worktree recreated at the same path is
  initialized again. Other checkouts' indexes are never touched.
  `state_dir::prune` keeps relocated state that a live process still uses
  (`StateEntry::is_in_use`), even when its worktree was removed.

## Submodule discovery

Hosts can opt into separate indexes for populated submodules during explicit
initialization. `UserConfig::init_submodules` defaults to false. Discovery reads
the Git index at each checkout, follows only unconflicted gitlinks and never
fetches, checks out files or creates an index. A missing checkout is reported
once, since its nested gitlinks cannot be inspected. A child with a missing
or unreadable Git index is unavailable. Its siblings are still inspected.
If Git assigns the requested root a different worktree, discovery returns
an empty list.

```rust
use tokensave_core::tokensave::TokenSave;
use tokensave_core::worktree::{self, SubmoduleState};

if preferences.init_submodules {
    for child in worktree::discover_submodules(checkout_root)? {
        match child.state {
            SubmoduleState::CheckedOut => {
                TokenSave::ensure_initialized(&child.path).await?;
            }
            reason => eprintln!("Skipping {} ({reason:?})", child.path.display()),
        }
    }
}
```

The host remains responsible for project policy and error reporting. The
parent's scan scope and automatic project discovery do not change.

## Worktree isolation

Each checkout is answered from its own index (#35, ADR 0001). Hosts resolve
projects through `config::discover_project`. That function no longer lets a
linked worktree borrow the index of the checkout around it: a worktree with
no index of its own is reported as `ProjectDiscovery::Uninitialized` at its
own root, so hosts can initialize it or tell the user to.

- **Explicit opt-in.** A checkout that sets `share_with_worktrees: true` in
  its config shares its index:
  - Nested worktrees discover it as before.
  - External worktrees reach it through `worktree::shared_index_root`. That
    function replaces `main_checkout_counterpart` followed by
    `discover_project_root` for the `serve` fallback.
  - Hosts attach the `worktree_mismatch_notice` to borrowed answers, so their
    provenance stays visible.
- **Checkout identity.** `worktree::CheckoutIdentity::resolve(dir)` names
  `dir`'s repository (canonical Git common directory) and checkout (canonical
  working-tree root):
  - The identity never depends on the branch, so a detached `HEAD` has one
    too.
  - Comparisons go through `worktree::same_path`, which resolves symlinks and,
    on Windows, ignores case and the `\\?\` prefix.

## Opting into Smarty templates

With `lang-php` (medium or full), add `"language_aliases": {".tpl": "smarty"}`
to the existing project config and reindex. In mixed projects, use a
`project.json` entry such as `{"path":"templates/**/*.tpl","language":"Smarty"}`
instead. No extension defaults to Smarty because Helm and Terraform also use
`.tpl`.

For example, `{include file='header.tpl'}` in `templates/page.tpl` points to
the indexed file `templates/header.tpl`. Both `include` and `extends` use
literal paths relative to the importing template. The file is the caller for
`{$cart->getTotal()}`, `{Cart::currency()}`, `{badge id=$id}` and `{$price|money}`.
The last two look up `smarty_function_badge` and `smarty_modifier_money`.
The resolver applies its normal name matching, without inferring the type of
`$cart`. The scanner skips comments, literal sections and quoted expressions.
It does not evaluate dynamic paths, consult runtime template directories,
parse custom delimiters or model block overrides.

## Indexing exclusions

`TokenSaveConfig::exclude` and `TokenSave::add_skip_folders` set explicit
exclusions. These rules apply to Git-tracked files as well. The `default_exclude`
list contains built-in exclusions. Core prunes build output and dependency trees
in its directory walk, then checks exact Git index entries under the built-in
`build`, `target`, `vendor`, `out`, and top-level `bin` patterns. Tracked vendor
source is eligible for indexing under the same rules as tracked build scripts
and source packages. File size limits, explicit exclusions, hidden-path rules,
and the repository’s ignore rules continue to apply.

The scan enters checked-out submodules with a `.git` pointer file. For their
files, Core reads the Git index of the submodule itself, also for nested ones.
Files a submodule tracks under those patterns are therefore indexed with the
parent. A submodule that is itself in such a folder, for example at
`vendor/library`, stays out as a whole. As in Git, the parent's `.gitignore`
does not apply to the tracked files in these folders of a submodule. An
unreadable submodule index leaves the built-in exclusions in place for that
submodule only.

When Core reads a legacy config that starts with the generated list of defaults,
it moves that prefix to `default_exclude`. Custom lists and any appended globs
remain explicit, including a repeated built-in pattern.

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
