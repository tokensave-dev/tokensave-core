//! The scan, directory enumeration, both watcher modes and the targeted
//! refresh must agree on which files the ignore rules admit.
use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tokensave_core::tokensave::{TokenSave, WatchIgnore, WatchedChange};

struct Fixture {
    _dir: TempDir,
    outer: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("fixture directory");
        let outer = dir.path().canonicalize().expect("absolute fixture path");
        Self { _dir: dir, outer }
    }

    fn repository() -> Self {
        let fixture = Self::new();
        gix::init(&fixture.outer).expect("initialize outer repository");
        fixture
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.outer.join(path);
        fs::create_dir_all(path.parent().expect("file parent")).expect("parent directories");
        fs::write(path, text).expect("fixture file");
    }

    fn source(&self, path: &str) {
        self.write(path, "pub fn item() {}\n");
    }
}

async fn indexed(index: &TokenSave) -> Vec<String> {
    let files = index.get_all_files().await.expect("list indexed files");
    let mut paths: Vec<_> = files.into_iter().map(|file| file.path).collect();
    paths.sort();
    paths
}

/// Asserts that every path into the index admits exactly `admitted`.
async fn assert_scope(root: &Path, admitted: &[&str], ignored: &[&str]) {
    let index = TokenSave::init(root).await.expect("initialize index");
    let all: Vec<String> = [admitted, ignored]
        .concat()
        .iter()
        .map(ToString::to_string)
        .collect();
    let changes: Vec<_> = all
        .iter()
        .map(|path| WatchedChange {
            path: root.join(path),
            structural: false,
        })
        .collect();

    // Nothing is indexed yet, so each path decides on ignore rules alone.
    let mut stale = index.check_file_staleness(&all).await;
    stale.sort();
    assert_eq!(stale, admitted, "targeted discovery");
    assert_eq!(
        index.plan_watch_batch(&changes).await.files,
        admitted,
        "ordinary watcher"
    );
    let mut kqueue = WatchIgnore::kqueue();
    let plan = index
        .plan_watch_batch_with_ignore(&changes, &mut kqueue)
        .await;
    assert_eq!(plan.files, admitted, "kqueue watcher");

    index.index_all().await.expect("index project");
    assert_eq!(indexed(&index).await, admitted, "full scan");
}

/// F1: `.gitignore` outranks `.ignore`, in both directions, within the
/// checkout; `.ignore` files above it still apply where it is silent.
#[tokio::test]
async fn nested_gitignore_outranks_an_enclosing_ignore_file() {
    let fixture = Fixture::repository();
    let root = fixture.outer.join("nested");
    fixture.write(".ignore", "!secret.rs\nkept.rs\nblocked.rs\n");
    fixture.write("nested/.gitignore", "secret.rs\n!kept.rs\n");
    gix::init(&root).expect("initialize nested repository");
    for name in ["app.rs", "secret.rs", "kept.rs", "blocked.rs"] {
        fixture.source(&format!("nested/{name}"));
    }
    assert_scope(&root, &["app.rs", "kept.rs"], &["blocked.rs", "secret.rs"]).await;
}

/// F2: ignoring the rules above the project keeps those inside it.
#[tokio::test]
async fn fallback_keeps_project_and_descendant_rules() {
    for in_repository in [true, false] {
        let fixture = if in_repository {
            Fixture::repository()
        } else {
            Fixture::new()
        };
        fixture.write(".gitignore", "project/**\n");
        fixture.write("project/.gitignore", "secret.rs\ngenerated/\n");
        fixture.write("project/src/.gitignore", "local.rs\n");
        fixture.write("project/src/.ignore", "private.rs\n");
        for name in [
            "app.rs",
            "secret.rs",
            "generated/out.rs",
            "src/lib.rs",
            "src/local.rs",
            "src/private.rs",
        ] {
            fixture.source(&format!("project/{name}"));
        }
        let ignored = [
            "generated/out.rs",
            "secret.rs",
            "src/local.rs",
            "src/private.rs",
        ];
        let root = fixture.outer.join("project");
        assert_scope(&root, &["app.rs", "src/lib.rs"], &ignored).await;

        let index = TokenSave::open(&root).await.expect("open index");
        let watched = index.watch_directories(&root, 100).expect("directories");
        assert!(watched.contains(&root.join("src")));
        assert!(!watched.contains(&root.join("generated")));
    }
}

/// F4: an exception whose glob cannot match the project is unrelated.
#[tokio::test]
async fn unrelated_glob_exceptions_keep_the_fallback() {
    for exception in ["!other*/docs.md", "!/project2*/abc.md", "!proj?/abc.md"] {
        let fixture = Fixture::repository();
        fixture.write(".gitignore", &format!("project/**\n{exception}\n"));
        fixture.source("project/app.rs");
        assert_scope(&fixture.outer.join("project"), &["app.rs"], &[]).await;
    }
    for exception in ["!proj*/docs.md", "!/p[a-r]oject/abc.md"] {
        let fixture = Fixture::repository();
        fixture.write(".gitignore", &format!("project/**\n{exception}\n"));
        fixture.source("project/app.rs");
        assert_scope(&fixture.outer.join("project"), &[], &["app.rs"]).await;
    }
}

/// F5: a file created after a fallback scan is found by every path.
#[tokio::test]
async fn fallback_projects_discover_new_files_incrementally() {
    let fixture = Fixture::repository();
    let root = fixture.outer.join("project");
    fixture.write(".gitignore", "project/**\n");
    fixture.source("project/app.rs");
    let index = TokenSave::init(&root).await.expect("initialize index");
    index.index_all().await.expect("index project");

    fixture.source("project/src/new.rs");
    let path = root.join("src").join("new.rs");
    let changes = [WatchedChange {
        path,
        structural: true,
    }];
    assert_eq!(index.plan_watch_batch(&changes).await.files, ["src/new.rs"]);
    let watched = index.watch_directories(&root, 100).expect("directories");
    assert!(watched.contains(&root.join("src")));
    let targets = ["src/new.rs".to_string()];
    assert_eq!(index.check_file_staleness(&targets).await, targets);
    index.sync_if_stale(&targets).await.expect("targeted sync");
    assert_eq!(indexed(&index).await, ["app.rs", "src/new.rs"]);
    index.sync().await.expect("full sync");
    assert_eq!(indexed(&index).await, ["app.rs", "src/new.rs"]);
}

/// F6: a targeted refresh drops a file the rules now ignore, as a full sync
/// does, unless a force-include glob names it.
#[tokio::test]
async fn targeted_refresh_removes_newly_ignored_files() {
    let fixture = Fixture::repository();
    let root = fixture.outer.join("nested");
    fixture.source("nested/app.rs");
    fixture.source("nested/forced.rs");
    fixture.source("nested/lib.rs");
    gix::init(&root).expect("initialize nested repository");
    let mut config = tokensave_core::config::load_config(&root).expect("load configuration");
    config.force_include.push("forced.rs".into());
    tokensave_core::config::save_config(&root, &config).expect("save configuration");
    let index = TokenSave::init(&root).await.expect("initialize index");
    index.index_all().await.expect("index project");
    assert_eq!(indexed(&index).await, ["app.rs", "forced.rs", "lib.rs"]);

    fixture.write("nested/.gitignore", "app.rs\nforced.rs\n");
    fixture.write("nested/app.rs", "pub fn changed() {}\n");
    let changes = [WatchedChange {
        path: root.join("app.rs"),
        structural: false,
    }];
    assert_eq!(index.plan_watch_batch(&changes).await.files, ["app.rs"]);
    let targets = ["app.rs", "forced.rs", "lib.rs"].map(String::from);
    assert_eq!(index.check_file_staleness(&targets).await, ["app.rs"]);
    index.sync_if_stale(&targets).await.expect("targeted sync");
    assert_eq!(indexed(&index).await, ["forced.rs", "lib.rs"]);
}
