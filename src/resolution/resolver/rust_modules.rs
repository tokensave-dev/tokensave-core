//! Narrow same-named Rust functions by the inline module that declares them.
//!
//! Scoring prefers the candidate nearest to the call. A unit test often has the
//! name of the function it tests and sits closer to the function's callers, so
//! without this step their calls bind to the test.

use super::{lang_from_path, module_name, path_scope, HashMap, HashSet, MAX_SCOPE_OWNER_DEPTH};
use super::{
    simple_ref_name, Reachability, ResolvedBy, ResolvedRef, SCORED_MATCH_CONFIDENCE,
    SIMPLE_NAME_MATCH,
};
use super::{EdgeKind, Node, NodeKind, ReferenceResolver, UnresolvedRef, SELF_TYPE};
use crate::extraction::rust_calls::{self, CallForm};
use crate::resolution::rust_crates::NAMED_PARTS;

/// Languages whose declarations Rust code can use: C and C++ through a foreign
/// function interface, and Protocol Buffers through generated types. A file of
/// an unknown language is not excluded.
const LANGUAGES_USABLE_FROM_RUST: [&str; 5] = ["rust", "c", "cpp", "proto", "unknown"];

/// The parameter that takes the receiver of a method call.
const SELF_PARAMETER: &str = "self";

/// Standard library types that need no import.
const PRELUDE_TYPES: [&str; 5] = ["Vec", "String", "Box", "Option", "Result"];

const PROC_MACRO_CONFIDENCE: f64 = 0.9;
const VARIANT_CONFIDENCE: f64 = 0.95;
const OWN_TRAIT_CONFIDENCE: f64 = 0.95;

/// The attribute of a function that implements a function-like macro.
const PROC_MACRO_ATTRIBUTE: &str = "proc_macro";

/// What the source of each Rust file says about names, beyond declarations.
///
/// The identifiers are those in its `use` declarations.
/// Covers grouped, renamed and glob imports without parsing them. An identifier
/// too many only leaves a candidate in place.
#[derive(Default)]
pub(super) struct RustImports<'a> {
    reexports: HashMap<String, Vec<(&'a str, String)>>,
    methods: HashMap<&'a str, HashMap<&'a str, Vec<&'a Node>>>,
    by_file: HashMap<&'a str, HashSet<&'a str>>,
    /// Every name that some `use ... as name` in the project introduces.
    aliases: HashSet<&'a str>,
    /// The `use` declarations of each file that start at one of [`NAMED_PARTS`].
    from_named_parts: HashMap<&'a str, Vec<&'a str>>,
    /// The file and line of each `#[proc_macro]`.
    proc_macros: HashSet<(&'a str, u32)>,
}

/// The identifiers in a `use` declaration, in source order.
fn identifiers(import: &str) -> impl Iterator<Item = &str> {
    import
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|identifier| !identifier.is_empty())
}

/// The new names in a `use` declaration: `C` in `a::{B as C, D}`.
pub(in crate::resolution) fn import_aliases(import: &str) -> impl Iterator<Item = &str> {
    identifiers(import)
        .zip(identifiers(import).skip(1))
        .filter(|(keyword, _)| *keyword == "as")
        .map(|(_, alias)| alias)
}

/// The type that a `Type::function` path names, without generic arguments.
/// `None` for `Self`, for a module and for `<T as Trait>::function`.
pub(in crate::resolution) fn path_type(path: &str) -> Option<&str> {
    let path = rust_calls::spelling(path);
    let (qualifier, _) = path.rsplit_once("::")?;
    let plain = match qualifier.split_once('<') {
        Some((plain, _)) if qualifier.ends_with('>') => plain.trim_end_matches("::"),
        Some(_) => return None,
        None => qualifier,
    };
    let name = plain.rsplit("::").next()?;
    (name != SELF_TYPE && name.starts_with(char::is_uppercase)).then_some(name)
}

/// Whether `uref` is a Rust call on a receiver and `node` cannot take one: a
/// function without a `self` parameter.
///
/// The extractor writes a call on a receiver of known type as `Type::name`. No
/// path through a type names a free function either.
///
/// Methods in an `impl` that the grammar cannot read are indexed as functions,
/// so the kind alone does not decide.
pub(super) fn lacks_receiver(uref: &UnresolvedRef, node: &Node) -> bool {
    let is_function = node.kind == NodeKind::Function;
    if !(is_function || node.kind == NodeKind::Method) {
        return false;
    }
    let is_ruled_out = has_receiver(uref) || (is_function && calls_through_type(uref));
    if !is_ruled_out {
        return false;
    }
    if lang_from_path(&node.file_path) != "rust" {
        return is_function;
    }
    // The database returns an empty signature for a function without `self` and
    // none for any other (`Database::get_all_nodes_for_resolution`).
    node.signature
        .as_deref()
        .is_some_and(|signature| !signature.contains(SELF_PARAMETER))
}

fn calls_through_type(uref: &UnresolvedRef) -> bool {
    uref.reference_kind == EdgeKind::Calls
        && lang_from_path(&uref.file_path) == "rust"
        && path_type(&uref.reference_name).is_some()
}

fn has_receiver(uref: &UnresolvedRef) -> bool {
    let name = uref.reference_name.as_str();
    uref.reference_kind == EdgeKind::Calls
        && lang_from_path(&uref.file_path) == "rust"
        && (rust_calls::typed_path(name).is_some()
            || matches!(rust_calls::decode(name), Some(CallForm::Method(_)))
            || (name.contains('.') && !name.contains("::")))
}

impl<'a> RustImports<'a> {
    pub(super) fn insert(&mut self, node: &'a Node) {
        if node.kind == NodeKind::Method && lang_from_path(&node.file_path) == "rust" {
            if let Some((parent, _)) = node.qualified_name.rsplit_once("::") {
                let plain = parent.split('<').next().unwrap_or(parent);
                if let Some(owner) = plain.rsplit("::").next() {
                    self.methods
                        .entry(owner)
                        .or_default()
                        .entry(&node.name)
                        .or_default()
                        .push(node);
                }
            }
        }
        if node.kind == NodeKind::AnnotationUsage && node.name == PROC_MACRO_ATTRIBUTE {
            self.proc_macros
                .insert((node.file_path.as_str(), node.start_line));
        }
        if node.kind == NodeKind::Use && lang_from_path(&node.file_path) == "rust" {
            if let Some(tree) = node.name.strip_prefix("pub use ") {
                for (name, path) in crate::extraction::use_bindings(tree) {
                    self.reexports
                        .entry(name)
                        .or_default()
                        .push((&node.file_path, path));
                }
            }
            self.by_file
                .entry(node.file_path.as_str())
                .or_default()
                .extend(identifiers(&node.name));
            self.aliases.extend(import_aliases(&node.name));
            if identifiers(&node.name)
                .next()
                .is_some_and(|root| NAMED_PARTS.contains(&root))
            {
                self.from_named_parts
                    .entry(node.file_path.as_str())
                    .or_default()
                    .push(&node.name);
            }
        }
    }

    /// Whether `node` is a function that implements a macro.
    fn is_proc_macro(&self, node: &Node) -> bool {
        node.kind == NodeKind::Function
            && (node.attrs_start_line..=node.start_line)
                .any(|line| self.proc_macros.contains(&(node.file_path.as_str(), line)))
    }

    /// Whether `file` imports `node` or its type from the crate `part`, by name
    /// or with a glob.
    ///
    /// The crate alone is not enough: next to `use proc_macro as pm`, a file can
    /// import `Ident` from another crate.
    fn imports_from_part(&self, file: &str, part: &str, node: &Node) -> bool {
        let owner = node
            .qualified_name
            .rsplit("::")
            .nth(1)
            .and_then(|owner| owner.split('<').next());
        self.from_named_parts
            .get(file)
            .into_iter()
            .flatten()
            .filter(|import| identifiers(import).next() == Some(part))
            .any(|import| {
                import.contains('*')
                    || identifiers(import).any(|name| name == node.name || Some(name) == owner)
            })
    }

    fn mentions(&self, file: &str, module: &str) -> bool {
        self.by_file
            .get(file)
            .is_some_and(|identifiers| identifiers.contains(module))
    }
}

impl<'a> ReferenceResolver<'a> {
    /// Whether Rust code at `uref` can name `node` at all: the languages link
    /// to each other and the caller's crate can use the crate of `node`. True
    /// for every reference in another language.
    ///
    /// `proc_macro` and `test` need no dependency, but the path has to start with
    /// them or the file has to import `node` or its type from them.
    pub(super) fn is_nameable_from_rust(&self, uref: &UnresolvedRef, node: &Node) -> bool {
        lang_from_path(&uref.file_path) != "rust"
            || (LANGUAGES_USABLE_FROM_RUST.contains(&lang_from_path(&node.file_path))
                && (self.rust_crates.can_reach(&uref.file_path, &node.file_path)
                    || self
                        .rust_crates
                        .part_to_name(&uref.file_path, &node.file_path)
                        .is_some_and(|part| self.names_part(uref, part, node))))
    }

    /// Match the enum as well as the leaf. A unique leaf alone is not
    /// evidence: e.g. `Other::Unit` cannot refer to `Shape::Unit`.
    pub(super) fn resolve_rust_variant(&self, uref: &UnresolvedRef) -> Option<ResolvedRef> {
        let (path, leaf) = uref.reference_name.rsplit_once("::")?;
        let candidates = self.name_cache.get(leaf.trim())?;
        if !candidates.iter().any(|n| n.kind == NodeKind::EnumVariant) {
            return None;
        }
        let path = if path.trim() == SELF_TYPE {
            let caller = self.node_id_cache.get(uref.from_node_id.as_str())?;
            let parent = self.node_id_cache.get(caller.parent_id.as_deref()?)?;
            if parent.kind != NodeKind::Impl {
                return None;
            }
            parent.name.as_str()
        } else {
            path
        };
        let path = path.split('<').next()?.trim().trim_end_matches("::");
        let (prefix, owner) = path.rsplit_once("::").unwrap_or(("", path));
        let owner = owner.trim();
        let module = path_scope(prefix);
        // A type in the caller's own module shadows names elsewhere even
        // when it has no such variant (e.g. an associated constant).
        let local = if prefix.is_empty() || prefix == "self" {
            let scope = self.caller_module(uref).map(|m| &m.id);
            self.name_cache.get(owner).and_then(|types| {
                types.iter().find(|ty| {
                    matches!(
                        ty.kind,
                        NodeKind::Enum | NodeKind::Struct | NodeKind::TypeAlias
                    ) && ty.file_path == uref.file_path
                        && self.inline_module(ty).map(|m| &m.id) == scope
                })
            })
        } else {
            None
        };
        let mut matches = candidates.iter().filter(|node| {
            if node.kind != NodeKind::EnumVariant
                || lang_from_path(&node.file_path) != "rust"
                || !self.is_nameable_from_rust(uref, node)
            {
                return false;
            }
            if let Some(ty) = local {
                if ty.kind != NodeKind::Enum
                    || node.qualified_name.rsplit_once("::").map(|(name, _)| name)
                        != Some(ty.qualified_name.as_str())
                {
                    return false;
                }
            }
            let mut parts = super::qualified_name_without_file_prefix(node)
                .rsplit("::")
                .skip(1);
            if parts.next() != Some(owner) {
                return false;
            }
            if let Some(module) = module {
                if parts.next().or_else(|| module_name(&node.file_path)) != Some(module) {
                    return false;
                }
            }
            uref.reference_kind != EdgeKind::Calls
                || node
                    .signature
                    .as_deref()
                    .and_then(|s| s.strip_prefix(&node.name))
                    .is_some_and(|s| s.trim_start().starts_with('('))
        });
        let only = matches.next()?;
        matches.next().is_none().then(|| ResolvedRef {
            original: uref.clone(),
            target_node_id: only.id.clone(),
            confidence: VARIANT_CONFIDENCE,
            resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
        })
    }

    /// Links a macro call to the function with `#[proc_macro]` that implements
    /// it. The index has no `macro_rules!` definitions, and a function or method
    /// with the name of the macro is something else.
    pub(super) fn resolve_rust_macro(&self, uref: &UnresolvedRef) -> Option<ResolvedRef> {
        let mut implementations = self
            .name_cache
            .get(simple_ref_name(&uref.reference_name))?
            .iter()
            .filter(|node| self.rust_imports.is_proc_macro(node) && self.is_candidate(uref, node));
        let only = implementations.next()?;
        implementations.next().is_none().then(|| ResolvedRef {
            original: uref.clone(),
            target_node_id: only.id.clone(),
            confidence: PROC_MACRO_CONFIDENCE,
            resolved_by: ResolvedBy::ExactMatch.as_str().to_string(),
        })
    }

    /// Resolves `self.name()` in a method that a trait provides to the method of
    /// that trait. Its bounds are all that is known about `self`, so a method
    /// of the same name elsewhere is no candidate.
    ///
    /// A method of a supertrait is resolved like any other, because the nodes do
    /// not show the supertraits.
    pub(super) fn resolve_rust_own_trait(
        &self,
        uref: &UnresolvedRef,
        name: &str,
    ) -> Option<ResolvedRef> {
        let caller = self.node_id_cache.get(uref.from_node_id.as_str())?;
        let owner = caller.parent_id.as_deref()?;
        if self.node_id_cache.get(owner)?.kind != NodeKind::Trait {
            return None;
        }
        let method = self.name_cache.get(name)?.iter().find(|node| {
            node.kind == NodeKind::Method
                && node.parent_id.as_deref() == Some(owner)
                && !lacks_receiver(uref, node)
        })?;
        Some(ResolvedRef {
            original: uref.clone(),
            target_node_id: method.id.clone(),
            confidence: OWN_TRAIT_CONFIDENCE,
            resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
        })
    }

    /// Resolves a call of the method `name` on a receiver that shows no type.
    pub(super) fn resolve_rust_method(
        &self,
        uref: &UnresolvedRef,
        name: &str,
    ) -> Option<ResolvedRef> {
        let mut result = self.try_exact_name_match_simple(
            uref,
            name,
            Reachability::Unrestricted,
            SIMPLE_NAME_MATCH,
        )?;
        result.confidence = result.confidence.min(SCORED_MATCH_CONFIDENCE);
        Some(result)
    }

    /// Whether `uref` shows that `node` is from the crate `part`.
    fn names_part(&self, uref: &UnresolvedRef, part: &str, node: &Node) -> bool {
        uref.reference_name
            .split_once("::")
            .is_some_and(|(root, _)| root == part)
            || self
                .rust_imports
                .imports_from_part(&uref.file_path, part, node)
    }

    /// Match the module chain, including inline modules nested in a file.
    /// The common unqualified case never constructs a path.
    fn matches_module(&self, uref: &UnresolvedRef, module: &str, node: &Node, owner: &str) -> bool {
        if NAMED_PARTS.contains(&module) {
            return self
                .rust_crates
                .part_to_name(&uref.file_path, &node.file_path)
                == Some(module);
        }
        let modules = |file: &str, inline: Option<&Node>| {
            let path = file.strip_suffix(".rs").unwrap_or(file);
            let path = path.rsplit_once("/src/").map_or_else(
                || path.strip_prefix("src/").unwrap_or(path),
                |(_, tail)| tail,
            );
            let mut names: Vec<_> = path.split('/').map(str::to_string).collect();
            if names
                .last()
                .is_some_and(|stem| matches!(stem.as_str(), "lib" | "main" | "mod"))
            {
                names.pop();
            }
            if let Some(inline) = inline {
                names.extend(
                    super::qualified_name_without_file_prefix(inline)
                        .split("::")
                        .map(str::to_string),
                );
            }
            names
        };
        let declared = modules(&node.file_path, self.inline_module(node));
        let same_package = self
            .rust_crates
            .same_package(&uref.file_path, &node.file_path);
        let mut parts = module.split("::").peekable();
        let package = self.rust_crates.package_name(&node.file_path);
        let named_library = package.is_some()
            && parts.peek().copied() == package
            && node.file_path != uref.file_path;
        let rooted = named_library || parts.peek() == Some(&"crate");
        if !same_package || named_library {
            if parts.next() != package {
                return false;
            }
        } else if parts.peek() == Some(&"crate") {
            parts.next();
        }
        if parts.peek().is_none() {
            if declared.is_empty() {
                return true;
            }
            return self
                .rust_imports
                .reexports
                .get(owner)
                .is_some_and(|exports| {
                    exports.iter().any(|(file, path)| {
                        self.rust_crates.same_package(file, &node.file_path)
                            && file.ends_with("lib.rs")
                            && path
                                .trim_start_matches("crate::")
                                .split("::")
                                .eq(declared.iter().map(String::as_str).chain([owner]))
                    })
                });
        }
        let mut expected = match parts.peek() {
            Some(&"self" | &"super") => {
                let mut names = modules(&uref.file_path, self.caller_module(uref));
                if parts.peek() == Some(&"self") {
                    parts.next();
                }
                while parts.peek() == Some(&"super") {
                    parts.next();
                    if names.pop().is_none() {
                        return false;
                    }
                }
                names
            }
            _ if rooted => Vec::new(),
            _ => modules(&uref.file_path, self.caller_module(uref)),
        };
        expected.extend(parts.map(str::to_string));
        declared == expected
    }

    /// Return all equally eligible methods. An empty set permits the ordinary
    /// trait and alias fallbacks, while a tie must stop resolution.
    pub(super) fn rust_methods(&self, uref: &UnresolvedRef) -> Vec<&'a Node> {
        let path = rust_calls::spelling(&uref.reference_name);
        let Some(owner) = path_type(path) else {
            return Vec::new();
        };
        let Some((prefix, method)) = path.rsplit_once("::") else {
            return Vec::new();
        };
        let Some(methods) = self
            .rust_imports
            .methods
            .get(owner)
            .and_then(|names| names.get(method))
        else {
            return Vec::new();
        };
        let module = prefix
            .split('<')
            .next()
            .unwrap_or(prefix)
            .trim_end_matches("::")
            .rsplit_once("::")
            .map(|(module, _)| module);
        let caller = self.caller_module(uref);
        let mut best = Vec::new();
        let mut rank = (0, false);
        for &node in methods {
            if !self.is_candidate(uref, node) || lacks_receiver(uref, node) {
                continue;
            }
            let enclosing = self.inline_module(node);
            let local = node.file_path == uref.file_path
                && caller.map(|m| &m.id) == enclosing.map(|m| &m.id);
            let priority = if let Some(module) = module {
                if !self.matches_module(uref, module, node, owner) {
                    continue;
                }
                3
            } else if local {
                3
            } else if node.file_path == uref.file_path {
                2
            } else {
                1
            };
            // Inherent methods precede trait implementations on the same type.
            let inherent = node
                .parent_id
                .as_deref()
                .and_then(|id| self.node_id_cache.get(id))
                .is_some_and(|parent| {
                    parent.kind == NodeKind::Impl
                        && !parent
                            .signature
                            .as_deref()
                            .is_some_and(|sig| sig.contains(" for "))
                });
            let priority = (priority, inherent);
            if priority > rank {
                best.clear();
                rank = priority;
            }
            if priority == rank {
                best.push(node);
            }
        }
        best
    }

    pub(super) fn resolve_rust_path(&self, uref: &UnresolvedRef) -> Option<ResolvedRef> {
        let path = rust_calls::spelling(&uref.reference_name);
        let mut plain = uref.clone();
        path.clone_into(&mut plain.reference_name);
        if super::rust_library::is_library_path(&plain) {
            return self.resolve_library_path(&plain);
        }
        match self.rust_methods(uref).as_slice() {
            [node] => {
                return Some(ResolvedRef {
                    original: uref.clone(),
                    target_node_id: node.id.clone(),
                    confidence: 0.95,
                    resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
                })
            }
            [] => {}
            _ => return None,
        }
        let owner = path_type(path)?;
        let typed = rust_calls::typed_path(&uref.reference_name).is_some();
        if typed
            && !self.is_known_name(owner)
            && !PRELUDE_TYPES.contains(&owner)
            && path.matches("::").count() == 1
            && !self.rust_imports.aliases.contains(owner)
        {
            let name = simple_ref_name(path);
            plain.reference_name = rust_calls::encode_method(name);
            return self.resolve_rust_method(&plain, name);
        }
        if path.matches("::").count() > 1
            && !path.contains('<')
            && !self.is_rust_type_alias(owner)
            && !self.rust_imports.aliases.contains(owner)
        {
            return None;
        }
        if typed {
            return self.try_exact_name_match_simple(
                &plain,
                simple_ref_name(path),
                Reachability::Unrestricted,
                super::PATH_TAIL_MATCH,
            );
        }
        self.resolve_ordinary_ref(&plain)
    }

    /// Keeps the members of the type that a Rust call names.
    ///
    /// `Vec::with_capacity()` never calls `Recorder::with_capacity`. A type
    /// without such a member can still get one from a trait, so the methods
    /// that a trait declares or implements for all types stay. An alias can
    /// stand for any type, so a call through one is not narrowed. The index
    /// has no aliases from function bodies and macros, so neither is a call
    /// through a name of unknown origin.
    pub(super) fn narrow_to_rust_type<'n>(
        &self,
        uref: &UnresolvedRef,
        candidates: Vec<&'n Node>,
    ) -> Vec<&'n Node> {
        if uref.reference_kind != EdgeKind::Calls || lang_from_path(&uref.file_path) != "rust" {
            return candidates;
        }
        let Some(name) = path_type(&uref.reference_name) else {
            return candidates;
        };
        if !self.is_known_rust_type(uref, name)
            || self.rust_imports.aliases.contains(name)
            || self.is_rust_type_alias(name)
        {
            return candidates;
        }
        let (members, others): (Vec<&Node>, Vec<&Node>) = candidates
            .into_iter()
            .partition(|node| self.is_in_scope(node, name));
        if !members.is_empty() {
            return members;
        }
        others
            .into_iter()
            .filter(|node| self.is_available_to_other_types(node))
            .collect()
    }

    /// Whether the file shows where the type `name` comes from.
    fn is_known_rust_type(&self, uref: &UnresolvedRef, name: &str) -> bool {
        PRELUDE_TYPES.contains(&name)
            || self.is_known_name(name)
            || self.rust_imports.mentions(&uref.file_path, name)
            // A written-out path does not start at a local alias.
            || uref.reference_name.matches("::").count() > 1
    }

    fn is_rust_type_alias(&self, name: &str) -> bool {
        self.name_cache.get(name).is_some_and(|nodes| {
            nodes.iter().any(|node| {
                node.kind == NodeKind::TypeAlias && lang_from_path(&node.file_path) == "rust"
            })
        })
    }

    /// Whether `node` belongs to a trait or to `impl<T> Trait for T`.
    fn is_available_to_other_types(&self, node: &Node) -> bool {
        node.parent_id
            .as_deref()
            .and_then(|id| self.node_id_cache.get(id))
            .is_some_and(|parent| match parent.kind {
                NodeKind::Trait => true,
                // By convention, a type parameter has a one-letter name.
                NodeKind::Impl => {
                    let name = parent.name.trim_start_matches(['&', ' ']);
                    name.len() == 1 && name.starts_with(char::is_uppercase)
                }
                _ => false,
            })
    }

    /// Drops functions that a Rust call cannot name from where it stands.
    ///
    /// Returns `candidates` unchanged when nothing would remain, so a module
    /// layout this does not model still resolves by score. A path that matches
    /// no function is also left alone: `helix_event::dispatch()` may name a
    /// re-export, and dropping every function would leave only methods.
    pub(super) fn narrow_rust_functions<'n>(
        &self,
        uref: &UnresolvedRef,
        candidates: Vec<&'n Node>,
    ) -> Vec<&'n Node> {
        if candidates.len() < 2
            || uref.reference_kind != EdgeKind::Calls
            || lang_from_path(&uref.file_path) != "rust"
        {
            return candidates;
        }
        let nameable: Vec<&Node> = candidates
            .iter()
            .copied()
            .filter(|node| node.kind != NodeKind::Function || self.can_name(uref, node))
            .collect();
        let is_path = rust_calls::spelling(&uref.reference_name).contains("::");
        if nameable
            .iter()
            .any(|node| !is_path || node.kind == NodeKind::Function)
        {
            nameable
        } else {
            candidates
        }
    }

    /// Whether the path written in `uref` can name the function `node`.
    fn can_name(&self, uref: &UnresolvedRef, node: &Node) -> bool {
        let module = self.inline_module(node);
        // The form of a call has a `::` that the source does not have.
        let written = rust_calls::spelling(&uref.reference_name);
        let written = rust_calls::self_method(written).unwrap_or(written);
        let Some((qualifier, _)) = written.rsplit_once("::") else {
            return written.contains('.') || self.can_name_bare(uref, node, module);
        };
        if let Some(scope) = path_scope(qualifier) {
            // `path::parse` names an item of `path`, not of `path::tests`.
            return match module {
                Some(module) => module.name == scope,
                None => module_name(&node.file_path) == Some(scope),
            };
        }
        self.is_relative_module(uref, qualifier, module)
            .is_none_or(|named| named && node.file_path == uref.file_path)
    }

    /// A bare name reaches into an inline module of its own file only from
    /// inside that module or through an import.
    fn can_name_bare(&self, uref: &UnresolvedRef, node: &Node, module: Option<&Node>) -> bool {
        let Some(module) = module else {
            return true;
        };
        if node.file_path != uref.file_path
            || self.rust_imports.mentions(&uref.file_path, &module.name)
        {
            return true;
        }
        let mut enclosing = self.caller_module(uref);
        for _ in 0..MAX_SCOPE_OWNER_DEPTH {
            match enclosing {
                Some(current) if current.id == module.id => return true,
                Some(current) => enclosing = self.inline_module(current),
                None => return false,
            }
        }
        true
    }

    /// Whether `module`, or the top level of the file for `None`, is the one
    /// that a `self` or `super` path names. `None` for any other path, and for
    /// one that leaves the file.
    fn is_relative_module(
        &self,
        uref: &UnresolvedRef,
        qualifier: &str,
        module: Option<&Node>,
    ) -> Option<bool> {
        let mut named = self.caller_module(uref);
        for segment in qualifier.split("::") {
            match segment {
                "self" => {}
                "super" => named = self.inline_module(named?),
                _ => return None,
            }
        }
        Some(named.map(|named| named.id.as_str()) == module.map(|module| module.id.as_str()))
    }

    fn caller_module(&self, uref: &UnresolvedRef) -> Option<&'a Node> {
        let caller = self.node_id_cache.get(uref.from_node_id.as_str())?;
        self.inline_module(caller)
    }

    /// The nearest `mod name { ... }` around `node`, or `None` at the top level
    /// of its file.
    fn inline_module(&self, node: &Node) -> Option<&'a Node> {
        let mut owner = node.parent_id.as_deref();
        for _ in 0..MAX_SCOPE_OWNER_DEPTH {
            let parent = self.node_id_cache.get(owner?)?;
            if parent.kind == NodeKind::Module {
                return Some(parent);
            }
            owner = parent.parent_id.as_deref();
        }
        None
    }
}
