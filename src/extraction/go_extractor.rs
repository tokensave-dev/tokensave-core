/// Tree-sitter based Go source code extractor.
///
/// Parses Go source files and emits nodes and edges for the code graph.
use std::collections::HashMap;
use std::collections::HashSet;
use std::time::Instant;

use tree_sitter::{Node as TsNode, Parser, Tree};

use crate::extraction::complexity::{count_complexity, GO_COMPLEXITY};
use crate::extraction::ts_state::{find_child_by_kind, ExtractionState};
use crate::types::{
    generate_node_id, Edge, EdgeKind, ExtractionResult, Node, NodeKind, UnresolvedRef, Visibility,
};

/// Maximum field-access chain depth recorded for Go typed-receiver calls.
const MAX_RECEIVER_CHAIN_DEPTH: usize = 8;

/// Lexical receiver-type bindings inside a Go function, method, or closure.
///
/// Entries map a variable name to `Some(type_spelling)` when its static type
/// is known (`Querier`, `storage.Querier`) or `None` when a nested declaration
/// shadows an outer binding with an unknown type.
#[derive(Default)]
struct GoScopes {
    frames: Vec<HashMap<String, Option<String>>>,
    type_parameters: HashSet<String>,
}

impl GoScopes {
    fn new() -> Self {
        Self {
            frames: vec![HashMap::new()],
            type_parameters: HashSet::new(),
        }
    }

    fn push(&mut self) {
        self.frames.push(HashMap::new());
    }

    fn pop(&mut self) {
        if self.frames.len() > 1 {
            self.frames.pop();
        }
    }

    fn bind(&mut self, name: String, type_name: Option<String>) {
        if name == "_" || name.is_empty() {
            return;
        }
        if let Some(frame) = self.frames.last_mut() {
            frame.insert(name, type_name);
        }
    }

    fn lookup(&self, name: &str) -> Option<&str> {
        for frame in self.frames.iter().rev() {
            if let Some(entry) = frame.get(name) {
                return entry.as_deref();
            }
        }
        None
    }
}

/// Extracts code graph nodes and edges from Go source files using tree-sitter.
pub struct GoExtractor;

impl GoExtractor {
    /// Extract code graph nodes and edges from a Go source file.
    ///
    /// `file_path` is used for qualified names and node IDs (not for I/O).
    /// `source` is the Go source code to parse.
    pub fn extract_source(file_path: &str, source: &str) -> ExtractionResult {
        let start = Instant::now();
        let mut state = ExtractionState::new(file_path, source);

        let tree = match Self::parse_source(source) {
            Ok(tree) => tree,
            Err(msg) => {
                state.errors.push(msg);
                return state.build_result(start);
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

        state.node_stack.pop();

        state.build_result(start)
    }

    /// Parse source code into a tree-sitter AST.
    fn parse_source(source: &str) -> Result<Tree, String> {
        let mut parser = Parser::new();
        let language = crate::extraction::ts_provider::language("go");
        parser
            .set_language(&language)
            .map_err(|e| format!("failed to load Go grammar: {e}"))?;
        parser
            .parse(source, None)
            .ok_or_else(|| "tree-sitter parse returned None".to_string())
    }

    /// Visit all children of a node.
    fn visit_children(state: &mut ExtractionState, node: TsNode<'_>) {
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
    }

    /// Visit a single AST node, dispatching on its type.
    fn visit_node(state: &mut ExtractionState, node: TsNode<'_>) {
        match node.kind() {
            "package_clause" => Self::visit_package(state, node),
            "import_declaration" => Self::visit_imports(state, node),
            "function_declaration" => Self::visit_function(state, node),
            "method_declaration" => Self::visit_method(state, node),
            "type_declaration" => Self::visit_type_declaration(state, node),
            "const_declaration" => Self::visit_const_declaration(state, node),
            "var_declaration" => Self::visit_var_declaration(state, node),
            _ => {
                // For other node types, recurse into children to find nested items.
                // But skip comment nodes at top level (they are picked up as docstrings).
            }
        }
    }

    /// Extract a package clause node.
    fn visit_package(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = find_child_by_kind(node, "package_identifier")
            .map_or_else(|| "<unknown>".to_string(), |n| state.node_text(n));
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::GoPackage, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::GoPackage,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(state.node_text(node)),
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

        // Contains edge from parent (File).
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

    /// Extract import declarations. Each import spec becomes a Use node.
    fn visit_imports(state: &mut ExtractionState, node: TsNode<'_>) {
        // Imports can be: import "foo" or import ( "foo"; "bar" )
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "import_spec" => {
                        Self::visit_single_import(state, child);
                    }
                    "import_spec_list" => {
                        // Walk into the spec list to find individual import_spec nodes.
                        let mut inner = child.walk();
                        if inner.goto_first_child() {
                            loop {
                                let spec = inner.node();
                                if spec.kind() == "import_spec" {
                                    Self::visit_single_import(state, spec);
                                }
                                if !inner.goto_next_sibling() {
                                    break;
                                }
                            }
                        }
                    }
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract a single import spec as a Use node.
    ///
    /// An `import_spec` has an optional leading form — a named alias
    /// (`package_identifier`), a blank `_` (`blank_identifier`), or a dot `.`
    /// (`dot`) — followed by the path string literal. The previous version
    /// took the raw spec text and merely stripped surrounding quotes, which
    /// mangled aliased imports (`u "net/url"` became `u "net/url`) and lost
    /// the alias entirely (#148).
    fn visit_single_import(state: &mut ExtractionState, node: TsNode<'_>) {
        let text = state.node_text(node);
        let mut alias: Option<String> = None;
        let mut is_blank = false;
        let mut is_dot = false;
        let mut path = String::new();

        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "package_identifier" => alias = Some(state.node_text(child)),
                    "blank_identifier" => is_blank = true,
                    "dot" => is_dot = true,
                    "interpreted_string_literal" | "raw_string_literal" => {
                        path = state
                            .node_text(child)
                            .trim()
                            .trim_matches('"')
                            .trim_matches('`')
                            .to_string();
                    }
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        if path.is_empty() {
            // Fallback: strip quotes from the whole spec (defensive).
            path = text.trim().trim_matches('"').to_string();
        }

        // The Use node `name` displays the import path. For aliased imports we
        // append ` as <alias>` so the unused-imports analysis can recover the
        // in-scope identifier (mirroring the Rust `use foo as bar` convention).
        let display_name = match &alias {
            Some(a) => format!("{path} as {a}"),
            None => path.clone(),
        };
        // Blank (`_`, side-effect) and dot imports are deliberate and are never
        // referenced by a package-qualified identifier, so they must never be
        // flagged as unused. `unused_imports` skips `Pub` Use nodes.
        let visibility = if is_blank || is_dot {
            Visibility::Pub
        } else {
            Visibility::Private
        };
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), display_name);
        let id = generate_node_id(&state.file_path, &NodeKind::Use, &display_name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Use,
            name: display_name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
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

        // Contains edge from parent (File).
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

    /// Extract a function declaration node.
    fn visit_function(state: &mut ExtractionState, node: TsNode<'_>) {
        // In Go, function name is an `identifier` child.
        let name = find_child_by_kind(node, "identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));
        let visibility = Self::go_visibility(&name);
        let signature = Some(Self::extract_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Function, &name, start_line);
        let metrics = count_complexity(node, &GO_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Function,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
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

        // Extract generic type parameters.
        Self::extract_type_params(state, node, &id);

        // Extract call sites from the function body with parameter receiver types.
        if let Some(body) = find_child_by_kind(node, "block") {
            let mut scopes = GoScopes::new();
            Self::collect_function_type_parameters(state, node, &mut scopes);
            if let Some(params) = node.child_by_field_name("parameters") {
                Self::bind_parameter_list(state, params, &mut scopes);
            }
            Self::bind_result_parameters(state, node, &mut scopes);
            Self::extract_call_sites_with_scopes(state, body, &id, &mut scopes);
        }
    }

    /// Extract a method declaration node (function with receiver).
    fn visit_method(state: &mut ExtractionState, node: TsNode<'_>) {
        // In Go, method name is a `field_identifier` child.
        let name = find_child_by_kind(node, "field_identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));
        let visibility = Self::go_visibility(&name);
        let signature = Some(Self::extract_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::StructMethod, &name, start_line);
        let metrics = count_complexity(node, &GO_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::StructMethod,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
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

        // Contains edge from parent (File).
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Extract receiver type and create a Receives edge.
        Self::extract_receiver(state, node, &id);

        // Extract call sites from the method body with receiver and parameter types.
        if let Some(body) = find_child_by_kind(node, "block") {
            let mut scopes = GoScopes::new();
            if let Some(receiver) = node.child_by_field_name("receiver") {
                Self::collect_receiver_type_parameters(state, receiver, &mut scopes);
                Self::bind_parameter_list(state, receiver, &mut scopes);
            }
            if let Some(params) = node.child_by_field_name("parameters") {
                Self::bind_parameter_list(state, params, &mut scopes);
            }
            Self::bind_result_parameters(state, node, &mut scopes);
            Self::extract_call_sites_with_scopes(state, body, &id, &mut scopes);
        }
    }

    /// Extract a type declaration (struct, interface, or type alias).
    fn visit_type_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        // A type_declaration contains either a type_spec or a type_alias child.
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "type_spec" => Self::visit_type_spec(state, child, node),
                    "type_alias" => Self::visit_type_alias(state, child, node),
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract a `type_spec` node, dispatching on whether it defines a struct or interface.
    fn visit_type_spec(state: &mut ExtractionState, spec_node: TsNode<'_>, decl_node: TsNode<'_>) {
        let name = find_child_by_kind(spec_node, "type_identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));

        // Check what type is being defined.
        if let Some(struct_type) = find_child_by_kind(spec_node, "struct_type") {
            Self::visit_struct(state, &name, struct_type, decl_node);
        } else if let Some(iface_type) = find_child_by_kind(spec_node, "interface_type") {
            Self::visit_interface(state, &name, iface_type, decl_node);
        } else {
            // A plain type definition (e.g., `type Foo int`) that is not a type alias.
            // Treat it like a type alias for graph purposes.
            Self::visit_named_type(state, &name, decl_node);
        }
    }

    /// Extract a struct type definition.
    fn visit_struct(
        state: &mut ExtractionState,
        name: &str,
        struct_type: TsNode<'_>,
        decl_node: TsNode<'_>,
    ) {
        let visibility = Self::go_visibility(name);
        let docstring = Self::extract_docstring(state, decl_node);
        let text = state.node_text(decl_node);
        let signature = text.find('{').map(|pos| text[..pos].trim().to_string());
        let start_line = decl_node.start_position().row as u32;
        let end_line = decl_node.end_position().row as u32;
        let start_column = decl_node.start_position().column as u32;
        let end_column = decl_node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Struct, name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Struct,
            name: name.to_string(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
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

        // Extract fields from the struct.
        state.node_stack.push((name.to_string(), id.clone()));
        Self::extract_struct_fields(state, struct_type);
        state.node_stack.pop();
    }

    /// Extract fields from a `struct_type` node.
    fn extract_struct_fields(state: &mut ExtractionState, struct_type: TsNode<'_>) {
        if let Some(field_list) = find_child_by_kind(struct_type, "field_declaration_list") {
            let mut cursor = field_list.walk();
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

    /// Extract one or more fields from a `field_declaration` node.
    ///
    /// Go allows comma-separated field names sharing a type (`a, b Querier`),
    /// so emit one `Field` node per `field_identifier` (or `<anonymous>` for
    /// embedded fields with no explicit name).
    fn extract_single_field(state: &mut ExtractionState, node: TsNode<'_>) {
        let mut names = Vec::new();
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                if cursor.field_name() == Some("name") {
                    let child = cursor.node();
                    if child.kind() == "field_identifier" {
                        names.push(state.node_text(child));
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        if names.is_empty() {
            names.push("<anonymous>".to_string());
        }
        let text = state.node_text(node);
        let signature = Some(text.trim().to_string());
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let tag_node = find_child_by_kind(node, "raw_string_literal");

        for name in names {
            let visibility = Self::go_visibility(&name);
            let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
            let id = generate_node_id(&state.file_path, &NodeKind::Field, &name, start_line);

            let graph_node = Node {
                id: id.clone(),
                kind: NodeKind::Field,
                name: name.clone(),
                qualified_name,
                file_path: state.file_path.clone(),
                start_line,
                attrs_start_line: start_line,
                end_line,
                start_column,
                end_column,
                signature: signature.clone(),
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

            // Extract struct tags (raw_string_literal in field_declaration).
            if let Some(tag_node) = tag_node {
                Self::extract_struct_tag(state, tag_node, &name, &id);
            }
        }
    }

    /// Extract a struct tag from a `raw_string_literal` node.
    fn extract_struct_tag(
        state: &mut ExtractionState,
        tag_node: TsNode<'_>,
        field_name: &str,
        field_id: &str,
    ) {
        let tag_text = state.node_text(tag_node);
        let start_line = tag_node.start_position().row as u32;
        let end_line = tag_node.end_position().row as u32;
        let start_column = tag_node.start_position().column as u32;
        let end_column = tag_node.end_position().column as u32;
        let tag_name = format!("{field_name}:tag");
        let qualified_name = format!("{}::{}", state.qualified_prefix(), tag_name);
        let id = generate_node_id(
            &state.file_path,
            &NodeKind::StructTag,
            &tag_name,
            start_line,
        );

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::StructTag,
            name: tag_name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(tag_text),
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

        // Contains edge from field.
        state.edges.push(Edge {
            source: field_id.to_string(),
            target: id,
            kind: EdgeKind::Contains,
            line: Some(start_line),
            resolved_by: None,
        });
    }

    /// Extract an interface type definition.
    fn visit_interface(
        state: &mut ExtractionState,
        name: &str,
        iface_type: TsNode<'_>,
        decl_node: TsNode<'_>,
    ) {
        let visibility = Self::go_visibility(name);
        let docstring = Self::extract_docstring(state, decl_node);
        let text = state.node_text(decl_node);
        let signature = text.find('{').map(|pos| text[..pos].trim().to_string());
        let start_line = decl_node.start_position().row as u32;
        let end_line = decl_node.end_position().row as u32;
        let start_column = decl_node.start_position().column as u32;
        let end_column = decl_node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::InterfaceType, name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::InterfaceType,
            name: name.to_string(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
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

        // Skip method/embedding extraction for unnamed interfaces produced by
        // syntax recovery so bogus `<anonymous>::Method` nodes are never emitted.
        if name == "<anonymous>" {
            return;
        }

        // Extract declared methods (`method_elem`) and embedded interfaces (`type_elem`).
        state.node_stack.push((name.to_string(), id.clone()));
        Self::extract_interface_members(state, iface_type, &id);
        state.node_stack.pop();
    }

    /// Extract methods and embedded interface types from an `interface_type` node.
    fn extract_interface_members(
        state: &mut ExtractionState,
        iface_type: TsNode<'_>,
        iface_id: &str,
    ) {
        let mut cursor = iface_type.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "method_elem" => Self::visit_interface_method(state, child),
                    "type_elem" => Self::extract_interface_embedding(state, child, iface_id),
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract a `method_elem` inside an `interface_type` as an `AbstractMethod`
    /// owned by the enclosing `InterfaceType` node (#132).
    fn visit_interface_method(state: &mut ExtractionState, node: TsNode<'_>) {
        let Some(name_node) = node
            .child_by_field_name("name")
            .or_else(|| find_child_by_kind(node, "field_identifier"))
        else {
            return;
        };
        let name = state.node_text(name_node);
        let visibility = Self::go_visibility(&name);
        let signature = Some(state.node_text(node).trim().to_string());
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let mut id = generate_node_id(
            &state.file_path,
            &NodeKind::AbstractMethod,
            &name,
            start_line,
        );
        // Keep IDs unique if two interfaces declare same-named methods on one line.
        if !state.go_interface_method_ids.insert(id.clone()) {
            let disambiguated = format!("{qualified_name}@{start_column}");
            id = generate_node_id(
                &state.file_path,
                &NodeKind::AbstractMethod,
                &disambiguated,
                start_line,
            );
            state.go_interface_method_ids.insert(id.clone());
        }

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::AbstractMethod,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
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

    /// Extract an embedded interface type from a single `type_elem` child.
    /// Handles bare names (`Reader`), package-qualified names (`io.Reader`),
    /// and generic instantiations (`Constraint[T]`, `pkg.Constraint[T]`), while
    /// skipping union/negated/primitive constraints.
    fn extract_interface_embedding(
        state: &mut ExtractionState,
        type_elem: TsNode<'_>,
        iface_id: &str,
    ) {
        if type_elem.named_child_count() != 1 {
            return;
        }
        let Some(elem) = type_elem.named_child(0) else {
            return;
        };
        let Some(embedded_name) = Self::extract_go_type_name(state, elem) else {
            return;
        };
        if matches!(embedded_name.as_str(), "any" | "comparable") {
            return;
        }
        let line = type_elem.start_position().row as u32;
        let column = type_elem.start_position().column as u32;
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id: iface_id.to_string(),
            reference_name: embedded_name,
            reference_kind: EdgeKind::Extends,
            line,
            column,
            file_path: state.file_path.clone(),
        });
    }

    /// Extract a type alias (e.g., `type StringSlice = []string`).
    fn visit_type_alias(
        state: &mut ExtractionState,
        alias_node: TsNode<'_>,
        decl_node: TsNode<'_>,
    ) {
        let name = find_child_by_kind(alias_node, "type_identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));
        let visibility = Self::go_visibility(&name);
        let docstring = Self::extract_docstring(state, decl_node);
        let text = state.node_text(decl_node);
        let start_line = decl_node.start_position().row as u32;
        let end_line = decl_node.end_position().row as u32;
        let start_column = decl_node.start_position().column as u32;
        let end_column = decl_node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::TypeAlias, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::TypeAlias,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(text.trim().to_string()),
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

    /// Extract a named type definition that is neither struct nor interface.
    fn visit_named_type(state: &mut ExtractionState, name: &str, decl_node: TsNode<'_>) {
        let visibility = Self::go_visibility(name);
        let docstring = Self::extract_docstring(state, decl_node);
        let text = state.node_text(decl_node);
        let start_line = decl_node.start_position().row as u32;
        let end_line = decl_node.end_position().row as u32;
        let start_column = decl_node.start_position().column as u32;
        let end_column = decl_node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::TypeAlias, name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::TypeAlias,
            name: name.to_string(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(text.trim().to_string()),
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

    /// Extract a const declaration. May contain multiple `const_spec` children.
    fn visit_const_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "const_spec" {
                    Self::visit_const_spec(state, child);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract a single const spec.
    fn visit_const_spec(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = find_child_by_kind(node, "identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));
        let visibility = Self::go_visibility(&name);
        let text = state.node_text(node);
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
            attrs_start_line: start_line,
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

        // Scan the initializer for value references so functions used only as
        // registry entries (`var reg = []func(){applyA}`) stay alive (#148).
        Self::extract_call_sites(state, node, &id);
    }

    /// Extract a var declaration. May contain multiple `var_spec` children.
    fn visit_var_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "var_spec" {
                    Self::visit_var_spec(state, child);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract a single var spec as a Static node (Go vars are package-level state).
    fn visit_var_spec(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = find_child_by_kind(node, "identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));
        let visibility = Self::go_visibility(&name);
        let text = state.node_text(node);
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
            attrs_start_line: start_line,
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

        // Scan the initializer for value references (registry/handler tables).
        Self::extract_call_sites(state, node, &id);

        // A bare identifier initializer is a function value, not a call:
        // `var SandboxSuffixFunc = randomSandboxSuffix` keeps that function
        // very much alive, but it appears in no call expression, so the
        // scan above sees nothing and the target is reported dead (#346).
        // Deliberately scoped to the var spec's own initializer rather than
        // every `expression_list`: emitting a reference for each identifier
        // in every assignment and return would link unrelated same-named
        // symbols across packages, which is the over-linking that fabricates
        // cycles elsewhere in the same report.
        if let Some(init) = find_child_by_kind(node, "expression_list") {
            let mut cursor = init.walk();
            if cursor.goto_first_child() {
                loop {
                    Self::push_value_ref(state, cursor.node(), &id);
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
    }

    // ----------------------------
    // Helper extraction methods
    // ----------------------------

    /// Extract the receiver type from a `method_declaration` and create a Receives edge.
    fn extract_receiver(state: &mut ExtractionState, node: TsNode<'_>, method_id: &str) {
        // The first parameter_list child is the receiver.
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "parameter_list" {
                    // This is the receiver parameter list.
                    // Extract the type name from the parameter_declaration inside.
                    if let Some(param) = find_child_by_kind(child, "parameter_declaration") {
                        let receiver_type = Self::extract_receiver_type_name(state, param);
                        if let Some(type_name) = receiver_type {
                            let line = child.start_position().row as u32;
                            let column = child.start_position().column as u32;
                            // Create an unresolved Receives reference.
                            state.unresolved_refs.push(UnresolvedRef {
                                from_node_id: method_id.to_string(),
                                reference_name: type_name.clone(),
                                reference_kind: EdgeKind::Receives,
                                line,
                                column,
                                file_path: state.file_path.clone(),
                            });
                            // Also try to create a direct Receives edge if we can find
                            // the struct node. We look for it by matching name.
                            let struct_id = state
                                .nodes
                                .iter()
                                .find(|n| n.kind == NodeKind::Struct && n.name == type_name)
                                .map(|n| n.id.clone());
                            if let Some(struct_id) = struct_id {
                                state.edges.push(Edge {
                                    source: method_id.to_string(),
                                    target: struct_id,
                                    kind: EdgeKind::Receives,
                                    line: Some(line),
                                    resolved_by: None,
                                });
                            }
                        }
                    }
                    break;
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract the type name from a receiver `parameter_declaration`.
    /// Handles value, pointer, and generic forms (`c Circle`, `c *Circle`,
    /// `b *Box[T]`).
    fn extract_receiver_type_name(state: &ExtractionState, param: TsNode<'_>) -> Option<String> {
        let type_node = param.child_by_field_name("type")?;
        Self::extract_go_type_name(state, type_node)
    }

    /// Unwrap a Go type AST node to a `Type` or `pkg.Type` spelling suitable
    /// for method lookup and interface embedding.
    ///
    /// Unwraps `*T`, `(T)`, and `T[A, B]`, and rejects composite containers
    /// (`[]T`, `[N]T`, `map[K]V`, `chan T`, `func(...)`), inline `interface{}` /
    /// `struct{}`, and predeclared pseudo-types (`any`, `comparable`, `error`,
    /// `nil`).
    fn extract_go_type_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let mut current = node;
        loop {
            match current.kind() {
                "pointer_type" | "parenthesized_type" => {
                    current = current.named_child(0)?;
                }
                "generic_type" => {
                    current = current.child_by_field_name("type")?;
                }
                "type_identifier" => {
                    let name = state.node_text(current);
                    if matches!(name.as_str(), "any" | "comparable" | "error" | "nil") {
                        return None;
                    }
                    return Some(name);
                }
                "qualified_type" => {
                    let pkg = current.child_by_field_name("package")?;
                    let name = current.child_by_field_name("name")?;
                    return Some(format!(
                        "{}.{}",
                        state.node_text(pkg),
                        state.node_text(name)
                    ));
                }
                _ => return None,
            }
        }
    }

    /// Bind named return parameters from a function, method, or closure signature.
    fn bind_result_parameters(state: &ExtractionState, node: TsNode<'_>, scopes: &mut GoScopes) {
        if let Some(result) = node.child_by_field_name("result") {
            if result.kind() == "parameter_list" {
                Self::bind_parameter_list(state, result, scopes);
            }
        }
    }

    /// Bind all named parameters in a `parameter_list` into the top scope.
    fn bind_parameter_list(state: &ExtractionState, params: TsNode<'_>, scopes: &mut GoScopes) {
        let mut cursor = params.walk();
        if !cursor.goto_first_child() {
            return;
        }
        loop {
            let child = cursor.node();
            match child.kind() {
                "parameter_declaration" => {
                    let type_name = child
                        .child_by_field_name("type")
                        .and_then(|ty| Self::extract_go_type_name(state, ty));
                    let mut inner = child.walk();
                    if inner.goto_first_child() {
                        loop {
                            if inner.field_name() == Some("name") {
                                let name_node = inner.node();
                                if name_node.kind() == "identifier" {
                                    scopes.bind(state.node_text(name_node), type_name.clone());
                                }
                            }
                            if !inner.goto_next_sibling() {
                                break;
                            }
                        }
                    }
                }
                "variadic_parameter_declaration" => {
                    // Variadic parameters have slice type `[]T`, so shadow any
                    // outer binding with an unknown type.
                    if let Some(name_node) = child.child_by_field_name("name") {
                        if name_node.kind() == "identifier" {
                            scopes.bind(state.node_text(name_node), None);
                        }
                    }
                }
                _ => {}
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }

    /// Infer a static type spelling from an initializer expression (`T{}`,
    /// `&T{}`, `x.(T)`). Returns `None` for call expressions and unknown forms.
    fn infer_expr_type(state: &ExtractionState, expr: TsNode<'_>) -> Option<String> {
        let mut current = expr;
        loop {
            match current.kind() {
                "parenthesized_expression" => {
                    current = current.named_child(0)?;
                }
                "unary_expression" => {
                    let op = current
                        .child_by_field_name("operator")
                        .map(|n| state.node_text(n));
                    if matches!(op.as_deref(), Some("&" | "*")) {
                        current = current.child_by_field_name("operand")?;
                    } else {
                        return None;
                    }
                }
                "composite_literal" | "type_assertion_expression" => {
                    let ty = current.child_by_field_name("type")?;
                    return Self::extract_go_type_name(state, ty);
                }
                _ => return None,
            }
        }
    }

    /// Collect named `expression_list` children into a vec.
    fn named_list_items(list: TsNode<'_>) -> Vec<TsNode<'_>> {
        let mut items = Vec::new();
        let mut cursor = list.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.is_named() {
                    items.push(child);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        items
    }

    /// Bind variables declared by a `short_var_declaration` (`a, b := ...`).
    fn bind_short_var_decl(state: &ExtractionState, decl: TsNode<'_>, scopes: &mut GoScopes) {
        let (Some(left), Some(right)) = (
            decl.child_by_field_name("left"),
            decl.child_by_field_name("right"),
        ) else {
            return;
        };
        let lhs = Self::named_list_items(left);
        let rhs = Self::named_list_items(right);
        // Handle `q, ok := x.(Querier)` where a single type assertion binds
        // the asserted type to the first variable and bool to the second.
        if lhs.len() == 2 && rhs.len() == 1 {
            let inferred = Self::infer_expr_type(state, rhs[0]);
            if lhs[0].kind() == "identifier" {
                let is_assert =
                    Self::unwrap_paren_node(rhs[0]).kind() == "type_assertion_expression";
                scopes.bind(
                    state.node_text(lhs[0]),
                    if is_assert { inferred } else { None },
                );
            }
            if lhs[1].kind() == "identifier" {
                scopes.bind(state.node_text(lhs[1]), None);
            }
            return;
        }
        if lhs.len() == rhs.len() {
            for (l, r) in lhs.into_iter().zip(rhs) {
                if l.kind() == "identifier" {
                    scopes.bind(state.node_text(l), Self::infer_expr_type(state, r));
                }
            }
        } else {
            for l in lhs {
                if l.kind() == "identifier" {
                    scopes.bind(state.node_text(l), None);
                }
            }
        }
    }

    fn unwrap_paren_node(mut node: TsNode<'_>) -> TsNode<'_> {
        while node.kind() == "parenthesized_expression" {
            let Some(inner) = node.named_child(0) else {
                break;
            };
            node = inner;
        }
        node
    }

    /// True if a `range_clause` or `receive_statement` uses `:=` declaration syntax.
    fn is_short_decl_node(node: TsNode<'_>) -> bool {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                if cursor.node().kind() == ":=" {
                    return true;
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        false
    }

    /// Shadow identifiers declared by `left` in a `range_clause` or `receive_statement`.
    fn shadow_decl_list(state: &ExtractionState, node: TsNode<'_>, scopes: &mut GoScopes) {
        if !Self::is_short_decl_node(node) {
            return;
        }
        let Some(left) = node.child_by_field_name("left") else {
            return;
        };
        for item in Self::named_list_items(left) {
            if item.kind() == "identifier" {
                scopes.bind(state.node_text(item), None);
            }
        }
    }

    fn collect_function_type_parameters(
        state: &ExtractionState,
        node: TsNode<'_>,
        scopes: &mut GoScopes,
    ) {
        let Some(params) = node.child_by_field_name("type_parameters") else {
            return;
        };
        let mut cursor = params.walk();
        for param in params.named_children(&mut cursor) {
            let mut names = param.walk();
            for name in param.children_by_field_name("name", &mut names) {
                scopes.type_parameters.insert(state.node_text(name));
            }
        }
    }

    fn collect_receiver_type_parameters(
        state: &ExtractionState,
        receiver: TsNode<'_>,
        scopes: &mut GoScopes,
    ) {
        let Some(mut ty) = receiver
            .named_child(0)
            .and_then(|param| param.child_by_field_name("type"))
        else {
            return;
        };
        if ty.kind() == "pointer_type" {
            let Some(inner) = ty.named_child(0) else {
                return;
            };
            ty = inner;
        }
        let Some(args) = ty.child_by_field_name("type_arguments") else {
            return;
        };
        let mut cursor = args.walk();
        for arg in args.named_children(&mut cursor) {
            if let Some(name) = arg
                .named_child(0)
                .filter(|node| node.kind() == "type_identifier")
            {
                scopes.type_parameters.insert(state.node_text(name));
            }
        }
    }

    /// Build a receiver call target `Type[::field]*::Method` when the operand
    /// root has a known static type. `[T]` denotes a type parameter whose
    /// constraint method set is not resolved.
    fn typed_selector_ref(
        state: &ExtractionState,
        selector: TsNode<'_>,
        scopes: &GoScopes,
    ) -> Option<String> {
        let field = selector.child_by_field_name("field")?;
        let method = state.node_text(field);
        let mut current = selector.child_by_field_name("operand")?;
        let mut fields = Vec::new();
        let root_type = loop {
            match current.kind() {
                "parenthesized_expression" => {
                    current = current.named_child(0)?;
                }
                "unary_expression" => {
                    let op = current
                        .child_by_field_name("operator")
                        .map(|n| state.node_text(n));
                    if matches!(op.as_deref(), Some("&" | "*")) {
                        current = current.child_by_field_name("operand")?;
                    } else {
                        return None;
                    }
                }
                "selector_expression" => {
                    if fields.len() >= MAX_RECEIVER_CHAIN_DEPTH {
                        return None;
                    }
                    let f = current.child_by_field_name("field")?;
                    fields.push(state.node_text(f));
                    current = current.child_by_field_name("operand")?;
                }
                "identifier" => {
                    let root_name = state.node_text(current);
                    break scopes.lookup(&root_name)?.to_string();
                }
                "composite_literal" | "type_assertion_expression" => {
                    break Self::infer_expr_type(state, current)?;
                }
                _ => return None,
            }
        };
        let mut ref_name = if scopes.type_parameters.contains(&root_type) {
            format!("[{root_type}]")
        } else {
            root_type
        };
        for field in fields.into_iter().rev() {
            ref_name.push_str("::");
            ref_name.push_str(&field);
        }
        ref_name.push_str("::");
        ref_name.push_str(&method);
        Some(ref_name)
    }

    /// Extract type parameters (generics) from a function or method declaration.
    fn extract_type_params(state: &mut ExtractionState, node: TsNode<'_>, parent_id: &str) {
        if let Some(type_params) = find_child_by_kind(node, "type_parameter_list") {
            let mut cursor = type_params.walk();
            if cursor.goto_first_child() {
                loop {
                    let child = cursor.node();
                    if child.kind() == "type_parameter_declaration" {
                        // Each type_parameter_declaration has an identifier for the param name.
                        if let Some(ident) = find_child_by_kind(child, "identifier") {
                            let name = state.node_text(ident);
                            let start_line = child.start_position().row as u32;
                            let end_line = child.end_position().row as u32;
                            let start_column = child.start_position().column as u32;
                            let end_column = child.end_position().column as u32;
                            let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
                            let id = generate_node_id(
                                &state.file_path,
                                &NodeKind::GenericParam,
                                &name,
                                start_line,
                            );
                            let text = state.node_text(child);

                            let graph_node = Node {
                                id: id.clone(),
                                kind: NodeKind::GenericParam,
                                name,
                                qualified_name,
                                file_path: state.file_path.clone(),
                                start_line,
                                attrs_start_line: start_line,
                                end_line,
                                start_column,
                                end_column,
                                signature: Some(text.trim().to_string()),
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

                            // Contains edge from the function/method.
                            state.edges.push(Edge {
                                source: parent_id.to_string(),
                                target: id,
                                kind: EdgeKind::Contains,
                                line: Some(start_line),
                                resolved_by: None,
                            });
                        }
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
    }

    /// Recursively walk an expression subtree and create unresolved references
    /// for everything that points at a definition: `call_expression` callees
    /// (Calls), function names used as *values* in composite literals and call
    /// arguments (Uses), and the base name of `generic_type` instantiations
    /// (Uses). Without the value/generic references, live functions wired up as
    /// registry entries, handlers, middleware, or called generically are
    /// flagged as dead code (#148).
    fn extract_call_sites(state: &mut ExtractionState, node: TsNode<'_>, fn_node_id: &str) {
        let mut scopes = GoScopes::new();
        Self::extract_call_sites_with_scopes(state, node, fn_node_id, &mut scopes);
    }

    fn extract_call_sites_with_scopes(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        fn_node_id: &str,
        scopes: &mut GoScopes,
    ) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "block"
                    | "for_statement"
                    | "expression_switch_statement"
                    | "expression_case"
                    | "default_case"
                    | "communication_case" => {
                        scopes.push();
                        Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
                        scopes.pop();
                    }
                    "func_literal" => {
                        scopes.push();
                        if let Some(params) = child.child_by_field_name("parameters") {
                            Self::bind_parameter_list(state, params, scopes);
                        }
                        Self::bind_result_parameters(state, child, scopes);
                        if let Some(body) = child.child_by_field_name("body") {
                            Self::extract_call_sites_with_scopes(state, body, fn_node_id, scopes);
                        }
                        scopes.pop();
                    }
                    "if_statement" => {
                        scopes.push();
                        if let Some(init) = child.child_by_field_name("initializer") {
                            Self::visit_scoped_child(state, init, fn_node_id, scopes);
                        }
                        if let Some(cond) = child.child_by_field_name("condition") {
                            Self::visit_scoped_child(state, cond, fn_node_id, scopes);
                        }
                        if let Some(cons) = child.child_by_field_name("consequence") {
                            Self::visit_scoped_child(state, cons, fn_node_id, scopes);
                        }
                        if let Some(alt) = child.child_by_field_name("alternative") {
                            Self::visit_scoped_child(state, alt, fn_node_id, scopes);
                        }
                        scopes.pop();
                    }
                    "for_clause" => {
                        if let Some(init) = child.child_by_field_name("initializer") {
                            Self::visit_scoped_child(state, init, fn_node_id, scopes);
                        }
                        if let Some(cond) = child.child_by_field_name("condition") {
                            Self::visit_scoped_child(state, cond, fn_node_id, scopes);
                        }
                        if let Some(update) = child.child_by_field_name("update") {
                            Self::visit_scoped_child(state, update, fn_node_id, scopes);
                        }
                    }
                    "range_clause" | "receive_statement" => {
                        if let Some(right) = child.child_by_field_name("right") {
                            Self::visit_scoped_child(state, right, fn_node_id, scopes);
                        }
                        Self::shadow_decl_list(state, child, scopes);
                    }
                    "type_switch_statement" => {
                        Self::visit_type_switch(state, child, fn_node_id, scopes);
                    }
                    "short_var_declaration" => {
                        // Evaluate RHS in the enclosing scope before binding LHS.
                        if let Some(right) = child.child_by_field_name("right") {
                            Self::extract_call_sites_with_scopes(state, right, fn_node_id, scopes);
                        }
                        Self::bind_short_var_decl(state, child, scopes);
                    }
                    "var_spec" => {
                        if let Some(value) = child.child_by_field_name("value") {
                            Self::extract_call_sites_with_scopes(state, value, fn_node_id, scopes);
                        }
                        Self::bind_var_spec(state, child, scopes);
                    }
                    "call_expression" => {
                        Self::visit_call_expression(state, child, fn_node_id, scopes);
                    }
                    // `argument_list` — a bare `identifier` or `selector_expression`
                    // passed as an argument is a function/value reference
                    // (`mux.HandleFunc("GET /x", HandleX)`), not a call.
                    "argument_list" => {
                        Self::extract_value_refs_from_list(state, child, fn_node_id);
                        Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
                    }
                    // `literal_element` — a bare identifier/selector inside a
                    // composite or slice literal (`[]func(){applyA, applyB}`,
                    // struct field values) is a value reference.
                    "literal_element" => {
                        Self::extract_value_ref(state, child, fn_node_id);
                        Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
                    }
                    // `generic_type` — a generic instantiation such as
                    // `slices2.Distinct[int]` mis-parses as a type (and a
                    // generic *call* parses as a `type_conversion_expression`
                    // wrapping it), so the call is never seen. Emit a Uses
                    // reference to the base name to keep the target alive.
                    "generic_type" => {
                        Self::extract_generic_base_ref(state, child, fn_node_id);
                        Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
                    }
                    _ => {
                        // Recurse into everything else, including function
                        // literals — a function called only inside a closure
                        // (goroutine, handler) is still very much alive.
                        Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Visit a single AST node directly through the scoped call-site rules.
    fn visit_scoped_child(
        state: &mut ExtractionState,
        child: TsNode<'_>,
        fn_node_id: &str,
        scopes: &mut GoScopes,
    ) {
        match child.kind() {
            "short_var_declaration" => {
                if let Some(right) = child.child_by_field_name("right") {
                    Self::extract_call_sites_with_scopes(state, right, fn_node_id, scopes);
                }
                Self::bind_short_var_decl(state, child, scopes);
            }
            "var_spec" => {
                if let Some(value) = child.child_by_field_name("value") {
                    Self::extract_call_sites_with_scopes(state, value, fn_node_id, scopes);
                }
                Self::bind_var_spec(state, child, scopes);
            }
            "block" => {
                scopes.push();
                Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
                scopes.pop();
            }
            "if_statement" => {
                scopes.push();
                if let Some(init) = child.child_by_field_name("initializer") {
                    Self::visit_scoped_child(state, init, fn_node_id, scopes);
                }
                if let Some(cond) = child.child_by_field_name("condition") {
                    Self::visit_scoped_child(state, cond, fn_node_id, scopes);
                }
                if let Some(cons) = child.child_by_field_name("consequence") {
                    Self::visit_scoped_child(state, cons, fn_node_id, scopes);
                }
                if let Some(alt) = child.child_by_field_name("alternative") {
                    Self::visit_scoped_child(state, alt, fn_node_id, scopes);
                }
                scopes.pop();
            }
            "call_expression" => {
                Self::visit_call_expression(state, child, fn_node_id, scopes);
            }
            _ => {
                Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
            }
        }
    }

    /// Emit typed-receiver, bare-name, and selector refs for a `call_expression`,
    /// placed at the exact same `(line, column)` so the resolver suppresses the
    /// untyped siblings when the typed ref resolves (#132).
    fn visit_call_expression(
        state: &mut ExtractionState,
        child: TsNode<'_>,
        fn_node_id: &str,
        scopes: &mut GoScopes,
    ) {
        let callee = child
            .child_by_field_name("function")
            .or_else(|| child.named_child(0));
        if let Some(callee) = callee {
            let line = child.start_position().row as u32;
            let column = child.start_position().column as u32;
            if callee.kind() == "selector_expression" {
                if let Some(typed_ref) = Self::typed_selector_ref(state, callee, scopes) {
                    let is_type_parameter = typed_ref.starts_with('[');
                    state.unresolved_refs.push(UnresolvedRef {
                        from_node_id: fn_node_id.to_string(),
                        reference_name: typed_ref,
                        reference_kind: EdgeKind::Calls,
                        line,
                        column,
                        file_path: state.file_path.clone(),
                    });
                    if is_type_parameter {
                        // Keep the unresolved call without loose sibling refs that
                        // could bind it to a package method of the same name.
                        Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
                        return;
                    }
                }
            }
            let callee_name = state.node_text(callee);
            if let Some(bare_name) = callee_name.rsplit('.').next() {
                if bare_name != callee_name {
                    state.unresolved_refs.push(UnresolvedRef {
                        from_node_id: fn_node_id.to_string(),
                        reference_name: bare_name.to_string(),
                        reference_kind: EdgeKind::Calls,
                        line,
                        column,
                        file_path: state.file_path.clone(),
                    });
                }
            }
            state.unresolved_refs.push(UnresolvedRef {
                from_node_id: fn_node_id.to_string(),
                reference_name: callee_name,
                reference_kind: EdgeKind::Calls,
                line,
                column,
                file_path: state.file_path.clone(),
            });
        }
        Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
    }

    fn visit_type_switch(
        state: &mut ExtractionState,
        switch_node: TsNode<'_>,
        fn_node_id: &str,
        scopes: &mut GoScopes,
    ) {
        scopes.push();
        if let Some(init) = switch_node.child_by_field_name("initializer") {
            Self::visit_scoped_child(state, init, fn_node_id, scopes);
        }
        if let Some(value) = switch_node.child_by_field_name("value") {
            Self::visit_scoped_child(state, value, fn_node_id, scopes);
        }
        let alias_name = switch_node
            .child_by_field_name("alias")
            .map(Self::named_list_items)
            .and_then(|items| {
                if items.len() == 1 && items[0].kind() == "identifier" {
                    Some(state.node_text(items[0]))
                } else {
                    None
                }
            });
        let mut cursor = switch_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "type_case" => {
                        scopes.push();
                        if let Some(alias) = &alias_name {
                            let mut case_types = Vec::new();
                            let mut inner = child.walk();
                            if inner.goto_first_child() {
                                loop {
                                    if inner.field_name() == Some("type") && inner.node().is_named()
                                    {
                                        case_types.push(inner.node());
                                    }
                                    if !inner.goto_next_sibling() {
                                        break;
                                    }
                                }
                            }
                            let bound = if case_types.len() == 1 {
                                Self::extract_go_type_name(state, case_types[0])
                            } else {
                                None
                            };
                            scopes.bind(alias.clone(), bound);
                        }
                        Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
                        scopes.pop();
                    }
                    "default_case" => {
                        scopes.push();
                        if let Some(alias) = &alias_name {
                            scopes.bind(alias.clone(), None);
                        }
                        Self::extract_call_sites_with_scopes(state, child, fn_node_id, scopes);
                        scopes.pop();
                    }
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        scopes.pop();
    }

    /// Bind variables declared by a local `var_spec` (`var q Querier`,
    /// `var q = noopQuerier{}`).
    fn bind_var_spec(state: &ExtractionState, spec: TsNode<'_>, scopes: &mut GoScopes) {
        let mut names = Vec::new();
        let mut cursor = spec.walk();
        if cursor.goto_first_child() {
            loop {
                if cursor.field_name() == Some("name") && cursor.node().kind() == "identifier" {
                    names.push(cursor.node());
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        if let Some(ty) = spec.child_by_field_name("type") {
            let type_name = Self::extract_go_type_name(state, ty);
            for name in names {
                scopes.bind(state.node_text(name), type_name.clone());
            }
            return;
        }
        if let Some(value) = spec.child_by_field_name("value") {
            let rhs = Self::named_list_items(value);
            if names.len() == rhs.len() {
                for (name, expr) in names.into_iter().zip(rhs) {
                    scopes.bind(state.node_text(name), Self::infer_expr_type(state, expr));
                }
                return;
            }
        }
        for name in names {
            scopes.bind(state.node_text(name), None);
        }
    }

    /// Emit a Uses reference for each direct `identifier` / `selector_expression`
    /// child of an `argument_list` (a function or value passed by name).
    fn extract_value_refs_from_list(
        state: &mut ExtractionState,
        list: TsNode<'_>,
        fn_node_id: &str,
    ) {
        let mut cursor = list.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                Self::push_value_ref(state, child, fn_node_id);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Emit a Uses reference for a `literal_element` whose value is a bare
    /// `identifier` / `selector_expression`.
    fn extract_value_ref(state: &mut ExtractionState, elem: TsNode<'_>, fn_node_id: &str) {
        if let Some(child) = elem.named_child(0) {
            Self::push_value_ref(state, child, fn_node_id);
        }
    }

    /// If `node` is an `identifier` or `selector_expression`, push a Uses
    /// reference to the (bare) name it refers to.
    fn push_value_ref(state: &mut ExtractionState, node: TsNode<'_>, fn_node_id: &str) {
        let name = match node.kind() {
            "identifier" => state.node_text(node),
            "selector_expression" => match find_child_by_kind(node, "field_identifier") {
                Some(field) => state.node_text(field),
                None => return,
            },
            _ => return,
        };
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id: fn_node_id.to_string(),
            reference_name: name,
            reference_kind: EdgeKind::Uses,
            line: node.start_position().row as u32,
            column: node.start_position().column as u32,
            file_path: state.file_path.clone(),
        });
    }

    /// Emit a Uses reference to the base name of a `generic_type` node, e.g.
    /// `Distinct` from `slices2.Distinct[int]` or `List` from `List[T]`.
    fn extract_generic_base_ref(state: &mut ExtractionState, node: TsNode<'_>, fn_node_id: &str) {
        // The base is either a `type_identifier` child or a `qualified_type`
        // (`package_identifier` + `type_identifier`).
        let base_name = find_child_by_kind(node, "type_identifier")
            .map(|n| state.node_text(n))
            .or_else(|| {
                find_child_by_kind(node, "qualified_type")
                    .and_then(|q| find_child_by_kind(q, "type_identifier"))
                    .map(|n| state.node_text(n))
            });
        if let Some(name) = base_name {
            state.unresolved_refs.push(UnresolvedRef {
                from_node_id: fn_node_id.to_string(),
                reference_name: name,
                reference_kind: EdgeKind::Uses,
                line: node.start_position().row as u32,
                column: node.start_position().column as u32,
                file_path: state.file_path.clone(),
            });
        }
    }

    /// Extract the function/method signature (everything up to the body `{`).
    fn extract_signature(state: &ExtractionState, node: TsNode<'_>) -> String {
        let text = state.node_text(node);
        if let Some(brace_pos) = text.find('{') {
            text[..brace_pos].trim().to_string()
        } else {
            text.trim().to_string()
        }
    }

    /// Extract docstrings from preceding comment nodes.
    fn extract_docstring(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let mut comments = Vec::new();
        let mut current = node.prev_named_sibling();
        while let Some(sibling) = current {
            if sibling.kind() == "comment" {
                let text = state.node_text(sibling);
                comments.push(text);
                current = sibling.prev_named_sibling();
            } else {
                break;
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

    /// Strip comment markers from a single Go comment text.
    fn clean_comment(comment: &str) -> String {
        let trimmed = comment.trim();
        if let Some(stripped) = trimmed.strip_prefix("//") {
            stripped.strip_prefix(' ').unwrap_or(stripped).to_string()
        } else if trimmed.starts_with("/*") && trimmed.ends_with("*/") {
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

    /// Determine Go visibility: uppercase first character means exported (Pub),
    /// lowercase means unexported (Private).
    fn go_visibility(name: &str) -> Visibility {
        if name.starts_with(|c: char| c.is_uppercase()) {
            Visibility::Pub
        } else {
            Visibility::Private
        }
    }
}

impl crate::extraction::LanguageExtractor for GoExtractor {
    fn extensions(&self) -> &[&str] {
        &["go"]
    }

    fn language_name(&self) -> &'static str {
        "Go"
    }

    fn extract(&self, file_path: &str, source: &str) -> ExtractionResult {
        GoExtractor::extract_source(file_path, source)
    }
}
