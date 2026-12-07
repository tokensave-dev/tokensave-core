//! Rust `impl` blocks linked to the type they add to with `reopens` edges
//! (tokensave-dev/tokensave-cli#1234).

use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::EdgeKind;

async fn init_temp_repo(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    for (name, content) in files {
        write(&dir, name, content);
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    (dir, ts)
}

fn write(dir: &TempDir, name: &str, content: &str) {
    let full = dir.path().join(name);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    fs::write(&full, content).expect("write fixture file");
}

/// Every `reopens` edge as `(source file:signature, target file:name)`.
async fn reopens(ts: &TokenSave) -> Vec<(String, String)> {
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let label = |id: &str, signature: bool| {
        nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| {
                let text = if signature {
                    n.signature.clone().unwrap_or_default()
                } else {
                    n.name.clone()
                };
                format!("{}:{text}", n.file_path)
            })
            .unwrap_or_else(|| id.to_string())
    };
    let mut out: Vec<(String, String)> = ts
        .db()
        .get_edges_by_kind(EdgeKind::Reopens)
        .await
        .expect("reopens edges")
        .iter()
        .map(|e| (label(&e.source, true), label(&e.target, false)))
        .collect();
    out.sort();
    out
}

const LIB: &str = "pub mod a;\npub mod b;\npub mod c;\n";

const A: &str = "pub struct Item;\nimpl Item {\n    pub fn a(&self) {}\n}\n";

const B: &str = "pub struct Item;\npub enum Mode { On }\n";

/// An `impl` in a third file for one of two same-named structs, plus
/// generic, reference and trait impls and self types that name no type.
const C: &str = r"use crate::b::Item;
use crate::b::Mode;

impl Item {
    pub fn c(&self) {}
}

impl<'a> std::fmt::Display for &'a Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

pub struct Wrapper<T>(T);

impl<T> Wrapper<T> {
    pub fn get(&self) -> &T {
        &self.0
    }
}

impl Clone for (u8, u8) {
    fn clone(&self) -> Self {
        *self
    }
}

impl dyn std::any::Any {}
";

#[tokio::test]
async fn impl_blocks_reopen_the_type_they_name() {
    let (_dir, ts) = init_temp_repo(&[
        ("src/lib.rs", LIB),
        ("src/a.rs", A),
        ("src/b.rs", B),
        ("src/c.rs", C),
    ])
    .await;

    let edges = reopens(&ts).await;

    let expected = [
        ("src/a.rs:impl Item", "src/a.rs:Item"),
        ("src/c.rs:impl Item", "src/b.rs:Item"),
        (
            "src/c.rs:impl std::fmt::Display for &'a Mode",
            "src/b.rs:Mode",
        ),
        ("src/c.rs:impl Wrapper<T>", "src/c.rs:Wrapper"),
    ];
    for (source, target) in expected {
        assert!(
            edges.contains(&(source.to_string(), target.to_string())),
            "missing {source} -> {target} in {edges:#?}"
        );
    }
    assert_eq!(edges.len(), expected.len(), "{edges:#?}");
}

#[tokio::test]
async fn a_reopening_rebuild_keeps_rust_impl_links() {
    let (dir, ts) = init_temp_repo(&[("src/lib.rs", LIB), ("src/a.rs", A), ("src/b.rs", B)]).await;
    let before = reopens(&ts).await;
    assert!(!before.is_empty());

    // A C# change rebuilds every C# and Ruby reopening.
    write(&dir, "src/Part.cs", "public partial class P { }\n");
    ts.sync().await.expect("sync after C# change");
    ts.db().rebuild_reopenings().await.expect("rebuild");

    assert_eq!(reopens(&ts).await, before);
}

#[tokio::test]
async fn an_edited_impl_is_relinked() {
    let (dir, ts) = init_temp_repo(&[("src/lib.rs", LIB), ("src/a.rs", A), ("src/b.rs", B)]).await;

    write(
        &dir,
        "src/c.rs",
        "use crate::b::Item;\nimpl Item {\n    pub fn c(&self) {}\n}\n",
    );
    ts.sync().await.expect("sync after edit");

    assert!(
        reopens(&ts).await.contains(&(
            "src/c.rs:impl Item".to_string(),
            "src/b.rs:Item".to_string()
        )),
        "{:#?}",
        reopens(&ts).await
    );
}

#[tokio::test]
async fn renaming_a_struct_plans_its_impl_headers_as_graph_sites() {
    let (_dir, ts) = init_temp_repo(&[
        ("src/lib.rs", LIB),
        ("src/a.rs", A),
        ("src/b.rs", B),
        (
            "src/c.rs",
            "use crate::b::Item;\nimpl Item {\n    pub fn c(&self) {}\n}\n",
        ),
    ])
    .await;
    let target = ts
        .get_all_nodes()
        .await
        .expect("nodes")
        .into_iter()
        .find(|n| n.kind == tokensave_core::types::NodeKind::Struct && n.file_path == "src/b.rs")
        .expect("b's Item");

    let plan = ts
        .plan_rename(target, Some("Entry"), None)
        .await
        .expect("plan");

    let reopens: Vec<(String, u32)> = plan
        .sites
        .iter()
        .filter(|site| site.kind == "reopens")
        .map(|site| (site.file.clone(), site.line))
        .collect();
    assert_eq!(reopens, [("src/c.rs".to_string(), 2)], "{:#?}", plan.sites);
}
