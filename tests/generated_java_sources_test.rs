use std::fs;
use std::path::Path;
use std::process::Command;

use tokensave_core::config::{load_config, save_config};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::EdgeKind;

const SOURCE: &str = "src/Caller.java";
const GENERATED: &str = "build/generated/api/Generated.java";
const OUTSIDE: &str = "build/other/Outside.java";

fn write(root: &Path, path: &str, body: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().expect("fixture parent")).expect("create fixture directory");
    fs::write(path, body).expect("write fixture");
}

#[tokio::test]
async fn generated_sources_require_opt_in_and_disappear_after_deletion() {
    let dir = tempfile::tempdir().expect("temporary project");
    let root = dir.path();
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .output()
        .expect("initialize fixture repository");
    assert!(git.status.success(), "{git:?}");
    write(root, ".gitignore", "build/\n");
    write(
        root,
        SOURCE,
        "package api; class Caller { void call() { Generated.create(); } }",
    );
    write(
        root,
        GENERATED,
        "package api; class Generated { static void create() {} }",
    );
    write(root, OUTSIDE, "package api; class Outside {}");

    let index = TokenSave::init(root).await.expect("initialize");
    index.index_all().await.expect("index with default config");
    assert!(index.db().get_file(GENERATED).await.unwrap().is_none());
    drop(index);

    let mut config = load_config(root).expect("read project config");
    config.default_exclude.retain(|rule| rule != "**/build/**");
    config.force_include = vec!["build/generated/**/*.java".into(), SOURCE.into()];
    save_config(root, &config).expect("enable generated Java");

    let index = TokenSave::open(root)
        .await
        .expect("open with forced sources");
    let sync = index.sync().await.expect("sync generated Java");
    assert_eq!(sync.files_added, 1);
    assert!(index.db().get_file(OUTSIDE).await.unwrap().is_none());
    let nodes = index.get_all_nodes().await.expect("nodes");
    let callers: Vec<_> = nodes
        .iter()
        .filter(|node| node.file_path == SOURCE && node.name == "call")
        .collect();
    assert_eq!(callers.len(), 1);
    let generated = nodes
        .iter()
        .find(|node| node.file_path == GENERATED && node.name == "create")
        .expect("generated method with its original path");
    let calls = index.db().get_edges_by_kind(EdgeKind::Calls).await.unwrap();
    assert!(calls
        .iter()
        .any(|edge| edge.source == callers[0].id && edge.target == generated.id));

    fs::remove_file(root.join(GENERATED)).expect("remove generated file");
    let sync = index.sync().await.expect("sync deletion");
    assert_eq!(sync.files_removed, 1);
    assert!(index.db().get_file(GENERATED).await.unwrap().is_none());
    let calls = index.db().get_edges_by_kind(EdgeKind::Calls).await.unwrap();
    assert!(!calls.iter().any(|edge| edge.target == generated.id));
}
