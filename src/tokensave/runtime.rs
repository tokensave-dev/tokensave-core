//! Runtime branch selection, independent of checkout hooks or editor integration.
use super::*;
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};

/// Serializes local requests with branch transitions. Each request keeps its
/// lease until dispatch completes; a replacement is published only after sync.
/// Explicitly selected snapshots do not use this runtime.
#[derive(Default)]
pub struct BranchRuntime {
    current: Mutex<Option<Arc<TokenSave>>>,
    lock_wait: SyncLockWaitPolicy,
    #[cfg(test)]
    auto_track_env: AutoTrackEnv,
}

/// Where a test runtime reads `TOKENSAVE_AUTO_TRACK` from.
#[cfg(test)]
#[derive(Default)]
enum AutoTrackEnv {
    /// The process environment, as in production.
    #[default]
    Process,
    /// A fixed value (`None` = unset), isolated from the ambient environment.
    Fixed(Option<String>),
}

/// The graph a local request uses, held until dispatch completes.
pub struct BranchLease<'a> {
    current: MutexGuard<'a, Option<Arc<TokenSave>>>,
    /// The requested branch's existing index, served for this request only
    /// because a peer's sync kept the lock past the wait. It is never
    /// published, so the next request retries the transition.
    snapshot: Option<Arc<TokenSave>>,
    warning: Option<String>,
}

impl BranchLease<'_> {
    /// The graph to serve. `None` means that the startup handle remains
    /// current.
    pub fn graph(&self) -> Option<&TokenSave> {
        self.snapshot.as_deref().or(self.current.as_deref())
    }

    /// Whether [`Self::graph`] replaces the startup handle.
    pub fn is_switched(&self) -> bool {
        self.graph().is_some()
    }

    /// Set when the served index could not be refreshed: another sync held
    /// the lock past the wait (names the branch and the index age), or more
    /// files changed than an automatic refresh takes on (names the count and
    /// `tokensave sync`).
    pub fn freshness_warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }
}

impl BranchRuntime {
    /// A runtime isolated from ambient `TOKENSAVE_AUTO_TRACK`, waiting
    /// `lock_wait` for a peer's sync lock.
    #[cfg(test)]
    fn with_lock_wait(lock_wait: SyncLockWaitPolicy) -> Self {
        Self {
            current: Mutex::default(),
            lock_wait,
            auto_track_env: AutoTrackEnv::Fixed(None),
        }
    }

    /// A runtime isolated from ambient `TOKENSAVE_AUTO_TRACK` with default
    /// lock-wait bounds.
    #[cfg(test)]
    fn isolated() -> Self {
        Self::with_auto_track_env(None)
    }

    /// A runtime using an explicit `TOKENSAVE_AUTO_TRACK` override for tests.
    #[cfg(test)]
    fn with_auto_track_env(auto_track_env: Option<&str>) -> Self {
        Self {
            current: Mutex::default(),
            lock_wait: SyncLockWaitPolicy::default(),
            auto_track_env: AutoTrackEnv::Fixed(auto_track_env.map(str::to_owned)),
        }
    }

    async fn open_project(&self, root: &Path) -> Result<TokenSave> {
        #[cfg(test)]
        if let AutoTrackEnv::Fixed(ref value) = self.auto_track_env {
            return TokenSave::open_for_test(root, value.as_deref()).await;
        }
        TokenSave::open(root).await
    }

    /// Resolve the working tree afresh, including linked worktrees whose `.git`
    /// is a file. No metadata means legacy single-database mode. Auto-tracking
    /// still honors the existing configuration and environment override.
    ///
    /// Keep the returned lease alive throughout the operation. Failed
    /// transitions leave the previous handle intact and are retried on the
    /// next request.
    ///
    /// A live sync lock held by another process (for example the
    /// `post-checkout` hook's background sync) is waited out for a bounded
    /// time (#1123). If it is still held, the requested branch's existing
    /// index is served with a freshness warning; another branch's index is
    /// never served in its place.
    pub async fn lease<'a>(&'a self, initial: &TokenSave) -> Result<BranchLease<'a>> {
        let current = self.current.lock().await;
        let mut lease = BranchLease {
            current,
            snapshot: None,
            warning: None,
        };
        let root = initial.project_root();
        let previous = lease.current.as_deref().unwrap_or(initial);
        // An index that began on a detached HEAD has no metadata yet, but its
        // project does use branches, so it follows the checkout too (#57).
        let dir = get_tokensave_dir(root);
        let meta = branch_meta::load_branch_meta(&dir);
        let branch = branch::current_branch(root);
        // Another process can name, track or re-create the index while this
        // handle stays open, which moves the same checkout to another database.
        let moved = match (&meta, branch.as_deref()) {
            (None, _) => previous.serving_branch().is_some(),
            (Some(meta), None) => previous.serving_branch() != Some(&meta.default_branch),
            (Some(meta), Some(name)) => {
                previous.serving_branch() != Some(name)
                    && (previous.serving_branch().is_none()
                        || branch::resolve_branch_db_path(&dir, name, meta)
                            .is_some_and(|path| path.exists()))
            }
        };
        if meta.is_none() && !moved && !previous.is_unnamed_index().await {
            return Ok(lease);
        }
        if branch.as_deref() == previous.active_branch() && !moved {
            if lease.current.is_some()
                && previous.fallback_warning.is_none()
                && current_timestamp().saturating_sub(previous.last_sync_timestamp().await) >= 30
            {
                match previous.find_stale_files_bounded().await {
                    AutoSyncScope::Sync(stale) => {
                        let outcome = previous
                            .refresh_if_stale_bounded(&stale, self.lock_wait)
                            .await?;
                        lease.warning =
                            stale_snapshot_warning(previous, outcome, self.lock_wait).await;
                    }
                    // Too many changes for an automatic refresh: serve the
                    // index, but say that it is incomplete instead of
                    // presenting it as current (tokensave-cli#1337).
                    AutoSyncScope::TooManyStale { count, limit } => {
                        lease.warning = Some(incomplete_index_warning(previous, count, limit));
                    }
                    _ => {}
                }
            }
            return Ok(lease);
        }

        let next = self.open_project(root).await?;
        let mut outcome = RefreshOutcome::Refreshed;
        // Never synchronize an ancestor/default fallback with another branch's
        // source. Detached HEAD retains the established default-index policy.
        if next.fallback_warning.is_none() && (branch.is_some() || next.is_unnamed_index().await) {
            match next.find_stale_files_bounded().await {
                AutoSyncScope::Sync(_) => {
                    outcome = next.sync_branch_context_bounded(self.lock_wait).await?;
                }
                scope => {
                    return Err(TokenSaveError::Config {
                        message: format!(
                            "cannot refresh branch context: {scope:?}; run `tokensave sync`"
                        ),
                    })
                }
            }
        }
        // Git clients do not participate in our locks. If another checkout
        // occurred during preparation, do not publish a mismatched context.
        if branch::current_branch(root) != branch || next.active_branch() != branch.as_deref() {
            return Err(TokenSaveError::Config {
                message: "Git branch changed while preparing its index; retry the operation".into(),
            });
        }
        if let Some(warning) = stale_snapshot_warning(&next, outcome, self.lock_wait).await {
            lease.warning = Some(warning);
            lease.snapshot = Some(Arc::new(next));
        } else {
            *lease.current = Some(Arc::new(next));
        }
        Ok(lease)
    }
}

/// The warning for a served index with more changed files than an automatic
/// refresh takes on.
fn incomplete_index_warning(graph: &TokenSave, count: usize, limit: usize) -> String {
    let branch = graph
        .serving_branch()
        .or(graph.active_branch())
        .unwrap_or("the default index");
    format!(
        "the index of branch '{branch}' is incomplete: {count} changed files are not indexed \
         yet (over the {limit}-file limit for an automatic sync), so results may miss symbols \
         and files. Run `tokensave sync` in the project to complete the index."
    )
}

/// The warning for an index that a refresh could not update, or `None` when
/// the refresh completed.
async fn stale_snapshot_warning(
    graph: &TokenSave,
    outcome: RefreshOutcome,
    lock_wait: SyncLockWaitPolicy,
) -> Option<String> {
    let RefreshOutcome::LockTimedOut { holder_pid } = outcome else {
        return None;
    };
    let branch = graph
        .serving_branch()
        .or(graph.active_branch())
        .unwrap_or("the default index");
    let holder = holder_pid.map_or_else(
        || "another process".to_owned(),
        |pid| format!("another process (PID {pid})"),
    );
    let last_sync = graph.last_sync_timestamp().await;
    let age = if last_sync > 0 {
        format!(
            "last synced {}s ago",
            current_timestamp().saturating_sub(last_sync)
        )
    } else {
        "never synced".to_owned()
    };
    Some(format!(
        "serving the existing index of branch '{branch}' ({age}) without refreshing it: \
         {holder} still held the sync lock after {}s. Results may not reflect the working \
         tree; a newly tracked branch may still hold its parent's index. Retry shortly for \
         a refreshed index.",
        lock_wait.timeout.as_secs()
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(["-c", "core.hooksPath="])
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn open_isolated(root: &Path) -> TokenSave {
        TokenSave::open_for_test(root, None).await.unwrap()
    }

    async fn project(root: &Path) -> TokenSave {
        git(root, &["init", "-b", "main"]);
        std::fs::write(root.join(".gitignore"), ".tokensave/\n").unwrap();
        std::fs::write(root.join("base.rs"), "fn base() {}\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "base"]);
        let cg = TokenSave::init(root).await.unwrap();
        cg.sync().await.unwrap();
        let mut config = load_config(root).unwrap();
        config.auto_track = true;
        save_config(root, &config).unwrap();
        open_isolated(root).await
    }

    /// Short wait bounds so lock-timeout tests stay fast.
    const SHORT_WAIT: SyncLockWaitPolicy = SyncLockWaitPolicy {
        timeout: Duration::from_millis(200),
        poll: Duration::from_millis(10),
    };

    /// Wait bounds long enough that a test's peer always finishes first.
    const LONG_WAIT: SyncLockWaitPolicy = SyncLockWaitPolicy {
        timeout: Duration::from_secs(30),
        poll: Duration::from_millis(10),
    };

    /// Switch to a new branch `feature` that adds `feature.rs`.
    fn switch_to_feature(root: &Path) {
        git(root, &["checkout", "-b", "feature"]);
        std::fs::write(
            root.join("feature.rs"),
            "fn feature() {}
",
        )
        .unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "feature"]);
    }

    #[tokio::test]
    async fn transition_waits_for_live_lock_released_before_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        let runtime = BranchRuntime::with_lock_wait(LONG_WAIT);
        switch_to_feature(tmp.path());
        // Simulates the post-checkout hook's background sync.
        let sync_lock = try_acquire_sync_lock(tmp.path()).unwrap();
        let (released_tx, released_rx) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            released_rx.await.unwrap();
            drop(sync_lock);
        });
        let lease = runtime.lease(&initial);
        tokio::pin!(lease);
        // The lease is blocked on the live lock instead of failing.
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut lease)
            .await
            .is_err());
        released_tx.send(()).unwrap();
        let lease = lease.await.unwrap();
        peer.await.unwrap();
        let graph = lease.graph().unwrap();
        assert_eq!(graph.active_branch(), Some("feature"));
        assert!(graph.db.get_file("feature.rs").await.unwrap().is_some());
        assert!(lease.freshness_warning().is_none());
        assert!(lease.current.is_some(), "a refreshed context is published");
    }

    #[tokio::test]
    async fn transition_timeout_serves_requested_branch_with_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        let runtime = BranchRuntime::with_lock_wait(SHORT_WAIT);
        switch_to_feature(tmp.path());
        let sync_lock = try_acquire_sync_lock(tmp.path()).unwrap();
        let lease = runtime.lease(&initial).await.unwrap();
        let graph = lease.graph().unwrap();
        // Never another branch's index: the snapshot is `feature`'s own,
        // not yet refreshed from the working tree.
        assert_eq!(graph.active_branch(), Some("feature"));
        assert_eq!(graph.serving_branch(), Some("feature"));
        assert!(graph.db.get_file("feature.rs").await.unwrap().is_none());
        let warning = lease.freshness_warning().unwrap();
        assert!(warning.contains("branch 'feature'"), "{warning}");
        assert!(
            warning.contains(&format!("PID {}", std::process::id())),
            "{warning}"
        );
        drop(lease);
        // The live lock was never removed.
        assert!(get_tokensave_dir(tmp.path()).join("sync.lock").exists());
        drop(sync_lock);
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(lease.freshness_warning().is_none());
        let graph = lease.graph().unwrap();
        assert!(graph.db.get_file("feature.rs").await.unwrap().is_some());
        assert!(initial.db.get_file("feature.rs").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn transition_reuses_a_peer_sync_completed_during_the_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let _initial = project(tmp.path()).await;
        switch_to_feature(tmp.path());
        let peer = open_isolated(tmp.path()).await;
        let next = open_isolated(tmp.path()).await;
        assert_eq!(next.active_branch(), Some("feature"));
        let sync_lock = try_acquire_sync_lock(tmp.path()).unwrap();
        let peer = tokio::spawn(async move {
            // `last_sync_at` has one-second resolution; make the peer's sync
            // observable.
            tokio::time::sleep(Duration::from_millis(1_100)).await;
            peer.sync_with_lock(sync_lock, |_, _, _| {}, |_| {}, true)
                .await
                .unwrap();
        });
        let outcome = next.sync_branch_context_bounded(LONG_WAIT).await.unwrap();
        peer.await.unwrap();
        assert_eq!(outcome, RefreshOutcome::PeerRefreshed);
        assert!(next.db.get_file("feature.rs").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn dispatch_refresh_waits_for_lock_and_times_out_consistently() {
        let tmp = tempfile::tempdir().unwrap();
        let cg = project(tmp.path()).await;
        cg.db
            .set_metadata("language_dispatch_revision", "outdated")
            .await
            .unwrap();
        assert!(cg.dispatch_changed().await.unwrap());
        let sync_lock = try_acquire_sync_lock(tmp.path()).unwrap();
        let outcome = cg.refresh_if_stale_bounded(&[], SHORT_WAIT).await.unwrap();
        assert_eq!(
            outcome,
            RefreshOutcome::LockTimedOut {
                holder_pid: Some(std::process::id())
            }
        );
        // The public silent variant no longer fails on a live lock.
        drop(sync_lock);
        let outcome = cg.refresh_if_stale_bounded(&[], SHORT_WAIT).await.unwrap();
        assert_eq!(outcome, RefreshOutcome::Refreshed);
        assert!(!cg.dispatch_changed().await.unwrap());
    }

    #[tokio::test]
    async fn bounded_lock_wait_reports_genuine_lock_errors_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let _cg = project(tmp.path()).await;
        let lock_path = get_tokensave_dir(tmp.path()).join("sync.lock");
        std::fs::write(&lock_path, "not-a-pid").unwrap();
        let started = Instant::now();
        let result = acquire_sync_lock_bounded(tmp.path(), LONG_WAIT).await;
        assert!(matches!(result, Err(TokenSaveError::SyncLock { .. })));
        assert!(started.elapsed() < LONG_WAIT.timeout);
        assert!(lock_path.exists(), "a malformed lock is never broken");
        // An empty lockfile is a writer between create and PID write: wait.
        std::fs::write(&lock_path, "").unwrap();
        let result = acquire_sync_lock_bounded(tmp.path(), SHORT_WAIT).await;
        assert!(matches!(
            result,
            Ok(SyncLockWait::TimedOut { holder_pid: None })
        ));
    }

    #[tokio::test]
    async fn round_trip_tracks_and_syncs_without_polluting_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        let runtime = BranchRuntime::isolated();
        git(tmp.path(), &["checkout", "-b", "feature"]);
        std::fs::remove_file(tmp.path().join("base.rs")).unwrap();
        std::fs::write(tmp.path().join("feature.rs"), "fn feature() {}\n").unwrap();
        git(tmp.path(), &["add", "."]);
        git(tmp.path(), &["commit", "-m", "feature"]);
        let lease = runtime.lease(&initial).await.unwrap();
        let next = lease.graph().unwrap();
        assert_eq!(next.active_branch(), Some("feature"));
        assert!(next.db.get_file("feature.rs").await.unwrap().is_some());
        assert!(next.db.get_file("base.rs").await.unwrap().is_none());
        assert!(initial.db.get_file("feature.rs").await.unwrap().is_none());
        // Reusing the same context does not copy or reopen its database.
        let saved = Arc::clone(lease.current.as_ref().unwrap());
        drop(lease);
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(Arc::ptr_eq(&saved, lease.current.as_ref().unwrap()));
        drop(lease);
        git(tmp.path(), &["checkout", "main"]);
        let lease = runtime.lease(&initial).await.unwrap();
        let main = lease.graph().unwrap();
        assert_eq!(main.active_branch(), Some("main"));
        assert!(main.db.get_file("base.rs").await.unwrap().is_some());
        assert!(main.db.get_file("feature.rs").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn leases_serialize_concurrent_transitions_and_retry_after_lock_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        let runtime = BranchRuntime::with_lock_wait(SHORT_WAIT);
        let held = runtime.lease(&initial).await.unwrap();
        git(tmp.path(), &["checkout", "-b", "feature"]);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), runtime.lease(&initial))
                .await
                .is_err()
        );
        drop(held);
        // A transition whose sync timed out is not published, so the next
        // request retries it.
        let sync_lock = try_acquire_sync_lock(tmp.path()).unwrap();
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(lease.freshness_warning().is_some());
        assert!(
            lease.current.is_none(),
            "a timed-out snapshot is not published"
        );
        drop(lease);
        drop(sync_lock);
        let (a, b) = tokio::join!(
            async {
                runtime
                    .lease(&initial)
                    .await
                    .unwrap()
                    .graph()
                    .unwrap()
                    .active_branch()
                    .map(str::to_owned)
            },
            async {
                runtime
                    .lease(&initial)
                    .await
                    .unwrap()
                    .graph()
                    .unwrap()
                    .active_branch()
                    .map(str::to_owned)
            },
        );
        assert_eq!(a.as_deref(), Some("feature"));
        assert_eq!(a, b);
        assert!(
            initial.sync().await.is_err(),
            "old background handles must not write"
        );
    }

    #[tokio::test]
    async fn worktree_switches_use_worktree_local_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        std::fs::create_dir(&main).unwrap();
        let original = project(&main).await;
        let wt = tmp.path().join("linked");
        git(
            &main,
            &["worktree", "add", "-b", "linked", wt.to_str().unwrap()],
        );
        let linked = TokenSave::init(&wt).await.unwrap();
        linked.sync().await.unwrap();
        let mut config = load_config(&wt).unwrap();
        config.auto_track = true;
        save_config(&wt, &config).unwrap();
        let linked = open_isolated(&wt).await;
        git(&wt, &["checkout", "-b", "linked-next"]);
        let runtime = BranchRuntime::isolated();
        let lease = runtime.lease(&linked).await.unwrap();
        assert_eq!(lease.graph().unwrap().active_branch(), Some("linked-next"));
        assert_eq!(original.active_branch(), Some("main"));
        assert!(!branch_meta::load_branch_meta(&get_tokensave_dir(&main))
            .unwrap()
            .is_tracked("linked-next"));
    }

    #[tokio::test]
    async fn auto_tracking_disabled_keeps_ancestor_fallback_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        let mut config = load_config(tmp.path()).unwrap();
        config.auto_track = false;
        save_config(tmp.path(), &config).unwrap();
        git(tmp.path(), &["checkout", "-b", "untracked"]);
        std::fs::write(tmp.path().join("new.rs"), "fn new() {}\n").unwrap();
        let runtime = BranchRuntime::isolated();
        let lease = runtime.lease(&initial).await.unwrap();
        let fallback = lease.graph().unwrap();
        assert_eq!(fallback.active_branch(), Some("untracked"));
        assert!(fallback.fallback_warning.is_some());
        assert!(fallback.db.get_file("new.rs").await.unwrap().is_none());
        assert!(
            !branch_meta::load_branch_meta(&get_tokensave_dir(tmp.path()))
                .unwrap()
                .is_tracked("untracked")
        );
    }

    #[tokio::test]
    async fn auto_track_env_override_controls_runtime_tracking_precedence() {
        // Explicit falsey env override disables auto-tracking even when config enables it.
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        git(tmp.path(), &["checkout", "-b", "env-disabled"]);
        std::fs::write(tmp.path().join("new.rs"), "fn new() {}\n").unwrap();
        let disabled_runtime = BranchRuntime::with_auto_track_env(Some("0"));
        let lease = disabled_runtime.lease(&initial).await.unwrap();
        let fallback = lease.graph().unwrap();
        assert_eq!(fallback.active_branch(), Some("env-disabled"));
        assert!(fallback.fallback_warning.is_some());
        assert!(fallback.db.get_file("new.rs").await.unwrap().is_none());
        assert!(
            !branch_meta::load_branch_meta(&get_tokensave_dir(tmp.path()))
                .unwrap()
                .is_tracked("env-disabled")
        );
        drop(lease);

        // Explicit truthy env override enables auto-tracking even when config disables it.
        let mut config = load_config(tmp.path()).unwrap();
        config.auto_track = false;
        save_config(tmp.path(), &config).unwrap();
        let enabled_runtime = BranchRuntime::with_auto_track_env(Some("1"));
        let lease = enabled_runtime.lease(&initial).await.unwrap();
        let tracked = lease.graph().unwrap();
        assert_eq!(tracked.active_branch(), Some("env-disabled"));
        assert!(tracked.fallback_warning.is_none());
        assert!(tracked.db.get_file("new.rs").await.unwrap().is_some());
        assert!(
            branch_meta::load_branch_meta(&get_tokensave_dir(tmp.path()))
                .unwrap()
                .is_tracked("env-disabled")
        );
    }

    #[tokio::test]
    async fn default_runtime_reads_process_auto_track_env_in_isolated_subprocesses() {
        const CHILD_MODE_VAR: &str = "TOKENSAVE_TEST_RUNTIME_SUBPROCESS";
        const TEST_NAME: &str =
            "tokensave::runtime::tests::default_runtime_reads_process_auto_track_env_in_isolated_subprocesses";

        if let Ok(mode) = std::env::var(CHILD_MODE_VAR) {
            let tmp = tempfile::tempdir().unwrap();
            git(tmp.path(), &["init", "-b", "main"]);
            std::fs::write(tmp.path().join(".gitignore"), ".tokensave/\n").unwrap();
            std::fs::write(tmp.path().join("base.rs"), "fn base() {}\n").unwrap();
            git(tmp.path(), &["add", "."]);
            git(tmp.path(), &["commit", "-m", "base"]);
            let cg = TokenSave::init(tmp.path()).await.unwrap();
            cg.sync().await.unwrap();
            let mut config = load_config(tmp.path()).unwrap();
            config.auto_track = mode == "env_off";
            save_config(tmp.path(), &config).unwrap();
            let initial = TokenSave::open(tmp.path()).await.unwrap();

            git(tmp.path(), &["checkout", "-b", "untracked"]);
            std::fs::write(tmp.path().join("new.rs"), "fn new() {}\n").unwrap();
            let runtime = BranchRuntime::default();
            let lease = runtime.lease(&initial).await.unwrap();
            let served = lease.graph().unwrap();
            assert_eq!(served.active_branch(), Some("untracked"));

            match mode.as_str() {
                "config_off" | "env_off" => {
                    assert!(served.fallback_warning.is_some());
                    assert!(served.db.get_file("new.rs").await.unwrap().is_none());
                    assert!(
                        !branch_meta::load_branch_meta(&get_tokensave_dir(tmp.path()))
                            .unwrap()
                            .is_tracked("untracked")
                    );
                }
                "env_on" => {
                    assert!(served.fallback_warning.is_none());
                    assert!(served.db.get_file("new.rs").await.unwrap().is_some());
                    assert!(
                        branch_meta::load_branch_meta(&get_tokensave_dir(tmp.path()))
                            .unwrap()
                            .is_tracked("untracked")
                    );
                }
                other => panic!("unexpected subprocess mode: {other}"),
            }
            return;
        }

        let exe = std::env::current_exe().unwrap();
        for (mode, auto_track_env) in [
            ("config_off", None),
            ("env_off", Some("0")),
            ("env_on", Some("1")),
        ] {
            let mut cmd = Command::new(&exe);
            cmd.args(["--exact", TEST_NAME, "--nocapture"])
                .env(CHILD_MODE_VAR, mode);
            match auto_track_env {
                Some(val) => {
                    cmd.env("TOKENSAVE_AUTO_TRACK", val);
                }
                None => {
                    cmd.env_remove("TOKENSAVE_AUTO_TRACK");
                }
            }
            let output = cmd.output().unwrap();
            assert!(
                output.status.success(),
                "subprocess mode {mode} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[tokio::test]
    async fn sync_bounds_refuse_transition_then_allow_retry_after_explicit_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        let mut config = load_config(tmp.path()).unwrap();
        config.max_auto_sync_files = 1;
        save_config(tmp.path(), &config).unwrap();
        git(tmp.path(), &["checkout", "-b", "large-change"]);
        for file in ["one.rs", "two.rs"] {
            std::fs::write(tmp.path().join(file), "fn added() {}\n").unwrap();
        }
        let runtime = BranchRuntime::isolated();
        assert!(runtime.lease(&initial).await.is_err());
        let explicit = open_isolated(tmp.path()).await;
        explicit.sync().await.unwrap();
        let lease = runtime.lease(&initial).await.unwrap();
        assert_eq!(lease.graph().unwrap().active_branch(), Some("large-change"));
    }

    /// The one-time extraction of C files (#134) is left to the next full sync.
    #[tokio::test]
    async fn unchanged_c_files_do_not_count_toward_the_limit() {
        let files = ["one.c", "three.c", "two.c"];
        assert_refresh_waits(
            "c_extraction_revision",
            files,
            "int f(int a) { return a; }\n",
            &files,
        )
        .await;
    }

    /// The same holds for Python files (#131).
    #[tokio::test]
    async fn unchanged_python_files_do_not_count_toward_the_limit() {
        let files = ["one.py", "three.py", "two.py"];
        assert_refresh_waits("python_import_revision", files, "def f(a): ...\n", &files).await;
    }

    /// The same holds for Go files (#132).
    #[tokio::test]
    async fn unchanged_go_files_do_not_count_toward_the_limit() {
        let files = ["one.go", "three.go", "two.go"];
        assert_refresh_waits(
            "go_extraction_revision",
            files,
            "package p\n\ntype Q interface{ S() }\n",
            &files,
        )
        .await;
    }

    /// The same holds for Rust files (#130).
    #[tokio::test]
    async fn unchanged_rust_files_do_not_count_toward_the_limit() {
        let files = ["one.rs", "three.rs", "two.rs"];
        // `project` adds `base.rs` and `switch_to_feature` adds `feature.rs`.
        let expected = ["base.rs", "feature.rs", "one.rs", "three.rs", "two.rs"];
        assert_refresh_waits(
            "rust_extraction_revision",
            files,
            "pub fn f() {}\n",
            &expected,
        )
        .await;
    }

    async fn assert_refresh_waits(
        revision: &str,
        files: [&str; 3],
        source: &str,
        expected: &[&str],
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        for file in files {
            std::fs::write(tmp.path().join(file), source).unwrap();
        }
        git(tmp.path(), &["add", "."]);
        git(tmp.path(), &["commit", "-m", "source files"]);
        initial.sync().await.unwrap();
        // An index from before the revision existed.
        let conn = initial.db.conn();
        let age = "DELETE FROM metadata WHERE key = ?1";
        conn.execute(age, [revision]).await.unwrap();
        let mut config = load_config(tmp.path()).unwrap();
        config.max_auto_sync_files = 1;
        save_config(tmp.path(), &config).unwrap();

        switch_to_feature(tmp.path());
        let runtime = BranchRuntime::isolated();
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(lease.is_switched());
        drop(lease);

        let feature = open_isolated(tmp.path()).await;
        assert_eq!(feature.active_branch(), Some("feature"));
        let mut refreshed = feature.sync().await.unwrap().modified_paths;
        refreshed.sort();
        assert_eq!(refreshed, expected);
    }

    /// The same holds for JavaScript files (#135).
    #[tokio::test]
    async fn unchanged_javascript_files_do_not_count_toward_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        for file in ["one.js", "two.mjs", "three.vue"] {
            std::fs::write(tmp.path().join(file), "class A {}\n").unwrap();
        }
        git(tmp.path(), &["add", "."]);
        git(tmp.path(), &["commit", "-m", "javascript files"]);
        initial.sync().await.unwrap();
        // An index from before the revision existed.
        let conn = initial.db.conn();
        let age = "DELETE FROM metadata WHERE key = 'js_extraction_revision'";
        conn.execute(age, ()).await.unwrap();
        let mut config = load_config(tmp.path()).unwrap();
        config.max_auto_sync_files = 1;
        save_config(tmp.path(), &config).unwrap();

        switch_to_feature(tmp.path());
        let runtime = BranchRuntime::isolated();
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(lease.is_switched());
        drop(lease);

        let feature = open_isolated(tmp.path()).await;
        assert_eq!(feature.active_branch(), Some("feature"));
        let mut refreshed = feature.sync().await.unwrap().modified_paths;
        refreshed.sort();
        assert_eq!(refreshed, ["one.js", "three.vue", "two.mjs"]);
    }

    #[tokio::test]
    async fn a_switched_context_past_the_limit_is_served_with_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        let mut config = load_config(tmp.path()).unwrap();
        config.max_auto_sync_files = 2;
        save_config(tmp.path(), &config).unwrap();
        switch_to_feature(tmp.path());
        let runtime = BranchRuntime::isolated();
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(lease.is_switched());
        assert!(lease.freshness_warning().is_none());
        drop(lease);

        // The branch moves on by more files than an automatic refresh takes.
        for i in 0..5 {
            std::fs::write(tmp.path().join(format!("more{i}.rs")), "fn more() {}\n").unwrap();
        }
        let feature = open_isolated(tmp.path()).await;
        feature.db.set_metadata("last_sync_at", "1").await.unwrap();
        drop(feature);
        let lease = runtime.lease(&initial).await.unwrap();
        let warning = lease.freshness_warning().expect("incomplete index warning");
        assert!(warning.contains("'feature' is incomplete"), "{warning}");
        assert!(warning.contains("5 changed files"), "{warning}");
        assert!(warning.contains("`tokensave sync`"), "{warning}");
        assert!(lease
            .graph()
            .unwrap()
            .db
            .get_file("more0.rs")
            .await
            .unwrap()
            .is_none());
        drop(lease);

        // An explicit sync completes it, and the warning goes away.
        let explicit = open_isolated(tmp.path()).await;
        explicit.sync().await.unwrap();
        explicit.db.set_metadata("last_sync_at", "1").await.unwrap();
        drop(explicit);
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(lease.freshness_warning().is_none());
    }

    #[tokio::test]
    async fn legacy_and_detached_contexts_keep_existing_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let initial = project(tmp.path()).await;
        let runtime = BranchRuntime::isolated();
        git(tmp.path(), &["checkout", "--detach"]);
        let lease = runtime.lease(&initial).await.unwrap();
        assert_eq!(lease.graph().unwrap().active_branch(), None);
        assert!(lease.graph().unwrap().fallback_warning.is_some());
        drop(lease);
        std::fs::remove_file(get_tokensave_dir(tmp.path()).join("branch-meta.json")).unwrap();
        let legacy = open_isolated(tmp.path()).await;
        git(tmp.path(), &["checkout", "-b", "legacy"]);
        let runtime = BranchRuntime::isolated();
        assert!(!runtime.lease(&legacy).await.unwrap().is_switched());
    }

    async fn has(graph: &TokenSave, name: &str) -> bool {
        let nodes = graph.get_all_nodes().await.unwrap();
        nodes.iter().any(|n| n.name == name)
    }

    #[tokio::test]
    async fn a_lease_follows_an_index_that_another_process_moved() {
        let commit = |root: &Path, name: &str| {
            std::fs::write(
                root.join(format!("{name}.rs")),
                format!("pub fn {name}() {{}}\n"),
            )
            .unwrap();
            git(root, &["add", "."]);
            git(root, &["commit", "-m", name]);
        };

        // Another process re-creates the index on a detached commit.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        drop(project(root).await);
        let default = branch::current_branch(root).unwrap();
        git(root, &["checkout", "-b", "feature"]);
        commit(root, "on_feature");
        let session = open_isolated(root).await;
        session.sync().await.unwrap();
        assert_eq!(session.serving_branch(), Some("feature"));
        git(root, &["checkout", "--detach", &default]);
        commit(root, "pinned_only");
        let other = TokenSave::init(root).await.unwrap();
        other.index_all().await.unwrap();
        drop(other);
        let runtime = BranchRuntime::isolated();
        let lease = runtime.lease(&session).await.unwrap();
        assert!(has(lease.graph().unwrap(), "pinned_only").await);
        drop(lease);
        drop((runtime, session));

        // Another process names the index and tracks the session's branch.
        git(root, &["checkout", "feature"]);
        let session = open_isolated(root).await;
        session.sync().await.unwrap();
        assert_eq!(session.serving_branch(), None);
        git(root, &["checkout", &default]);
        open_isolated(root).await.sync().await.unwrap();
        git(root, &["checkout", "feature"]);
        open_isolated(root).await.sync().await.unwrap();
        let runtime = BranchRuntime::isolated();
        let lease = runtime.lease(&session).await.unwrap();
        assert_eq!(lease.graph().unwrap().serving_branch(), Some("feature"));
        assert!(has(lease.graph().unwrap(), "on_feature").await);
    }

    #[tokio::test]
    async fn an_unnamed_index_follows_the_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        drop(project(root).await);
        let default = branch::current_branch(root).unwrap();
        git(root, &["checkout", "--detach"]);
        std::fs::write(root.join("pinned.rs"), "pub fn pinned_only() {}\n").unwrap();
        git(root, &["add", "pinned.rs"]);
        git(root, &["commit", "-m", "pinned"]);
        let pinned = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .output()
            .unwrap();
        let pinned = String::from_utf8(pinned.stdout).unwrap();
        let initial = TokenSave::init(root).await.unwrap();
        initial.index_all().await.unwrap();
        assert!(initial.is_unnamed_index().await);

        let runtime = BranchRuntime::isolated();
        let has_pinned = |graph: Vec<Node>| graph.iter().any(|n| n.name == "pinned_only");
        git(root, &["checkout", "-b", "other", &default]);
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(!has_pinned(
            lease.graph().unwrap().get_all_nodes().await.unwrap()
        ));
        drop(lease);
        git(root, &["checkout", pinned.trim()]);
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(has_pinned(
            lease.graph().unwrap().get_all_nodes().await.unwrap()
        ));
        drop(lease);
        git(root, &["checkout", &default]);
        let lease = runtime.lease(&initial).await.unwrap();
        assert!(!has_pinned(
            lease.graph().unwrap().get_all_nodes().await.unwrap()
        ));
        assert!(branch_meta::load_branch_meta(&get_tokensave_dir(root)).is_some());
    }

    /// The one-time extractions of C++ (#133) and Java files are left to the
    /// next full sync.
    #[tokio::test]
    async fn one_time_extractions_do_not_count_toward_the_limit() {
        for (files, source, revision) in [
            (
                ["one.cpp", "three.cpp", "two.cpp"],
                "int f(int a) { return a; }\n",
                "cpp_extraction_revision",
            ),
            (
                ["One.java", "Three.java", "Two.java"],
                "class A { int f(int a) { return a; } }\n",
                "java_call_evidence_v3",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let initial = project(tmp.path()).await;
            for file in files {
                std::fs::write(tmp.path().join(file), source).unwrap();
            }
            git(tmp.path(), &["add", "."]);
            git(tmp.path(), &["commit", "-m", "files"]);
            initial.sync().await.unwrap();
            // An index from before the revision existed.
            let conn = initial.db.conn();
            let age = "DELETE FROM metadata WHERE key = ?1";
            conn.execute(age, [revision]).await.unwrap();
            let mut config = load_config(tmp.path()).unwrap();
            config.max_auto_sync_files = 1;
            save_config(tmp.path(), &config).unwrap();

            switch_to_feature(tmp.path());
            let runtime = BranchRuntime::isolated();
            let lease = runtime.lease(&initial).await.unwrap();
            assert!(lease.is_switched(), "{revision}");
            drop(lease);

            let feature = open_isolated(tmp.path()).await;
            assert_eq!(feature.active_branch(), Some("feature"));
            let mut refreshed = feature.sync().await.unwrap().modified_paths;
            refreshed.sort();
            assert_eq!(refreshed, files, "{revision}");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod content_tests {
    use super::*;

    #[tokio::test]
    async fn transition_detects_same_size_same_timestamp_content_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("base.rs");
        std::fs::write(&source, "fn before() {}\n").unwrap();
        let initial = TokenSave::init(tmp.path()).await.unwrap();
        initial.sync().await.unwrap();
        let timestamp = std::fs::metadata(&source).unwrap().modified().unwrap();
        std::fs::write(&source, "fn after_() {}\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(timestamp))
            .unwrap();
        let result = initial.sync_branch_context().await.unwrap();
        assert_eq!(result.files_modified, 1);
        let result = initial.sync_branch_context().await.unwrap();
        assert_eq!(
            result.files_modified, 0,
            "identical content must not be re-extracted"
        );
    }
}
