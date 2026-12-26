//! Classes as plain JavaScript writes them (#135).
//!
//! The JavaScript grammar puts the base class directly under `class_heritage`,
//! without TypeScript's `extends_clause`. A class of the same name elsewhere is
//! no evidence for a link, so the base class is looked up among the names of its
//! own file: one from `import` or `require` is recorded with its module, and a
//! name that the file binds to anything but a class is not recorded at all.

use std::collections::HashMap;

use tree_sitter::Node as TsNode;

use super::{ExtractionState, TypeScriptExtractor};
use crate::extraction::ts_state::find_child_by_kind;
use crate::resolution::js_specifier::{ModuleClass, ModuleExport};
use crate::types::{generate_node_id, Edge, EdgeKind, Node, NodeKind, UnresolvedRef, Visibility};

/// Standard JavaScript and DOM global classes that a classic script may extend
/// without importing. They must not link to unrelated same-named user classes
/// in other files unless declared in the same file.
const JS_BUILTIN_BASE_CLASSES: &[&str] = &[
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "URIError",
    "EvalError",
    "AggregateError",
    "Object",
    "Array",
    "Map",
    "Set",
    "WeakMap",
    "WeakSet",
    "Promise",
    "RegExp",
    "Date",
    "Function",
    "HTMLElement",
    "EventTarget",
    "Event",
    "CustomEvent",
    "Node",
    "Element",
];

/// What a name of the file stands for.
#[derive(Clone)]
enum Binding {
    /// A class declared in the file.
    Class,
    /// A module, or one of its exports.
    Import(Import),
    /// Any other value, which is not evidence for a base class.
    Other,
}

#[derive(Clone)]
struct Import {
    specifier: String,
    /// The named export, or `None` for the module itself and its default
    /// export.
    export: Option<String>,
}

impl Import {
    /// `property` of the imported value.
    fn member(&self, property: String) -> Option<Self> {
        if self.export.is_some() {
            return None;
        }
        Some(Self {
            specifier: self.specifier.clone(),
            export: (property != "default").then_some(property),
        })
    }
}

/// The names bound at the top level of a file's JavaScript.
#[derive(Default)]
pub(super) struct JsScope {
    bindings: HashMap<String, Binding>,
    /// Whether the file imports or exports something. The names of other files
    /// are then only visible through an import.
    is_module: bool,
}

impl JsScope {
    /// Adds the bindings of one script. The scripts of a Vue component share
    /// their scope.
    pub(super) fn add_script(&mut self, source: &[u8], root: TsNode<'_>) {
        let mut cursor = root.walk();
        for statement in root.named_children(&mut cursor) {
            self.add_statement(source, statement);
        }
    }

    fn add_statement(&mut self, source: &[u8], statement: TsNode<'_>) {
        match statement.kind() {
            "import_statement" => {
                self.is_module = true;
                self.add_import(source, statement);
            }
            "export_statement" => {
                self.is_module = true;
                if let Some(declaration) = statement.child_by_field_name("declaration") {
                    self.add_statement(source, declaration);
                }
            }
            "class_declaration" => self.bind_name(source, statement, Binding::Class),
            "function_declaration" | "generator_function_declaration" => {
                self.bind_name(source, statement, Binding::Other);
            }
            "lexical_declaration" | "variable_declaration" => {
                let mut cursor = statement.walk();
                for declarator in statement.named_children(&mut cursor) {
                    self.add_declarator(source, declarator);
                }
            }
            "expression_statement" => {
                self.is_module |= find_child_by_kind(statement, "assignment_expression")
                    .and_then(|assignment| assignment.child_by_field_name("left"))
                    .is_some_and(|left| is_commonjs_export(&text(source, left)));
            }
            _ => {}
        }
    }

    fn bind_name(&mut self, source: &[u8], declaration: TsNode<'_>, binding: Binding) {
        if let Some(name) = declaration.child_by_field_name("name") {
            self.bindings.insert(text(source, name), binding);
        }
    }

    fn add_import(&mut self, source: &[u8], statement: TsNode<'_>) {
        let (Some(module), Some(clause)) = (
            statement.child_by_field_name("source"),
            find_child_by_kind(statement, "import_clause"),
        ) else {
            return;
        };
        let module = Import {
            specifier: string_value(source, module),
            export: None,
        };
        let mut cursor = clause.walk();
        for child in clause.named_children(&mut cursor) {
            match child.kind() {
                "identifier" => {
                    let binding = Binding::Import(module.clone());
                    self.bindings.insert(text(source, child), binding);
                }
                "namespace_import" => {
                    if let Some(name) = find_child_by_kind(child, "identifier") {
                        let binding = Binding::Import(module.clone());
                        self.bindings.insert(text(source, name), binding);
                    }
                }
                "named_imports" => {
                    let mut specifiers = child.walk();
                    for specifier in child.named_children(&mut specifiers) {
                        let Some(name) = specifier.child_by_field_name("name") else {
                            continue;
                        };
                        let local = specifier.child_by_field_name("alias").unwrap_or(name);
                        let import = module.member(string_value(source, name));
                        self.bind_import(text(source, local), import);
                    }
                }
                _ => {}
            }
        }
    }

    fn bind_import(&mut self, local: String, import: Option<Import>) {
        let binding = import.map_or(Binding::Other, Binding::Import);
        self.bindings.insert(local, binding);
    }

    fn add_declarator(&mut self, source: &[u8], declarator: TsNode<'_>) {
        let Some(name) = declarator.child_by_field_name("name") else {
            return;
        };
        let value = declarator.child_by_field_name("value");
        let import = value.and_then(|value| self.import_of(source, value));
        self.is_module |= import.is_some();
        match name.kind() {
            "identifier" if value.is_some_and(|value| value.kind() == "class") => {
                self.bindings.insert(text(source, name), Binding::Class);
            }
            "identifier" => self.bind_import(text(source, name), import),
            "object_pattern" => {
                let mut cursor = name.walk();
                for property in name.named_children(&mut cursor) {
                    self.add_destructured(source, property, import.as_ref());
                }
            }
            _ => {}
        }
    }

    /// `{ Base }` and `{ Base: Local }`, each with or without a default value.
    fn add_destructured(&mut self, source: &[u8], property: TsNode<'_>, from: Option<&Import>) {
        let without_default = |node: TsNode<'_>| {
            if matches!(
                node.kind(),
                "object_assignment_pattern" | "assignment_pattern"
            ) {
                text(source, node.child_by_field_name("left").unwrap_or(node))
            } else {
                text(source, node)
            }
        };
        let (exported, local) = if property.kind() == "pair_pattern" {
            let (Some(key), Some(value)) = (
                property.child_by_field_name("key"),
                property.child_by_field_name("value"),
            ) else {
                return;
            };
            (string_value(source, key), without_default(value))
        } else {
            let name = without_default(property);
            (name.clone(), name)
        };
        self.bind_import(local, from.and_then(|module| module.member(exported)));
    }

    /// The import that an expression evaluates to: `require("./m")`, a name
    /// bound to an import, or a property of either.
    fn import_of(&self, source: &[u8], expression: TsNode<'_>) -> Option<Import> {
        match expression.kind() {
            "identifier" => match self.bindings.get(&text(source, expression))? {
                Binding::Import(import) => Some(import.clone()),
                Binding::Class | Binding::Other => None,
            },
            "member_expression" => {
                let object = expression.child_by_field_name("object")?;
                let property = expression.child_by_field_name("property")?;
                self.import_of(source, object)?
                    .member(text(source, property))
            }
            "call_expression" => {
                let function = expression.child_by_field_name("function")?;
                if function.kind() != "identifier" || text(source, function) != "require" {
                    return None;
                }
                let arguments = expression.child_by_field_name("arguments")?;
                let specifier = arguments.named_child(0)?;
                (specifier.kind() == "string").then(|| Import {
                    specifier: string_value(source, specifier),
                    export: None,
                })
            }
            _ => None,
        }
    }

    /// The reference to record for the base class `expression`. `None` when the
    /// source does not name one, as in `extends mixin(Base)`.
    fn base_reference(&self, source: &[u8], expression: TsNode<'_>) -> Option<String> {
        let name = text(source, expression);
        if let Some(Import { specifier, export }) = self.import_of(source, expression) {
            let export = match &export {
                Some(name) => ModuleExport::Named(name),
                None => ModuleExport::Default { local: &name },
            };
            let class = ModuleClass {
                specifier: &specifier,
                export,
            };
            return Some(class.to_reference());
        }
        if expression.kind() != "identifier" {
            return None;
        }
        match self.bindings.get(&name) {
            Some(Binding::Class) => Some(name),
            Some(_) => None,
            // Scripts share their global names, except standard built-in
            // globals (unless declared in the same file above). In a module,
            // an unknown name is one of the platform, such as `Error`.
            None => (!self.is_module && !JS_BUILTIN_BASE_CLASSES.contains(&name.as_str()))
                .then_some(name),
        }
    }
}

fn text(source: &[u8], node: TsNode<'_>) -> String {
    node.utf8_text(source).unwrap_or_default().to_string()
}

fn string_value(source: &[u8], node: TsNode<'_>) -> String {
    text(source, node)
        .trim_matches(['\'', '"', '`'])
        .to_string()
}

/// The expression in `node`, without the parentheses that formatters put around
/// a long base class.
fn inner_expression(node: TsNode<'_>) -> Option<TsNode<'_>> {
    let mut cursor = node.walk();
    let mut children = node.named_children(&mut cursor);
    let expression = children.find(|child| child.kind() != "comment")?;
    if expression.kind() == "parenthesized_expression" {
        return inner_expression(expression);
    }
    Some(expression)
}

/// `exports`, `module.exports` or a property of one of them.
fn is_commonjs_export(target: &str) -> bool {
    ["exports", "module.exports"].iter().any(|exports| {
        target
            .strip_prefix(exports)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// Records the base class of a JavaScript class.
pub(super) fn visit_heritage(state: &mut ExtractionState, heritage: TsNode<'_>, class_id: &str) {
    let Some(base) = inner_expression(heritage) else {
        return;
    };
    let Some(reference_name) = state
        .js_scope
        .as_ref()
        .and_then(|scope| scope.base_reference(&state.source, base))
    else {
        return;
    };
    state.unresolved_refs.push(UnresolvedRef {
        from_node_id: class_id.to_string(),
        reference_name,
        reference_kind: EdgeKind::Extends,
        line: base.start_position().row as u32,
        column: base.start_position().column as u32,
        file_path: state.file_path.clone(),
    });
}

/// Whether every `variable_declarator` in `declaration` assigns a class
/// expression (so `export var A = class {}` is not recorded as a non-class
/// export).
pub(super) fn declaration_is_only_classes(declaration: TsNode<'_>) -> bool {
    let mut cursor = declaration.walk();
    for child in declaration.named_children(&mut cursor) {
        if child.kind() != "variable_declarator" {
            continue;
        }
        let is_class = child
            .child_by_field_name("value")
            .is_some_and(|value| value.kind() == "class");
        if !is_class {
            return false;
        }
    }
    true
}

/// Returns the specifier of a `require("...")` call (or `require("...").Prop`
/// member access), if `expression` has that shape.
fn require_specifier(source: &[u8], expression: TsNode<'_>) -> Option<String> {
    match expression.kind() {
        "call_expression" => {
            let function = expression.child_by_field_name("function")?;
            if function.kind() != "identifier" || text(source, function) != "require" {
                return None;
            }
            let arguments = expression.child_by_field_name("arguments")?;
            let specifier = arguments.named_child(0)?;
            (specifier.kind() == "string").then(|| string_value(source, specifier))
        }
        "member_expression" => {
            let object = expression.child_by_field_name("object")?;
            require_specifier(source, object)
        }
        _ => None,
    }
}

/// Extracts calls in a class expression's heritage clause and non-method body
/// members (such as field initializers) and attributes them to `class_id`.
fn extract_class_outer_calls(state: &mut ExtractionState, class: TsNode<'_>, class_id: &str) {
    let mut cursor = class.walk();
    for part in class.named_children(&mut cursor) {
        if part.kind() != "class_body" {
            TypeScriptExtractor::extract_call_sites(state, part, class_id);
            continue;
        }
        let mut members = part.walk();
        for member in part.named_children(&mut members) {
            if member.kind() != "method_definition" {
                TypeScriptExtractor::extract_call_sites(state, member, class_id);
            }
        }
    }
}

/// Records a `let`/`var` `require(...)` binding as a `Use` node so `CommonJS`
/// barrel re-exports see it identically during fresh indexing and `sync`.
fn emit_require_use(state: &mut ExtractionState, declarator: TsNode<'_>, specifier: String) {
    let start_line = declarator.start_position().row as u32;
    let signature = state.node_text(declarator).trim().to_string();
    let qualified_name = format!("{}::{}", state.qualified_prefix(), specifier);
    let id = generate_node_id(&state.file_path, &NodeKind::Use, &specifier, start_line);
    let visibility = if state.in_export {
        Visibility::Pub
    } else {
        Visibility::Private
    };
    state.nodes.push(Node {
        id: id.clone(),
        kind: NodeKind::Use,
        name: specifier,
        qualified_name,
        file_path: state.file_path.clone(),
        start_line,
        attrs_start_line: start_line,
        end_line: declarator.end_position().row as u32,
        start_column: declarator.start_position().column as u32,
        end_column: declarator.end_position().column as u32,
        signature: Some(signature),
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
    });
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

/// Extracts the class of `const A = class extends B {}` under the name `A`, or
/// records a `let`/`var` `require(...)` binding for `CommonJS` re-exports.
/// Returns whether the declarator was handled.
pub(super) fn visit_declarator(state: &mut ExtractionState, declarator: TsNode<'_>) -> bool {
    if state.js_scope.is_none() {
        return false;
    }
    let Some(name) = declarator.child_by_field_name("name") else {
        return false;
    };
    let Some(class) = find_child_by_kind(declarator, "class") else {
        let is_const = declarator
            .parent()
            .is_some_and(|parent| TypeScriptExtractor::has_child_kind(parent, "const"));
        if !is_const {
            if let Some(specifier) = declarator
                .child_by_field_name("value")
                .and_then(|value| require_specifier(&state.source, value))
            {
                emit_require_use(state, declarator, specifier);
                return true;
            }
        }
        return false;
    };
    let name = state.node_text(name);
    let id = TypeScriptExtractor::visit_named_class(state, class, name, declarator);
    // The calls outside the methods, as in `class extends mixin(B) {}`, belong
    // to the name, like those in the value of any other constant.
    extract_class_outer_calls(state, class, &id);
    true
}

/// Extracts the class of `module.exports = class {}`, `exports.A = class {}`
/// or `Owner.Part = class OwnerPart {}`, or records `CommonJS` re-export
/// assignments (`module.exports = require('./base')`, `exports.A = ...`,
/// `module.exports = { A }`). A class's own name wins over the name of the
/// property. Returns whether the statement was handled.
pub(super) fn visit_assignment(state: &mut ExtractionState, statement: TsNode<'_>) -> bool {
    if state.js_scope.is_none() {
        return false;
    }
    let Some(assignment) = find_child_by_kind(statement, "assignment_expression") else {
        return false;
    };
    let (Some(left), Some(right)) = (
        assignment.child_by_field_name("left"),
        assignment.child_by_field_name("right"),
    ) else {
        return false;
    };
    if left.kind() != "member_expression" {
        return false;
    }
    let target = state.node_text(left);
    if right.kind() != "class" {
        if !is_commonjs_export(&target) {
            return false;
        }
        let is_reexport_shape = matches!(right.kind(), "identifier" | "object")
            || require_specifier(&state.source, right).is_some();
        if !is_reexport_shape {
            return false;
        }
        TypeScriptExtractor::emit_export_node(state, statement);
        return true;
    }
    let name = right
        .child_by_field_name("name")
        .or_else(|| {
            (target != "module.exports")
                .then(|| left.child_by_field_name("property"))
                .flatten()
        })
        .map_or_else(|| "<anonymous>".to_string(), |name| state.node_text(name));
    let was_exported = state.in_export;
    state.in_export |= is_commonjs_export(&target);
    let id = TypeScriptExtractor::visit_named_class(state, right, name, statement);
    extract_class_outer_calls(state, right, &id);
    state.in_export = was_exported;
    true
}
