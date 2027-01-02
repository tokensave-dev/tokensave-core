//! Rust calls that a name match alone would link to a crate the caller cannot
//! use, or to a type it does not name (#136), and calls into the standard
//! library, which every crate can use (#159).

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

const PROCESS: &str = "pub struct Command;\n\
    impl Command { pub fn new(_program: &str) -> Command { Command } }\n";

const RUNS_CARGO: &str = "use std::process::Command;\n\
    pub fn run_cargo() { Command::new(\"cargo\"); }\n";

const RUN_CARGO_LINK: &str =
    "tool/src/lib.rs::run_cargo -> library/std/src/process.rs::Command::new";

#[tokio::test]
async fn a_crate_can_use_the_standard_library_without_declaring_it() {
    for tool in ["", "[dependencies]\nother = \"1\"\n"] {
        let (_dir, ts) = indexed(&[
            ("library/std/Cargo.toml", &manifest("std", "")),
            ("library/std/src/lib.rs", "pub mod process;\n"),
            ("library/std/src/process.rs", PROCESS),
            ("tool/Cargo.toml", &manifest("tool", tool)),
            ("tool/src/lib.rs", RUNS_CARGO),
        ])
        .await;
        assert_eq!(calls(&ts).await, edges(&[RUN_CARGO_LINK]), "{tool}");
    }
}

/// `core` counts only as a part of `std`, and the other dependencies of `std`
/// and its test files do not count at all.
#[tokio::test]
async fn only_the_standard_library_needs_no_declaration() {
    let std = manifest(
        "std",
        "[dependencies]\ncore = { path = \"../core\" }\nunwind = { path = \"../unwind\" }\n",
    );
    let nothing = "pub fn nothing() {}\n";
    let core_link = "tool/src/lib.rs::text -> library/core/src/lib.rs::Recorder::replace_all";
    for (std, recorder, expected) in [
        (Some(&std), "library/core/src/lib.rs", edges(&[core_link])),
        (Some(&std), "library/unwind/src/lib.rs", edges(&[])),
        (Some(&std), "library/std/tests/support.rs", edges(&[])),
        (Some(&std), "unrelated/src/lib.rs", edges(&[])),
        (None, "library/core/src/lib.rs", edges(&[])),
    ] {
        let core = manifest("core", "");
        let unwind = manifest("unwind", "");
        let unrelated = manifest("unrelated", "");
        let tool = manifest("tool", "");
        let mut files: Vec<(&str, &str)> = vec![
            ("library/core/Cargo.toml", &core),
            ("library/unwind/Cargo.toml", &unwind),
            ("unrelated/Cargo.toml", &unrelated),
            ("tool/Cargo.toml", &tool),
            ("tool/src/lib.rs", USES_RECORDER_NAMES),
            (recorder, RECORDER),
        ];
        if let Some(std) = std {
            files.push(("library/std/Cargo.toml", std));
            files.push(("library/std/src/lib.rs", nothing));
        }
        let (_dir, ts) = indexed(&files).await;
        assert_eq!(calls(&ts).await, expected, "{recorder}");
    }
}

/// The first revision of the crate rule had no links to the standard library.
#[tokio::test]
async fn an_index_from_the_first_crate_rule_gains_its_missing_links() {
    let (_dir, ts) = indexed(&[
        ("library/std/Cargo.toml", &manifest("std", "")),
        ("library/std/src/lib.rs", "pub mod process;\n"),
        ("library/std/src/process.rs", PROCESS),
        ("tool/Cargo.toml", &manifest("tool", "")),
        ("tool/src/lib.rs", RUNS_CARGO),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let caller = nodes
        .iter()
        .find(|node| node.name == "run_cargo")
        .expect("caller");
    ts.db()
        .delete_edges_by_source(&caller.id)
        .await
        .expect("delete the link");
    let stored = ts.db().get_metadata("rust_crates").await.expect("metadata");
    let stored = stored.expect("fingerprint");
    let (_, packages) = stored.split_once(':').expect("revision");
    ts.db()
        .set_metadata("rust_crates", &format!("1:{packages}"))
        .await
        .expect("restore the first revision");
    assert_eq!(calls(&ts).await, edges(&[]));

    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, edges(&[RUN_CARGO_LINK]));
}

/// A small standard library with the places that the paths below name.
fn library() -> Vec<(&'static str, String)> {
    let std = "[dependencies]\ncore = { path = \"../core\" }\nalloc = { path = \"../alloc\" }\n";
    let alloc = "[dependencies]\ncore = { path = \"../core\" }\n";
    let command = "impl Command { pub fn new() -> Command { Command } }\n";
    vec![
        ("library/std/Cargo.toml", manifest("std", std)),
        ("library/std/src/lib.rs", "pub mod process;\n".into()),
        (
            "library/std/src/process.rs",
            format!("pub struct Command;\n{command}pub struct Child;\nimpl Child {{ pub fn new() {{}} }}\n"),
        ),
        (
            "library/std/src/sys/process.rs",
            format!("pub struct Command;\n{command}"),
        ),
        (
            "library/std/src/sync/first.rs",
            "pub struct Lock;\nimpl Lock { pub fn new() {} }\n".into(),
        ),
        (
            "library/std/src/sync/second.rs",
            "pub struct Lock;\nimpl Lock { pub fn new() {} }\n".into(),
        ),
        ("library/alloc/Cargo.toml", manifest("alloc", alloc)),
        (
            "library/alloc/src/vec/mod.rs",
            "pub struct Vec<T>;\nimpl<T> Vec<T> { pub fn new() {} }\n".into(),
        ),
        ("library/core/Cargo.toml", manifest("core", "")),
        ("library/core/src/mem.rs", "pub fn take() {}\n".into()),
        ("library/core/src/cell.rs", "pub fn take() {}\n".into()),
        (
            "library/core/src/iter/sources/repeat.rs",
            "pub fn repeat() {}\nfn hidden() {}\n".into(),
        ),
        ("library/core/src/iter/tests.rs", "pub fn only_a_test() {}\n".into()),
        ("library/core/src/str.rs", "pub fn repeat() {}\n".into()),
    ]
}

/// The `calls` edges of a crate `tool` whose function `go` has the body `body`.
async fn calls_of_tool(library: Vec<(&'static str, String)>, body: &str) -> BTreeSet<String> {
    let mut files = library;
    files.push(("tool/Cargo.toml", manifest("tool", "")));
    files.push(("tool/src/lib.rs", format!("pub fn go() {{ {body} }}\n")));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, content)| (*name, content.as_str()))
        .collect();
    let (_dir, ts) = indexed(&files).await;
    calls(&ts).await
}

#[tokio::test]
async fn a_fully_written_path_reaches_the_item_that_it_names() {
    for (call, target) in [
        (
            "std::process::Command::new()",
            "std/src/process.rs::Command::new",
        ),
        (
            "std::process::Child::new()",
            "std/src/process.rs::Child::new",
        ),
        ("core::mem::take()", "core/src/mem.rs::take"),
        // `std` exports the items of `core` and `alloc`.
        ("std::mem::take()", "core/src/mem.rs::take"),
        (
            "std::vec::Vec::<u8>::new()",
            "alloc/src/vec/mod.rs::Vec<T>::new",
        ),
        (
            "alloc::vec::Vec::new()",
            "alloc/src/vec/mod.rs::Vec<T>::new",
        ),
        // Declared in a module below the one that exports it.
        (
            "std::iter::repeat()",
            "core/src/iter/sources/repeat.rs::repeat",
        ),
    ] {
        let expected = format!("tool/src/lib.rs::go -> library/{target}");
        let found = calls_of_tool(library(), &format!("{call};")).await;
        assert_eq!(found, edges(&[expected.as_str()]), "{call}");
    }
}

#[tokio::test]
async fn a_fully_written_path_reaches_nothing_else_with_the_same_name() {
    for call in [
        // Another module or type.
        "std::thread::Command::new()",
        "std::process::Stdio::new()",
        "std::process::take()",
        // `core` does not export `std` or `alloc`.
        "core::process::Command::new()",
        "core::vec::Vec::new()",
        // Two types fit.
        "std::sync::Lock::new()",
        // Not public, and in a test module.
        "std::iter::hidden()",
        "std::iter::only_a_test()",
    ] {
        let found = calls_of_tool(library(), &format!("{call};")).await;
        assert_eq!(found, edges(&[]), "{call}");
    }
}

/// `core` belongs to the standard library only next to `std`.
#[tokio::test]
async fn a_fully_written_path_stays_external_without_the_standard_library() {
    let mut own_core = library();
    own_core.retain(|(name, _)| !name.starts_with("library/std/"));
    for call in ["core::mem::take()", "std::process::Command::new()"] {
        let found = calls_of_tool(own_core.clone(), &format!("{call};")).await;
        assert_eq!(found, edges(&[]), "{call}");
    }
}

#[tokio::test]
async fn proc_macro_and_test_need_no_declaration_in_a_file_that_names_them() {
    let sysroot = "[dependencies]\nstd = { path = \"../std\" }\ntest = { path = \"../test\" }\n\
        proc_macro = { path = \"../proc_macro\" }\n";
    let bencher = "pub struct Bencher;\nimpl Bencher { pub fn measure(&self) {} }\n";
    let span = "pub struct Span;\nimpl Span { pub fn call_site() {} }\n";
    let bench = "pub fn bench(b: &mut Bencher) { b.measure(); }\n";
    let measured = "tool/src/lib.rs::bench -> library/test/src/lib.rs::Bencher::measure";
    let called = "tool/src/lib.rs::go -> library/proc_macro/src/lib.rs::Span::call_site";
    for (sysroot, source, expected) in [
        (
            Some(sysroot),
            format!("use test::Bencher;\n{bench}"),
            edges(&[measured]),
        ),
        (
            Some(sysroot),
            format!("use other::Bencher;\n{bench}"),
            edges(&[]),
        ),
        (
            Some(sysroot),
            "pub fn go() { proc_macro::Span::call_site(); }\n".into(),
            edges(&[called]),
        ),
        (
            Some(sysroot),
            format!("use test::*;\n{bench}"),
            edges(&[measured]),
        ),
        // `Span` is from another crate.
        (
            Some(sysroot),
            "use proc_macro as pm;\nuse proc_macro2::Span;\npub fn go() { Span::call_site(); }\n"
                .into(),
            edges(&[]),
        ),
        (None, format!("use test::Bencher;\n{bench}"), edges(&[])),
    ] {
        let sysroot = sysroot.map(|sections| manifest("sysroot", sections));
        let std = manifest("std", "");
        let test = manifest("test", "");
        let proc_macro = manifest("proc_macro", "");
        let tool = manifest("tool", "");
        let mut files: Vec<(&str, &str)> = vec![
            ("library/std/Cargo.toml", &std),
            ("library/std/src/lib.rs", "pub fn nothing() {}\n"),
            ("library/test/Cargo.toml", &test),
            ("library/test/src/lib.rs", bencher),
            ("library/proc_macro/Cargo.toml", &proc_macro),
            ("library/proc_macro/src/lib.rs", span),
            ("tool/Cargo.toml", &tool),
            ("tool/src/lib.rs", &source),
        ];
        if let Some(sysroot) = &sysroot {
            files.push(("library/sysroot/Cargo.toml", sysroot));
            files.push(("library/sysroot/src/lib.rs", "// empty\n"));
        }
        let (_dir, ts) = indexed(&files).await;
        assert_eq!(calls(&ts).await, expected, "{source}");
    }
}

#[tokio::test]
async fn receiver_evidence_and_scoped_imports_survive_sync() {
    let source = r"
        mod checkout;
        use std::time::Instant;
        fn open(dir: std::fs::DirEntry) { dir.path(); }
        fn local() { use std::time::Instant; Instant::now(); }
        mod child { use super::*; fn run() { Instant::now(); } }
        fn make() { use crate::checkout::{Recorder as S}; S::with_tape(1); }
        fn target(value: crate::checkout::Checkout) {
            { let value: std::fs::DirEntry = todo!(); value.path(); }
            value.path();
        }
        fn uncertain() { unknown().path(); }
    ";
    let (dir, ts) = indexed(&[
        ("src/lib.rs", source),
        (
            "src/checkout.rs",
            "pub struct Checkout; impl Checkout { pub fn path(&self) {} }
            pub struct Recorder; impl Recorder { pub fn with_tape(_: usize) {} }",
        ),
        (
            "src/unrelated.rs",
            "struct S; impl S { fn with_tape(_: usize) {} } fn now() {}",
        ),
    ])
    .await;
    let expected = edges(&[
        "src/lib.rs::make -> src/checkout.rs::Recorder::with_tape",
        "src/lib.rs::target -> src/checkout.rs::Checkout::path",
        "src/lib.rs::uncertain -> src/checkout.rs::Checkout::path",
    ]);
    assert_eq!(calls(&ts).await, expected);
    let links = ts
        .db()
        .get_edges_by_kind(EdgeKind::Calls)
        .await
        .expect("links");
    assert_eq!(links.len(), 3);
    assert!(links
        .iter()
        .any(|edge| edge.resolved_by == Some(tokensave_core::types::ResolvedBy::SimpleNameMatch)));
    write(dir.path(), "src/lib.rs", &format!("// moved\n{source}"));
    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, expected);
}

#[tokio::test]
async fn equal_local_methods_remain_ambiguous() {
    let (_dir, ts) = indexed(&[(
        "src/lib.rs",
        "struct Fixture;
        impl One for Fixture { fn make() {} }
        impl Two for Fixture { fn make() {} }
        fn run() { Fixture::make(); }",
    )])
    .await;
    assert!(calls(&ts).await.is_empty());
    let ties = ts.db().get_ambiguous_calls(None, 10).await.expect("ties");
    assert_eq!(ties.len(), 1);
    assert_eq!(ties[0].candidate_node_ids.len(), 2);
}

#[tokio::test]
async fn explicit_receivers_and_nested_paths_do_not_fall_back_to_another_owner() {
    let (_dir, ts) = indexed(&[
        (
            "src/lib.rs",
            r"
            mod inner { pub struct Foo; impl Foo { pub fn path(&self) {} pub fn make() {} } }
            pub use inner::Foo;
            mod child {
                use crate::Foo;
                fn run(v: Foo) { v.path(); Foo::make(); }
                fn closure(v: Foo) { let f = |v: std::fs::DirEntry| v.path(); }
                fn external(v: tempfile::TempDir) { v.path(); }
            }
        ",
        ),
        (
            "src/parent.rs",
            "mod child; fn nested() { child::Foo::make(); }",
        ),
        (
            "src/parent/child.rs",
            "pub struct Foo; impl Foo { pub fn make() {} }",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "src/lib.rs::child::run -> src/lib.rs::inner::Foo::path",
            "src/lib.rs::child::run -> src/lib.rs::inner::Foo::make",
            "src/parent.rs::nested -> src/parent/child.rs::Foo::make",
        ])
    );
}

#[tokio::test]
async fn crate_and_dependency_paths_select_different_owners() {
    let (_dir,ts) = indexed(&[
        ("a/Cargo.toml",&manifest("a","[dependencies]\nb = { path = \"../b\" }\n")),
        ("b/Cargo.toml",&manifest("b","")),
        ("a/src/lib.rs","struct Foo; impl Foo { fn make() {} } fn own(){crate::Foo::make();} fn dep(){use b::Foo; Foo::make();}"),
        ("b/src/lib.rs","pub struct Foo; impl Foo { pub fn make() {} }"),
    ]).await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "a/src/lib.rs::own -> a/src/lib.rs::Foo::make",
            "a/src/lib.rs::dep -> b/src/lib.rs::Foo::make",
        ])
    );
}

#[tokio::test]
async fn explicit_import_and_inherent_method_win_before_and_after_sync() {
    let source = "use std::time::Instant;
        mod local { pub struct Instant; impl Instant { pub fn now() {} } }
        mod check { use crate::local::Instant; use super::*; fn run() { Instant::now(); } }
        pub struct Foo;
        impl Foo { pub fn act(&self) {} } impl Other for Foo { fn act(&self) {} }
        trait Other { fn act(&self); }";
    let caller = "use app::Foo; fn run(v: Foo) {v.act();}";
    let (dir, ts) = indexed(&[
        ("Cargo.toml", &manifest("app", "")),
        ("src/lib.rs", source),
        ("tests/case.rs", caller),
    ])
    .await;
    for pass in 0..2 {
        if pass == 1 {
            write(dir.path(), "tests/case.rs", &format!("// moved\n{caller}"));
            ts.sync().await.expect("sync");
        }
        assert_eq!(
            calls(&ts).await,
            edges(&[
                "src/lib.rs::check::run -> src/lib.rs::local::Instant::now",
                "tests/case.rs::run -> src/lib.rs::Foo::act",
            ])
        );
        let nodes = ts.get_all_nodes().await.expect("nodes");
        let target = ts
            .db()
            .get_edges_by_kind(EdgeKind::Calls)
            .await
            .expect("calls")
            .into_iter()
            .find(|edge| {
                nodes
                    .iter()
                    .any(|n| n.id == edge.source && n.file_path == "tests/case.rs")
            })
            .expect("integration test call");
        let method = nodes
            .iter()
            .find(|n| n.id == target.target)
            .expect("method");
        let owner = nodes
            .iter()
            .find(|n| Some(&n.id) == method.parent_id.as_ref())
            .expect("owner");
        assert_eq!(owner.signature.as_deref(), Some("impl Foo"));
    }
}

#[tokio::test]
async fn nested_modules_on_one_line_keep_distinct_owners() {
    let item = "pub mod same { pub struct Foo; impl Foo { pub fn make() {} } }";
    let source = format!(
        "mod aa {{ {item} }} mod bb {{ {item} }} fn run() {{ crate::aa::same::Foo::make(); }}"
    );
    let (_dir, ts) = indexed(&[("src/lib.rs", &source)]).await;
    assert_eq!(
        calls(&ts).await,
        edges(&["src/lib.rs::run -> src/lib.rs::aa::same::Foo::make"])
    );
}
