//! Regression tests for C# / .NET 8–11 indexing, complexity, resolution, and
//! analysis tool fixes.

//!
//! Engine-level port of tokensave-cli#1311. Assertions that go through the
//! MCP tool envelope (`handle_tool_call`) stay in the CLI; here the same
//! fixes are checked against the extractor, resolver and query APIs.

use std::fs;
use tempfile::TempDir;
use tokensave_core::diagnose::parse_cargo_output;
use tokensave_core::extraction::{CSharpExtractor, LanguageExtractor};
use tokensave_core::tokensave::{is_test_file, TokenSave};
use tokensave_core::types::{EdgeKind, Node, NodeKind};

const METRICS_SRC: &str = r#"
using System;
using System.Collections.Generic;

namespace Repro.Metrics;

public sealed class MetricsRepro
{
    public int CountItems(IReadOnlyList<string> items, IReadOnlyList<int> weights)
    {
        var total = 0;
        foreach (var item in items)
        {
            if (item.Length > 0)
            {
                total++;
            }
        }
        foreach (var w in weights)
        {
            total += w;
        }
        for (var i = 0; i < 2; i++)
        {
            total += i;
        }
        return total;
    }

    public string Classify(int code) => code switch
    {
        0 => "none",
        1 => "low",
        _ => "high",
    };

    public uint ComputeChecksum(ReadOnlySpan<byte> data)
    {
        Span<uint> state = stackalloc uint[2];
        fixed (byte* ptr = data)
        {
            unsafe
            {
                for (var i = 0; i < data.Length; i++)
                {
                    state[0] += ptr[i];
                }
            }
        }
        return state[0];
    }
}
"#;

const RECORD_AND_NEW_SRC: &str = r#"
namespace Repro.Domain;

public interface IDomainEvent
{
    string AggregateId { get; }
}

public sealed record OrderPlaced(string AggregateId, decimal Amount) : IDomainEvent;

public sealed class OrderFactory
{
    public OrderPlaced Create(string id, decimal amount)
    {
        return new OrderPlaced(id, amount);
    }
}
"#;

#[test]
fn csharp_local_function_owns_its_calls_inside_methods_and_accessors() {
    let result = CSharpExtractor.extract(
        "Scope.cs",
        r#"
class Example
{
    int Method()
    {
        int Local() => Target();
        return Local();
    }
    int Property
    {
        get
        {
            int AccessorLocal() => Target();
            return AccessorLocal();
        }
    }
    int Target() => 1;
}
"#,
    );
    for (parent_name, local_name) in [("Method", "Local"), ("Property", "AccessorLocal")] {
        let parent = result
            .nodes
            .iter()
            .find(|node| node.name == parent_name)
            .unwrap();
        let local = result
            .nodes
            .iter()
            .find(|node| node.name == local_name)
            .unwrap();
        assert_eq!(local.kind, NodeKind::Function);
        assert_eq!(
            local.qualified_name,
            format!("{}::{local_name}", parent.qualified_name)
        );
        assert!(result.edges.iter().any(|edge| {
            edge.kind == EdgeKind::Contains && edge.source == parent.id && edge.target == local.id
        }));
        assert!(result.unresolved_refs.iter().any(|reference| {
            reference.from_node_id == local.id && reference.reference_name == "Target"
        }));
        assert!(!result.unresolved_refs.iter().any(|reference| {
            reference.from_node_id == parent.id && reference.reference_name == "Target"
        }));
    }
}

#[test]
fn csharp_local_function_keeps_captured_receiver_types() {
    let result = CSharpExtractor.extract(
        "Scope.cs",
        r#"
class Example
{
    int Method(Service parameter)
    {
        var local = new Worker();
        int Outer()
        {
            int Inner() => parameter.Get() + local.Get();
            return Inner();
        }
        return Outer();
    }
}
"#,
    );
    let inner = result
        .nodes
        .iter()
        .find(|node| node.name == "Inner")
        .unwrap();
    assert_eq!(
        inner.qualified_name,
        "Scope.cs::Example::Method::Outer::Inner"
    );
    for name in ["Service::Get", "Worker::Get"] {
        assert!(result.unresolved_refs.iter().any(|reference| {
            reference.from_node_id == inner.id && reference.reference_name == name
        }));
        assert!(!result.unresolved_refs.iter().any(|reference| {
            reference.from_node_id != inner.id && reference.reference_name == name
        }));
    }
}

const USING_AND_BCL_SRC: &str = r#"
using System;
using System.Collections.Generic;
using System.Threading.Tasks;
using Repro.Pipeline;

namespace Repro.App;

public sealed class AppService
{
    public async Task<string> RunAsync(List<string> items)
    {
        items.Add("ok");
        await Task.Yield();
        return items.Count.ToString();
    }
}

public sealed class WebEndpoints
{
    public string Pipeline() => "endpoint";
}

public sealed class CustomStore
{
    public void Add(string item) { }
    public override string ToString() => "store";
}

public sealed class FakeHarness
{
    public List<string> Tasks = new();
}
"#;

const XUNIT_AND_TODO_SRC: &str = r#"
using Xunit;

namespace Repro.Tests;

public sealed class SampleTests
{
    // TODO: keep real uppercase comment marker
    [Fact]
    public void NoteVariableIsNotATodoMarker()
    {
        var note = "non e un marker";
        Assert.NotNull(note);
    }

    [Theory]
    [InlineData(1)]
    [InlineData(2)]
    public void SecondTest(int x)
    {
        Assert.True(x > 0);
    }
}
"#;

async fn init_temp_repo(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    for (name, content) in files {
        let full = dir.path().join(name);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(&full, content).expect("write fixture file");
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    (dir, ts)
}

async fn find_node(ts: &TokenSave, kind: NodeKind, name: &str) -> Node {
    ts.get_all_nodes()
        .await
        .expect("get all nodes")
        .into_iter()
        .find(|n| n.kind == kind && n.name == name)
        .unwrap_or_else(|| panic!("{kind:?} {name} not found"))
}

#[test]
fn csharp_foreach_switch_expression_and_fixed_are_counted() {
    let extractor = CSharpExtractor;
    let res = extractor.extract("MetricsRepro.cs", METRICS_SRC);

    let count_items = res
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Method && n.name == "CountItems")
        .expect("CountItems node");
    assert_eq!(count_items.loops, 3, "2 foreach + 1 for must yield 3 loops");
    assert!(count_items.cognitive_complexity >= 4);

    let classify = res
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Method && n.name == "Classify")
        .expect("Classify node");
    assert!(
        classify.branches >= 3,
        "3 switch_expression_arm nodes must be counted as branches, got {}",
        classify.branches
    );

    let checksum = res
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Method && n.name == "ComputeChecksum")
        .expect("ComputeChecksum node");
    assert!(
        checksum.unsafe_blocks >= 2,
        "both fixed_statement and unsafe_statement must be counted, got {}",
        checksum.unsafe_blocks
    );
}

#[tokio::test]
async fn csharp_record_implements_and_new_expression_resolve() {
    let (_dir, ts) = init_temp_repo(&[("Domain.cs", RECORD_AND_NEW_SRC)]).await;

    let iface = find_node(&ts, NodeKind::Interface, "IDomainEvent").await;
    let implementors = ts
        .get_incoming_edges(&iface.id)
        .await
        .expect("incoming edges")
        .into_iter()
        .filter(|e| e.kind == EdgeKind::Implements)
        .count();
    assert_eq!(
        implementors, 1,
        "OrderPlaced record must implement IDomainEvent"
    );

    let record = ts
        .get_all_nodes()
        .await
        .expect("get all nodes")
        .into_iter()
        .find(|n| n.name == "OrderPlaced" && n.kind != NodeKind::Constructor)
        .expect("OrderPlaced node");
    let callers = ts.get_callers(&record.id, 1).await.expect("callers");
    assert!(
        callers.iter().any(|(n, _)| n.name == "Create"),
        "new OrderPlaced(...) must resolve from OrderFactory.Create: {:?}",
        callers.iter().map(|(n, _)| &n.name).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn csharp_using_directives_and_bcl_calls_do_not_create_phantom_edges() {
    let (_dir, ts) = init_temp_repo(&[
        ("App.cs", USING_AND_BCL_SRC),
        ("docs.md", "# Docs\n\n## Pipeline\n\n| Col | Note |\n"),
    ])
    .await;

    let run = find_node(&ts, NodeKind::Method, "RunAsync").await;
    let callees = ts.get_callees(&run.id, 1).await.expect("callees");
    assert!(
        !callees
            .iter()
            .any(|(n, _)| n.file_path == "App.cs" && matches!(n.name.as_str(), "Add" | "ToString")),
        "BCL items.Add / ToString must not bind to CustomStore: {:?}",
        callees.iter().map(|(n, _)| &n.name).collect::<Vec<_>>()
    );

    // `using Repro.Pipeline` and `using System.Threading.Tasks` must not bind
    // to non-namespace targets (`WebEndpoints.Pipeline` method or `FakeHarness.Tasks` field).
    let uses_edges = ts
        .db()
        .get_edges_by_kind(EdgeKind::Uses)
        .await
        .expect("get Uses edges");
    for edge in &uses_edges {
        if let Some(target) = ts.get_node(&edge.target).await.expect("get target node") {
            assert!(
                !matches!(target.name.as_str(), "Pipeline" | "Tasks"),
                "C# using directive must not bind to non-namespace symbol `{}` ({:?})",
                target.name,
                target.kind
            );
        }
    }
}

#[tokio::test]
async fn god_class_excludes_annotations() {
    let (_dir, ts) = init_temp_repo(&[("SampleTests.cs", XUNIT_AND_TODO_SRC)]).await;

    let ranking = ts.get_god_classes(None, 50).await.expect("god classes");
    let (_, _, _, total) = ranking
        .iter()
        .find(|(n, _, _, _)| n.name == "SampleTests")
        .expect("SampleTests in ranking");
    assert_eq!(
        *total, 2,
        "annotations [Fact]/[Theory]/[InlineData] must not inflate total_members"
    );
}

#[tokio::test]
async fn god_class_ranks_csharp_records() {
    let src = r#"
namespace Repro.Domain;

public sealed record Invoice(string Id)
{
    public decimal Total { get; init; }
    public bool IsPaid() => Total > 0m;
}
"#;
    let (_dir, ts) = init_temp_repo(&[("Invoice.cs", src)]).await;
    let ranking = ts.get_god_classes(None, 50).await.expect("god classes");
    assert!(
        ranking.iter().any(|(n, _, _, _)| n.name == "Invoice"),
        "C# records must be ranked as god-class containers"
    );
}

#[test]
fn csharp_positional_records_attributes_interface_vis_halstead_and_xunit_asserts() {
    use tokensave_core::types::Visibility;

    let extractor = CSharpExtractor;

    // FIX-13: Halstead operators/operands populated for C#
    let metrics_res = extractor.extract("MetricsRepro.cs", METRICS_SRC);
    let count_items = metrics_res
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Method && n.name == "CountItems")
        .expect("CountItems");
    assert!(
        count_items.total_operators > 0 && count_items.total_operands > 0,
        "Halstead counts must be > 0 for C# methods"
    );

    // FIX-13: xUnit Assert.NotNull / Assert.True counted
    let test_res = extractor.extract("SampleTests.cs", XUNIT_AND_TODO_SRC);
    let t1 = test_res
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Method && n.name == "NoteVariableIsNotATodoMarker")
        .expect("NoteVariableIsNotATodoMarker");
    assert_eq!(t1.assertions, 1, "Assert.NotNull must be counted");

    // FIX-07, FIX-08, FIX-10: positional record properties, property/param/record attributes, interface public visibility
    let src = r#"
using System;
using System.ComponentModel.DataAnnotations;
using System.Runtime.CompilerServices;
using System.Threading;

namespace Repro.Domain;

public interface IDomainEvent
{
    string AggregateId { get; }
    bool IsValid();
}

[Serializable]
public sealed record OrderPlaced(string AggregateId, decimal Amount) : IDomainEvent
{
    public bool IsValid() => Amount > 0m;
}

public sealed class OrderDraft
{
    [Required]
    public string Code { get; set; } = string.Empty;

    [Range(1, 500)]
    public int Quantity { get; set; }

    public void Stream([EnumeratorCancellation] CancellationToken ct = default) { }
}
"#;
    let res = extractor.extract("Domain.cs", src);

    // FIX-10: Interface members are implicitly public
    let iface_prop = res
        .nodes
        .iter()
        .find(|n| {
            n.kind == NodeKind::CSharpProperty && n.name == "AggregateId" && n.start_line < 13
        })
        .expect("IDomainEvent.AggregateId");
    assert_eq!(iface_prop.visibility, Visibility::Pub);
    let iface_method = res
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Method && n.name == "IsValid" && n.start_line < 13)
        .expect("IDomainEvent.IsValid");
    assert_eq!(iface_method.visibility, Visibility::Pub);

    // FIX-07: Positional record parameters become public CSharpProperty nodes
    assert!(
        res.nodes
            .iter()
            .any(|n| n.kind == NodeKind::CSharpProperty && n.name == "Amount"),
        "positional record parameter Amount must be extracted as CSharpProperty"
    );

    // FIX-08: Record, property, and parameter attributes extracted
    let attr_names: Vec<&str> = res
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::AnnotationUsage)
        .map(|n| n.name.as_str())
        .collect();
    for expected in [
        "Serializable",
        "Required",
        "Range",
        "EnumeratorCancellation",
    ] {
        assert!(
            attr_names.contains(&expected),
            "missing expected attribute {expected} in {attr_names:?}"
        );
    }
}

#[tokio::test]
async fn csharp_dead_code_override_and_base_recursion() {
    let base_and_dead_src = r#"
namespace Repro.Core;

public class BaseProcessor
{
    public virtual int Visit(int x) => x;
}

public sealed class DerivedProcessor : BaseProcessor
{
    public override int Visit(int x) => x > 0 ? base.Visit(x - 1) : 0;
    protected override void OnModelCreating() { }
    private void TrulyUnusedHelper() { }
}
"#;
    let (_dir, ts) = init_temp_repo(&[
        ("MetricsRepro.cs", METRICS_SRC),
        ("DerivedProcessor.cs", base_and_dead_src),
    ])
    .await;

    // FIX-16: C# `protected override` exempted from dead code; genuine private dead method kept
    let dead = ts
        .find_dead_code(
            &[
                NodeKind::Function,
                NodeKind::Method,
                NodeKind::SingletonMethod,
            ],
            false,
            false,
        )
        .await
        .expect("find dead code");
    let dead_names: Vec<&str> = dead.iter().map(|n| n.name.as_str()).collect();
    assert!(
        !dead_names.contains(&"OnModelCreating"),
        "C# protected override must not be flagged as dead code: {dead_names:?}"
    );
    assert!(
        dead_names.contains(&"TrulyUnusedHelper"),
        "genuine unused private method must still be flagged: {dead_names:?}"
    );

    // FIX-24: `base.Visit(x - 1)` must NOT resolve to DerivedProcessor.Visit itself
    let derived_visit = ts
        .get_all_nodes()
        .await
        .expect("get all nodes")
        .into_iter()
        .find(|n| {
            n.kind == NodeKind::Method
                && n.name == "Visit"
                && n.file_path == "DerivedProcessor.cs"
                && n.signature
                    .as_deref()
                    .is_some_and(|s| s.contains("override"))
        })
        .expect("DerivedProcessor.Visit");
    let self_calls = ts
        .get_outgoing_edges(&derived_visit.id)
        .await
        .expect("outgoing edges")
        .into_iter()
        .filter(|e| e.kind == EdgeKind::Calls && e.target == derived_visit.id)
        .count();
    assert_eq!(
        self_calls, 0,
        "base.Visit must not be recorded as self-recursion"
    );
}

#[test]
fn csharp_file_based_apps_top_level_and_local_functions() {
    let script_src = r#"#!/usr/bin/env dotnet
#:property PublishAot=false
#:package NLog@6.2.2
#:project ../src/App/App.csproj
#:include shared/Helper.cs

using System.Buffers;
using System;

var seq = new ReadOnlySequence<byte>([1, 2, 3]);
Console.WriteLine(FormatLength(seq.Length));

static string FormatLength(long len)
{
    return $"len={len}";
}
"#;

    let extractor = CSharpExtractor;
    let res = extractor.extract("tools/runner.cs", script_src);

    // FIX-18: `using System.Buffers;` is NOT swallowed by `#:` directives
    assert!(
        res.nodes
            .iter()
            .any(|n| n.kind == NodeKind::Use && n.name == "System.Buffers"),
        "using System.Buffers must survive #: directives"
    );
    assert!(
        res.nodes
            .iter()
            .any(|n| n.kind == NodeKind::Use && n.name == "#:package NLog@6.2.2"),
        "#:package directive must be recorded as a Use node"
    );

    // FIX-19: `<Program>` top-level node & `FormatLength` local function are extracted
    assert!(
        res.nodes
            .iter()
            .any(|n| n.kind == NodeKind::Function && n.name == "<Program>"),
        "top-level <Program> function node must be synthesized"
    );
    assert!(
        res.nodes
            .iter()
            .any(|n| n.kind == NodeKind::Function && n.name == "FormatLength"),
        "top-level local function FormatLength must be extracted"
    );
}

#[tokio::test]
async fn csharp_true_totals_test_files_and_msbuild_diagnostics() {
    let service_src = r#"namespace Repro.Orders;

public class OrderService
{
    public decimal ProcessOrder(decimal amount)
    {
        return ValidatePayment(amount);
    }

    private decimal ValidatePayment(decimal amount)
    {
        return amount > 0 ? amount : 0;
    }

    public decimal UntestedMethod(decimal amount)
    {
        return amount * 2;
    }
}
"#;
    let tests_src = r#"namespace Repro.Orders;

public class OrderServiceTests
{
    public void ProcessOrder_ValidAmount_ReturnsAmount()
    {
        var svc = new OrderService();
        svc.ProcessOrder(10m);
    }
}
"#;
    let ambig_src = r#"namespace Repro.Ambig;

public class Alpha { public void Execute() { } }
public class Beta { public void Execute() { } }

public class Runner
{
    public void RunAll(object a, object b)
    {
        a.Execute();
        b.Execute();
    }
}
"#;
    let (_dir, ts) = init_temp_repo(&[
        ("src/OrderService.cs", service_src),
        ("OrderServiceTests.cs", tests_src),
        ("src/Ambig.cs", ambig_src),
    ])
    .await;

    // doc_coverage: true total of undocumented public symbols, independent of the page limit
    let page = ts
        .get_undocumented_public_symbols(None, 1)
        .await
        .expect("undocumented symbols");
    assert_eq!(page.len(), 1);
    let total = ts
        .count_undocumented_public_symbols(None)
        .await
        .expect("count undocumented symbols");
    assert!(
        total > 1,
        "total must be the true COUNT(*) > limit, got {total}"
    );

    // ambiguous_calls: true total independent of the page limit
    let page = ts
        .db()
        .get_ambiguous_calls(None, 1)
        .await
        .expect("ambiguous calls");
    assert_eq!(page.len(), 1);
    let total = ts
        .db()
        .count_ambiguous_calls(None)
        .await
        .expect("count ambiguous calls");
    assert!(total >= 2, "ambiguous call count must be >= 2, got {total}");

    // test_risk input: C# PascalCase test files are recognised, production nouns are not
    assert!(is_test_file("OrderServiceTests.cs"));
    assert!(is_test_file("tests/OrderServiceTest.cs"));
    assert!(!is_test_file("src/Latest.cs"));
    assert!(!is_test_file("src/OrderService.cs"));

    // diagnose: MSBuild/Roslyn lines parse, including an absolute path and a project suffix
    let msbuild_output = "/repo/src/OrderService.cs(12,9): warning CA1822: Member 'ValidatePayment' does not access instance data [/repo/App.csproj]\n\
         src/OrderService.cs(17,16): error CS0103: Demo error";
    let diags = parse_cargo_output(msbuild_output);
    assert_eq!(diags.len(), 2, "both MSBuild diagnostics must parse");
    assert_eq!(diags[0].file, "/repo/src/OrderService.cs");
    assert_eq!(diags[0].line, 12);
    assert_eq!(
        diags[0].message,
        "Member 'ValidatePayment' does not access instance data"
    );
    assert_eq!(diags[1].code.as_deref(), Some("CS0103"));
    assert_eq!(diags[1].line, 17);
}

/// File path the record checks extract from.
const SHOP_FILE: &str = "src/Shop.cs";

#[test]
fn csharp_record_structs_are_structs_and_record_bases_keep_arguments() {
    let source = "namespace Shop {\n\
        public readonly record struct PriceLine(decimal Amount) : IComparable<PriceLine>;\n\
        public record class Order(int Id) : BaseOrder(Id), IAudited;\n\
        }\n";
    let result = CSharpExtractor.extract(SHOP_FILE, source);
    let kind_of = |name: &str| {
        result
            .nodes
            .iter()
            .find(|n| n.name == name)
            .map(|n| n.kind.clone())
    };
    assert_eq!(kind_of("PriceLine"), Some(NodeKind::Struct));
    assert_eq!(kind_of("Order"), Some(NodeKind::Record));
    // A record struct keeps its positional properties.
    assert_eq!(kind_of("Amount"), Some(NodeKind::CSharpProperty));

    let refs: Vec<(EdgeKind, &str)> = result
        .unresolved_refs
        .iter()
        .filter(|r| matches!(r.reference_kind, EdgeKind::Extends | EdgeKind::Implements))
        .map(|r| (r.reference_kind, r.reference_name.as_str()))
        .collect();
    // A record struct can only implement interfaces.
    assert!(refs.contains(&(EdgeKind::Implements, "IComparable")));
    // `BaseOrder(Id)` passes constructor arguments to the base record.
    assert!(refs.contains(&(EdgeKind::Extends, "BaseOrder")));
    assert!(refs.contains(&(EdgeKind::Implements, "IAudited")));
}
