//! Ranked symbol search applies file eligibility before the candidate limit.

use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::SearchResult;

fn paths(results: &[SearchResult]) -> Vec<&str> {
    results
        .iter()
        .map(|hit| hit.node.file_path.as_str())
        .collect()
}

#[tokio::test]
async fn scoped_search_finds_matches_beyond_the_unfiltered_window() {
    let dir = TempDir::new().expect("create temp dir");
    fs::create_dir(dir.path().join("src")).expect("create src dir");
    for i in 0..80 {
        fs::write(
            dir.path().join(format!("src/peer_{i:02}.rs")),
            "pub fn ranked_target() {}\n",
        )
        .expect("write function fixture");
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.index_all().await.expect("index");

    let top = ts.search("ranked_target", 50).await.expect("search 50");
    let all = ts.search("ranked_target", 100).await.expect("search 100");
    assert_eq!(top.len(), 50);
    assert_eq!(all.len(), 80);
    let top_paths = paths(&top);
    let target = paths(&all)
        .into_iter()
        .find(|path| !top_paths.contains(path))
        .expect("select an eligible file beyond the first 50 results");

    let matches = ts
        .search_in_paths("ranked_target", 1, &[target.to_string()])
        .await
        .expect("search eligible file");
    assert_eq!(paths(&matches), [target]);

    let tie_paths = ["src/peer_79.rs".to_string(), "src/peer_01.rs".to_string()];
    let first = ts
        .search_in_paths("ranked_target", 1, &tie_paths)
        .await
        .expect("search tied paths at limit 1");
    let both = ts
        .search_in_paths("ranked_target", 2, &tie_paths)
        .await
        .expect("search both tied paths");
    assert_eq!(first[0].score, both[1].score);
    assert_eq!(paths(&first), ["src/peer_01.rs"]);
    assert_eq!(paths(&both), ["src/peer_01.rs", "src/peer_79.rs"]);

    for (limit, eligible) in [
        (1, vec![]),
        (0, vec![target.to_string()]),
        (1, vec![target.trim_start_matches("src/").to_string()]),
        (1, vec![target.trim_end_matches(".rs").to_string()]),
    ] {
        let matches = ts
            .search_in_paths("ranked_target", limit, &eligible)
            .await
            .expect("search restricted paths");
        assert!(matches.is_empty(), "limit {limit}, eligible {eligible:?}");
    }

    for query in ["", " \t "] {
        let matches = ts
            .search_in_paths(query, 1, &[target.to_string()])
            .await
            .expect("search with a blank query");
        assert!(matches.is_empty(), "query {query:?}");
    }
}

#[tokio::test]
async fn every_symbol_search_channel_respects_the_path_list() {
    let dir = TempDir::new().expect("create temp dir");
    fs::write(
        dir.path().join("outside.rs"),
        "/// green spark, 10%\nfn chosen() {}\n",
    )
    .expect("write ineligible file");
    fs::write(
        dir.path().join("inside.rs"),
        "/// a green spark, 20% off the listed price\nfn chosen() {}\n\
         fn green() {}\n",
    )
    .expect("write eligible file");
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.index_all().await.expect("index");

    for query in ["green spark", "%", "missing_namespace::chosen"] {
        let matches = ts
            .search_in_paths(query, 1, &["inside.rs".to_string()])
            .await
            .expect("search one eligible file");
        assert_eq!(paths(&matches), ["inside.rs"], "query {query}");
        assert_eq!(matches[0].node.name, "chosen", "query {query}");
    }
}
