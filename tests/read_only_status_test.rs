use std::fs;
use std::path::Path;
use std::time::SystemTime;

use tokensave_core::config::get_tokensave_dir;
use tokensave_core::tokensave::TokenSave;

fn snapshot(path: &Path) -> (Vec<u8>, SystemTime) {
    (
        fs::read(path).expect("read project state"),
        fs::metadata(path)
            .expect("project state metadata")
            .modified()
            .expect("project state modification time"),
    )
}

#[tokio::test]
async fn read_only_status_preserves_graph_and_config_files() {
    let dir = tempfile::tempdir().expect("temporary project");
    let root = dir.path();
    fs::write(root.join("lib.rs"), "pub fn example() {}\n").expect("write fixture");
    let index = TokenSave::init(root).await.expect("initialize");
    index.index_all().await.expect("index fixture");
    let graph_path = index.db_path();
    let expected = index.get_stats().await.expect("baseline status");
    drop(index);

    let config_path = get_tokensave_dir(root).join("config.json");
    let graph_before = snapshot(&graph_path);
    let config_before = snapshot(&config_path);

    let reader = TokenSave::open_read_only(root, None)
        .await
        .expect("open selected graph");
    let actual = reader.get_stats().await.expect("read-only status");
    assert_eq!(actual.file_count, 1);
    assert_eq!(actual.node_count, expected.node_count);
    assert_eq!(actual.last_full_sync_at, expected.last_full_sync_at);
    drop(reader);

    assert_eq!(snapshot(&graph_path), graph_before);
    assert_eq!(snapshot(&config_path), config_before);
}
