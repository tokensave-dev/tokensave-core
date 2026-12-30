use std::fs;

use tokensave_core::tokensave::TokenSave;

#[tokio::test]
async fn read_only_path_sample_is_bounded_and_updates_after_sync() {
    let dir = tempfile::tempdir().expect("temporary project");
    for path in ["z.rs", "b.rs", "a.rs"] {
        fs::write(dir.path().join(path), "pub fn example() {}\n").expect("write fixture");
    }
    let index = TokenSave::init(dir.path()).await.expect("initialize");
    index.index_all().await.expect("index");

    let reader = TokenSave::open_read_only(dir.path(), None)
        .await
        .expect("open selected graph");
    assert!(reader
        .db()
        .sample_indexed_paths(0)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        reader.db().sample_indexed_paths(2).await.unwrap(),
        ["a.rs", "b.rs"]
    );
    assert_eq!(
        reader.db().sample_indexed_paths(10).await.unwrap(),
        ["a.rs", "b.rs", "z.rs"]
    );

    fs::remove_file(dir.path().join("a.rs")).expect("remove source");
    index.sync().await.expect("sync deletion");
    assert_eq!(reader.db().sample_indexed_paths(1).await.unwrap(), ["b.rs"]);
}
