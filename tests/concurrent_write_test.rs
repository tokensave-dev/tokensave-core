//! Graph writes while another process holds SQLite's write lock (#140).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokensave_core::db::Database;
use tokensave_core::errors::Result;
use tokensave_core::extraction::CExtractor;
use tokensave_core::resolution::AmbiguityRefKey;
use tokensave_core::types::Edge;
use tokensave_core::types::EdgeKind;
use tokensave_core::types::ExecutableBodyDocument;
use tokensave_core::types::ExtractionResult;
use tokensave_core::types::FileKind;
use tokensave_core::types::FileRecord;
use tokio::sync::oneshot;

const FILE: &str = "src/a.c";

fn extraction() -> ExtractionResult {
    CExtractor::extract_source(
        FILE,
        "int helper(void)\n{\n\treturn 1;\n}\n\nint run(void)\n{\n\treturn helper();\n}\n",
    )
}

fn calls(result: &ExtractionResult) -> Vec<Edge> {
    vec![Edge {
        source: result.nodes[2].id.clone(),
        target: result.nodes[1].id.clone(),
        kind: EdgeKind::Calls,
        line: Some(7),
        resolved_by: None,
    }]
}

fn ref_keys(result: &ExtractionResult) -> Vec<AmbiguityRefKey> {
    let keys: Vec<_> = result
        .unresolved_refs
        .iter()
        .map(AmbiguityRefKey::from)
        .collect();
    assert!(!keys.is_empty(), "the fixture has a call");
    keys
}

fn file_record() -> FileRecord {
    FileRecord {
        path: FILE.to_string(),
        content_hash: "hash".to_string(),
        size: 1,
        modified_at: 1,
        indexed_at: 1,
        node_count: 3,
        kind: FileKind::Code,
    }
}

fn body(result: &ExtractionResult) -> Vec<ExecutableBodyDocument> {
    vec![ExecutableBodyDocument {
        node_id: result.nodes[1].id.clone(),
        file_path: FILE.to_string(),
        body: "return 1".to_string(),
    }]
}

/// Runs `write` on a connection that has not been used yet, while another one
/// holds the write lock. The other write commits a little after the task of
/// `write` has reported that it starts. Nothing outside `SQLite` shows that the
/// write is already waiting, hence the short sleep after the report.
async fn write_while_locked<F, W>(path: &Path, write: W) -> Result<()>
where
    F: std::future::Future<Output = Result<()>> + Send + 'static,
    W: FnOnce(Arc<Database>) -> F,
{
    let (db, _) = Database::open(path).await?;
    let holder = libsql::Builder::new_local(path).build().await?.connect()?;
    holder.execute("BEGIN IMMEDIATE", ()).await?;
    holder
        .execute(
            "INSERT INTO metadata (key, value) VALUES ('other', '1')
             ON CONFLICT(key) DO UPDATE SET value = value + 1",
            (),
        )
        .await?;
    let (started, has_started) = oneshot::channel();
    let write = write(Arc::new(db));
    let writer = tokio::spawn(async move {
        started.send(()).expect("the test waits for the start");
        write.await
    });
    has_started.await.expect("the writer starts");
    tokio::time::sleep(Duration::from_millis(200)).await;
    holder.execute("COMMIT", ()).await?;
    writer.await.expect("the write does not panic")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graph_writes_wait_for_another_writer() {
    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("graph.db");
    let (db, _) = Database::initialize(&path).await.expect("initialize");
    let result = extraction();
    db.insert_nodes(&result.nodes).await.expect("seed nodes");
    db.insert_executable_body_documents(&body(&result))
        .await
        .expect("seed body");
    db.set_metadata("rails_routes_pending", "1")
        .await
        .expect("seed metadata");
    drop(db);

    let mut failures = Vec::new();
    macro_rules! check {
        ($name:literal, |$db:ident| $write:expr) => {
            let outcome = write_while_locked(&path, |$db| async move { $write.await }).await;
            if let Err(error) = outcome {
                failures.push(format!("{}: {error}", $name));
            }
        };
    }
    check!("insert_executable_body_documents", |db| db
        .insert_executable_body_documents(&body(&extraction())));
    check!("insert_nodes", |db| db.insert_nodes(&extraction().nodes));
    check!("insert_edges", |db| db.insert_edges(&calls(&extraction())));
    check!("insert_unresolved_refs", |db| db
        .insert_unresolved_refs(&extraction().unresolved_refs));
    check!("upsert_files", |db| db.upsert_files(&[file_record()]));
    check!("replace_ambiguous_calls", |db| db
        .replace_ambiguous_calls(&[FILE.to_string()], &[]));
    check!("replace_ambiguous_calls_for_refs", |db| db
        .replace_ambiguous_calls_for_refs(
            &ref_keys(&extraction()),
            &[]
        ));
    check!("rebuild_reopenings", |db| db.rebuild_reopenings());
    check!("rebuild_rails_routes", |db| db.rebuild_rails_routes());
    check!("insert_all", |db| db.insert_all(
        &extraction().nodes,
        &calls(&extraction()),
        &[file_record()]
    ));
    check!("delete_nodes_by_file", |db| db.delete_nodes_by_file(FILE));
    check!("clear", |db| db.clear());
    assert!(failures.is_empty(), "{failures:#?}");

    let (db, _) = Database::open(&path).await.expect("open");
    let other = db.get_metadata("other").await.expect("metadata");
    assert_eq!(other.as_deref(), Some("12"));
}

/// The transaction holds the write lock from its start, so a failed write must
/// not leave it open.
#[tokio::test]
async fn a_failed_write_releases_the_lock() {
    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("graph.db");
    let (db, _) = Database::initialize(&path).await.expect("initialize");
    let result = extraction();
    db.insert_nodes(&result.nodes).await.expect("seed nodes");
    for table in ["nodes", "edges", "files", "unresolved_refs"] {
        db.conn()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_{table} BEFORE INSERT ON {table}
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
            ))
            .await
            .expect("create trigger");
    }
    let records = [file_record()];
    let edges = calls(&result);
    for outcome in [
        db.insert_nodes(&result.nodes).await,
        db.insert_edges(&edges).await,
        db.upsert_files(&records).await,
        db.insert_unresolved_refs(&result.unresolved_refs).await,
        db.insert_all(&result.nodes, &edges, &records).await,
    ] {
        let error = outcome.expect_err("the trigger fails the write");
        assert!(error.to_string().contains("injected failure"), "{error}");
    }
    assert!(db.conn().is_autocommit(), "a transaction is still open");

    // SQLite has no triggers on virtual tables.
    db.conn()
        .execute("DROP TABLE executable_body_fts", ())
        .await
        .expect("drop table");
    let error = db
        .insert_executable_body_documents(&body(&result))
        .await
        .expect_err("the table is missing");
    assert!(error.to_string().contains("no such table"), "{error}");
    assert!(db.conn().is_autocommit(), "a transaction is still open");
}

#[tokio::test]
async fn unresolved_reference_batches_keep_order_and_roll_back_together() {
    let dir = tempfile::tempdir().expect("temporary graph directory");
    let (db, _) = Database::initialize(&dir.path().join("graph.db"))
        .await
        .expect("initialize graph");
    let extracted = extraction();
    db.insert_nodes(&extracted.nodes).await.expect("seed nodes");
    let mut reference = extracted.unresolved_refs[0].clone();
    reference.reference_name = "Widget::helper".into();
    reference.reference_kind = EdgeKind::Calls;

    db.insert_unresolved_refs(&[]).await.expect("empty batch");
    assert_eq!(db.count_unresolved_refs().await.expect("count"), 0);

    // Two full batches plus a tail, including an intentional duplicate.
    let mut references: Vec<_> = (0..256)
        .map(|column| {
            let mut reference = reference.clone();
            reference.column = column;
            reference
        })
        .collect();
    references.push(references[0].clone());
    db.insert_unresolved_refs(&references)
        .await
        .expect("insert multiple batches");
    let read = db
        .get_unresolved_refs_after(0, references.len() + 1)
        .await
        .expect("read references in insertion order");
    assert_eq!(
        read.into_iter().map(|(_, row)| row).collect::<Vec<_>>(),
        references
    );
    let (count, _) = db
        .get_call_references_by_name("helper", 1)
        .await
        .expect("query indexed reference leaf");
    assert_eq!(count, references.len());

    // Fail on the tail after both full statements have succeeded.
    references.last_mut().expect("tail reference").from_node_id = "missing node".into();
    db.insert_unresolved_refs(&references)
        .await
        .expect_err("foreign key rejects the tail");
    assert!(db.conn().is_autocommit());
    assert_eq!(
        db.count_unresolved_refs().await.expect("count"),
        references.len()
    );
}
