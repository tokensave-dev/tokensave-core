# Language validation

Read with the [repository guidance](../../AGENTS.md). Apply every section relevant to the task. Paths shown in code and commands are relative to the repository root.

## New languages are validated in tokensave-benchmarks

Unit tests on small snippets do not show that a new grammar works on real
code. When a change adds a language (a new tree-sitter grammar, vendored or
from tokensave-large-treesitters, and its extractor), check it end to end
with [tokensave-benchmarks](https://github.com/tokensave-dev/tokensave-benchmarks)
before the pull request is merged.

- Build the benchmark runner against the branch with a local, uncommitted
  `[patch.crates-io]` that points `tokensave-core` at your checkout, using
  the feature tier (`lite`, `medium` or `full`) the new `lang-*` feature
  belongs to.
- Index at least one real, public repository written mainly in the new
  language, pinned to a tag or commit, and run the index and retrieval
  benchmarks on it. Run the MCP probe matrix (`scripts/mcp_probe`) on the
  same repository. Indexing must finish without extraction errors, worker
  crashes or timeouts, and search, context, callers and callees must return
  symbols of the new language.
- Open a pull request in tokensave-benchmarks that adds the repository to
  the probe corpus (`scripts/mcp_probe/repos.toml`, with probe inputs under
  `tools/` where useful), so later changes keep exercising the language.
  Link it from this repository's pull request.
- Report the results in this repository's pull request: the repository and
  commit used, the feature tier, file, node and edge counts, index time and
  any failures. Do not merge a new language with a failing or unrun
  benchmark; if the benchmark cannot run, say why in the pull request and
  ask the maintainer.
