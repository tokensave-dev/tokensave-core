//! Regression coverage for tokensave-dev/tokensave-cli#1398.

use std::fs;
use std::path::Path;
use std::process::Command;

use tokensave_core::config::{load_config, save_config};
use tokensave_core::cpu::CpuUsage;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::AmbiguousCall;
use tokensave_core::verify::verify;

const CALLER: &str = "export function caller(x: any) { return x.area(); }\n";
const KEEP: &str = "keep.ts";
const CHANGE: &str = "change.ts";
const ORPHAN: &str = "ORPHAN_AMBIGUOUS_CALL";

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "core.hooksPath=", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run Git");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn fixture(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    fs::write(root.join(".gitignore"), ".tokensave/\n").expect("ignore state");
    fs::write(
        root.join("a.ts"),
        "export class A { area() { return 1; } }\n",
    )
    .expect("first candidate");
    fs::write(
        root.join("b.ts"),
        "export class B { area() { return 2; } }\n",
    )
    .expect("second candidate");
    fs::write(root.join(KEEP), CALLER).expect("retained caller");
    fs::write(root.join(CHANGE), CALLER.replace("caller", "otherCaller")).expect("changed caller");
}

async fn open_fixture(root: &Path) -> TokenSave {
    let ts = TokenSave::init_with_cpu_usage(root, Some(CpuUsage::Low))
        .await
        .expect("initialize project");
    ts.index_all().await.expect("index project");
    ts
}

async fn calls(ts: &TokenSave, path: &str) -> Vec<AmbiguousCall> {
    ts.db()
        .get_ambiguous_calls(Some(path), 100)
        .await
        .expect("fetch caller ambiguities")
}

async fn assert_clean(root: &Path) {
    let report = verify(root, true, false).await;
    assert_eq!(report.exit_code(), 0, "{:?}", report.diagnostics);
}

#[tokio::test]
async fn incremental_sync_updates_ambiguity_ownership() {
    let dir = tempfile::tempdir().expect("temporary project");
    let root = dir.path();
    fixture(root);
    let mut ts = open_fixture(root).await;
    let retained = calls(&ts, KEEP).await;
    assert!(!retained.is_empty());
    assert!(!calls(&ts, CHANGE).await.is_empty());

    let renamed = "renamed.ts";
    fs::rename(root.join(CHANGE), root.join(renamed)).expect("rename caller");
    ts.sync().await.expect("sync the rename");
    assert!(calls(&ts, CHANGE).await.is_empty());
    let previous = calls(&ts, renamed).await;
    assert!(!previous.is_empty());

    fs::write(root.join(renamed), CALLER.replace("caller", "replacement")).expect("replace symbol");
    ts.sync().await.expect("sync replacement");
    let replacement = calls(&ts, renamed).await;
    assert_eq!(replacement.len(), previous.len());
    assert!(replacement.iter().all(|new| previous
        .iter()
        .all(|old| new.from_node_id != old.from_node_id)));

    fs::write(root.join(renamed), "export const noCaller = 123456;\n")
        .expect("remove the caller symbol");
    ts.sync().await.expect("sync symbol deletion");
    assert!(calls(&ts, renamed).await.is_empty());

    let removed = "removed.ts";
    let ignored = "ignored.ts";
    let excluded = root.join("excluded");
    fs::create_dir(&excluded).expect("create excluded fixture directory");
    fs::write(root.join(removed), CALLER).expect("caller to remove");
    fs::write(root.join(ignored), CALLER).expect("caller to ignore");
    fs::write(excluded.join(CHANGE), CALLER).expect("caller to exclude");
    ts.sync().await.expect("sync new callers");
    for path in [removed, ignored, "excluded/change.ts"] {
        assert!(!calls(&ts, path).await.is_empty(), "{path}");
    }

    fs::remove_file(root.join(removed)).expect("remove file");
    fs::write(root.join(".gitignore"), ".tokensave/\nignored.ts\n").expect("ignore caller");
    let mut config = load_config(root).expect("load config");
    config.exclude.push("excluded/**".into());
    save_config(root, &config).expect("save exclusions");
    drop(ts);
    ts = TokenSave::open(root).await.expect("reopen with exclusions");
    for _ in 0..2 {
        ts.sync().await.expect("sync file removals and exclusions");
        for path in [removed, ignored, "excluded/change.ts"] {
            assert!(calls(&ts, path).await.is_empty(), "{path}");
            assert!(ts.db().get_file(path).await.expect("file lookup").is_none());
        }
        let current = calls(&ts, KEEP).await;
        assert_eq!(current.len(), retained.len());
        assert_eq!(current[0].from_node_id, retained[0].from_node_id);
        assert_eq!(
            current[0].candidate_node_ids,
            retained[0].candidate_node_ids
        );
        assert_clean(root).await;
    }
}

#[tokio::test]
async fn full_reindex_repairs_legacy_orphans_and_rejects_stale_inserts() {
    let dir = tempfile::tempdir().expect("temporary project");
    let root = dir.path();
    fixture(root);
    let ts = open_fixture(root).await;
    let valid = calls(&ts, KEEP).await;
    assert!(!valid.is_empty());
    let db = ts.db();
    db.conn()
        .execute(
            "INSERT INTO ambiguous_calls VALUES ('removed', 'old', 'gone.ts', 1, '[]')",
            (),
        )
        .await
        .expect("inject legacy orphan");
    db.conn()
        .execute(
            "INSERT INTO ambiguous_calls
             SELECT from_node_id, 'wrong_file', 'wrong.ts', line, candidate_node_ids
             FROM ambiguous_calls WHERE file_path = ?1 LIMIT 1",
            libsql::params![KEEP],
        )
        .await
        .expect("inject mismatched file");
    let report = verify(root, true, false).await;
    assert!(report
        .diagnostics
        .iter()
        .any(|finding| finding.code == ORPHAN && finding.entity == "2 records"));

    let stale = calls(&ts, CHANGE).await;
    assert!(!stale.is_empty());
    fs::remove_file(root.join(CHANGE)).expect("delete source file");
    ts.index_all().await.expect("force full reindex");
    db.replace_ambiguous_calls(&[], &stale)
        .await
        .expect("discard stale results");
    db.replace_ambiguous_calls_for_refs(&[], &stale)
        .await
        .expect("discard stale incremental results");

    assert_eq!(calls(&ts, KEEP).await.len(), valid.len());
    for path in ["gone.ts", "wrong.ts", CHANGE] {
        assert!(calls(&ts, path).await.is_empty(), "{path}");
    }
    assert_clean(root).await;
}

#[tokio::test]
async fn failed_delete_and_clear_roll_back_ambiguities() {
    let dir = tempfile::tempdir().expect("temporary project");
    let root = dir.path();
    fixture(root);
    let ts = open_fixture(root).await;
    let before = calls(&ts, CHANGE).await;
    assert!(!before.is_empty());
    let db = ts.db();
    db.conn()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_file_delete BEFORE DELETE ON main.files
             BEGIN SELECT RAISE(ABORT, 'injected delete failure'); END;",
        )
        .await
        .expect("install failure injection");

    assert!(db.delete_file(CHANGE).await.is_err());
    assert_eq!(calls(&ts, CHANGE).await.len(), before.len());
    assert_clean(root).await;

    assert!(db.clear().await.is_err());
    assert_eq!(calls(&ts, CHANGE).await.len(), before.len());
    assert_clean(root).await;

    db.conn()
        .execute("DROP TRIGGER fail_file_delete", ())
        .await
        .expect("remove failure injection");
    fs::remove_file(root.join(CHANGE)).expect("remove source");
    ts.sync().await.expect("retry after rollback");
    assert!(calls(&ts, CHANGE).await.is_empty());
    assert_clean(root).await;
}

#[tokio::test]
async fn branch_switch_keeps_ambiguities_in_their_own_branch() {
    let dir = tempfile::tempdir().expect("temporary project");
    let root = dir.path();
    fixture(root);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    let main = open_fixture(root).await;
    assert!(!calls(&main, CHANGE).await.is_empty());
    drop(main);

    git(root, &["switch", "-qc", "remove-caller"]);
    git(root, &["rm", "--", CHANGE]);
    git(root, &["commit", "-qm", "remove caller"]);
    let branch = TokenSave::open(root).await.expect("open and track branch");
    branch.sync().await.expect("sync new branch");
    assert!(calls(&branch, CHANGE).await.is_empty());
    assert!(!calls(&branch, KEEP).await.is_empty());
    assert_clean(root).await;
    drop(branch);

    git(root, &["switch", "-q", "main"]);
    let main = TokenSave::open(root).await.expect("reopen main");
    main.sync().await.expect("refresh main after checkout");
    assert!(!calls(&main, CHANGE).await.is_empty());
    assert_clean(root).await;
}
