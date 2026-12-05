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
- Push branches to the contributor's fork, never to a branch in a
  `tokensave-dev` repository. When it is unclear which repository a change
  belongs to, ask the maintainer before implementing it.
