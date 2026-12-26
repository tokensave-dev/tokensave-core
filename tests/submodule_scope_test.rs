use std::fs;
use std::path::Path;
use std::process::Command;

use tokensave_core::config;
use tokensave_core::cpu::CpuUsage;
use tokensave_core::tokensave::{TokenSave, WatchedChange};
use tokensave_core::types::NodeKind;

fn git(root: &Path, args: &[&str]) {
    let result = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .output()
        .expect("git installed");
    assert!(
        result.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn repo(root: &Path) {
    fs::create_dir(root).expect("new fixture");
    git(root, &["init"]);
    fs::write(root.join("own.rs"), "pub fn own() {}").expect("write source");
    git(root, &["add", "own.rs"]);
    git(root, &["commit", "-m", "initial"]);
}

fn policy(root: &Path, exclude: bool, ignore: bool) {
    let path = config::get_config_path(root);
    fs::create_dir_all(path.parent().expect("config dir")).expect("mkdir");
    let mut value = serde_json::to_value(config::load_config(root).expect("config")).expect("json");
    value["exclude_submodules"] = exclude.into();
    value["git_ignore"] = ignore.into();
    value["force_include"] = serde_json::json!(["modules/**"]);
    fs::write(path, serde_json::to_vec(&value).expect("encode")).expect("save config");
}

async fn index(root: &Path) -> TokenSave {
    let graph = TokenSave::init_with_cpu_usage(root, Some(CpuUsage::Low))
        .await
        .expect("init");
    graph.index_all().await.expect("index");
    graph
}

async fn files(graph: &TokenSave) -> Vec<String> {
    graph
        .get_all_nodes()
        .await
        .expect("query")
        .into_iter()
        .filter(|n| n.kind == NodeKind::File)
        .map(|n| n.file_path)
        .collect()
}

#[tokio::test]
async fn sync_changes_scope_and_incremental_updates_respect_it() {
    let temp = tempfile::tempdir().expect("temp");
    let base = temp.path().canonicalize().expect("root");
    let parent = base.join("parent");
    repo(&base.join("alpha"));
    repo(&parent);
    git(&parent, &["submodule", "add", "../alpha", "modules/a one"]);
    let graph = index(&parent).await;
    let child = "modules/a one/own.rs".to_string();
    assert!(files(&graph).await.contains(&child));
    drop(graph);
    policy(&parent, true, true);
    let graph = TokenSave::open(&parent).await.expect("reopen");
    graph.sync().await.expect("sync");
    let paths = files(&graph).await;
    assert!(paths.contains(&"own.rs".to_string()));
    assert!(!paths.contains(&child), "{paths:?}");
    assert!(!graph
        .watch_directories(&parent, 100)
        .expect("watch set")
        .contains(&parent.join("modules/a one")));
    let new = "modules/a one/new.rs".to_string();
    fs::write(parent.join(&new), "fn added() {}").expect("new source");
    let plan = graph
        .plan_watch_batch(&[WatchedChange {
            path: parent.join(&new),
            structural: true,
        }])
        .await;
    assert!(plan.files.is_empty());
    graph
        .sync_if_stale(std::slice::from_ref(&new))
        .await
        .expect("incremental");
    assert!(!files(&graph).await.contains(&new));
    drop(graph);
    policy(&parent, false, true);
    let graph = TokenSave::open(&parent).await.expect("reopen");
    graph.sync_if_stale(&[]).await.expect("restore");
    assert!(files(&graph).await.contains(&child));
}

#[tokio::test]
async fn scan_submodule_as_root_without_entering_its_own_gitlinks() {
    let temp = tempfile::tempdir().expect("temp");
    let base = temp.path().canonicalize().expect("root");
    let parent = base.join("parent");
    let alpha = base.join("alpha");
    repo(&base.join("leaf"));
    repo(&alpha);
    git(&alpha, &["submodule", "add", "../leaf", "modules/nested"]);
    git(&alpha, &["commit", "-m", "add nested"]);
    repo(&parent);
    git(&parent, &["submodule", "add", "../alpha", "alpha"]);
    git(&parent, &["submodule", "update", "--init", "--recursive"]);
    let root = parent.join("alpha");
    git(
        &root,
        &["init", "--separate-git-dir", "../../outside", "other"],
    );
    fs::write(root.join("other/plain.rs"), "fn plain() {}").expect("other source");
    assert!(root.join("modules/nested/own.rs").is_file());
    policy(&root, true, false);
    let paths = files(&index(&root).await).await;
    assert!(paths.contains(&"own.rs".to_string()), "{paths:?}");
    assert!(paths.contains(&"other/plain.rs".to_string()), "{paths:?}");
    assert!(
        !paths.contains(&"modules/nested/own.rs".to_string()),
        "{paths:?}"
    );
}
