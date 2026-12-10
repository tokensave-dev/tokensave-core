//! Lazy, idempotent index initialization for a checkout (#34, ADR 0001).
//!
//! [`TokenSave::ensure_initialized`] gives each checkout (the main one or a
//! linked worktree) its own index without manual setup, and is safe to call
//! from many processes at once:
//!
//! - An initialized checkout is opened as is.
//! - Otherwise one process takes the checkout's `init.lock` (PID-checked,
//!   like `sync.lock`) and builds the index; the others wait for it and then
//!   open the result.
//! - The builder seeds the index from an initialized checkout of the same
//!   repository when it can: it copies that checkout's index as a consistent
//!   snapshot and syncs the difference. Otherwise, or when the copy fails,
//!   it indexes from scratch.
//! - The lock stays in place until the index is complete. A builder that
//!   dies leaves it behind with a dead PID; the next call reclaims it and
//!   completes the index with a sync instead of trusting it.
//!
//! The decision of *whether* to initialize a directory automatically (user
//! settings, temp and home guards, size limits) stays with the host.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::guard::{delete_db_files, is_pid_alive};
use super::TokenSave;
use crate::config::{get_config_path, get_tokensave_dir, load_config, save_config};
use crate::errors::{Result, TokenSaveError};

/// The initialization lock, in the checkout's state directory.
pub(crate) const INIT_LOCK_FILENAME: &str = "init.lock";

/// An empty lockfile older than this is a creator that died before writing
/// its PID.
const EMPTY_LOCK_GRACE: Duration = Duration::from_secs(30);

/// How [`TokenSave::ensure_initialized`] produced its handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureOutcome {
    /// The checkout already had a complete index.
    Existing,
    /// The index was copied from another checkout of the same repository,
    /// then synced with this checkout.
    Seeded {
        /// The checkout whose index was copied.
        from: PathBuf,
    },
    /// The index was built from scratch.
    Indexed,
    /// An initialization that a dead process left unfinished was completed
    /// with a sync.
    Completed,
}

/// Options for [`TokenSave::ensure_initialized_with`].
#[derive(Debug, Clone)]
pub struct EnsureOptions {
    /// Seed from an initialized checkout of the same repository when one
    /// exists. Defaults to `true`.
    pub seed_from_siblings: bool,
    /// How long to wait for another process that is initializing the same
    /// checkout. Defaults to 10 minutes, the time a large repository can
    /// take to index.
    pub lock_wait: Duration,
}

impl Default for EnsureOptions {
    fn default() -> Self {
        Self {
            seed_from_siblings: true,
            lock_wait: Duration::from_secs(600),
        }
    }
}

/// Holds `init.lock`. Released only through [`InitLock::release`], so that a
/// crash or an unfinished build leaves the lock as the "incomplete" marker.
struct InitLock {
    path: PathBuf,
    /// The previous holder died without finishing.
    reclaimed: bool,
}

impl InitLock {
    fn release(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

enum LockAttempt {
    Acquired(InitLock),
    Held,
}

fn init_lock_path(root: &Path) -> PathBuf {
    get_tokensave_dir(root).join(INIT_LOCK_FILENAME)
}

/// Returns `true` while a live process is initializing `root` through
/// [`TokenSave::ensure_initialized`]. Like [`super::sync_in_progress`], lets
/// read-only paths report an index that is being built instead of presenting
/// it as missing or incomplete.
pub fn init_in_progress(root: &Path) -> bool {
    let path = init_lock_path(root);
    std::fs::read_to_string(&path).is_ok_and(|contents| holder_is_live(&path, &contents))
}

fn holder_is_live(path: &Path, contents: &str) -> bool {
    match contents.trim().parse::<u32>() {
        Ok(pid) => pid == std::process::id() || is_pid_alive(pid),
        // Being created: live until the grace period says otherwise.
        Err(_) => std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_none_or(|age| age < EMPTY_LOCK_GRACE),
    }
}

/// Writes the PID before publishing it. Replacing an abandoned lock keeps the
/// final path occupied, so an ordinary creator cannot slip into the recovery
/// window and assume the old build was complete.
fn publish_init_owner(path: &Path, replace: bool) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind, Write};

    let parent = path
        .parent()
        .ok_or_else(|| Error::from(ErrorKind::InvalidInput))?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    write!(staged, "{}", std::process::id())?;
    if replace {
        staged.persist(path)
    } else {
        staged.persist_noclobber(path)
    }
    .map_err(|error| error.error)?;
    Ok(())
}

fn reclaim_init_owner(path: &Path, observed: &str) -> std::io::Result<bool> {
    use std::io::ErrorKind;

    let _gate = match super::guard::try_lock_reclamation(path) {
        Ok(gate) => gate,
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    let current = match std::fs::read_to_string(path) {
        Ok(current) => current,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if current != observed || holder_is_live(path, &current) {
        return Ok(false);
    }
    publish_init_owner(path, true)?;
    Ok(true)
}

fn try_lock(root: &Path) -> Result<LockAttempt> {
    use std::io::ErrorKind;

    let path = init_lock_path(root);
    let lock_error = |action, error| TokenSaveError::Config {
        message: format!("could not {action} '{}': {error}", path.display()),
    };
    match publish_init_owner(&path, false) {
        Ok(()) => {
            return Ok(LockAttempt::Acquired(InitLock {
                path,
                reclaimed: false,
            }))
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(lock_error("create lock", error)),
    }
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        // A peer can finish between publication and this read. The next
        // iteration rechecks the completed index after taking the lock.
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(LockAttempt::Held),
        Err(error) => return Err(lock_error("read lock", error)),
    };
    if !holder_is_live(&path, &contents)
        && reclaim_init_owner(&path, &contents)
            .map_err(|error| lock_error("reclaim lock", error))?
    {
        return Ok(LockAttempt::Acquired(InitLock {
            path,
            reclaimed: true,
        }));
    }
    Ok(LockAttempt::Held)
}

/// The initialized checkout of the same repository to seed `root` from:
/// the main checkout first, then the linked worktrees in `git worktree list`
/// order. Git runs in `root`, the checkout being initialized.
fn seed_source(root: &Path) -> Option<PathBuf> {
    let own = crate::state_dir::project_key(root);
    crate::worktree::repository_worktree_roots(root)
        .into_iter()
        .filter(|candidate| crate::state_dir::project_key(candidate) != own)
        .find(|candidate| TokenSave::is_initialized(candidate))
}

impl TokenSave {
    /// Opens `root`'s index, creating it first when the checkout has none.
    /// Same as [`Self::ensure_initialized_with`] with default options.
    pub async fn ensure_initialized(root: &Path) -> Result<(Self, EnsureOutcome)> {
        Self::ensure_initialized_with(root, &EnsureOptions::default()).await
    }

    /// Opens `root`'s index, creating it first when the checkout has none.
    ///
    /// Idempotent and safe across processes: concurrent callers build the
    /// index once, and the others open it. A build that a dead process left
    /// unfinished is completed. See the [module documentation](self) for
    /// seeding and crash handling.
    ///
    /// `root` is the checkout root to index. The caller decides whether this
    /// directory should be initialized automatically at all.
    pub async fn ensure_initialized_with(
        root: &Path,
        options: &EnsureOptions,
    ) -> Result<(Self, EnsureOutcome)> {
        if Self::is_initialized(root) && !init_lock_path(root).exists() {
            return Ok((Self::open(root).await?, EnsureOutcome::Existing));
        }
        std::fs::create_dir_all(get_tokensave_dir(root))?;
        let deadline = Instant::now() + options.lock_wait;
        let lock = loop {
            if let LockAttempt::Acquired(lock) = try_lock(root)? {
                break lock;
            }
            if Instant::now() >= deadline {
                return Err(TokenSaveError::Config {
                    message: format!(
                        "another process is still initializing '{}' after {}s; \
                         try again when it finishes",
                        root.display(),
                        options.lock_wait.as_secs()
                    ),
                });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        // Another process may have finished while this one waited.
        if Self::is_initialized(root) {
            let ts = Self::open(root).await?;
            let outcome = if lock.reclaimed {
                ts.sync().await?;
                EnsureOutcome::Completed
            } else {
                EnsureOutcome::Existing
            };
            lock.release();
            return Ok((ts, outcome));
        }

        match Self::build(root, options).await {
            Ok(built) => {
                lock.release();
                Ok(built)
            }
            Err(e) => {
                // Leave no index that looks complete; the next call starts over.
                delete_db_files(&get_tokensave_dir(root).join("tokensave.db"));
                lock.release();
                Err(e)
            }
        }
    }

    async fn build(root: &Path, options: &EnsureOptions) -> Result<(Self, EnsureOutcome)> {
        if options.seed_from_siblings {
            if let Some(source) = seed_source(root) {
                match Self::seed(root, &source).await {
                    Ok(ts) => return Ok((ts, EnsureOutcome::Seeded { from: source })),
                    Err(e) => {
                        eprintln!(
                            "[tokensave] seeding '{}' from '{}' failed, indexing from scratch: {e}",
                            root.display(),
                            source.display()
                        );
                        delete_db_files(&get_tokensave_dir(root).join("tokensave.db"));
                    }
                }
            }
        }
        let ts = Self::init(root).await?;
        ts.index_all().await?;
        Ok((ts, EnsureOutcome::Indexed))
    }

    /// Copies `source`'s served index into `root` as a consistent snapshot,
    /// with its configuration, then syncs it with `root`'s files.
    async fn seed(root: &Path, source: &Path) -> Result<Self> {
        let source_dir = get_tokensave_dir(source);
        let (source_db, _, _) = Self::resolve_db_for_branch(
            source,
            &source_dir,
            crate::branch::current_branch(source).as_deref(),
        );
        // The source is only a seed. A checkout can already have an explicit
        // configuration even before it has an index.
        if !get_config_path(root).try_exists()? {
            let mut config = load_config(source)?;
            config.root_dir = root.to_string_lossy().to_string();
            save_config(root, &config)?;
        }
        crate::branch::copy_branch_db(&source_db, &get_tokensave_dir(root).join("tokensave.db"))
            .await?;
        // `init` on an existing database keeps its contents and adds what a
        // fresh project gets (branch metadata), so the seeded index is laid
        // out exactly like one that `init` created.
        let ts = Self::init(root).await?;
        ts.sync().await?;
        Ok(ts)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(["-c", "core.hooksPath=", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    /// A main checkout and an external linked worktree `wt` on branch `wt`
    /// that adds `wt_only`.
    fn repository(tmp: &Path) -> (PathBuf, PathBuf) {
        let main = tmp.join("main");
        std::fs::create_dir_all(main.join("src")).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        std::fs::write(main.join(".gitignore"), ".tokensave/\n").unwrap();
        std::fs::write(main.join("src/lib.rs"), "pub fn base() {}\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "base"]);
        let wt = tmp.join("wt");
        git(
            &main,
            &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join("src/wt.rs"), "pub fn wt_only() {}\n").unwrap();
        (main, wt)
    }

    async fn names(ts: &TokenSave) -> Vec<String> {
        let mut names: Vec<String> = ts
            .get_all_nodes()
            .await
            .unwrap()
            .into_iter()
            .map(|n| format!("{} {}", n.qualified_name, n.start_line))
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn indexes_then_reuses_and_seeds_worktrees_from_a_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, wt) = repository(tmp.path());

        let (main_ts, outcome) = TokenSave::ensure_initialized(&main).await.unwrap();
        assert_eq!(outcome, EnsureOutcome::Indexed);
        assert!(main_ts
            .get_nodes_by_name("wt_only")
            .await
            .unwrap()
            .is_empty());
        drop(main_ts);
        let (_, outcome) = TokenSave::ensure_initialized(&main).await.unwrap();
        assert_eq!(outcome, EnsureOutcome::Existing);

        let (wt_ts, outcome) = TokenSave::ensure_initialized(&wt).await.unwrap();
        let EnsureOutcome::Seeded { from } = outcome else {
            panic!("expected a seeded index, got {outcome:?}");
        };
        assert_eq!(
            crate::state_dir::project_key(&from),
            crate::state_dir::project_key(&main)
        );
        assert!(!wt_ts.get_nodes_by_name("wt_only").await.unwrap().is_empty());
        assert!(!init_lock_path(&wt).exists());

        // The seeded index equals one built from scratch.
        let scratch = tmp.path().join("scratch");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "scratch",
                scratch.to_str().unwrap(),
            ],
        );
        std::fs::write(scratch.join("src/wt.rs"), "pub fn wt_only() {}\n").unwrap();
        let (fresh, outcome) = TokenSave::ensure_initialized_with(
            &scratch,
            &EnsureOptions {
                seed_from_siblings: false,
                ..EnsureOptions::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome, EnsureOutcome::Indexed);
        assert_eq!(names(&wt_ts).await, names(&fresh).await);
        // The main checkout's index is unchanged by its worktrees.
        let main_ts = TokenSave::open(&main).await.unwrap();
        assert!(main_ts
            .get_nodes_by_name("wt_only")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn seeding_preserves_the_target_checkout_configuration() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, wt) = repository(tmp.path());
        let target_config = crate::config::TokenSaveConfig {
            auto_track: false,
            exclude: vec!["src/wt.rs".into()],
            ..Default::default()
        };
        save_config(&wt, &target_config).unwrap();
        let _ = TokenSave::ensure_initialized(&main).await.unwrap();

        let (index, outcome) = TokenSave::ensure_initialized(&wt).await.unwrap();
        assert!(
            matches!(outcome, EnsureOutcome::Seeded { .. }),
            "{outcome:?}"
        );
        assert!(!index.get_config().auto_track);
        assert_eq!(index.get_config().exclude, target_config.exclude);
        assert!(index.db().get_file("src/wt.rs").await.unwrap().is_none());
    }

    #[test]
    fn stale_observation_cannot_replace_the_new_initializer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INIT_LOCK_FILENAME);
        let old_owner = "an abandoned lock";
        std::fs::write(&path, old_owner).unwrap();
        let observed = std::fs::read_to_string(&path).unwrap();

        // Another process published its current ownership before this
        // observer acquired the short reclamation gate.
        publish_init_owner(&path, true).unwrap();
        assert!(!reclaim_init_owner(&path, &observed).unwrap());
        assert_eq!(
            super::super::guard::lock_owner(&path).unwrap(),
            std::process::id()
        );
    }

    #[tokio::test]
    async fn concurrent_callers_build_the_index_once() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, _) = repository(tmp.path());
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let main = main.clone();
                tokio::spawn(async move { TokenSave::ensure_initialized(&main).await })
            })
            .collect();
        let mut built = 0;
        for task in tasks {
            let (ts, outcome) = task.await.unwrap().unwrap();
            assert!(!ts.get_nodes_by_name("base").await.unwrap().is_empty());
            match outcome {
                EnsureOutcome::Indexed => built += 1,
                EnsureOutcome::Existing => {}
                other => panic!("unexpected outcome {other:?}"),
            }
        }
        assert_eq!(built, 1);
        assert!(!init_lock_path(&main).exists());
    }

    /// A process that exited, so its PID is (almost certainly) not live.
    fn dead_pid() -> u32 {
        let mut child = Command::new("git").arg("--version").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[tokio::test]
    async fn an_initialization_left_by_a_dead_process_is_completed() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, _) = repository(tmp.path());
        // A builder created the database and died before indexing.
        drop(TokenSave::init(&main).await.unwrap());
        std::fs::write(init_lock_path(&main), dead_pid().to_string()).unwrap();
        assert!(!init_in_progress(&main));

        let (ts, outcome) = TokenSave::ensure_initialized(&main).await.unwrap();
        assert_eq!(outcome, EnsureOutcome::Completed);
        assert!(!ts.get_nodes_by_name("base").await.unwrap().is_empty());
        assert!(!init_lock_path(&main).exists());
    }

    #[tokio::test]
    async fn a_live_initialization_is_waited_for_and_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, _) = repository(tmp.path());
        std::fs::create_dir_all(get_tokensave_dir(&main)).unwrap();
        // This process plays a live builder that never finishes.
        std::fs::write(init_lock_path(&main), std::process::id().to_string()).unwrap();
        assert!(init_in_progress(&main));
        let err = TokenSave::ensure_initialized_with(
            &main,
            &EnsureOptions {
                lock_wait: Duration::from_millis(300),
                ..EnsureOptions::default()
            },
        )
        .await
        .err()
        .expect("a live holder must not be bypassed");
        assert!(err.to_string().contains("still initializing"), "{err}");
        assert!(!TokenSave::is_initialized(&main));
    }

    #[tokio::test]
    async fn a_removed_and_recreated_worktree_gets_a_fresh_index() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, wt) = repository(tmp.path());
        TokenSave::ensure_initialized(&main).await.unwrap();
        TokenSave::ensure_initialized(&wt).await.unwrap();
        git(
            &main,
            &["worktree", "remove", "--force", wt.to_str().unwrap()],
        );
        git(
            &main,
            &["worktree", "add", "-q", "-b", "again", wt.to_str().unwrap()],
        );

        let (ts, outcome) = TokenSave::ensure_initialized(&wt).await.unwrap();
        assert!(
            matches!(outcome, EnsureOutcome::Seeded { .. }),
            "{outcome:?}"
        );
        assert!(ts.get_nodes_by_name("wt_only").await.unwrap().is_empty());
        // The main checkout's live index survived the removal.
        let main_ts = TokenSave::open(&main).await.unwrap();
        assert!(!main_ts.get_nodes_by_name("base").await.unwrap().is_empty());
    }
}
