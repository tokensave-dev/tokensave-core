//! A search match lists the shared function that it calls (#172).

use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::SearchResult;

const LIMIT: usize = 10;

/// A private wrapper in a directory that matches `clone url`. It also calls a
/// private `url` helper, a shared function whose name has no query word, and a
/// test helper with more callers than the shared function.
const WRAPPER: &str = "\
use crate::mock_test::mock_remote_url;
use crate::repo::{format_remote_url, full_name};

pub fn run() {
    remote_url();
}

fn remote_url() {
    format_remote_url();
    full_name();
    check_url_scheme();
    mock_remote_url();
}

fn check_url_scheme() {}
";

const SHARED: &str = "\
/// Builds the address of a repository on its host for the given protocol.
pub fn format_remote_url() {}

pub fn full_name() {}
";

const CALLERS: &str = "\
use crate::mock_test::mock_remote_url;
use crate::repo::{format_remote_url, full_name};

pub fn create() {
    format_remote_url();
    full_name();
    mock_remote_url();
}

pub fn fork() {
    format_remote_url();
    full_name();
    mock_remote_url();
}

pub fn rename() {
    mock_remote_url();
}
";

/// Indexes a crate made of the given source files, by path below `src`.
async fn index_files(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    let src = dir.path().join("src");
    for (path, content) in files {
        let path = src.join(path);
        fs::create_dir_all(path.parent().expect("source path has a parent"))
            .expect("create source dir");
        fs::write(path, content).expect("write source file");
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.index_all().await.expect("index");
    (dir, ts)
}

/// Returns 40 functions that match `url` better than the shared function does,
/// so that its own text does not bring it into the results.
fn other_matches() -> String {
    (0..40)
        .map(|i| format!("pub fn url_{i:02}() {{}}\n"))
        .collect()
}

async fn index_fixture() -> (TempDir, TokenSave) {
    index_files(&[
        (
            "lib.rs",
            "mod callers;\nmod clone {\n    mod run;\n}\nmod mock_test;\nmod pages;\nmod repo;\n",
        ),
        ("clone/run.rs", WRAPPER),
        ("repo.rs", SHARED),
        ("callers.rs", CALLERS),
        ("mock_test.rs", "pub fn mock_remote_url() {}\n"),
        ("pages.rs", &other_matches()),
    ])
    .await
}

fn names(results: &[SearchResult]) -> Vec<&str> {
    results.iter().map(|hit| hit.node.name.as_str()).collect()
}

fn position(results: &[SearchResult], name: &str) -> Option<usize> {
    results.iter().position(|hit| hit.node.name == name)
}

async fn all_paths(ts: &TokenSave) -> Vec<String> {
    let files = ts.get_all_files().await.expect("list files");
    files.into_iter().map(|file| file.path).collect()
}

#[tokio::test]
async fn shared_function_follows_the_wrapper_that_matches_by_path() {
    let (_dir, ts) = index_fixture().await;

    let results = ts.search("clone url", LIMIT).await.expect("search");

    let names = names(&results);
    let wrapper = position(&results, "remote_url").expect("find the wrapper");
    assert_eq!(
        names.get(wrapper + 1),
        Some(&"format_remote_url"),
        "{names:?}"
    );
    assert_eq!(results[wrapper].score, results[wrapper + 1].score);
    assert_eq!(results.len(), LIMIT);
    assert!(!names.contains(&"full_name"), "no query word: {names:?}");
    assert!(
        !names.contains(&"mock_remote_url"),
        "test helper: {names:?}"
    );
}

#[tokio::test]
async fn limit_one_returns_only_the_first_match() {
    let (_dir, ts) = index_fixture().await;
    let ten = ts.search("clone url", LIMIT).await.expect("search 10");

    let one = ts.search("clone url", 1).await.expect("search 1");

    assert_eq!(names(&one), names(&ten[..1]));
}

#[tokio::test]
async fn a_function_with_one_caller_is_not_treated_as_shared() {
    // Nothing calls the wrapper, so the helper has more callers than it has.
    let (_dir, ts) = index_files(&[
        (
            "lib.rs",
            "mod clone {\n    mod run;\n}\nmod pages;\nmod scheme;\n",
        ),
        (
            "clone/run.rs",
            "use crate::scheme::check_url_scheme;\n\n\
             pub fn remote_url() {\n    check_url_scheme();\n}\n",
        ),
        ("scheme.rs", "pub fn check_url_scheme() {}\n"),
        ("pages.rs", &other_matches()),
    ])
    .await;

    let results = ts.search("clone url", LIMIT).await.expect("search");

    assert!(position(&results, "remote_url").is_some());
    assert_eq!(position(&results, "check_url_scheme"), None);
}

#[tokio::test]
async fn a_test_in_the_results_brings_in_the_function_that_it_tests() {
    let (_dir, ts) = index_files(&[
        (
            "lib.rs",
            "mod callers;\n#[cfg(test)]\nmod clone_test;\nmod mock_test;\nmod pages;\nmod repo;\n",
        ),
        (
            "clone_test.rs",
            "use crate::repo::format_remote_url;\n\n\
             #[test]\nfn builds_remote_url() {\n    format_remote_url();\n}\n",
        ),
        ("repo.rs", SHARED),
        ("callers.rs", CALLERS),
        ("mock_test.rs", "pub fn mock_remote_url() {}\n"),
        ("pages.rs", &other_matches()),
    ])
    .await;

    let results = ts.search("clone url", LIMIT).await.expect("search");

    let test = position(&results, "builds_remote_url").expect("find the test");
    let names = names(&results);
    assert_eq!(names.get(test + 1), Some(&"format_remote_url"), "{names:?}");
}

#[tokio::test]
async fn a_shared_function_that_is_already_listed_moves_up_and_appears_once() {
    const CALLING: &str = "\
use crate::repo::format_remote_url;

pub fn remote_url() {
    format_remote_url();
}
";
    const NOT_CALLING: &str = "pub fn remote_url() {}\n";

    let mut distances = Vec::new();
    for wrapper in [NOT_CALLING, CALLING] {
        let (_dir, ts) = index_files(&[
            (
                "lib.rs",
                "mod callers;\nmod clone {\n    mod page;\n    mod run;\n}\n\
                 mod mock_test;\nmod repo;\n",
            ),
            ("clone/run.rs", wrapper),
            (
                "clone/page.rs",
                "pub fn open_page_by_its_url() {}\npub fn close_page_by_its_url() {}\n",
            ),
            ("repo.rs", SHARED),
            ("callers.rs", CALLERS),
            ("mock_test.rs", "pub fn mock_remote_url() {}\n"),
        ])
        .await;

        let results = ts.search("clone url", LIMIT).await.expect("search");

        let names = names(&results);
        let wrapper = position(&results, "remote_url").expect("find the wrapper");
        let shared = position(&results, "format_remote_url").expect("find the shared function");
        assert!(shared > wrapper, "{names:?}");
        let listed = names.iter().filter(|name| **name == "format_remote_url");
        assert_eq!(listed.count(), 1, "{names:?}");
        distances.push(shared - wrapper);
    }

    assert!(
        distances[0] > 1,
        "listed lower by its own text: {distances:?}"
    );
    assert_eq!(distances[1], 1, "listed directly after its caller");
}

#[tokio::test]
async fn scoped_search_lists_shared_functions_only_from_the_given_paths() {
    let (_dir, ts) = index_fixture().await;
    let mut paths = all_paths(&ts).await;

    let all = ts
        .search_in_paths("clone url", LIMIT, &paths)
        .await
        .expect("search all paths");
    let wrapper = position(&all, "remote_url").expect("find the wrapper");
    assert_eq!(names(&all).get(wrapper + 1), Some(&"format_remote_url"));

    paths.retain(|path| path != "src/repo.rs");
    let without_shared = ts
        .search_in_paths("clone url", LIMIT, &paths)
        .await
        .expect("search without the shared file");
    assert!(position(&without_shared, "remote_url").is_some());
    assert_eq!(position(&without_shared, "format_remote_url"), None);
}

#[tokio::test]
async fn exact_names_keep_their_first_result() {
    let (_dir, ts) = index_fixture().await;
    let paths = all_paths(&ts).await;

    for name in ["remote_url", "format_remote_url", "url_07", "full_name"] {
        let results = ts.search(name, LIMIT).await.expect("search");
        assert_eq!(names(&results).first(), Some(&name));
        let scoped = ts
            .search_in_paths(name, LIMIT, &paths)
            .await
            .expect("search in paths");
        assert_eq!(names(&scoped).first(), Some(&name));
    }
}
