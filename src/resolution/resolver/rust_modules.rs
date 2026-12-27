//! Narrow same-named Rust functions by the inline module that declares them.
//!
//! Scoring prefers the candidate nearest to the call. A unit test often has the
//! name of the function it tests and sits closer to the function's callers, so
//! without this step their calls bind to the test.

use super::{lang_from_path, module_name, path_scope, HashMap, HashSet, MAX_SCOPE_OWNER_DEPTH};
use super::{EdgeKind, Node, NodeKind, ReferenceResolver, UnresolvedRef, SELF_TYPE};

/// Languages whose declarations Rust code can use: C and C++ through a foreign
/// function interface, and Protocol Buffers through generated types. A file of
/// an unknown language is not excluded.
const LANGUAGES_USABLE_FROM_RUST: [&str; 5] = ["rust", "c", "cpp", "proto", "unknown"];

/// Standard library types that need no import.
const PRELUDE_TYPES: [&str; 5] = ["Vec", "String", "Box", "Option", "Result"];

/// Every identifier in the `use` declarations of each Rust file.
///
/// Covers grouped, renamed and glob imports without parsing them. An identifier
/// too many only leaves a candidate in place.
#[derive(Default)]
pub(super) struct RustImports<'a> {
    by_file: HashMap<&'a str, HashSet<&'a str>>,
    /// Every name that some `use ... as name` in the project introduces.
    aliases: HashSet<&'a str>,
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
    let (qualifier, _) = path.rsplit_once("::")?;
    let plain = match qualifier.split_once('<') {
        Some((plain, _)) if qualifier.ends_with('>') => plain.trim_end_matches("::"),
        Some(_) => return None,
        None => qualifier,
    };
    let name = plain.rsplit("::").next()?;
    (name != SELF_TYPE && name.starts_with(char::is_uppercase)).then_some(name)
}

impl<'a> RustImports<'a> {
    pub(super) fn insert(&mut self, node: &'a Node) {
        if node.kind == NodeKind::Use && lang_from_path(&node.file_path) == "rust" {
            self.by_file
                .entry(node.file_path.as_str())
                .or_default()
                .extend(identifiers(&node.name));
            self.aliases.extend(import_aliases(&node.name));
        }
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
    pub(super) fn is_nameable_from_rust(&self, uref: &UnresolvedRef, node: &Node) -> bool {
        lang_from_path(&uref.file_path) != "rust"
            || (LANGUAGES_USABLE_FROM_RUST.contains(&lang_from_path(&node.file_path))
                && self.rust_crates.can_reach(&uref.file_path, &node.file_path))
    }

    /// Finds a unique method declared in the caller's own module. A bare
    /// `Type::method` suffix can also match unrelated modules or integration
    /// test targets that happen to name their types and methods identically.
    pub(super) fn rust_local_qualified_method(&self, uref: &UnresolvedRef) -> Option<&'a Node> {
        if uref.reference_kind != EdgeKind::Calls || lang_from_path(&uref.file_path) != "rust" {
            return None;
        }
        let (owner, _) = uref.reference_name.split_once("::")?;
        if path_type(&uref.reference_name) != Some(owner) {
            return None;
        }
        let scope = self
            .caller_module(uref)
            .map_or(uref.file_path.as_str(), |module| {
                module.qualified_name.as_str()
            });
        let local = format!("{scope}::{}", uref.reference_name);
        let mut candidates = self
            .qualified_name_cache
            .get(local.as_str())?
            .iter()
            .copied()
            .filter(|node| node.kind == NodeKind::Method && self.is_candidate(uref, node));
        let candidate = candidates.next()?;
        candidates.next().is_none().then_some(candidate)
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
        let is_path = uref.reference_name.contains("::");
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
        let Some((qualifier, _)) = uref.reference_name.rsplit_once("::") else {
            return self.can_name_bare(uref, node, module);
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
            || uref.reference_name.contains('.')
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
