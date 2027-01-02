//! An incremental sync must not leave full-text entries for symbols that are
//! gone, even when one file yields two symbols with the same ID.

use std::path::Path;

use tokensave_core::tokensave::TokenSave;

/// Imports one name twice on one line, which gives two `use` symbols one ID.
const DUPLICATE_IMPORT: &str = "from . import zebra, zebra as z\n";

const UNRELATED: &str = "def alpha():\n    pass\n\ndef beta():\n    pass\n";

async fn full_text_index_matches_symbols(index: &TokenSave) -> bool {
    // A rank of 1 also compares the index with the symbol table.
    index
        .db()
        .conn()
        .execute(
            "INSERT INTO nodes_fts(nodes_fts, rank) VALUES('integrity-check', 1)",
            (),
        )
        .await
        .is_ok()
}

async fn search_names(index: &TokenSave, query: &str) -> Vec<String> {
    let results = index.search(query, 10).await.unwrap();
    results.into_iter().map(|result| result.node.name).collect()
}

async fn sync_source(index: &TokenSave, file: &Path, source: &str) {
    std::fs::write(file, source).unwrap();
    index.sync().await.unwrap();
}

/// Indexes the duplicate import, then syncs one edit that keeps it. The
/// directory must outlive the index.
async fn synced_duplicate_import() -> (tempfile::TempDir, TokenSave) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.py");
    std::fs::write(&file, DUPLICATE_IMPORT).unwrap();
    let index = TokenSave::init(dir.path()).await.unwrap();
    index.index_all().await.unwrap();
    sync_source(&index, &file, &format!("{DUPLICATE_IMPORT}# note\n")).await;
    (dir, index)
}

#[tokio::test]
async fn sync_keeps_the_full_text_index_matching_duplicate_symbol_ids() {
    let (_dir, index) = synced_duplicate_import().await;
    assert!(full_text_index_matches_symbols(&index).await);
}

#[tokio::test]
async fn search_does_not_return_another_symbol_for_a_removed_name() {
    let (dir, index) = synced_duplicate_import().await;
    sync_source(&index, &dir.path().join("a.py"), UNRELATED).await;
    assert_eq!(search_names(&index, "zebra").await, Vec::<String>::new());
}

#[tokio::test]
async fn full_index_repairs_stale_full_text_entries() {
    let (dir, index) = synced_duplicate_import().await;
    // Damage the index the way a writer without the pragma does.
    index
        .db()
        .conn()
        .execute_batch("PRAGMA recursive_triggers = OFF;")
        .await
        .unwrap();
    let source = format!("# again\n{DUPLICATE_IMPORT}");
    sync_source(&index, &dir.path().join("a.py"), &source).await;
    // Fails if the two imports stop sharing an ID, which the tests here need.
    assert!(!full_text_index_matches_symbols(&index).await);

    index.index_all().await.unwrap();
    assert!(full_text_index_matches_symbols(&index).await);
}
