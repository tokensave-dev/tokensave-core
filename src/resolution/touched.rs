//! Which reference names a sync could have changed the answer for (#484).
//!
//! A reference's resolution depends on exactly three things: the reference
//! itself, the candidate set for its name, and the scoring inputs. The scoring
//! inputs are all properties either of the reference's own file or of the
//! candidate nodes, so they are covered by the first two. Therefore the only
//! references whose outcome a sync can change are:
//!
//! ```text
//! refs from files re-extracted this sync
//!   ∪  refs whose name (or trailing simple name) is a key of the resolver's
//!      name index for some node inserted or deleted this sync
//! ```
//!
//! Everything else provably resolves exactly as it did last sync, and its edge
//! is already in the table. On this repository a one-line comment edit used to
//! re-attempt all 189,757 references; this narrows that to the handful the
//! edit could reach.
//!
//! ## Why deletions count, not just insertions
//!
//! Re-extracting a file deletes its nodes and reinserts them, and
//! `delete_nodes_by_file` deletes every edge touching those ids — including
//! edges pointing *into* the file from elsewhere. Those edges come from
//! references in other files whose name matches a node in the re-extracted
//! file, which is exactly what the touched-name set catches. Dropping the
//! deleted half is the way this change silently loses edges, so both halves
//! are recorded and `tests/incremental_resolution_test.rs` pins it.

use std::collections::HashSet;

use super::touched_python::TouchedPython;
use crate::types::{Node, NodeKind, UnresolvedRef};

/// Prefixes that some references store in front of the name they depend on:
/// constructor calls (`new Type`) and exact Smarty template paths
/// (`smarty:file:templates/header.tpl`).
const REFERENCE_KEY_PREFIXES: &[&str] = &["new ", "smarty:file:"];

/// The identity of one reference, for scoping the ambiguity replacement to the
/// references a pass actually re-resolved (#484 phase 3).
///
/// The same four columns the `ambiguous_calls` insert keys on, so a delete by
/// this key removes exactly the row a re-resolution of that reference would
/// overwrite — and removes it even when the reference no longer resolves
/// ambiguously, which is the case a file-scoped delete gets right and a
/// missing delete gets wrong.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AmbiguityRefKey {
    /// Graph ID of the node containing the reference.
    pub from_node_id: String,
    /// Reference spelling recorded during extraction.
    pub reference_name: String,
    /// Project-relative path of the source file.
    pub file_path: String,
    /// Zero-based source line used by the ambiguity table key.
    pub line: u32,
}

impl From<&UnresolvedRef> for AmbiguityRefKey {
    fn from(uref: &UnresolvedRef) -> Self {
        Self {
            from_node_id: uref.from_node_id.clone(),
            reference_name: uref.reference_name.clone(),
            file_path: uref.file_path.clone(),
            line: uref.line,
        }
    }
}

/// The identifying fields of a node, as much of them as the touched-name set
/// needs. Lets a caller record a node it is about to delete without loading
/// the whole row.
#[derive(Debug, Clone)]
pub struct TouchedNode {
    /// Controls whether the resolver admits the node to its name indexes.
    pub kind: NodeKind,
    /// Short name indexed for exact-name matching.
    pub name: String,
    /// Full name from which qualified-name suffix keys are derived.
    pub qualified_name: String,
}

impl From<&Node> for TouchedNode {
    fn from(node: &Node) -> Self {
        Self {
            kind: node.kind.clone(),
            name: node.name.clone(),
            qualified_name: node.qualified_name.clone(),
        }
    }
}

/// Every key under which a node is reachable in the resolver's name index.
///
/// This must mirror `ReferenceResolver::from_nodes`: `name_cache` keyed by
/// `name`, `qualified_name_cache` keyed by `qualified_name`, and `suffix_cache`
/// keyed by each `::` suffix of the qualified name — the three sets whose union
/// is `known_names`, which is what the resolver pre-filters on. `Use` nodes are
/// skipped there and so are skipped here.
///
/// `tests/incremental_resolution_test.rs` asserts that the union of these keys
/// over a node set equals that set's `known_names`, so the two cannot drift
/// apart silently.
pub fn index_keys(node: &TouchedNode, out: &mut HashSet<String>) {
    if node.kind == NodeKind::Use {
        return;
    }
    out.insert(node.name.clone());
    let qn = node.qualified_name.as_str();
    out.insert(qn.to_string());
    let mut pos = 0;
    while let Some(idx) = qn[pos..].find("::") {
        let suffix = &qn[pos + idx + 2..];
        if !suffix.is_empty() {
            out.insert(suffix.to_string());
        }
        pos += idx + 2;
    }
}

/// The invalidation set for one sync: which files were re-extracted, and which
/// name-index keys gained or lost a node.
#[derive(Debug, Default)]
pub struct TouchedSet {
    files: HashSet<String>,
    names: HashSet<String>,
    /// Names introduced by `use ... as name` in the touched nodes.
    import_aliases: HashSet<String>,
    csharp_changed: bool,
    java_changed: bool,
    python: TouchedPython,
    /// Barrel files that transitively re-export any file touched this sync.
    js_reexporters: HashSet<String>,
}

impl TouchedSet {
    /// Starts an empty invalidation set for one synchronization pass.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a file as re-extracted. Every reference originating in it is
    /// re-attempted, since the references themselves may have moved or changed.
    pub fn touch_file(&mut self, path: &str) {
        self.files.insert(path.to_string());
        self.csharp_changed |= super::resolver::is_csharp(path);
    }

    /// Records a Java file's resolution surface before and after this sync
    /// (empty for a file that is gone). When they differ, every Java call is
    /// re-attempted: a superclass, interface, return type or field type can
    /// rebind calls in files that name none of the changed declarations.
    pub(crate) fn touch_java_surface(&mut self, old: &[String], new: &[String]) {
        self.java_changed |= old != new;
    }

    /// Records the import surface of a Python file before and after this sync
    /// (see [`super::import_surface`]).
    pub(crate) fn touch_python_surface(&mut self, path: &str, old: &[String], new: &[String]) {
        self.python.touch_surface(path, old, new);
    }

    /// Completes the set once every node of this sync is recorded. `nodes` are
    /// all nodes of the graph.
    pub(crate) fn follow_python_imports(&mut self, nodes: &[Node]) {
        self.python.follow(nodes, &self.names);
    }

    /// Extends the touched set with JavaScript barrel files that transitively
    /// re-export any file touched in this sync (#135).
    pub(crate) fn follow_js_reexports(
        &mut self,
        resolver: &super::resolver::ReferenceResolver<'_>,
    ) {
        self.js_reexporters = resolver.affected_js_reexporters(&self.names, &self.files);
    }

    /// Records nodes that were inserted or deleted this sync.
    pub fn touch_nodes<'n>(&mut self, nodes: impl IntoIterator<Item = &'n TouchedNode>) {
        for node in nodes {
            index_keys(node, &mut self.names);
            if node.kind == NodeKind::Use {
                let aliases = super::resolver::import_aliases(&node.name);
                self.import_aliases.extend(aliases.map(str::to_string));
            }
        }
    }

    /// Whether this reference must be re-attempted.
    ///
    /// The name test mirrors the resolver's own pre-filter — literal name, then
    /// trailing simple name — because a qualified ref such as `Self::method`
    /// reaches its candidates through the simple name, not verbatim (#141).
    ///
    /// A typed-receiver ref (`GDScript` `Bus::again()::subscribe`, #597; C#
    /// `Factory::await Create()::Write`, #642) also depends on every class and
    /// member it steps through, so any of its segments being touched
    /// re-attempts it.
    /// Dotted XAML bindings may also depend on types that do not appear in
    /// the binding spelling. Re-attempt these when C# files change.
    ///
    /// A Rust call such as `Type::method` is matched differently when `Type`
    /// is an alias, so it is re-attempted when that name or an import alias of
    /// that name was added or removed (#136).
    ///
    /// A relative JS/TS import (`./hash.js`) resolves to a `File` node, whose
    /// name is its path, so it is re-attempted when any file it may name was
    /// added or removed (#647). A JavaScript base class from such an import
    /// depends on that file in the same way (#135).
    pub fn needs_resolve(&self, file_path: &str, reference_name: &str) -> bool {
        self.files.contains(file_path)
            // A superclass, return type or field type can change in a file
            // that contributes neither the receiver name nor the final method.
            || (self.java_changed && super::resolver::lang_from_path(file_path) == "java")
            || self.names.contains(reference_name)
            || self.names.contains(super::target_ref_name(reference_name))
            || self.python.needs_resolve(reference_name, &self.names)
            || (self.csharp_changed
                && super::resolver::xaml_reference_name(file_path, reference_name)
                    .and_then(|name| name.split_once("::"))
                    .is_some_and(|(_, member)| member.contains('.')))
            || (super::has_typed_receiver_refs(file_path)
                && reference_name.contains("::")
                && reference_name.split("::").any(|seg| {
                    let seg = seg.strip_prefix("await ").unwrap_or(seg);
                    let seg = seg
                        .strip_prefix(super::CSHARP_SIMPLE_NAME_ROOT)
                        .unwrap_or(seg);
                    let (seg, _) = super::resolver::split_swift_call_selector(seg);
                    self.names.contains(seg.trim_end_matches("()"))
                }))
            || (super::resolver::lang_from_path(file_path) == "rust"
                && super::resolver::path_type(reference_name).is_some_and(|name| {
                    self.names.contains(name) || self.import_aliases.contains(name)
                }))
            || super::relative_module_candidates(
                file_path,
                super::js_specifier::referenced_module(reference_name).unwrap_or(reference_name),
            )
                .iter()
                .any(|candidate| {
                    self.names.contains(candidate) || self.js_reexporters.contains(candidate)
                })
    }

    /// The files whose references were re-extracted this sync.
    pub fn files(&self) -> &HashSet<String> {
        &self.files
    }

    /// Every spelling an indexed invalidation query must look up, as a full
    /// reference name or as a reference leaf, to find the references that
    /// [`Self::needs_resolve`] accepts because of a touched name.
    ///
    /// A reference that stores its target behind a prefix has that prefix in
    /// its name and possibly its leaf, so each such prefix must be in
    /// [`REFERENCE_KEY_PREFIXES`]. Otherwise a sync silently skips it.
    pub(crate) fn reference_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.names.iter().cloned().collect();
        for prefix in REFERENCE_KEY_PREFIXES {
            keys.extend(self.names.iter().map(|name| format!("{prefix}{name}")));
        }
        keys
    }

    /// Whether a stored reference in this file can depend on evidence beyond
    /// its own file and [`Self::reference_keys`]. The query separately
    /// includes generic constructor spellings and Python import evidence.
    pub(crate) fn needs_file_candidates(&self, path: &str) -> bool {
        let language = super::resolver::lang_from_path(path);
        language == "rust"
            || (self.java_changed && language == "java")
            || (self.csharp_changed
                && super::resolver::xaml_reference_name(path, "xaml::").is_some())
            || super::has_typed_receiver_refs(path)
            || super::js_specifier::is_js_family_importer(path)
    }

    /// Number of distinct name-index keys affected by this pass.
    pub fn name_count(&self) -> usize {
        self.names.len()
    }
}

/// Every name-index key the touched set derives for a node slice.
///
/// Exists for `tests/incremental_resolution_test.rs`, which asserts this equals
/// the resolver's real `known_names` over the same nodes. That equality is the
/// whole safety argument for #484: if the resolver admits a name the touched set
/// never produces, a sync touching that node skips references that could now
/// resolve, and the edge silently disappears.
pub fn index_keys_for_test(nodes: &[Node]) -> HashSet<String> {
    let mut out = HashSet::new();
    for node in nodes {
        index_keys(&TouchedNode::from(node), &mut out);
    }
    out
}

#[cfg(test)]
mod java_surface_tests {
    use super::TouchedSet;
    use crate::extraction::java_calls::surface;
    use crate::extraction::{JavaExtractor, LanguageExtractor};

    fn java_surface(source: &str) -> Vec<String> {
        surface(&JavaExtractor.extract("src/A.java", source).nodes)
    }

    #[test]
    fn a_body_edit_keeps_other_java_references_settled() {
        let before = java_surface("class A extends B { int run() { return 1; } }");
        let edited = java_surface("class A extends B {\n  int run() { return 2 + 3; }\n}");
        let mut touched = TouchedSet::new();
        touched.touch_java_surface(&before, &edited);
        assert!(!touched.needs_resolve("src/C.java", "<java-call:x>::b.unrelated"));
    }

    #[test]
    fn a_declaration_edit_reattempts_every_java_reference() {
        for changed in [
            "class A extends C { int run() { return 1; } }",
            "class A extends B { long run() { return 1; } }",
            "class A extends B { int run() { return 1; } Other field; }",
        ] {
            let before = java_surface("class A extends B { int run() { return 1; } }");
            let mut touched = TouchedSet::new();
            touched.touch_java_surface(&before, &java_surface(changed));
            assert!(
                touched.needs_resolve("src/C.java", "<java-call:x>::b.unrelated"),
                "{changed}"
            );
            assert!(!touched.needs_resolve("src/c.py", "b.unrelated"));
        }
    }
}
