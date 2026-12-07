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

## Releases are published to crates.io only

crates.io is the single source of truth for tokensave-core releases.

- Publish a release only with `cargo publish`, from a commit merged to
  `main`, after the version bump has landed through a pull request.
- Do not publish binaries, archives, `.crate` files or other release assets
  on GitHub, and do not add workflows that build or upload them. A git tag
  `v<version>` may mark the published commit, but a GitHub release must not
  carry downloadable artifacts.
- Consumers, including tokensave-mcp and the CLI, depend on the exact
  crates.io version, never on a GitHub download, git revision or path,
  except for a temporary `[patch.crates-io]` in an unmerged pull request.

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

## Announcing changes

When a change in this repository is worth announcing, make sure it reaches the
blog on [tokensave.dev](https://tokensave.dev/blog/).

**Worth announcing:** a release (stable or release candidate); a new
user-visible feature, command, MCP tool, supported language or agent
integration; a breaking change, deprecation or removal; a security fix; a
notable performance or benchmark result. **Not worth announcing:** refactors,
CI and build changes, dependency bumps, internal tests, typo fixes.

1. **Open an issue in the website repository**,
   [tokensave-dev/tokensave-dev.github.io](https://github.com/tokensave-dev/tokensave-dev.github.io),
   labelled `blog` and titled `Blog post: <topic>`. Check for an existing one
   first (`gh issue list -R tokensave-dev/tokensave-dev.github.io --label blog`) and
   add a comment to it instead of opening a duplicate. In the body, say what
   changed, why it matters to users, the versions involved, whether it is
   released yet, and link the pull requests, releases and docs pages.
2. **If the change affects the technical documentation**, also open an issue in
   [tokensave-dev/tokensave-docs](https://github.com/tokensave-dev/tokensave-docs)
   that lists the pages to update.
3. **Write the blog post**: open a pull request in the website repository that adds
   `src/content/blog/<slug>.md` and closes the issue. Follow the "Blog posts"
   section of that repository's `AGENTS.md`.

Announce only what is merged or released. For work that has not shipped yet,
open the issue now (step 1) and write the post (step 3) when it ships. Open
the issue when you open the pull request for the change, and link the two.
