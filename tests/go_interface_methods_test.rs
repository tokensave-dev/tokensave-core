//! Go interface method extraction and typed-receiver call resolution (#132).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, Node, NodeKind, ResolvedBy, Visibility};

struct Project {
    dir: TempDir,
    graph: TokenSave,
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel_path, source) in files {
        let abs = root.join(rel_path);
        fs::create_dir_all(abs.parent().expect("parent directory")).expect("create directory");
        fs::write(abs, source).expect("write source file");
    }
}

impl Project {
    async fn new(files: &[(&str, &str)]) -> Self {
        let dir = TempDir::new().expect("create temporary project");
        write_files(dir.path(), files);
        let graph = TokenSave::init(dir.path()).await.expect("init graph");
        graph.index_all().await.expect("index project");
        Self { dir, graph }
    }

    async fn nodes(&self) -> Vec<Node> {
        self.graph.get_all_nodes().await.expect("load nodes")
    }

    async fn calls_from(&self, caller_name: &str) -> Vec<(String, Option<ResolvedBy>)> {
        let nodes = self.nodes().await;
        let by_id: BTreeMap<&str, &Node> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let caller = nodes
            .iter()
            .find(|n| n.name == caller_name)
            .unwrap_or_else(|| panic!("missing caller node {caller_name}"));
        let edges = self
            .graph
            .db()
            .get_outgoing_edges(&caller.id, &[EdgeKind::Calls])
            .await
            .expect("load outgoing edges");
        let mut out: Vec<(String, Option<ResolvedBy>)> = edges
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| {
                let target = by_id.get(e.target.as_str()).expect("target node exists");
                (target.qualified_name.clone(), e.resolved_by)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    async fn extends_from(&self, owner_name: &str) -> Vec<String> {
        let nodes = self.nodes().await;
        let by_id: BTreeMap<&str, &Node> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let owner = nodes
            .iter()
            .find(|n| n.name == owner_name)
            .unwrap_or_else(|| panic!("missing owner node {owner_name}"));
        let edges = self
            .graph
            .db()
            .get_outgoing_edges(&owner.id, &[EdgeKind::Extends])
            .await
            .expect("load outgoing edges");
        let mut out: Vec<String> = edges
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Extends)
            .map(|e| {
                by_id
                    .get(e.target.as_str())
                    .expect("target node exists")
                    .qualified_name
                    .clone()
            })
            .collect();
        out.sort();
        out
    }

    async fn snapshot(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        let nodes = self.nodes().await;
        let by_id: BTreeMap<&str, &Node> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let node_set: BTreeSet<String> = nodes
            .iter()
            .map(|n| format!("{}:{}", n.kind.as_str(), n.qualified_name))
            .collect();
        let mut edge_set = BTreeSet::new();
        for node in &nodes {
            let edges = self
                .graph
                .db()
                .get_outgoing_edges(&node.id, &[])
                .await
                .expect("load edges");
            for edge in edges {
                if edge.kind == EdgeKind::Contains {
                    continue;
                }
                if let Some(target) = by_id.get(edge.target.as_str()) {
                    edge_set.insert(format!(
                        "{} --{}--> {} ({:?})",
                        node.qualified_name,
                        edge.kind.as_str(),
                        target.qualified_name,
                        edge.resolved_by
                    ));
                }
            }
        }
        (node_set, edge_set)
    }
}

async fn assert_parity_with_fresh(project: &Project) {
    let fresh_dir = TempDir::new().expect("create fresh temp dir");
    copy_dir_filtered(project.dir.path(), fresh_dir.path());
    let fresh_graph = TokenSave::init(fresh_dir.path()).await.expect("init fresh");
    fresh_graph.index_all().await.expect("index fresh");
    let fresh = Project {
        dir: fresh_dir,
        graph: fresh_graph,
    };
    assert_eq!(project.snapshot().await, fresh.snapshot().await);
}

fn copy_dir_filtered(src: &Path, dst: &Path) {
    for entry in fs::read_dir(src).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        if name == ".tokensave" || name == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(name);
        if from.is_dir() {
            fs::create_dir_all(&to).expect("mkdir dst");
            copy_dir_filtered(&from, &to);
        } else {
            fs::copy(&from, &to).expect("copy file");
        }
    }
}

#[tokio::test]
async fn issue_132_repro_indexes_interface_method_and_resolves_receivers() {
    let project = Project::new(&[(
        "query.go",
        r#"package query

// Querier executes queries.
type Querier interface {
	// Select returns matching series count.
	Select(name string) int
}

type noopQuerier struct{}

func (noopQuerier) Select(name string) int { return 0 }

type sqlQuerier struct{}

func (s *sqlQuerier) Select(name string) int { return 1 }

func Run(q Querier) int { return q.Select("up") }

func UseConcrete(n noopQuerier) int { return n.Select("up") }

func UsePointer(s *sqlQuerier) int { return s.Select("up") }
"#,
    )])
    .await;

    let nodes = project.nodes().await;
    let querier = nodes
        .iter()
        .find(|n| n.kind == NodeKind::InterfaceType && n.name == "Querier")
        .expect("Querier interface node");
    let iface_method = nodes
        .iter()
        .find(|n| {
            n.kind == NodeKind::AbstractMethod && n.qualified_name == "query.go::Querier::Select"
        })
        .expect("Querier.Select abstract method node");
    assert_eq!(iface_method.parent_id.as_deref(), Some(querier.id.as_str()));
    assert_eq!(iface_method.visibility, Visibility::Pub);
    assert_eq!(
        iface_method.signature.as_deref(),
        Some("Select(name string) int")
    );
    assert_eq!(
        iface_method.docstring.as_deref(),
        Some("Select returns matching series count.")
    );

    let run_calls = project.calls_from("Run").await;
    assert_eq!(
        run_calls,
        vec![(
            "query.go::Querier::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );

    let concrete_calls = project.calls_from("UseConcrete").await;
    assert_eq!(concrete_calls.len(), 1);
    assert_eq!(concrete_calls[0].0, "query.go::Select");
    assert_eq!(concrete_calls[0].1, Some(ResolvedBy::GoTypedReceiver));

    // Confirm UseConcrete landed on noopQuerier.Select while UsePointer landed on sqlQuerier.Select.
    let by_id: BTreeMap<&str, &Node> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let concrete_fn = nodes.iter().find(|n| n.name == "UseConcrete").expect("fn");
    let ptr_fn = nodes.iter().find(|n| n.name == "UsePointer").expect("fn");
    let concrete_target = project
        .graph
        .db()
        .get_outgoing_edges(&concrete_fn.id, &[EdgeKind::Calls])
        .await
        .expect("edges")
        .into_iter()
        .find(|e| e.kind == EdgeKind::Calls)
        .expect("call edge")
        .target;
    let ptr_target = project
        .graph
        .db()
        .get_outgoing_edges(&ptr_fn.id, &[EdgeKind::Calls])
        .await
        .expect("edges")
        .into_iter()
        .find(|e| e.kind == EdgeKind::Calls)
        .expect("call edge")
        .target;
    assert_ne!(concrete_target, ptr_target);
    assert!(by_id[concrete_target.as_str()]
        .signature
        .as_deref()
        .expect("sig")
        .contains("noopQuerier"));
    assert!(by_id[ptr_target.as_str()]
        .signature
        .as_deref()
        .expect("sig")
        .contains("sqlQuerier"));

    // No ambiguity record should survive on Run's resolved typed call.
    let run_id = &nodes.iter().find(|n| n.name == "Run").expect("Run").id;
    let amb: Vec<_> = project
        .graph
        .db()
        .get_ambiguous_calls(None, 100)
        .await
        .expect("ambiguous calls")
        .into_iter()
        .filter(|a| a.from_node_id == *run_id)
        .collect();
    assert!(amb.is_empty(), "expected no ambiguities, got {amb:?}");
}

#[tokio::test]
async fn resolves_cross_package_and_aliased_interfaces_without_decoy_bleed() {
    let project = Project::new(&[
        (
            "storage/querier.go",
            r#"package storage

type Querier interface {
	Select(name string) int
}
"#,
        ),
        (
            "other/querier.go",
            r#"package other

type Querier interface {
	Select(name string) int
}
"#,
        ),
        (
            "promql/engine.go",
            r#"package promql

import (
	st "example.com/prom/storage"
	"example.com/prom/storage"
)

func RunDirect(q storage.Querier) int { return q.Select("up") }

func RunAliased(q st.Querier) int { return q.Select("up") }
"#,
        ),
    ])
    .await;

    assert_eq!(
        project.calls_from("RunDirect").await,
        vec![(
            "storage/querier.go::Querier::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("RunAliased").await,
        vec![(
            "storage/querier.go::Querier::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
}

#[tokio::test]
async fn resolves_embedded_interfaces_fields_locals_and_type_switches() {
    let project = Project::new(&[
        (
            "ioext/reader.go",
            r#"package ioext

type Reader interface {
	Read() int
}
"#,
        ),
        (
            "app/app.go",
            r#"package app

import "example.com/m/ioext"

type Base interface {
	Select(name string) int
}

type Mid interface {
	Base
	ioext.Reader
}

type Top interface {
	Mid
}

type Constraint interface {
	~int | ~string
}

type Alias = Top

type Engine struct {
	q Top
}

type implBase struct{}

func (b *implBase) Select(name string) int { return 0 }

func (e *Engine) Execute() int {
	return e.q.Select("up") + e.q.Read()
}

func FromAlias(a Alias) int { return a.Select("up") }

func FromLocal() int {
	var q Top
	b := &implBase{}
	v1 := q.Select("a")
	v2 := b.Select("b")
	v3 := implBase{}.Select("c")
	v4 := (*q).Select("d")
	return v1 + v2 + v3 + v4
}

func FromSwitch(x any) int {
	switch q := x.(type) {
	case Top:
		return q.Select("up")
	default:
		return 0
	}
}

func FromAssertion(x any) int {
	if q, ok := x.(Base); ok {
		return q.Select("up")
	}
	return x.(Base).Select("direct")
}
"#,
        ),
    ])
    .await;

    assert_eq!(
        project.extends_from("Mid").await,
        vec![
            "app/app.go::Base".to_string(),
            "ioext/reader.go::Reader".to_string()
        ]
    );
    assert!(project.extends_from("Constraint").await.is_empty());

    assert_eq!(
        project.calls_from("Execute").await,
        vec![
            (
                "app/app.go::Base::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
            (
                "ioext/reader.go::Reader::Read".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
        ]
    );
    assert_eq!(
        project.calls_from("FromAlias").await,
        vec![(
            "app/app.go::Base::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("FromLocal").await,
        vec![
            (
                "app/app.go::Base::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
            (
                "app/app.go::Base::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
            (
                "app/app.go::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
            (
                "app/app.go::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
        ]
    );
    assert_eq!(
        project.calls_from("FromSwitch").await,
        vec![(
            "app/app.go::Base::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("FromAssertion").await,
        vec![
            (
                "app/app.go::Base::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
            (
                "app/app.go::Base::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
        ]
    );
}

#[tokio::test]
async fn type_parameter_receivers_do_not_bind_to_a_same_named_package_type() {
    let project = Project::new(&[
        (
            "type_parameters.go",
            r#"package example

type I interface { M() }
type T struct{}
func (t T) M() {}
type Box[T I] struct{}

func Generic[T, U I](first T, second U) {
    first.M()
    second.M()
}

func (box Box[T]) GenericMethod(x T) { x.M() }

func Concrete(x T) { x.M() }
func Interface(x I) { x.M() }
"#,
        ),
        (
            "decoy.go",
            "package example\ntype U struct{}\nfunc (u U) M() {}\n",
        ),
    ])
    .await;

    assert_eq!(project.calls_from("Generic").await, []);
    assert_eq!(project.calls_from("GenericMethod").await, []);
    let unresolved = project
        .graph
        .db()
        .get_unresolved_refs()
        .await
        .expect("load refs");
    for (caller, targets) in [
        ("Generic", vec!["[T]::M", "[U]::M"]),
        ("GenericMethod", vec!["[T]::M"]),
    ] {
        let nodes = project.nodes().await;
        let caller = nodes
            .iter()
            .find(|node| node.name == caller)
            .expect("caller node");
        let found: BTreeSet<_> = unresolved
            .iter()
            .filter(|reference| {
                reference.from_node_id == caller.id && reference.reference_kind == EdgeKind::Calls
            })
            .map(|reference| reference.reference_name.as_str())
            .collect();
        assert_eq!(found, targets.into_iter().collect());
    }
    for (caller, target) in [
        ("Concrete", "type_parameters.go::M"),
        ("Interface", "type_parameters.go::I::M"),
    ] {
        assert_eq!(
            project.calls_from(caller).await,
            [(target.to_string(), Some(ResolvedBy::GoTypedReceiver))],
        );
    }
}

#[tokio::test]
async fn generic_receiver_does_not_fall_back_to_the_only_local_method() {
    let project = Project::new(&[(
        "type_parameters.go",
        r#"package example

import "io"

type T struct{}
func (t T) Close() error { return nil }
func Generic[T io.Closer](x T) error { return x.Close() }
"#,
    )])
    .await;

    assert_eq!(project.calls_from("Generic").await, []);
}

#[tokio::test]
async fn handles_shadowing_anonymous_interfaces_generics_and_same_line_methods() {
    let project = Project::new(&[(
        "edge.go",
        r#"package edge

type Querier interface { Select() int }
type Other interface { Select() int }

type Box[T any] struct{}

func (b *Box[T]) Get() int { return 0 }

func ShadowedByClosure(q Querier) int {
	fn := func(q Other) int { return q.Select() }
	return fn(nil) + q.Select()
}

func ShadowedByUnknown(q Querier) int {
	q := makeUnknown()
	return q.Select()
}

func makeUnknown() int { return 0 }

func InlineAnon(x interface{ Close() error }, y any) {
	_ = x
	_ = y
}

func UseBox(b *Box[int]) int { return b.Get() }

func UseVariadic(qs ...Querier) { _ = qs }

type A interface { M() }
type B interface { M() }
type S1 interface { Same() }; type S2 interface { Same() }

func CallA(a A) { a.M() }
func CallB(b B) { b.M() }
func CallS1(s S1) { s.Same() }
func CallS2(s S2) { s.Same() }

func Select(x string) int { return len(x) }

func NestedSameLine(q Querier) int { return q.Select(Select("x")) }
"#,
    )])
    .await;

    let nodes = project.nodes().await;
    assert!(
        !nodes
            .iter()
            .any(|n| n.qualified_name.contains("<anonymous>::")),
        "must not emit anonymous interface methods"
    );
    assert!(nodes.iter().any(|n| n.qualified_name == "edge.go::A::M"));
    assert!(nodes.iter().any(|n| n.qualified_name == "edge.go::B::M"));
    assert!(nodes
        .iter()
        .any(|n| n.qualified_name == "edge.go::S1::Same"));
    assert!(nodes
        .iter()
        .any(|n| n.qualified_name == "edge.go::S2::Same"));

    assert_eq!(
        project.calls_from("ShadowedByClosure").await,
        vec![
            (
                "edge.go::Other::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
            (
                "edge.go::Querier::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
        ]
    );
    assert!(project
        .calls_from("ShadowedByUnknown")
        .await
        .iter()
        .all(|(name, by)| {
            name != "edge.go::Querier::Select" && *by != Some(ResolvedBy::GoTypedReceiver)
        }));
    assert_eq!(
        project.calls_from("NestedSameLine").await,
        vec![
            (
                "edge.go::Querier::Select".to_string(),
                Some(ResolvedBy::GoTypedReceiver)
            ),
            (
                "edge.go::Select".to_string(),
                Some(ResolvedBy::ExactMatchScored)
            ),
        ]
    );

    assert_eq!(
        project.calls_from("UseBox").await,
        vec![(
            "edge.go::Get".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("CallA").await,
        vec![(
            "edge.go::A::M".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("CallB").await,
        vec![(
            "edge.go::B::M".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("CallS1").await,
        vec![(
            "edge.go::S1::Same".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("CallS2").await,
        vec![(
            "edge.go::S2::Same".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
}

#[tokio::test]
async fn indexes_large_interface_and_preserves_incremental_sync_parity() {
    let mut big = String::from("package big\n\ntype Huge interface {\n");
    for i in 0..120 {
        big.push_str(&format!("\tMethod{i}(x int) int\n"));
    }
    big.push_str("}\n");

    let project = Project::new(&[
        ("big/huge.go", &big),
        (
            "p/iface.go",
            "package p\n\ntype Querier interface {\n\tOther() int\n}\n",
        ),
        (
            "p/mid.go",
            "package p\n\ntype Mid interface {\n\tOther() int\n}\n",
        ),
        (
            "p/top.go",
            "package p\n\ntype Top interface {\n\tMid\n}\n",
        ),
        (
            "p/noop.go",
            "package p\n\ntype noopQuerier struct{}\n\nfunc (noopQuerier) Select() int { return 0 }\n",
        ),
        (
            "p/run.go",
            "package p\n\nfunc Run(q Querier) int { return q.Select() }\n\nfunc RunTop(t Top) int { return t.Select() }\n",
        ),
    ])
    .await;

    let nodes = project.nodes().await;
    let huge_methods = nodes
        .iter()
        .filter(|n| {
            n.kind == NodeKind::AbstractMethod
                && n.qualified_name.starts_with("big/huge.go::Huge::Method")
        })
        .count();
    assert_eq!(huge_methods, 120);

    // 1. Add Select() to Querier — Run must rebind from noopQuerier.Select to Querier.Select.
    write_files(
        project.dir.path(),
        &[(
            "p/iface.go",
            "package p\n\ntype Querier interface {\n\tSelect() int\n}\n",
        )],
    );
    project
        .graph
        .sync()
        .await
        .expect("sync after adding Select");
    assert_eq!(
        project.calls_from("Run").await,
        vec![(
            "p/iface.go::Querier::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_parity_with_fresh(&project).await;

    // 2. Edit Mid (intermediate embedding) to embed Querier — RunTop must resolve to Querier.Select.
    write_files(
        project.dir.path(),
        &[(
            "p/mid.go",
            "package p\n\ntype Mid interface {\n\tQuerier\n}\n",
        )],
    );
    project
        .graph
        .sync()
        .await
        .expect("sync after adding embedding");
    assert_eq!(
        project.calls_from("RunTop").await,
        vec![(
            "p/iface.go::Querier::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_parity_with_fresh(&project).await;

    // 3. Remove Select() from Querier — stale interface edge must disappear and match fresh index.
    write_files(
        project.dir.path(),
        &[(
            "p/iface.go",
            "package p\n\ntype Querier interface {\n\tOther() int\n}\n",
        )],
    );
    project
        .graph
        .sync()
        .await
        .expect("sync after removing Select");
    assert_parity_with_fresh(&project).await;

    // 4. Delete mid.go — Top loses its embedded Querier and matches fresh index.
    fs::remove_file(project.dir.path().join("p/mid.go")).expect("remove mid.go");
    project.graph.sync().await.expect("sync after deleting mid");
    assert_parity_with_fresh(&project).await;
}

#[tokio::test]
async fn sync_re_resolves_indirect_type_alias_field_import_and_delete_changes() {
    let project = Project::new(&[
        (
            "q1/q.go",
            "package q1\n\ntype Querier interface {\n\tSelect() int\n}\n",
        ),
        (
            "q2/q.go",
            "package q2\n\ntype Querier interface {\n\tSelect() int\n}\n",
        ),
        (
            "p/local.go",
            r#"package p

type Querier1 interface {
	Select() int
}

type Querier2 interface {
	Select() int
}
"#,
        ),
        ("p/alias.go", "package p\n\ntype Alias = Querier1\n"),
        (
            "p/remote.go",
            "package p\n\nimport st \"example.com/m/q1\"\n\ntype RemoteAlias = st.Querier\n",
        ),
        (
            "p/chain.go",
            r#"package p

type Alias2 = Alias
type RemoteAlias2 = RemoteAlias

type Engine struct {
	q Alias
}

type RemoteEngine struct {
	q RemoteAlias
}
"#,
        ),
        (
            "p/run.go",
            r#"package p

func RunAlias2(a Alias2) int { return a.Select() }

func RunEngine(e Engine) int { return e.q.Select() }

func RunRemoteAlias2(a RemoteAlias2) int { return a.Select() }

func RunRemoteEngine(e RemoteEngine) int { return e.q.Select() }
"#,
        ),
    ])
    .await;

    assert_eq!(
        project.calls_from("RunAlias2").await,
        vec![(
            "p/local.go::Querier1::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("RunEngine").await,
        vec![(
            "p/local.go::Querier1::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("RunRemoteAlias2").await,
        vec![(
            "q1/q.go::Querier::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("RunRemoteEngine").await,
        vec![(
            "q1/q.go::Querier::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );

    // 1. Retarget intermediate type Alias = Querier1 -> Querier2 where both
    // Querier1.Select and Querier2.Select already exist in untouched files.
    write_files(
        project.dir.path(),
        &[("p/alias.go", "package p\n\ntype Alias = Querier2\n")],
    );
    project
        .graph
        .sync()
        .await
        .expect("sync after retargeting Alias");
    assert_eq!(
        project.calls_from("RunAlias2").await,
        vec![(
            "p/local.go::Querier2::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("RunEngine").await,
        vec![(
            "p/local.go::Querier2::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_parity_with_fresh(&project).await;

    // 2. Retarget the import alias in p/remote.go while keeping
    // `type RemoteAlias = st.Querier` textually unchanged.
    write_files(
        project.dir.path(),
        &[(
            "p/remote.go",
            "package p\n\nimport st \"example.com/m/q2\"\n\ntype RemoteAlias = st.Querier\n",
        )],
    );
    project
        .graph
        .sync()
        .await
        .expect("sync after retargeting import alias");
    assert_eq!(
        project.calls_from("RunRemoteAlias2").await,
        vec![(
            "q2/q.go::Querier::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("RunRemoteEngine").await,
        vec![(
            "q2/q.go::Querier::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_parity_with_fresh(&project).await;

    // 3. Change struct field type directly in p/chain.go from Alias (Querier2)
    // to Querier1; untouched RunEngine must rebind cleanly.
    write_files(
        project.dir.path(),
        &[(
            "p/chain.go",
            r#"package p

type Alias2 = Alias
type RemoteAlias2 = RemoteAlias

type Engine struct {
	q Querier1
}

type RemoteEngine struct {
	q RemoteAlias
}
"#,
        )],
    );
    project
        .graph
        .sync()
        .await
        .expect("sync after changing struct field type");
    assert_eq!(
        project.calls_from("RunEngine").await,
        vec![(
            "p/local.go::Querier1::Select".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_parity_with_fresh(&project).await;

    // 4. Delete p/alias.go during sync() and verify untouched RunAlias2 loses
    // its stale GoTypedReceiver edge and matches a fresh index.
    fs::remove_file(project.dir.path().join("p/alias.go")).expect("remove alias.go");
    project
        .graph
        .sync()
        .await
        .expect("sync after removing alias.go");
    let calls = project.calls_from("RunAlias2").await;
    assert!(
        calls
            .iter()
            .all(|(_, by)| *by != Some(ResolvedBy::GoTypedReceiver)),
        "stale Alias2 -> Querier2 GoTypedReceiver call edge must be cleared when alias.go is removed, got {calls:?}"
    );
    assert_parity_with_fresh(&project).await;
}

#[tokio::test]
async fn resolves_keyword_prefixed_types_named_returns_and_multi_name_fields() {
    let project = Project::new(&[(
        "types.go",
        r#"package types

type structure interface {
	Run() int
}

type interfaceAdapter interface {
	Adapt() int
}

type structureAlias = structure
type adapterAlias = interfaceAdapter

type Handler func() // default = structure

type Holder struct {
	a, b interfaceAdapter
	s    structureAlias
}

func FromNamedReturn() (q structure) {
	return q.Run()
}

func (h *Holder) FromFieldA() int {
	return h.a.Adapt()
}

func (h *Holder) FromFieldB() int {
	return h.b.Adapt()
}

func (h *Holder) FromFieldS() int {
	return h.s.Run()
}

func (h *Holder) FromMethodReturn() (a adapterAlias) {
	return a.Adapt()
}

func FromClosureReturn() int {
	fn := func() (q structure) {
		return q.Run()
	}
	return fn()
}

func FromHandler(h Handler) int {
	return h.Run()
}
"#,
    )])
    .await;

    let nodes = project.nodes().await;
    assert!(nodes
        .iter()
        .any(|n| { n.kind == NodeKind::Field && n.qualified_name == "types.go::Holder::a" }));
    assert!(nodes
        .iter()
        .any(|n| { n.kind == NodeKind::Field && n.qualified_name == "types.go::Holder::b" }));

    assert_eq!(
        project.calls_from("FromNamedReturn").await,
        vec![(
            "types.go::structure::Run".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("FromFieldA").await,
        vec![(
            "types.go::interfaceAdapter::Adapt".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("FromFieldB").await,
        vec![(
            "types.go::interfaceAdapter::Adapt".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("FromFieldS").await,
        vec![(
            "types.go::structure::Run".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("FromMethodReturn").await,
        vec![(
            "types.go::interfaceAdapter::Adapt".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    assert_eq!(
        project.calls_from("FromClosureReturn").await,
        vec![(
            "types.go::structure::Run".to_string(),
            Some(ResolvedBy::GoTypedReceiver)
        )]
    );
    let handler_calls = project.calls_from("FromHandler").await;
    assert!(
        handler_calls
            .iter()
            .all(|(_, by)| *by != Some(ResolvedBy::GoTypedReceiver)),
        "trailing comment `// default = structure` must not turn Handler into an alias, got {handler_calls:?}"
    );
}
