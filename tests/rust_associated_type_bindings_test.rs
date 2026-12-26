//! Rust return edges for an associated type binding (issue #147).

use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::Edge;
use tokensave_core::types::EdgeKind;
use tokensave_core::types::ResolvedBy;

#[tokio::test]
async fn associated_type_binding_keeps_only_the_value_as_a_return_type() {
    check_associated_type_binding("rs").await;
}

#[cfg(feature = "lang-rattle")]
#[tokio::test]
async fn rattle_associated_type_binding_keeps_only_the_value_as_a_return_type() {
    check_associated_type_binding("rt").await;
}

async fn check_associated_type_binding(extension: &str) {
    let dir = TempDir::new().expect("create temp dir");
    fs::create_dir(dir.path().join("src")).expect("create src dir");
    let checkout_file = format!("src/checkout.{extension}");
    let lib_file = format!("src/lib.{extension}");
    fs::write(dir.path().join(&checkout_file), "pub struct Item;\n")
        .expect("write checkout module");
    fs::write(
        dir.path().join(&lib_file),
        "mod checkout;\n\
         pub fn names() -> impl Iterator<Item = u8> { std::iter::empty() }\n\
         pub fn items() -> impl Iterator<Item = checkout::Item> { std::iter::empty() }\n",
    )
    .expect("write library module");

    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.index_all().await.expect("index");
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let id = |qualified_name: &str| {
        &nodes
            .iter()
            .find(|node| node.qualified_name == qualified_name)
            .unwrap_or_else(|| panic!("missing node {qualified_name}"))
            .id
    };
    let names = id(&format!("{lib_file}::names"));
    let items = id(&format!("{lib_file}::items"));
    let item_type = id(&format!("{checkout_file}::Item"));

    let expected = vec![(items.clone(), item_type.clone())];
    assert_eq!(
        return_types(&ts).await,
        expected,
        "only items ({items}) should return Item, names ({names}) should have no edge"
    );

    ts.db()
        .insert_edges(&[Edge {
            source: names.clone(),
            target: item_type.clone(),
            kind: EdgeKind::Returns,
            line: Some(1),
            resolved_by: Some(ResolvedBy::ExactMatch),
        }])
        .await
        .expect("seed the incorrect edge from an older index");
    ts.db()
        .set_metadata("rust_extraction_revision", "1")
        .await
        .expect("set the previous Rust extraction revision");
    ts.sync().await.expect("sync previous index");
    assert_eq!(
        return_types(&ts).await,
        expected,
        "sync should remove the stale edge"
    );
}

async fn return_types(ts: &TokenSave) -> Vec<(String, String)> {
    ts.db()
        .get_edges_by_kind(EdgeKind::Returns)
        .await
        .expect("return edges")
        .into_iter()
        .map(|edge| (edge.source, edge.target))
        .collect()
}
