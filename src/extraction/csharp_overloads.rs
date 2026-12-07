//! Same-type overload selection for C# calls (#1310).
//!
//! A bare call `Run(x)` or `this.Run(x)` inside a type that declares several
//! `Run` overloads used to reach the resolver as a name tie, so it was
//! recorded as an ambiguous call with no edge. The extractor sees both the
//! overloads' parameter lists and the call's arguments, so it picks the
//! overload when the evidence is unambiguous: the argument count (honoring
//! optional and `params` parameters) and the argument types it can tell
//! (literals, typed variables and parameters, `x.Length` and `x.Count`).
//!
//! Unknown argument and parameter types never rule an overload out, so the
//! selection only narrows a tie; when more or less than one overload is left,
//! the call stays with the resolver as before.

use std::collections::HashMap;

use tree_sitter::Node as TsNode;

use crate::extraction::ts_state::ExtractionState;
use crate::resolution::csharp_type_name;
use crate::types::{generate_node_id, NodeKind};

/// C# keyword type names and their `System` aliases, normalized to the
/// keyword. Only these types are compared: any other type may convert
/// implicitly (inheritance, interfaces, user conversions), so it never rules
/// an overload out.
const BUILTIN_TYPE_ALIASES: &[(&str, &str)] = &[
    ("string", "string"),
    ("String", "string"),
    ("char", "char"),
    ("Char", "char"),
    ("bool", "bool"),
    ("Boolean", "bool"),
    ("sbyte", "sbyte"),
    ("SByte", "sbyte"),
    ("byte", "byte"),
    ("Byte", "byte"),
    ("short", "short"),
    ("Int16", "short"),
    ("ushort", "ushort"),
    ("UInt16", "ushort"),
    ("int", "int"),
    ("Int32", "int"),
    ("uint", "uint"),
    ("UInt32", "uint"),
    ("long", "long"),
    ("Int64", "long"),
    ("ulong", "ulong"),
    ("UInt64", "ulong"),
    ("float", "float"),
    ("Single", "float"),
    ("double", "double"),
    ("Double", "double"),
    ("decimal", "decimal"),
    ("Decimal", "decimal"),
];

/// Implicit numeric conversions (C# spec §10.2.3), as `from -> to` pairs,
/// plus `char` to the integral types that can hold it.
const IMPLICIT_NUMERIC_CONVERSIONS: &[(&str, &[&str])] = &[
    (
        "sbyte",
        &["short", "int", "long", "float", "double", "decimal"],
    ),
    (
        "byte",
        &[
            "short", "ushort", "int", "uint", "long", "ulong", "float", "double", "decimal",
        ],
    ),
    ("short", &["int", "long", "float", "double", "decimal"]),
    (
        "ushort",
        &["int", "uint", "long", "ulong", "float", "double", "decimal"],
    ),
    ("int", &["long", "float", "double", "decimal"]),
    ("uint", &["long", "ulong", "float", "double", "decimal"]),
    ("long", &["float", "double", "decimal"]),
    ("ulong", &["float", "double", "decimal"]),
    (
        "char",
        &[
            "ushort", "int", "uint", "long", "ulong", "float", "double", "decimal",
        ],
    ),
    ("float", &["double"]),
];

/// Members whose value is an `int` on the types that commonly declare them
/// (strings, arrays, collections).
const INT_VALUED_MEMBERS: &[&str] = &["Length", "Count"];

/// The tree-sitter kinds of string-valued expressions.
const STRING_EXPRESSION_KINDS: &[&str] = &[
    "string_literal",
    "verbatim_string_literal",
    "raw_string_literal",
    "interpolated_string_expression",
];

/// Type declarations whose members the selection looks at.
const OVERLOAD_OWNER_KINDS: &[&str] = &[
    "class_declaration",
    "struct_declaration",
    "record_declaration",
    "record_struct_declaration",
    "interface_declaration",
];

/// One declared parameter: its normalized built-in type, if it has one.
struct Param {
    builtin: Option<&'static str>,
    optional: bool,
    is_params: bool,
}

/// One overload: its node id and parameter list.
pub(super) struct Overload {
    id: String,
    params: Vec<Param>,
}

/// Method overloads of one type, by name. Names declared once are left out:
/// they are no tie.
pub(super) type Overloads = HashMap<String, Vec<Overload>>;

/// The keyword form of a built-in type name, or `None` for any other type.
fn builtin(type_name: &str) -> Option<&'static str> {
    BUILTIN_TYPE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == type_name)
        .map(|(_, keyword)| *keyword)
}

/// Whether an argument of built-in type `arg` can bind to a parameter of
/// built-in type `param`.
fn converts(arg: &str, param: &str) -> bool {
    arg == param
        || IMPLICIT_NUMERIC_CONVERSIONS
            .iter()
            .any(|(from, to)| *from == arg && to.contains(&param))
}

/// Method overloads declared directly in `owner`'s body.
pub(super) fn collect(state: &ExtractionState, owner: Option<TsNode<'_>>) -> Overloads {
    let mut by_name: Overloads = HashMap::new();
    let Some(owner) = owner.filter(|o| OVERLOAD_OWNER_KINDS.contains(&o.kind())) else {
        return by_name;
    };
    let Some(body) = owner.child_by_field_name("body") else {
        return by_name;
    };
    let mut cursor = body.walk();
    for member in body.named_children(&mut cursor) {
        if member.kind() != "method_declaration" {
            continue;
        }
        let Some(name) = member.child_by_field_name("name") else {
            continue;
        };
        let name = state.node_text(name);
        let line = member.start_position().row as u32;
        let id = generate_node_id(&state.file_path, &NodeKind::Method, &name, line);
        let params = member
            .child_by_field_name("parameters")
            .map(|list| parameters(state, list))
            .unwrap_or_default();
        by_name
            .entry(name)
            .or_default()
            .push(Overload { id, params });
    }
    by_name.retain(|_, overloads| overloads.len() > 1);
    by_name
}

fn parameters(state: &ExtractionState, list: TsNode<'_>) -> Vec<Param> {
    let mut out = Vec::new();
    let mut cursor = list.walk();
    for p in list.named_children(&mut cursor) {
        if !matches!(p.kind(), "parameter" | "parameter_array") {
            continue;
        }
        let mut is_params = p.kind() == "parameter_array";
        let mut optional = false;
        let mut inner = p.walk();
        for c in p.children(&mut inner) {
            match c.kind() {
                "params" => is_params = true,
                "modifier" if state.node_text(c) == "params" => is_params = true,
                "equals_value_clause" => optional = true,
                _ => {}
            }
        }
        // A `params T[]` parameter is compared by its element type, which
        // needs no comparison here: an array type is never a built-in.
        let builtin = p
            .child_by_field_name("type")
            .filter(|_| !is_params)
            .and_then(|t| csharp_type_name(&state.node_text(t)).and_then(builtin));
        out.push(Param {
            builtin,
            optional,
            is_params,
        });
    }
    out
}

/// The overload a call binds to, when exactly one of `candidates` fits, or
/// when exactly one of several fitting overloads matches every argument type
/// it can compare exactly (C# prefers the identity conversion). `arg_types`
/// holds the built-in type of each argument the caller could tell.
fn select<'o>(candidates: &'o [Overload], arg_types: &[Option<&str>]) -> Option<&'o Overload> {
    let argc = arg_types.len();
    let fitting: Vec<&Overload> = candidates
        .iter()
        .filter(|o| {
            let has_params = o.params.last().is_some_and(|p| p.is_params);
            let fixed = o.params.len() - usize::from(has_params);
            let required = o.params[..fixed].iter().filter(|p| !p.optional).count();
            let arity_ok = argc >= required && (argc <= fixed || has_params);
            arity_ok
                && arg_types
                    .iter()
                    .zip(&o.params[..fixed.min(argc)])
                    .all(|(arg, param)| match (arg, param.builtin) {
                        (Some(arg), Some(param)) => converts(arg, param),
                        _ => true,
                    })
        })
        .collect();
    if let [only] = fitting.as_slice() {
        return Some(only);
    }
    let mut exact = fitting.into_iter().filter(|o| {
        let mut compared = false;
        let all_exact =
            arg_types
                .iter()
                .zip(&o.params)
                .all(|(arg, param)| match (arg, param.builtin) {
                    (Some(arg), Some(param)) => {
                        compared = true;
                        *arg == param
                    }
                    _ => true,
                });
        all_exact && compared
    });
    let first = exact.next()?;
    exact.next().is_none().then_some(first)
}

/// The built-in type of an argument expression, when it is evident.
/// `var_type` gives the declared type of a variable or parameter in scope.
fn argument_type(
    state: &ExtractionState,
    expr: TsNode<'_>,
    var_type: &dyn Fn(&str) -> Option<String>,
) -> Option<&'static str> {
    let kind = expr.kind();
    if STRING_EXPRESSION_KINDS.contains(&kind) {
        return Some("string");
    }
    match kind {
        "character_literal" => Some("char"),
        "boolean_literal" => Some("bool"),
        "integer_literal" => {
            let text = state.node_text(expr).to_ascii_lowercase();
            if text.ends_with("ul") || text.ends_with("lu") {
                Some("ulong")
            } else if text.ends_with('l') {
                Some("long")
            } else if text.ends_with('u') {
                Some("uint")
            } else {
                Some("int")
            }
        }
        "real_literal" => {
            let text = state.node_text(expr).to_ascii_lowercase();
            if text.ends_with('f') {
                Some("float")
            } else if text.ends_with('m') {
                Some("decimal")
            } else {
                Some("double")
            }
        }
        "parenthesized_expression" => {
            let mut c = expr.walk();
            let inner = expr.named_children(&mut c).next()?;
            argument_type(state, inner, var_type)
        }
        "cast_expression" => expr
            .child_by_field_name("type")
            .and_then(|t| csharp_type_name(&state.node_text(t)).and_then(builtin)),
        "identifier" => {
            let text = state.node_text(expr);
            let name = text.strip_prefix('@').unwrap_or(&text);
            var_type(name).as_deref().and_then(builtin)
        }
        "member_access_expression" => expr
            .child_by_field_name("name")
            .filter(|n| INT_VALUED_MEMBERS.contains(&state.node_text(*n).as_str()))
            .map(|_| "int"),
        "invocation_expression" => expr
            .child_by_field_name("function")
            .filter(|f| f.kind() == "identifier" && state.node_text(*f) == "nameof")
            .map(|_| "string"),
        _ => None,
    }
}

/// The node id of the same-type overload `call` binds to, when the call is a
/// bare or `this.` call to an overloaded method of the enclosing type and
/// exactly one overload fits its arguments.
pub(super) fn resolve_call(
    state: &ExtractionState,
    call: TsNode<'_>,
    overloads: &Overloads,
    var_type: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if overloads.is_empty() {
        return None;
    }
    let func = call.child_by_field_name("function")?;
    let name = match func.kind() {
        "identifier" => state.node_text(func),
        "member_access_expression" => {
            let recv = func.child_by_field_name("expression")?;
            if recv.kind() != "this" {
                return None;
            }
            let name = func.child_by_field_name("name")?;
            if name.kind() != "identifier" {
                return None;
            }
            state.node_text(name)
        }
        _ => return None,
    };
    let candidates = overloads.get(&name)?;
    let args = call.child_by_field_name("arguments")?;
    let mut arg_types = Vec::new();
    let mut cursor = args.walk();
    for arg in args.named_children(&mut cursor) {
        if arg.kind() != "argument" {
            continue;
        }
        // Named arguments bind by name, not position: leave the call alone.
        if arg.child_by_field_name("name").is_some() {
            return None;
        }
        let expr = arg.named_children(&mut arg.walk()).last();
        arg_types.push(expr.and_then(|e| argument_type(state, e, var_type)));
    }
    select(candidates, &arg_types).map(|o| o.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn param(builtin: Option<&'static str>) -> Param {
        Param {
            builtin,
            optional: false,
            is_params: false,
        }
    }

    fn overload(id: &str, params: Vec<Param>) -> Overload {
        Overload {
            id: id.to_string(),
            params,
        }
    }

    #[test]
    fn picks_by_argument_type() {
        let candidates = vec![
            overload("int", vec![param(Some("int"))]),
            overload("string", vec![param(Some("string"))]),
        ];
        assert_eq!(
            select(&candidates, &[Some("int")]).map(|o| o.id.as_str()),
            Some("int")
        );
        assert_eq!(
            select(&candidates, &[Some("string")]).map(|o| o.id.as_str()),
            Some("string")
        );
        assert!(select(&candidates, &[None]).is_none());
    }

    #[test]
    fn picks_by_arity_with_optional_and_params() {
        let mut opt = param(None);
        opt.optional = true;
        let mut rest = param(None);
        rest.is_params = true;
        let candidates = vec![
            overload("one", vec![param(None)]),
            overload("two", vec![param(None), param(None), opt]),
        ];
        assert_eq!(
            select(&candidates, &[None]).map(|o| o.id.as_str()),
            Some("one")
        );
        assert_eq!(
            select(&candidates, &[None, None]).map(|o| o.id.as_str()),
            Some("two")
        );
        assert_eq!(
            select(&candidates, &[None, None, None]).map(|o| o.id.as_str()),
            Some("two")
        );
        assert!(select(&candidates, &[None, None, None, None]).is_none());

        let variadic = vec![
            overload("none", vec![]),
            overload("many", vec![param(None), rest]),
        ];
        assert_eq!(
            select(&variadic, &[None, None, None]).map(|o| o.id.as_str()),
            Some("many")
        );
        assert_eq!(select(&variadic, &[]).map(|o| o.id.as_str()), Some("none"));
    }

    #[test]
    fn numeric_widening_keeps_both_candidates() {
        let candidates = vec![
            overload("long", vec![param(Some("long"))]),
            overload("double", vec![param(Some("double"))]),
        ];
        // `int` converts to both: no unique pick, the resolver decides.
        assert!(select(&candidates, &[Some("int")]).is_none());
        // An exact match wins over a widening one.
        let exact = vec![
            overload("int", vec![param(Some("int"))]),
            overload("long", vec![param(Some("long"))]),
        ];
        assert_eq!(
            select(&exact, &[Some("int")]).map(|o| o.id.as_str()),
            Some("int")
        );
        assert_eq!(
            select(&exact, &[Some("long")]).map(|o| o.id.as_str()),
            Some("long")
        );
        assert!(converts("char", "int"));
        assert!(!converts("long", "int"));
    }
}
