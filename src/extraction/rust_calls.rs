//! Forms of a Rust call that its name alone does not show.
//!
//! `panic!()` runs a macro and not a function called `panic`, and `x.parse()`
//! runs a method and not a free function called `parse`. The extractor
//! records the form in front of the name, and the resolver uses it to pick a
//! target. Whoever reads the stored references gets the name as written.

const MACRO_PREFIX: &str = "<rust-macro>::";
const METHOD_PREFIX: &str = "<rust-method>::";
const TYPED_PREFIX: &str = "<rust-typed>::";
const SELF_PREFIX: &str = "self.";

/// A call with a form that limits its possible targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallForm<'r> {
    /// `path!(...)`, with the path as written.
    Macro(&'r str),
    /// `receiver.name(...)`, with the name alone.
    Method(&'r str),
}

/// The reference for a call of the macro `path`.
pub(super) fn encode_macro(path: &str) -> String {
    format!("{MACRO_PREFIX}{path}")
}

/// A receiver inferred from a binding. The same spelling written directly
/// in the source could instead be a tuple variant constructor.
pub(super) fn typed_method(ty: &str, method: &str) -> String {
    format!("{TYPED_PREFIX}{ty}::{method}")
}

pub(crate) fn typed_path(reference: &str) -> Option<&str> {
    reference.strip_prefix(TYPED_PREFIX)
}

/// The reference for a call of the method `name` on some receiver.
pub(crate) fn encode_method(name: &str) -> String {
    format!("{METHOD_PREFIX}{name}")
}

/// The reference for a call of the method `name` on `self`.
pub(super) fn self_call(name: &str) -> String {
    format!("{SELF_PREFIX}{name}")
}

/// The method that `reference` calls on `self`, not on one of its fields.
pub(crate) fn self_method(reference: &str) -> Option<&str> {
    reference
        .strip_prefix(SELF_PREFIX)
        .filter(|name| !name.contains(['.', ':']))
}

/// The form recorded in `reference`, if any.
pub(crate) fn decode(reference: &str) -> Option<CallForm<'_>> {
    let macro_call = reference.strip_prefix(MACRO_PREFIX).map(CallForm::Macro);
    macro_call.or_else(|| reference.strip_prefix(METHOD_PREFIX).map(CallForm::Method))
}

/// The reference as written in the source, without the form.
pub(crate) fn spelling(reference: &str) -> &str {
    match decode(reference) {
        Some(CallForm::Macro(name) | CallForm::Method(name)) => name,
        None => typed_path(reference).unwrap_or(reference),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolution::simple_ref_name;

    #[test]
    fn a_marked_call_keeps_its_name_and_its_path() {
        let encoded = encode_macro("std::panic");
        assert_eq!(decode(&encoded), Some(CallForm::Macro("std::panic")));
        assert_eq!(spelling(&encoded), "std::panic");
        assert_eq!(simple_ref_name(&encoded), "panic");
        assert_eq!(decode("std::panic"), None);
        let encoded = encode_method("parse");
        assert_eq!(decode(&encoded), Some(CallForm::Method("parse")));
        assert_eq!(spelling(&encoded), "parse");
        assert_eq!(simple_ref_name(&encoded), "parse");
        assert_eq!(spelling("std::panic"), "std::panic");
    }

    #[test]
    fn a_call_on_self_is_told_from_a_call_on_a_field() {
        assert_eq!(self_method(&self_call("run")), Some("run"));
        for other in ["self.items.run", "self.run::<u8>", "run", "itself.run"] {
            assert_eq!(self_method(other), None, "{other}");
        }
    }
}
