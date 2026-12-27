//! A typed-receiver call on an unindexed type must not fall back to a
//! same-named project method through `path-tail-match`.

use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::NodeKind;

#[tokio::test]
#[ignore = "the raw `items.append` sibling still binds by simple name"]
async fn python_list_append_does_not_bind_to_a_project_method() {
    let dir = TempDir::new().expect("temp dir");
    fs::create_dir_all(dir.path().join("pkg")).expect("dir");
    fs::write(
        dir.path().join("pkg/bag.py"),
        "class Collision:\n    def append(self, value):\n        return None\n",
    )
    .expect("write");
    fs::write(
        dir.path().join("pkg/app.py"),
        "def run():\n    items: list = []\n    items.append(1)\n",
    )
    .expect("write");
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.sync().await.expect("sync");
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let append = nodes
        .iter()
        .find(|n| n.kind == NodeKind::Method && n.name == "append")
        .expect("Collision.append");
    let callers = ts.get_callers(&append.id, 1).await.expect("callers");
    assert!(callers.is_empty(), "false edge: {callers:?}");
}
