# TokenSave Core agent guidance

Implement new TokenSave features and bug fixes here by default. Keep engine
functionality, business logic and their regression tests in this repository.
When a change crosses the CLI boundary, update its pinned core dependency or
integration and include the corresponding CLI integration tests.

The MCP server and agent hook decisions belong in tokensave-mcp. The CLI,
agent integrations, git hooks, accounting, upgrades, telemetry and packaging
belong in the TokenSave CLI repository.

Preserve the engine API and host contract described in [docs/API.md](docs/API.md).
Check compatibility with existing indexes when changing storage or persisted
state. See [CONTRIBUTING.md](CONTRIBUTING.md) for validation and release guidance.

## Task-specific guidance

Before planning or editing, read the files that match the task. For work
that spans multiple rows, read every applicable file. Before editing agent
guidance, inspect all the topic files. All files are local to this checkout.

- [Issue label policy](#organization-wide-github-issue-label-colors) for creating or labeling issues.
- [Language validation](docs/agent-guidance/language-validation.md) for Adding or reviewing support for a programming language.
- [Releases](docs/agent-guidance/releases.md) for Versioning, publishing, changelogs, or announcements.

## CLI work belongs in tokensave-cli

The [TokenSave CLI](https://github.com/tokensave-dev/tokensave-cli) consumes
this crate as an exact crates.io dependency. Implement new features, bug fixes
and tests for CLI elements there, not in this repository. CLI elements are:

- the `tokensave` command line: commands, arguments, user configuration and
  their documentation;
- installing agent integrations, their rules and permissions, and git
  hooks;
- token accounting, telemetry, update checks and `tokensave upgrade`;
- packaging, release workflows, installers and the CLI's distribution
  channels.

Rules:

- Do not add CLI commands, MCP handlers, agent integrations, network access,
  or other host behavior to this crate, even when it would be convenient for
  one host. Expose what the CLI needs through the public engine API or the
  host contract in [docs/API.md](docs/API.md), and implement the host side in
  the CLI.
- This crate must not depend on the CLI crate or assume that the CLI is its
  only host.
- For a change that crosses the boundary, land the engine change here with
  its tests first, publish it, then update the CLI's exact core version and
  lockfile with CLI integration tests. Open one pull request per repository
  and link them to each other.
- Track an issue that covers both repositories in tokensave-cli only. The
  tokensave-cli issue is the single source of truth for the change's scope,
  status, linked pull requests and summaries. Do not open a duplicate issue
  here; reference it from this repository's pull request as
  `Refs tokensave-dev/tokensave-cli#N`. Keep issues here for engine-only work.
  tokensave-cli's `AGENTS.md` carries the same rule.
- Push branches to the contributor's fork, never to a branch in a
  `tokensave-dev` repository. When it is unclear which repository a change
  belongs to, ask the maintainer before implementing it.

## User documentation lives in tokensave-cli

The user guide for the behavior of the engine (indexing and sync, supported
languages, multi-branch indexes, OKF, configuration it reads) is `docs/guide/`
in tokensave-cli, published as the [CLI wiki](https://github.com/tokensave-dev/tokensave-cli/wiki). This repository keeps only
API and developer documentation: `README.md`, rustdoc and `docs/`.

- Do not add user guide pages or a wiki here.
- When a change here adds, removes or changes user-visible behavior, open a
  pull request in tokensave-cli that updates the affected `docs/guide/`
  pages, usually the one that updates the exact `tokensave-core` version. Link
  the two pull requests, and describe the user-visible change in this
  repository's pull request description so the CLI update can document it.

## MCP work belongs in tokensave-mcp

[tokensave-mcp](https://github.com/tokensave-dev/tokensave-mcp) holds the MCP
server (transport, tool definitions, handlers and server-side session
behavior), the agent hook decisions, the cross-project registry and the
vulnerability report. The CLI and the native agent plugins consume it as an
exact crates.io dependency, and it consumes this crate the same way. The
layering is one-way: this crate, then tokensave-mcp, then its hosts.

- Do not add MCP handlers or hook logic here. Engine logic that tokensave-mcp
  needs still belongs here: expose it through the public engine API.
- This crate must not depend on tokensave-mcp.
- For a change that crosses both boundaries, land and publish the engine
  change here first, then the tokensave-mcp change, then the CLI update. Open
  one pull request per repository and link them. Track the change in a
  tokensave-cli issue, as above. tokensave-mcp's `AGENTS.md` carries the
  reverse rule.

## Work on tokensave-cli and tokensave-mcp from their own checkouts

When a task moves to tokensave-cli or tokensave-mcp and TokenSave is
installed, move the agent session to a local checkout of that repository
before exploring or editing its code, so TokenSave keeps serving the graph of
the code being changed. The MCP server, hooks and freshness checks of a
session started here cover this repository only, so code read from here comes
from a stale or missing index.

- Start or switch the session in the other checkout (for example, a
  new agent session opened in that directory, or the agent's own worktree or
  project-switching feature). Clone the contributor's fork of that
  repository if no checkout exists.
- If the checkout has no index yet, initialize it with `tokensave init` there
  before relying on TokenSave tools.
- If the session cannot move, pass the checkout's absolute path as
  `graph_root` to the TokenSave tools instead, and say that the index of the
  other project is not kept fresh by this session's hooks.
- Return to this repository for the engine side of a change that crosses the
  boundary. tokensave-cli's and tokensave-mcp's `AGENTS.md` carry the
  reverse rule.

## Rust style guide

Follow [Google's Rust Style Guide](https://google.github.io/styleguide/rustguide.html)
for new and modified first-party Rust code on `main`, including tests, examples,
benchmarks, build scripts, and tools. Generated and vendored sources and
submodule contents follow their own upstream rules. This adoption changes the
guidance for future changes. Keep any audit or cleanup of existing code in
separate, behavior-preserving pull requests, split by module.

Apply the documented repository rules, crate lint settings, and exceptions
below first. Then apply Google's guide, the official
[Rust Style Guide](https://doc.rust-lang.org/style-guide/) and
[Rust API Guidelines](https://rust-lang.github.io/api-guidelines/), and the
repository toolchain's default `rustfmt` behavior, in that order. Skip
Chrome, Chromium, Android, and Fuchsia-specific rules. Treat API design guidance
as a strong recommendation for application internals and apply it in full to
public library APIs.

The existing panic boundary in `safe_extract` remains a defense in depth for extractor failures. Subprocess isolation remains the primary defense.

### Rust style checks

Run the repository's Rust formatting and lint checks when changing Rust code.
From a Cargo workspace, use `cargo fmt --all -- --check` and the repository's
Clippy command and feature set. Use the rustfmt default width target of 100
columns. Apply one module per `use` statement and lowercase hexadecimal
literals by hand where stable rustfmt cannot enforce them.

Review these rules in changed Rust code.

- **Imports.** Import types and use unqualified names unless they are
  ambiguous. Call free functions through their module, such as `mem::take`.
  Prefer a function-local import for a trait used once. Reserve glob imports
  for inline modules using `super::*`, code focused on an enum using
  `Enum::*`, and intentional public module re-exports.
- **Modules.** Name files after their primary item. Keep non-leaf modules
  focused on declarations, re-exports, and a small amount of glue code.
- **Ownership and concurrency.** Borrow when practical. Use `Rc` or `Arc`
  when ownership is genuinely shared. `Arc` is appropriate for state shared
  across tasks or threads. Use async code and worker threads where the
  architecture calls for them.
- **Errors.** Use pattern matching, `?`, `let ... else`, or typed errors in
  library code. Report broken invariants through `Result` or `Option` and
  avoid `unwrap` and `expect`. Where local lint settings permit them in
  separate test crates or binary entry points, prefer `expect` with a
  message stating the invariant. Inline tests inherit their crate lints.
  Use `catch_unwind` only with a documented defense-in-depth justification
  accepted in review.
- **APIs.** Prefer clear types such as enums for ambiguous booleans, named
  fields for longer-lived tuples, and newtypes for values easily confused.
  Prefer standard traits and derive implementations where possible.
- **Naming.** Use `new`, `try_new`, and `from_*` constructors,
  `as_`, `to_`, and `into_` conversions, and conventional getter, setter,
  and take methods. Use `Ext` for extension traits, descriptive lifetimes,
  and names that avoid project-specific abbreviations.
- **Implementation.** Use pattern matching in place of checking and then
  unwrapping. Make types explicit when inference hides the meaning. Prefer
  a `for` loop to a complex combinator chain or `for_each`, and keep loop
  headers simple. Use `format!` or `write!` to build strings and add
  context to non-obvious assertions.
- **Documentation and safety.** Use `///` for public items and `//!` for
  module docs. Explain behavior that the code alone leaves unclear. Use
  `unsafe` only when safe Rust cannot express the operation and explain its
  justification and invariants in a `// SAFETY:` comment.
- **Macros and literals.** Prefer functions, types, and traits to macros,
  and declarative macros to procedural ones. Name meaningful numeric values
  and repeated strings, or document why an inline literal is suitable.

Document deviations at the use site with `#[allow(lint, reason = "...")]`
or a nearby comment and call them out in the pull request for review. Review
upstream guide revisions in a dedicated documentation pull request that
identifies the revision and the rules that changed.

This guidance follows the
[CLI adoption](https://github.com/tokensave-dev/tokensave-cli/pull/868).

<!-- BEGIN tokensave-org agent policy -->

## TokenSave organization policies

Keep these policies locally available in each participating repository.
Apply repository-specific rules alongside these shared rules. When both
cover the same operation, follow the stricter rule. If they cannot both be
followed, ask the maintainer to resolve the conflict before acting.

### Repository ownership

- The engine and its public API belong in `tokensave-core`. The shared MCP
  server and hook behavior belong in `tokensave-mcp`. The CLI and standalone
  integrations belong in `tokensave-cli` and `tokensave-plugins`, respectively.
- Benchmarks and recorded measurements belong in `tokensave-benchmarks`.
  Follow the repository's rules for cross-repository issues, releases, and
  upstream dependencies.

### Contribution workflow

- Keep changes focused, use Conventional Commits, and follow the destination
  repository's branch, pull request, and release rules.
- Review existing issues and changes before opening new ones. Record relevant
  checks and their results in the pull request.

### Organization-wide pull request reviews

When asked to review pull requests across `tokensave-dev`, enumerate open
pull requests in every repository in the organization and apply any filters
the requester specified. Submit reviews through GitHub's built-in pull
request review feature.

Submit each GitHub pull request review using an authorized session for the
requester's GitHub account. Before submission, verify that GitHub reports the
requester's login for the credentials that will submit the review. With GitHub
CLI, check `gh api user --jq .login` using the same credentials and host.
For example, a review requested by `atontini` must appear on GitHub as a
review from `atontini`.

If the requester's login is unknown or an authorized session for that account
is unavailable, provide the review findings privately to the requester and
leave the GitHub review unsubmitted. Never submit the review under a bot,
GitHub App, or another person's account as a fallback.

### Organization-wide GitHub issue label colors

When creating, applying or maintaining issue labels in any `tokensave-dev`
repository, use the same label names and colors throughout the organization.

| Canonical label | Color (hex) | Meaning |
| --- | --- | --- |
| `P0-critical` | `#8B0000` | Critical, release-blocking or urgent |
| `P1-high` | `#B60205` | High priority |
| `P2-medium` | `#FBCA04` | Medium priority |
| `P3-low` | `#0E8A16` | Low priority |
| `pending-verification` | `#BFD4F2` | Awaiting reporter feedback or reproduction |

- Apply one canonical priority label to each open issue based on evidence,
  impact and urgency. Keep type and topic labels (such as `bug`,
  `enhancement`, `performance`, `database` and `testing`) separate.
- Check existing label names and hex colors before applying or creating them.
  If a shared label is missing, create it with its standardized color instead
  of allowing GitHub to create a gray label implicitly. If its color differs,
  correct the existing label in place; preserve descriptions and assignments.
- Treat `P0` and `priority: medium` as legacy names: if present, use the matching
  P0 and P2 colors respectively. Prefer the canonical names for new work.
- For other shared labels, match the existing `tokensave-cli` label of the
  same name. Preserve repository-specific labels, existing issue status and
  unrelated metadata. Never delete or rename labels solely to change a color.
- If the integration cannot edit label definitions, report the discrepancy
  and request an authorized GitHub CLI/API or UI action rather than marking it
  as fixed.

<!-- END tokensave-org agent policy -->
