use tokensave_core::extraction::SwiftExtractor;
use tokensave_core::types::EdgeKind;

#[test]
fn a_leading_dot_chain_does_not_read_an_enclosing_computed_property() {
    let source = r#"
struct View {
    var body: String { "" }
    var implicit: String { style(.body.weight()) }
    var explicit: String { style(self.body.weight()) }
    var argument: String { style(.make(body)) }
}
"#;
    let result = SwiftExtractor::extract_swift("Sources/View.swift", source);
    assert!(result.errors.is_empty(), "{:?}", result.errors);

    for (name, expected) in [("implicit", false), ("explicit", true), ("argument", true)] {
        let property = result.nodes.iter().find(|node| node.name == name).unwrap();
        let reads_body = result.unresolved_refs.iter().any(|reference| {
            reference.from_node_id == property.id
                && reference.reference_kind == EdgeKind::Calls
                && reference.reference_name == "View::body"
        });
        assert_eq!(reads_body, expected, "computed property read from {name}");
    }
}
