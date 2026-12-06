//! SAP ABAP structural extraction (tokensave-cli#1355).
//!
//! First version, plain ABAP only: programs, classes and their
//! implementations, interfaces, function modules, `FORM` subroutines,
//! class attributes and `INCLUDE` statements, with `Extends` and `Calls`
//! references. ABAP is case-insensitive, so names are lower-cased and a
//! reference written in another case still resolves.

#![cfg(feature = "lang-abap")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;

use tempfile::TempDir;
use tokensave_core::extraction::{AbapExtractor, LanguageExtractor};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, ExtractionResult, Node, NodeKind, Visibility};

const BASE_CLASS: &str = "\
CLASS zcl_base DEFINITION PUBLIC.
  PUBLIC SECTION.
    METHODS run.
ENDCLASS.
CLASS zcl_base IMPLEMENTATION.
  METHOD run.
  ENDMETHOD.
ENDCLASS.
";

const DERIVED_CLASS: &str = "\
CLASS ZCL_Derived DEFINITION PUBLIC INHERITING FROM ZCL_BASE FINAL CREATE PUBLIC.
  PUBLIC SECTION.
    METHODS run REDEFINITION.
    METHODS greet IMPORTING iv_name TYPE string.
    CLASS-METHODS create RETURNING VALUE(ro_obj) TYPE REF TO zcl_derived.
  PRIVATE SECTION.
    DATA mv_count TYPE i.
ENDCLASS.
CLASS zcl_derived IMPLEMENTATION.
  METHOD run.
    super->run( ).
    zcl_logger=>log_message( iv_text = 'run' ).
  ENDMETHOD.
  METHOD greet.
    CALL FUNCTION 'Z_SEND_MAIL' EXPORTING iv_text = iv_name.
    CALL FUNCTION lv_dynamic.
  ENDMETHOD.
  METHOD create.
    CREATE OBJECT ro_obj.
  ENDMETHOD.
  METHOD zif_greeter~hello.
  ENDMETHOD.
ENDCLASS.
";

const LOGGER_CLASS: &str = "\
CLASS zcl_logger DEFINITION PUBLIC.
  PUBLIC SECTION.
    CLASS-METHODS log_message IMPORTING iv_text TYPE string.
ENDCLASS.
CLASS zcl_logger IMPLEMENTATION.
  METHOD log_message.
  ENDMETHOD.
ENDCLASS.
";

const INTERFACE: &str = "\
INTERFACE zif_greeter PUBLIC.
  METHODS hello.
ENDINTERFACE.
";

const FUNCTION_MODULE: &str = "\
FUNCTION z_send_mail.
  DATA lv_text TYPE string.
  PERFORM log_it.
ENDFUNCTION.
";

const REPORT: &str = "\
REPORT zdemo.
INCLUDE zdemo_top.
DATA gv_total TYPE i.
FORM log_it.
  WRITE 'logged'.
  CALL FUNCTION 'Z_SEND_MAIL'.
ENDFORM.
START-OF-SELECTION.
  PERFORM log_it.
";

fn extract(path: &str, source: &str) -> ExtractionResult {
    let result = AbapExtractor.extract(path, source);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    result
}

fn find<'a>(result: &'a ExtractionResult, kind: NodeKind, name: &str) -> &'a Node {
    result
        .nodes
        .iter()
        .find(|n| n.kind == kind && n.name == name)
        .unwrap_or_else(|| {
            let names: Vec<_> = result
                .nodes
                .iter()
                .map(|n| format!("{:?} {}", n.kind, n.name))
                .collect();
            panic!("no {kind:?} named {name}: {names:?}")
        })
}

fn call_names(result: &ExtractionResult) -> Vec<&str> {
    result
        .unresolved_refs
        .iter()
        .filter(|r| r.reference_kind == EdgeKind::Calls)
        .map(|r| r.reference_name.as_str())
        .collect()
}

#[test]
fn abap_files_are_handled_by_extension() {
    assert!(AbapExtractor.extensions().contains(&"abap"));
    assert_eq!(AbapExtractor.language_name(), "ABAP");
}

#[test]
fn a_class_definition_and_implementation_are_extracted() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let class = find(&result, NodeKind::Class, "zcl_derived");
    assert_eq!(class.start_line, 0);
    assert!(class
        .signature
        .as_deref()
        .unwrap()
        .contains("INHERITING FROM"));
    find(&result, NodeKind::Impl, "zcl_derived");
    for method in ["run", "greet", "create"] {
        let node = find(&result, NodeKind::Method, method);
        assert_eq!(
            node.qualified_name,
            format!("src/zcl_derived.clas.abap::zcl_derived::{method}")
        );
    }
}

#[test]
fn the_superclass_is_an_extends_reference() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let class = find(&result, NodeKind::Class, "zcl_derived");
    assert!(result.unresolved_refs.iter().any(|r| {
        r.from_node_id == class.id
            && r.reference_kind == EdgeKind::Extends
            && r.reference_name == "zcl_base"
    }));
}

#[test]
fn class_attributes_are_fields_with_their_section_visibility() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let field = find(&result, NodeKind::Field, "mv_count");
    assert_eq!(field.visibility, Visibility::Private);
}

#[test]
fn method_declarations_in_a_class_are_not_duplicated() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let greets = result
        .nodes
        .iter()
        .filter(|n| n.name == "greet" && n.kind == NodeKind::Method)
        .count();
    assert_eq!(greets, 1, "only the implementation is a node");
}

#[test]
fn an_interface_method_implementation_is_named_after_the_method() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let hello = find(&result, NodeKind::Method, "hello");
    assert!(hello
        .signature
        .as_deref()
        .unwrap()
        .contains("zif_greeter~hello"));
}

#[test]
fn an_interface_and_its_methods_are_extracted() {
    let result = extract("src/zif_greeter.intf.abap", INTERFACE);
    find(&result, NodeKind::Interface, "zif_greeter");
    let hello = find(&result, NodeKind::Method, "hello");
    assert_eq!(
        hello.qualified_name,
        "src/zif_greeter.intf.abap::zif_greeter::hello"
    );
}

#[test]
fn method_and_function_calls_are_references() {
    let result = extract("src/zcl_derived.clas.abap", DERIVED_CLASS);
    let calls = call_names(&result);
    assert!(calls.contains(&"run"), "{calls:?}");
    assert!(calls.contains(&"log_message"), "{calls:?}");
    assert!(calls.contains(&"z_send_mail"), "{calls:?}");
    assert!(
        !calls.contains(&"lv_dynamic"),
        "a dynamic CALL FUNCTION names a variable: {calls:?}"
    );
}

#[test]
fn a_function_module_is_a_function() {
    let result = extract("src/zfg_mail.fugr.z_send_mail.abap", FUNCTION_MODULE);
    let function = find(&result, NodeKind::Function, "z_send_mail");
    assert!(
        !result.nodes.iter().any(|n| n.name == "lv_text"),
        "local variables are not indexed"
    );
    let perform = result
        .unresolved_refs
        .iter()
        .find(|r| r.reference_name == "log_it")
        .expect("PERFORM reference");
    assert_eq!(perform.from_node_id, function.id);
}

#[test]
fn a_report_its_include_and_its_forms_are_extracted() {
    let result = extract("src/zdemo.prog.abap", REPORT);
    find(&result, NodeKind::Module, "zdemo");
    find(&result, NodeKind::Include, "zdemo_top");
    assert!(result
        .unresolved_refs
        .iter()
        .any(|r| { r.reference_kind == EdgeKind::Uses && r.reference_name == "zdemo_top" }));
    let form = find(&result, NodeKind::Function, "log_it");
    assert_eq!((form.start_line, form.end_line), (3, 6));
    let call = result
        .unresolved_refs
        .iter()
        .find(|r| r.reference_name == "z_send_mail")
        .expect("CALL FUNCTION inside the form");
    assert_eq!(call.from_node_id, form.id, "the form is the caller");
    let perform = result
        .unresolved_refs
        .iter()
        .find(|r| r.reference_name == "log_it")
        .expect("PERFORM after the form");
    assert_ne!(perform.from_node_id, form.id);
}

#[test]
fn unparsable_statements_do_not_stop_extraction() {
    let source = "\
CLASS lcl_a DEFINITION.
  PUBLIC SECTION.
    INTERFACES zif_greeter.
    METHODS go.
ENDCLASS.
CLASS lcl_a IMPLEMENTATION.
  METHOD go.
    DATA(lv_text) = |Hello { sy-uname }|.
  ENDMETHOD.
ENDCLASS.
";
    let result = extract("src/zlocal.prog.abap", source);
    find(&result, NodeKind::Class, "lcl_a");
    find(&result, NodeKind::Method, "go");
}

async fn fixture() -> (TempDir, TokenSave) {
    let dir = TempDir::new().unwrap();
    let project = dir.path();
    let src = project.join("src");
    fs::create_dir_all(&src).unwrap();
    for (name, source) in [
        ("zcl_base.clas.abap", BASE_CLASS),
        ("zcl_derived.clas.abap", DERIVED_CLASS),
        ("zcl_logger.clas.abap", LOGGER_CLASS),
        ("zif_greeter.intf.abap", INTERFACE),
        ("zfg_mail.fugr.z_send_mail.abap", FUNCTION_MODULE),
        ("zdemo.prog.abap", REPORT),
    ] {
        fs::write(src.join(name), source).unwrap();
    }
    let cg = TokenSave::init(project).await.unwrap();
    cg.index_all().await.unwrap();
    (dir, cg)
}

#[tokio::test]
async fn references_resolve_across_files_and_case() {
    let (_dir, cg) = fixture().await;
    let nodes = cg.get_all_nodes().await.unwrap();
    let edges = cg.get_all_edges().await.unwrap();
    let id_of = |kind: NodeKind, name: &str, file: &str| {
        nodes
            .iter()
            .find(|n| n.kind == kind && n.name == name && n.file_path.ends_with(file))
            .unwrap_or_else(|| panic!("{kind:?} {name} in {file}"))
            .id
            .clone()
    };
    let has_edge = |kind: EdgeKind, source: &str, target: &str| {
        edges
            .iter()
            .any(|e| e.kind == kind && e.source == source && e.target == target)
    };

    let derived = id_of(NodeKind::Class, "zcl_derived", "zcl_derived.clas.abap");
    let base = id_of(NodeKind::Class, "zcl_base", "zcl_base.clas.abap");
    assert!(
        has_edge(EdgeKind::Extends, &derived, &base),
        "INHERITING FROM ZCL_BASE resolves to zcl_base"
    );

    let greet = id_of(NodeKind::Method, "greet", "zcl_derived.clas.abap");
    let send_mail = id_of(
        NodeKind::Function,
        "z_send_mail",
        "zfg_mail.fugr.z_send_mail.abap",
    );
    assert!(
        has_edge(EdgeKind::Calls, &greet, &send_mail),
        "CALL FUNCTION 'Z_SEND_MAIL' resolves to the function module"
    );

    let run = id_of(NodeKind::Method, "run", "zcl_derived.clas.abap");
    let log_message = id_of(NodeKind::Method, "log_message", "zcl_logger.clas.abap");
    assert!(
        has_edge(EdgeKind::Calls, &run, &log_message),
        "zcl_logger=>log_message( ) resolves to the static method"
    );

    let log_it = id_of(NodeKind::Function, "log_it", "zdemo.prog.abap");
    assert!(
        has_edge(EdgeKind::Calls, &send_mail, &log_it),
        "PERFORM log_it resolves to the form"
    );
}
