# TokenSave Core agent guidance

Implement new TokenSave features and bug fixes here by default. Keep engine
functionality, business logic and their regression tests in this repository.
When a change crosses the CLI boundary, update its pinned core dependency or
integration and include the corresponding CLI integration tests.

The CLI, MCP transport, agent integrations, hooks, accounting, upgrades,
telemetry and packaging belong in the TokenSave CLI repository.

Preserve the engine API and host contract described in [docs/API.md](docs/API.md).
Check compatibility with existing indexes when changing storage or persisted
state. See [CONTRIBUTING.md](CONTRIBUTING.md) for validation and release guidance.

## CLI work belongs in tokensave-cli

The [TokenSave CLI](https://github.com/tokensave-dev/tokensave-cli) consumes
this crate as an exact crates.io dependency. Implement new features, bug fixes
and tests for CLI elements there, not in this repository. CLI elements are:

- the `tokensave` command line: commands, arguments, user configuration and
  their documentation;
- the MCP server: transport, tool definitions, handlers and server-side
  session behavior;
- agent integrations, their rules and permissions, and git hooks;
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

## Releases are published to crates.io only

crates.io is the single source of truth for tokensave-core releases.

- Publish a release only with `cargo publish`, from a commit merged to
  `main`, after the version bump has landed through a pull request.
- Do not publish binaries, archives, `.crate` files or other release assets
  on GitHub, and do not add workflows that build or upload them. A git tag
  `v<version>` may mark the published commit, but a GitHub release must not
  carry downloadable artifacts.
- Consumers, including the CLI, depend on the exact crates.io version, never
  on a GitHub download, git revision or path, except for a temporary
  `[patch.crates-io]` in an unmerged pull request.

## Work on tokensave-cli from its own checkout

When a task moves to tokensave-cli and TokenSave is installed, move the agent
session to a local tokensave-cli checkout before exploring or editing CLI
code, so TokenSave keeps serving the graph of the code being changed. The MCP
server, hooks and freshness checks of a session started here cover this
repository only, so CLI code read from here comes from a stale or missing
index.

- Start or switch the session in the tokensave-cli checkout (for example, a
  new agent session opened in that directory, or the agent's own worktree or
  project-switching feature). Clone the contributor's fork of tokensave-cli
  if no checkout exists.
- If the checkout has no index yet, initialize it with `tokensave init` there
  before relying on TokenSave tools.
- If the session cannot move, pass the checkout's absolute path as
  `graph_root` to the TokenSave tools instead, and say that the index of the
  other project is not kept fresh by this session's hooks.
- Return to this repository for the engine side of a change that crosses the
  boundary. tokensave-cli's `AGENTS.md` carries the reverse rule.
