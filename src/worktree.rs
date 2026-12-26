//! Borrowed-index detection for git worktrees.
//!
//! A tokensave index lives in a `.tokensave/` directory and is resolved by
//! walking up parent directories to the nearest one (see
//! [`config::discover_project_root`](crate::config::discover_project_root)).
//! That walk is unaware of git worktrees: when a worktree is created *inside*
//! the main checkout (e.g. agent tooling that puts worktrees under
//! `.claude/worktrees/<name>/` or `.worktrees/<name>/`), a command run from
//! the worktree walks up and silently resolves the MAIN checkout's index.
//!
//! Every query then returns results from the main tree's code — usually a
//! different branch — rather than the worktree the user is actually editing.
//! Symbols added or changed only in the worktree are invisible to the agent.
//! This module detects that "borrowed index" situation so callers can warn.
//!
//! Detection is best-effort: when git is unavailable or the path isn't a
//! repo, it reports "no mismatch" and callers carry on unchanged.
//!
//! Since #35, discovery no longer borrows implicitly: a linked worktree is
//! answered from its own index unless the checkout whose index it would
//! borrow sets `share_with_worktrees`. [`CheckoutIdentity`] names the
//! repository and the checkout a path belongs to (ADR 0001).
//!
//! Ported from `codegraph/src/sync/worktree.ts` (#312).

use std::path::{Path, PathBuf};
use std::process::Command;

mod submodules;
pub use submodules::{discover_submodules, Submodule, SubmoduleState};

/// A mismatch between the caller's git working tree and the resolved
/// tokensave index root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeIndexMismatch {
    /// The git working tree the command was invoked from.
    pub worktree_root: PathBuf,
    /// The (different) working tree whose `.tokensave/` index is being
    /// served.
    pub index_root: PathBuf,
}

/// Absolute, symlink-resolved toplevel of the git working tree that `dir`
/// belongs to, or `None` when `dir` isn't inside a git repo (or `git` is
/// missing on PATH).
///
/// `git rev-parse --show-toplevel` returns the per-worktree root: the main
/// checkout and each linked worktree report their own distinct directory,
/// which is exactly the distinction this module relies on.
pub fn git_worktree_root(dir: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .stdin(std::process::Stdio::null())
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    realpath(Path::new(trimmed))
}

/// When `dir` is inside a *linked* worktree, the same relative path inside
/// the repository's main checkout; `None` from the main checkout itself,
/// outside git, or for a bare repository (which has no main working tree).
///
/// The upward `.tokensave/` walk only reaches the main checkout's index when
/// the worktree is nested inside it. Worktree managers that place checkouts
/// elsewhere (e.g. `~/workspaces/<repo>/<branch>/`) leave the walk with
/// nothing to find. [`shared_index_root`] uses this to locate the main
/// checkout's index the way a nested worktree would find it, when that index
/// is shared explicitly.
pub fn main_checkout_counterpart(dir: &Path) -> Option<PathBuf> {
    let worktree_root = git_worktree_root(dir)?;
    let output = Command::new("git")
        .stdin(std::process::Stdio::null())
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let common = PathBuf::from(raw.trim());
    let common = realpath(&if common.is_absolute() {
        common
    } else {
        dir.join(common)
    })?;
    // A non-bare repository keeps its common dir at `<main>/.git`.
    if common.file_name()? != ".git" {
        return None;
    }
    let main_root = common.parent()?.to_path_buf();
    if same_path(&main_root, &worktree_root) {
        return None;
    }
    let dir = realpath(dir)?;
    let relative = dir.strip_prefix(&worktree_root).ok()?;
    Some(main_root.join(relative))
}

/// The repository and the checkout that a path belongs to (#35, ADR 0001).
///
/// - `repository` is the canonical Git common directory. It is shared by the
///   main checkout and every linked worktree, and differs between clones.
/// - `checkout` is the canonical working-tree root. It differs for every
///   checkout and never depends on the branch, so a detached `HEAD` has one
///   too.
///
/// Both paths go through [`crate::state_dir::canonical_root`]: symlinks are
/// resolved and, on Windows, the `\\?\` prefix is removed. Equality uses
/// [`crate::state_dir::project_key`], so on Windows paths that differ only in
/// case or in that prefix name the same checkout.
#[derive(Debug, Clone)]
pub struct CheckoutIdentity {
    /// The canonical Git common directory.
    pub repository: PathBuf,
    /// The canonical root of the working tree.
    pub checkout: PathBuf,
}

impl CheckoutIdentity {
    /// The identity of the checkout that `dir` is in. `None` outside a Git
    /// working tree (including a bare repository) or when `git` cannot run.
    /// Starts one `git` process, in `dir`, which must be trusted: git reads
    /// the configuration of the repository it runs in.
    pub fn resolve(dir: &Path) -> Option<Self> {
        let output = Command::new("git")
            .stdin(std::process::Stdio::null())
            .args(["rev-parse", "--show-toplevel", "--git-common-dir"])
            .current_dir(dir)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
        let checkout = PathBuf::from(lines.next()?);
        let common = PathBuf::from(lines.next()?);
        let common = if common.is_absolute() {
            common
        } else {
            dir.join(common)
        };
        Some(Self {
            repository: crate::state_dir::canonical_root(&common),
            checkout: crate::state_dir::canonical_root(&checkout),
        })
    }

    /// Whether `other` is a checkout of the same repository (the main
    /// checkout or any linked worktree; never a separate clone).
    pub fn same_repository(&self, other: &Self) -> bool {
        same_path(&self.repository, &other.repository)
    }

    /// Whether `root` is this checkout's working-tree root.
    pub fn is_checkout_root(&self, root: &Path) -> bool {
        same_path(&self.checkout, root)
    }
}

impl PartialEq for CheckoutIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.same_repository(other) && same_path(&self.checkout, &other.checkout)
    }
}

impl Eq for CheckoutIdentity {}

/// Whether two paths name the same file system location, after the same
/// canonicalization and case rules as [`CheckoutIdentity`].
pub fn same_path(a: &Path, b: &Path) -> bool {
    crate::state_dir::project_key(a) == crate::state_dir::project_key(b)
}

/// The project whose index a linked worktree outside its main checkout may
/// read, when that project shares its index explicitly (#35).
///
/// Maps `dir` to the main checkout ([`main_checkout_counterpart`]) and
/// discovers the project there. The answer is `None` unless that project
/// sets `share_with_worktrees`, so hosts never serve another checkout's index
/// implicitly. Hosts that use the answer attach the borrowed-index notice, so
/// the provenance of every result stays visible.
pub fn shared_index_root(dir: &Path) -> Option<PathBuf> {
    let counterpart = main_checkout_counterpart(dir)?;
    let root = crate::config::discover_project_root(&counterpart)?;
    crate::config::shares_with_worktrees(&root).then_some(root)
}

/// Detect when `start_path` lives in one git working tree but the resolved
/// tokensave index (`index_root`) belongs to a *different* working tree.
///
/// Returns `None` — meaning "nothing to warn about" — when:
///   - `start_path` isn't in a git repo (or git is unavailable),
///   - the index already lives in `start_path`'s own working tree, or
///   - `index_root` isn't itself a working-tree root (an unrelated parent
///     directory that merely happens to contain a `.tokensave/`), which
///     keeps non-git and monorepo-subdir layouts from producing false
///     warnings.
pub fn detect_worktree_index_mismatch(
    start_path: &Path,
    index_root: &Path,
) -> Option<WorktreeIndexMismatch> {
    let worktree_root = git_worktree_root(start_path)?;
    let resolved_index_root = realpath(index_root).unwrap_or_else(|| index_root.to_path_buf());
    if same_path(&worktree_root, &resolved_index_root) {
        return None;
    }
    // Only flag when the index root is itself a real working-tree root.
    // This distinguishes "borrowed another worktree's index" from "index
    // sits in a plain ancestor directory", and avoids warning outside git
    // entirely.
    if !same_path(
        &git_worktree_root(&resolved_index_root)?,
        &resolved_index_root,
    ) {
        return None;
    }
    Some(WorktreeIndexMismatch {
        worktree_root,
        index_root: resolved_index_root,
    })
}

/// The mismatch for a command that starts in `start_path` with no explicit
/// project path, found with file checks only.
///
/// The MCP server asks git once at startup
/// ([`detect_worktree_index_mismatch`]). A CLI command runs once and exits, so
/// it uses [`config::borrowed_worktree_root`](crate::config::borrowed_worktree_root),
/// which starts no process. That function covers the worktree nested in its
/// main checkout, the one layout in which the CLI finds a borrowed index.
pub fn borrowed_index_mismatch(start_path: &Path) -> Option<WorktreeIndexMismatch> {
    let worktree_root = crate::config::borrowed_worktree_root(start_path)?;
    let index_root = crate::config::discover_project_root(start_path)?;
    Some(WorktreeIndexMismatch {
        worktree_root,
        index_root,
    })
}

/// Verbose multi-line warning for `tokensave status` and similar contexts
/// where the answer can sit alongside a heads-up block.
pub fn worktree_mismatch_warning(m: &WorktreeIndexMismatch) -> String {
    format!(
        "This tokensave index belongs to a different git working tree.\n  \
         Running in: {}\n  \
         Index from: {}\n\
         Results reflect that tree's code (often a different branch), not this worktree — \
         symbols changed only here are missing. Run `tokensave init` in this worktree for a \
         worktree-local index.",
        m.worktree_root.display(),
        m.index_root.display()
    )
}

/// Compact, single-line variant for prefixing an MCP tool response. Read
/// tools return their answer inline, so the heads-up has to ride on the
/// same payload the agent is already reading — a multi-line block would
/// bury the result.
pub fn worktree_mismatch_notice(m: &WorktreeIndexMismatch) -> String {
    format!(
        "WARNING: tokensave results below come from a different git worktree ({}), \
         not where you're working ({}) — they may reflect another branch, and symbols \
         changed only here are missing. Run `tokensave init` here for a worktree-local index.",
        m.index_root.display(),
        m.worktree_root.display()
    )
}

/// The working-tree roots of every checkout of the repository that `dir`
/// belongs to: the main checkout and each linked worktree, as
/// `git worktree list` reports them. Bare entries are skipped, since they have
/// no working tree. Empty when `dir` is not in a git repository or git cannot
/// run.
///
/// The edit tools use this to accept a target in a sibling worktree of the
/// indexed repository (#866). Git runs in `dir`, which must be a trusted
/// directory (the indexed project root), never a caller-supplied target: git
/// reads the configuration of the repository it runs in.
pub fn repository_worktree_roots(dir: &Path) -> Vec<PathBuf> {
    let Ok(output) = Command::new("git")
        .stdin(std::process::Stdio::null())
        .args(["worktree", "list", "--porcelain"])
        .current_dir(dir)
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8(output.stdout)
        .map(|text| parse_worktree_list(&text))
        .unwrap_or_default()
}

/// Parses `git worktree list --porcelain` output into the listed non-bare
/// working-tree paths. Records are separated by blank lines; each starts with
/// `worktree <path>`.
fn parse_worktree_list(porcelain: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut bare = false;
    for line in porcelain.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if let Some(root) = path.take() {
                if !bare {
                    roots.push(root);
                }
            }
            bare = false;
        } else if let Some(listed) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(listed));
        } else if line == "bare" {
            bare = true;
        }
    }
    roots
}

/// Resolve symlinks where possible so tmp/realpath quirks don't break
/// equality checks. Falls back to a plain `absolutize` when canonicalize
/// fails (e.g. directory was deleted between rev-parse and the fs call).
fn realpath(p: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(p).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    fn run_git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .expect("git not on PATH — required for worktree tests");
        assert!(status.success(), "git {args:?} failed in {}", cwd.display());
    }

    #[test]
    fn worktree_list_parser_skips_bare_entries() {
        let porcelain = "worktree /srv/repo.git\nbare\n\n\
                         worktree /work/feature\nHEAD 0123\nbranch refs/heads/feature\n\n\
                         worktree /work/detached\nHEAD 4567\ndetached\nprunable gone\n";
        assert_eq!(
            parse_worktree_list(porcelain),
            vec![
                PathBuf::from("/work/feature"),
                PathBuf::from("/work/detached")
            ]
        );
        assert!(parse_worktree_list("").is_empty());
    }

    #[test]
    fn repository_worktree_roots_lists_main_and_linked_checkouts() {
        let tmp = tempdir().unwrap();
        let main = tmp.path().join("main");
        fs::create_dir_all(&main).unwrap();
        run_git(&main, &["init", "-q"]);
        run_git(
            &main,
            &[
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let linked = tmp.path().join("linked");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                linked.to_str().unwrap(),
                "-b",
                "wt",
            ],
        );

        let canonical = |p: &Path| fs::canonicalize(p).unwrap();
        let roots: Vec<PathBuf> = repository_worktree_roots(&linked)
            .iter()
            .map(|p| canonical(p))
            .collect();
        assert_eq!(roots, vec![canonical(&main), canonical(&linked)]);

        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        assert!(repository_worktree_roots(&outside).is_empty());
    }

    #[test]
    fn no_mismatch_outside_git() {
        let tmp = tempdir().unwrap();
        let index = tmp.path().join("index");
        let start = tmp.path().join("start");
        fs::create_dir_all(&index).unwrap();
        fs::create_dir_all(&start).unwrap();
        assert!(detect_worktree_index_mismatch(&start, &index).is_none());
    }

    #[test]
    fn no_mismatch_when_index_lives_in_same_worktree() {
        let tmp = tempdir().unwrap();
        let project = tmp.path().join("repo");
        fs::create_dir_all(&project).unwrap();
        run_git(&project, &["init", "--quiet"]);
        // start_path is inside the same working tree as the index
        let sub = project.join("src");
        fs::create_dir_all(&sub).unwrap();
        assert!(detect_worktree_index_mismatch(&sub, &project).is_none());
    }

    #[test]
    fn flags_mismatch_when_started_from_linked_worktree() {
        // Two real git working trees: a main checkout and a linked
        // worktree. start_path = the linked worktree; index_root = the
        // main checkout. Expect a mismatch.
        let tmp = tempdir().unwrap();
        let main = tmp.path().join("main");
        fs::create_dir_all(&main).unwrap();
        run_git(&main, &["init", "--quiet"]);
        // git worktree add requires at least one commit
        fs::write(main.join("README.md"), "hi").unwrap();
        run_git(&main, &["add", "."]);
        run_git(
            &main,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "--quiet",
                "-m",
                "init",
            ],
        );
        let worktree = tmp.path().join("wt");
        run_git(
            &main,
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        );
        let mismatch = detect_worktree_index_mismatch(&worktree, &main)
            .expect("expected mismatch when started from linked worktree but index is main");
        assert_eq!(
            mismatch.worktree_root,
            std::fs::canonicalize(&worktree).unwrap()
        );
        assert_eq!(mismatch.index_root, std::fs::canonicalize(&main).unwrap());
    }

    #[test]
    fn no_mismatch_when_index_root_is_plain_ancestor() {
        // index_root is a parent of the worktree but NOT a working-tree
        // root itself (no .git). Should not flag.
        let tmp = tempdir().unwrap();
        let outer = tmp.path().join("outer"); // not a repo
        let inner = outer.join("inner-repo");
        fs::create_dir_all(&inner).unwrap();
        run_git(&inner, &["init", "--quiet"]);
        // start in inner-repo, index_root = outer (plain dir, no .git)
        assert!(detect_worktree_index_mismatch(&inner, &outer).is_none());
    }

    /// A main checkout with one commit and a linked worktree created as a
    /// *sibling* of it — outside the main tree, the layout that the upward
    /// `.tokensave/` walk can never reach from the worktree.
    fn main_with_sibling_worktree(tmp: &Path) -> (PathBuf, PathBuf) {
        let main = tmp.join("main");
        fs::create_dir_all(main.join("packages").join("app")).unwrap();
        run_git(&main, &["init", "--quiet"]);
        fs::write(main.join("packages").join("app").join("README.md"), "hi").unwrap();
        run_git(&main, &["add", "."]);
        run_git(
            &main,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "--quiet",
                "-m",
                "init",
            ],
        );
        let worktree = tmp.join("elsewhere").join("wt");
        run_git(
            &main,
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        );
        (main, worktree)
    }

    #[test]
    fn counterpart_maps_sibling_worktree_to_main_checkout() {
        let tmp = tempdir().unwrap();
        let (main, worktree) = main_with_sibling_worktree(tmp.path());
        assert_eq!(
            main_checkout_counterpart(&worktree),
            Some(fs::canonicalize(&main).unwrap())
        );
    }

    #[test]
    fn counterpart_preserves_subdirectory_within_worktree() {
        // A monorepo whose index lives in a subproject: the worktree's
        // subdirectory must map onto the same subdirectory of main.
        let tmp = tempdir().unwrap();
        let (main, worktree) = main_with_sibling_worktree(tmp.path());
        assert_eq!(
            main_checkout_counterpart(&worktree.join("packages").join("app")),
            Some(
                fs::canonicalize(&main)
                    .unwrap()
                    .join("packages")
                    .join("app")
            )
        );
    }

    #[test]
    fn no_counterpart_from_main_checkout() {
        let tmp = tempdir().unwrap();
        let (main, _worktree) = main_with_sibling_worktree(tmp.path());
        assert!(main_checkout_counterpart(&main).is_none());
    }

    #[test]
    fn no_counterpart_outside_git() {
        let tmp = tempdir().unwrap();
        assert!(main_checkout_counterpart(tmp.path()).is_none());
    }

    /// A repository at `<tmp>/main` with one commit.
    fn committed_repo(tmp: &Path) -> PathBuf {
        let main = tmp.join("main");
        fs::create_dir_all(&main).unwrap();
        run_git(&main, &["init", "-q"]);
        run_git(
            &main,
            &[
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        main
    }

    fn fake_index(root: &Path, shared: bool) {
        let dir = crate::config::get_tokensave_dir(root);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("tokensave.db"), b"").unwrap();
        fs::write(
            crate::config::get_config_path(root),
            format!("{{\"share_with_worktrees\": {shared}}}"),
        )
        .unwrap();
    }

    #[test]
    fn checkout_identity_separates_checkouts_and_shares_the_repository() {
        let tmp = tempdir().unwrap();
        let main = committed_repo(tmp.path());
        fs::create_dir_all(main.join("src")).unwrap();
        let linked = tmp.path().join("linked");
        let detached = tmp.path().join("detached");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                linked.to_str().unwrap(),
                "-b",
                "wt",
            ],
        );
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                detached.to_str().unwrap(),
            ],
        );
        let clone = tmp.path().join("clone");
        run_git(
            tmp.path(),
            &[
                "clone",
                "-q",
                main.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );

        let main_id = CheckoutIdentity::resolve(&main).unwrap();
        let sub_id = CheckoutIdentity::resolve(&main.join("src")).unwrap();
        let linked_id = CheckoutIdentity::resolve(&linked).unwrap();
        let detached_id = CheckoutIdentity::resolve(&detached).unwrap();
        let clone_id = CheckoutIdentity::resolve(&clone).unwrap();

        assert_eq!(main_id, sub_id, "a subdirectory is the same checkout");
        assert!(main_id.is_checkout_root(&main));
        for other in [&linked_id, &detached_id] {
            assert!(main_id.same_repository(other));
            assert_ne!(&main_id, other);
        }
        assert_ne!(linked_id, detached_id);
        assert!(detached_id.is_checkout_root(&detached));
        assert!(!main_id.same_repository(&clone_id), "clones stay separate");
        assert!(CheckoutIdentity::resolve(tmp.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn checkout_identity_resolves_symlinked_aliases() {
        let tmp = tempdir().unwrap();
        let main = committed_repo(tmp.path());
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&main, &alias).unwrap();
        assert_eq!(
            CheckoutIdentity::resolve(&alias).unwrap(),
            CheckoutIdentity::resolve(&main).unwrap()
        );
    }

    #[cfg(windows)]
    #[test]
    fn checkout_identity_ignores_case_and_verbatim_prefix_on_windows() {
        let tmp = tempdir().unwrap();
        let main = committed_repo(tmp.path());
        let canonical = fs::canonicalize(&main).unwrap();
        let upper = PathBuf::from(main.to_string_lossy().to_uppercase());
        assert!(same_path(&canonical, &main));
        assert!(same_path(&upper, &main));
        assert_eq!(
            CheckoutIdentity::resolve(&upper).unwrap(),
            CheckoutIdentity::resolve(&main).unwrap()
        );
    }

    #[test]
    fn external_worktree_reads_the_main_index_only_when_shared() {
        let tmp = tempdir().unwrap();
        let main = committed_repo(tmp.path());
        let linked = tmp.path().join("linked");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                linked.to_str().unwrap(),
                "-b",
                "wt",
            ],
        );
        fs::create_dir_all(linked.join("src")).unwrap();

        fake_index(&main, false);
        assert_eq!(shared_index_root(&linked.join("src")), None);

        fake_index(&main, true);
        assert_eq!(
            shared_index_root(&linked.join("src")).map(|p| fs::canonicalize(p).unwrap()),
            Some(fs::canonicalize(&main).unwrap())
        );
        // The main checkout itself never borrows.
        assert_eq!(shared_index_root(&main), None);
    }

    #[test]
    fn nested_git_worktree_is_its_own_uninitialized_project_by_default() {
        use crate::config::{discover_project, ProjectDiscovery};
        let tmp = tempdir().unwrap();
        let main = committed_repo(tmp.path());
        let nested = main.join(".worktrees").join("feature");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                nested.to_str().unwrap(),
                "-b",
                "wt",
            ],
        );
        fake_index(&main, false);
        let start = nested.join("src");
        fs::create_dir_all(&start).unwrap();

        assert_eq!(
            discover_project(&start),
            ProjectDiscovery::Uninitialized {
                git_root: Some(nested.clone())
            }
        );
        assert_eq!(borrowed_index_mismatch(&start), None);

        // Opting in restores the borrowed index, with its provenance.
        fake_index(&main, true);
        assert_eq!(
            discover_project(&start),
            ProjectDiscovery::Initialized(main.clone())
        );
        let mismatch = borrowed_index_mismatch(&start).unwrap();
        assert_eq!(mismatch.worktree_root, nested);
        assert_eq!(mismatch.index_root, main);
    }
}
