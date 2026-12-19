//! Forced full sync recovery after a failed resolution publication.

use std::fs;
use std::path::Path;

use tokensave_core::cpu::CpuUsage;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::Edge;

const ORIGINAL: &str = "import { helper } from './a';\n\
    export function caller(x: any) { helper(); return x.area(); }\n";
const EDITED: &str = "import { helper } from './a';\n\
    export function replacementCaller(x: any) { helper(); return x.area(); }\n";

async fn index(root: &Path, caller: &str) -> TokenSave {
    fs::write(
        root.join("a.ts"),
        "export class A { area() { return 1; } }\nexport function helper() {}\n",
    )
    .expect("write first provider");
    fs::write(
        root.join("b.ts"),
        "export class B { area() { return 2; } }\n",
    )
    .expect("write second provider");
    fs::write(root.join("caller.ts"), caller).expect("write caller");
    let ts = TokenSave::init_with_cpu_usage(root, Some(CpuUsage::Low))
        .await
        .expect("initialize graph");
    ts.index_all().await.expect("index graph");
    ts
}

async fn edges(ts: &TokenSave) -> Vec<Edge> {
    let mut edges = ts.get_all_edges().await.expect("read edges");
    edges.sort_by(|a, b| {
        (
            &a.source,
            &a.target,
            a.kind.as_str(),
            a.line,
            a.provenance_key(),
        )
            .cmp(&(
                &b.source,
                &b.target,
                b.kind.as_str(),
                b.line,
                b.provenance_key(),
            ))
    });
    edges
}

async fn ambiguities(ts: &TokenSave) -> Vec<(String, String, u32, Vec<String>)> {
    let mut calls: Vec<_> = ts
        .db()
        .get_ambiguous_calls(Some("caller.ts"), 10)
        .await
        .expect("read caller ambiguities")
        .into_iter()
        .map(|call| {
            (
                call.from_node_id,
                call.reference_name,
                call.line,
                call.candidate_node_ids,
            )
        })
        .collect();
    calls.sort();
    calls
}

#[tokio::test]
async fn retry_publishes_resolution_without_another_source_edit() {
    // This test runs in its own process because the switch is process-wide.
    std::env::set_var("TOKENSAVE_FULL_RESOLVE", "1");
    let dir = tempfile::tempdir().expect("temporary project");
    let root = dir.path();
    let ts = index(root, ORIGINAL).await;
    assert!(!ambiguities(&ts).await.is_empty());

    fs::write(root.join("caller.ts"), EDITED).expect("edit caller");
    ts.db()
        .conn()
        .execute_batch(
            "CREATE TRIGGER reject_test_publication BEFORE INSERT ON ambiguous_calls
             BEGIN SELECT RAISE(ABORT, 'test resolution publication failure'); END;",
        )
        .await
        .expect("install publication failure");
    let error = ts.sync().await.expect_err("publication must fail");
    assert!(
        error
            .to_string()
            .contains("test resolution publication failure"),
        "{error}"
    );
    ts.db()
        .conn()
        .execute("DROP TRIGGER reject_test_publication", ())
        .await
        .expect("restore writes");

    std::env::remove_var("TOKENSAVE_FULL_RESOLVE");
    ts.sync().await.expect("retry on the same handle");

    let clean_dir = tempfile::tempdir().expect("temporary clean project");
    let clean = index(clean_dir.path(), EDITED).await;
    let expected_edges = edges(&clean).await;
    assert!(!expected_edges.is_empty());
    assert_eq!(edges(&ts).await, expected_edges);
    let expected_calls = ambiguities(&clean).await;
    assert!(!expected_calls.is_empty());
    assert_eq!(ambiguities(&ts).await, expected_calls);
}
