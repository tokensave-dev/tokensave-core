//! A sync that extracts many files again replaces two derived tables at once:
//! the reverse-dispatch caller map and the searchable bodies. An interruption
//! must not leave either of them incomplete for good.
//!
//! The only test in this file, because a cancellation applies to the process.

use std::collections::BTreeSet;
use std::fs;

use tempfile::TempDir;
use tokensave_core::cancel;
use tokensave_core::tokensave::TokenSave;

/// More than the sync needs to count as large.
const FILES: usize = 120;

/// The file at which the interrupted sync stops.
const STOP_AT: usize = 40;

async fn rows(ts: &TokenSave, sql: &str) -> BTreeSet<String> {
    let mut rows = ts.db().conn().query(sql, ()).await.expect("query");
    let mut found = BTreeSet::new();
    while let Some(row) = rows.next().await.expect("row") {
        found.insert(row.get::<String>(0).expect("text"));
    }
    found
}

async fn dispatch(ts: &TokenSave) -> BTreeSet<String> {
    rows(
        ts,
        "SELECT concrete_method_id || ' ' || trait_method_id || ' ' || caller_id || ' ' || line
         FROM trait_dispatch_callers",
    )
    .await
}

/// Each row with its rowid left out, so that a duplicate would go unseen; the
/// count comes with it.
async fn bodies(ts: &TokenSave) -> (BTreeSet<String>, BTreeSet<String>) {
    (
        rows(ts, "SELECT node_id || ' ' || body FROM executable_body_fts").await,
        rows(ts, "SELECT CAST(COUNT(*) AS TEXT) FROM executable_body_fts").await,
    )
}

#[tokio::test]
async fn an_interrupted_large_sync_is_completed_by_the_next_one() {
    let dir = TempDir::new().expect("create temp dir");
    fs::write(
        dir.path().join("runner.rs"),
        "pub trait Runner { fn run_job(&self); }\n\
         pub fn start(job: &dyn Runner) { job.run_job(); }\n",
    )
    .expect("write fixture");
    for number in 0..FILES {
        fs::write(
            dir.path().join(format!("job{number}.rs")),
            format!(
                "use crate::runner::Runner;\npub struct Job{number};\n\
                 impl Runner for Job{number} {{\n    fn run_job(&self) {{ let warehouse = \"shipment\"; }}\n}}\n"
            ),
        )
        .expect("write fixture");
    }
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.index_all().await.expect("index");
    let expected_dispatch = dispatch(&ts).await;
    let expected_bodies = bodies(&ts).await;
    assert_eq!(expected_dispatch.len(), FILES, "one caller for each job");
    assert!(expected_bodies.0.len() >= FILES);

    // An index from an earlier version extracts every Rust file again.
    let outdate = || ts.db().set_metadata("rust_extraction_revision", "1");
    outdate().await.expect("set the earlier revision");
    let interrupted = ts
        .sync_with_progress(|current, _, _| {
            if current == STOP_AT {
                cancel::request();
            }
        })
        .await;
    cancel::reset();
    assert!(interrupted.is_err(), "the sync was not interrupted");
    assert_ne!(dispatch(&ts).await, expected_dispatch);
    assert_eq!(bodies(&ts).await, expected_bodies, "bodies are kept");

    ts.sync().await.expect("sync");
    assert_eq!(dispatch(&ts).await, expected_dispatch);
    assert_eq!(bodies(&ts).await, expected_bodies);

    // A sync that only resolves again deletes and restores the map as well.
    ts.db()
        .set_metadata("resolution_pending", "1")
        .await
        .expect("mark the resolution as pending");
    ts.sync().await.expect("sync");
    assert_eq!(dispatch(&ts).await, expected_dispatch);

    // The next process finds the mark of an interrupted sync.
    outdate().await.expect("set the earlier revision");
    let interrupted = ts
        .sync_with_progress(|current, _, _| {
            if current == STOP_AT {
                cancel::request();
            }
        })
        .await;
    cancel::reset();
    assert!(interrupted.is_err(), "the sync was not interrupted");
    drop(ts);
    let ts = TokenSave::open(dir.path()).await.expect("open");
    ts.sync().await.expect("sync");
    assert_eq!(dispatch(&ts).await, expected_dispatch);
    assert_eq!(bodies(&ts).await, expected_bodies);
}
