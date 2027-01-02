/// Tree-sitter based Rust source code extractor.
///
/// Parses Rust source files and emits nodes and edges for the code graph.
use std::collections::{HashMap, HashSet};
use std::mem;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tree_sitter::{Node as TsNode, Parser, Range, Tree};

use crate::extraction::complexity::{count_complexity, RUST_COMPLEXITY};
use crate::extraction::rust_calls;
use crate::types::{
    generate_node_id, Edge, EdgeKind, ExtractionResult, Node, NodeKind, UnresolvedRef, Visibility,
};

/// Maximum nesting depth when re-parsing item-position macro invocations.
const MAX_MACRO_ITEM_DEPTH: usize = 8;

/// Rust keywords that can introduce a module-, impl-, or trait-level item.
const RUST_ITEM_KEYWORDS: &[&str] = &[
    "fn", "struct", "enum", "trait", "impl", "use", "const", "static", "type", "mod",
];

/// The node kind of `self`.
const SELF_KIND: &str = "self";

/// The macro that evaluates a configuration condition.
const CFG_MACRO: &str = "cfg";

/// What combines configuration conditions.
const CONDITION_NAMES: [&str; 3] = ["all", "any", "not"];

/// Extracts code graph nodes and edges from Rust source files using tree-sitter.
pub struct RustExtractor;

/// Extracts Rattle code using the Rust-compatible parts of its syntax tree.
#[cfg(feature = "lang-rattle")]
pub struct RattleExtractor;

/// Internal state used during AST traversal.
struct ExtractionState {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    unresolved_refs: Vec<UnresolvedRef>,
    errors: Vec<String>,
    imports: HashMap<String, String>,
    declaration_ids: HashSet<String>,
    /// Stack of (name, `node_id`) for building qualified names and parent edges.
    node_stack: Vec<(String, String)>,
    file_path: String,
    source: Vec<u8>,
    timestamp: u64,
    /// Whether item-position macro invocations should be re-parsed as Rust items.
    expand_item_macros: bool,
    /// Current nesting depth while re-parsing item-position macro invocations.
    macro_depth: usize,
    /// Lazily initialized parser reused across item-position macro invocations.
    macro_parser: Option<Parser>,
}

impl ExtractionState {
    fn new(file_path: &str, source: &str, expand_item_macros: bool) -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            nodes: Vec::new(),
            edges: Vec::new(),
            unresolved_refs: Vec::new(),
            errors: Vec::new(),
            imports: HashMap::new(),
            declaration_ids: HashSet::new(),
            node_stack: Vec::new(),
            file_path: file_path.to_string(),
            source: source.as_bytes().to_vec(),
            timestamp,
            expand_item_macros,
            macro_depth: 0,
            macro_parser: None,
        }
    }

    /// Multiple impls or methods can share a line and name. Preserve the
    /// usual ID except where it would overwrite an earlier declaration.
    fn declaration_id(&mut self, kind: &NodeKind, name: &str, line: u32, column: u32) -> String {
        let id = generate_node_id(&self.file_path, kind, name, line);
        if self.declaration_ids.insert(id.clone()) {
            id
        } else {
            generate_node_id(&self.file_path, kind, &format!("{name}@{column}"), line)
        }
    }

    /// Imports apply throughout a block, including before the declaration.
    fn imports_in(&self, node: TsNode<'_>) -> HashMap<String, String> {
        let mut imports = HashMap::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() == "use_declaration" {
                if let Some(tree) = child.child_by_field_name("argument") {
                    let text = self.node_text(tree);
                    if text == "super::*" {
                        for (name, path) in &self.imports {
                            imports.entry(name.clone()).or_insert_with(|| path.clone());
                        }
                    } else {
                        imports.extend(use_bindings(&text));
                    }
                }
            }
        }
        imports
    }

    fn expand_owner(&self, path: String) -> String {
        let (root, rest) = path.split_once("::").unwrap_or((&path, ""));
        let Some(import) = self.imports.get(root) else {
            return path;
        };
        if rest.is_empty() {
            import.clone()
        } else {
            format!("{import}::{rest}")
        }
    }

    /// Returns the current qualified name prefix from the node stack.
    ///
    /// The file root is pushed onto `node_stack` as the first frame when
    /// extraction begins, so iterating the stack already yields the file
    /// path as the leading segment — prepending `self.file_path` here was
    /// a leftover that duplicated the prefix (`<file>::<file>::Type::method`).
    fn qualified_prefix(&self) -> String {
        self.node_stack
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join("::")
    }

    /// Returns the current parent node ID, or None if at file root level.
    fn parent_node_id(&self) -> Option<&str> {
        self.node_stack.last().map(|(_, id)| id.as_str())
    }

    /// Gets the text of a tree-sitter node from the source.
    fn node_text(&self, node: TsNode<'_>) -> String {
        node.utf8_text(&self.source)
            .unwrap_or("<invalid utf8>")
            .to_string()
    }
}

impl RustExtractor {
    /// Extract code graph nodes and edges from a Rust source file.
    ///
    /// `file_path` is used for qualified names and node IDs (not for I/O).
    /// `source` is the Rust source code to parse.
    pub fn extract(file_path: &str, source: &str) -> ExtractionResult {
        Self::extract_with_grammar(file_path, source, "rust")
    }

    fn extract_with_grammar(file_path: &str, source: &str, grammar: &str) -> ExtractionResult {
        let start = Instant::now();
        let mut state = ExtractionState::new(file_path, source, grammar == "rust");

        let tree = match Self::parse_source(source, grammar) {
            Ok(tree) => tree,
            Err(msg) => {
                state.errors.push(msg);
                return Self::build_result(state, start);
            }
        };

        // Create the File root node.
        let file_node = Node {
            id: generate_node_id(file_path, &NodeKind::File, file_path, 0),
            kind: NodeKind::File,
            name: file_path.to_string(),
            qualified_name: file_path.to_string(),
            file_path: file_path.to_string(),
            start_line: 0,
            attrs_start_line: 0,
            end_line: source.lines().count().saturating_sub(1) as u32,
            start_column: 0,
            end_column: 0,
            signature: None,
            docstring: None,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        let file_node_id = file_node.id.clone();
        state.nodes.push(file_node);
        state.node_stack.push((file_path.to_string(), file_node_id));

        // Walk the AST.
        let root = tree.root_node();
        Self::visit_children(&mut state, root);
        qualify_impl_self_types(&mut state);

        state.node_stack.pop();

        Self::build_result(state, start)
    }

    /// Parse source code into a tree-sitter AST.
    fn parse_source(source: &str, grammar: &str) -> Result<Tree, String> {
        let mut parser = Parser::new();
        let language = crate::extraction::ts_provider::language(grammar);
        parser
            .set_language(&language)
            .map_err(|e| format!("failed to load {grammar} grammar: {e}"))?;
        parser
            .parse(source, None)
            .ok_or_else(|| "tree-sitter parse returned None".to_string())
    }

    /// Visit all named children of a node.
    fn visit_children(state: &mut ExtractionState, node: TsNode<'_>) {
        let module = node.kind() == "source_file"
            || node
                .parent()
                .is_some_and(|parent| parent.kind() == "mod_item");
        let outer = module.then(|| {
            let imports = state.imports_in(node);
            mem::replace(&mut state.imports, imports)
        });
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                Self::visit_node(state, child);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        if let Some(imports) = outer {
            state.imports = imports;
        }
    }

    /// Visit a single AST node, dispatching on its type.
    fn visit_node(state: &mut ExtractionState, node: TsNode<'_>) {
        match node.kind() {
            "function_item" | "function_signature_item" => Self::visit_function(state, node),
            "struct_item" => Self::visit_struct(state, node),
            "enum_item" => Self::visit_enum(state, node),
            "trait_item" => Self::visit_trait(state, node),
            "impl_item" => Self::visit_impl(state, node),
            "use_declaration" => Self::visit_use(state, node),
            "const_item" => Self::visit_const(state, node),
            "static_item" => Self::visit_static(state, node),
            "type_item" => Self::visit_type_alias(state, node),
            "mod_item" => Self::visit_module(state, node),
            // Macro definitions hold pattern/expansion templates, never live items.
            "macro_definition" => {}
            "macro_invocation" => Self::visit_macro_invocation(state, node),
            _ => {
                // For other node types, recurse into children to find nested items.
                Self::visit_children(state, node);
            }
        }
    }

    /// Extract a function or free function node.
    fn visit_function(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let is_inside_impl = state
            .node_stack
            .iter()
            .any(|(_, id)| id.starts_with("impl:"));
        let is_inside_trait = state
            .node_stack
            .iter()
            .any(|(_, id)| id.starts_with("trait:"));
        let kind = if is_inside_impl || is_inside_trait {
            NodeKind::Method
        } else {
            NodeKind::Function
        };
        let visibility = Self::extract_visibility(node, state);
        let signature = Some(Self::extract_function_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let is_async = Self::detect_async(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.declaration_id(&kind, &name, start_line, start_column);
        let metrics = count_complexity(node, &RUST_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async,
            branches: metrics.branches,
            loops: metrics.loops,
            returns: metrics.returns,
            max_nesting: metrics.max_nesting,
            unsafe_blocks: metrics.unsafe_blocks,
            unchecked_calls: metrics.unchecked_calls,
            assertions: metrics.assertions,
            cognitive_complexity: metrics.cognitive_complexity,
            distinct_operators: metrics.distinct_operators,
            distinct_operands: metrics.distinct_operands,
            total_operators: metrics.total_operators,
            total_operands: metrics.total_operands,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        let self_type = Self::enclosing_impl_type(state);
        let mut variables = Self::collect_var_types(state, node, self_type.as_deref());
        Self::extract_call_sites(state, node, &id, &mut variables);

        // Extract attribute annotations (e.g. #[test], #[inline]).
        Self::extract_annotations_from_modifiers(state, node, &id);

        // Emit TypeOf refs for parameter types and Returns refs for the return
        // type. Lets refactoring tools cluster items "anchored on T" without
        // walking source again.
        if let Some(params) = node.child_by_field_name("parameters") {
            let mut cursor = params.walk();
            if cursor.goto_first_child() {
                loop {
                    let child = cursor.node();
                    if let Some(ty) = child.child_by_field_name("type") {
                        Self::emit_type_refs(state, ty, &id, EdgeKind::TypeOf);
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
        if let Some(ret) = node.child_by_field_name("return_type") {
            Self::emit_type_refs(state, ret, &id, EdgeKind::Returns);
        }
    }

    /// Extract a struct node and its fields.
    fn visit_struct(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_visibility(node, state);
        let signature = Some(Self::extract_struct_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.declaration_id(&NodeKind::Struct, &name, start_line, start_column);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Struct,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Check for derive macros on preceding attribute items.
        Self::extract_derive_macros(state, node, &id);

        // Extract attribute annotations (e.g. #[cfg(...), #[allow(...)]).
        Self::extract_annotations_from_modifiers(state, node, &id);

        // Extract fields.
        state.node_stack.push((name, id.clone()));
        Self::extract_fields(state, node);
        state.node_stack.pop();
    }

    /// Extract an enum node and its variants.
    fn visit_enum(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_visibility(node, state);
        let docstring = Self::extract_docstring(state, node);
        let text = state.node_text(node);
        let signature = Some(text.lines().next().unwrap_or("").to_string());
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.declaration_id(&NodeKind::Enum, &name, start_line, start_column);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Enum,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Check for derive macros on preceding attribute items.
        Self::extract_derive_macros(state, node, &id);

        // Extract attribute annotations (e.g. #[repr(C)]).
        Self::extract_annotations_from_modifiers(state, node, &id);

        // Extract enum variants.
        state.node_stack.push((name, id.clone()));
        Self::extract_enum_variants(state, node);
        state.node_stack.pop();
    }

    /// Extract a trait node and its methods.
    fn visit_trait(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_visibility(node, state);
        let docstring = Self::extract_docstring(state, node);
        let signature = Some(format!("trait {name}"));
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.declaration_id(&NodeKind::Trait, &name, start_line, start_column);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Trait,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Extract attribute annotations.
        Self::extract_annotations_from_modifiers(state, node, &id);

        // Supertrait bounds (`trait Leaf: Middle + Base`) — emit one
        // unresolved `Extends` ref per bound so the resolver can hook them
        // up to the corresponding trait nodes. Each bound is a
        // `type_identifier` reachable through the `bounds: trait_bounds`
        // field, possibly wrapped in `higher_ranked_trait_bound`. We pull
        // the right-most identifier from each bound to ignore lifetime
        // params (`'a`) and generic args.
        if let Some(bounds) = node.child_by_field_name("bounds") {
            let mut cursor = bounds.walk();
            for child in bounds.children(&mut cursor) {
                let kind = child.kind();
                if kind == "," || kind == ":" || kind == "+" {
                    continue;
                }
                if let Some(bound_name) = Self::extract_trait_bound_name(state, child) {
                    state.unresolved_refs.push(UnresolvedRef {
                        from_node_id: id.clone(),
                        reference_name: bound_name,
                        reference_kind: EdgeKind::Extends,
                        line: child.start_position().row as u32,
                        column: child.start_position().column as u32,
                        file_path: state.file_path.clone(),
                    });
                }
            }
        }

        // Visit trait body: methods inside become Method nodes.
        state.node_stack.push((name, id));
        if let Some(body) = node.child_by_field_name("body") {
            Self::visit_children(state, body);
        }
        state.node_stack.pop();
    }

    /// Extract the trait identifier from a single bound node. Returns
    /// `None` for lifetime params or anything that isn't a named trait.
    fn extract_trait_bound_name(state: &ExtractionState, bound: TsNode<'_>) -> Option<String> {
        match bound.kind() {
            "type_identifier" => Some(state.node_text(bound)),
            // `Module::Trait` or `Trait<Generics>` — take the right-most
            // identifier so we ignore module paths and generic args.
            "scoped_type_identifier" | "generic_type" => {
                let mut cursor = bound.walk();
                let mut name = None;
                for c in bound.children(&mut cursor) {
                    if c.kind() == "type_identifier" {
                        name = Some(state.node_text(c));
                    }
                }
                name
            }
            // `for<'a> Trait` shape.
            "higher_ranked_trait_bound" => bound
                .child_by_field_name("type")
                .and_then(|inner| Self::extract_trait_bound_name(state, inner)),
            _ => None,
        }
    }

    /// Extract an impl block node and its methods.
    fn visit_impl(state: &mut ExtractionState, node: TsNode<'_>) {
        let type_name =
            Self::extract_impl_type_name(state, node).unwrap_or_else(|| "<unknown>".to_string());
        let trait_name = Self::extract_impl_trait_name(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), type_name);
        let id = state.declaration_id(&NodeKind::Impl, &type_name, start_line, start_column);

        let signature = if let Some(ref trait_n) = trait_name {
            Some(format!("impl {trait_n} for {type_name}"))
        } else {
            Some(format!("impl {type_name}"))
        };

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Impl,
            name: type_name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature,
            docstring: None,
            visibility: Visibility::Private,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // If this is a trait impl, create an Implements edge/ref.
        if let Some(ref trait_n) = trait_name {
            state.unresolved_refs.push(UnresolvedRef {
                from_node_id: id.clone(),
                reference_name: trait_n.clone(),
                reference_kind: EdgeKind::Implements,
                line: start_line,
                column: start_column,
                file_path: state.file_path.clone(),
            });
        }

        // Link the impl block to the type it adds to, so a struct, enum or
        // union reaches its methods through the resolver's import-aware
        // lookup rather than by name alone (tokensave-cli#1234).
        if let Some(self_type) = impl_self_type_name(&type_name) {
            state.unresolved_refs.push(UnresolvedRef {
                from_node_id: id.clone(),
                reference_name: self_type.to_string(),
                reference_kind: EdgeKind::Reopens,
                line: start_line,
                column: start_column,
                file_path: state.file_path.clone(),
            });
        }

        // Extract attribute annotations.
        Self::extract_annotations_from_modifiers(state, node, &id);

        // Visit impl body: functions become Method nodes.
        state.node_stack.push((type_name, id));
        if let Some(body) = node.child_by_field_name("body") {
            Self::visit_children(state, body);
        }
        state.node_stack.pop();
    }

    /// Extract a use declaration node.
    fn visit_use(state: &mut ExtractionState, node: TsNode<'_>) {
        let text = state.node_text(node);
        // Strip the `use ` prefix and trailing `;`.
        let path = text
            .trim()
            .strip_prefix("use ")
            .unwrap_or(&text)
            .trim_end_matches(';')
            .trim()
            .to_string();
        let visibility = Self::extract_visibility(node, state);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), path);
        let id = generate_node_id(&state.file_path, &NodeKind::Use, &path, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Use,
            name: path.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature: Some(text.trim().to_string()),
            docstring: None,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Unresolved Uses reference.
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id: id,
            reference_name: path,
            reference_kind: EdgeKind::Uses,
            line: start_line,
            column: start_column,
            file_path: state.file_path.clone(),
        });
    }

    /// Extract a const item node.
    fn visit_const(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_visibility(node, state);
        let docstring = Self::extract_docstring(state, node);
        let text = state.node_text(node);
        let signature = Some(text.lines().next().unwrap_or("").to_string());
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Const, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Const,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Extract a static item node.
    fn visit_static(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_visibility(node, state);
        let docstring = Self::extract_docstring(state, node);
        let text = state.node_text(node);
        let signature = Some(text.lines().next().unwrap_or("").to_string());
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Static, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Static,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Extract a type alias node.
    fn visit_type_alias(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_visibility(node, state);
        let docstring = Self::extract_docstring(state, node);
        let text = state.node_text(node);
        let signature = Some(text.trim().to_string());
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.declaration_id(&NodeKind::TypeAlias, &name, start_line, start_column);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::TypeAlias,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Extract a module item node.
    fn visit_module(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_visibility(node, state);
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.declaration_id(&NodeKind::Module, &name, start_line, start_column);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Module,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature: Some(format!("mod {name}")),
            docstring,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Extract attribute annotations (e.g. #[cfg(test)]).
        Self::extract_annotations_from_modifiers(state, node, &id);

        // Visit the module body.
        state.node_stack.push((name, id));
        if let Some(body) = node.child_by_field_name("body") {
            Self::visit_children(state, body);
        }
        state.node_stack.pop();
    }

    /// Record a macro invocation as an unresolved call reference and, for
    /// item-position Rust macros whose body parses cleanly as Rust items (or
    /// `cfg_if!`-style conditional item branches), extract those items with
    /// their original file coordinates.
    fn visit_macro_invocation(state: &mut ExtractionState, node: TsNode<'_>) {
        let macro_name = node.child_by_field_name("macro").map_or_else(
            || {
                // Fallback: first named child is typically the macro name.
                let text = state.node_text(node);
                text.split('!').next().unwrap_or("").trim().to_string()
            },
            |n| state.node_text(n),
        );
        let start_line = node.start_position().row as u32;
        let start_column = node.start_position().column as u32;

        if let Some(parent_id) = state.parent_node_id() {
            state.unresolved_refs.push(UnresolvedRef {
                from_node_id: parent_id.to_string(),
                reference_name: rust_calls::encode_macro(&macro_name),
                reference_kind: EdgeKind::Calls,
                line: start_line,
                column: start_column,
                file_path: state.file_path.clone(),
            });
        }

        if !state.expand_item_macros
            || state.macro_depth >= MAX_MACRO_ITEM_DEPTH
            || !is_item_macro_position(node)
        {
            return;
        }
        let Some(token_tree) = find_token_tree(node) else {
            return;
        };
        if let Some(branches) = cfg_if_branch_ranges(token_tree, &state.source) {
            for branch in branches {
                Self::parse_and_visit_macro_range(state, branch);
            }
        } else if let Some(inner) = token_tree_inner_range(token_tree) {
            Self::parse_and_visit_macro_range(state, inner);
        }
    }

    /// Re-parse `range` within `state.source` as Rust items so tree-sitter
    /// preserves original byte offsets, line numbers, and columns.
    fn parse_and_visit_macro_range(state: &mut ExtractionState, range: Range) {
        let Some(slice) = state.source.get(range.start_byte..range.end_byte) else {
            return;
        };
        if !may_contain_rust_item(slice) {
            return;
        }
        if state.macro_parser.is_none() {
            let mut parser = Parser::new();
            let language = crate::extraction::ts_provider::language("rust");
            if parser.set_language(&language).is_err() {
                return;
            }
            state.macro_parser = Some(parser);
        }
        let Some(parser) = state.macro_parser.as_mut() else {
            return;
        };
        if parser.set_included_ranges(&[range]).is_err() {
            return;
        }
        let Some(tree) = parser.parse(&state.source, None) else {
            return;
        };
        let root = tree.root_node();
        if root.has_error() || root.named_child_count() == 0 || !all_valid_macro_root_children(root)
        {
            return;
        }
        state.macro_depth += 1;
        Self::visit_children(state, root);
        state.macro_depth -= 1;
    }

    // ----------------------------
    // Helper extraction methods
    // ----------------------------

    /// Extract the name of a node by looking for a "name" field child.
    fn extract_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        node.child_by_field_name("name").map(|n| state.node_text(n))
    }

    /// Extract the type name from an `impl_item` (the "type" field).
    fn extract_impl_type_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        node.child_by_field_name("type").map(|n| state.node_text(n))
    }

    /// Extract the trait name from an `impl_item`, if it is a trait impl.
    ///
    /// For `impl Trait for Type`, tree-sitter gives us a "trait" field.
    fn extract_impl_trait_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        node.child_by_field_name("trait")
            .map(|n| state.node_text(n))
    }

    /// Extract visibility from a node.
    fn extract_visibility(node: TsNode<'_>, state: &ExtractionState) -> Visibility {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "visibility_modifier" {
                    let text = state.node_text(child);
                    return match text.as_str() {
                        "pub" => Visibility::Pub,
                        s if s.contains("crate") => Visibility::PubCrate,
                        s if s.contains("super") => Visibility::PubSuper,
                        _ => Visibility::Pub,
                    };
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        Visibility::Private
    }

    /// Extract the function signature (everything from `fn` up to the body `{`).
    fn extract_function_signature(state: &ExtractionState, node: TsNode<'_>) -> String {
        let text = state.node_text(node);
        // Rattle contracts can have their own braces before the function body.
        if let Some(contract) = node.child_by_field_name("contract") {
            return text[..contract.start_byte() - node.start_byte()]
                .trim()
                .to_string();
        }
        // Find the opening brace and take everything before it.
        if let Some(brace_pos) = text.find('{') {
            text[..brace_pos].trim().to_string()
        } else {
            // For trait method declarations without a body (ending with `;`).
            text.trim_end_matches(';').trim().to_string()
        }
    }

    /// Extract the struct signature (the header line).
    fn extract_struct_signature(state: &ExtractionState, node: TsNode<'_>) -> String {
        let text = state.node_text(node);
        // Take the first line, or up to the opening brace.
        if let Some(brace_pos) = text.find('{') {
            text[..brace_pos].trim().to_string()
        } else {
            text.lines().next().unwrap_or("").trim().to_string()
        }
    }

    /// Extract docstrings from preceding comment nodes.
    fn extract_docstring(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let mut comments = Vec::new();
        let mut current = node.prev_named_sibling();
        while let Some(sibling) = current {
            match sibling.kind() {
                "line_comment" | "block_comment" => {
                    let text = state.node_text(sibling);
                    comments.push(text);
                    current = sibling.prev_named_sibling();
                }
                "attribute_item" => {
                    // Skip attributes (like #[derive(...)]) that sit between doc
                    // comments and the item.
                    current = sibling.prev_named_sibling();
                }
                _ => break,
            }
        }
        if comments.is_empty() {
            return None;
        }
        // Comments are collected in reverse order (closest first).
        comments.reverse();
        let cleaned: Vec<String> = comments.iter().map(|c| Self::clean_comment(c)).collect();
        let result = cleaned.join("\n").trim().to_string();
        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }

    /// Strip comment markers from a single comment text.
    fn clean_comment(comment: &str) -> String {
        let trimmed = comment.trim();
        if let Some(stripped) = trimmed.strip_prefix("///") {
            stripped.strip_prefix(' ').unwrap_or(stripped).to_string()
        } else if let Some(stripped) = trimmed.strip_prefix("//!") {
            stripped.strip_prefix(' ').unwrap_or(stripped).to_string()
        } else if let Some(stripped) = trimmed.strip_prefix("//") {
            stripped.strip_prefix(' ').unwrap_or(stripped).to_string()
        } else if trimmed.starts_with("/*") && trimmed.ends_with("*/") {
            // Block comment: strip /* and */ and clean each line.
            let inner = &trimmed[2..trimmed.len() - 2];
            inner
                .lines()
                .map(|line| {
                    let l = line.trim();
                    l.strip_prefix("* ")
                        .or_else(|| l.strip_prefix('*'))
                        .unwrap_or(l)
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string()
        } else {
            trimmed.to_string()
        }
    }

    /// Detect if a function is async.
    fn detect_async(state: &ExtractionState, node: TsNode<'_>) -> bool {
        let text = state.node_text(node);
        let trimmed = text.trim_start();
        trimmed.starts_with("async ")
            || trimmed.starts_with("pub async ")
            || trimmed.starts_with("pub(crate) async ")
            || trimmed.starts_with("pub(super) async ")
    }

    /// Extract fields from a struct's `field_declaration_list`.
    fn extract_fields(state: &mut ExtractionState, struct_node: TsNode<'_>) {
        if let Some(body) = struct_node.child_by_field_name("body") {
            let mut cursor = body.walk();
            if cursor.goto_first_child() {
                loop {
                    let child = cursor.node();
                    if child.kind() == "field_declaration" {
                        Self::extract_single_field(state, child);
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
    }

    /// Extract a single `field_declaration` node.
    fn extract_single_field(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_visibility(node, state);
        let text = state.node_text(node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Field, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Field,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature: Some(text.trim().trim_end_matches(',').trim().to_string()),
            docstring: None,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent (the struct).
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Emit TypeOf refs for the field's declared type.
        if let Some(type_node) = node.child_by_field_name("type") {
            Self::emit_type_refs(state, type_node, &id, EdgeKind::TypeOf);
        }
    }

    /// Extract enum variants from the enum body.
    fn extract_enum_variants(state: &mut ExtractionState, enum_node: TsNode<'_>) {
        if let Some(body) = enum_node.child_by_field_name("body") {
            let mut cursor = body.walk();
            if cursor.goto_first_child() {
                loop {
                    let child = cursor.node();
                    if child.kind() == "enum_variant" {
                        Self::extract_single_variant(state, child);
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
    }

    /// Extract a single enum variant.
    fn extract_single_variant(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let text = state.node_text(node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::EnumVariant, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::EnumVariant,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature: Some(text.trim().trim_end_matches(',').to_string()),
            docstring: None,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent (the enum).
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Recursively find `call_expression` nodes inside a given node and create
    /// unresolved Calls references.
    /// Type-method names that, in `let x = Type::ctor(...)`, let us infer the
    /// binding's type as `Type` (`new`/`from`/… return `Self`/the named type).
    const CONSTRUCTOR_NAMES: &'static [&'static str] = &[
        "new",
        "default",
        "with_capacity",
        "from",
        "try_from",
        "build",
        "create",
        "open",
        "init",
        "builder",
        "from_str",
    ];

    /// Returns the type name of the nearest enclosing `impl` block, used to
    /// resolve `self`/`Self` receivers to a concrete type.
    fn enclosing_impl_type(state: &ExtractionState) -> Option<String> {
        state
            .node_stack
            .iter()
            .rev()
            .find(|(_, id)| id.starts_with("impl:"))
            .map(|(name, _)| name.clone())
    }

    /// Normalizes a Rust type-expression text to a bare type name for
    /// `Type::method` matching: strips leading `&`/`&mut`/`mut`/lifetimes,
    /// generic arguments, retaining module paths. `&mut MermaidRenderer` ->
    /// `MermaidRenderer`, `std::vec::Vec<u8>` -> `std::vec::Vec`. Returns `None` for
    /// shapes that aren't a plain named type (tuples, slices, `dyn`, etc.).
    fn normalize_type_name(raw: &str) -> Option<String> {
        let mut s = raw.trim();
        loop {
            if let Some(r) = s.strip_prefix('&') {
                s = r.trim_start();
            } else if let Some(r) = s.strip_prefix("mut ") {
                s = r.trim_start();
            } else if s.starts_with('\'') {
                // lifetime token like `'a` — drop up to the next whitespace.
                let pos = s.find(char::is_whitespace)?;
                s = s[pos..].trim_start();
            } else {
                break;
            }
        }
        // `dyn Trait` / `impl Trait` aren't concrete named types we can match.
        if let Some(r) = s.strip_prefix("dyn ") {
            s = r.trim_start();
        }
        if s.starts_with("impl ") {
            return None;
        }
        if let Some(pos) = s.find('<') {
            s = s[..pos].trim_end();
        }
        let seg = s.rsplit("::").next().unwrap_or(s).trim();
        let first = seg.chars().next()?;
        if !first.is_alphabetic() && first != '_' {
            return None;
        }
        Some(s.to_string())
    }

    /// Extracts the bound identifier from a `let` pattern (`x` or `mut x`).
    fn binding_ident(state: &ExtractionState, pat: TsNode<'_>) -> Option<String> {
        match pat.kind() {
            "identifier" => Some(state.node_text(pat)),
            "mut_pattern" => pat
                .named_child(0)
                .filter(|c| c.kind() == "identifier")
                .map(|c| state.node_text(c)),
            _ => None,
        }
    }

    /// Best-effort type inference for a `let` RHS expression: a constructor
    /// call `Type::new(...)` or a struct literal `Type { .. }`. `Self::new(...)`
    /// resolves to `self_type`.
    fn infer_expr_type(
        state: &ExtractionState,
        value: TsNode<'_>,
        self_type: Option<&str>,
    ) -> Option<String> {
        match value.kind() {
            "call_expression" => {
                let func = value.child_by_field_name("function")?;
                if func.kind() != "scoped_identifier" {
                    return None;
                }
                let name = func
                    .child_by_field_name("name")
                    .map(|n| state.node_text(n))?;
                if !Self::CONSTRUCTOR_NAMES.contains(&name.as_str()) {
                    return None;
                }
                let path = func.child_by_field_name("path")?;
                let ty = Self::normalize_type_name(&state.node_text(path))?;
                if ty == "Self" {
                    self_type.map(str::to_string)
                } else {
                    Some(ty)
                }
            }
            "struct_expression" => {
                let name = value.child_by_field_name("name")?;
                Self::normalize_type_name(&state.node_text(name))
            }
            // `let x = &expr` / `let x = expr?` — peel one layer and retry.
            "reference_expression" | "try_expression" => value
                .named_child(0)
                .and_then(|inner| Self::infer_expr_type(state, inner, self_type)),
            _ => None,
        }
    }

    /// Seeds the local type table from typed parameters. `self`
    /// maps to the enclosing impl type.
    fn collect_var_types(
        state: &ExtractionState,
        fn_node: TsNode<'_>,
        self_type: Option<&str>,
    ) -> HashMap<String, String> {
        let mut map = HashMap::new();
        if let Some(t) = self_type {
            map.insert("self".to_string(), t.to_string());
        }
        if let Some(params) = fn_node.child_by_field_name("parameters") {
            let mut cursor = params.walk();
            if cursor.goto_first_child() {
                loop {
                    let p = cursor.node();
                    if p.kind() == "parameter" {
                        if let (Some(pat), Some(ty)) = (
                            p.child_by_field_name("pattern"),
                            p.child_by_field_name("type"),
                        ) {
                            if pat.kind() == "identifier" {
                                if let Some(tn) = Self::normalize_type_name(&state.node_text(ty)) {
                                    let ty = if tn == "Self" {
                                        self_type.unwrap_or(&tn).to_string()
                                    } else {
                                        state.expand_owner(tn)
                                    };
                                    map.insert(state.node_text(pat), ty);
                                }
                            }
                        }
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
        map
    }

    /// Keep a typed call as one reference. A second bare reference would
    /// let an unrelated method win even when the receiver rules it out.
    fn receiver_call(
        state: &ExtractionState,
        callee: TsNode<'_>,
        variables: &HashMap<String, String>,
    ) -> Option<String> {
        let receiver = callee.child_by_field_name("value")?;
        let field = callee.child_by_field_name("field")?;
        let method = state.node_text(field);
        if matches!(receiver.kind(), "identifier" | "self") {
            if let Some(ty) = variables.get(&state.node_text(receiver)) {
                return Some(rust_calls::typed_method(ty, &method));
            }
        }
        None
    }

    fn callee_name(state: &ExtractionState, callee: TsNode<'_>) -> String {
        // Whitespace and comments around the separator are not part of
        // either identifier, even when the path spans two lines.
        if callee.kind() == "scoped_identifier" {
            if let (Some(owner), Some(name)) = (
                callee.child_by_field_name("path"),
                callee.child_by_field_name("name"),
            ) {
                return format!("{}::{}", state.node_text(owner), state.node_text(name));
            }
        }
        match callee.child_by_field_name("field") {
            Some(method) if is_self_call(callee) => rust_calls::self_call(&state.node_text(method)),
            _ => state.node_text(callee),
        }
    }

    /// Record the outer path only. In particular, the prefix of
    /// `Shape::Unit::method` is not a value expression. Direct calls already
    /// have a reference, which the resolver can bind to a tuple constructor.
    fn extract_variant_path(state: &mut ExtractionState, path: TsNode<'_>, caller: &str) {
        let Some(parent) = path.parent() else { return };
        match parent.kind() {
            "scoped_identifier"
            | "scoped_type_identifier"
            | "macro_invocation"
            | "scoped_use_list"
            | "use_declaration"
            | "use_as_clause"
            | "use_list" => return,
            "call_expression" if parent.child_by_field_name("function") == Some(path) => return,
            "struct_expression" | "struct_pattern" | "tuple_struct_pattern" => {}
            _ if path.kind() == "scoped_type_identifier" => return,
            _ => {}
        }
        let Some(owner) = path.child_by_field_name("path") else {
            return;
        };
        let Some(name) = path.child_by_field_name("name") else {
            return;
        };
        let qualifier = if owner.utf8_text(&state.source) == Ok("Self") {
            let Some(ty) = Self::enclosing_impl_type(state) else {
                return;
            };
            ty
        } else {
            state.node_text(owner)
        };
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id: caller.to_string(),
            reference_name: format!("{qualifier}::{}", state.node_text(name)),
            reference_kind: EdgeKind::Uses,
            line: path.start_position().row as u32,
            column: path.start_position().column as u32,
            file_path: state.file_path.clone(),
        });
    }

    fn extract_call_sites(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        fn_node_id: &str,
        variables: &mut HashMap<String, String>,
    ) {
        let mut previous = Vec::new();
        let mut previous_imports = Vec::new();
        if node.kind() == "block" {
            for (name, path) in state.imports_in(node) {
                let old = state.imports.insert(name.clone(), path);
                previous_imports.push((name, old));
            }
        }
        if node.kind() == "closure_expression" {
            if let Some(params) = node.child_by_field_name("parameters") {
                let mut cursor = params.walk();
                for param in params.named_children(&mut cursor) {
                    let pattern = param.child_by_field_name("pattern").unwrap_or(param);
                    if let Some(name) = Self::binding_ident(state, pattern) {
                        let old = variables.remove(&name);
                        if let Some(ty) = param
                            .child_by_field_name("type")
                            .and_then(|ty| Self::normalize_type_name(&state.node_text(ty)))
                        {
                            variables.insert(name.clone(), state.expand_owner(ty));
                        }
                        previous.push((name, old));
                    }
                }
            }
        }
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "scoped_identifier" | "scoped_type_identifier" => {
                        Self::extract_variant_path(state, child, fn_node_id);
                    }
                    "let_declaration" => {
                        Self::extract_call_sites(state, child, fn_node_id, variables);
                        if let Some(name) = child
                            .child_by_field_name("pattern")
                            .and_then(|pat| Self::binding_ident(state, pat))
                        {
                            let ty = child
                                .child_by_field_name("type")
                                .and_then(|ty| Self::normalize_type_name(&state.node_text(ty)))
                                .or_else(|| {
                                    Self::infer_expr_type(
                                        state,
                                        child.child_by_field_name("value")?,
                                        variables.get("self").map(String::as_str),
                                    )
                                });
                            let old = variables.remove(&name);
                            if let Some(ty) = ty {
                                variables.insert(name.clone(), state.expand_owner(ty));
                            }
                            previous.push((name, old));
                        }
                    }
                    "call_expression" => {
                        if let Some(callee) = child.child_by_field_name("function") {
                            let typed = Self::receiver_call(state, callee, variables);
                            let callee_name = typed.unwrap_or_else(|| {
                                let name = Self::callee_name(state, callee);
                                if callee.kind() == "scoped_identifier" {
                                    if let (Some(method), Some(owner)) =
                                        (name.strip_prefix("Self::"), variables.get("self"))
                                    {
                                        format!("{owner}::{method}")
                                    } else {
                                        state.expand_owner(name)
                                    }
                                } else {
                                    name
                                }
                            });
                            state.unresolved_refs.push(UnresolvedRef {
                                from_node_id: fn_node_id.to_string(),
                                reference_name: callee_name.clone(),
                                reference_kind: EdgeKind::Calls,
                                line: child.start_position().row as u32,
                                column: child.start_position().column as u32,
                                file_path: state.file_path.clone(),
                            });
                            // For dot-calls (e.g. `instance.method()`), also emit
                            // a ref with just the method name so the resolver can
                            // match it against impl method definitions. A call on
                            // `self` is known to be one from its first ref.
                            if let Some(method_name) = callee_name.rsplit('.').next() {
                                if method_name != callee_name && !is_self_call(callee) {
                                    let reference_name = if callee.kind() == "field_expression" {
                                        rust_calls::encode_method(method_name)
                                    } else {
                                        method_name.to_string()
                                    };
                                    state.unresolved_refs.push(UnresolvedRef {
                                        from_node_id: fn_node_id.to_string(),
                                        reference_name,
                                        reference_kind: EdgeKind::Calls,
                                        line: child.start_position().row as u32,
                                        column: child.start_position().column as u32,
                                        file_path: state.file_path.clone(),
                                    });
                                }
                            }
                        }
                        // Also recurse into the call expression for nested calls.
                        Self::extract_call_sites(state, child, fn_node_id, variables);
                    }
                    "macro_invocation" => {
                        let macro_name = child.child_by_field_name("macro").map_or_else(
                            || {
                                let text = state.node_text(child);
                                text.split('!').next().unwrap_or("").trim().to_string()
                            },
                            |n| state.node_text(n),
                        );
                        let is_cfg_macro = macro_name == CFG_MACRO;
                        state.unresolved_refs.push(UnresolvedRef {
                            from_node_id: fn_node_id.to_string(),
                            reference_name: rust_calls::encode_macro(&macro_name),
                            reference_kind: EdgeKind::Calls,
                            line: child.start_position().row as u32,
                            column: child.start_position().column as u32,
                            file_path: state.file_path.clone(),
                        });
                        // Recurse into macro arguments to find nested calls.
                        // `cfg!` takes a condition, which has none.
                        if !is_cfg_macro {
                            Self::extract_call_sites(state, child, fn_node_id, variables);
                        }
                    }
                    // Inside a macro's token_tree, the grammar does not produce
                    // call_expression nodes. Instead, a function call appears as
                    // an identifier immediately followed by a token_tree sibling
                    // (e.g. `check_count(5)` → identifier "check_count" + token_tree
                    // "(5)"). Detect that pattern and emit Calls edges, then recurse
                    // into the token_tree to handle further nesting.
                    "token_tree" => {
                        Self::extract_calls_in_token_tree(state, child, fn_node_id, variables);
                    }
                    // Skip nested function definitions — they are handled separately.
                    // `#[cfg(not(windows))]` on a statement calls nothing.
                    "function_item" | "attribute_item" | "inner_attribute_item" => {}
                    _ => {
                        Self::extract_call_sites(state, child, fn_node_id, variables);
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        for (map, changes) in [
            (variables, previous),
            (&mut state.imports, previous_imports),
        ] {
            for (name, old) in changes.into_iter().rev() {
                if let Some(value) = old {
                    map.insert(name, value);
                } else {
                    map.remove(&name);
                }
            }
        }
    }

    /// Scan the children of a `token_tree` node (macro argument list) for
    /// function-call patterns: an `identifier` immediately followed by a
    /// `token_tree` sibling is treated as a call.  We also recurse into nested
    /// `token_tree` nodes so that deeply-nested calls are found too, except into
    /// attributes and `cfg` conditions.
    fn extract_calls_in_token_tree(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        fn_node_id: &str,
        variables: &mut HashMap<String, String>,
    ) {
        // Collect the named children so we can look ahead by one position.
        let mut children = Vec::new();
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                children.push(cursor.node());
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        let mut i = 0;
        while i < children.len() {
            let cur = children[i];
            if is_condition_or_attribute(&children, i, &state.source) {
                // `any(unix, feature = "x")` in a condition calls nothing.
                i += 2;
                continue;
            }
            if cur.kind() == "identifier" {
                // Check whether the next sibling is a token_tree (call arguments).
                if i + 1 < children.len() && children[i + 1].kind() == "token_tree" {
                    let mut callee_name = state.node_text(cur);
                    if i > 0 && children[i - 1].kind() == "." {
                        callee_name = if let Some(ty) = i
                            .checked_sub(2)
                            .and_then(|index| variables.get(&state.node_text(children[index])))
                        {
                            rust_calls::typed_method(ty, &callee_name)
                        } else if i > 1 && children[i - 2].kind() == SELF_KIND {
                            rust_calls::self_call(&callee_name)
                        } else {
                            rust_calls::encode_method(&callee_name)
                        };
                    }
                    state.unresolved_refs.push(UnresolvedRef {
                        from_node_id: fn_node_id.to_string(),
                        reference_name: callee_name,
                        reference_kind: EdgeKind::Calls,
                        line: cur.start_position().row as u32,
                        column: cur.start_position().column as u32,
                        file_path: state.file_path.clone(),
                    });
                    // Recurse into the argument token_tree for further nested calls.
                    Self::extract_calls_in_token_tree(
                        state,
                        children[i + 1],
                        fn_node_id,
                        variables,
                    );
                    i += 2; // skip the token_tree we just handled
                    continue;
                }
            } else if cur.kind() == "token_tree" {
                // Standalone token_tree (e.g. `{…}` or `(…)` block) — recurse.
                Self::extract_calls_in_token_tree(state, cur, fn_node_id, variables);
            } else if cur.kind() == "macro_invocation" {
                // Nested macro inside a macro — handled via extract_call_sites.
                Self::extract_call_sites(state, cur, fn_node_id, variables);
            }
            i += 1;
        }
    }

    /// Extract derive macros from attribute items preceding a struct/enum.
    fn extract_derive_macros(state: &mut ExtractionState, node: TsNode<'_>, item_id: &str) {
        let mut current = node.prev_named_sibling();
        while let Some(sibling) = current {
            if sibling.kind() == "attribute_item" {
                let text = state.node_text(sibling);
                if text.contains("derive") {
                    Self::parse_derive_list(state, &text, item_id, sibling);
                }
                current = sibling.prev_named_sibling();
            } else if sibling.kind() == "line_comment" || sibling.kind() == "block_comment" {
                // Skip comments between attributes and the item.
                current = sibling.prev_named_sibling();
            } else {
                break;
            }
        }
    }

    /// Parse a derive attribute list and emit `DerivesMacro` edges.
    fn parse_derive_list(
        state: &mut ExtractionState,
        attr_text: &str,
        item_id: &str,
        attr_node: TsNode<'_>,
    ) {
        // attr_text is like: `#[derive(Debug, Clone, Serialize)]`
        // Find the content inside derive(...).
        if let Some(start) = attr_text.find("derive(") {
            let after = &attr_text[start + 7..];
            if let Some(end) = after.find(')') {
                let inner = &after[..end];
                let line = attr_node.start_position().row as u32;
                for trait_name in inner.split(',') {
                    let trait_name = trait_name.trim();
                    if !trait_name.is_empty() {
                        state.unresolved_refs.push(UnresolvedRef {
                            from_node_id: item_id.to_string(),
                            reference_name: trait_name.to_string(),
                            reference_kind: EdgeKind::DerivesMacro,
                            line,
                            column: attr_node.start_position().column as u32,
                            file_path: state.file_path.clone(),
                        });
                    }
                }
            }
        }
    }

    /// Returns the line of the earliest preceding doc-comment / attribute
    /// sibling of `node`, or `node`'s own start line when there is no leading
    /// block. Walks back over `attribute_item`, `line_comment`, and
    /// `block_comment` siblings; stops at the first node of any other kind.
    ///
    /// Lets refactoring tools select the full span of an item (delete, move,
    /// rewrite) without losing its leading documentation or attributes.
    fn compute_attrs_start_line(node: TsNode<'_>) -> u32 {
        let mut earliest = node.start_position().row as u32;
        let mut current = node.prev_named_sibling();
        while let Some(sibling) = current {
            match sibling.kind() {
                "attribute_item" | "line_comment" | "block_comment" => {
                    earliest = sibling.start_position().row as u32;
                    current = sibling.prev_named_sibling();
                }
                _ => break,
            }
        }
        earliest
    }

    /// Walks a type expression and emits an `UnresolvedRef` of the given kind
    /// for every named type identifier it contains. For a type like
    /// `Result<Vec<T>, MyError>` this yields refs for `Result`, `Vec`, `T`,
    /// and `MyError` — letting the resolver wire them up to declared nodes.
    ///
    /// A path type (`io::Error`, `V::Value`, `Self::Error`) is emitted whole.
    /// Its last segment alone would bind `Self::Error`, an associated type, to
    /// whatever project type is named `Error` (#1109); the qualifier lets the
    /// resolver check where the name lives, or decline.
    fn emit_type_refs(
        state: &mut ExtractionState,
        type_node: TsNode<'_>,
        from_id: &str,
        kind: EdgeKind,
    ) {
        let mut cursor = type_node.walk();
        Self::emit_type_refs_walk(state, &mut cursor, from_id, kind);
    }

    fn emit_type_refs_walk(
        state: &mut ExtractionState,
        cursor: &mut tree_sitter::TreeCursor<'_>,
        from_id: &str,
        kind: EdgeKind,
    ) {
        let n = cursor.node();
        if n.kind() == "scoped_type_identifier" {
            let path: String = state
                .node_text(n)
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            state.unresolved_refs.push(UnresolvedRef {
                from_node_id: from_id.to_string(),
                reference_name: path,
                reference_kind: kind,
                line: n.start_position().row as u32,
                column: n.start_position().column as u32,
                file_path: state.file_path.clone(),
            });
            return;
        }
        if n.kind() == "type_identifier" || n.kind() == "primitive_type" {
            // In `Iterator<Item = Value>`, the `Item` label belongs to `Iterator`.
            if cursor.field_name() == Some("name")
                && n.parent()
                    .is_some_and(|parent| parent.kind() == "type_binding")
            {
                return;
            }
            state.unresolved_refs.push(UnresolvedRef {
                from_node_id: from_id.to_string(),
                reference_name: state.node_text(n),
                reference_kind: kind,
                line: n.start_position().row as u32,
                column: n.start_position().column as u32,
                file_path: state.file_path.clone(),
            });
        }
        if cursor.goto_first_child() {
            loop {
                Self::emit_type_refs_walk(state, cursor, from_id, kind);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
            cursor.goto_parent();
        }
    }

    /// Walk previous siblings of a declaration looking for `attribute_item` nodes
    /// and extract annotation usages from each one (skipping `derive` attributes,
    /// which are already handled by `extract_derive_macros`).
    fn extract_annotations_from_modifiers(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        target_id: &str,
    ) {
        let mut current = node.prev_named_sibling();
        while let Some(sibling) = current {
            if sibling.kind() == "attribute_item" {
                let text = state.node_text(sibling);
                // Skip derive attributes — they are handled by extract_derive_macros.
                if !text.contains("derive") {
                    Self::extract_annotations_from_node(state, sibling, target_id);
                }
                current = sibling.prev_named_sibling();
            } else if sibling.kind() == "line_comment" || sibling.kind() == "block_comment" {
                current = sibling.prev_named_sibling();
            } else {
                break;
            }
        }
    }

    /// Create an `AnnotationUsage` node and edges for a single `attribute_item` node.
    fn extract_annotations_from_node(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        target_id: &str,
    ) {
        let annot_name = Self::extract_annotation_name(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::@{}", state.qualified_prefix(), annot_name);
        let id = generate_node_id(
            &state.file_path,
            &NodeKind::AnnotationUsage,
            &annot_name,
            start_line,
        );

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::AnnotationUsage,
            name: annot_name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: Self::compute_attrs_start_line(node),
            end_line,
            start_column,
            end_column,
            signature: Some(state.node_text(node).trim().to_string()),
            docstring: None,
            visibility: Visibility::Private,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Annotates unresolved ref.
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id: id.clone(),
            reference_name: annot_name,
            reference_kind: EdgeKind::Annotates,
            line: start_line,
            column: start_column,
            file_path: state.file_path.clone(),
        });

        // Direct Annotates edge from the annotation to the target.
        state.edges.push(Edge {
            source: id,
            target: target_id.to_string(),
            kind: EdgeKind::Annotates,
            line: Some(start_line),
            resolved_by: None,
        });
    }

    /// Extract the name from a Rust `attribute_item` node.
    ///
    /// Trims `#[` and `]`, then takes everything before `(` as the name.
    /// E.g. `#[cfg(test)]` -> `cfg`, `#[inline]` -> `inline`.
    fn extract_annotation_name(state: &ExtractionState, node: TsNode<'_>) -> String {
        let text = state.node_text(node);
        let trimmed = text.trim();
        let inner = trimmed
            .strip_prefix("#[")
            .unwrap_or(trimmed)
            .strip_suffix(']')
            .unwrap_or(trimmed);
        inner.split('(').next().unwrap_or(inner).trim().to_string()
    }

    /// Build the final `ExtractionResult` from the accumulated state.
    fn build_result(state: ExtractionState, start: Instant) -> ExtractionResult {
        ExtractionResult {
            nodes: state.nodes,
            edges: state.edges,
            unresolved_refs: state.unresolved_refs,
            errors: state.errors,
            duration_ms: start.elapsed().as_millis() as u64,
        }
    }
}

impl crate::extraction::LanguageExtractor for RustExtractor {
    fn extensions(&self) -> &[&str] {
        &["rs"]
    }

    fn language_name(&self) -> &'static str {
        "Rust"
    }

    fn extract(&self, file_path: &str, source: &str) -> ExtractionResult {
        RustExtractor::extract(file_path, source)
    }
}

#[cfg(feature = "lang-rattle")]
impl crate::extraction::LanguageExtractor for RattleExtractor {
    fn extensions(&self) -> &[&str] {
        &["rt"]
    }

    fn language_name(&self) -> &'static str {
        "Rattle"
    }

    fn extract(&self, file_path: &str, source: &str) -> ExtractionResult {
        RustExtractor::extract_with_grammar(file_path, source, "rattle")
    }
}

/// Returns whether `node` appears directly where Rust permits item declarations.
///
/// Restricting macro re-parsing to `source_file` and `declaration_list` skips
/// expression/statement macros and `macro_rules!` template bodies.
fn is_item_macro_position(node: TsNode<'_>) -> bool {
    matches!(
        node.parent().map(|parent| parent.kind()),
        Some("source_file" | "declaration_list")
    )
}

/// Whether `callee` is `self.method`.
fn is_self_call(callee: TsNode<'_>) -> bool {
    callee.kind() == "field_expression"
        && callee
            .child_by_field_name("value")
            .is_some_and(|receiver| receiver.kind() == SELF_KIND)
}

/// Returns the argument `token_tree` child of a `macro_invocation`.
fn find_token_tree(node: TsNode<'_>) -> Option<TsNode<'_>> {
    let mut cursor = node.walk();
    let result = node
        .children(&mut cursor)
        .find(|child| child.kind() == "token_tree");
    drop(cursor);
    result
}

/// Returns the range strictly inside matching `{ }`, `( )`, or `[ ]` delimiters
/// of a `token_tree`, or `None` if delimiters are missing, mismatched, or empty.
fn token_tree_inner_range(token_tree: TsNode<'_>) -> Option<Range> {
    let open = token_tree.child(0)?;
    let last_index = u32::try_from(token_tree.child_count().checked_sub(1)?).ok()?;
    let close = token_tree.child(last_index)?;
    if !matches!(
        (open.kind(), close.kind()),
        ("{", "}") | ("(", ")") | ("[", "]")
    ) {
        return None;
    }
    let start_byte = open.end_byte();
    let end_byte = close.start_byte();
    if start_byte >= end_byte {
        return None;
    }
    Some(Range {
        start_byte,
        end_byte,
        start_point: open.end_position(),
        end_point: close.start_position(),
    })
}

/// If `token_tree` matches `cfg_if!`'s `if #[...] { ... } (else if #[...] { ... })* (else { ... })?`
/// form, returns the inner range of each branch block.
fn cfg_if_branch_ranges(token_tree: TsNode<'_>, source: &[u8]) -> Option<Vec<Range>> {
    let count = u32::try_from(token_tree.child_count()).ok()?;
    if count < 3 {
        return None;
    }
    let open = token_tree.child(0)?;
    let close = token_tree.child(count - 1)?;
    if !matches!(
        (open.kind(), close.kind()),
        ("{", "}") | ("(", ")") | ("[", "]")
    ) {
        return None;
    }

    let mut tokens = Vec::new();
    for i in 1..(count - 1) {
        let child = token_tree.child(i)?;
        if !matches!(child.kind(), "line_comment" | "block_comment") {
            tokens.push(child);
        }
    }
    if tokens.is_empty() {
        return None;
    }

    let mut branches = Vec::new();
    let mut i = 0;
    loop {
        if i == 0 {
            if !is_keyword_text(tokens.get(i)?, source, "if") {
                return None;
            }
            i += 1;
            i = skip_cfg_if_attrs(&tokens, i)?;
        } else {
            if !is_keyword_text(tokens.get(i)?, source, "else") {
                return None;
            }
            i += 1;
            if tokens
                .get(i)
                .is_some_and(|tok| is_keyword_text(tok, source, "if"))
            {
                i += 1;
                i = skip_cfg_if_attrs(&tokens, i)?;
            } else {
                let block = *tokens.get(i)?;
                if !is_braced_token_tree(block) {
                    return None;
                }
                if let Some(inner) = token_tree_inner_range(block) {
                    branches.push(inner);
                }
                i += 1;
                return (i == tokens.len()).then_some(branches);
            }
        }

        let block = *tokens.get(i)?;
        if !is_braced_token_tree(block) {
            return None;
        }
        if let Some(inner) = token_tree_inner_range(block) {
            branches.push(inner);
        }
        i += 1;
        if i == tokens.len() {
            return Some(branches);
        }
    }
}

/// Advances past one or more `# [ ... ]` attribute token sequences inside `cfg_if!`.
fn skip_cfg_if_attrs(tokens: &[TsNode<'_>], mut i: usize) -> Option<usize> {
    let mut saw_attr = false;
    while i < tokens.len() {
        if tokens[i].kind() == "attribute_item" {
            saw_attr = true;
            i += 1;
        } else if i + 1 < tokens.len()
            && tokens[i].kind() == "#"
            && is_bracketed_token_tree(tokens[i + 1])
        {
            saw_attr = true;
            i += 2;
        } else {
            break;
        }
    }
    saw_attr.then_some(i)
}

fn is_keyword_text(node: &TsNode<'_>, source: &[u8], expected: &str) -> bool {
    (node.kind() == expected || node.kind() == "identifier")
        && source
            .get(node.start_byte()..node.end_byte())
            .is_some_and(|bytes| bytes == expected.as_bytes())
}

/// Whether the token at `index` and the `token_tree` after it are an attribute,
/// the argument of `cfg!`, or a condition such as `any(unix, feature = "x")` or
/// `not(unix) => ...`.
///
/// Macros of the project can take conditions as well, so these are recognised
/// by their content.
fn is_condition_or_attribute(tokens: &[TsNode<'_>], index: usize, source: &[u8]) -> bool {
    let Some(arguments) = tokens
        .get(index + 1)
        .filter(|next| next.kind() == "token_tree")
    else {
        return false;
    };
    let token = tokens[index];
    let previous = |distance: usize| tokens.get(index.checked_sub(distance)?);
    match token.kind() {
        "#" => is_bracketed_token_tree(*arguments),
        "!" => previous(1).is_some_and(|name| {
            (name.kind() == "#" && is_bracketed_token_tree(*arguments))
                || is_keyword_text(name, source, CFG_MACRO)
        }),
        _ => {
            let is_arm = tokens
                .get(index + 2)
                .is_some_and(|next| next.kind() == "=>");
            is_condition_name(&token, source) && (is_arm || states_condition(*arguments, source))
        }
    }
}

fn is_condition_name(token: &TsNode<'_>, source: &[u8]) -> bool {
    CONDITION_NAMES
        .iter()
        .any(|name| is_keyword_text(token, source, name))
}

/// Whether the arguments contain `key = "value"`, directly or in a nested
/// condition. No function call does.
fn states_condition(arguments: TsNode<'_>, source: &[u8]) -> bool {
    let mut cursor = arguments.walk();
    let tokens: Vec<TsNode<'_>> = arguments.children(&mut cursor).collect();
    let has_value = tokens.windows(3).any(|window| {
        window[0].kind() == "identifier"
            && window[1].kind() == "="
            && window[2].kind() == "string_literal"
    });
    has_value
        || tokens.windows(2).any(|window| {
            window[1].kind() == "token_tree"
                && is_condition_name(&window[0], source)
                && states_condition(window[1], source)
        })
}

/// Rejects expression-like trees (such as `if flag { fn f() {} }`) that
/// tree-sitter accepts without syntax errors at `source_file` scope even though
/// they are not valid item declarations.
fn all_valid_macro_root_children(root: TsNode<'_>) -> bool {
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        if !is_valid_macro_root_child(child.kind()) {
            return false;
        }
    }
    true
}

fn is_valid_macro_root_child(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "function_signature_item"
            | "struct_item"
            | "enum_item"
            | "union_item"
            | "trait_item"
            | "impl_item"
            | "use_declaration"
            | "const_item"
            | "static_item"
            | "type_item"
            | "mod_item"
            | "foreign_mod_item"
            | "extern_crate_declaration"
            | "macro_definition"
            | "macro_invocation"
            | "attribute_item"
            | "inner_attribute_item"
            | "line_comment"
            | "block_comment"
            | "empty_statement"
    )
}

fn is_braced_token_tree(node: TsNode<'_>) -> bool {
    node.kind() == "token_tree" && node.child(0).is_some_and(|child| child.kind() == "{")
}

fn is_bracketed_token_tree(node: TsNode<'_>) -> bool {
    node.kind() == "token_tree" && node.child(0).is_some_and(|child| child.kind() == "[")
}

/// Fast byte-level pre-filter: returns `true` only if `slice` contains `!`
/// (possible nested macro) or a word matching a Rust item keyword.
fn may_contain_rust_item(slice: &[u8]) -> bool {
    if slice.contains(&b'!') {
        return true;
    }
    let mut i = 0;
    while i < slice.len() {
        let byte = slice[i];
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = i;
            i += 1;
            while i < slice.len() && (slice[i].is_ascii_alphanumeric() || slice[i] == b'_') {
                i += 1;
            }
            if RUST_ITEM_KEYWORDS
                .iter()
                .any(|keyword| keyword.as_bytes() == &slice[start..i])
            {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

/// The path of the type an `impl` block adds to, without generic arguments
/// or a reference: `Store<T>` and `&'a Store` give `Store`, `a::Store`
/// stays `a::Store`. `None` for self types that name no declared type,
/// such as tuples, slices, arrays, pointers, function types and `dyn` or
/// `impl` trait objects.
fn impl_self_type_name(type_text: &str) -> Option<&str> {
    let mut text = type_text.trim();
    if let Some(rest) = text.strip_prefix('&') {
        text = rest.trim_start();
        if text.starts_with('\'') {
            text = text.split_once(char::is_whitespace)?.1.trim_start();
        }
        text = text.strip_prefix("mut ").unwrap_or(text).trim_start();
    }
    let path = text.split('<').next()?.trim_end();
    let is_path = !path.is_empty()
        && path.split("::").all(|segment| {
            segment
                .chars()
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_')
                && segment.chars().all(|c| c.is_alphanumeric() || c == '_')
        });
    // A segment check alone would accept these keywords as type names.
    let keyword = matches!(path, "dyn" | "impl" | "fn" | "unsafe" | "extern");
    (is_path && !keyword).then_some(path)
}

/// Qualifies the bare self type of each `impl` block with the file's `use`
/// declaration that imports it, so `use crate::b::Item; impl Item {}` links
/// to `b`'s `Item` even when another module declares an `Item` too. The
/// resolver matches names only, and two same-named structs would tie.
fn qualify_impl_self_types(state: &mut ExtractionState) {
    let imports: Vec<(String, String)> = state
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Use)
        .flat_map(|node| use_bindings(&node.name))
        .collect();
    if imports.is_empty() {
        return;
    }
    for uref in &mut state.unresolved_refs {
        if uref.reference_kind != EdgeKind::Reopens || uref.reference_name.contains("::") {
            continue;
        }
        if let Some((_, path)) = imports
            .iter()
            .find(|(name, _)| *name == uref.reference_name)
        {
            uref.reference_name.clone_from(path);
        }
    }
}

/// The names a `use` tree binds, each with the path it stands for:
/// `a::b::C` binds `C`, `a::{B, c::D as E}` binds `B` and `E`. Glob
/// imports and `self` bind no single name and are skipped.
pub(crate) fn use_bindings(tree: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    collect_use_bindings("", tree.trim(), &mut out);
    out
}

fn collect_use_bindings(prefix: &str, tree: &str, out: &mut Vec<(String, String)>) {
    let tree = tree.trim();
    if let Some(open) = tree.find('{') {
        let Some(inner) = tree[open + 1..].strip_suffix('}') else {
            return;
        };
        let head = join_use_path(prefix, tree[..open].trim_end_matches("::"));
        for item in split_top_level(inner) {
            collect_use_bindings(&head, item, out);
        }
        return;
    }
    let (path, alias) = match tree.split_once(" as ") {
        Some((path, alias)) => (path.trim(), Some(alias.trim())),
        None => (tree, None),
    };
    let full = join_use_path(prefix, path);
    let Some(last) = full.rsplit("::").next() else {
        return;
    };
    if last == "*" || last == "self" || last.is_empty() {
        return;
    }
    let name = alias.unwrap_or(last);
    if name != "_" {
        out.push((name.to_string(), full.clone()));
    }
}

fn join_use_path(prefix: &str, path: &str) -> String {
    match (prefix.is_empty(), path.is_empty()) {
        (true, _) => path.to_string(),
        (false, true) => prefix.to_string(),
        (false, false) => format!("{prefix}::{path}"),
    }
}

/// Splits a `use` group's items on the commas outside nested braces.
fn split_top_level(inner: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    for (index, c) in inner.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                items.push(&inner[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    items.push(&inner[start..]);
    items
        .into_iter()
        .filter(|item| !item.trim().is_empty())
        .collect()
}

#[cfg(test)]
mod impl_link_tests {
    use super::{impl_self_type_name, use_bindings};

    #[test]
    fn self_type_names_drop_generics_and_references() {
        assert_eq!(impl_self_type_name("Store"), Some("Store"));
        assert_eq!(impl_self_type_name("Store<T>"), Some("Store"));
        assert_eq!(impl_self_type_name("a::Store<'a, T>"), Some("a::Store"));
        assert_eq!(impl_self_type_name("&'a Store"), Some("Store"));
        assert_eq!(impl_self_type_name("&mut Store"), Some("Store"));
    }

    #[test]
    fn self_types_that_name_no_declared_type_are_skipped() {
        for text in [
            "(u8, u8)",
            "[u8]",
            "[u8; 4]",
            "*const u8",
            "fn(u8)",
            "dyn Any",
            "dyn",
        ] {
            assert_eq!(impl_self_type_name(text), None, "{text}");
        }
    }

    #[test]
    fn use_trees_bind_names_to_paths() {
        let bind = |tree: &str| use_bindings(tree);
        assert_eq!(
            bind("crate::b::Item"),
            [("Item".into(), "crate::b::Item".into())]
        );
        assert_eq!(
            bind("crate::b::{Item, c::Mode as M, self, *}"),
            [
                ("Item".to_string(), "crate::b::Item".to_string()),
                ("M".to_string(), "crate::b::c::Mode".to_string()),
            ]
        );
        assert_eq!(
            bind("crate::{a::{X, Y}, b::Z}"),
            [
                ("X".to_string(), "crate::a::X".to_string()),
                ("Y".to_string(), "crate::a::Y".to_string()),
                ("Z".to_string(), "crate::b::Z".to_string()),
            ]
        );
        assert_eq!(bind("std::io::*"), []);
        assert_eq!(bind("crate::b::Item as _"), []);
    }
}
