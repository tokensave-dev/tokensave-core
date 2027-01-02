//! Variant callers start with a use, then follow ordinary incoming calls.

use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, NodeKind};

#[tokio::test]
async fn variant_callers_keep_the_shortest_depth_and_skip_imports() {
    let dir = TempDir::new().expect("create project");
    fs::write(
        dir.path().join("lib.rs"),
        "pub enum Mode { Fast }
         use Mode::Fast;
         pub fn make() -> Mode { Mode::Fast }
         pub fn wrap() -> Mode { make() }
         pub fn top() -> Mode { wrap() }
        ",
    )
    .expect("write fixture");
    let ts = TokenSave::init(dir.path()).await.expect("initialize");
    ts.index_all().await.expect("index");
    let variant = ts
        .get_nodes_by_name("Fast")
        .await
        .expect("variant lookup")
        .into_iter()
        .find(|node| node.kind == NodeKind::EnumVariant)
        .expect("Fast variant");

    let callers = ts
        .get_callers_with_depth(&variant.id, 2)
        .await
        .expect("callers");
    let dispatched = ts
        .get_callers_with_dispatch_depth(&variant.id, 2)
        .await
        .expect("dispatch");
    let expected = [("make", EdgeKind::Uses, 1), ("wrap", EdgeKind::Calls, 2)];
    assert_eq!(
        callers
            .iter()
            .map(|(node, edge, depth)| (node.name.as_str(), edge.kind, *depth))
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        dispatched
            .iter()
            .map(|(node, edge, depth, _)| (node.name.as_str(), edge.kind, *depth))
            .collect::<Vec<_>>(),
        expected
    );
}
