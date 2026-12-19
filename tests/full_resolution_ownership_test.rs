//! Forced full sync must preserve manually inserted graph edges.

use std::fs;

use tokensave_core::cpu::CpuUsage;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::ResolvedBy;

#[tokio::test]
async fn manual_edge_survives_when_resolution_changes_its_target() {
    // This test runs in its own process because the switch is process-wide.
    std::env::set_var("TOKENSAVE_FULL_RESOLVE", "1");
    let dir = tempfile::tempdir().expect("temporary project");
    let root = dir.path();
    fs::create_dir(root.join("a")).expect("create module directory");
    fs::write(root.join("a/index.ts"), "export const value = 1;\n")
        .expect("write directory module");
    fs::write(root.join("caller.ts"), "import { value } from './a';\n")
        .expect("write relative import");
    let ts = TokenSave::init_with_cpu_usage(root, Some(CpuUsage::Low))
        .await
        .expect("initialize graph");
    ts.index_all().await.expect("index graph");

    let mut manual = ts
        .get_all_edges()
        .await
        .expect("read initial graph")
        .into_iter()
        .find(|edge| edge.resolved_by == Some(ResolvedBy::RelativeImport))
        .expect("relative import to the directory module");
    // Install a manual edge with the same identity as the resolved import.
    ts.db()
        .conn()
        .execute(
            "DELETE FROM edges WHERE source = ?1 AND target = ?2 AND kind = ?3 AND line = ?4",
            (
                manual.source.as_str(),
                manual.target.as_str(),
                manual.kind.as_str(),
                manual.line.map(i64::from),
            ),
        )
        .await
        .expect("remove resolver's original row");
    manual.resolved_by = None;
    ts.db()
        .insert_edge(&manual)
        .await
        .expect("insert manual edge");

    ts.db()
        .conn()
        .execute_batch(
            "DROP INDEX idx_edges_also_direct;
             ALTER TABLE edges DROP COLUMN also_direct;
             PRAGMA user_version = 20;",
        )
        .await
        .expect("restore the v20 edge schema");
    drop(ts);
    let ts = TokenSave::open(root)
        .await
        .expect("open and migrate the graph");
    assert!(ts
        .get_all_edges()
        .await
        .expect("read migrated graph")
        .contains(&manual));

    fs::write(root.join("unrelated.ts"), "export const unrelated = 5;\n")
        .expect("add unrelated symbol");
    ts.sync().await.expect("resolve the overlapping edge");
    let same_site = |edge: &tokensave_core::types::Edge| {
        edge.source == manual.source && edge.kind == manual.kind && edge.line == manual.line
    };
    assert!(ts
        .get_all_edges()
        .await
        .expect("read first sync graph")
        .iter()
        .any(|edge| {
            same_site(edge)
                && edge.target == manual.target
                && edge.resolved_by == Some(ResolvedBy::RelativeImport)
        }));

    fs::write(root.join("a.ts"), "export const value = 2;\n")
        .expect("add a higher-priority module target");
    ts.sync().await.expect("resolve import to the new module");
    let edges = ts.get_all_edges().await.expect("read second sync graph");
    assert!(
        edges.iter().any(|edge| {
            same_site(edge)
                && edge.target != manual.target
                && edge.resolved_by == Some(ResolvedBy::RelativeImport)
        }),
        "the import should resolve to the new module: {edges:?}"
    );
    assert!(
        edges.contains(&manual),
        "the manually inserted edge should survive: {edges:?}"
    );
}
