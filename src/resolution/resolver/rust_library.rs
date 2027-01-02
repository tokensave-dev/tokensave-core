//! Resolves fully written paths into the standard library, for a project that
//! contains its source (#159).
//!
//! `std::process::Command::new` states the module and the type, so the target
//! has to be in exactly that place. The library also exports items under a
//! shorter path than the one they are declared in: `std::iter::repeat` is
//! declared in `core::iter::sources::repeat`. The graph has no such exports, so
//! a longer path counts if it is the only one. Everything else, such as an item
//! that is exported from an unrelated module, stays unresolved.

use super::{
    lang_from_path, qualified_name_without_file_prefix, DIRECTORY_MODULE_STEMS, RUST_EXTERNAL_ROOTS,
};
use super::{EdgeKind, Node, NodeKind, ReferenceResolver, ResolvedBy, ResolvedRef, UnresolvedRef};
use crate::types::Visibility;

const LIBRARY_PATH_CONFIDENCE: f64 = 0.95;

/// The directory of a package with its modules.
const SOURCE_DIR: &str = "src/";

/// Modules that no path from outside of the package can name.
const TEST_MODULE: &str = "tests";

/// Whether `uref` is a Rust path that starts at `std`, `core` or `alloc`.
pub(super) fn is_library_path(uref: &UnresolvedRef) -> bool {
    lang_from_path(&uref.file_path) == "rust"
        && uref
            .reference_name
            .split_once("::")
            .is_some_and(|(root, _)| RUST_EXTERNAL_ROOTS.contains(&root))
}

/// A declaration that a path may name.
struct Candidate<'a> {
    node: &'a Node,
    /// Whether its modules and owner are the ones in the path, with none
    /// between them.
    is_exact: bool,
    /// Whether it is in the package that the path starts with.
    is_in_root: bool,
}

impl<'a> ReferenceResolver<'a> {
    /// The declaration in the project's own standard library that the path in
    /// `uref` names. `None` without such a library, without a match, and when
    /// several declarations match equally well.
    pub(super) fn resolve_library_path(&self, uref: &UnresolvedRef) -> Option<ResolvedRef> {
        let mut path = path_segments(&uref.reference_name);
        let name = path.pop()?;
        let (root, scopes) = path.split_first()?;
        let candidates: Vec<Candidate<'_>> = self
            .name_cache
            .get(name)?
            .iter()
            .filter(|node| is_library_item(uref, node) && self.is_candidate(uref, node))
            .filter_map(|node| self.library_candidate(uref, node, root, scopes))
            .collect();
        let best = [(true, true), (true, false), (false, true), (false, false)]
            .into_iter()
            .map(|(is_exact, is_in_root)| {
                let mut found = candidates
                    .iter()
                    .filter(|c| c.is_exact == is_exact && c.is_in_root == is_in_root);
                (found.next(), found.next())
            })
            .find(|(first, _)| first.is_some())?;
        let (Some(only), None) = best else {
            return None;
        };
        Some(ResolvedRef {
            original: uref.clone(),
            target_node_id: only.node.id.clone(),
            confidence: LIBRARY_PATH_CONFIDENCE,
            resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
        })
    }

    fn library_candidate(
        &self,
        uref: &UnresolvedRef,
        node: &'a Node,
        root: &str,
        scopes: &[&str],
    ) -> Option<Candidate<'a>> {
        let file = self
            .rust_crates
            .library_path(&uref.file_path, root, &node.file_path)?;
        let mut declared = file_modules(file.in_package)?;
        declared.extend(path_segments(qualified_name_without_file_prefix(node)));
        declared.pop();
        let is_exact = declared == scopes;
        (is_exact || is_shortened(scopes, &declared, node)).then_some(Candidate {
            node,
            is_exact,
            is_in_root: file.is_in_root,
        })
    }
}

/// Whether a path may name `node` at all: a call names a function, any other
/// reference a type.
fn is_library_item(uref: &UnresolvedRef, node: &Node) -> bool {
    uref.reference_kind == EdgeKind::Calls
        || matches!(
            node.kind,
            NodeKind::Struct
                | NodeKind::Enum
                | NodeKind::Union
                | NodeKind::Trait
                | NodeKind::TypeAlias
        )
}

/// Whether `scopes` can be a shorter public path to `node`, which is declared
/// in `declared`: the same first module and owner, with modules left out.
fn is_shortened(scopes: &[&str], declared: &[&str], node: &Node) -> bool {
    let (Some(first), Some(last)) = (scopes.first(), scopes.last()) else {
        return false;
    };
    if declared.first() != Some(first) || declared.contains(&TEST_MODULE) {
        return false;
    }
    let owner = declared.last().filter(|name| is_type_name(name));
    let is_same_owner = if is_type_name(last) {
        owner == Some(last)
    } else {
        // Only a public item can be exported again.
        owner.is_none() && node.kind != NodeKind::Method && node.visibility == Visibility::Pub
    };
    let mut declared = declared.iter();
    is_same_owner
        && scopes
            .iter()
            .all(|scope| declared.any(|name| name == scope))
}

fn is_type_name(name: &str) -> bool {
    name.starts_with(char::is_uppercase)
}

/// The modules that a file stands for: `sync` and `mpsc` for
/// `src/sync/mpsc/mod.rs`. `None` for a file outside of `src`.
fn file_modules(in_package: &str) -> Option<Vec<&str>> {
    let path = in_package.strip_prefix(SOURCE_DIR)?;
    let mut modules: Vec<&str> = path.strip_suffix(".rs")?.split('/').collect();
    if modules
        .last()
        .is_some_and(|stem| DIRECTORY_MODULE_STEMS.contains(stem))
    {
        modules.pop();
    }
    Some(modules)
}

/// The names in a `::` path, without generic arguments: `vec`, `Vec` and `new`
/// in `vec::Vec::<u8>::new` and in `vec::Vec<T, A>::new`.
fn path_segments(path: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    for (index, character) in path.char_indices() {
        match character {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => {
                segments.push(&path[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    segments.push(&path[start..]);
    segments
        .into_iter()
        .filter_map(|segment| segment.split('<').next())
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_read_without_its_generic_arguments() {
        for path in [
            "vec::Vec::new",
            "vec::Vec::<u8>::new",
            "vec::Vec<T, A>::new",
            "vec::Vec<a::B<C>>::new",
        ] {
            assert_eq!(path_segments(path), ["vec", "Vec", "new"], "{path}");
        }
    }

    #[test]
    fn a_file_stands_for_its_modules() {
        for (file, expected) in [
            ("src/lib.rs", Some(&[][..])),
            ("src/process.rs", Some(&["process"][..])),
            ("src/sync/mpsc/mod.rs", Some(&["sync", "mpsc"][..])),
            ("tests/process.rs", None),
        ] {
            assert_eq!(file_modules(file).as_deref(), expected, "{file}");
        }
    }
}
