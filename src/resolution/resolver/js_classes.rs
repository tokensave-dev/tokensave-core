//! Resolve JavaScript base classes through the import that names them (#135).

use std::collections::{HashSet, VecDeque};

use super::{
    first_indexed_candidate, qualified_name_without_file_prefix, EdgeKind, HashMap, Node, NodeKind,
    ReferenceResolver, ResolvedBy, ResolvedRef, UnresolvedRef, SCORED_MATCH_CONFIDENCE,
};
use crate::resolution::js_specifier::{
    is_js_family_importer, is_relative_specifier, relative_module_candidates, ModuleClass,
    ModuleExport,
};
use crate::types::Visibility;

/// Maximum number of re-export hops followed when resolving a relative JS
/// import, preventing infinite recursion on cyclic barrels.
const MAX_REEXPORT_DEPTH: usize = 8;

/// Directory names treated as intermediate source roots between a package or
/// root segment and a contiguous module subpath (e.g. `@pkg/foo` matching
/// `packages/pkg/src/foo.js`).
const SOURCE_ROOTS: &[&str] = &["src", "lib", "app", "frontend"];

/// Directory names treated as monorepo workspace roots for two-segment scoped
/// package imports (e.g. `@acme/core` matching `packages/core/src/base.js`).
const WORKSPACE_ROOTS: &[&str] = &["packages", "apps", "libs", "modules"];

/// Final file extensions stripped when matching a specifier against a file path.
const JS_FILE_EXTENSIONS: &[&str] = &[
    ".js", ".mjs", ".cjs", ".jsx", ".vue", ".ts", ".tsx", ".mts", ".cts",
];

/// Modules of the Node.js runtime. Their names are common directory names, but
/// an import of one never means a project file.
const NODE_MODULES: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

#[derive(Clone, Debug)]
struct ModuleBinding {
    specifier: String,
    /// Named export in `specifier`, or `None` for the default export / module.
    export: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct SourceSpan {
    start_line: u32,
    start_column: u32,
    end_line: u32,
    end_column: u32,
}

impl SourceSpan {
    fn from_node(node: &Node) -> Self {
        Self {
            start_line: node.start_line,
            start_column: node.start_column,
            end_line: node.end_line,
            end_column: node.end_column,
        }
    }

    fn contains(self, inner: &Node) -> bool {
        (self.start_line, self.start_column) <= (inner.start_line, inner.start_column)
            && (inner.end_line, inner.end_column) <= (self.end_line, self.end_column)
    }
}

#[derive(Clone, Debug)]
enum ExportSource {
    FromModule(ModuleBinding),
    Local(String),
    /// Explicit `export default class ...` spanning `SourceSpan`, matched
    /// against top-level classes in the same file once all nodes are loaded.
    DefaultClass(SourceSpan),
    /// Explicit `export default <non-class>` that shadows any fallback.
    NonClass,
}

#[derive(Default)]
struct FileExports<'a> {
    classes: Vec<&'a Node>,
    classes_by_name: HashMap<&'a str, Vec<&'a Node>>,
    /// Declared classes not assigned to a `exports.<other>` target.
    direct_by_name: HashMap<&'a str, Vec<&'a Node>>,
    /// Classes assigned to `exports.<prop>` or `module.exports.<prop>`.
    cjs_named_exports: HashMap<String, Vec<&'a Node>>,
    /// Classes assigned to non-CommonJS static members (`Owner.Part = class`).
    member_targets: HashMap<String, Vec<&'a Node>>,
    /// Classes assigned directly to `module.exports = class`.
    cjs_default_exports: Vec<&'a Node>,
    imports: HashMap<String, ModuleBinding>,
    /// Namespace imports (`import * as ns from './mod.js'`) mapped to specifier.
    namespace_imports: HashMap<String, String>,
    named: HashMap<String, ExportSource>,
    wildcards: Vec<String>,
    default_export: Option<ExportSource>,
    /// Exported non-class bindings that shadow `export * from ...`.
    exported_non_class: HashSet<String>,
}

fn push_unique<'a>(list: &mut Vec<&'a Node>, node: &'a Node) {
    if list.last().is_none_or(|prev| prev.id != node.id) {
        list.push(node);
    }
}

fn only_node<'a>(list: Option<&Vec<&'a Node>>) -> Option<&'a Node> {
    list.and_then(|nodes| (nodes.len() == 1).then(|| nodes[0]))
}

fn index_class<'a>(entry: &mut FileExports<'a>, node: &'a Node) {
    entry.classes.push(node);
    entry
        .classes_by_name
        .entry(&node.name)
        .or_default()
        .push(node);
    let targets = assignment_targets(node);
    let mut has_other_cjs = false;
    for target in &targets {
        if target == "module.exports" {
            push_unique(&mut entry.cjs_default_exports, node);
            continue;
        }
        if is_commonjs_target(target) {
            has_other_cjs = true;
            if let Some(prop) = target
                .strip_prefix("exports.")
                .or_else(|| target.strip_prefix("module.exports."))
            {
                let bucket = entry.cjs_named_exports.entry(prop.to_string()).or_default();
                push_unique(bucket, node);
            }
            continue;
        }
        if let Some((_, member)) = target.rsplit_once('.') {
            let bucket = entry.member_targets.entry(member.to_string()).or_default();
            push_unique(bucket, node);
        }
    }
    if !has_other_cjs {
        entry
            .direct_by_name
            .entry(&node.name)
            .or_default()
            .push(node);
    }
}

/// Top-level classes, imports, and re-exports of each JavaScript-family file.
#[derive(Default)]
pub(super) struct JsClasses<'a> {
    by_file: HashMap<&'a str, FileExports<'a>>,
}

impl<'a> JsClasses<'a> {
    pub(super) fn insert(&mut self, node: &'a Node) {
        if !is_js_family_importer(&node.file_path) {
            return;
        }
        let is_top_level = !qualified_name_without_file_prefix(node).contains("::");
        match node.kind {
            NodeKind::Class if is_top_level => {
                let entry = self.by_file.entry(&node.file_path).or_default();
                index_class(entry, node);
            }
            NodeKind::Function | NodeKind::ArrowFunction if is_top_level => {
                let entry = self.by_file.entry(&node.file_path).or_default();
                if node.visibility == Visibility::Pub {
                    entry.exported_non_class.insert(node.name.clone());
                }
            }
            NodeKind::Const if is_top_level => {
                let entry = self.by_file.entry(&node.file_path).or_default();
                let is_pub = node.visibility == Visibility::Pub;
                if let Some(sig) = node.signature.as_deref() {
                    parse_const_binding(sig, entry, is_pub);
                } else if is_pub && node.name != "<anonymous>" {
                    entry.exported_non_class.insert(node.name.clone());
                }
            }
            NodeKind::Use => {
                let Some(sig) = node.signature.as_deref() else {
                    return;
                };
                let entry = self.by_file.entry(&node.file_path).or_default();
                if starts_with_keyword(sig, "import") {
                    parse_import_statement(sig, entry);
                } else if sig.contains("require") {
                    parse_const_binding(sig, entry, node.visibility == Visibility::Pub);
                }
            }
            NodeKind::Export => {
                let Some(sig) = node.signature.as_deref() else {
                    return;
                };
                let entry = self.by_file.entry(&node.file_path).or_default();
                let stripped = strip_js_comments(sig);
                let trimmed = stripped.trim();
                if starts_with_keyword(trimmed, "export") {
                    parse_export_statement(trimmed, SourceSpan::from_node(node), entry);
                } else {
                    parse_commonjs_export(trimmed, entry);
                }
            }
            _ => {}
        }
    }
}

/// The module class that `reference` names as a base class.
pub(super) fn module_class(reference: &UnresolvedRef) -> Option<ModuleClass<'_>> {
    (reference.reference_kind == EdgeKind::Extends)
        .then(|| ModuleClass::from_reference(&reference.reference_name))
        .flatten()
}

fn is_importable_class(node: &Node) -> bool {
    node.kind == NodeKind::Class
        && is_js_family_importer(&node.file_path)
        && !qualified_name_without_file_prefix(node).contains("::")
}

fn is_js_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn is_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_' || first == '$') && chars.all(is_js_ident_char)
}

fn starts_with_keyword(s: &str, keyword: &str) -> bool {
    let s = s.trim_start();
    let Some(rest) = s.strip_prefix(keyword) else {
        return false;
    };
    rest.chars().next().is_none_or(|ch| !is_js_ident_char(ch))
}

fn is_commonjs_target(target: &str) -> bool {
    target == "exports"
        || target == "module.exports"
        || target.starts_with("exports.")
        || target.starts_with("module.exports.")
}

/// Replaces JS line and block comments with spaces while leaving string
/// literals untouched.
fn strip_js_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            out.push(b as char);
            i += 1;
            while i < bytes.len() {
                let c = bytes[i];
                if c == b'\\' && i + 1 < bytes.len() {
                    let start = i;
                    i += 2;
                    while i < bytes.len() && !source.is_char_boundary(i) {
                        i += 1;
                    }
                    out.push_str(&source[start..i]);
                    continue;
                }
                let ch = source[i..].chars().next().unwrap_or('\0');
                out.push(ch);
                i += ch.len_utf8();
                if c == quote {
                    break;
                }
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
            continue;
        }
        let ch = source[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The targets of `exports.A = Owner.B = class C {}`, whose signature starts
/// with the assignment. Splits at the standalone `class` keyword rather than
/// any `"class"` substring inside an identifier like `subclass` or `my_class`.
fn assignment_targets(class: &Node) -> Vec<String> {
    let raw = class.signature.as_deref().unwrap_or_default();
    if !raw.contains('=') || !raw.contains("class") {
        return Vec::new();
    }
    let signature = strip_js_comments(raw);
    let Some(class_pos) = find_class_keyword(&signature) else {
        return Vec::new();
    };
    let prefix = &signature[..class_pos];
    if !prefix.contains('=') {
        return Vec::new();
    }
    prefix
        .split('=')
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .map(str::to_string)
        .collect()
}

/// Finds the byte offset of the first standalone `keyword` outside string
/// literals, identifiers, and (when `forbid_dot_prefix` is set) property
/// accesses (`.keyword`).
fn find_keyword_outside_strings(
    signature: &str,
    keyword: &str,
    forbid_dot_prefix: bool,
) -> Option<usize> {
    let bytes = signature.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    while i < bytes.len() && !signature.is_char_boundary(i) {
                        i += 1;
                    }
                    continue;
                }
                let ch = signature[i..].chars().next().unwrap_or('\0');
                i += ch.len_utf8();
                if ch == char::from(quote) {
                    break;
                }
            }
            continue;
        }
        if signature[i..].starts_with(keyword) {
            let prev = signature[..i].chars().next_back();
            let next = signature[i + keyword.len()..].chars().next();
            let valid_prev =
                prev.is_none_or(|ch| !is_js_ident_char(ch) && (!forbid_dot_prefix || ch != '.'));
            let valid_next = next.is_none_or(|ch| !is_js_ident_char(ch));
            if valid_prev && valid_next {
                return Some(i);
            }
        }
        let ch = signature[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8();
    }
    None
}

/// Finds the byte offset of the first standalone `class` keyword outside
/// string literals, identifiers, and property accesses (`.class`).
fn find_class_keyword(signature: &str) -> Option<usize> {
    find_keyword_outside_strings(signature, "class", true)
}

/// Strips matched outer parentheses `(...)` when the opening `(` pairs with
/// the final `)`.
fn strip_outer_parens(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim();
        let Some(rest) = trimmed.strip_prefix('(') else {
            return trimmed;
        };
        let bytes = rest.as_bytes();
        let mut depth = 1_usize;
        let mut quote: Option<u8> = None;
        let mut close_idx = None;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if b == b'\'' || b == b'"' || b == b'`' {
                quote = Some(b);
            } else if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth -= 1;
                if depth == 0 {
                    close_idx = Some(i);
                    break;
                }
            }
            i += 1;
        }
        if close_idx == Some(bytes.len().saturating_sub(1)) {
            s = &rest[..rest.len() - 1];
        } else {
            return trimmed;
        }
    }
}

/// Strips trailing TypeScript generic type arguments (`<T, U<V>>`) from a base
/// class expression.
fn strip_trailing_generics(s: &str) -> &str {
    let trimmed = s.trim();
    if !trimmed.ends_with('>') {
        return trimmed;
    }
    let bytes = trimmed.as_bytes();
    let mut depth = 0_usize;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'>' => depth += 1,
            b'<' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return trimmed[..i].trim_end();
                }
            }
            _ => {}
        }
    }
    trimmed
}

/// Extracts the base-class expression from a JS/TS class header signature.
fn parse_js_extends_expr(raw: &str) -> Option<String> {
    let cleaned = strip_js_comments(raw);
    let class_pos = find_class_keyword(&cleaned)?;
    let after_class = &cleaned[class_pos + "class".len()..];
    let extends_pos = find_keyword_outside_strings(after_class, "extends", true)?;
    let mut expr = after_class[extends_pos + "extends".len()..].trim();
    if let Some(impl_pos) = find_keyword_outside_strings(expr, "implements", true) {
        expr = expr[..impl_pos].trim();
    }
    expr = strip_outer_parens(expr);
    expr = strip_trailing_generics(expr);
    expr = strip_outer_parens(expr);
    (!expr.is_empty()).then(|| expr.to_string())
}

/// Splits `s` at the first top-level `delimiter` character (depth 0, outside
/// strings), skipping `==`, `===`, `!=`, `<=`, `>=`, and `=>` when splitting
/// on `'='`.
fn split_top_level_once(s: &str, delimiter: char) -> Option<(&str, &str)> {
    let mut depth = 0_usize;
    let mut quote: Option<u8> = None;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            quote = Some(b);
            i += 1;
            continue;
        }
        match b {
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && b == delimiter as u8 => {
                if delimiter == '=' {
                    let prev = (i > 0).then(|| bytes[i - 1]);
                    let next = bytes.get(i + 1).copied();
                    if matches!(prev, Some(b'=' | b'!' | b'<' | b'>'))
                        || matches!(next, Some(b'=' | b'>'))
                    {
                        i += 1;
                        continue;
                    }
                }
                return Some((&s[..i], &s[i + 1..]));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Splits `s` on top-level commas (outside nested braces/parens/brackets and
/// strings).
fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0_usize;
    let mut quote: Option<u8> = None;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            quote = Some(b);
            i += 1;
            continue;
        }
        match b {
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&s[start..]);
    parts
}

/// Finds the matching `}` for a string that starts with `{`.
fn find_matching_brace(s: &str) -> Option<usize> {
    let mut depth = 0_usize;
    let mut quote: Option<u8> = None;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            quote = Some(b);
        } else if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn parse_string_literal(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let first = trimmed.as_bytes().first().copied()?;
    if !matches!(first, b'\'' | b'"' | b'`') || trimmed.len() < 2 {
        return None;
    }
    if trimmed.as_bytes().last().copied() != Some(first) {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    if first == b'`' && inner.contains("${") {
        return None;
    }
    Some(inner.to_string())
}

/// Parses `require('spec')` or `require('spec').Prop`.
fn parse_require_expr(raw: &str) -> Option<ModuleBinding> {
    let s = raw.trim();
    let rest = s.strip_prefix("require")?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('(')?;
    let close = rest.find(')')?;
    let arg = &rest[..close];
    let specifier = parse_string_literal(arg)?;
    let after = rest[close + 1..].trim();
    let export = if after.is_empty() {
        None
    } else {
        let prop_raw = after.strip_prefix('.')?;
        let prop = prop_raw.trim();
        if !is_js_ident(prop) {
            return None;
        }
        (prop != "default").then(|| prop.to_string())
    };
    Some(ModuleBinding { specifier, export })
}

/// Extracts `(exported_name, local_name)` pairs from `{ A, B: Local = def }`.
fn parse_object_pattern_entries(pattern: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let trimmed = pattern.trim();
    let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
        return out;
    };
    for raw_item in split_top_level_commas(inner) {
        let item = raw_item.trim();
        if item.is_empty() || item.starts_with("...") {
            continue;
        }
        if let Some((key_raw, val_raw)) = split_top_level_once(item, ':') {
            let key = parse_string_literal(key_raw).unwrap_or_else(|| key_raw.trim().to_string());
            let local = split_top_level_once(val_raw, '=')
                .map_or(val_raw, |(left, _)| left)
                .trim();
            if !key.is_empty() && is_js_ident(local) {
                out.push((key, local.to_string()));
            }
        } else {
            let local = split_top_level_once(item, '=')
                .map_or(item, |(left, _)| left)
                .trim();
            if is_js_ident(local) {
                out.push((local.to_string(), local.to_string()));
            }
        }
    }
    out
}

fn parse_const_binding(sig: &str, file: &mut FileExports<'_>, is_pub: bool) {
    let cleaned = strip_js_comments(sig);
    let trimmed = cleaned.trim().trim_end_matches(';').trim();
    let Some((lhs, rhs)) = split_top_level_once(trimmed, '=') else {
        return;
    };
    let lhs = lhs.trim();
    let rhs = rhs.trim();
    if let Some(binding) = parse_require_expr(rhs) {
        let is_relative = is_relative_specifier(&binding.specifier);
        if lhs.starts_with('{') && lhs.ends_with('}') && binding.export.is_none() {
            for (exported, local) in parse_object_pattern_entries(lhs) {
                let member = ModuleBinding {
                    specifier: binding.specifier.clone(),
                    export: (exported != "default").then_some(exported),
                };
                if is_relative {
                    file.imports.insert(local.clone(), member.clone());
                    if is_pub {
                        file.named.insert(local, ExportSource::FromModule(member));
                    }
                } else {
                    file.imports.insert(local.clone(), member);
                    if is_pub {
                        file.exported_non_class.insert(local);
                    }
                }
            }
        } else if is_js_ident(lhs) {
            if is_relative {
                file.imports.insert(lhs.to_string(), binding.clone());
                if is_pub {
                    file.named
                        .insert(lhs.to_string(), ExportSource::FromModule(binding));
                }
            } else {
                file.imports.insert(lhs.to_string(), binding);
                if is_pub {
                    file.exported_non_class.insert(lhs.to_string());
                }
            }
        }
        return;
    }
    // Non-require initializer: record exported identifiers as non-class values
    // so they shadow `export * from ...`.
    if is_pub {
        if lhs.starts_with('{') && lhs.ends_with('}') {
            for (_, local) in parse_object_pattern_entries(lhs) {
                file.exported_non_class.insert(local);
            }
        } else if is_js_ident(lhs) {
            file.exported_non_class.insert(lhs.to_string());
        }
    }
}

fn split_from_clause(s: &str) -> Option<(&str, String)> {
    let mut depth = 0_usize;
    let mut quote: Option<u8> = None;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            quote = Some(b);
            i += 1;
            continue;
        }
        match b {
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && b == b'f' && s[i..].starts_with("from") => {
                let prev = s[..i].chars().next_back();
                let next = s[i + 4..].chars().next();
                let valid_prev = prev.is_none_or(|ch| !is_js_ident_char(ch));
                let valid_next = next.is_none_or(|ch| !is_js_ident_char(ch));
                if valid_prev && valid_next {
                    let specifier = parse_string_literal(&s[i + 4..])?;
                    return Some((s[..i].trim(), specifier));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn split_as_specifier(raw: &str) -> Option<(String, String)> {
    let mut item = raw.trim();
    if item.is_empty() {
        return None;
    }
    if starts_with_keyword(item, "type") {
        return None;
    }
    // Strip leading `default` only when followed by `as`.
    if let Some((left, right)) = split_on_as_keyword(item) {
        let orig = parse_string_literal(left).unwrap_or_else(|| left.trim().to_string());
        let alias = parse_string_literal(right).unwrap_or_else(|| right.trim().to_string());
        if !orig.is_empty() && !alias.is_empty() {
            return Some((orig, alias));
        }
        return None;
    }
    item = item.trim();
    let name = parse_string_literal(item).unwrap_or_else(|| item.to_string());
    (!name.is_empty()).then(|| (name.clone(), name))
}

fn split_on_as_keyword(s: &str) -> Option<(&str, &str)> {
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with("as") {
            let prev = s[..i].chars().next_back();
            let next = s[i + 2..].chars().next();
            let valid_prev = prev.is_some_and(|ch| !is_js_ident_char(ch));
            let valid_next = next.is_some_and(|ch| !is_js_ident_char(ch));
            if valid_prev && valid_next {
                return Some((s[..i].trim(), s[i + 2..].trim()));
            }
        }
        let ch = s[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8();
    }
    None
}

fn parse_import_statement(sig: &str, file: &mut FileExports<'_>) {
    let cleaned = strip_js_comments(sig);
    let trimmed = cleaned.trim().trim_end_matches(';').trim();
    let Some(rest) = trimmed.strip_prefix("import") else {
        return;
    };
    let rest = rest.trim_start();
    if starts_with_keyword(rest, "type") {
        return;
    }
    let Some((clause, specifier)) = split_from_clause(rest) else {
        return;
    };
    if let Some(brace_start) = clause.find('{') {
        let before = clause[..brace_start].trim().trim_end_matches(',').trim();
        if is_js_ident(before) {
            file.imports.insert(
                before.to_string(),
                ModuleBinding {
                    specifier: specifier.clone(),
                    export: None,
                },
            );
        }
        let brace_slice = &clause[brace_start..];
        if let Some(brace_end) = find_matching_brace(brace_slice) {
            let inner = &brace_slice[1..brace_end];
            for item in split_top_level_commas(inner) {
                if let Some((orig, local)) = split_as_specifier(item) {
                    file.imports.insert(
                        local,
                        ModuleBinding {
                            specifier: specifier.clone(),
                            export: (orig != "default").then_some(orig),
                        },
                    );
                }
            }
        }
    } else if let Some(after_star) = clause.strip_prefix('*') {
        let after_star = after_star.trim_start();
        if starts_with_keyword(after_star, "as") {
            let alias = after_star.strip_prefix("as").unwrap_or_default().trim();
            if is_js_ident(alias) {
                file.namespace_imports.insert(alias.to_string(), specifier);
            }
        }
    } else if is_js_ident(clause) {
        file.imports.insert(
            clause.to_string(),
            ModuleBinding {
                specifier,
                export: None,
            },
        );
    }
}

fn parse_export_statement(trimmed: &str, span: SourceSpan, file: &mut FileExports<'_>) {
    let Some(rest) = trimmed.trim_end_matches(';').trim().strip_prefix("export") else {
        return;
    };
    let rest = rest.trim_start();
    if starts_with_keyword(rest, "type") {
        return;
    }
    if starts_with_keyword(rest, "default") {
        let after_default = rest
            .strip_prefix("default")
            .unwrap_or_default()
            .trim_start();
        let after_abstract = if starts_with_keyword(after_default, "abstract") {
            after_default
                .strip_prefix("abstract")
                .unwrap_or_default()
                .trim_start()
        } else {
            after_default
        };
        if starts_with_keyword(after_abstract, "class") {
            file.default_export = Some(ExportSource::DefaultClass(span));
        } else if is_js_ident(after_default) {
            file.default_export = Some(ExportSource::Local(after_default.to_string()));
        } else {
            file.default_export = Some(ExportSource::NonClass);
        }
        return;
    }
    if let Some(after_star) = rest.strip_prefix('*') {
        let after_star = after_star.trim_start();
        if starts_with_keyword(after_star, "as") {
            return;
        }
        if let Some((_, specifier)) = split_from_clause(after_star) {
            file.wildcards.push(specifier);
        }
        return;
    }
    if rest.starts_with('{') {
        let Some(end) = find_matching_brace(rest) else {
            return;
        };
        let inner = &rest[1..end];
        let after = rest[end + 1..].trim();
        let from_specifier = if after.is_empty() {
            None
        } else {
            let Some((_, specifier)) = split_from_clause(after) else {
                return;
            };
            Some(specifier)
        };
        for item in split_top_level_commas(inner) {
            let Some((orig, exported)) = split_as_specifier(item) else {
                continue;
            };
            let source = match &from_specifier {
                Some(specifier) => ExportSource::FromModule(ModuleBinding {
                    specifier: specifier.clone(),
                    export: (orig != "default").then_some(orig),
                }),
                None => ExportSource::Local(orig),
            };
            if exported == "default" {
                file.default_export = Some(source);
            } else {
                file.named.insert(exported, source);
            }
        }
        return;
    }
    if starts_with_keyword(rest, "let") || starts_with_keyword(rest, "var") {
        let decls = if starts_with_keyword(rest, "let") {
            rest.strip_prefix("let").unwrap_or_default()
        } else {
            rest.strip_prefix("var").unwrap_or_default()
        };
        for declarator in split_top_level_commas(decls) {
            let decl = declarator.trim();
            if decl.is_empty() {
                continue;
            }
            if let Some((_, rhs)) = split_top_level_once(decl, '=') {
                if starts_with_keyword(rhs, "class") {
                    continue;
                }
                parse_const_binding(decl, file, true);
            } else if is_js_ident(decl) {
                file.exported_non_class.insert(decl.to_string());
            }
        }
    }
}

fn parse_commonjs_export(trimmed: &str, file: &mut FileExports<'_>) {
    let stmt = trimmed.trim_end_matches(';').trim();
    let Some((lhs, rhs)) = split_top_level_once(stmt, '=') else {
        return;
    };
    let lhs = lhs.trim();
    let rhs = rhs.trim();
    if lhs == "module.exports" || lhs == "exports" {
        if let Some(binding) = parse_require_expr(rhs) {
            if lhs == "module.exports" && binding.export.is_none() {
                file.wildcards.push(binding.specifier.clone());
            }
            file.default_export = Some(ExportSource::FromModule(binding));
        } else if is_js_ident(rhs) {
            file.default_export = Some(ExportSource::Local(rhs.to_string()));
        } else if rhs.starts_with('{') && rhs.ends_with('}') {
            let inner = &rhs[1..rhs.len() - 1];
            for raw_item in split_top_level_commas(inner) {
                let item = raw_item.trim();
                if item.is_empty() || item.starts_with("...") {
                    continue;
                }
                if let Some((key_raw, val_raw)) = split_top_level_once(item, ':') {
                    let key =
                        parse_string_literal(key_raw).unwrap_or_else(|| key_raw.trim().to_string());
                    let val = val_raw.trim();
                    if key.is_empty() {
                        continue;
                    }
                    if let Some(binding) = parse_require_expr(val) {
                        file.named.insert(key, ExportSource::FromModule(binding));
                    } else if is_js_ident(val) {
                        file.named.insert(key, ExportSource::Local(val.to_string()));
                    }
                } else if is_js_ident(item) {
                    file.named
                        .insert(item.to_string(), ExportSource::Local(item.to_string()));
                }
            }
        }
        return;
    }
    let prop = lhs
        .strip_prefix("exports.")
        .or_else(|| lhs.strip_prefix("module.exports."));
    if let Some(prop) = prop.filter(|prop| is_js_ident(prop)) {
        if let Some(binding) = parse_require_expr(rhs) {
            file.named
                .insert(prop.to_string(), ExportSource::FromModule(binding));
        } else if is_js_ident(rhs) {
            file.named
                .insert(prop.to_string(), ExportSource::Local(rhs.to_string()));
        }
    }
}

fn strip_js_extension(name: &str) -> &str {
    for ext in JS_FILE_EXTENSIONS {
        if name.len() >= ext.len() {
            let split = name.len() - ext.len();
            if name.is_char_boundary(split) && name[split..].eq_ignore_ascii_case(ext) {
                return &name[..split];
            }
        }
    }
    name
}

/// Checks whether `target` matches a contiguous suffix of `module_segs`,
/// allowing at most one intermediate source root (`src`, `lib`, `app`,
/// `frontend`) between the first segment of `target` and the remaining
/// contiguous subpath.
fn matches_module_suffix(target: &[&str], module_segs: &[&str]) -> bool {
    let Some((first, rest)) = target.split_first() else {
        return false;
    };
    if module_segs.ends_with(target) {
        return true;
    }
    if rest.is_empty() || !module_segs.ends_with(rest) {
        return false;
    }
    let before_rest = module_segs.len() - rest.len();
    before_rest >= 2
        && SOURCE_ROOTS.contains(&module_segs[before_rest - 1])
        && module_segs[before_rest - 2] == *first
}

fn matches_module_paths(
    target: &[&str],
    dir_segs: &[&str],
    file_segs: &[&str],
    is_index: bool,
) -> bool {
    matches_module_suffix(target, file_segs)
        || (is_index && matches_module_suffix(target, dir_segs))
}

/// Whether a non-relative specifier can mean `path`:
/// - Empty specifiers and single-segment bare specifiers (`router`, `events`)
///   never match internal directories.
/// - Path aliases (`@/...`, `~/...`, `#...`) match contiguous path suffixes.
/// - Multi-segment specifiers (`discourse/routes/discourse`, `@pkg/foo`,
///   `@scope/pkg/sub/file`) match contiguous suffixes, allowing one optional
///   source root (`src`, `lib`, `app`, `frontend`) after the package/root
///   segment.
/// - Two-segment scoped imports (`@acme/core`) match a workspace package
///   directory under `packages/`, `apps/`, `libs/`, or `modules/`, or
///   `acme/core` / `acme/src/core`, but never `src/core/plugin.js`.
fn specifier_names_path(specifier: &str, path: &str) -> bool {
    if specifier.is_empty() || specifier.starts_with('/') {
        return false;
    }
    let trimmed = specifier.strip_suffix('/').unwrap_or(specifier);
    let mut segments: Vec<&str> = trimmed.split('/').collect();
    if segments.is_empty() || segments.iter().any(|seg| seg.is_empty()) {
        return false;
    }
    let first = segments[0];
    if NODE_MODULES.contains(&first) || first.starts_with("node:") {
        return false;
    }

    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    let dir_segs: Vec<&str> = if dir.is_empty() {
        Vec::new()
    } else {
        dir.split('/').collect()
    };
    let file_stem = strip_js_extension(file);
    let is_index = file_stem == "index";
    let mut file_segs = dir_segs.clone();
    file_segs.push(file_stem);

    if let Some(last) = segments.last_mut() {
        *last = strip_js_extension(last);
        if *last == "index" && segments.len() > 1 {
            segments.pop();
        }
    }

    // Path aliases: `@/...`, `~/...`, `#...`.
    if matches!(first, "@" | "~") {
        let target = &segments[1..];
        return !target.is_empty() && matches_module_paths(target, &dir_segs, &file_segs, is_index);
    }
    if let Some(rest) = first.strip_prefix('#') {
        if rest.is_empty() {
            segments.remove(0);
        } else {
            segments[0] = rest;
        }
        return !segments.is_empty()
            && matches_module_paths(&segments, &dir_segs, &file_segs, is_index);
    }

    // Scoped package imports: `@scope/pkg` or `@scope/pkg/sub/file`.
    if let Some(unscoped_first) = first.strip_prefix('@') {
        let scope_free = &segments[1..];
        if scope_free.is_empty() {
            return false;
        }
        // Exact match with `@scope/...` present on disk.
        if matches_module_paths(&segments, &dir_segs, &file_segs, is_index) {
            return true;
        }
        // `@pkg/foo` -> `packages/pkg/src/foo.js` or `pkg/foo.js`.
        if !unscoped_first.is_empty() {
            let mut unscoped = segments.clone();
            unscoped[0] = unscoped_first;
            if matches_module_paths(&unscoped, &dir_segs, &file_segs, is_index) {
                return true;
            }
        }
        if scope_free.len() == 1 {
            let pkg = scope_free[0];
            return dir_segs
                .windows(2)
                .any(|window| WORKSPACE_ROOTS.contains(&window[0]) && window[1] == pkg);
        }
        return matches_module_paths(scope_free, &dir_segs, &file_segs, is_index);
    }

    // Bare single-segment specifiers (`router`, `react`) are external packages.
    if segments.len() < 2 {
        return false;
    }

    matches_module_paths(&segments, &dir_segs, &file_segs, is_index)
}

impl<'a> ReferenceResolver<'a> {
    /// Whether `caller_id` belongs directly to a JS/TS anonymous class
    /// expression (`<anonymous>`).
    pub(super) fn is_in_js_anonymous_class(&self, caller_id: &str) -> bool {
        let Some(caller) = self.node_id_cache.get(caller_id) else {
            return false;
        };
        let Some(parent_id) = caller.parent_id.as_deref() else {
            return false;
        };
        self.node_id_cache
            .get(parent_id)
            .is_some_and(|parent| parent.kind == NodeKind::Class && parent.name == "<anonymous>")
    }

    /// Resolves `this.<method>()` (or legacy `<anonymous>::<method>`) inside a
    /// JS/TS anonymous class expression to a member of that exact enclosing
    /// `Class` node, or to an inherited member along its resolved JS base-class
    /// chain. Never falls back to sibling anonymous classes or unrelated files.
    pub(super) fn resolve_js_anonymous_this_call(
        &self,
        uref: &UnresolvedRef,
        method: &str,
    ) -> Option<ResolvedRef> {
        let caller = self.node_id_cache.get(uref.from_node_id.as_str())?;
        let parent_id = caller.parent_id.as_deref()?;
        let parent = *self.node_id_cache.get(parent_id)?;
        if parent.kind != NodeKind::Class || parent.name != "<anonymous>" {
            return None;
        }
        let candidates = self.name_cache.get(method)?;
        if let Some(target) = candidates.iter().copied().find(|node| {
            node.parent_id.as_deref() == Some(parent_id) && self.is_candidate(uref, node)
        }) {
            return Some(ResolvedRef {
                original: uref.clone(),
                target_node_id: target.id.clone(),
                confidence: 0.95,
                resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
            });
        }
        let mut visited: HashSet<&'a str> = HashSet::new();
        visited.insert(parent.id.as_str());
        let mut current = parent;
        for _ in 0..MAX_REEXPORT_DEPTH {
            let Some(base) = self.resolve_js_base_class(current) else {
                break;
            };
            if !visited.insert(base.id.as_str()) {
                break;
            }
            if let Some(target) = candidates.iter().copied().find(|node| {
                node.parent_id.as_deref() == Some(base.id.as_str()) && self.is_candidate(uref, node)
            }) {
                let (confidence, resolved_by) = if base.file_path == uref.file_path {
                    (0.95, ResolvedBy::QualifiedMatch)
                } else {
                    (0.9, ResolvedBy::RelativeImport)
                };
                return Some(ResolvedRef {
                    original: uref.clone(),
                    target_node_id: target.id.clone(),
                    confidence,
                    resolved_by: resolved_by.as_str().to_string(),
                });
            }
            current = base;
        }
        None
    }

    /// Resolves the direct JS/TS base class named in `cls`'s `extends` clause
    /// through `cls`'s own file imports or top-level class declarations.
    fn resolve_js_base_class(&self, cls: &'a Node) -> Option<&'a Node> {
        if !is_js_family_importer(&cls.file_path) {
            return None;
        }
        let sig = cls.signature.as_deref()?;
        let expr = parse_js_extends_expr(sig)?;
        let info = self.js_classes.by_file.get(cls.file_path.as_str())?;
        let mut reexport_visited = Vec::new();
        if let Some(binding) = parse_require_expr(&expr) {
            return self.follow_module_binding(
                cls.file_path.as_str(),
                &binding,
                binding.export.as_deref().unwrap_or(""),
                0,
                &mut reexport_visited,
            );
        }
        if is_js_ident(&expr) {
            if let Some(binding) = info.imports.get(expr.as_str()) {
                return self.follow_module_binding(
                    cls.file_path.as_str(),
                    binding,
                    expr.as_str(),
                    0,
                    &mut reexport_visited,
                );
            }
            return only_node(info.classes_by_name.get(expr.as_str()));
        }
        if let Some((obj, prop)) = expr.split_once('.') {
            let obj = obj.trim();
            let prop = prop.trim();
            if is_js_ident(obj) && is_js_ident(prop) {
                if let Some(specifier) = info.namespace_imports.get(obj) {
                    let binding = ModuleBinding {
                        specifier: specifier.clone(),
                        export: Some(prop.to_string()),
                    };
                    return self.follow_module_binding(
                        cls.file_path.as_str(),
                        &binding,
                        prop,
                        0,
                        &mut reexport_visited,
                    );
                }
                if let Some(binding) = info.imports.get(obj) {
                    if binding.export.is_none() {
                        let member = ModuleBinding {
                            specifier: binding.specifier.clone(),
                            export: Some(prop.to_string()),
                        };
                        return self.follow_module_binding(
                            cls.file_path.as_str(),
                            &member,
                            prop,
                            0,
                            &mut reexport_visited,
                        );
                    }
                }
                let full_target = format!("{obj}.{prop}");
                if let Some(nodes) = info.member_targets.get(prop) {
                    let mut matching = nodes
                        .iter()
                        .copied()
                        .filter(|node| assignment_targets(node).contains(&full_target));
                    return matching.next().filter(|_| matching.next().is_none());
                }
            }
        }
        None
    }

    /// Returns all JavaScript-family barrel files that transitively re-export
    /// any file touched in this sync so incremental `sync` re-resolves imports
    /// whose target name or leaf file path is hidden behind an alias or
    /// `module.exports = require(...)` forwarder.
    pub(crate) fn affected_js_reexporters(
        &self,
        touched_names: &HashSet<String>,
        touched_files: &HashSet<String>,
    ) -> HashSet<String> {
        let mut affected = HashSet::new();
        let has_js_touch = touched_files.iter().any(|path| is_js_family_importer(path))
            || touched_names.iter().any(|name| is_js_family_importer(name));
        if !has_js_touch {
            return affected;
        }

        let mut reverse: HashMap<String, Vec<&'a str>> = HashMap::new();
        let mut queue: VecDeque<&'a str> = VecDeque::new();
        let touched_js_files: Vec<&str> = touched_files
            .iter()
            .map(String::as_str)
            .filter(|path| is_js_family_importer(path))
            .collect();

        let record_specifier = |barrel: &'a str,
                                info: &FileExports<'a>,
                                source: &ExportSource,
                                reverse: &mut HashMap<String, Vec<&'a str>>,
                                affected: &mut HashSet<String>,
                                queue: &mut VecDeque<&'a str>| {
            let specifier = match source {
                ExportSource::FromModule(binding) => binding.specifier.as_str(),
                ExportSource::Local(local) => {
                    let Some(binding) = info.imports.get(local) else {
                        return;
                    };
                    binding.specifier.as_str()
                }
                ExportSource::DefaultClass(_) | ExportSource::NonClass => return,
            };
            if is_relative_specifier(specifier) {
                for candidate in relative_module_candidates(barrel, specifier) {
                    if touched_names.contains(&candidate) {
                        if affected.insert(barrel.to_string()) {
                            queue.push_back(barrel);
                        }
                    } else if self.file_nodes.contains_key(candidate.as_str()) {
                        reverse.entry(candidate).or_default().push(barrel);
                    }
                }
            } else if touched_js_files
                .iter()
                .any(|touched| specifier_names_path(specifier, touched))
                && affected.insert(barrel.to_string())
            {
                queue.push_back(barrel);
            }
        };

        for (&barrel, info) in &self.js_classes.by_file {
            for specifier in &info.wildcards {
                let source = ExportSource::FromModule(ModuleBinding {
                    specifier: specifier.clone(),
                    export: None,
                });
                record_specifier(
                    barrel,
                    info,
                    &source,
                    &mut reverse,
                    &mut affected,
                    &mut queue,
                );
            }
            for source in info.named.values() {
                record_specifier(
                    barrel,
                    info,
                    source,
                    &mut reverse,
                    &mut affected,
                    &mut queue,
                );
            }
            if let Some(source) = &info.default_export {
                record_specifier(
                    barrel,
                    info,
                    source,
                    &mut reverse,
                    &mut affected,
                    &mut queue,
                );
            }
        }

        while let Some(target) = queue.pop_front() {
            if let Some(barrels) = reverse.get(target) {
                for &barrel in barrels {
                    if affected.insert(barrel.to_string()) {
                        queue.push_back(barrel);
                    }
                }
            }
        }
        affected
    }

    /// Resolves the base class that a JavaScript file imports.
    ///
    /// A relative import is looked up in the file it names and follows real
    /// ESM/CommonJS re-exports up to [`MAX_REEXPORT_DEPTH`] hops, never falling
    /// back to an unrelated same-named class elsewhere in the repository. A
    /// non-relative import only matches a path verified by
    /// [`specifier_names_path`].
    pub(super) fn resolve_js_module_class(
        &self,
        uref: &UnresolvedRef,
        base: ModuleClass<'_>,
    ) -> Option<ResolvedRef> {
        let resolved = |target: &Node, confidence, by: ResolvedBy| {
            (target.id != uref.from_node_id).then(|| ResolvedRef {
                original: uref.clone(),
                target_node_id: target.id.clone(),
                confidence,
                resolved_by: by.as_str().to_string(),
            })
        };
        if !is_relative_specifier(base.specifier) {
            let target = self.only_js_class(base.name(), |c| {
                specifier_names_path(base.specifier, &c.file_path)
            })?;
            return resolved(
                target,
                SCORED_MATCH_CONFIDENCE,
                ResolvedBy::ExactMatchScored,
            );
        }
        let module = first_indexed_candidate(&self.file_nodes, &uref.file_path, base.specifier)?;
        let mut visited = Vec::new();
        let target = self.resolve_js_export(&module.file_path, base.export, 0, &mut visited)?;
        resolved(target, 0.95, ResolvedBy::RelativeImport)
    }

    fn resolve_js_export(
        &self,
        file: &'a str,
        export: ModuleExport<'_>,
        depth: usize,
        visited: &mut Vec<&'a str>,
    ) -> Option<&'a Node> {
        if depth >= MAX_REEXPORT_DEPTH || visited.contains(&file) {
            return None;
        }
        let info = self.js_classes.by_file.get(file)?;
        visited.push(file);
        let result = self.resolve_js_export_inner(file, info, export, depth, visited);
        visited.pop();
        result
    }

    fn resolve_js_export_inner(
        &self,
        file: &'a str,
        info: &FileExports<'a>,
        export: ModuleExport<'_>,
        depth: usize,
        visited: &mut Vec<&'a str>,
    ) -> Option<&'a Node> {
        match export {
            ModuleExport::Named(name) => {
                // 1. Explicit `CommonJS` export assignment (`exports.X = class ...`
                //    or `module.exports.X = class ...`) wins over any internal
                //    class expression name assigned to another property.
                if let Some(target) = only_node(info.cjs_named_exports.get(name)) {
                    return Some(target);
                }
                // 2. Explicit re-export or CJS export entry.
                if let Some(source) = info.named.get(name) {
                    return self.follow_export_source(file, info, source, name, depth + 1, visited);
                }
                // 3. Static member assignment (`Owner.Part = class ...`).
                if let Some(target) = only_node(info.member_targets.get(name)) {
                    return Some(target);
                }
                // 4. Declared class of that name, unless exclusively assigned
                //    to a different `exports.<other>` property.
                if let Some(target) = only_node(info.direct_by_name.get(name)) {
                    return Some(target);
                }
                // 5. Exported non-class bindings shadow wildcard re-exports.
                if info.exported_non_class.contains(name) {
                    return None;
                }
                // 6. Wildcard re-exports (`export * from ...`,
                //    `module.exports = require(...)`).
                let mut found: Option<&'a Node> = None;
                for specifier in &info.wildcards {
                    let binding = ModuleBinding {
                        specifier: specifier.clone(),
                        export: Some(name.to_string()),
                    };
                    if let Some(target) =
                        self.follow_module_binding(file, &binding, name, depth + 1, visited)
                    {
                        if let Some(prev) = found {
                            if prev.id != target.id {
                                return None;
                            }
                        } else {
                            found = Some(target);
                        }
                    }
                }
                found
            }
            ModuleExport::Default { local } => {
                if let Some(target) =
                    (info.cjs_default_exports.len() == 1).then(|| info.cjs_default_exports[0])
                {
                    return Some(target);
                }
                if let Some(source) = &info.default_export {
                    return self.follow_export_source(
                        file,
                        info,
                        source,
                        local,
                        depth + 1,
                        visited,
                    );
                }
                only_node(info.classes_by_name.get(local))
                    .or_else(|| (info.classes.len() == 1).then(|| info.classes[0]))
            }
        }
    }

    fn follow_export_source(
        &self,
        file: &'a str,
        info: &FileExports<'a>,
        source: &ExportSource,
        fallback_name: &str,
        depth: usize,
        visited: &mut Vec<&'a str>,
    ) -> Option<&'a Node> {
        match source {
            ExportSource::FromModule(binding) => {
                self.follow_module_binding(file, binding, fallback_name, depth, visited)
            }
            ExportSource::Local(local) => {
                if let Some(class) = only_node(info.classes_by_name.get(local.as_str())) {
                    return Some(class);
                }
                let binding = info.imports.get(local)?;
                self.follow_module_binding(file, binding, local, depth, visited)
            }
            ExportSource::DefaultClass(span) => {
                let mut matches = info
                    .classes
                    .iter()
                    .copied()
                    .filter(|cls| span.contains(cls));
                matches.next().filter(|_| matches.next().is_none())
            }
            ExportSource::NonClass => None,
        }
    }

    fn follow_module_binding(
        &self,
        from_file: &'a str,
        binding: &ModuleBinding,
        fallback_name: &str,
        depth: usize,
        visited: &mut Vec<&'a str>,
    ) -> Option<&'a Node> {
        if !is_relative_specifier(&binding.specifier) {
            let name = binding.export.as_deref().unwrap_or(fallback_name);
            return self.only_js_class(name, |c| {
                specifier_names_path(&binding.specifier, &c.file_path)
            });
        }
        let target_file = first_indexed_candidate(&self.file_nodes, from_file, &binding.specifier)?;
        let next_export = match binding.export.as_deref() {
            Some(name) => ModuleExport::Named(name),
            None => ModuleExport::Default {
                local: fallback_name,
            },
        };
        self.resolve_js_export(&target_file.file_path, next_export, depth, visited)
    }

    /// The only top-level JavaScript or TypeScript class called `name` that
    /// `is_visible` accepts.
    fn only_js_class(&self, name: &str, is_visible: impl Fn(&Node) -> bool) -> Option<&'a Node> {
        let mut classes = self
            .name_cache
            .get(name)?
            .iter()
            .copied()
            .filter(|node| is_importable_class(node) && is_visible(node));
        classes.next().filter(|_| classes.next().is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::{assignment_targets, specifier_names_path, JsClasses};
    use crate::types::{Node, NodeKind, Visibility};

    fn dummy_node(kind: NodeKind, name: &str, file_path: &str, signature: Option<&str>) -> Node {
        Node {
            id: format!("{kind:?}:{file_path}:{name}"),
            kind,
            name: name.to_string(),
            qualified_name: format!("{file_path}::{name}"),
            file_path: file_path.to_string(),
            start_line: 0,
            attrs_start_line: 0,
            end_line: 0,
            start_column: 0,
            end_column: 0,
            signature: signature.map(str::to_string),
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
            updated_at: 0,
            parent_id: None,
        }
    }

    #[test]
    fn specifier_matching_rejects_external_and_non_contiguous_paths() {
        assert!(!specifier_names_path("", "base.js"));
        assert!(!specifier_names_path("router", "src/router/base.js"));
        assert!(!specifier_names_path("events", "src/events/base.js"));
        assert!(!specifier_names_path("@babel/core", "src/core/plugin.js"));
        assert!(!specifier_names_path("a/b", "x/a/y/b/z/bar.js"));
        assert!(!specifier_names_path(
            "@pkg/foo",
            "packages/pkg/src/foo.test.js"
        ));
        assert!(!specifier_names_path("pkg/foo", "pkg/foo.test.js"));
    }

    #[test]
    fn specifier_matching_accepts_workspace_and_contiguous_paths() {
        assert!(specifier_names_path("@pkg/foo", "packages/pkg/src/foo.js"));
        assert!(specifier_names_path(
            "@pkg/foo.test",
            "packages/pkg/src/foo.test.js"
        ));
        assert!(specifier_names_path(
            "@scope/pkg/sub/file",
            "packages/pkg/src/sub/file.js"
        ));
        assert!(specifier_names_path("@scope/pkg/foo", "pkg/foo.js"));
        assert!(specifier_names_path(
            "@acme/core",
            "packages/core/src/base.js"
        ));
        assert!(specifier_names_path("@/src/b", "packages/app/src/b.js"));
        assert!(specifier_names_path(
            "discourse/routes/discourse",
            "app/assets/javascripts/discourse/app/routes/discourse.js"
        ));
        assert!(specifier_names_path(
            "discourse/routes/discourse",
            "discourse/routes/discourse.js"
        ));
    }

    #[test]
    fn assignment_targets_ignores_class_substring_in_property_names() {
        let sub = dummy_node(
            NodeKind::Class,
            "SubImpl",
            "mod.js",
            Some("exports.subclass = class SubImpl"),
        );
        assert_eq!(assignment_targets(&sub), ["exports.subclass"]);

        let my = dummy_node(
            NodeKind::Class,
            "Foo",
            "mod.js",
            Some("module.exports.my_class = class Foo extends Base"),
        );
        assert_eq!(assignment_targets(&my), ["module.exports.my_class"]);

        let chained = dummy_node(
            NodeKind::Class,
            "C",
            "mod.js",
            Some("exports.A = Owner.B = /* class */ class C"),
        );
        assert_eq!(assignment_targets(&chained), ["exports.A", "Owner.B"]);
    }

    #[test]
    fn exported_non_class_handles_comments_destructuring_and_external_require() {
        let ext = dummy_node(
            NodeKind::Const,
            "Base",
            "mod.js",
            Some("Base /* c */ = /* c */ require('external-npm-pkg')"),
        );
        let rel = dummy_node(
            NodeKind::Const,
            "Local",
            "mod.js",
            Some("Local /* c */ = require('./local.js')"),
        );
        let mut destructured = dummy_node(
            NodeKind::Const,
            "<anonymous>",
            "mod.js",
            Some("{ DestExt } = require('external-pkg')"),
        );
        destructured.visibility = Visibility::Pub;
        let mut ext_pub = ext;
        ext_pub.visibility = Visibility::Pub;
        let mut rel_pub = rel;
        rel_pub.visibility = Visibility::Pub;

        let mut js = JsClasses::default();
        js.insert(&ext_pub);
        js.insert(&rel_pub);
        js.insert(&destructured);
        let Some(info) = js.by_file.get("mod.js") else {
            panic!("missing file info for mod.js");
        };
        assert!(info.exported_non_class.contains("Base"));
        assert!(!info.exported_non_class.contains("Local"));
        assert!(info.exported_non_class.contains("DestExt"));
    }

    #[test]
    fn split_from_clause_handles_multibyte_utf8_identifiers() {
        let mut js = JsClasses::default();
        let exp = dummy_node(
            NodeKind::Export,
            "export",
            "barrel.js",
            Some("export { café } from './utf8.js';"),
        );
        js.insert(&exp);
        let Some(info) = js.by_file.get("barrel.js") else {
            panic!("missing file info for barrel.js");
        };
        assert!(info.named.contains_key("café"));
    }
}
