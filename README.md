# TokenSave Core

**The shared Rust engine for intelligent codebase indexing and context retrieval.**

TokenSave Core is the foundational library behind the [TokenSave](https://github.com/tokensave-dev/tokensave) ecosystem, designed to provide efficient, repository-aware context retrieval for AI-powered development tools.

Its goal is to reduce unnecessary token consumption, improve context relevance and enable seamless integration with AI agents, local LLM platforms and developer tools.

## Project Status

> **Under development.** TokenSave Core contains the engine extracted from the TokenSave CLI 7.18.1 (extraction, resolution, the libSQL code graph, incremental sync, graph queries and context assembly). The CLI consumes it on a local integration branch. The public API is not yet stable; see [docs/API.md](docs/API.md), [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and [docs/MIGRATION-PROGRESS.md](docs/MIGRATION-PROGRESS.md).

## Goals

- Provide a reusable, high-performance Rust library.
- Reduce LLM token consumption through intelligent context retrieval.
- Support local-first and privacy-conscious workflows.
- Remain independent of specific AI agents and inference providers.
- Provide consistent interfaces across the TokenSave ecosystem.
- Minimize unnecessary dependencies and runtime overhead.
- Enable third-party integrations.

## Features

Available now (extracted from the CLI): codebase indexing for 50+ languages, incremental indexing, lexical symbol search, symbol-aware context retrieval, code relationship analysis, call and dependency graphs, context ranking, multi-branch indexes and git worktree awareness. Planned, not yet implemented: semantic (embedding-based) search and pluggable storage or embedding providers.

## Feature Areas

- Codebase indexing
- Incremental indexing
- Semantic (planned) and lexical search
- Symbol-aware context retrieval
- Code relationship analysis
- Dependency and call graph analysis
- Context ranking and optimization
- Token estimation and budgeting
- Repository and workspace management
- Git worktree awareness
- Configurable storage backends
- Extensible search and embedding providers

## Architecture

```text
              AI Agents and Local LLM Platforms
                           |
              +------------+------------+
              |                         |
         TokenSave CLI          TokenSave Plugins
              |                         |
              +------------+------------+
                           |
                   TokenSave Core
                           |
          +----------------+----------------+
          |                |                |
       Indexing          Search         Context
          |                |                |
          +----------------+----------------+
                           |
                  Storage and Providers
```

TokenSave Core is intended to contain reusable engine functionality, while platform-specific behavior remains in the CLI, plugins and integration layers.

## Design Principles

| Principle | Description |
|---|---|
| Performance | Efficient CPU, memory and storage utilization |
| Modularity | Clearly defined component boundaries |
| Portability | Cross-platform compatibility |
| Privacy | Local-first processing and explicit data access |
| Reliability | Predictable behavior and comprehensive testing |
| Extensibility | Support for additional providers and integrations |
| Compatibility | Stable, versioned public interfaces once mature |
| Independence | No mandatory dependency on a specific AI platform |

## Documentation

Developer documentation for this crate lives in `docs/`:
[API](docs/API.md), [Architecture](docs/ARCHITECTURE.md) and
[Benchmarks](docs/BENCHMARKS.md). User documentation for the behavior the
engine implements lives in the TokenSave CLI user guide, published as the
[CLI wiki](https://github.com/tokensave-dev/tokensave-cli/wiki):

- [Indexing and Freshness](https://github.com/tokensave-dev/tokensave-cli/blob/master/docs/guide/INDEXING.md): indexing, incremental sync and
  staleness.
- [Supported Languages](https://github.com/tokensave-dev/tokensave-cli/blob/master/docs/guide/LANGUAGES.md): languages and feature tiers.
- [Multi-Branch Indexing](https://github.com/tokensave-dev/tokensave-cli/blob/master/docs/guide/MULTI-BRANCH.md): branch indexes and worktrees.
- [Open Knowledge Format (OKF)](https://github.com/tokensave-dev/tokensave-cli/blob/master/docs/guide/OKF.md): bundle validation, export and
  import.

This repository has no wiki; do not add user guide pages here.

## Supported Platforms

Target platforms:

- Linux
- macOS
- Windows

Additional platforms may be considered based on community demand and technical feasibility.

## Installation

The crate is published on [crates.io](https://crates.io/crates/tokensave-core). It is versioned independently of the `tokensave` CLI; while the API is unstable, releases are 0.x and a minor version bump may break it:

```toml
[dependencies]
tokensave-core = "0.1"
```

During development, depend on a sibling checkout instead:

```toml
[dependencies]
tokensave-core = { path = "../tokensave-core" }
```

## TokenSave Ecosystem

| Project | Description |
|---|---|
| [TokenSave](https://github.com/tokensave-dev/tokensave-cli) | CLI and AI-agent integrations |
| [TokenSave Core](https://github.com/tokensave-dev/tokensave-core) | Shared Rust indexing and retrieval engine |
| [TokenSave Plugins](https://github.com/tokensave-dev/tokensave-plugins) | Plugin development, distribution and integration registry |

## Roadmap

- [x] Identify reusable components in TokenSave.
- [x] Define public API boundaries (initial; see docs/API.md).
- [x] Extract the indexing engine.
- [x] Extract search and context retrieval functionality.
- [ ] Introduce configurable storage interfaces.
- [x] Establish integration and regression tests.
- [x] Integrate TokenSave CLI with TokenSave Core (local branch).
- [ ] Enable consumption by TokenSave plugins.
- [ ] Publish API documentation.
- [x] Establish a performance benchmark suite (see docs/BENCHMARKS.md).
- [ ] Publish the initial release on crates.io.
- [ ] Stabilize the public API.

## Contributing

Contributions, suggestions and architectural discussions are welcome.

Before introducing substantial changes, please open an issue to discuss the proposed implementation.

Contributions should prioritize:

- Correctness and reliability
- Performance
- API consistency
- Cross-platform compatibility
- Comprehensive testing
- Clear documentation
- Backward compatibility where applicable

## Community

- [TokenSave Organization](https://github.com/tokensave-dev)
- [TokenSave Repository](https://github.com/tokensave-dev/tokensave-cli)
- [Issues and Feature Requests](https://github.com/tokensave-dev/tokensave-core/issues)

## License

MIT (see [LICENSE](LICENSE)). The engine code was extracted from the MIT-licensed TokenSave CLI, whose license and copyright notice it keeps.
