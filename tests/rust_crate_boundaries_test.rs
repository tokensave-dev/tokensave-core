//! Rust calls that a name match alone would link to a crate the caller cannot
//! use, or to a type it does not name (#136).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::EdgeKind;

fn write(root: &Path, name: &str, content: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().expect("fixture has a parent")).expect("create dir");
    fs::write(path, content).expect("write fixture file");
}

fn manifest(name: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
}

fn project(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().expect("create temp dir");
    for (name, content) in files {
        write(dir.path(), name, content);
    }
    dir
}

/// Every `calls` edge as `caller -> callee`, both written as `file::owners::name`.
async fn calls(ts: &TokenSave) -> BTreeSet<String> {
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let label = |id: &str| {
        let node = nodes.iter().find(|node| node.id == id).expect("edge node");
        node.qualified_name.clone()
    };
    ts.db()
        .get_edges_by_kind(EdgeKind::Calls)
        .await
        .expect("calls edges")
        .iter()
        .map(|edge| format!("{} -> {}", label(&edge.source), label(&edge.target)))
        .collect()
}

async fn indexed(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = project(files);
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.index_all().await.expect("index");
    (dir, ts)
}

fn edges(expected: &[&str]) -> BTreeSet<String> {
    expected.iter().map(|edge| (*edge).to_string()).collect()
}

const RECORDER: &str = "pub struct Recorder;\nimpl Recorder {\n    \
    pub fn with_capacity(_n: usize) -> Self { Recorder }\n    \
    pub fn replace_all(&self) {}\n}\n";

const USES_RECORDER_NAMES: &str = "pub fn list() -> Vec<u8> { Vec::with_capacity(4) }\n\
    pub fn text(p: Other) { p.replace_all() }\n";

#[tokio::test]
async fn a_crate_without_the_dependency_gets_no_link() {
    let (_dir, ts) = indexed(&[
        ("a/Cargo.toml", &manifest("a", "")),
        ("a/src/lib.rs", USES_RECORDER_NAMES),
        ("b/Cargo.toml", &manifest("b", "")),
        ("b/src/lib.rs", RECORDER),
    ])
    .await;
    assert_eq!(calls(&ts).await, edges(&[]));
}

#[tokio::test]
async fn a_type_named_by_the_call_excludes_other_types_in_the_same_crate() {
    let source = "pub struct Plain;\npub trait Make { fn make_it() -> u8 { 1 } }\n\
        impl Make for Plain {}\n\
        pub fn list() -> Vec<u8> { Vec::with_capacity(4) }\n\
        pub fn turbofish() -> Vec<u8> { Vec::<u8>::with_capacity(4) }\n\
        pub fn own() { Recorder::with_capacity(1); }\n\
        pub fn from_trait() { Plain::make_it(); }\n";
    let (_dir, ts) = indexed(&[
        ("Cargo.toml", &manifest("a", "")),
        ("src/lib.rs", source),
        ("src/recorder.rs", RECORDER),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "src/lib.rs::own -> src/recorder.rs::Recorder::with_capacity",
            "src/lib.rs::from_trait -> src/lib.rs::Make::make_it",
        ])
    );
}

#[tokio::test]
async fn aliases_of_a_type_keep_their_links() {
    let source = "use crate::recorder::Recorder as Rec;\n\
        type Tape = crate::recorder::Recorder;\n\
        pub fn renamed() { Rec::with_capacity(1); }\n\
        pub fn alias() { Tape::with_capacity(1); }\n";
    let (_dir, ts) = indexed(&[
        ("Cargo.toml", &manifest("a", "")),
        ("src/lib.rs", source),
        ("src/recorder.rs", RECORDER),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "src/lib.rs::renamed -> src/recorder.rs::Recorder::with_capacity",
            "src/lib.rs::alias -> src/recorder.rs::Recorder::with_capacity",
        ])
    );
}

/// `a` reaches `my-b` through each way to declare a dependency.
#[tokio::test]
async fn dependencies_keep_their_links() {
    let link = edges(&["a/src/lib.rs::text -> b/src/lib.rs::Recorder::replace_all"]);
    let direct = [
        "[dependencies]\nmy-b = { path = \"../b\" }\n",
        "[dependencies]\nmy_b = \"1\"\n",
        "[dependencies]\nrenamed = { package = \"my-b\", version = \"1\" }\n",
        "[dependencies]\nshared.workspace = true\n",
        "[dependencies.my-b]\npath = \"../b\"\n",
        "[dev-dependencies]\nmy-b = \"1\"\n",
        "[build-dependencies]\nmy-b = \"1\"\n",
        "[dev_dependencies]\nmy-b = \"1\"\n",
        "[target.'cfg(unix)'.dependencies]\nmy-b = \"1\"\n",
    ];
    for dependency in direct {
        let (_dir, ts) = indexed(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"a\", \"b\"]\n\
                 [workspace.dependencies]\nshared = { package = \"my-b\", path = \"b\" }\n",
            ),
            ("a/Cargo.toml", &manifest("a", dependency)),
            ("a/src/lib.rs", USES_RECORDER_NAMES),
            ("b/Cargo.toml", &manifest("my-b", "")),
            ("b/src/lib.rs", RECORDER),
        ])
        .await;
        assert_eq!(calls(&ts).await, link, "{dependency}");
    }
}

#[tokio::test]
async fn indirect_dependencies_count_unless_they_are_private() {
    for (section, expected) in [("dependencies", 1), ("dev-dependencies", 0)] {
        let (_dir, ts) = indexed(&[
            (
                "a/Cargo.toml",
                &manifest("a", "[dependencies]\nc = \"1\"\n"),
            ),
            ("a/src/lib.rs", USES_RECORDER_NAMES),
            (
                "c/Cargo.toml",
                &manifest("c", &format!("[{section}]\nb = \"1\"\n")),
            ),
            ("c/src/lib.rs", "pub fn nothing() {}\n"),
            ("b/Cargo.toml", &manifest("b", "")),
            ("b/src/lib.rs", RECORDER),
        ])
        .await;
        assert_eq!(calls(&ts).await.len(), expected, "{section}");
    }
}

#[tokio::test]
async fn test_files_of_a_dependency_are_not_reachable() {
    let (_dir, ts) = indexed(&[
        (
            "a/Cargo.toml",
            &manifest("a", "[dependencies]\nb = \"1\"\n"),
        ),
        ("a/src/lib.rs", USES_RECORDER_NAMES),
        ("b/Cargo.toml", &manifest("b", "")),
        ("b/src/lib.rs", "pub fn nothing() {}\n"),
        ("b/tests/support.rs", RECORDER),
        (
            "b/tests/use_it.rs",
            "fn check(p: Other) { p.replace_all() }\n",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&["b/tests/use_it.rs::check -> b/tests/support.rs::Recorder::replace_all"])
    );
}

#[tokio::test]
async fn files_without_a_readable_package_are_not_restricted() {
    for broken in ["[package", "[workspace]\n"] {
        let (_dir, ts) = indexed(&[
            ("a/Cargo.toml", broken),
            ("a/src/lib.rs", USES_RECORDER_NAMES),
            ("b/Cargo.toml", &manifest("b", "")),
            ("b/src/lib.rs", RECORDER),
            ("c/Cargo.toml", &manifest("c", "")),
            ("c/src/lib.rs", "pub fn nothing() {}\n"),
        ])
        .await;
        assert_eq!(
            calls(&ts).await,
            edges(&["a/src/lib.rs::text -> b/src/lib.rs::Recorder::replace_all"]),
            "{broken}"
        );
    }
}

#[tokio::test]
async fn a_changed_dependency_updates_the_links_of_unchanged_files() {
    let link = edges(&["a/src/lib.rs::text -> b/src/lib.rs::Recorder::replace_all"]);
    let with_dependency = manifest("a", "[dependencies]\nb = \"1\"\n");
    let (dir, ts) = indexed(&[
        ("a/Cargo.toml", &manifest("a", "")),
        ("a/src/lib.rs", USES_RECORDER_NAMES),
        ("b/Cargo.toml", &manifest("b", "")),
        ("b/src/lib.rs", RECORDER),
        ("b/src/other.rs", "pub fn nothing() {}\n"),
    ])
    .await;
    assert_eq!(calls(&ts).await, edges(&[]));

    write(dir.path(), "a/Cargo.toml", &with_dependency);
    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, link);

    // A targeted sync of an unrelated file notices the manifest as well.
    write(dir.path(), "a/Cargo.toml", &manifest("a", ""));
    write(dir.path(), "b/src/other.rs", "pub fn something() {}\n");
    let changed = ["b/src/other.rs".to_string()];
    ts.sync_if_stale(&changed).await.expect("targeted sync");
    assert_eq!(calls(&ts).await, edges(&[]));
}

#[tokio::test]
async fn an_index_from_an_earlier_version_loses_its_wrong_links() {
    let (_dir, ts) = indexed(&[
        ("Cargo.toml", &manifest("a", "")),
        ("src/lib.rs", USES_RECORDER_NAMES),
        ("src/recorder.rs", RECORDER),
    ])
    .await;
    let expected = calls(&ts).await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let id = |name: &str| {
        let node = nodes.iter().find(|node| node.name == name).expect("node");
        node.id.clone()
    };
    ts.db()
        .insert_edges(&[tokensave_core::types::Edge {
            source: id("list"),
            target: id("with_capacity"),
            kind: EdgeKind::Calls,
            line: Some(0),
            resolved_by: tokensave_core::types::ResolvedBy::from_name("path-tail-match"),
        }])
        .await
        .expect("insert the wrong edge");
    ts.db()
        .set_metadata("rust_crates", "")
        .await
        .expect("clear");
    assert_ne!(calls(&ts).await, expected);

    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, expected);
}

/// Adding or removing an alias in one file changes calls in another.
#[tokio::test]
async fn an_alias_in_another_file_updates_calls_through_it() {
    let link = edges(&["src/user.rs::go -> src/recorder.rs::Recorder::with_capacity"]);
    for alias in [
        "pub use crate::recorder::Recorder as Tape;\n",
        "pub type Tape = crate::recorder::Recorder;\n",
    ] {
        let (dir, ts) = indexed(&[
            ("Cargo.toml", &manifest("a", "")),
            ("src/lib.rs", "mod names;\nmod recorder;\nmod user;\n"),
            ("src/names.rs", "// empty\n"),
            ("src/recorder.rs", RECORDER),
            (
                "src/user.rs",
                "use crate::names::Tape;\nfn go() { Tape::with_capacity(1); }\n",
            ),
        ])
        .await;
        assert_eq!(calls(&ts).await, edges(&[]), "{alias}");
        write(dir.path(), "src/names.rs", alias);
        ts.sync().await.expect("sync");
        assert_eq!(calls(&ts).await, link, "{alias}");
        write(dir.path(), "src/names.rs", "// empty again\n");
        ts.sync().await.expect("sync");
        assert_eq!(calls(&ts).await, edges(&[]), "{alias}");
    }
}

/// The Python function is the only candidate left once the crate boundary
/// excludes the method, and used to win for that reason.
#[tokio::test]
async fn a_call_never_reaches_a_scripting_language() {
    let (_dir, ts) = indexed(&[
        ("a/Cargo.toml", &manifest("a", "")),
        ("a/src/lib.rs", USES_RECORDER_NAMES),
        ("b/Cargo.toml", &manifest("b", "")),
        ("b/src/lib.rs", RECORDER),
        ("tools/run.py", "def replace_all():\n    pass\n"),
    ])
    .await;
    assert_eq!(calls(&ts).await, edges(&[]));
}

#[tokio::test]
async fn a_library_does_not_reach_its_own_test_files() {
    let (_dir, ts) = indexed(&[
        ("Cargo.toml", &manifest("a", "")),
        ("src/lib.rs", USES_RECORDER_NAMES),
        ("tests/support/mod.rs", RECORDER),
        (
            "tests/use_it.rs",
            "mod support;\nfn check(p: Other) { p.replace_all() }\n",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&["tests/use_it.rs::check -> tests/support/mod.rs::Recorder::replace_all"])
    );
}

/// The index has no items from function bodies and none that a macro creates.
#[tokio::test]
async fn aliases_that_are_not_indexed_keep_their_links() {
    let source =
        "pub fn renamed() { use crate::recorder::Recorder as Lo; Lo::with_capacity(1); }\n\
        pub fn alias() { type Lt = crate::recorder::Recorder; Lt::with_capacity(1); }\n\
        macro_rules! name { ($a:ident, $b:ty) => { pub type $a = $b; } }\n\
        name!(Made, crate::recorder::Recorder);\n\
        pub fn from_macro() { Made::with_capacity(1); }\n";
    let (_dir, ts) = indexed(&[
        ("Cargo.toml", &manifest("a", "")),
        ("src/lib.rs", source),
        ("src/recorder.rs", RECORDER),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "src/lib.rs::renamed -> src/recorder.rs::Recorder::with_capacity",
            "src/lib.rs::alias -> src/recorder.rs::Recorder::with_capacity",
            "src/lib.rs::from_macro -> src/recorder.rs::Recorder::with_capacity",
        ])
    );
}

#[tokio::test]
async fn a_method_implemented_for_every_type_keeps_its_link() {
    let source = "pub struct Loc;\n\
        impl<T: Clone> outside::FromAny for T { fn from_any(_n: u8) {} }\n\
        pub fn go() { Loc::from_any(1); }\n";
    let (_dir, ts) = indexed(&[("Cargo.toml", &manifest("a", "")), ("src/lib.rs", source)]).await;
    assert_eq!(
        calls(&ts).await,
        edges(&["src/lib.rs::go -> src/lib.rs::T::from_any"])
    );
}

/// The workspace manifest is above the project, or in a sibling folder.
#[tokio::test]
async fn a_shared_dependency_without_its_manifest_restricts_nothing() {
    let shared = "[dependencies]\nshared.workspace = true\n";
    for a in [
        manifest("a", shared),
        manifest("a", &format!("workspace = \"../root\"\n{shared}")),
    ] {
        let (_dir, ts) = indexed(&[
            ("a/Cargo.toml", &a),
            ("a/src/lib.rs", USES_RECORDER_NAMES),
            ("b/Cargo.toml", &manifest("my-b", "")),
            ("b/src/lib.rs", RECORDER),
        ])
        .await;
        assert_eq!(
            calls(&ts).await,
            edges(&["a/src/lib.rs::text -> b/src/lib.rs::Recorder::replace_all"]),
            "{a}"
        );
    }
}

#[tokio::test]
async fn a_library_outside_of_src_can_use_every_folder() {
    let (_dir, ts) = indexed(&[
        ("Cargo.toml", &manifest("a", "[lib]\npath = \"lib.rs\"\n")),
        ("lib.rs", &format!("mod examples;\n{USES_RECORDER_NAMES}")),
        ("examples/mod.rs", RECORDER),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&["lib.rs::text -> examples/mod.rs::Recorder::replace_all"])
    );
}

#[tokio::test]
async fn qualified_method_prefers_its_module_over_duplicate_suffixes() {
    let fixture = "struct Fixture; impl Fixture { fn new() -> Self { Fixture } }\n";
    let inline = format!("mod inner {{\n{fixture}fn run() {{ Fixture::new(); }}\n}}\n");
    let (_dir, graph) = indexed(&[
        ("Cargo.toml", &manifest("app", "")),
        ("src/lib.rs", "// integration targets\n"),
        ("tests/a.rs", fixture),
        (
            "tests/b.rs",
            &format!("{fixture}fn run() {{ Fixture::new(); }}\n"),
        ),
        (
            "tests/c.rs",
            &format!("{fixture}{inline}fn run() {{ Fixture::new(); }}\n"),
        ),
    ])
    .await;

    assert_eq!(
        calls(&graph).await,
        edges(&[
            "tests/b.rs::run -> tests/b.rs::Fixture::new",
            "tests/c.rs::inner::run -> tests/c.rs::inner::Fixture::new",
            "tests/c.rs::run -> tests/c.rs::Fixture::new",
        ])
    );
}
