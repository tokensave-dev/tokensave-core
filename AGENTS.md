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
