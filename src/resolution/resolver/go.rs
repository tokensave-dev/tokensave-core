//! Resolve Go method calls through their receiver's static type (#132).

use std::collections::VecDeque;

use super::go_file_in_package;
use super::lang_from_path;
use super::HashMap;
use super::HashSet;
use super::Node;
use super::NodeKind;
use super::ReferenceResolver;
use super::ResolvedRef;
use super::UnresolvedRef;
use super::GO_MAX_EMBED_DEPTH;
use super::GO_TYPED;
use crate::types::EdgeKind;

/// Maximum depth when following Go type aliases (`type A = B`).
const GO_MAX_ALIAS_DEPTH: usize = 16;

/// Pre-indexed Go member lookups used by [`ReferenceResolver::try_go_typed_match`].
#[derive(Default)]
pub(super) struct GoIndex<'a> {
    /// Concrete methods keyed by `(package_dir, receiver_type_name, method_name)`.
    struct_methods: HashMap<(&'a str, &'a str, &'a str), Vec<&'a Node>>,
    /// Interface methods keyed by `(interface_node_id, method_name)`.
    interface_methods: HashMap<(&'a str, &'a str), Vec<&'a Node>>,
    /// Struct fields keyed by `(struct_node_id, field_name)`.
    struct_fields: HashMap<(&'a str, &'a str), Vec<&'a Node>>,
    /// Embedded interface/type spellings keyed by enclosing type node ID.
    embeds: HashMap<String, Vec<String>>,
}

impl<'a> GoIndex<'a> {
    /// Record one Go node into the typed-receiver lookup tables.
    pub(super) fn insert(&mut self, node: &'a Node) {
        if !is_go(&node.file_path) {
            return;
        }
        match node.kind {
            NodeKind::StructMethod => {
                if let Some(receiver_type) =
                    node.signature.as_deref().and_then(parse_go_receiver_type)
                {
                    let dir = path_dir(&node.file_path);
                    self.struct_methods
                        .entry((dir, receiver_type, node.name.as_str()))
                        .or_default()
                        .push(node);
                }
            }
            NodeKind::AbstractMethod => {
                if let Some(parent_id) = node.parent_id.as_deref() {
                    self.interface_methods
                        .entry((parent_id, node.name.as_str()))
                        .or_default()
                        .push(node);
                }
            }
            NodeKind::Field => {
                if let Some(parent_id) = node.parent_id.as_deref() {
                    self.struct_fields
                        .entry((parent_id, node.name.as_str()))
                        .or_default()
                        .push(node);
                }
            }
            _ => {}
        }
    }

    /// Replace the embedded-interface map loaded from Go `extends` references.
    pub(super) fn set_embeds(&mut self, embeds: HashMap<String, Vec<String>>) {
        self.embeds = embeds;
    }
}

/// True for a Go source path (case-insensitive to match SQL `LIKE '%.go'`).
pub fn is_go(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("go"))
}

/// Build the embedded-type map from in-memory unresolved references.
pub(crate) fn go_embeds_from_refs(refs: &[UnresolvedRef]) -> HashMap<String, Vec<String>> {
    let mut embeds: HashMap<String, Vec<String>> = HashMap::new();
    for uref in refs {
        if uref.reference_kind == EdgeKind::Extends && is_go(&uref.file_path) {
            embeds
                .entry(uref.from_node_id.clone())
                .or_default()
                .push(uref.reference_name.clone());
        }
    }
    embeds
}

/// Build the Go type-surface key for a single `type_alias` or `field` node if
/// it carries a resolvable target type (#132).
pub(crate) fn go_surface_type_key(
    kind: &NodeKind,
    qualified_name: &str,
    signature: Option<&str>,
) -> Option<String> {
    match kind {
        NodeKind::TypeAlias => signature
            .and_then(parse_go_type_alias_target)
            .map(|target| format!("a\0{qualified_name}\0{target}")),
        NodeKind::Field => signature
            .and_then(parse_go_field_type)
            .map(|target| format!("f\0{qualified_name}\0{target}")),
        _ => None,
    }
}

/// Build the sorted Go resolution surface from extracted nodes and refs (#132).
///
/// Tracks embedded-interface `extends` edges, `type_alias` targets, struct
/// `field` types, and (when any of those exist in the file) `use` imports so
/// edits that re-target an alias, field, or embedding through an unchanged
/// intermediate type invalidate downstream Go `::` references on sync.
pub(crate) fn go_surface(nodes: &[Node], unresolved_refs: &[UnresolvedRef]) -> Vec<String> {
    let qn_by_id: HashMap<&str, &str> = nodes
        .iter()
        .map(|node| (node.id.as_str(), node.qualified_name.as_str()))
        .collect();
    let mut out = Vec::new();
    let mut imports = Vec::new();
    for node in nodes {
        if node.kind == NodeKind::Use {
            imports.push(format!("u\0{}", node.name));
        } else if let Some(key) =
            go_surface_type_key(&node.kind, &node.qualified_name, node.signature.as_deref())
        {
            out.push(key);
        }
    }
    for uref in unresolved_refs {
        if uref.reference_kind == EdgeKind::Extends {
            if let Some(owner_qn) = qn_by_id.get(uref.from_node_id.as_str()) {
                out.push(format!("e\0{owner_qn}\0{}", uref.reference_name));
            }
        }
    }
    if !out.is_empty() {
        out.extend(imports);
    }
    out.sort_unstable();
    out
}

impl<'a> ReferenceResolver<'a> {
    /// Resolve a Go typed-receiver call `Type[::field]*::Method` (#132).
    ///
    /// Returns `None` when the receiver type, field chain, or method cannot be
    /// unambiguously resolved within the caller's package or explicit imports.
    pub(super) fn try_go_typed_match(&self, uref: &UnresolvedRef) -> Option<ResolvedRef> {
        let mut segments = uref.reference_name.split("::");
        let root = segments.next()?;
        let mut steps: Vec<&str> = segments.collect();
        let method = steps.pop()?;
        if root.is_empty() || root.starts_with('[') || method.is_empty() {
            return None;
        }

        let mut owners = self.resolve_go_type(root, &uref.file_path, 0, &mut HashSet::new());
        if owners.is_empty() {
            return None;
        }

        for field_name in steps {
            let fields = self.find_go_fields(&owners, field_name);
            if fields.is_empty() {
                return None;
            }
            let mut next_owners: Vec<&'a Node> = Vec::new();
            let mut seen_ids: HashSet<&'a str> = HashSet::new();
            for field in fields {
                let Some(ty) = field.signature.as_deref().and_then(parse_go_field_type) else {
                    continue;
                };
                for owner in self.resolve_go_type(ty, &field.file_path, 0, &mut HashSet::new()) {
                    if seen_ids.insert(owner.id.as_str()) {
                        next_owners.push(owner);
                    }
                }
            }
            if next_owners.is_empty() {
                return None;
            }
            owners = next_owners;
        }

        let targets = self.find_go_methods(&owners, method);
        let [target] = targets.as_slice() else {
            return None;
        };
        Some(ResolvedRef {
            original: uref.clone(),
            target_node_id: target.id.clone(),
            confidence: 0.95,
            resolved_by: GO_TYPED.to_string(),
        })
    }

    fn resolve_go_type(
        &self,
        type_spelling: &str,
        context_file: &str,
        depth: usize,
        visited: &mut HashSet<&'a str>,
    ) -> Vec<&'a Node> {
        if depth >= GO_MAX_ALIAS_DEPTH || type_spelling.is_empty() {
            return Vec::new();
        }
        let raw_matches = if let Some((qualifier, name)) = type_spelling.split_once('.') {
            if name.contains('.') {
                return Vec::new();
            }
            let Some(import_path) = self
                .go_import_qualifiers
                .get(context_file)
                .and_then(|map| map.get(qualifier))
            else {
                return Vec::new();
            };
            let Some(candidates) = self.name_cache.get(name) else {
                return Vec::new();
            };
            candidates
                .iter()
                .copied()
                .filter(|node| is_go_type_node(node))
                .filter(|node| go_file_in_package(&node.file_path, import_path))
                .collect::<Vec<_>>()
        } else {
            let Some(candidates) = self.name_cache.get(type_spelling) else {
                return Vec::new();
            };
            let dir = path_dir(context_file);
            let mut in_dir: Vec<&'a Node> = candidates
                .iter()
                .copied()
                .filter(|node| is_go_type_node(node))
                .filter(|node| path_dir(&node.file_path) == dir)
                .collect();
            // A non-test file cannot reference mock types declared in a
            // `package pkg_test` file sharing the directory.
            if in_dir.len() > 1 && !context_file.ends_with("_test.go") {
                let non_test: Vec<&'a Node> = in_dir
                    .iter()
                    .copied()
                    .filter(|node| !node.file_path.ends_with("_test.go"))
                    .collect();
                if !non_test.is_empty() {
                    in_dir = non_test;
                }
            }
            in_dir
        };

        let mut resolved = Vec::new();
        for node in raw_matches {
            if !visited.insert(node.id.as_str()) {
                continue;
            }
            if node.kind == NodeKind::TypeAlias {
                if let Some(target) = node
                    .signature
                    .as_deref()
                    .and_then(parse_go_type_alias_target)
                {
                    let aliased = self.resolve_go_type(target, &node.file_path, depth + 1, visited);
                    if !aliased.is_empty() {
                        resolved.extend(aliased);
                        continue;
                    }
                }
            }
            resolved.push(node);
        }
        resolved
    }

    fn find_go_fields(&self, owners: &[&'a Node], field_name: &str) -> Vec<&'a Node> {
        self.find_go_member(owners, |owner| {
            self.go
                .struct_fields
                .get(&(owner.id.as_str(), field_name))
                .map_or(&[], Vec::as_slice)
        })
    }

    fn find_go_methods(&self, owners: &[&'a Node], method_name: &str) -> Vec<&'a Node> {
        self.find_go_member(owners, |owner| match owner.kind {
            NodeKind::InterfaceType => self
                .go
                .interface_methods
                .get(&(owner.id.as_str(), method_name))
                .map_or(&[], Vec::as_slice),
            NodeKind::Struct | NodeKind::TypeAlias => {
                let dir = path_dir(&owner.file_path);
                self.go
                    .struct_methods
                    .get(&(dir, owner.name.as_str(), method_name))
                    .map_or(&[], Vec::as_slice)
            }
            _ => &[],
        })
    }

    /// Breadth-first member lookup honoring Go's shallowest-depth rule:
    /// direct declarations shadow embedded ones, and ties at the winning depth
    /// are returned together so the caller rejects ambiguous matches.
    fn find_go_member<'b>(
        &'b self,
        owners: &[&'a Node],
        direct_lookup: impl Fn(&'a Node) -> &'b [&'a Node],
    ) -> Vec<&'a Node> {
        let mut queue: VecDeque<(&'a Node, usize)> =
            owners.iter().copied().map(|o| (o, 0)).collect();
        let mut visited: HashSet<&'a str> = owners.iter().map(|o| o.id.as_str()).collect();
        let mut found: Vec<&'a Node> = Vec::new();
        let mut seen_targets: HashSet<&'a str> = HashSet::new();
        let mut winning_depth: Option<usize> = None;

        while let Some((owner, depth)) = queue.pop_front() {
            if let Some(best) = winning_depth {
                if depth > best {
                    break;
                }
            }
            let direct = direct_lookup(owner);
            if !direct.is_empty() {
                winning_depth = Some(depth);
                for &node in direct {
                    if seen_targets.insert(node.id.as_str()) {
                        found.push(node);
                    }
                }
                continue;
            }
            if winning_depth.is_some() || depth >= GO_MAX_EMBED_DEPTH {
                continue;
            }
            let Some(embeds) = self.go.embeds.get(owner.id.as_str()) else {
                continue;
            };
            for embedded in embeds {
                let next = self.resolve_go_type(embedded, &owner.file_path, 0, &mut HashSet::new());
                for node in next {
                    if visited.insert(node.id.as_str()) {
                        queue.push_back((node, depth + 1));
                    }
                }
            }
        }
        found
    }
}

fn is_go_type_node(node: &Node) -> bool {
    matches!(
        node.kind,
        NodeKind::InterfaceType | NodeKind::Struct | NodeKind::TypeAlias
    ) && lang_from_path(&node.file_path) == "go"
}

fn path_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn is_go_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
}

fn is_go_type_spelling(s: &str) -> bool {
    match s.split_once('.') {
        Some((pkg, name)) => !name.contains('.') && is_go_ident(pkg) && is_go_ident(name),
        None => is_go_ident(s),
    }
}

/// Extract the unwrapped base receiver type name from a Go method signature.
///
/// Handles named and unnamed value/pointer receivers as well as generic types:
/// `func (noopQuerier) Select(...)`, `func (n *noopQuerier) Select(...)`,
/// `func (b *Box[K, V]) Get()`.
pub(super) fn parse_go_receiver_type(signature: &str) -> Option<&str> {
    let after_func = signature.trim_start().strip_prefix("func")?;
    // Ensure a separator or `(` immediately follows `func`.
    if !after_func.starts_with(|c: char| c.is_whitespace() || c == '(') {
        return None;
    }
    let after_lparen = after_func.trim_start().strip_prefix('(')?;
    let close = after_lparen.find(')')?;
    let receiver = after_lparen[..close].trim();
    if receiver.is_empty() {
        return None;
    }
    // Separate optional receiver parameter name from its type. A generic
    // argument list like `Box[K, V]` contains whitespace only after `[`, so
    // check whether whitespace appears before any `*` or `[`.
    let before_bracket = receiver.split('[').next().unwrap_or(receiver);
    let type_part = if let Some((_, rest)) = before_bracket.split_once(char::is_whitespace) {
        // Guard against spaced pointer like `* Foo`.
        let leading = before_bracket[..before_bracket.len() - rest.len()].trim();
        if leading == "*" {
            receiver
        } else {
            let start = before_bracket.len() - rest.len();
            receiver[start..].trim()
        }
    } else {
        receiver
    };
    let unwrapped = type_part
        .strip_prefix('*')
        .map_or(type_part, str::trim_start);
    let base = unwrapped.split('[').next().unwrap_or(unwrapped).trim();
    is_go_ident(base).then_some(base)
}

/// Extract the base type spelling (`Type` or `pkg.Type`) from a Go struct field
/// declaration signature such as ``q *storage.Querier `json:"-"` ``.
///
/// Composite containers (`[]T`, `[N]T`, `map[K]V`, `chan T`, `func(...)`) and
/// inline types (`interface{}`, `struct{...}`) return `None`.
pub(super) fn parse_go_field_type(signature: &str) -> Option<&str> {
    let trimmed = signature.trim();
    // Strip trailing struct tags or inline comments.
    let without_tag = trimmed
        .split(['`', '"'])
        .next()
        .unwrap_or(trimmed)
        .split("//")
        .next()
        .unwrap_or(trimmed)
        .trim();
    // Skip comma-separated field names (`a, b Type`).
    let mut rest = without_tag;
    loop {
        let name_end = rest
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        if name_end == 0 {
            return None;
        }
        let after_name = rest[name_end..].trim_start();
        if let Some(more_names) = after_name.strip_prefix(',') {
            rest = more_names.trim_start();
            continue;
        }
        rest = after_name;
        break;
    }
    unwrap_go_type_ref(rest)
}

/// Extract the target type spelling from a true Go type alias declaration
/// (`type Alias = pkg.Target` or `type Alias[T any] = Target[T]`).
pub(super) fn parse_go_type_alias_target(signature: &str) -> Option<&str> {
    let after_type = signature.trim_start().strip_prefix("type")?;
    if !after_type.starts_with(char::is_whitespace) {
        return None;
    }
    let rhs = find_go_alias_rhs(after_type)?;
    unwrap_go_type_ref(rhs)
}

/// Find the `=` in a Go type declaration outside comments and string literals,
/// returning the right-hand side trimmed of leading and trailing comments.
fn find_go_alias_rhs(after_type: &str) -> Option<&str> {
    let bytes = after_type.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                let end = after_type[i + 2..].find("*/")?;
                i += 2 + end + 2;
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'`' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'`' {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
            }
            b'{' | b';' => return None,
            b'=' => return Some(strip_go_rhs_comments(&after_type[i + 1..])),
            _ => i += 1,
        }
    }
    None
}

/// Skip leading whitespace/comments on a type-alias RHS and slice before any
/// trailing `//` or `/*` comment.
fn strip_go_rhs_comments(mut rhs: &str) -> &str {
    loop {
        rhs = rhs.trim_start();
        if let Some(rest) = rhs.strip_prefix("//") {
            match rest.find('\n') {
                Some(nl) => rhs = &rest[nl + 1..],
                None => return "",
            }
        } else if let Some(rest) = rhs.strip_prefix("/*") {
            match rest.find("*/") {
                Some(end) => rhs = &rest[end + 2..],
                None => return "",
            }
        } else {
            break;
        }
    }
    let end = [rhs.find("//"), rhs.find("/*")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rhs.len());
    rhs[..end].trim()
}

fn unwrap_go_type_ref(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let unwrapped = trimmed.strip_prefix('*').map_or(trimmed, str::trim_start);
    if unwrapped.starts_with(['[', '(', '*']) {
        return None;
    }
    let base = unwrapped.split('[').next().unwrap_or(unwrapped).trim();
    // Reject bare Go type keywords while allowing identifiers such as
    // `structure` or `interfaceAdapter`.
    if matches!(base, "struct" | "interface" | "func" | "map" | "chan") {
        return None;
    }
    is_go_type_spelling(base).then_some(base)
}

#[cfg(test)]
mod tests {
    use super::parse_go_field_type;
    use super::parse_go_receiver_type;
    use super::parse_go_type_alias_target;

    #[test]
    fn parses_go_receiver_types() {
        assert_eq!(
            parse_go_receiver_type("func (noopQuerier) Select(name string) int"),
            Some("noopQuerier")
        );
        assert_eq!(
            parse_go_receiver_type("func (*noopQuerier) Select(name string) int"),
            Some("noopQuerier")
        );
        assert_eq!(
            parse_go_receiver_type("func (n *noopQuerier) Select(name string) int"),
            Some("noopQuerier")
        );
        assert_eq!(
            parse_go_receiver_type("func (b *Box[K, V]) Get() V"),
            Some("Box")
        );
        assert_eq!(parse_go_receiver_type("func (Box[T]) Get() T"), Some("Box"));
        assert_eq!(parse_go_receiver_type("func Run(q Querier) int"), None);
    }

    #[test]
    fn parses_go_field_types() {
        assert_eq!(parse_go_field_type("q Querier"), Some("Querier"));
        assert_eq!(parse_go_field_type("q *Querier"), Some("Querier"));
        assert_eq!(
            parse_go_field_type("q *storage.Querier `json:\"-\"`"),
            Some("storage.Querier")
        );
        assert_eq!(
            parse_go_field_type("a, b pkg.Generic[K, V]"),
            Some("pkg.Generic")
        );
        assert_eq!(parse_go_field_type("qs []Querier"), None);
        assert_eq!(parse_go_field_type("m map[string]Querier"), None);
        assert_eq!(parse_go_field_type("x interface{}"), None);
        assert_eq!(parse_go_field_type("x struct{}"), None);
        assert_eq!(parse_go_field_type("fn func() Querier"), None);
        assert_eq!(parse_go_field_type("s structure"), Some("structure"));
        assert_eq!(
            parse_go_field_type("i *interfaceAdapter"),
            Some("interfaceAdapter")
        );
        assert_eq!(
            parse_go_field_type("s pkg.structure[T]"),
            Some("pkg.structure")
        );
        assert_eq!(parse_go_field_type("m mapHelper"), Some("mapHelper"));
        assert_eq!(parse_go_field_type("c channel"), Some("channel"));
        assert_eq!(parse_go_field_type("f funcRunner"), Some("funcRunner"));
    }

    #[test]
    fn parses_go_type_alias_targets() {
        assert_eq!(
            parse_go_type_alias_target("type Alias = storage.Querier"),
            Some("storage.Querier")
        );
        assert_eq!(
            parse_go_type_alias_target("type Alias[T any] = *Box[T] // note"),
            Some("Box")
        );
        assert_eq!(
            parse_go_type_alias_target("type Alias = /* lead */ *storage.Querier /* tail */"),
            Some("storage.Querier")
        );
        assert_eq!(
            parse_go_type_alias_target("type /* note = Ignored */ Alias = structure"),
            Some("structure")
        );
        assert_eq!(
            parse_go_type_alias_target("type Adapter = interfaceAdapter[string]"),
            Some("interfaceAdapter")
        );
        assert_eq!(
            parse_go_type_alias_target("type Handler func() // default = Querier"),
            None
        );
        assert_eq!(
            parse_go_type_alias_target("type Handler func() /* default = Querier */"),
            None
        );
        assert_eq!(
            parse_go_type_alias_target("type S struct { Tag string `a:\"=Querier\"` }"),
            None
        );
        assert_eq!(parse_go_type_alias_target("type Bad = struct{}"), None);
        assert_eq!(parse_go_type_alias_target("type Bad = interface{}"), None);
        assert_eq!(parse_go_type_alias_target("type Bad = struct"), None);
        assert_eq!(parse_go_type_alias_target("type Bad = interface"), None);
        assert_eq!(parse_go_type_alias_target("type Defined int"), None);
        assert_eq!(parse_go_type_alias_target("type Slice = []Querier"), None);
        assert_eq!(parse_go_type_alias_target("type Alias = /* unclosed"), None);
    }
}
