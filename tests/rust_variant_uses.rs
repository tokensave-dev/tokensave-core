//! Rust enum variant uses (tokensave-dev/tokensave-cli#1551).
use std::collections::BTreeSet;
use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, NodeKind};

const SHAPE: &str = "pub enum Shape { Unit, Tuple(u32), Named { side: u32 } }";
const USERS: &str = r"
pub fn make_unit() -> Shape { Shape::Unit }
pub fn make_tuple() -> Shape { Shape::Tuple(1) }
pub fn make_named() -> Shape { Shape::Named { side: 1 } }
pub fn read(shape: &Shape) -> u32 {
    match shape {
        Shape::Unit => 0,
        Shape::Tuple(value) => *value,
        Shape::Named { side } => *side,
    }
}
";

async fn uses(ts: &TokenSave) -> BTreeSet<String> {
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let lookup = |id: &str| nodes.iter().find(|n| n.id == id).expect("edge endpoint");
    let mut result = BTreeSet::new();
    for edge in ts.get_all_edges().await.expect("edges") {
        let target = lookup(&edge.target);
        let source = lookup(&edge.source);
        if target.kind == NodeKind::EnumVariant
            && matches!(source.kind, NodeKind::Function | NodeKind::Method)
        {
            assert_eq!(edge.kind, EdgeKind::Uses);
            let (_, variant) = target
                .qualified_name
                .split_once("::")
                .expect("qualified name");
            result.insert(format!("{} -> {variant}", source.name));
        }
    }
    result
}

#[tokio::test]
async fn variant_patterns_and_expressions_survive_incremental_changes() {
    let dir = TempDir::new().expect("project");
    let types = dir.path().join("types.rs");
    let file = dir.path().join("lib.rs");
    fs::write(&types, SHAPE).expect("enum");
    fs::write(&file, format!("mod types; use types::Shape;{USERS}")).expect("users");
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.index_all().await.expect("index");
    let expected = [
        "make_unit -> Shape::Unit",
        "make_tuple -> Shape::Tuple",
        "make_named -> Shape::Named",
        "read -> Shape::Unit",
        "read -> Shape::Tuple",
        "read -> Shape::Named",
    ]
    .map(String::from)
    .into();
    assert_eq!(uses(&ts).await, expected);
    fs::write(&types, format!("\n{SHAPE}")).expect("move enum");
    ts.sync().await.expect("sync declaration");
    assert_eq!(uses(&ts).await, expected);
    fs::write(
        &file,
        "mod types; use types::Shape; fn changed() -> Shape { Shape::Unit }",
    )
    .expect("replace uses");
    ts.sync().await.expect("sync uses");
    assert_eq!(
        uses(&ts).await,
        ["changed -> Shape::Unit".to_string()].into()
    );
}

#[tokio::test]
async fn paths_respect_the_owner_and_ignore_unrelated_syntax() {
    let dir = TempDir::new().expect("project");
    fs::write(
        dir.path().join("lib.rs"),
        r#"
enum A { Unit, Tuple(u8), Named { x: u8 } }
enum B { Unit, Tuple(u8), Named { x: u8 } }
impl A {
    fn new() -> Self { Self::Tuple(0) }
    fn inspect(&self) -> bool {
        if let Self::Named { x } = self { return *x == 0; }
        false
    }
}
fn consume(_: B) {}
fn nested() { let f = || consume(B::Unit); f(); }
fn destructure(v: B) { let B::Tuple(n) = v else { return }; }
fn unrelated() {
    // A::Named { x: 1 }
    let text = "B::Tuple(0)";
    Other::Tuple(1);
    let value = Other::Unit;
    let named = Other::Named { x: 0 };
    let _: A::Unit;
    A::Unit::method();
    A::Named!();
}
"#,
    )
    .expect("fixture");
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.index_all().await.expect("index");
    assert_eq!(
        uses(&ts).await,
        [
            "new -> A::Tuple",
            "inspect -> A::Named",
            "nested -> B::Unit",
            "destructure -> B::Tuple"
        ]
        .map(String::from)
        .into()
    );
}

#[tokio::test]
async fn local_types_shadow_other_modules_and_receiver_calls_are_not_constructors() {
    let dir = TempDir::new().expect("project");
    fs::write(
        dir.path().join("lib.rs"),
        r"
enum A { Unit, Tuple(u8) }
impl A { fn Tuple(&self) {} }
fn method(a: A) { a.Tuple() }
fn spaced() -> A { A ::
    Tuple(1) }
mod other {
    pub enum A { Alone }
    impl A { pub const Unit: Self = Self::Alone; }
    pub fn constant() -> A { A::Unit }
}
mod one { pub enum E { Unit } pub fn first() -> E { E::Unit } }
mod two { pub enum E { Unit } pub fn second() -> E { E::Unit } }
fn explicit() -> one::E { one::E::Unit }
",
    )
    .expect("fixture");
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.index_all().await.expect("index");
    assert_eq!(
        uses(&ts).await,
        [
            "spaced -> A::Tuple",
            "first -> one::E::Unit",
            "second -> two::E::Unit",
            "explicit -> one::E::Unit"
        ]
        .map(String::from)
        .into()
    );
}
