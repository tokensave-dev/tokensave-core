//! C# same-type overload selection and `partial` type linking
//! (tokensave-dev/tokensave-cli#1310).

use std::fs;

use tempfile::TempDir;
use tokensave_core::extraction::{CSharpExtractor, LanguageExtractor};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, Node, NodeKind};

const OVERLOADS_SRC: &str = r#"
namespace Repro.Overloads;

public class Base
{
    public void Overload(int x) { }
    public void Overload(string s) { Overload(s.Length); }

    public void Log(string message) { Log(message, 0); }
    public void Log(string message, int level, params object[] args) { }

    public void Write(int value) { }
    public void Write(long value) { }
    public void Write(bool flag) { this.Write(42); Write(42L); }

    public void Same(int a) { Same(a); }
    public void Same(double a) { }

    public void Unknown(Customer c) { }
    public void Unknown(Order o) { Unknown(Make()); }
}
"#;

async fn init_temp_repo(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    for (name, content) in files {
        write(&dir, name, content);
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    (dir, ts)
}

fn write(dir: &TempDir, name: &str, content: &str) {
    let full = dir.path().join(name);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent dir");
    }
    fs::write(&full, content).expect("write fixture file");
}

/// The method `name` declared on `line` (0-based) of `nodes`.
fn method_at<'n>(nodes: &'n [Node], name: &str, line: u32) -> &'n Node {
    nodes
        .iter()
        .find(|n| n.kind == NodeKind::Method && n.name == name && n.start_line == line)
        .unwrap_or_else(|| panic!("method {name} at line {line} not found"))
}

#[test]
fn same_type_overload_calls_bind_to_the_matching_overload() {
    let res = CSharpExtractor.extract("src/Base.cs", OVERLOADS_SRC);
    let calls: Vec<(&str, &str)> = res
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| (e.source.as_str(), e.target.as_str()))
        .collect();
    let edge = |from: &Node, to: &Node| calls.contains(&(from.id.as_str(), to.id.as_str()));

    // `Overload(s.Length)` passes an int: the int overload, not recursion.
    let ov_int = method_at(&res.nodes, "Overload", 5);
    let ov_str = method_at(&res.nodes, "Overload", 6);
    assert!(edge(ov_str, ov_int));
    assert!(!edge(ov_str, ov_str));

    // Two arguments: the overload with an optional `params` tail.
    let log1 = method_at(&res.nodes, "Log", 8);
    let log3 = method_at(&res.nodes, "Log", 9);
    assert!(edge(log1, log3));

    // An exact literal type beats a widening conversion, with or without `this.`.
    let w_int = method_at(&res.nodes, "Write", 11);
    let w_long = method_at(&res.nodes, "Write", 12);
    let w_bool = method_at(&res.nodes, "Write", 13);
    assert!(edge(w_bool, w_int));
    assert!(edge(w_bool, w_long));

    // A typed parameter passed on: the exact overload, here recursion.
    let same_int = method_at(&res.nodes, "Same", 15);
    assert!(edge(same_int, same_int));

    // Picked calls no longer reach the resolver as a name tie.
    for picked in [ov_str, log1, w_bool, same_int] {
        assert!(
            !res.unresolved_refs
                .iter()
                .any(|r| r.from_node_id == picked.id
                    && r.reference_kind == EdgeKind::Calls
                    && r.reference_name.ends_with(&picked.name)),
            "{} still has a name ref",
            picked.name
        );
    }

    // Unknown argument types leave the call to the resolver.
    let unknown_order = method_at(&res.nodes, "Unknown", 19);
    assert!(!calls.iter().any(|(from, _)| *from == unknown_order.id));
    assert!(res
        .unresolved_refs
        .iter()
        .any(|r| r.from_node_id == unknown_order.id && r.reference_name == "Unknown"));
}

#[tokio::test]
async fn overload_delegation_is_no_ambiguous_call() {
    let (_dir, ts) = init_temp_repo(&[("src/Base.cs", OVERLOADS_SRC)]).await;
    let ambiguous = ts
        .db()
        .get_ambiguous_calls(None, 100)
        .await
        .expect("ambiguous calls");
    let names: Vec<&str> = ambiguous
        .iter()
        .map(|a| a.reference_name.as_str())
        .collect();
    for picked in ["Overload", "Log", "Write", "this.Write", "Same"] {
        assert!(
            !names.contains(&picked),
            "{picked} still ambiguous: {names:?}"
        );
    }
}

const PART_ONE: &str = r#"
namespace Shop;

public partial class Cart : IDisposable
{
    public void Add(int id) { Total(); }
    public void Dispose() { }
}

public class NotPartial { }
"#;

const PART_TWO: &str = r#"
namespace Shop;

[Serializable]
public partial class Cart
{
    public int Total() => 0;
}

public class NotPartial { }

public partial interface IRepo { }
"#;

const PART_THREE: &str = r#"
namespace Shop
{
    public partial interface IRepo { void Save(); }
}

namespace Other
{
    public partial class Cart { }
}
"#;

async fn reopens(ts: &TokenSave) -> Vec<(String, String)> {
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let label = |id: &str| {
        nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| format!("{}:{}", n.file_path, n.name))
            .unwrap_or_else(|| id.to_string())
    };
    let mut out: Vec<(String, String)> = ts
        .db()
        .get_edges_by_kind(EdgeKind::Reopens)
        .await
        .expect("reopens edges")
        .iter()
        .map(|e| (label(&e.source), label(&e.target)))
        .collect();
    out.sort();
    out
}

#[tokio::test]
async fn partial_type_parts_are_linked_across_files() {
    let (dir, ts) = init_temp_repo(&[
        ("src/CartA.cs", PART_ONE),
        ("src/CartB.cs", PART_TWO),
        ("src/Repo.cs", PART_THREE),
    ])
    .await;
    let expected = vec![
        (
            "src/CartB.cs:Cart".to_string(),
            "src/CartA.cs:Cart".to_string(),
        ),
        (
            "src/Repo.cs:IRepo".to_string(),
            "src/CartB.cs:IRepo".to_string(),
        ),
    ];
    assert_eq!(reopens(&ts).await, expected);

    // An incremental sync of one part relinks it to the new node ids.
    write(&dir, "src/CartB.cs", &format!("// edited\n{PART_TWO}"));
    ts.sync().await.expect("resync");
    assert_eq!(reopens(&ts).await, expected);

    // Removing the `partial` part removes the link.
    fs::remove_file(dir.path().join("src/CartB.cs")).expect("remove part");
    ts.sync().await.expect("resync after removal");
    assert!(reopens(&ts).await.is_empty());
}
