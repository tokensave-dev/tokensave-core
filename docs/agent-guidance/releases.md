# Releases

Read with the [repository guidance](../../AGENTS.md). Apply every section relevant to the task. Paths shown in code and commands are relative to the repository root.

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
