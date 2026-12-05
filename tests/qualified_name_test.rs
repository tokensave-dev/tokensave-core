//! Qualified names start with the file path exactly once (tokensave-cli#1310).
//!
//! Extractors push the file node, named after the file path, as the outermost
//! scope; the qualified-name prefix used to repeat it
//! (`src/Shop.cs::src/Shop.cs::Cart::Add`). These cases cover the shared
//! extraction state and the extractors with their own state type.

use tokensave_core::extraction::{
    CSharpExtractor, JavaExtractor, LanguageExtractor, PythonExtractor, TypeScriptExtractor,
};
use tokensave_core::types::ExtractionResult;

fn qualified_name_of(result: &ExtractionResult, name: &str) -> String {
    result
        .nodes
        .iter()
        .find(|n| n.name == name)
        .map(|n| n.qualified_name.clone())
        .unwrap_or_else(|| panic!("no node named {name}"))
}

#[test]
fn csharp_scopes_follow_the_file_path_once() {
    let result = CSharpExtractor.extract(
        "src/Shop.cs",
        "namespace Shop {\npublic class Cart { public void Add() {} }\n}\n",
    );
    assert_eq!(
        qualified_name_of(&result, "Add"),
        "src/Shop.cs::Shop::Cart::Add"
    );
}

#[test]
fn python_methods_and_self_references_share_one_prefix() {
    let result = PythonExtractor.extract(
        "pkg/mod.py",
        "class A:\n    def f(self):\n        pass\n\n    def g(self):\n        self.f()\n        return self.f\n",
    );
    assert_eq!(qualified_name_of(&result, "f"), "pkg/mod.py::A::f");
    // A method passed through `self` refers to the method's qualified name.
    assert!(
        result
            .unresolved_refs
            .iter()
            .any(|r| r.reference_name == "pkg/mod.py::A::f"),
        "{:?}",
        result.unresolved_refs
    );
}

#[test]
fn extractors_with_their_own_state_use_the_same_prefix() {
    let java = JavaExtractor.extract("src/Cart.java", "class Cart {\n    void add() {}\n}\n");
    assert_eq!(qualified_name_of(&java, "add"), "src/Cart.java::Cart::add");

    let typescript =
        TypeScriptExtractor.extract("src/cart.ts", "export class Cart {\n  add(): void {}\n}\n");
    assert_eq!(
        qualified_name_of(&typescript, "add"),
        "src/cart.ts::Cart::add"
    );
}
