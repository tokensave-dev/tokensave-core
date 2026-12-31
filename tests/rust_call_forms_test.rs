//! Rust calls whose form rules out a target with the same name (#159).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, NodeKind};

fn write(root: &Path, name: &str, content: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().expect("fixture has a parent")).expect("create dir");
    fs::write(path, content).expect("write fixture file");
}

async fn indexed(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    for (name, content) in files {
        write(dir.path(), name, content);
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.index_all().await.expect("index");
    (dir, ts)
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

fn edges(expected: &[&str]) -> BTreeSet<String> {
    expected.iter().map(|edge| (*edge).to_string()).collect()
}

const SAME_NAMES: &str = "pub fn panic() {}\npub fn log_it() {}\n\
    pub struct Text;\nimpl Text { pub fn matches(&self) {} }\n";

#[tokio::test]
async fn rust_1_101_source_preserves_call_edges() {
    // Keep the 1.101 features in indexed source so this test can run on the MSRV.
    let (_dir, ts) = indexed(&[(
        "src/lib.rs",
        r#"
#[optimize(speed)]
pub extern "C" fn negate(value: i32) -> i32 {
    -value
}

pub fn apply(callback: impl Fn(i32) -> i32, value: i32) -> i32 {
    callback(value)
}

pub fn run() -> i32 {
    let value = Default::default();
    let signed = -value;
    let _: i32 = value;
    apply(negate, signed)
}
"#,
    )])
    .await;
    let nodes = ts.get_all_nodes().await.expect("indexed Rust functions");
    for name in ["src/lib.rs::negate", "src/lib.rs::apply", "src/lib.rs::run"] {
        assert!(
            nodes
                .iter()
                .any(|node| node.qualified_name == name && node.kind == NodeKind::Function),
            "missing function {name}"
        );
    }
    assert_eq!(
        calls(&ts).await,
        edges(&["src/lib.rs::run -> src/lib.rs::apply"])
    );
}

#[tokio::test]
async fn a_macro_call_does_not_reach_a_function_or_a_method() {
    let (_dir, ts) = indexed(&[
        ("src/names.rs", SAME_NAMES),
        (
            "src/lib.rs",
            "macro_rules! log_it { () => {} }\nlog_it!();\n\
             pub fn go(x: u8) -> bool { log_it!(); matches!(x, 1) || panic!(\"no\") }\n\
             pub fn full() { std::panic!(\"no\") }\n",
        ),
    ])
    .await;
    assert_eq!(calls(&ts).await, edges(&[]));
}

/// The index has no macro definitions, so it cannot tell that this macro calls
/// the function. A link would be a guess from the name.
#[tokio::test]
async fn a_wrapper_macro_does_not_stand_for_the_function_that_it_calls() {
    let (_dir, ts) = indexed(&[(
        "src/lib.rs",
        "macro_rules! log_it { ($text:expr) => { log_it($text) }; }\n\
         fn log_it(_text: &str) {}\n\
         pub fn through_the_macro() { log_it!(\"text\"); }\n\
         pub fn directly() { log_it(\"text\"); }\n",
    )])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&["src/lib.rs::directly -> src/lib.rs::log_it"])
    );
}

#[tokio::test]
async fn calls_in_the_arguments_of_a_macro_keep_their_links() {
    let (_dir, ts) = indexed(&[
        ("src/names.rs", SAME_NAMES),
        (
            "src/lib.rs",
            "fn one() -> u8 { 1 }\nfn two() -> u8 { 2 }\nfn three() -> u8 { 3 }\n\
             fn all(_x: u8) -> bool { true }\n\
             pub fn go() {\n    assert_eq!(one(), 1);\n    \
             assert!(matches!(two(), 2), \"{}\", vec![three()].len());\n    \
             assert!(all(1));\n    panic();\n}\n",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "src/lib.rs::go -> src/lib.rs::one",
            "src/lib.rs::go -> src/lib.rs::two",
            "src/lib.rs::go -> src/lib.rs::three",
            "src/lib.rs::go -> src/lib.rs::all",
            "src/lib.rs::go -> src/names.rs::panic",
        ])
    );
}

#[tokio::test]
async fn optimize_attribute_keeps_the_function_and_its_call() {
    let source = "fn size() {}\n\
                  fn helper() {}\n\
                  #[optimize(size)]\n\
                  pub fn f() { helper(); }\n";
    let (_dir, ts) = indexed(&[("src/lib.rs", source)]).await;
    assert_eq!(
        calls(&ts).await,
        edges(&["src/lib.rs::f -> src/lib.rs::helper"])
    );
}

/// A `#[proc_macro]` function has the name of the macro that it implements.
#[tokio::test]
async fn a_macro_call_reaches_the_function_that_implements_the_macro() {
    let implementation = "use proc_macro::TokenStream;\n/// Makes a table.\n#[proc_macro]\n\
        pub fn table(input: TokenStream) -> TokenStream { input }\n\
        pub fn other(input: TokenStream) -> TokenStream { input }\n";
    let (dir, ts) = indexed(&[
        ("macros/lib.rs", implementation),
        (
            "src/lib.rs",
            "pub fn go() { table!(1); macros::table!(2); other!(3); }\n",
        ),
    ])
    .await;
    let link = edges(&["src/lib.rs::go -> macros/lib.rs::table"]);
    assert_eq!(calls(&ts).await, link);

    // A sync follows the attribute, although the caller does not change.
    write(
        dir.path(),
        "macros/lib.rs",
        &implementation.replace("#[proc_macro]", "#[inline]"),
    );
    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, edges(&[]));
    write(dir.path(), "macros/lib.rs", implementation);
    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, link);
}

#[tokio::test]
async fn a_configuration_condition_calls_nothing() {
    // On statements, in macros that take conditions, and in their arms.
    let (_dir, ts) = indexed(&[
        (
            "src/flags.rs",
            "pub fn all() {}\npub fn any() {}\npub fn not() {}\npub fn cfg() {}\n\
             pub fn derive() {}\npub fn helper() {}\n",
        ),
        (
            "src/lib.rs",
            "pub fn go() {\n    \
             #[cfg(not(windows))]\n    return;\n    \
             #[cfg(any(unix, all(windows, test)))]\n    { #![cfg(not(test))] }\n    \
             cfg_select! { not(debug_assertions) => { helper() } _ => {} }\n    \
             if cfg!(any(unix, not(windows))) {}\n    \
             assert!(cfg!(all(unix, windows)));\n    \
             select! { name: x, arch: all(target_arch = \"arm\", unix), other: 1 }\n    \
             select! { arch: not(any(feature = \"a\", feature = \"b\")) }\n    \
             wrap! { #[cfg(any(unix, windows))] #![cfg(not(unix))] #[derive(Debug)] struct A; }\n\
             }\n",
        ),
    ])
    .await;
    // Code in an arm still counts.
    assert_eq!(
        calls(&ts).await,
        edges(&["src/lib.rs::go -> src/flags.rs::helper"])
    );
}

/// The stored names must not show how the extractor marks the form of a call.
#[tokio::test]
async fn references_are_listed_as_written() {
    let (_dir, ts) = indexed(&[("src/lib.rs", "pub fn go() { std::println!(\"x\"); }\n")]).await;
    let refs = ts.db().get_unresolved_refs().await.expect("references");
    let names: Vec<&str> = refs.iter().map(|r| r.reference_name.as_str()).collect();
    assert_eq!(names, ["std::println"]);
    let (count, found) = ts
        .db()
        .get_call_references_by_name("println", 10)
        .await
        .expect("references by name");
    assert_eq!(count, 1);
    assert_eq!(found[0].reference.reference_name, "std::println");
}

/// The first revisions stored a macro call like the call of a function.
#[tokio::test]
async fn an_index_from_an_earlier_version_loses_its_wrong_links() {
    let (_dir, ts) = indexed(&[
        ("src/names.rs", SAME_NAMES),
        ("src/lib.rs", "pub fn go() { panic!(\"no\") }\n"),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let node = |name: &str| nodes.iter().find(|n| n.name == name).expect("node").clone();
    let (caller, target) = (node("go"), node("panic"));
    let reference = tokensave_core::types::UnresolvedRef {
        from_node_id: caller.id,
        reference_name: "panic".to_string(),
        reference_kind: EdgeKind::Calls,
        line: 0,
        column: 14,
        file_path: caller.file_path,
    };
    let db = ts.db();
    db.clear_unresolved_refs().await.expect("clear");
    db.insert_unresolved_refs(std::slice::from_ref(&reference))
        .await
        .expect("insert the old reference");
    db.insert_edges(&[tokensave_core::types::Edge {
        source: reference.from_node_id,
        target: target.id,
        kind: EdgeKind::Calls,
        line: Some(0),
        resolved_by: tokensave_core::types::ResolvedBy::from_name("exact-match"),
    }])
    .await
    .expect("insert the wrong edge");
    db.set_metadata("rust_extraction_revision", "2")
        .await
        .expect("set the earlier revision");
    assert_eq!(calls(&ts).await.len(), 1);

    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, edges(&[]));
}

const RECEIVERS: &str = "pub fn measure() {}\npub fn shrink() {}\n\
    pub struct Flags;\nimpl Flags {\n    pub fn every() -> Self { Flags }\n    \
    pub fn grow(&self) {}\n}\n";

#[tokio::test]
async fn a_call_on_a_receiver_reaches_only_methods() {
    let caller =
        "use other::Other;\npub fn go(x: Other) {\n    x.measure();\n    x.every();\n    x.items.shrink();\n    \
        assert!(x.list().every(1), \"{}\", x.measure());\n}\n\
        pub fn unknown(x: Unknown) { x.measure(); }\n\
        pub fn method(x: Other) { x.grow(); }\n\
        pub fn in_macro(x: Other) { assert!(x.grow()); }\n\
        pub fn plain() { measure(); Flags::every(); assert!(shrink()); }\n";
    let expected = edges(&[
        "src/lib.rs::method -> src/names.rs::Flags::grow",
        "src/lib.rs::in_macro -> src/names.rs::Flags::grow",
        "src/lib.rs::plain -> src/names.rs::measure",
        "src/lib.rs::plain -> src/names.rs::shrink",
        "src/lib.rs::plain -> src/names.rs::Flags::every",
    ]);
    let (dir, ts) = indexed(&[("src/names.rs", RECEIVERS), ("src/lib.rs", caller)]).await;
    assert_eq!(calls(&ts).await, expected);

    // A sync reads the declarations from the database, and not all of each.
    write(dir.path(), "src/lib.rs", &format!("// moved\n{caller}"));
    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, expected);
}

/// The grammar has no `[const]` bounds, so it cannot read this `impl` and the
/// index has its methods as functions.
#[tokio::test]
async fn a_method_in_an_unreadable_impl_can_still_be_called() {
    let names = "pub struct Maybe<T>(T);\nimpl<T> Maybe<T> {\n    \
        pub const fn is_set(&self) -> bool { true }\n    \
        pub const fn is_set_and(self, f: impl [const] FnOnce(T) -> bool + [const] Destruct) -> bool {\n        \
        match self { Maybe(x) => f(x) }\n    }\n    \
        pub const fn as_set(&self) -> bool where T: [const] Clone { true }\n}\n";
    let caller = "pub fn go() { make().is_set(); }\n";
    let (dir, ts) = indexed(&[("src/names.rs", names), ("src/lib.rs", caller)]).await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let is_set = nodes.iter().find(|node| node.name == "is_set");
    let kind = is_set.map(|node| node.kind.clone());
    assert_eq!(kind, Some(NodeKind::Function), "the fixture is readable");
    assert_eq!(calls(&ts).await.len(), 1);

    write(dir.path(), "src/lib.rs", &format!("// moved\n{caller}"));
    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await.len(), 1);
}

/// Ruling out a function must not make a method look like the only choice.
#[tokio::test]
async fn a_call_on_a_receiver_stays_ambiguous_next_to_a_function() {
    let (_dir, ts) = indexed(&[
        ("a/one.rs", "pub fn load() {}\n"),
        (
            "b/two.rs",
            "pub struct Scope;\nimpl Scope { pub fn load(&self) {} }\n",
        ),
        ("c/lib.rs", "pub fn go() { counter().load(1); }\n"),
    ])
    .await;
    assert_eq!(calls(&ts).await, edges(&[]));
}

/// A test in an inline module of the caller's file is not in scope, so it does
/// not compete with the method.
#[tokio::test]
async fn a_test_with_the_name_of_a_method_does_not_hide_the_method() {
    let handler = "pub fn go(x: Input) { x.validate(); }\n\
        pub fn in_macro(x: Input) { assert!(x.validate()); }\n\
        #[cfg(test)]\nmod tests {\n    #[test]\n    fn validate() {}\n}\n";
    let model = "pub struct Model;\nimpl Model { pub fn validate(&self) -> bool { true } }\n";
    let (_dir, ts) = indexed(&[("src/handler.rs", handler), ("src/model.rs", model)]).await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "src/handler.rs::go -> src/model.rs::Model::validate",
            "src/handler.rs::in_macro -> src/model.rs::Model::validate",
        ])
    );
}

/// The name of a field says nothing about the function that it holds.
#[tokio::test]
async fn a_call_of_a_function_in_a_field_reaches_no_function_with_that_name() {
    let caller = "pub struct Handler { on_event: fn(u8) }\nimpl Handler {\n    \
        pub fn field(&self) { (self.on_event)(1); }\n    \
        pub fn in_macro(&self) { assert!((self.on_event)(1)); }\n}\n";
    let (_dir, ts) = indexed(&[
        ("src/names.rs", "pub fn on_event(_x: u8) {}\n"),
        ("src/lib.rs", caller),
    ])
    .await;
    assert_eq!(calls(&ts).await, edges(&[]));
}

/// A known limit and no intended link: the extractor does not track variables,
/// so a call through one reaches the function with the same name. Leaving out
/// every name that a `let` introduces is no answer, because `shadowed` calls the
/// function.
#[tokio::test]
async fn a_call_through_a_variable_still_reaches_a_function_with_its_name() {
    let caller = "pub fn closure() { let digest = |_x: u8| 1; digest(1); }\n\
        pub fn shadowed() { let digest = digest(1); }\n\
        pub fn other_name() { let run = |_x: u8| 1; run(1); }\n";
    let (_dir, ts) = indexed(&[
        ("src/names.rs", "pub fn digest(_x: u8) -> u8 { 1 }\n"),
        ("src/lib.rs", caller),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "src/lib.rs::closure -> src/names.rs::digest",
            "src/lib.rs::shadowed -> src/names.rs::digest",
        ])
    );
}

/// Functions that take no receiver are no answer to a call on one, so they are
/// not offered as possible targets either.
#[tokio::test]
async fn an_ambiguous_call_on_a_receiver_lists_only_methods() {
    let (_dir, ts) = indexed(&[
        (
            "a/one.rs",
            "pub fn load() {}\npub struct Free;\nimpl Free { pub fn load() {} }\n",
        ),
        (
            "b/two.rs",
            "pub struct Scope;\nimpl Scope { pub fn load(&self) {} }\n",
        ),
        (
            "b/three.rs",
            "pub struct Other;\nimpl Other { pub fn load(&self) {} }\n",
        ),
        ("c/lib.rs", "pub fn go() { counter().load(1); }\n"),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let ambiguous = ts
        .db()
        .get_ambiguous_calls(None, 10)
        .await
        .expect("ambiguous calls");
    assert!(!ambiguous.is_empty(), "two methods fit");
    let candidates: BTreeSet<&str> = ambiguous
        .iter()
        .flat_map(|call| &call.candidate_node_ids)
        .filter_map(|id| nodes.iter().find(|node| node.id == *id))
        .map(|node| node.qualified_name.as_str())
        .collect();
    assert_eq!(
        candidates,
        BTreeSet::from(["b/two.rs::Scope::load", "b/three.rs::Other::load"])
    );
}

/// `Real::ln` and another `ln`, which made the calls below ambiguous.
const OWN_TRAIT: &str = "pub trait Real {\n    fn ln(self) -> Self;\n    fn len(&self);\n    \
    fn log(self, base: Self) { self.ln(); }\n    \
    fn lines(self) {\n        self\n            .ln();\n    }\n    \
    fn in_macro(self) { assert!(self.ln()); }\n    \
    fn common(&self) { self.len(); }\n    \
    fn value(&self, base: Other) { base.ln(); }\n    \
    fn field(&self) { self.base.ln(); }\n}\n";

#[tokio::test]
async fn a_call_on_self_in_a_trait_reaches_the_method_of_that_trait() {
    let expected = edges(&[
        "src/real.rs::Real::log -> src/real.rs::Real::ln",
        "src/real.rs::Real::lines -> src/real.rs::Real::ln",
        "src/real.rs::Real::in_macro -> src/real.rs::Real::ln",
        "src/real.rs::Real::common -> src/real.rs::Real::len",
    ]);
    let other = "pub struct Float;\nimpl Float { pub fn ln(self) {} pub fn len(&self) {} }\n";
    let (dir, ts) = indexed(&[("src/real.rs", OWN_TRAIT), ("src/float.rs", other)]).await;
    assert_eq!(calls(&ts).await, expected);

    // Another method with the name does not change the calls.
    write(
        dir.path(),
        "src/more.rs",
        "pub struct More;\nimpl More { pub fn ln(self) {} }\n",
    );
    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, expected);
}

#[tokio::test]
async fn a_call_on_self_outside_of_a_trait_is_resolved_by_name() {
    let source = "pub struct Own;\nimpl Own {\n    pub fn step(&self) {}\n    \
        pub fn go(&self) { self.step(); }\n}\n\
        pub struct Generic<T>(T);\nimpl<T> Generic<T> {\n    pub fn other(&self) {}\n    \
        pub fn go(&self) { self.other(); }\n}\n";
    let (_dir, ts) = indexed(&[("src/lib.rs", source)]).await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "src/lib.rs::Own::go -> src/lib.rs::Own::step",
            "src/lib.rs::Generic<T>::go -> src/lib.rs::Generic<T>::other",
        ])
    );
}

/// A call in the arguments of a macro has no `Type::name` beside it.
#[tokio::test]
async fn a_test_with_the_name_of_a_method_does_not_hide_a_call_on_self() {
    let send = "impl<T> Form<T> { pub fn send(&self) { assert!(self.validate()); } }\n\
        #[cfg(test)]\nmod tests {\n    #[test]\n    fn validate() {}\n}\n";
    let form = "pub struct Form<T>(T);\n\
        impl<T> Form<T> { pub fn validate(&self) -> bool { true } }\n";
    let (_dir, ts) = indexed(&[("src/send.rs", send), ("src/form.rs", form)]).await;
    assert_eq!(
        calls(&ts).await,
        edges(&["src/send.rs::Form<T>::send -> src/form.rs::Form<T>::validate"])
    );
}
