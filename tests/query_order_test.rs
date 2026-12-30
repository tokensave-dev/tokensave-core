//! Query results do not depend on the order in which rows were written.
//!
//! A full index writes nodes in ID order, edges ordered by source, target,
//! kind and line, and function bodies file by file. A sync deletes the rows of
//! a changed file and writes them again after all the others. Where a query
//! left ties open, a synced index therefore answered differently from a fresh
//! index of the same files.

use std::fs;
use std::path::Path;

use tempfile::TempDir;
use tokensave_core::db::Database;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::BuildContextOptions;
use tokensave_core::types::Edge;
use tokensave_core::types::EdgeKind;
use tokensave_core::types::ExecutableBodyDocument;
use tokensave_core::types::Node;
use tokensave_core::types::NodeKind;
use tokensave_core::types::Visibility;

/// A function called `name` on line `line` of `file`.
fn node(id: &str, name: &str, file: &str, line: u32) -> Node {
    Node {
        id: id.to_string(),
        kind: NodeKind::Function,
        name: name.to_string(),
        qualified_name: format!("{file}::{name}"),
        file_path: file.to_string(),
        start_line: line,
        attrs_start_line: line,
        end_line: line,
        start_column: 0,
        end_column: 1,
        signature: Some(format!("fn {name}()")),
        docstring: None,
        visibility: Visibility::default(),
        is_async: false,
        branches: 0,
        loops: 0,
        returns: 0,
        max_nesting: 0,
        unsafe_blocks: 0,
        unchecked_calls: 0,
        assertions: 0,
        cognitive_complexity: 0,
        distinct_operators: 0,
        distinct_operands: 0,
        total_operators: 0,
        total_operands: 0,
        updated_at: 0,
        parent_id: None,
    }
}

fn edge(source: &str, target: &str, kind: EdgeKind, line: u32) -> Edge {
    Edge {
        source: source.to_string(),
        target: target.to_string(),
        kind,
        line: Some(line),
        resolved_by: None,
    }
}

/// A database that holds the rows in the order given.
async fn database(
    nodes: &[Node],
    edges: &[Edge],
    bodies: &[ExecutableBodyDocument],
) -> (TempDir, Database) {
    let dir = TempDir::new().expect("create temp dir");
    let (db, _) = Database::initialize(&dir.path().join("test.db"))
        .await
        .expect("create database");
    db.insert_nodes(nodes).await.expect("insert nodes");
    db.insert_edges(edges).await.expect("insert edges");
    db.insert_executable_body_documents(bodies)
        .await
        .expect("insert bodies");
    (dir, db)
}

/// The same rows in the order of a full index and in reverse.
fn both_orders<T: Clone>(rows: Vec<T>) -> [Vec<T>; 2] {
    let reversed = rows.iter().rev().cloned().collect();
    [rows, reversed]
}

fn ids(nodes: &[Node]) -> Vec<&str> {
    nodes.iter().map(|node| node.id.as_str()).collect()
}

/// Four symbols and a hub that calls and is called by each of them. The rows
/// are in the order of a full index.
fn graph() -> (Vec<Node>, Vec<Edge>, Vec<Edge>) {
    let mut nodes: Vec<Node> = ["a", "b", "c", "d"]
        .iter()
        .map(|id| node(id, id, "src/lib.rs", 1))
        .collect();
    nodes.push(node("hub", "hub", "src/hub.rs", 1));
    let outgoing = vec![
        edge("hub", "a", EdgeKind::Uses, 1),
        edge("hub", "b", EdgeKind::Calls, 7),
        edge("hub", "c", EdgeKind::Calls, 2),
        edge("hub", "d", EdgeKind::Calls, 7),
    ];
    let incoming = vec![
        edge("a", "hub", EdgeKind::Uses, 1),
        edge("b", "hub", EdgeKind::Calls, 7),
        edge("c", "hub", EdgeKind::Calls, 2),
        edge("d", "hub", EdgeKind::Calls, 7),
    ];
    (nodes, outgoing, incoming)
}

#[tokio::test]
async fn outgoing_edges_have_one_order() {
    let (nodes, outgoing, _) = graph();
    for edges in both_orders(outgoing) {
        let (_dir, db) = database(&nodes, &edges, &[]).await;

        for kinds in [&[][..], &[EdgeKind::Calls, EdgeKind::Uses][..]] {
            let found = db.get_outgoing_edges("hub", kinds).await.expect("query");

            let targets: Vec<&str> = found.iter().map(|e| e.target.as_str()).collect();
            // By kind, then line, then target.
            assert_eq!(targets, ["c", "b", "d", "a"], "kinds {kinds:?}");
        }
    }
}

#[tokio::test]
async fn incoming_edges_have_one_order() {
    let (nodes, _, incoming) = graph();
    for edges in both_orders(incoming) {
        let (_dir, db) = database(&nodes, &edges, &[]).await;
        let hub = ["hub".to_string()];

        for kinds in [&[][..], &[EdgeKind::Calls, EdgeKind::Uses][..]] {
            let one = db.get_incoming_edges("hub", kinds).await.expect("query");
            let many = db
                .get_incoming_edges_bulk(&hub, kinds)
                .await
                .expect("bulk query");

            for found in [one, many] {
                let sources: Vec<&str> = found.iter().map(|e| e.source.as_str()).collect();
                // By kind, then source, then line.
                assert_eq!(sources, ["b", "c", "d", "a"], "kinds {kinds:?}");
            }
        }
    }
}

/// Four symbols whose text matches equally well, in ID order.
fn equal_matches(name: &str) -> Vec<Node> {
    ["f1", "f2", "f3", "f4"]
        .iter()
        .map(|id| node(id, name, "src/lib.rs", 1))
        .collect()
}

#[tokio::test]
async fn ranked_search_breaks_ties_by_id() {
    for nodes in both_orders(equal_matches("handle")) {
        let (_dir, db) = database(&nodes, &[], &[]).await;

        for hits in [
            db.search_nodes_bounded("handle", 2).await.expect("bounded"),
            db.search_nodes("handle", 2).await.expect("search"),
        ] {
            let found: Vec<&str> = hits.iter().map(|hit| hit.node.id.as_str()).collect();
            assert_eq!(found, ["f1", "f2"]);
        }
    }
}

#[tokio::test]
async fn substring_search_returns_the_same_matches() {
    // The word starts inside the name, so only the substring search finds it.
    for nodes in both_orders(equal_matches("prefixhandle")) {
        let (_dir, db) = database(&nodes, &[], &[]).await;

        let hits = db.search_nodes("handle", 2).await.expect("search");

        let found: Vec<&str> = hits.iter().map(|hit| hit.node.id.as_str()).collect();
        assert_eq!(found, ["f1", "f2"]);
    }
}

#[tokio::test]
async fn exact_name_lookup_returns_the_same_matches() {
    for nodes in both_orders(equal_matches("handle")) {
        let (_dir, db) = database(&nodes, &[], &[]).await;

        let found = db
            .search_nodes_by_exact_name(&["handle".to_string()], 2)
            .await
            .expect("query");

        assert_eq!(ids(&found), ["f1", "f2"]);
    }
}

#[tokio::test]
async fn function_body_lookup_returns_the_same_matches() {
    let nodes = [
        node("a1", "a1", "src/a.rs", 1),
        node("a2", "a2", "src/a.rs", 2),
        node("b1", "b1", "src/b.rs", 1),
        node("c1", "c1", "src/c.rs", 1),
    ];
    let body = |id: &str, file: &str| ExecutableBodyDocument {
        node_id: id.to_string(),
        file_path: file.to_string(),
        body: "retry the request after a timeout".to_string(),
    };
    let full_index = vec![
        body("a1", "src/a.rs"),
        body("a2", "src/a.rs"),
        body("b1", "src/b.rs"),
        body("c1", "src/c.rs"),
    ];
    // A sync of `a.rs` writes its bodies again, after the others.
    let mut synced = full_index.clone();
    synced.rotate_left(2);
    let terms = ["retry".to_string(), "timeout".to_string()];

    for bodies in [full_index, synced] {
        let (_dir, db) = database(&nodes, &[], &bodies).await;

        let found = db.search_executable_bodies(&terms, 2).await.expect("query");

        let mut found: Vec<&str> = found.iter().map(|(node, _)| node.id.as_str()).collect();
        found.sort_unstable();
        assert_eq!(found, ["a1", "a2"]);
    }
}

#[tokio::test]
async fn children_on_one_line_have_one_order() {
    let mut parent = node("parent", "Point", "src/lib.rs", 1);
    parent.kind = NodeKind::Struct;
    let mut children = equal_matches("field");
    for child in &mut children {
        child.parent_id = Some("parent".to_string());
    }
    for children in both_orders(children) {
        let mut nodes = vec![parent.clone()];
        nodes.extend(children);
        let (_dir, db) = database(&nodes, &[], &[]).await;
        let parents = ["parent".to_string()];

        let one = db.get_children_of("parent").await.expect("query");
        let many = db.get_children_of_many(&parents).await.expect("bulk query");

        assert_eq!(ids(&one), ["f1", "f2", "f3", "f4"]);
        assert_eq!(ids(&many), ["f1", "f2", "f3", "f4"]);
    }
}

/// Writes six files that each define `handle_event`, and the function that all
/// of them call.
fn write_project(root: &Path) {
    let src = root.join("src");
    fs::create_dir_all(&src).expect("create source dir");
    let modules = ["a", "b", "c", "d", "e", "f"];
    let mut lib: String = modules
        .iter()
        .map(|name| format!("mod {name};\n"))
        .collect();
    lib.push_str("pub mod shared;\n");
    fs::write(src.join("lib.rs"), lib).expect("write lib.rs");
    fs::write(src.join("shared.rs"), "pub fn record_event() {}\n").expect("write shared.rs");
    for name in modules {
        let text = "use crate::shared::record_event;\n\n\
                    pub fn handle_event() {\n    record_event();\n}\n";
        fs::write(src.join(format!("{name}.rs")), text).expect("write module");
    }
}

/// The symbols an agent gets for `handle_event`: search hits, then the entry
/// points and related symbols of the context.
async fn answer(ts: &TokenSave) -> [Vec<String>; 3] {
    let place = |node: &Node| format!("{}:{}", node.file_path, node.name);
    let hits = ts.search("handle_event", 3).await.expect("search");
    let options = BuildContextOptions {
        max_nodes: 5,
        ..BuildContextOptions::default()
    };
    let context = ts
        .build_context("record_event", &options)
        .await
        .expect("build context");
    [
        hits.iter().map(|hit| place(&hit.node)).collect(),
        context.entry_points.iter().map(place).collect(),
        context.subgraph.nodes.iter().map(place).collect(),
    ]
}

#[tokio::test]
async fn a_synced_index_answers_like_a_fresh_one() {
    let synced_dir = TempDir::new().expect("create temp dir");
    write_project(synced_dir.path());
    let synced = TokenSave::init(synced_dir.path()).await.expect("init");
    synced.index_all().await.expect("index");
    // Edit one file and undo the edit, so that only its row order changes.
    let edited = synced_dir.path().join("src/a.rs");
    let original = fs::read_to_string(&edited).expect("read a.rs");
    fs::write(&edited, format!("\n{original}")).expect("edit a.rs");
    synced.sync().await.expect("sync the edit");
    fs::write(&edited, original).expect("undo the edit");
    synced.sync().await.expect("sync the undo");
    let fresh_dir = TempDir::new().expect("create temp dir");
    write_project(fresh_dir.path());
    let fresh = TokenSave::init(fresh_dir.path()).await.expect("init");
    fresh.index_all().await.expect("index");

    assert_eq!(answer(&synced).await, answer(&fresh).await);
}
