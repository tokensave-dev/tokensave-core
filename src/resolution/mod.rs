//! Resolves references from tree-sitter extraction against known graph nodes.
//!
//! The resolver borrows preloaded nodes; persistence stays with the caller.
mod constants;
pub(crate) mod js_specifier;
mod resolver;
mod rust_crates;
mod touched;
mod touched_python;
mod variants;

pub use js_specifier::relative_module_candidates;
pub(crate) use resolver::go_embeds_from_refs;
pub(crate) use resolver::go_surface;
pub(crate) use resolver::go_surface_type_key;
pub(crate) use resolver::target_ref_name;
pub use resolver::{
    csharp_type_name, has_typed_receiver_refs, is_csharp, is_gdscript, is_go, simple_ref_name,
    ReferenceResolver, CSHARP_SIMPLE_NAME_ROOT,
};
pub(crate) use rust_crates::RustCrates;
pub use touched::{index_keys_for_test, AmbiguityRefKey, TouchedNode, TouchedSet};
pub(crate) use touched_python::import_surface;
pub use variants::{
    emit_variant_edges, propagate_variant_edges, variant_groups_from_candidates,
    CALLABLE_KIND_NAMES,
};
