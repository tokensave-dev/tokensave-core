//! Resolution must depend on the source, not on the order nodes are stored in
//! (tokensave-dev/tokensave-workspace#20).

use std::fs;
use std::path::Path;

use tempfile::TempDir;
use tokensave_core::resolution::ReferenceResolver;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::EdgeKind;

const LIB: &str = "pub mod db;\npub mod run;\n";
const DB: &str = "pub enum Val {\n    Text(String),\n}\n\n\
    impl From<&str> for Val {\n    fn from(value: &str) -> Self {\n        \
    Val::Text(value.to_string())\n    }\n}\n\n\
    impl From<String> for Val {\n    fn from(value: String) -> Self {\n        \
    Val::Text(value)\n    }\n}\nimpl Val { pub fn empty() -> Self { todo!() } }\n";
const RUN: &str =
    "use crate::db::Val;\n\npub fn run_one() -> Val {\n    let _ = Val::empty();\n    Val::from(\"literal\")\n}\n";

fn write(root: &Path, name: &str, content: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().expect("fixture has a parent")).expect("create dir");
    fs::write(path, content).expect("write fixture");
}

/// `caller -> callee@line` for every resolved call.
async fn calls(ts: &TokenSave) -> Vec<String> {
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let node = |id: &str| nodes.iter().find(|node| node.id == id).expect("edge node");
    let mut calls: Vec<String> = ts
        .db()
        .get_edges_by_kind(EdgeKind::Calls)
        .await
        .expect("calls edges")
        .iter()
        .map(|edge| {
            let target = node(&edge.target);
            format!(
                "{} -> {}@{}",
                node(&edge.source).qualified_name,
                target.qualified_name,
                target.start_line
            )
        })
        .collect();
    calls.sort();
    calls
}

/// Two imports whose paths end in `client`, so both claim that qualifier.
const GO_MAIN: &str = "package main\n\nimport (\n\tclient \"example.com/m/a/client\"\n\t\
    \"example.com/m/b/client\"\n)\n\nfunc main() {\n\tclient.Fetch()\n\tother.Fetch()\n}\n";

#[tokio::test]
async fn reversed_node_order_resolves_to_the_same_target() {
    let dir = TempDir::new().expect("temp dir");
    write(dir.path(), "src/lib.rs", LIB);
    write(dir.path(), "src/db.rs", DB);
    write(dir.path(), "src/run.rs", RUN);
    write(dir.path(), "main.go", GO_MAIN);
    write(
        dir.path(),
        "a/client/a.go",
        "package client\n\nfunc Fetch() {}\n",
    );
    write(
        dir.path(),
        "b/client/b.go",
        "package other\n\nfunc Fetch() {}\n",
    );
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.sync().await.expect("sync");
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let mut reversed = nodes.clone();
    reversed.reverse();
    let refs = ts.db().get_unresolved_refs().await.expect("references");

    let targets = |nodes: &[_]| {
        let result = ReferenceResolver::from_nodes(nodes).resolve_all(&refs);
        // The resolver has no argument type evidence to choose between the
        // two From impls. Their candidate IDs must also be order independent.
        let tie = result
            .ambiguous
            .iter()
            .find(|call| call.reference_name.ends_with("Val::from"))
            .expect("two From impls");
        assert_eq!(tie.candidate_node_ids.len(), 2);
        let mut found: Vec<_> = result
            .resolved
            .into_iter()
            .map(|r| (r.original.reference_name, r.original.line, r.target_node_id))
            .collect();
        found.sort();
        (found, tie.candidate_node_ids.clone())
    };
    let forward = targets(&nodes);
    assert!(
        forward
            .0
            .iter()
            .any(|(name, _, _)| name.ends_with("Val::empty")),
        "{forward:?}"
    );
    assert!(
        forward.0.iter().any(|(name, _, _)| name == "client.Fetch"),
        "{forward:?}"
    );
    assert_eq!(forward, targets(&reversed));
}

#[tokio::test]
async fn undoing_edits_restores_the_fresh_call_targets() {
    let dir = TempDir::new().expect("temp dir");
    write(dir.path(), "src/lib.rs", LIB);
    write(dir.path(), "src/db.rs", DB);
    write(dir.path(), "src/run.rs", RUN);
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.index_all().await.expect("index");
    let fresh = calls(&ts).await;
    let ties = ts.db().get_ambiguous_calls(None, 10).await.expect("ties");
    assert_eq!(ties.len(), 1);
    assert_eq!(ties[0].candidate_node_ids.len(), 2);
    assert!(!fresh.iter().any(|call| call.contains("Val::from@")));
    assert!(
        fresh
            .iter()
            .any(|call| call.contains("run_one -> src/db.rs::Val::empty@")),
        "{fresh:?}"
    );

    for edited in [
        format!("// moved\n{DB}"),
        DB.replace("fn from(value: &str)", "fn from(text: &str)"),
        DB.replace("impl From<&str>", "// gap\nimpl From<&str>"),
    ] {
        write(dir.path(), "src/db.rs", &edited);
        ts.sync().await.expect("sync edit");
        write(dir.path(), "src/db.rs", DB);
        ts.sync().await.expect("sync undo");
        assert_eq!(calls(&ts).await, fresh);
        let restored = ts
            .db()
            .get_ambiguous_calls(None, 10)
            .await
            .expect("restored ties");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].candidate_node_ids, ties[0].candidate_node_ids);
    }
}

/// Indexes a Go project with packages `a/client` and `b/client`, whose clauses
/// are `a` and `b`, and returns the file each `Fetch` call in `main` reaches.
async fn go_fetch_targets(imports: &str, a: &str, b: &str) -> Vec<(String, String)> {
    let dir = TempDir::new().expect("temp dir");
    let main = format!(
        "package main\n\nimport (\n{imports}\n)\n\nfunc main() {{\n\tclient.Fetch()\n\tother.Fetch()\n}}\n"
    );
    write(dir.path(), "main.go", &main);
    for (path, package) in [("a/client/a.go", a), ("b/client/b.go", b)] {
        let source = format!("package {package}\n\nfunc Fetch() {{}}\n");
        write(dir.path(), path, &source);
    }
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.index_all().await.expect("index");
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let refs = ts.db().get_unresolved_refs().await.expect("references");
    let mut found: Vec<_> = ReferenceResolver::from_nodes(&nodes)
        .resolve_all(&refs)
        .resolved
        .into_iter()
        .filter(|found| found.original.reference_name.ends_with(".Fetch"))
        .map(|found| {
            let target = nodes.iter().find(|node| node.id == found.target_node_id);
            (
                found.original.reference_name,
                target.expect("target node").file_path.clone(),
            )
        })
        .collect();
    found.sort();
    found
}

#[tokio::test]
async fn go_blank_import_does_not_claim_a_qualifier() {
    let client = |file: &str| ("client.Fetch".to_string(), file.to_string());
    let blank_last = "\t\"example.com/m/a/client\"\n\t_ \"example.com/m/b/client\"";
    let blank_first = "\t_ \"example.com/m/a/client\"\n\t\"example.com/m/b/client\"";
    for (imports, expected) in [
        (blank_last, "a/client/a.go"),
        (blank_first, "b/client/b.go"),
    ] {
        let found = go_fetch_targets(imports, "client", "client").await;
        assert!(found.contains(&client(expected)), "{imports}: {found:?}");
    }
}
