#![cfg(feature = "lang-php")]

use tokensave_core::config;
use tokensave_core::extraction::{LanguageRegistry, PhpExtractor};
use tokensave_core::project_manifest::resolve_extractor;
use tokensave_core::resolution::{ReferenceResolver, TouchedNode, TouchedSet};
use tokensave_core::types::{EdgeKind, ExtractionResult};

fn extract(path: &str, source: &str) -> ExtractionResult {
    LanguageRegistry::new()
        .extractor_for_language("Smarty")
        .expect("Smarty registered")
        .extract(path, source)
}

#[test]
fn tpl_is_opt_in_even_with_php_enabled() {
    let registry = LanguageRegistry::new();
    assert!(registry.extractor_for_file("_helpers.tpl").is_none());
    let dir = tempfile::tempdir().expect("temp project");
    let mut settings = config::load_config(dir.path()).expect("default config");
    settings
        .language_aliases
        .insert(".tpl".into(), "smarty".into());
    config::save_config(dir.path(), &settings).expect("save alias");
    let selected = resolve_extractor(&registry, dir.path(), "templates/page.tpl")
        .expect("alias selects Smarty");
    assert_eq!(selected.language_name(), "Smarty");
    assert_eq!(
        selected
            .extract("page.tpl", "{$cart->total()}")
            .unresolved_refs
            .len(),
        1
    );
}

#[test]
fn dependencies_and_calls_resolve_across_real_files() {
    let page = extract("templates/page.tpl", "{extends file='layout.tpl'}\n{include title='}' file = \"partials/header.tpl\"}\n🍎 {$cart->getTotal()|format_price} {Cart::currency()} {badge id=$id}");
    let layout = extract("templates/layout.tpl", "");
    let header = extract("templates/partials/header.tpl", "");
    let php = PhpExtractor::extract_php("Cart.php", "<?php class Cart { function getTotal() {} static function currency() {} } function smarty_function_badge() {} function smarty_modifier_format_price() {}");
    let nodes = [page.nodes, layout.nodes, header.nodes, php.nodes].concat();
    let resolver = ReferenceResolver::from_nodes(&nodes);
    let mut touched = TouchedSet::new();
    touched.touch_nodes([&TouchedNode::from(&nodes[2])]);
    assert!(touched.needs_resolve(
        "templates/page.tpl",
        &page.unresolved_refs[1].reference_name
    ));
    assert_eq!(page.unresolved_refs.len(), 6);
    for (reference, name) in page.unresolved_refs.iter().zip([
        "templates/layout.tpl",
        "templates/partials/header.tpl",
        "getTotal",
        "smarty_modifier_format_price",
        "currency",
        "smarty_function_badge",
    ]) {
        assert_eq!(reference.from_node_id, nodes[0].id);
        let target = resolver
            .resolve_one(reference)
            .unwrap_or_else(|| panic!("missing {name}"));
        assert!(nodes
            .iter()
            .any(|n| n.id == target.target_node_id && n.name == name));
    }
    assert_eq!(page.unresolved_refs[0].reference_kind, EdgeKind::Uses);
    assert_eq!(page.unresolved_refs[2].reference_kind, EdgeKind::Calls);
    assert_eq!(
        (page.unresolved_refs[2].line, page.unresolved_refs[2].column),
        (2, 13)
    );
}

#[test]
fn ignores_non_code_dynamic_paths_and_malformed_input() {
    let page = extract(
        "page.tpl",
        r#"
    $cart->fake() {* {badge} *} {literal}{$x->fake()}{/literal}
    {include file=$path} {extends file="base/$name.tpl"} {include file='../escape.tpl'}
    {if $x || $y}{assign var="x" value="|foo $cart->fake()"}{/if}
    {{ .Values }} {{badge}} {$dynamic::fake()} {$cart->unfinished(
    "#,
    );
    assert!(
        page.unresolved_refs.is_empty(),
        "{:?}",
        page.unresolved_refs
    );
}

#[test]
fn missing_template_does_not_bind_to_a_php_symbol() {
    let page = extract("page.tpl", "{include file='missing.tpl'}");
    let php = PhpExtractor::extract_php("other.php", "<?php function tpl() {}");
    assert_eq!(page.unresolved_refs.len(), 1);
    assert!(ReferenceResolver::from_nodes(&php.nodes)
        .resolve_one(&page.unresolved_refs[0])
        .is_none());
}

#[tokio::test]
async fn indexing_and_sync_link_the_template_to_php_and_a_late_include() {
    use std::fs;

    use tokensave_core::cpu::CpuUsage;
    use tokensave_core::tokensave::TokenSave;

    let dir = tempfile::tempdir().expect("temporary project");
    let root = dir.path();
    fs::write(
        root.join("page.tpl"),
        "{include file='header.tpl'}\n{$cart->getTotal()}",
    )
    .expect("template");
    fs::write(
        root.join("Cart.php"),
        "<?php class Cart { public function getTotal() {return 1;} }",
    )
    .expect("PHP");
    let project = TokenSave::init_with_cpu_usage(root, Some(CpuUsage::Low))
        .await
        .expect("project");
    let mut settings = config::load_config(root).expect("project config");
    settings
        .language_aliases
        .insert(".tpl".into(), "smarty".into());
    config::save_config(root, &settings).expect("save alias");
    project.index_all().await.expect("index");
    let nodes = project.get_all_nodes().await.expect("read graph");
    let page = nodes
        .iter()
        .find(|n| n.name == "page.tpl")
        .expect("indexed template");
    let method = nodes
        .iter()
        .find(|n| n.name == "getTotal")
        .expect("indexed PHP method");
    let edges = project.get_all_edges().await.expect("read calls");
    assert!(edges
        .iter()
        .any(|e| e.source == page.id && e.target == method.id && e.kind == EdgeKind::Calls));
    fs::write(root.join("header.tpl"), "<header/>").expect("add missing include");
    project.sync().await.expect("sync");
    let nodes = project.get_all_nodes().await.expect("read updated graph");
    let header = nodes
        .iter()
        .find(|n| n.name == "header.tpl")
        .expect("indexed include");
    let edges = project.get_all_edges().await.expect("read dependencies");
    assert!(edges
        .iter()
        .any(|e| e.source == page.id && e.target == header.id && e.kind == EdgeKind::Uses));
}

#[test]
fn nested_templates_preserve_locations_and_normalize_paths() {
    let graph = extract(
        "templates/pages/show.tpl",
        "{include\n file='../header.tpl'}\n{if $allowed}{Cart :: currency()}{/if}",
    );
    let refs = graph.unresolved_refs;
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0].reference_name, "smarty:file:templates/header.tpl");
    assert_eq!((refs[0].line, refs[0].column), (1, 7));
    assert_eq!(refs[1].reference_name, "Cart::currency");
    assert_eq!(refs[1].line, 2);
}
