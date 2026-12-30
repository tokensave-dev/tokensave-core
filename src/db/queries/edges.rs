//! Edge queries and graph-edge lookups.
use super::*;
use crate::db::migrations::{DROP_TRAIT_DISPATCH_TRIGGERS_SQL, TRAIT_DISPATCH_TRIGGERS_SQL};
use crate::extraction::python_imports::ImportEvidence;
use crate::profile::{DbOp, ResolvePhase};
use crate::resolution::js_specifier::ModuleClass;

// A sync writes the rows of a changed file after all the others, so rows left
// in storage order come back differently than from a fresh index. These orders
// are the ones a full index writes, which sorts edges by source, target, kind
// and line. Context and graph traversals cut long edge lists short, so
// the order decides which symbols they return.
const OUTGOING_ORDER: &str = "ORDER BY kind, line, target";
const INCOMING_ORDER: &str = "ORDER BY kind, source, line";
const BULK_INCOMING_ORDER: &str = "ORDER BY target, kind, source, line";

/// Deletes resolver-written edges for the JSON array of
/// [source, line, kind, simple target name] keys, where a null name stands for
/// every target. Probe
/// idx_edges_source_kind_line first, then check each candidate's target name
/// through the node primary key. This bounds the lookup to the call site
/// even for popular names and high fan-out callers. Unary + keeps the
/// name predicate out of index selection. JSON supplies the name as text.
const RESOLVED_EDGES_FOR_KEYS: &str = "id IN (
    SELECT e.id
    FROM json_each(?1) AS k
    CROSS JOIN edges AS e
      ON e.source = json_extract(k.value, '$[0]')
     AND e.kind = json_extract(k.value, '$[2]')
     AND e.line = json_extract(k.value, '$[1]')
    CROSS JOIN nodes AS n
      ON n.id = e.target
     AND (json_extract(k.value, '$[3]') IS NULL OR +n.name = json_extract(k.value, '$[3]'))
    WHERE e.resolved_by IS NOT NULL
)";

fn delete_resolved_edges_for_keys_sql() -> String {
    format!("DELETE FROM edges WHERE also_direct = 0 AND {RESOLVED_EDGES_FOR_KEYS}")
}

/// `SQLite`'s default limit for one bound value.
const SQLITE_MAX_VALUE_BYTES: usize = 1_000_000_000;

/// Key text bound in one statement. `SQLite` refuses values over 1 GB, and JSON
/// escaping can make a string six times longer.
const SITE_KEY_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// A call site as an invalidation key: (caller id, line, edge kind, callee).
type SiteKey<'a> = (&'a str, u32, &'a str, &'a str);

/// Splits `keys` into runs of at most `max_bytes` of text, or of one key when
/// that key alone is longer.
fn site_key_batches<'k, 's>(
    mut keys: &'k [SiteKey<'s>],
    max_bytes: usize,
) -> impl Iterator<Item = &'k [SiteKey<'s>]> {
    std::iter::from_fn(move || {
        let mut bytes = 0usize;
        let fitting = keys
            .iter()
            .take_while(|(source, _, kind, name)| {
                // The rest covers the line number and the JSON punctuation.
                bytes = bytes.saturating_add(source.len() + kind.len() + name.len() + 24);
                bytes <= max_bytes
            })
            .count();
        let (batch, rest) = keys.split_at(fitting.max(1).min(keys.len()));
        keys = rest;
        (!batch.is_empty()).then_some(batch)
    })
}

/// Remove the resolver's provenance while keeping the direct edge in place.
async fn clear_overlapping_resolution(
    conn: &libsql::Connection,
    scope: &str,
    params: impl libsql::params::IntoParams,
) -> Result<()> {
    // Visit the sparse index first. For site invalidation this avoids building
    // the list of matching IDs when there are no overlapping edges.
    conn.execute(
        &format!(
            "UPDATE edges SET resolved_by = NULL, also_direct = 0
             WHERE also_direct = 1 AND CASE WHEN {scope} THEN 1 ELSE 0 END"
        ),
        params,
    )
    .await?;
    Ok(())
}

/// The distinct invalidation keys of `refs`, sorted: (caller, line, edge
/// kind, simple target name). References that differ only in column or in
/// the qualifier of their name share a key, as their edges are matched by
/// the same DELETE. An `extends` reference has a second key, because its edge
/// is stored as `implements` when the target is a C# or Swift interface. A
/// Python reference through an import and a JavaScript base class from another
/// module have no target name, because a module can export a declaration under
/// another one. This clears the whole site, whose other references an
/// incremental pass resolves again as well.
fn invalidation_keys(refs: &[UnresolvedRef]) -> Vec<(&str, u32, &'static str, Option<&str>)> {
    let mut keys: Vec<_> = refs
        .iter()
        .flat_map(|r| {
            let is_imported = ImportEvidence::decode(&r.reference_name).is_some()
                || ModuleClass::from_reference(&r.reference_name).is_some();
            let target =
                (!is_imported).then(|| crate::resolution::target_ref_name(&r.reference_name));
            let stored_as =
                (r.reference_kind == EdgeKind::Extends).then_some(EdgeKind::Implements.as_str());
            std::iter::once(r.reference_kind.as_str())
                .chain(stored_as)
                .map(move |kind| (r.from_node_id.as_str(), r.line, kind, target))
        })
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Allowed container node kinds for `get_god_classes` and `tokensave_god_class` filtering.
const DEFAULT_GOD_CLASS_KINDS: &[&str] = &["class", "struct", "inner_class", "object", "record"];

/// Member kinds counted as methods by `get_god_classes`, Go receiver
/// methods and Pascal procedures included.
const GOD_METHOD_KINDS: &str = "'method', 'singleton_method', 'abstract_method', 'constructor', \
     'struct_method', 'procedure'";

/// Whether a gathered member `m` counts as a method: a method kind, or a
/// free-standing function that extends the type from outside its body
/// (Kotlin `fun T.x()`, a C++ out-of-line definition, a Fortran type-bound
/// procedure, a Lean `def T.x`). A `function` among a type's own children
/// keeps its previous classification.
const GOD_IS_METHOD: &str = "(m.kind IN ('method', 'singleton_method', 'abstract_method', \
     'constructor', 'struct_method', 'procedure') \
     OR (m.lvl > 0 AND m.kind IN ('function', 'arrow_function')))";

/// Member kinds counted as fields by `get_god_classes`, properties included.
const GOD_FIELD_KINDS: &str = "'field', 'val', 'var', 'property', 'csharp_property'";

/// Kinds of a `reopens` source that is itself a member (an extension method
/// or property, an out-of-line definition) rather than a container whose
/// children are members.
const GOD_MEMBER_KINDS: &str = "'method', 'singleton_method', 'abstract_method', 'constructor', \
     'struct_method', 'procedure', 'function', 'arrow_function', \
     'field', 'val', 'var', 'property', 'csharp_property', 'const'";

/// Case-insensitive non-code file extensions excluded from `doc_coverage`
/// public-symbol audits while leaving Markdown/doc nodes indexed in the graph.
const DOC_COVERAGE_EXCLUDED_EXTENSIONS: &[&str] = &[
    ".md",
    ".markdown",
    ".mdx",
    ".rst",
    ".txt",
    ".json",
    ".yaml",
    ".yml",
    ".toml",
    ".canvas",
];

fn non_code_extension_exclusion_sql() -> String {
    DOC_COVERAGE_EXCLUDED_EXTENSIONS
        .iter()
        .map(|ext| format!("AND LOWER(file_path) NOT LIKE '%{ext}'"))
        .collect::<Vec<_>>()
        .join("\n                       ")
}

// ---------------------------------------------------------------------------
// Edge operations
// ---------------------------------------------------------------------------

/// Fills the reverse-dispatch caller map from the edges.
const REBUILD_TRAIT_DISPATCH_CALLERS: &str = "DELETE FROM trait_dispatch_callers;
    INSERT OR IGNORE INTO trait_dispatch_callers
        (concrete_method_id, trait_method_id, caller_id, line)
    SELECT concrete.id, trait_method.id, call.source, COALESCE(call.line, -1)
      FROM edges dispatch
      JOIN nodes trait_method
        ON trait_method.parent_id = dispatch.target
       AND trait_method.kind IN ('method', 'function')
      JOIN nodes concrete
        ON concrete.parent_id = dispatch.source
       AND concrete.name = trait_method.name
       AND concrete.kind IN ('method', 'function')
      JOIN edges call
        ON call.target = trait_method.id
       AND call.kind = 'calls'
     WHERE dispatch.kind = 'implements';";

impl Database {
    /// Rebuilds every `reopens` edge: Ruby reopenings and C# `partial`
    /// types. Kept under its old name for existing callers.
    pub async fn rebuild_ruby_reopenings(&self) -> Result<()> {
        self.rebuild_reopenings().await
    }

    /// Link later declarations of one type to a stable representative: Ruby
    /// classes and modules reopened anywhere, the parts of a C# `partial`
    /// class, struct, interface or record (#1310) and of a VB.NET `Partial`
    /// type, Objective-C categories and `@implementation`s, and Perl packages
    /// declared in more than one place.
    /// Keep declaration nodes separate so their source locations and members survive.
    /// Recomputing the full relation after each change to one of those
    /// languages also repairs links after deletions and moves; only the edges
    /// this rebuild owns are deleted first.
    /// Rust `impl` blocks, Swift / Dart extensions, extension methods and the
    /// other out-of-body members also link to their type with `reopens`
    /// edges, but the extractors record those as references, so they are kept.
    pub async fn rebuild_reopenings(&self) -> Result<()> {
        let _write_guard = self.lock_writes().await;
        let tx_span = super::super::profiled::transaction_span();
        let tx = self
            .begin_write()
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to begin Ruby reopening rebuild: {e}"),
                operation: "rebuild_ruby_reopenings".to_string(),
            })?;

        // Ruby extraction currently writes file::file::name; the single-prefix branch accepts older or alternate rows, and ltrim removes the absolute :: marker from names such as class ::Entry.
        let result = async {
            self.conn()
                .execute(
                    "DELETE FROM edges WHERE kind = 'reopens' AND source IN (
                         SELECT id FROM nodes WHERE
                             (kind IN ('class', 'module')
                              AND (file_path LIKE '%.rb' OR file_path LIKE '%.rake' OR file_path LIKE '%.erb' OR file_path LIKE '%.slim'))
                          OR (kind IN ('class', 'struct', 'interface', 'record')
                              AND (LOWER(file_path) LIKE '%.cs' OR LOWER(file_path) LIKE '%.vb'))
                          OR (kind IN ('class', 'impl')
                              AND (signature LIKE '@interface%' OR signature LIKE '@implementation%'))
                          OR (kind = 'module' AND (file_path LIKE '%.pm' OR file_path LIKE '%.pl')))",
                    (),
                )
                .await?;
            self.conn()
                .execute(
                    "INSERT INTO edges (source, target, kind, line)
                     SELECT id, canonical_id, 'reopens', start_line
                     FROM (
                         SELECT id, start_line,
                                FIRST_VALUE(id) OVER declaration AS canonical_id,
                                ROW_NUMBER() OVER declaration AS declaration_number
                         FROM (
                             SELECT id, kind, file_path, start_line, start_column,
                                    ltrim(CASE
                                        WHEN substr(qualified_name, 1, length(file_path) * 2 + 4) = file_path || '::' || file_path || '::'
                                        THEN substr(qualified_name, length(file_path) * 2 + 5)
                                        ELSE substr(qualified_name, length(file_path) + 3)
                                    END, ':') AS constant_name
                             FROM nodes
                             WHERE kind IN ('class', 'module')
                               AND (file_path LIKE '%.rb' OR file_path LIKE '%.rake' OR file_path LIKE '%.erb' OR file_path LIKE '%.slim')
                               AND qualified_name NOT LIKE '%<anonymous>%'
                               AND substr(qualified_name, 1, length(file_path) + 2) = file_path || '::'
                         )
                         WINDOW declaration AS (
                             PARTITION BY kind, constant_name
                             ORDER BY file_path, start_line, start_column, id
                         )
                     )
                     WHERE declaration_number > 1",
                    (),
                )
                .await?;
            // C# `partial` types (#1310). Every part carries the `partial`
            // modifier in its declaration header (the stored signature), and
            // the parts share a namespace-qualified name; the file prefix of
            // `qualified_name` differs per part and is stripped. Parts of a
            // generic type match by name only, as C# requires the same
            // type-parameter names on every part.
            self.conn()
                .execute(
                    "INSERT INTO edges (source, target, kind, line)
                     SELECT id, canonical_id, 'reopens', start_line
                     FROM (
                         SELECT id, start_line,
                                FIRST_VALUE(id) OVER declaration AS canonical_id,
                                ROW_NUMBER() OVER declaration AS declaration_number
                         FROM (
                             SELECT id, kind, file_path, start_line, start_column,
                                    substr(qualified_name, length(file_path) + 3) AS type_name
                             FROM nodes
                             WHERE kind IN ('class', 'struct', 'interface', 'record')
                               AND LOWER(file_path) LIKE '%.cs'
                               AND substr(qualified_name, 1, length(file_path) + 2) = file_path || '::'
                               AND (' ' || replace(replace(replace(signature, char(10), ' '), char(13), ' '), char(9), ' ') || ' ')
                                   LIKE '% partial %'
                         )
                         WINDOW declaration AS (
                             PARTITION BY kind, type_name
                             ORDER BY file_path, start_line, start_column, id
                         )
                     )
                     WHERE declaration_number > 1",
                    (),
                )
                .await?;
            // VB.NET `Partial` types: unlike C#, only one part has to carry
            // the modifier, so every same-named type of a group that has a
            // partial part is linked, to its non-partial part when there is one.
            self.conn()
                .execute(
                    "INSERT INTO edges (source, target, kind, line)
                     SELECT id, canonical_id, 'reopens', start_line
                     FROM (
                         SELECT id, start_line, has_partial,
                                FIRST_VALUE(id) OVER declaration AS canonical_id,
                                ROW_NUMBER() OVER declaration AS declaration_number
                         FROM (
                             SELECT id, kind, file_path, start_line, start_column, is_partial, type_name,
                                    MAX(is_partial) OVER (PARTITION BY kind, type_name) AS has_partial
                             FROM (
                                 SELECT id, kind, file_path, start_line, start_column,
                                        LOWER(substr(qualified_name, length(file_path) + 3)) AS type_name,
                                        CASE WHEN (' ' || LOWER(replace(replace(replace(signature, char(10), ' '), char(13), ' '), char(9), ' ')) || ' ')
                                                  LIKE '% partial %' THEN 1 ELSE 0 END AS is_partial
                                 FROM nodes
                                 WHERE kind IN ('class', 'struct', 'interface')
                                   AND LOWER(file_path) LIKE '%.vb'
                                   AND substr(qualified_name, 1, length(file_path) + 2) = file_path || '::'
                             )
                         )
                         WINDOW declaration AS (
                             PARTITION BY kind, type_name
                             ORDER BY is_partial, file_path, start_line, start_column, id
                         )
                     )
                     WHERE declaration_number > 1 AND has_partial = 1",
                    (),
                )
                .await?;
            // Objective-C: every `@interface` category or class extension and
            // every `@implementation` of a class links to the class's main
            // `@interface` (no category), or to its first part.
            self.conn()
                .execute(
                    "INSERT INTO edges (source, target, kind, line)
                     SELECT id, canonical_id, 'reopens', start_line
                     FROM (
                         SELECT id, start_line,
                                FIRST_VALUE(id) OVER declaration AS canonical_id,
                                ROW_NUMBER() OVER declaration AS declaration_number
                         FROM (
                             SELECT id, kind, name, file_path, start_line, start_column,
                                    CASE WHEN kind = 'class' AND signature NOT LIKE '@interface%(%' THEN 0
                                         WHEN kind = 'class' THEN 1 ELSE 2 END AS part_rank
                             FROM nodes
                             WHERE (kind = 'class' AND signature LIKE '@interface%')
                                OR (kind = 'impl' AND signature LIKE '@implementation%')
                         )
                         WINDOW declaration AS (
                             PARTITION BY name
                             ORDER BY part_rank, file_path, start_line, start_column, id
                         )
                     )
                     WHERE declaration_number > 1",
                    (),
                )
                .await?;
            // Perl packages declared again in another file (or later in the
            // same one) link to the declaration in the file named after the
            // package (`Foo::Bar` in `.../Foo/Bar.pm`), or to the first one.
            self.conn()
                .execute(
                    "INSERT INTO edges (source, target, kind, line)
                     SELECT id, canonical_id, 'reopens', start_line
                     FROM (
                         SELECT id, start_line,
                                FIRST_VALUE(id) OVER declaration AS canonical_id,
                                ROW_NUMBER() OVER declaration AS declaration_number
                         FROM (
                             SELECT id, name, file_path, start_line, start_column,
                                    CASE WHEN file_path LIKE '%' || replace(name, '::', '/') || '.pm' THEN 0 ELSE 1 END AS home_rank
                             FROM nodes
                             WHERE kind = 'module'
                               AND (file_path LIKE '%.pm' OR file_path LIKE '%.pl')
                               AND name <> 'main'
                         )
                         WINDOW declaration AS (
                             PARTITION BY name
                             ORDER BY home_rank, file_path, start_line, start_column, id
                         )
                     )
                     WHERE declaration_number > 1",
                    (),
                )
                .await?;
            Ok::<(), libsql::Error>(())
        }
        .await;

        match result {
            Ok(()) => {
                tx.commit()
                    .await
                    .map(|()| tx_span.finish())
                    .map_err(|e| TokenSaveError::Database {
                        message: format!("failed to commit Ruby reopening rebuild: {e}"),
                        operation: "rebuild_ruby_reopenings".to_string(),
                    })
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(TokenSaveError::Database {
                    message: format!("failed to rebuild Ruby reopenings: {e}"),
                    operation: "rebuild_ruby_reopenings".to_string(),
                })
            }
        }
    }

    /// Inserts a single edge, skipping silently if either endpoint is missing.
    pub async fn insert_edge(&self, edge: &Edge) -> Result<()> {
        // Contains is denormalized to nodes.parent_id since v9. Fold the
        // edge into an UPDATE rather than writing a row to the edges table.
        if edge.kind == EdgeKind::Contains {
            self.conn()
                .execute(
                    "UPDATE nodes SET parent_id = ?1 WHERE id = ?2",
                    params![edge.source.as_str(), edge.target.as_str()],
                )
                .await
                .map_err(|e| TokenSaveError::Database {
                    message: format!("failed to set parent_id: {e}"),
                    operation: "insert_edge".to_string(),
                })?;
            return Ok(());
        }
        self.conn()
            .execute(
                &format!(
                    "INSERT INTO edges (source, target, kind, line, resolved_by) \
                     SELECT ?1, ?2, ?3, ?4, ?5 \
                     WHERE EXISTS (SELECT 1 FROM nodes WHERE id = ?1) \
                       AND EXISTS (SELECT 1 FROM nodes WHERE id = ?2){EDGE_UPSERT_CLAUSE}"
                ),
                params![
                    edge.source.as_str(),
                    edge.target.as_str(),
                    edge.kind.as_str(),
                    edge.line.map(i64::from),
                    edge.resolved_by.map(ResolvedBy::code)
                ],
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to insert edge: {e}"),
                operation: "insert_edge".to_string(),
            })?;
        self.refresh_trait_dispatch_callers().await?;
        Ok(())
    }

    /// Inserts a batch of edges inside a single transaction.
    ///
    /// Edges whose source or target node does not yet exist are silently
    /// skipped (#58). They will be picked up on a future sync once the
    /// referenced file is indexed. `Contains` edges are denormalized into
    /// `nodes.parent_id` via UPDATE; they do not produce edge rows.
    pub async fn insert_edges(&self, edges: &[Edge]) -> Result<()> {
        crate::profile::measure_write(
            DbOp::InsertEdges,
            edges.len(),
            self.insert_edges_unprofiled(edges),
        )
        .await
    }

    /// Unprofiled body of [`Self::insert_edges`].
    async fn insert_edges_unprofiled(&self, edges: &[Edge]) -> Result<()> {
        if edges.is_empty() {
            return Ok(());
        }

        let tx = self
            .begin_write()
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to begin: {e}"),
                operation: "insert_edges".to_string(),
            })?;

        // Conditional INSERT: only insert when both endpoints exist in
        // `nodes`. This avoids FK violations during incremental sync
        // when an edge references a node from a not-yet-indexed file.
        let stmt = self
            .conn()
            .prepare(&format!(
                "INSERT INTO edges (source, target, kind, line, resolved_by) \
                     SELECT ?1, ?2, ?3, ?4, ?5 \
                     WHERE EXISTS (SELECT 1 FROM nodes WHERE id = ?1) \
                       AND EXISTS (SELECT 1 FROM nodes WHERE id = ?2){EDGE_UPSERT_CLAUSE}"
            ))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to prepare: {e}"),
                operation: "insert_edges".to_string(),
            })?;

        let parent_stmt = self
            .conn()
            .prepare("UPDATE nodes SET parent_id = ?1 WHERE id = ?2")
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to prepare parent update: {e}"),
                operation: "insert_edges".to_string(),
            })?;

        for edge in edges {
            if edge.kind == EdgeKind::Contains {
                parent_stmt
                    .execute(params![edge.source.as_str(), edge.target.as_str()])
                    .await
                    .map_err(|e| TokenSaveError::Database {
                        message: format!("failed to set parent_id: {e}"),
                        operation: "insert_edges".to_string(),
                    })?;
                parent_stmt.reset();
                continue;
            }
            stmt.execute(params![
                edge.source.as_str(),
                edge.target.as_str(),
                edge.kind.as_str(),
                edge.line.map(i64::from),
                edge.resolved_by.map(ResolvedBy::code),
            ])
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to insert edge: {e}"),
                operation: "insert_edges".to_string(),
            })?;
            stmt.reset();
        }

        tx.commit().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to commit: {e}"),
            operation: "insert_edges".to_string(),
        })?;
        self.refresh_trait_dispatch_callers().await?;
        Ok(())
    }

    /// Returns outgoing edges from a source node, optionally filtered by edge kinds.
    ///
    /// If `kinds` is empty, all outgoing edges are returned.
    pub async fn get_outgoing_edges(
        &self,
        source_id: &str,
        kinds: &[EdgeKind],
    ) -> Result<Vec<Edge>> {
        if kinds.is_empty() {
            let mut rows = self
                .profiled_query(
                    DbOp::GetOutgoingEdges,
                    &format!(
                        "SELECT source, target, kind, line, resolved_by FROM edges \
                         WHERE source = ?1 {OUTGOING_ORDER}"
                    ),
                    params![source_id],
                )
                .await
                .map_err(|e| TokenSaveError::Database {
                    message: format!("failed to query outgoing edges: {e}"),
                    operation: "get_outgoing_edges".to_string(),
                })?;

            collect_rows(&mut rows, row_to_edge, "get_outgoing_edges").await
        } else {
            let placeholders: Vec<String> = kinds
                .iter()
                .enumerate()
                .map(|(i, _)| format!("?{}", i + 2))
                .collect();
            let sql = format!(
                "SELECT source, target, kind, line, resolved_by FROM edges \
                 WHERE source = ?1 AND kind IN ({}) {OUTGOING_ORDER}",
                placeholders.join(", ")
            );

            let mut param_values: Vec<libsql::Value> = Vec::new();
            param_values.push(libsql::Value::Text(source_id.to_string()));
            for k in kinds {
                param_values.push(libsql::Value::Text(k.as_str().to_string()));
            }

            let mut rows = self
                .profiled_query(
                    DbOp::GetOutgoingEdges,
                    &sql,
                    libsql::params_from_iter(param_values),
                )
                .await
                .map_err(|e| TokenSaveError::Database {
                    message: format!("failed to query outgoing edges: {e}"),
                    operation: "get_outgoing_edges".to_string(),
                })?;

            collect_rows(&mut rows, row_to_edge, "get_outgoing_edges").await
        }
    }

    /// Returns incoming edges to a target node, optionally filtered by edge kinds.
    ///
    /// If `kinds` is empty, all incoming edges are returned.
    pub async fn get_incoming_edges(
        &self,
        target_id: &str,
        kinds: &[EdgeKind],
    ) -> Result<Vec<Edge>> {
        if kinds.is_empty() {
            let mut rows = self
                .profiled_query(
                    DbOp::GetIncomingEdges,
                    &format!(
                        "SELECT source, target, kind, line, resolved_by FROM edges \
                         WHERE target = ?1 {INCOMING_ORDER}"
                    ),
                    params![target_id],
                )
                .await
                .map_err(|e| TokenSaveError::Database {
                    message: format!("failed to query incoming edges: {e}"),
                    operation: "get_incoming_edges".to_string(),
                })?;

            collect_rows(&mut rows, row_to_edge, "get_incoming_edges").await
        } else {
            let placeholders: Vec<String> = kinds
                .iter()
                .enumerate()
                .map(|(i, _)| format!("?{}", i + 2))
                .collect();
            let sql = format!(
                "SELECT source, target, kind, line, resolved_by FROM edges \
                 WHERE target = ?1 AND kind IN ({}) {INCOMING_ORDER}",
                placeholders.join(", ")
            );

            let mut param_values: Vec<libsql::Value> = Vec::new();
            param_values.push(libsql::Value::Text(target_id.to_string()));
            for k in kinds {
                param_values.push(libsql::Value::Text(k.as_str().to_string()));
            }

            let mut rows = self
                .profiled_query(
                    DbOp::GetIncomingEdges,
                    &sql,
                    libsql::params_from_iter(param_values),
                )
                .await
                .map_err(|e| TokenSaveError::Database {
                    message: format!("failed to query incoming edges: {e}"),
                    operation: "get_incoming_edges".to_string(),
                })?;

            collect_rows(&mut rows, row_to_edge, "get_incoming_edges").await
        }
    }

    /// Rebuilds the materialized reverse-dispatch caller map after graph edges
    /// change. This shifts trait joins to indexing so hot caller queries need
    /// only two indexed probes.
    pub async fn rebuild_trait_dispatch_callers(&self) -> Result<()> {
        self.conn()
            .execute_batch(REBUILD_TRAIT_DISPATCH_CALLERS)
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to rebuild reverse trait dispatch callers: {e}"),
                operation: "rebuild_trait_dispatch_callers".to_string(),
            })?;
        self.refresh_trait_dispatch_callers().await?;
        Ok(())
    }

    /// Empties the reverse-dispatch caller map before many edges are deleted: a
    /// trigger reads the whole table for every deleted call.
    ///
    /// The caller has to finish with [`Self::rebuild_trait_dispatch_callers`]. A
    /// sync that is interrupted before leaves the resolution pending, and the
    /// next one rebuilds the map.
    pub(crate) async fn clear_trait_dispatch_callers(&self) -> Result<()> {
        let _write_guard = self.lock_writes().await;
        self.conn()
            .execute("DELETE FROM trait_dispatch_callers", ())
            .await?;
        Ok(())
    }

    pub async fn refresh_trait_dispatch_callers(&self) -> Result<()> {
        let mut rows = self
            .conn()
            .query(
                "SELECT caller.id, caller.kind, caller.name, caller.qualified_name, caller.file_path,
                        caller.start_line, caller.end_line, caller.start_column, caller.end_column,
                        caller.docstring, caller.signature, caller.visibility, caller.is_async,
                        caller.branches, caller.loops, caller.returns, caller.max_nesting,
                        caller.unsafe_blocks, caller.unchecked_calls, caller.assertions,
                        caller.updated_at, caller.attrs_start_line, caller.parent_id,
                        caller.cognitive_complexity, caller.distinct_operators,
                        caller.distinct_operands, caller.total_operators, caller.total_operands,
                        dispatch.concrete_method_id, dispatch.trait_method_id, dispatch.line,
                        EXISTS(
                            SELECT 1 FROM edges upstream
                             WHERE upstream.target = caller.id
                               AND upstream.kind = 'calls'
                        )
                   FROM trait_dispatch_callers dispatch
                   JOIN nodes caller ON caller.id = dispatch.caller_id
                  ORDER BY dispatch.concrete_method_id, caller.file_path, caller.start_line",
                (),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to refresh trait dispatch method cache: {e}"),
                operation: "refresh_trait_dispatch_callers".to_string(),
            })?;
        let mut callers: std::collections::HashMap<String, Vec<CachedTraitDispatchCaller>> =
            std::collections::HashMap::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read trait dispatch method cache: {e}"),
            operation: "refresh_trait_dispatch_callers".to_string(),
        })? {
            let caller = row_to_node(&row).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map cached trait dispatch caller: {e}"),
                operation: "refresh_trait_dispatch_callers".to_string(),
            })?;
            let concrete_method_id: String = row.get(28).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map cached concrete method: {e}"),
                operation: "refresh_trait_dispatch_callers".to_string(),
            })?;
            let trait_method_id: String = row.get(29).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map cached trait method: {e}"),
                operation: "refresh_trait_dispatch_callers".to_string(),
            })?;
            let stored_line: i64 = row.get(30).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map cached trait dispatch line: {e}"),
                operation: "refresh_trait_dispatch_callers".to_string(),
            })?;
            let has_upstream: i64 = row.get(31).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map cached caller fan-in: {e}"),
                operation: "refresh_trait_dispatch_callers".to_string(),
            })?;
            let edge = Edge {
                source: caller.id.clone(),
                target: trait_method_id.clone(),
                kind: EdgeKind::Calls,
                line: (stored_line >= 0).then_some(stored_line as u32),
                resolved_by: None,
            };
            callers.entry(concrete_method_id).or_default().push((
                caller,
                edge,
                trait_method_id,
                has_upstream != 0,
            ));
        }
        *self
            .trait_dispatch_callers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = callers;
        Ok(())
    }

    #[must_use]
    pub fn has_trait_dispatch_callers(&self, node_id: &str) -> bool {
        self.trait_dispatch_callers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(node_id)
    }

    #[must_use]
    pub fn cached_trait_dispatch_callers(&self, node_id: &str) -> Vec<CachedTraitDispatchCaller> {
        self.trait_dispatch_callers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(node_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Returns all incoming edges for many target nodes in a single query.
    ///
    /// Used by the bulk `callers_for` MCP tool: clients pass a list of item
    /// IDs and get back, for each id, the set of nodes pointing at it via
    /// the requested edge kinds. One round-trip replaces N round-trips
    /// through `get_incoming_edges`.
    ///
    /// When `kinds` is empty, all edge kinds are returned.
    pub async fn get_incoming_edges_bulk(
        &self,
        target_ids: &[String],
        kinds: &[EdgeKind],
    ) -> Result<Vec<Edge>> {
        if target_ids.is_empty() {
            return Ok(Vec::new());
        }

        let target_placeholders: Vec<String> =
            (1..=target_ids.len()).map(|i| format!("?{i}")).collect();
        let mut param_values: Vec<libsql::Value> = target_ids
            .iter()
            .map(|id| libsql::Value::Text(id.clone()))
            .collect();

        let sql = if kinds.is_empty() {
            format!(
                "SELECT source, target, kind, line, resolved_by FROM edges WHERE target IN ({}) \
                 {BULK_INCOMING_ORDER}",
                target_placeholders.join(", ")
            )
        } else {
            let kind_placeholders: Vec<String> = (1..=kinds.len())
                .map(|i| format!("?{}", target_ids.len() + i))
                .collect();
            for k in kinds {
                param_values.push(libsql::Value::Text(k.as_str().to_string()));
            }
            format!(
                "SELECT source, target, kind, line, resolved_by FROM edges \
                 WHERE target IN ({}) AND kind IN ({}) {BULK_INCOMING_ORDER}",
                target_placeholders.join(", "),
                kind_placeholders.join(", ")
            )
        };

        let mut rows = self
            .profiled_query(
                DbOp::GetIncomingEdgesBulk,
                &sql,
                libsql::params_from_iter(param_values),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query bulk incoming edges: {e}"),
                operation: "get_incoming_edges_bulk".to_string(),
            })?;

        collect_rows(&mut rows, row_to_edge, "get_incoming_edges_bulk").await
    }

    /// Returns the subset of `candidate_ids` that are annotated with `#[test]`
    /// (i.e. targeted by an `Annotates` edge from an `annotation_usage` node
    /// named `"test"`).
    pub async fn get_test_annotated_node_ids(
        &self,
        candidate_ids: &[String],
    ) -> Result<HashSet<String>> {
        if candidate_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let placeholders: Vec<String> =
            (1..=candidate_ids.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "SELECT DISTINCT e.target \
             FROM edges e \
             JOIN nodes n ON e.source = n.id \
             WHERE n.kind = 'annotation_usage' \
               AND n.name = 'test' \
               AND e.kind = 'annotates' \
               AND e.target IN ({})",
            placeholders.join(", ")
        );
        let param_values: Vec<libsql::Value> = candidate_ids
            .iter()
            .map(|id| libsql::Value::Text(id.clone()))
            .collect();
        let mut rows = self
            .conn()
            .query(&sql, libsql::params_from_iter(param_values))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query test-annotated nodes: {e}"),
                operation: "get_test_annotated_node_ids".to_string(),
            })?;
        let mut result = HashSet::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read test-annotated row: {e}"),
            operation: "get_test_annotated_node_ids".to_string(),
        })? {
            if let Ok(id) = row.get::<String>(0) {
                result.insert(id);
            }
        }
        Ok(result)
    }

    /// Histogram of annotation / attribute / decorator usages across the
    /// project. Each row is `(annotation_name, count)` sorted descending by
    /// count. Optional `path_prefix` restricts to nodes in that file or under
    /// that directory.
    ///
    /// "Annotation" here is the language-neutral term for Rust attributes
    /// (`#[derive(...)]`, `#[cfg(test)]`), Python decorators (`@pytest.fixture`),
    /// Java annotations (`@Override`), TS decorators, etc. — anything the
    /// extractors store as a `NodeKind::AnnotationUsage` node.
    pub async fn get_annotation_histogram(
        &self,
        path_prefix: Option<&str>,
    ) -> Result<Vec<(String, u64)>> {
        let (sql, args) = if let Some(prefix) = path_prefix {
            let mut sql = String::from(
                "SELECT name, COUNT(*) AS n \
                 FROM nodes \
                 WHERE kind = 'annotation_usage' AND ",
            );
            push_path_prefix_filter(&mut sql, "", prefix);
            sql.push_str(" GROUP BY name ORDER BY n DESC, name ASC");
            (sql, libsql::params_from_iter(Vec::<libsql::Value>::new()))
        } else {
            (
                "SELECT name, COUNT(*) AS n \
                 FROM nodes \
                 WHERE kind = 'annotation_usage' \
                 GROUP BY name ORDER BY n DESC, name ASC"
                    .to_string(),
                libsql::params_from_iter(Vec::<libsql::Value>::new()),
            )
        };
        let mut rows =
            self.conn()
                .query(&sql, args)
                .await
                .map_err(|e| TokenSaveError::Database {
                    message: format!("failed to query annotation histogram: {e}"),
                    operation: "get_annotation_histogram".to_string(),
                })?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read annotation row: {e}"),
            operation: "get_annotation_histogram".to_string(),
        })? {
            let name: String = row.get(0).unwrap_or_default();
            let count: i64 = row.get(1).unwrap_or(0);
            if !name.is_empty() {
                out.push((name, count.max(0) as u64));
            }
        }
        Ok(out)
    }

    /// Sites where annotations attach to targets, returned as JSON rows for
    /// MCP-tool consumption. Filters:
    ///
    /// - `name`: annotation name (`"test"`, `"derive"`, `"cfg"`, etc.). When
    ///   `None`, returns sites for *all* annotations — useful with `path_prefix`
    ///   to enumerate every annotation in a sub-tree.
    /// - `path_prefix`: restrict to target nodes in this file or under this
    ///   directory.
    /// - `target_kind`: restrict to targets of this kind
    ///   (`"function"`, `"method"`, `"struct"`, `"module"`, …).
    /// - `limit`: cap the number of rows returned (callers typically pass
    ///   50–200 to keep MCP payloads bounded).
    pub async fn get_annotation_sites(
        &self,
        name: Option<&str>,
        path_prefix: Option<&str>,
        target_kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        use std::fmt::Write;
        let mut sql = String::from(
            "SELECT a.name AS annotation, a.file_path AS a_file, a.start_line AS a_line, \
                    t.id AS target_id, t.name AS target_name, t.kind AS target_kind, \
                    t.file_path AS target_file, t.start_line AS target_line, t.qualified_name AS target_qname \
             FROM edges e \
             JOIN nodes a ON e.source = a.id \
             JOIN nodes t ON e.target = t.id \
             WHERE a.kind = 'annotation_usage' AND e.kind = 'annotates'",
        );
        let mut params: Vec<libsql::Value> = Vec::new();
        if let Some(n) = name {
            params.push(libsql::Value::Text(n.to_string()));
            let _ = write!(sql, " AND a.name = ?{}", params.len());
        }
        if let Some(prefix) = path_prefix {
            sql.push_str(" AND ");
            push_path_prefix_filter(&mut sql, "t.", prefix);
        }
        if let Some(k) = target_kind {
            params.push(libsql::Value::Text(k.to_string()));
            let _ = write!(sql, " AND t.kind = ?{}", params.len());
        }
        sql.push_str(" ORDER BY a.name ASC, t.file_path ASC, t.start_line ASC");
        params.push(libsql::Value::Integer(limit as i64));
        let _ = write!(sql, " LIMIT ?{}", params.len());

        let mut rows = self
            .conn()
            .query(&sql, libsql::params_from_iter(params))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query annotation sites: {e}"),
                operation: "get_annotation_sites".to_string(),
            })?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read annotation site row: {e}"),
            operation: "get_annotation_sites".to_string(),
        })? {
            let annotation: String = row.get(0).unwrap_or_default();
            let a_file: String = row.get(1).unwrap_or_default();
            let a_line: i64 = row.get(2).unwrap_or(0);
            let target_id: String = row.get(3).unwrap_or_default();
            let target_name: String = row.get(4).unwrap_or_default();
            let target_kind: String = row.get(5).unwrap_or_default();
            let target_file: String = row.get(6).unwrap_or_default();
            let target_line: i64 = row.get(7).unwrap_or(0);
            let target_qname: String = row.get(8).unwrap_or_default();
            out.push(serde_json::json!({
                "annotation": annotation,
                "annotation_file": a_file,
                "annotation_line": a_line,
                "target": {
                    "id": target_id,
                    "name": target_name,
                    "kind": target_kind,
                    "file": target_file,
                    "line": target_line,
                    "qualified_name": target_qname,
                },
            }));
        }
        Ok(out)
    }

    /// Returns all file paths that contain at least one node annotated with
    /// `#[test]` (useful for detecting inline test modules in source files).
    pub async fn get_files_with_test_annotations(&self) -> Result<HashSet<String>> {
        let sql = "SELECT DISTINCT t.file_path \
                   FROM edges e \
                   JOIN nodes n ON e.source = n.id \
                   JOIN nodes t ON e.target = t.id \
                   WHERE n.kind = 'annotation_usage' \
                     AND n.name = 'test' \
                     AND e.kind = 'annotates' \
                     AND t.kind IN ('function', 'method', 'singleton_method')";
        let mut rows = self
            .conn()
            .query(sql, ())
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query test-annotation files: {e}"),
                operation: "get_files_with_test_annotations".to_string(),
            })?;
        let mut result = HashSet::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read test-annotation file row: {e}"),
            operation: "get_files_with_test_annotations".to_string(),
        })? {
            if let Ok(path) = row.get::<String>(0) {
                result.insert(path);
            }
        }
        Ok(result)
    }

    /// Returns all node IDs whose docstring contains `skip-test-coverage`.
    pub async fn get_skip_test_coverage_node_ids(&self) -> Result<HashSet<String>> {
        let sql = "SELECT id FROM nodes WHERE docstring LIKE '%skip-test-coverage%'";
        let mut rows = self
            .conn()
            .query(sql, ())
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query skip-test-coverage nodes: {e}"),
                operation: "get_skip_test_coverage_node_ids".to_string(),
            })?;
        let mut result = HashSet::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read skip-test-coverage row: {e}"),
            operation: "get_skip_test_coverage_node_ids".to_string(),
        })? {
            if let Ok(id) = row.get::<String>(0) {
                result.insert(id);
            }
        }
        Ok(result)
    }

    /// Returns all nodes whose `name` column matches the given bare identifier.
    ///
    /// Pure index lookup against `idx_nodes_name` — O(log n) with no BM25
    /// scoring, no fuzzy match, no fallback. Use this when you already know
    /// the exact symbol name and don't want the relevance-ranked behavior of
    /// `search`. Multiple nodes can share a name (overloads, same-named items
    /// across modules); `LIMIT 200` caps pathological cases.
    pub async fn get_nodes_by_name(&self, name: &str) -> Result<Vec<Node>> {
        let sql = "SELECT id, kind, name, qualified_name, file_path,
                          start_line, end_line, start_column, end_column,
                          docstring, signature, visibility, is_async, branches, loops, returns, max_nesting, unsafe_blocks, unchecked_calls, assertions, updated_at, attrs_start_line, parent_id, cognitive_complexity, distinct_operators, distinct_operands, total_operators, total_operands
                   FROM nodes
                   WHERE name = ?1
                   LIMIT 200";
        let mut rows = self
            .profiled_query(DbOp::GetNodesByName, sql, params![name])
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query by name: {e}"),
                operation: "get_nodes_by_name".to_string(),
            })?;
        collect_rows(&mut rows, row_to_node, "get_nodes_by_name").await
    }

    /// Returns all nodes whose `qualified_name` matches the given string.
    ///
    /// Multiple rows can share a qualified name (overloads, generic
    /// specialisations, separate `impl Trait for T` blocks). Uses the
    /// `idx_nodes_qualified_name` index for cross-run lookups by name,
    /// independent of content-hash IDs that change on edits.
    pub async fn get_nodes_by_qualified_name(&self, qname: &str) -> Result<Vec<Node>> {
        // Exact match first — preserves the precise-lookup contract.
        let exact_sql = "SELECT id, kind, name, qualified_name, file_path,
                          start_line, end_line, start_column, end_column,
                          docstring, signature, visibility, is_async, branches, loops, returns, max_nesting, unsafe_blocks, unchecked_calls, assertions, updated_at, attrs_start_line, parent_id, cognitive_complexity, distinct_operators, distinct_operands, total_operators, total_operands
                   FROM nodes
                   WHERE qualified_name = ?1";
        let mut rows = self
            .profiled_query(DbOp::GetNodesByQualifiedName, exact_sql, params![qname])
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query by qualified_name: {e}"),
                operation: "get_nodes_by_qualified_name".to_string(),
            })?;

        let exact: Vec<Node> =
            collect_rows(&mut rows, row_to_node, "get_nodes_by_qualified_name").await?;
        if !exact.is_empty() {
            return Ok(exact);
        }

        // Fallback strategy depends on whether the user passed a qualified
        // form or just a bare identifier:
        //
        // - `Type::method` (contains `::`) → suffix match. Recovers from
        //   extractor quirks (duplicated path segments, file-path prefixes
        //   the caller doesn't know about) and lets callers pass partial
        //   module paths. The leading `%` defeats `idx_nodes_qualified_name`,
        //   so this is a full table scan bounded by `LIMIT 50` — cheap at
        //   typical graph sizes.
        //
        // - `foo` (no `::`) → exact `name = ?` match. Uses `idx_nodes_name`,
        //   so it stays fast. Multiple nodes may share a name (overloads,
        //   `new()` constructors), `LIMIT 50` is a safety net.
        let (sql, pattern) = if qname.contains("::") {
            (
                "SELECT id, kind, name, qualified_name, file_path,
                        start_line, end_line, start_column, end_column,
                        docstring, signature, visibility, is_async, branches, loops, returns, max_nesting, unsafe_blocks, unchecked_calls, assertions, updated_at, attrs_start_line, parent_id, cognitive_complexity, distinct_operators, distinct_operands, total_operators, total_operands
                 FROM nodes
                 WHERE qualified_name LIKE ?1 ESCAPE '\\'
                 LIMIT 50",
                format!("%::{}", escape_like(qname)),
            )
        } else {
            (
                "SELECT id, kind, name, qualified_name, file_path,
                        start_line, end_line, start_column, end_column,
                        docstring, signature, visibility, is_async, branches, loops, returns, max_nesting, unsafe_blocks, unchecked_calls, assertions, updated_at, attrs_start_line, parent_id, cognitive_complexity, distinct_operators, distinct_operands, total_operators, total_operands
                 FROM nodes
                 WHERE name = ?1
                 LIMIT 50",
                qname.to_string(),
            )
        };
        let mut fallback_rows = self
            .profiled_query(
                DbOp::GetNodesByQualifiedName,
                sql,
                params![pattern.as_str()],
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query by qualified_name fallback: {e}"),
                operation: "get_nodes_by_qualified_name".to_string(),
            })?;
        let fallback = collect_rows(
            &mut fallback_rows,
            row_to_node,
            "get_nodes_by_qualified_name",
        )
        .await?;
        if !fallback.is_empty() || qname.contains("::") {
            return Ok(fallback);
        }
        let folded = qname.to_ascii_lowercase();
        if folded == qname {
            return Ok(fallback);
        }
        // ABAP extraction stores bare names in their lowercase spelling.
        // Keep exact matches authoritative for case-sensitive languages.
        let mut nodes = self.get_nodes_by_name(&folded).await?;
        nodes.retain(|node| {
            std::path::Path::new(&node.file_path)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("abap"))
        });
        nodes.truncate(50);
        Ok(nodes)
    }

    /// Returns nodes ranked by edge count for a given edge kind and direction,
    /// optionally filtered by node kind.
    ///
    /// When `incoming` is true, ranks target nodes by incoming edge count
    /// (e.g. "most implemented interface"). When false, ranks source nodes
    /// by outgoing edge count (e.g. "class that implements the most interfaces").
    ///
    /// The query is performed entirely in SQL for efficiency — no need to load
    /// all edges into memory. Results are ordered by count descending.
    pub async fn get_ranked_nodes_by_edge_kind(
        &self,
        edge_kind: &EdgeKind,
        node_kind: Option<&NodeKind>,
        incoming: bool,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(Node, u64)>> {
        debug_assert!(
            limit > 0,
            "get_ranked_nodes_by_edge_kind limit must be positive"
        );
        debug_assert!(
            !edge_kind.as_str().is_empty(),
            "edge_kind must not be empty"
        );
        let (join_col, group_col) = if incoming {
            ("e.target", "e.target")
        } else {
            ("e.source", "e.source")
        };

        let mut conditions = vec!["e.kind = ?1".to_string()];
        let mut param_values: Vec<libsql::Value> =
            vec![libsql::Value::Text(edge_kind.as_str().to_string())];
        let mut param_idx = 2;

        if let Some(nk) = node_kind {
            conditions.push(format!("n.kind = ?{param_idx}"));
            param_values.push(libsql::Value::Text(nk.as_str().to_string()));
            param_idx += 1;
        }
        if let Some(prefix) = path_prefix {
            let mut filter = String::new();
            push_path_prefix_filter(&mut filter, "n.", prefix);
            conditions.push(filter);
        }

        let where_clause = conditions.join(" AND ");
        let sql = format!(
            "SELECT n.id, n.kind, n.name, n.qualified_name, n.file_path,
                    n.start_line, n.end_line, n.start_column, n.end_column,
                    n.docstring, n.signature, n.visibility, n.is_async, n.branches, n.loops, n.returns, n.max_nesting, n.unsafe_blocks, n.unchecked_calls, n.assertions, n.updated_at, n.attrs_start_line, n.parent_id, n.cognitive_complexity, n.distinct_operators, n.distinct_operands, n.total_operators, n.total_operands,
                    COUNT(*) AS cnt
             FROM edges e
             JOIN nodes n ON {join_col} = n.id
             WHERE {where_clause}
             GROUP BY {group_col}
             ORDER BY cnt DESC
             LIMIT ?{param_idx}"
        );
        param_values.push(libsql::Value::Integer(limit as i64));

        let op = "get_ranked_nodes_by_edge_kind";
        let mut rows = self
            .conn()
            .query(&sql, libsql::params_from_iter(param_values))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query ranked nodes: {e}"),
                operation: op.to_string(),
            })?;

        let mut items = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read row: {e}"),
            operation: op.to_string(),
        })? {
            let node = row_to_node(&row).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map row: {e}"),
                operation: op.to_string(),
            })?;
            let count = row.get::<u64>(28).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read count column: {e}"),
                operation: op.to_string(),
            })?;
            items.push((node, count));
        }

        Ok(items)
    }

    /// Returns nodes ranked by line span (`end_line` - `start_line` + 1), optionally
    /// filtered by node kind. Results are ordered by size descending.
    pub async fn get_largest_nodes(
        &self,
        node_kind: Option<&NodeKind>,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(Node, u32)>> {
        let mut conditions: Vec<String> = Vec::new();
        let mut param_values: Vec<libsql::Value> = Vec::new();
        let mut param_idx = 1;

        if let Some(nk) = node_kind {
            conditions.push(format!("kind = ?{param_idx}"));
            param_values.push(libsql::Value::Text(nk.as_str().to_string()));
            param_idx += 1;
        }
        if let Some(prefix) = path_prefix {
            let mut filter = String::new();
            push_path_prefix_filter(&mut filter, "", prefix);
            conditions.push(filter);
        }

        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };

        let sql = format!(
            "SELECT id, kind, name, qualified_name, file_path,
                    start_line, end_line, start_column, end_column,
                    docstring, signature, visibility, is_async, branches, loops, returns, max_nesting, unsafe_blocks, unchecked_calls, assertions, updated_at, attrs_start_line, parent_id, cognitive_complexity, distinct_operators, distinct_operands, total_operators, total_operands,
                    (end_line - start_line + 1) AS lines
             FROM nodes
             {where_clause}
             ORDER BY lines DESC
             LIMIT ?{param_idx}"
        );
        param_values.push(libsql::Value::Integer(limit as i64));

        let op = "get_largest_nodes";
        let mut rows = self
            .conn()
            .query(&sql, libsql::params_from_iter(param_values))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query largest nodes: {e}"),
                operation: op.to_string(),
            })?;

        let mut items = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read row: {e}"),
            operation: op.to_string(),
        })? {
            let node = row_to_node(&row).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map row: {e}"),
                operation: op.to_string(),
            })?;
            let lines = row.get::<u32>(28).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read lines column: {e}"),
                operation: op.to_string(),
            })?;
            items.push((node, lines));
        }

        Ok(items)
    }

    /// Returns files ranked by coupling (number of distinct other files connected
    /// via cross-file edges). `fan_in` mode counts how many files depend on each
    /// file; `fan_out` counts how many files each file depends on.
    ///
    /// Only invocation, use, and inheritance edges are considered.
    pub async fn get_file_coupling(
        &self,
        fan_in: bool,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, u64)>> {
        let (group_alias, count_alias) = if fan_in {
            ("n_tgt", "n_src")
        } else {
            ("n_src", "n_tgt")
        };

        let path_filter = match path_prefix {
            Some(prefix) => {
                let mut f = String::from("AND ");
                push_path_prefix_filter(&mut f, &format!("{group_alias}."), prefix);
                f
            }
            None => String::new(),
        };

        let sql = format!(
            "SELECT {group_alias}.file_path, COUNT(DISTINCT {count_alias}.file_path) AS coupling
             FROM edges e
             JOIN nodes n_src ON e.source = n_src.id
             JOIN nodes n_tgt ON e.target = n_tgt.id
             WHERE e.kind IN ('calls', 'deferred_calls', 'uses', 'implements', 'extends')
               AND n_src.file_path != n_tgt.file_path
               {path_filter}
             GROUP BY {group_alias}.file_path
             ORDER BY coupling DESC
             LIMIT ?1"
        );

        let op = "get_file_coupling";
        let mut rows = self
            .conn()
            .query(&sql, params![limit as i64])
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query file coupling: {e}"),
                operation: op.to_string(),
            })?;

        let mut items = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read row: {e}"),
            operation: op.to_string(),
        })? {
            let file_path = row.get::<String>(0).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read file_path: {e}"),
                operation: op.to_string(),
            })?;
            let count = row.get::<u64>(1).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read coupling count: {e}"),
                operation: op.to_string(),
            })?;
            items.push((file_path, count));
        }

        Ok(items)
    }

    /// Returns the maximum inheritance depth for classes/interfaces reachable
    /// via `extends` edges. Uses a recursive CTE to walk the hierarchy.
    ///
    /// Each result is a (`leaf_node`, depth) pair where depth is the number of
    /// `extends` hops from the leaf to the root of its hierarchy.
    pub async fn get_inheritance_depth(
        &self,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(Node, u64)>> {
        let path_filter = match path_prefix {
            Some(prefix) => {
                let mut f = String::from("WHERE ");
                push_path_prefix_filter(&mut f, "n.", prefix);
                f
            }
            None => String::new(),
        };

        // Track visited node IDs in `path` to avoid blowing up on cycles in the
        // `extends` graph. Without this guard, a cycle (or trait bound that
        // points back to itself through generics, common in Rust workspaces
        // like polkadot-sdk) makes the CTE explore the cycle up to the depth
        // bound, multiplied by every entry point — `get_inheritance_depth` then
        // takes >60s on polkadot vs 0.3s with cycle detection.
        //
        // Note the predicate order in the recursive step: `h.depth < 50` is a
        // cheap integer compare and is evaluated before the path `instr`
        // string-scan, so cycles still under the depth bound short-circuit
        // without paying for the substring search. Reducing the hierarchy to
        // `(leaf_id, max_depth)` in an inner subquery before joining `nodes`
        // means the `LIKE` path filter only runs against distinct leaves,
        // not against the (potentially huge) full hierarchy table.
        let sql = format!(
            "WITH RECURSIVE hierarchy(leaf_id, current_id, depth, path) AS (
                 SELECT e.source, e.target, 1,
                        ',' || e.source || ',' || e.target || ','
                 FROM edges e
                 WHERE e.kind = 'extends'
                 UNION ALL
                 SELECT h.leaf_id, e.target, h.depth + 1,
                        h.path || e.target || ','
                 FROM hierarchy h
                 JOIN edges e ON e.source = h.current_id AND e.kind = 'extends'
                 WHERE h.depth < 50
                   AND instr(h.path, ',' || e.target || ',') = 0
             ),
             leaf_depths AS (
                 SELECT leaf_id, MAX(depth) AS max_depth
                 FROM hierarchy
                 GROUP BY leaf_id
             )
             SELECT n.id, n.kind, n.name, n.qualified_name, n.file_path,
                    n.start_line, n.end_line, n.start_column, n.end_column,
                    n.docstring, n.signature, n.visibility, n.is_async, n.branches, n.loops, n.returns, n.max_nesting, n.unsafe_blocks, n.unchecked_calls, n.assertions, n.updated_at, n.attrs_start_line, n.parent_id, n.cognitive_complexity, n.distinct_operators, n.distinct_operands, n.total_operators, n.total_operands,
                    ld.max_depth
             FROM leaf_depths ld
             JOIN nodes n ON ld.leaf_id = n.id
             {path_filter}
             ORDER BY ld.max_depth DESC
             LIMIT ?1"
        );

        let op = "get_inheritance_depth";
        let mut rows = self
            .conn()
            .query(&sql, params![limit as i64])
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query inheritance depth: {e}"),
                operation: op.to_string(),
            })?;

        let mut items = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read row: {e}"),
            operation: op.to_string(),
        })? {
            let node = row_to_node(&row).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map row: {e}"),
                operation: op.to_string(),
            })?;
            let depth = row.get::<u64>(28).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read depth column: {e}"),
                operation: op.to_string(),
            })?;
            items.push((node, depth));
        }

        Ok(items)
    }

    /// Returns node kind counts grouped by file or directory prefix.
    ///
    /// If `path_prefix` is provided, only files under that path are included.
    /// Results are grouped by (`file_path`, kind) and ordered by file then count.
    pub async fn get_node_distribution(
        &self,
        path_prefix: Option<&str>,
    ) -> Result<Vec<(String, String, u64)>> {
        let mut sql = String::from("SELECT file_path, kind, COUNT(*) AS cnt FROM nodes");
        if let Some(prefix) = path_prefix {
            sql.push_str(" WHERE ");
            push_path_prefix_filter(&mut sql, "", prefix);
        }
        sql.push_str(" GROUP BY file_path, kind ORDER BY file_path, cnt DESC");

        let op = "get_node_distribution";
        let mut rows = self
            .conn()
            .query(&sql, ())
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query node distribution: {e}"),
                operation: op.to_string(),
            })?;

        let mut items = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read row: {e}"),
            operation: op.to_string(),
        })? {
            let file_path = row.get::<String>(0).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read file_path: {e}"),
                operation: op.to_string(),
            })?;
            let kind = row.get::<String>(1).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read kind: {e}"),
                operation: op.to_string(),
            })?;
            let count = row.get::<u64>(2).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read count: {e}"),
                operation: op.to_string(),
            })?;
            items.push((file_path, kind, count));
        }

        Ok(items)
    }

    /// Returns all `calls` edges for cycle detection in the call graph.
    ///
    /// Returns `(source_id, target_id)` pairs for every `calls` edge.
    pub async fn get_call_edges(&self, path_prefix: Option<&str>) -> Result<Vec<(String, String)>> {
        let op = "get_call_edges";
        let (sql, param_values): (String, Vec<libsql::Value>) = match path_prefix {
            Some(prefix) => {
                let mut sql = String::from(
                    "SELECT e.source, e.target FROM edges e
                 JOIN nodes n ON e.source = n.id
                 WHERE e.kind = 'calls' AND ",
                );
                push_path_prefix_filter(&mut sql, "n.", prefix);
                (sql, vec![])
            }
            None => (
                "SELECT source, target FROM edges WHERE kind = 'calls'".to_string(),
                vec![],
            ),
        };
        let mut rows = self
            .profiled_query(
                DbOp::GetCallEdges,
                &sql,
                libsql::params_from_iter(param_values),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query call edges: {e}"),
                operation: op.to_string(),
            })?;

        let mut items = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read row: {e}"),
            operation: op.to_string(),
        })? {
            let source = row.get::<String>(0).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read source: {e}"),
                operation: op.to_string(),
            })?;
            let target = row.get::<String>(1).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read target: {e}"),
                operation: op.to_string(),
            })?;
            items.push((source, target));
        }

        Ok(items)
    }

    /// Returns all `calls` edges with their source line for cycle detection.
    ///
    /// Returns `(source_id, target_id, line)` tuples for every `calls` edge.
    pub async fn get_call_edges_with_lines(
        &self,
        path_prefix: Option<&str>,
    ) -> Result<Vec<(String, String, Option<u32>)>> {
        let op = "get_call_edges_with_lines";
        let (sql, param_values): (String, Vec<libsql::Value>) = match path_prefix {
            Some(prefix) => {
                let mut sql = String::from(
                    "SELECT e.source, e.target, e.line FROM edges e
                 JOIN nodes n ON e.source = n.id
                 WHERE e.kind = 'calls' AND ",
                );
                push_path_prefix_filter(&mut sql, "n.", prefix);
                (sql, vec![])
            }
            None => (
                "SELECT source, target, line FROM edges WHERE kind = 'calls'".to_string(),
                vec![],
            ),
        };
        let mut rows = self
            .conn()
            .query(&sql, libsql::params_from_iter(param_values))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query call edges with lines: {e}"),
                operation: op.to_string(),
            })?;

        let mut items = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read row: {e}"),
            operation: op.to_string(),
        })? {
            let source = row.get::<String>(0).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read source: {e}"),
                operation: op.to_string(),
            })?;
            let target = row.get::<String>(1).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read target: {e}"),
                operation: op.to_string(),
            })?;
            let line = row.get::<u32>(2).ok();
            items.push((source, target, line));
        }

        Ok(items)
    }

    /// Returns functions/methods ranked by a composite complexity score.
    ///
    /// Complexity = `line_count` + (`call_fan_out` * 3) + `call_fan_in`.
    /// Line count reflects size, fan-out reflects cognitive load, fan-in
    /// reflects coupling. Results are ordered by score descending.
    pub async fn get_complexity_ranked(
        &self,
        node_kind: Option<&NodeKind>,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(Node, u32, u64, u64, u64)>> {
        debug_assert!(limit > 0, "get_complexity_ranked limit must be positive");
        let mut conditions: Vec<String> = Vec::new();
        let mut param_values: Vec<libsql::Value> = Vec::new();
        let mut param_idx = 1;

        match node_kind {
            Some(nk) => {
                conditions.push(format!("n.kind = ?{param_idx}"));
                param_values.push(libsql::Value::Text(nk.as_str().to_string()));
                param_idx += 1;
            }
            None => {
                conditions.push("n.kind IN ('function', 'method', 'singleton_method')".to_string());
            }
        }
        if let Some(prefix) = path_prefix {
            let mut filter = String::new();
            push_path_prefix_filter(&mut filter, "n.", prefix);
            conditions.push(filter);
        }

        let where_clause = conditions.join(" AND ");
        let sql = format!(
            "SELECT n.id, n.kind, n.name, n.qualified_name, n.file_path,
                    n.start_line, n.end_line, n.start_column, n.end_column,
                    n.docstring, n.signature, n.visibility, n.is_async, n.branches, n.loops, n.returns, n.max_nesting, n.unsafe_blocks, n.unchecked_calls, n.assertions, n.updated_at, n.attrs_start_line, n.parent_id, n.cognitive_complexity, n.distinct_operators, n.distinct_operands, n.total_operators, n.total_operands,
                    (n.end_line - n.start_line + 1) AS lines,
                    COALESCE(out_calls.cnt, 0) AS fan_out,
                    COALESCE(in_calls.cnt, 0) AS fan_in,
                    ((n.end_line - n.start_line + 1) + COALESCE(out_calls.cnt, 0) * 3 + COALESCE(in_calls.cnt, 0)) AS score
             FROM nodes n
             LEFT JOIN (SELECT source, COUNT(*) AS cnt FROM edges WHERE kind = 'calls' GROUP BY source) out_calls ON out_calls.source = n.id
             LEFT JOIN (SELECT target, COUNT(*) AS cnt FROM edges WHERE kind = 'calls' GROUP BY target) in_calls ON in_calls.target = n.id
             WHERE {where_clause}
             ORDER BY score DESC
             LIMIT ?{param_idx}"
        );
        param_values.push(libsql::Value::Integer(limit as i64));

        let op = "get_complexity_ranked";
        let mut rows = self
            .conn()
            .query(&sql, libsql::params_from_iter(param_values))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query complexity ranking: {e}"),
                operation: op.to_string(),
            })?;

        let mut items = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read row: {e}"),
            operation: op.to_string(),
        })? {
            let node = row_to_node(&row).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map row: {e}"),
                operation: op.to_string(),
            })?;
            let lines = row.get::<u32>(28).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read lines: {e}"),
                operation: op.to_string(),
            })?;
            let fan_out = row.get::<u64>(29).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read fan_out: {e}"),
                operation: op.to_string(),
            })?;
            let fan_in = row.get::<u64>(30).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read fan_in: {e}"),
                operation: op.to_string(),
            })?;
            let score = row.get::<u64>(31).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read score: {e}"),
                operation: op.to_string(),
            })?;
            items.push((node, lines, fan_out, fan_in, score));
        }

        Ok(items)
    }

    /// Returns public symbols that are missing docstrings.
    ///
    /// Filters to kinds that conventionally carry per-declaration docs
    /// (functions, methods, types, fields, variants, constants, modules, …).
    /// Excludes `namespace` and `package` because they are aggregators that
    /// almost never carry their own doc — reporting them would drown
    /// actionable items in noise. Checks for `NULL` or empty docstring.
    const DOC_COVERAGE_KINDS: &'static str =
        "'function', 'method', 'singleton_method', 'class', 'interface', 'trait', \
            'struct', 'enum', 'module', 'field', 'enum_variant', 'const', 'static', 'type_alias', \
            'property', 'csharp_property', 'record', 'data_class', 'sealed_class', 'object', \
            'case_class', 'kotlin_object', 'inner_class', 'abstract_method', 'constructor', \
            'struct_method', 'val', 'var', 'mixin', 'extension', 'union', 'typedef'";

    /// Total number of undocumented public symbols matching an optional path prefix.
    pub async fn count_undocumented_public_symbols(
        &self,
        path_prefix: Option<&str>,
    ) -> Result<u64> {
        let kinds = Self::DOC_COVERAGE_KINDS;
        let non_code_filter = non_code_extension_exclusion_sql();
        let path_filter = path_prefix.map(|prefix| {
            let mut filter = String::new();
            push_path_prefix_filter(&mut filter, "", prefix);
            filter
        });
        let sql = match &path_filter {
            Some(path_filter) => format!(
                "SELECT COUNT(*)
                 FROM nodes
                 WHERE visibility = 'public'
                   AND (docstring IS NULL OR docstring = '')
                   AND kind IN ({kinds})
                   {non_code_filter}
                   AND {path_filter}"
            ),
            None => format!(
                "SELECT COUNT(*)
                 FROM nodes
                 WHERE visibility = 'public'
                   AND (docstring IS NULL OR docstring = '')
                   AND kind IN ({kinds})
                   {non_code_filter}"
            ),
        };
        let op = "count_undocumented_public_symbols";
        let mut rows = self
            .conn()
            .query(&sql, ())
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to count undocumented symbols: {e}"),
                operation: op.to_string(),
            })?;
        match rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read undocumented symbol count: {e}"),
            operation: op.to_string(),
        })? {
            Some(row) => Ok(row.get::<i64>(0).unwrap_or(0).max(0) as u64),
            None => Ok(0),
        }
    }

    pub async fn get_undocumented_public_symbols(
        &self,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Node>> {
        let kinds = Self::DOC_COVERAGE_KINDS;

        let non_code_filter = non_code_extension_exclusion_sql();
        let path_filter = path_prefix.map(|prefix| {
            let mut filter = String::new();
            push_path_prefix_filter(&mut filter, "", prefix);
            filter
        });
        let (sql, param_values): (String, Vec<libsql::Value>) = match &path_filter {
            Some(path_filter) => (
                format!(
                    "SELECT id, kind, name, qualified_name, file_path,
                            start_line, end_line, start_column, end_column,
                            docstring, signature, visibility, is_async, branches, loops, returns, max_nesting, unsafe_blocks, unchecked_calls, assertions, updated_at, attrs_start_line, parent_id, cognitive_complexity, distinct_operators, distinct_operands, total_operators, total_operands
                     FROM nodes
                     WHERE visibility = 'public'
                       AND (docstring IS NULL OR docstring = '')
                       AND kind IN ({kinds})
                       {non_code_filter}
                       AND {path_filter}
                     ORDER BY file_path, start_line
                     LIMIT ?1"
                ),
                vec![libsql::Value::Integer(limit as i64)],
            ),
            None => (
                format!(
                    "SELECT id, kind, name, qualified_name, file_path,
                            start_line, end_line, start_column, end_column,
                            docstring, signature, visibility, is_async, branches, loops, returns, max_nesting, unsafe_blocks, unchecked_calls, assertions, updated_at, attrs_start_line, parent_id, cognitive_complexity, distinct_operators, distinct_operands, total_operators, total_operands
                     FROM nodes
                     WHERE visibility = 'public'
                       AND (docstring IS NULL OR docstring = '')
                       AND kind IN ({kinds})
                       {non_code_filter}
                     ORDER BY file_path, start_line
                     LIMIT ?1"
                ),
                vec![libsql::Value::Integer(limit as i64)],
            ),
        };

        let op = "get_undocumented_public_symbols";
        let mut rows = self
            .conn()
            .query(&sql, libsql::params_from_iter(param_values))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query undocumented symbols: {e}"),
                operation: op.to_string(),
            })?;

        collect_rows(&mut rows, row_to_node, op).await
    }

    /// Returns classes/structs ranked by number of contained members
    /// (methods, fields, constructors). Identifies "god classes" with
    /// excessive responsibility.
    pub async fn get_god_classes(
        &self,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(Node, u64, u64, u64)>> {
        self.get_god_classes_filtered(path_prefix, limit, None, false)
            .await
    }

    /// Returns classes/structs ranked by contained member count with optional
    /// container `kinds` filtering and data-struct exclusion (`struct` containers
    /// with zero methods).
    pub async fn get_god_classes_filtered(
        &self,
        path_prefix: Option<&str>,
        limit: usize,
        kinds: Option<&[&str]>,
        exclude_data_structs: bool,
    ) -> Result<Vec<(Node, u64, u64, u64)>> {
        let selected_kinds: &[&str] = match kinds {
            Some([]) => {
                return Err(TokenSaveError::Config {
                    message: format!(
                        "god_class `kinds` must not be empty; allowed kinds: {}",
                        DEFAULT_GOD_CLASS_KINDS.join(", ")
                    ),
                });
            }
            Some(requested) => {
                for kind in requested {
                    if !DEFAULT_GOD_CLASS_KINDS.contains(kind) {
                        return Err(TokenSaveError::Config {
                            message: format!(
                                "invalid god_class kind `{kind}`; allowed kinds: {}",
                                DEFAULT_GOD_CLASS_KINDS.join(", ")
                            ),
                        });
                    }
                }
                requested
            }
            None => DEFAULT_GOD_CLASS_KINDS,
        };

        let path_filter = match path_prefix {
            Some(prefix) => {
                let mut f = String::from(
                    "WHERE dp.owner IN (SELECT match_part.owner FROM decl_parts match_part
                      JOIN nodes p ON p.id = match_part.part
                      JOIN nodes owner ON owner.id = match_part.owner
                      WHERE p.kind = owner.kind AND ",
                );
                push_path_prefix_filter(&mut f, "p.", prefix);
                f.push(')');
                f
            }
            None => String::new(),
        };

        let kind_placeholders: String = (1..=selected_kinds.len())
            .map(|idx| format!("?{idx}"))
            .collect::<Vec<_>>()
            .join(", ");
        let limit_param_idx = selected_kinds.len() + 1;
        let having_clause = if exclude_data_structs {
            format!("HAVING NOT (n.kind = 'struct' AND SUM(CASE WHEN {GOD_IS_METHOD} THEN 1 ELSE 0 END) = 0)")
        } else {
            String::new()
        };

        // After v9, containment is `nodes.parent_id`, not Contains edges.
        //
        // A type's members are gathered by precedence level:
        //   0  its own children;
        //   1  children of declarations that add to it: a `reopens` source
        //      that is a container (Swift / Dart `extension`, C# / VB.NET
        //      `partial` part, Objective-C category, Ruby reopening, Scala
        //      `implicit class`, Delphi class helper), and PHP traits or Ruby
        //      mixins it uses (`implements` to a trait / module);
        //   2  members that reopen it themselves (C# / VB.NET / Kotlin / Scala
        //      extension methods, C++ out-of-line definitions, …);
        //   3  children of implementation parts (Rust / Objective-C / ABAP
        //      `impl`) and methods that name it as receiver (`receives`: Go,
        //      Pascal).
        // A member above level 0 is not counted when a lower level already
        // has a member of the same name, so a declaration and its separate
        // definition count once. A type that reopens another is reported
        // only through the type it reopens, and an extension that resolved
        // to one of its other parts still reaches it.
        let sql = format!(
            "WITH RECURSIVE cand AS MATERIALIZED (
                 SELECT n.id FROM nodes n
                 WHERE (n.kind IN ({kind_placeholders})
                    OR (n.kind = 'kotlin_object' AND 'object' IN ({kind_placeholders})))
                   AND NOT EXISTS (SELECT 1 FROM edges r WHERE r.source = n.id AND r.kind = 'reopens')
             ),
             base_parts AS MATERIALIZED (
                 SELECT id AS owner, id AS part, 0 AS lvl FROM cand
                 UNION ALL
                 SELECT e.target, e.source, CASE WHEN p.kind = 'impl' THEN 3 ELSE 1 END
                 FROM edges e
                 JOIN cand ON cand.id = e.target
                 JOIN nodes p ON p.id = e.source
                 WHERE e.kind = 'reopens' AND p.kind NOT IN ({GOD_MEMBER_KINDS})
             ),
             decl_parts AS MATERIALIZED (
                 SELECT owner, part, lvl FROM base_parts
                 UNION ALL
                 SELECT bp.owner, e.source, CASE WHEN p.kind = 'impl' THEN 3 ELSE 1 END
                 FROM base_parts bp
                 JOIN edges e ON e.target = bp.part AND e.kind = 'reopens'
                 JOIN nodes p ON p.id = e.source
                 WHERE bp.lvl > 0 AND p.kind NOT IN ({GOD_MEMBER_KINDS})
             ),
             selected_parts AS MATERIALIZED (
                 SELECT dp.owner, dp.part, dp.lvl
                 FROM decl_parts dp
                 {path_filter}
             ),
             php_traits(owner, part) AS (
                 SELECT dp.owner, e.target
                 FROM selected_parts dp
                 JOIN edges e ON e.source = dp.part AND e.kind = 'implements'
                 JOIN nodes t ON t.id = e.target
                 WHERE t.kind = 'trait' AND LOWER(t.file_path) LIKE '%.php'
                 UNION
                 SELECT pt.owner, e.target
                 FROM php_traits pt
                 JOIN edges e ON e.source = pt.part AND e.kind = 'implements'
                 JOIN nodes t ON t.id = e.target
                 WHERE t.kind = 'trait' AND LOWER(t.file_path) LIKE '%.php'
             ),
             parts AS MATERIALIZED (
                 SELECT owner, part, lvl FROM selected_parts
                 UNION ALL
                 SELECT owner, part, 1 FROM php_traits
                 UNION ALL
                 SELECT dp.owner, e.target, 1
                 FROM selected_parts dp
                 JOIN edges e ON e.source = dp.part AND e.kind = 'implements'
                 JOIN nodes t ON t.id = e.target
                 WHERE t.kind = 'module' AND (t.file_path LIKE '%.rb' OR t.file_path LIKE '%.rake')
             ),
             members AS MATERIALIZED (
                 SELECT parts.owner AS owner, parts.lvl AS lvl, c.kind AS kind, c.name AS name
                 FROM parts JOIN nodes c ON c.parent_id = parts.part
                 WHERE c.kind NOT IN ('annotation_usage', 'decorator', 'use')
                 UNION ALL
                 SELECT parts.owner, 3, s.kind, s.name
                 FROM parts
                 JOIN edges e ON e.target = parts.part AND e.kind = 'receives'
                 JOIN nodes s ON s.id = e.source AND s.kind IN ({GOD_METHOD_KINDS})
                 UNION ALL
                 SELECT dp.owner, 2, s.kind, s.name
                 FROM selected_parts dp
                 JOIN edges e ON e.target = dp.part AND e.kind = 'reopens'
                 JOIN nodes s ON s.id = e.source AND s.kind IN ({GOD_MEMBER_KINDS})
             )
             SELECT n.id, n.kind, n.name, n.qualified_name, n.file_path,
                    n.start_line, n.end_line, n.start_column, n.end_column,
                    n.docstring, n.signature, n.visibility, n.is_async, n.branches, n.loops, n.returns, n.max_nesting, n.unsafe_blocks, n.unchecked_calls, n.assertions, n.updated_at, n.attrs_start_line, n.parent_id, n.cognitive_complexity, n.distinct_operators, n.distinct_operands, n.total_operators, n.total_operands,
                    SUM(CASE WHEN {GOD_IS_METHOD} THEN 1 ELSE 0 END) AS methods,
                    SUM(CASE WHEN m.kind IN ({GOD_FIELD_KINDS}) THEN 1 ELSE 0 END) AS fields,
                    COUNT(*) AS total
             FROM members m
             JOIN nodes n ON n.id = m.owner
             WHERE m.lvl = 0
                OR NOT EXISTS (
                    SELECT 1 FROM members d
                    WHERE d.owner = m.owner AND d.lvl < m.lvl AND d.name = m.name
                )
             GROUP BY n.id
             {having_clause}
             ORDER BY total DESC
             LIMIT ?{limit_param_idx}"
        );

        let mut param_values: Vec<libsql::Value> = selected_kinds
            .iter()
            .map(|kind| libsql::Value::Text((*kind).to_string()))
            .collect();
        param_values.push(libsql::Value::Integer(limit as i64));

        let op = "get_god_classes";
        let mut rows = self
            .conn()
            .query(&sql, libsql::params_from_iter(param_values))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query god classes: {e}"),
                operation: op.to_string(),
            })?;

        let mut items = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read row: {e}"),
            operation: op.to_string(),
        })? {
            let node = row_to_node(&row).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map row: {e}"),
                operation: op.to_string(),
            })?;
            let methods = row.get::<u64>(28).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read methods: {e}"),
                operation: op.to_string(),
            })?;
            let fields = row.get::<u64>(29).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read fields: {e}"),
                operation: op.to_string(),
            })?;
            let total = row.get::<u64>(30).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read total: {e}"),
                operation: op.to_string(),
            })?;
            items.push((node, methods, fields, total));
        }

        Ok(items)
    }

    /// Returns every edge in the database.
    pub async fn get_all_edges(&self) -> Result<Vec<Edge>> {
        let mut rows = self
            .conn()
            .query(
                "SELECT source, target, kind, line, resolved_by FROM edges",
                (),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query all edges: {e}"),
                operation: "get_all_edges".to_string(),
            })?;

        collect_rows(&mut rows, row_to_edge, "get_all_edges").await
    }

    /// Returns every edge of one kind.
    ///
    /// The predicate belongs in SQL: `calls` is 19,282 of this repository's
    /// 25,580 edges, so a consumer that filters on kind after the fact carries
    /// a quarter of the table for nothing (#418).
    pub async fn get_edges_by_kind(&self, kind: EdgeKind) -> Result<Vec<Edge>> {
        let mut rows = self
            .conn()
            .query(
                "SELECT source, target, kind, line, resolved_by FROM edges WHERE kind = ?1",
                params![kind.as_str()],
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query edges by kind: {e}"),
                operation: "get_edges_by_kind".to_string(),
            })?;

        collect_rows(&mut rows, row_to_edge, "get_edges_by_kind").await
    }

    /// Returns every edge whose kind is in `kinds`.
    ///
    /// Empty `kinds` returns nothing, not everything: a caller asking for no
    /// kinds wants no rows, and silently widening that to the whole table is
    /// how #418's loads got there.
    pub async fn get_edges_by_kinds(&self, kinds: &[EdgeKind]) -> Result<Vec<Edge>> {
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders: Vec<String> = (0..kinds.len()).map(|i| format!("?{}", i + 1)).collect();
        let sql = format!(
            "SELECT source, target, kind, line, resolved_by FROM edges WHERE kind IN ({})",
            placeholders.join(", ")
        );
        let param_values: Vec<libsql::Value> = kinds
            .iter()
            .map(|k| libsql::Value::Text(k.as_str().to_string()))
            .collect();
        let mut rows = self
            .conn()
            .query(&sql, libsql::params_from_iter(param_values))
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query edges by kinds: {e}"),
                operation: "get_edges_by_kinds".to_string(),
            })?;

        collect_rows(&mut rows, row_to_edge, "get_edges_by_kinds").await
    }

    /// Candidate build-variant members: `(group key, node id)` (#481).
    ///
    /// `propagate_variant_edges` used to derive these by loading every node and
    /// every `annotates`/`calls` edge, then filtering in Rust — a whole-graph
    /// pass to find a set that is tiny by construction. On this repository the
    /// grouping keeps 3 groups out of 19,331 nodes, and the pass emitted 0
    /// edges while holding the sync's peak RSS.
    ///
    /// Two languages, two shapes:
    ///
    /// - **Rust** — a callable in a `.rs` file that is the target of an
    ///   `annotates` edge from a `cfg`/`cfg_attr` annotation. The cfg gate is
    ///   what keeps two unrelated impls that share a `qualified_name`
    ///   (`From<A>`/`From<B>`, both named `from`) from being fused, so it is a
    ///   correctness condition rather than an optimisation. Highly selective:
    ///   237 annotated nodes here.
    /// - **Go** — a package-level `function` in a `.go` file. Two such
    ///   declarations can only coexist under build constraints, so >= 2 members
    ///   in a package directory is itself the signal. There is no cfg-equivalent
    ///   to narrow on, so this pre-filters on *name* repeating anywhere, which
    ///   is a superset of the real groups and bounded by duplicate names rather
    ///   than by graph size. The caller does the exact `(directory, name)`
    ///   grouping, since SQLite has no `dirname`.
    ///
    /// Group keys match the ones [`crate::resolution::propagate_variant_edges`]
    /// builds, except that the Go key is completed by the caller.
    pub async fn variant_group_candidates(&self) -> Result<Vec<(String, String)>> {
        Self::variant_group_candidates_on(self.conn()).await
    }

    async fn variant_group_candidates_on(
        conn: &libsql::Connection,
    ) -> Result<Vec<(String, String)>> {
        let kinds = crate::resolution::CALLABLE_KIND_NAMES
            .iter()
            .map(|k| format!("'{k}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT 'rs' || char(1) || n.qualified_name, n.id \
             FROM nodes n \
             JOIN edges e ON e.target = n.id AND e.kind = 'annotates' \
             JOIN nodes a ON a.id = e.source \
             WHERE a.kind = 'annotation_usage' AND a.name IN ('cfg', 'cfg_attr') \
               AND lower(n.file_path) LIKE '%.rs' \
               AND n.kind IN ({kinds})"
        );
        let mut rows = conn
            .query(&sql, ())
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query rust variant candidates: {e}"),
                operation: "variant_group_candidates".to_string(),
            })?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push((row.get(0)?, row.get(1)?));
        }
        Ok(out)
    }

    /// Go package-level functions whose name repeats somewhere in the graph:
    /// `(file_path, name, node id)` (#481).
    ///
    /// A superset of the real Go variant groups — the caller narrows to the
    /// same directory — but bounded by how often a name repeats rather than by
    /// the node count, and three columns rather than a whole `Node`.
    pub async fn go_variant_candidates(&self) -> Result<Vec<(String, String, String)>> {
        Self::go_variant_candidates_on(self.conn()).await
    }

    async fn go_variant_candidates_on(
        conn: &libsql::Connection,
    ) -> Result<Vec<(String, String, String)>> {
        let sql = "SELECT file_path, name, id FROM nodes                    WHERE kind = 'function' AND lower(file_path) LIKE '%.go'                      AND name IN (                        SELECT name FROM nodes                        WHERE kind = 'function' AND lower(file_path) LIKE '%.go'                        GROUP BY name HAVING COUNT(*) >= 2                      )";
        let mut rows = conn
            .query(sql, ())
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query go variant candidates: {e}"),
                operation: "go_variant_candidates".to_string(),
            })?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push((row.get(0)?, row.get(1)?, row.get(2)?));
        }
        Ok(out)
    }

    /// Every `calls` edge whose target is one of `targets` (#481).
    ///
    /// Chunked, because SQLite caps a statement at 999 bound parameters and a
    /// large Go corpus can exceed that in variant members alone.
    pub async fn calls_edges_into(&self, targets: &[String]) -> Result<Vec<Edge>> {
        Self::calls_edges_into_on(self.conn(), targets).await
    }

    async fn calls_edges_into_on(
        conn: &libsql::Connection,
        targets: &[String],
    ) -> Result<Vec<Edge>> {
        const CHUNK: usize = 900;
        let mut out = Vec::new();
        for chunk in targets.chunks(CHUNK) {
            let placeholders: Vec<String> =
                (0..chunk.len()).map(|i| format!("?{}", i + 1)).collect();
            let sql = format!(
                "SELECT source, target, kind, line, resolved_by FROM edges \
                 WHERE kind = 'calls' AND target IN ({})",
                placeholders.join(", ")
            );
            let values: Vec<libsql::Value> = chunk
                .iter()
                .map(|t| libsql::Value::Text(t.clone()))
                .collect();
            let mut rows = Self::profiled_query_on(
                conn,
                DbOp::CallsEdgesInto,
                &sql,
                libsql::params_from_iter(values),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query calls edges into targets: {e}"),
                operation: "calls_edges_into".to_string(),
            })?;
            out.extend(collect_rows(&mut rows, row_to_edge, "calls_edges_into").await?);
        }
        Ok(out)
    }

    /// Publishes the complete reference-resolution result in one commit.
    /// Rails routes are maintained by a separate pass. Edges without a
    /// resolver provenance (and codes unknown to this build) are preserved.
    pub(crate) async fn replace_full_resolution(
        &self,
        edges: &[Edge],
        calls: &[AmbiguousCall],
    ) -> Result<()> {
        let _guard = self.lock_writes().await;
        crate::cancel::check("resolve")?;

        let conn = self.isolated_writer().await?;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        let mut invalidate = crate::profile::span(ResolvePhase::Invalidate);
        let owned_codes: Vec<i64> = ResolvedBy::ALL
            .into_iter()
            .filter(|code| *code != ResolvedBy::RailsRoute)
            .map(ResolvedBy::code)
            .collect();
        let owned_codes = serde_json::to_string(&owned_codes)?;
        // For a row that comes or goes, the triggers can read all calls or the
        // whole caller map. The map is filled again before the commit, and a
        // rollback restores the triggers.
        tx.execute_batch(DROP_TRAIT_DISPATCH_TRIGGERS_SQL).await?;
        let scope = "resolved_by IN (SELECT value FROM json_each(?1))";
        clear_overlapping_resolution(&tx, scope, params![owned_codes.as_str()]).await?;
        let deleted = tx
            .execute(
                &format!("DELETE FROM edges WHERE also_direct = 0 AND {scope}"),
                params![owned_codes.as_str()],
            )
            .await?;
        invalidate.add_rows(0, deleted);
        invalidate.finish();

        let mut insert = crate::profile::span(ResolvePhase::EdgeInsert);
        let inserted = Self::insert_resolution_edges(&tx, edges).await?;
        insert.add_rows(0, inserted);
        insert.finish();

        let mut variants = crate::profile::span(ResolvePhase::VariantPropagation);
        let rust = Self::variant_group_candidates_on(&tx).await?;
        let go = Self::go_variant_candidates_on(&tx).await?;
        let groups = crate::resolution::variant_groups_from_candidates(&rust, &go);
        let members: Vec<String> = groups.values().flatten().map(ToString::to_string).collect();
        let incoming = Self::calls_edges_into_on(&tx, &members).await?;
        let variant_edges = crate::resolution::emit_variant_edges(&groups, &incoming);
        crate::memstats::record("sync:variants");
        let inserted = Self::insert_resolution_edges(&tx, &variant_edges).await?;
        variants.add_rows(0, inserted);
        variants.finish();
        tx.execute_batch(REBUILD_TRAIT_DISPATCH_CALLERS).await?;
        tx.execute_batch(TRAIT_DISPATCH_TRIGGERS_SQL).await?;

        let mut ambiguities = crate::profile::span(ResolvePhase::AmbiguityWrite);
        tx.execute("DELETE FROM ambiguous_calls", ()).await?;
        for batch in calls.chunks(1000) {
            crate::cancel::check("resolve")?;
            Self::insert_ambiguous_calls(&tx, batch).await?;
        }
        ambiguities.add_rows(0, calls.len() as u64);
        ambiguities.finish();
        crate::cancel::check("resolve")?;
        tx.commit().await?;
        Ok(())
    }

    async fn insert_resolution_edges(tx: &libsql::Transaction, edges: &[Edge]) -> Result<u64> {
        if edges.is_empty() {
            return Ok(0);
        }
        // One parameter per batch keeps the statement within SQLite's bind
        // limit. Preserve the normal checks for missing endpoints and use
        // the same provenance preference on duplicates as insert_edges.
        let sql = format!(
            "INSERT INTO edges (source, target, kind, line, resolved_by)
             SELECT json_extract(e.value, '$[0]'), json_extract(e.value, '$[1]'),
                    json_extract(e.value, '$[2]'), json_extract(e.value, '$[3]'),
                    json_extract(e.value, '$[4]')
             FROM json_each(?1) AS e
             WHERE EXISTS (SELECT 1 FROM nodes WHERE id = json_extract(e.value, '$[0]'))
               AND EXISTS (SELECT 1 FROM nodes WHERE id = json_extract(e.value, '$[1]'))
             {EDGE_UPSERT_CLAUSE}"
        );
        let mut inserted = 0;
        let stmt = tx.prepare(&sql).await?;
        for batch in edges.chunks(1000) {
            crate::cancel::check("resolve")?;
            let mut rows = Vec::with_capacity(batch.len());
            for edge in batch {
                if edge.kind == EdgeKind::Contains {
                    // This edge kind is represented by parent_id.
                    tx.execute(
                        "UPDATE nodes SET parent_id = ?1 WHERE id = ?2",
                        params![edge.source.as_str(), edge.target.as_str()],
                    )
                    .await?;
                    continue;
                }
                rows.push((
                    edge.source.as_str(),
                    edge.target.as_str(),
                    edge.kind.as_str(),
                    edge.line,
                    edge.resolved_by.map(ResolvedBy::code),
                ));
            }
            inserted += stmt.execute(params![serde_json::to_string(&rows)?]).await? as u64;
            stmt.reset();
        }
        Ok(inserted)
    }

    /// Returns `(node_id, in_degree, out_degree)` for the `limit` nodes with the
    /// highest combined degree, computed in SQL.
    ///
    /// The caller wants at most `limit` rows — `tokensave_hotspots` defaults to
    /// 10 and caps at 100 — so materialising every edge to tally degrees in
    /// memory carries the whole table to emit a hundred rows at most (#418).
    ///
    /// A self-edge counts toward neither degree, so a recursive call does not
    /// make a symbol look more connected to the rest of the graph than it is.
    /// This matches the `gini` fan arms, which have always excluded them on the
    /// same reasoning — a recursive call is not a dependant of itself — and
    /// #431 settled the disagreement in their favour. The 405 self-edges in
    /// this repository are all `calls`, 1.6% of 25,636, and excluding them left
    /// the top twelve in identical order.
    ///
    /// Ties are broken by `id`, so equal-degree nodes come back in a fixed
    /// order. The in-memory tally this replaced sorted a `HashMap`'s iteration
    /// order and varied between runs on an unchanged index (#418).
    pub async fn get_top_degree_nodes(&self, limit: usize) -> Result<Vec<(String, u32, u32)>> {
        let sql = "SELECT id, \
                          SUM(inc) AS in_degree, \
                          SUM(outg) AS out_degree \
                   FROM ( \
                     SELECT target AS id, 1 AS inc, 0 AS outg FROM edges \
                       WHERE source <> target \
                     UNION ALL \
                     SELECT source AS id, 0 AS inc, 1 AS outg FROM edges \
                       WHERE source <> target \
                   ) \
                   GROUP BY id \
                   ORDER BY (in_degree + out_degree) DESC, id ASC \
                   LIMIT ?1";
        let mut rows = self
            .conn()
            .query(sql, params![limit as i64])
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query top-degree nodes: {e}"),
                operation: "get_top_degree_nodes".to_string(),
            })?;

        let mut out = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read top-degree row: {e}"),
            operation: "get_top_degree_nodes".to_string(),
        })? {
            let read = |i: i32, what: &str| -> Result<i64> {
                row.get::<i64>(i).map_err(|e| TokenSaveError::Database {
                    message: format!("failed to read {what}: {e}"),
                    operation: "get_top_degree_nodes".to_string(),
                })
            };
            let id = row.get::<String>(0).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read id: {e}"),
                operation: "get_top_degree_nodes".to_string(),
            })?;
            let in_degree = u32::try_from(read(1, "in_degree")?).unwrap_or(u32::MAX);
            let out_degree = u32::try_from(read(2, "out_degree")?).unwrap_or(u32::MAX);
            out.push((id, in_degree, out_degree));
        }
        Ok(out)
    }

    /// Deletes all edges originating from a given source node.
    pub async fn delete_edges_by_source(&self, source_id: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM edges WHERE source = ?1", params![source_id])
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to delete edges by source: {e}"),
                operation: "delete_edges_by_source".to_string(),
            })?;
        Ok(())
    }

    /// Removes prior resolver answers for a batch before re-resolution.
    /// Null provenance also covers legacy rows, which cannot safely be distinguished
    /// from extractor-written edges and must be preserved.
    ///
    /// Each reference names an invalidation key (caller, line, edge kind,
    /// simple target name), and every resolver answer matching a key is
    /// cleared, including at the edges shared with direct contributions.
    /// Same-line siblings and overloads that share a simple name are cleared
    /// together (#630). Duplicate keys are removed first, and the rest are
    /// bound as one JSON array parameter, so
    /// the binding count is independent of the number of keys. The number
    /// of keys is bounded by the number of references passed in.
    /// `RESOLVE_BATCH` caps the initial fetch at 25,000 references, but an
    /// incremental pass also includes stored references at each selected
    /// (caller, line) site, which can bring the key count above 25,000.
    ///
    /// The write lock covers both the provenance update and the delete. A
    /// failed incremental pass leaves a pending resolution for the next sync.
    pub async fn delete_resolved_edges_for_refs(&self, refs: &[UnresolvedRef]) -> Result<()> {
        self.delete_resolved_edges_for_refs_counted(refs)
            .await
            .map(|_| ())
    }

    /// [`Self::delete_resolved_edges_for_refs`], returning the number of
    /// distinct keys and edges deleted for the resolution profile (#77).
    pub(crate) async fn delete_resolved_edges_for_refs_counted(
        &self,
        refs: &[UnresolvedRef],
    ) -> Result<(u64, u64)> {
        let keys = invalidation_keys(refs);
        if keys.is_empty() {
            return Ok((0, 0));
        }
        let json = serde_json::to_string(&keys).map_err(|e| TokenSaveError::Database {
            message: format!("failed to serialize edge invalidation keys: {e}"),
            operation: "delete_resolved_edges_for_refs".to_string(),
        })?;
        let key_count = keys.len() as u64;
        drop(keys);
        let _write_guard = self.lock_writes().await;
        clear_overlapping_resolution(self.conn(), RESOLVED_EDGES_FOR_KEYS, params![json.as_str()])
            .await?;
        let deleted = self
            .profiled_execute(
                DbOp::DeleteResolvedEdgesForRefs,
                &delete_resolved_edges_for_keys_sql(),
                params![json],
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to delete resolved edges: {e}"),
                operation: "delete_resolved_edges_for_refs".to_string(),
            })?;
        Ok((key_count, deleted))
    }

    /// Deletes the `calls` edges that call sites may have produced, each site
    /// given as (caller id, line, callee bare name), so a re-resolution of
    /// every reference at those sites can write them afresh (#597).
    /// Duplicate sites are ignored and direct edges retain their ownership.
    ///
    /// Commits in a transaction of its own on a separate connection, so it
    /// needs a graph stored in a file and must not be awaited while the caller
    /// holds a write transaction on [`Self::conn`].
    pub async fn delete_call_edges_at_sites(&self, sites: &[(String, u32, String)]) -> Result<()> {
        self.delete_call_edges_at_sites_counted(sites)
            .await
            .map(|_| ())
    }

    /// [`Self::delete_call_edges_at_sites`], returning the number of edges
    /// deleted, for the resolution profile (#77).
    pub(crate) async fn delete_call_edges_at_sites_counted(
        &self,
        sites: &[(String, u32, String)],
    ) -> Result<u64> {
        if sites.is_empty() {
            return Ok(0);
        }
        let mut keys: Vec<SiteKey<'_>> = sites
            .iter()
            .map(|(source, line, name)| {
                (
                    source.as_str(),
                    *line,
                    EdgeKind::Calls.as_str(),
                    name.as_str(),
                )
            })
            .collect();
        keys.sort_unstable();
        keys.dedup();

        let _write_guard = self.lock_writes().await;
        let conn = self.isolated_writer().await?;
        let tx = conn
            .transaction_with_behavior(libsql::TransactionBehavior::Immediate)
            .await?;
        let delete = delete_resolved_edges_for_keys_sql();
        let mut deleted = 0u64;
        for batch in site_key_batches(&keys, SITE_KEY_BATCH_BYTES) {
            let json = serde_json::to_string(batch)?;
            // Only a single huge name can still exceed the limit. The binding
            // would become NULL and match nothing, so fail instead.
            if json.len() > SQLITE_MAX_VALUE_BYTES {
                return Err(TokenSaveError::Database {
                    message: "a call site name is too long to invalidate".to_string(),
                    operation: "delete_call_edges_at_sites".to_string(),
                });
            }
            clear_overlapping_resolution(&tx, RESOLVED_EDGES_FOR_KEYS, params![json.as_str()])
                .await?;
            deleted = deleted.saturating_add(tx.execute(&delete, params![json]).await?);
        }
        tx.commit().await?;
        Ok(deleted)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod invalidation_tests {
    use super::*;

    async fn temp_db() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = Database::initialize(&dir.path().join("graph.db"))
            .await
            .unwrap();
        (dir, db)
    }

    async fn node(db: &Database, id: &str, name: &str) {
        db.conn()
            .execute(
                "INSERT INTO nodes (id, kind, name, qualified_name, file_path, start_line,
                                    end_line, start_column, end_column, updated_at)
                 VALUES (?1, 'function', ?2, ?1, 'a.rs', 1, 1, 0, 0, 0)",
                params![id, name],
            )
            .await
            .unwrap();
    }

    async fn edge(
        db: &Database,
        source: &str,
        target: &str,
        kind: &str,
        line: u32,
        by: Option<i64>,
    ) {
        db.conn()
            .execute(
                "INSERT INTO edges (source, target, kind, line, resolved_by)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![source, target, kind, i64::from(line), by],
            )
            .await
            .unwrap();
    }

    async fn edges(db: &Database) -> Vec<(String, String, String, i64)> {
        let mut rows = db
            .conn()
            .query(
                "SELECT source, target, kind, line FROM edges ORDER BY source, target, kind, line",
                (),
            )
            .await
            .unwrap();
        let mut out = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            out.push((
                row.get(0).unwrap(),
                row.get(1).unwrap(),
                row.get(2).unwrap(),
                row.get(3).unwrap(),
            ));
        }
        out
    }

    fn reference(from: &str, name: &str, kind: EdgeKind, line: u32, column: u32) -> UnresolvedRef {
        UnresolvedRef {
            from_node_id: from.to_string(),
            reference_name: name.to_string(),
            reference_kind: kind,
            line,
            column,
            file_path: "a.rs".to_string(),
        }
    }

    fn row(source: &str, target: &str, kind: &str, line: i64) -> (String, String, String, i64) {
        (
            source.to_string(),
            target.to_string(),
            kind.to_string(),
            line,
        )
    }

    /// Callers `c` and `d`; three overloads named `run`, one `stop`, one `Run`.
    async fn fixture() -> (tempfile::TempDir, Database) {
        let (dir, db) = temp_db().await;
        for (id, name) in [
            ("c", "caller"),
            ("d", "other"),
            ("run1", "run"),
            ("run2", "run"),
            ("run3", "run"),
            ("stop", "stop"),
            ("upper", "Run"),
        ] {
            node(&db, id, name).await;
        }
        let exact = Some(ResolvedBy::ExactMatch.code());
        // Same line, same simple name, two targets: both belong to the key.
        edge(&db, "c", "run1", "calls", 3, exact).await;
        edge(&db, "c", "run2", "calls", 3, exact).await;
        // Same line, different name: a sibling with its own key.
        edge(&db, "c", "stop", "calls", 3, exact).await;
        // Same name on another line, kind, caller, or case: other keys.
        edge(&db, "c", "run1", "calls", 4, exact).await;
        edge(&db, "c", "run1", "uses", 3, exact).await;
        edge(&db, "d", "run1", "calls", 3, exact).await;
        edge(&db, "c", "upper", "calls", 3, exact).await;
        // Extractor-written (null provenance) edge matching the `run` key.
        edge(&db, "c", "run3", "calls", 3, None).await;
        (dir, db)
    }

    /// The definitions of the triggers that maintain the reverse-dispatch map.
    async fn trait_dispatch_triggers(db: &Database) -> Vec<String> {
        let mut rows = db
            .conn()
            .query(
                "SELECT sql FROM sqlite_master
                  WHERE type = 'trigger' AND name LIKE 'trait_dispatch_%' ORDER BY name",
                (),
            )
            .await
            .unwrap();
        let mut found = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            found.push(row.get(0).unwrap());
        }
        found
    }

    #[tokio::test]
    async fn full_replacement_rolls_back_edges_and_ambiguities_on_write_failure() {
        let (_dir, db) = fixture().await;
        edge(
            &db,
            "d",
            "stop",
            "calls",
            2,
            Some(ResolvedBy::RailsRoute.code()),
        )
        .await;
        db.conn()
            .execute(
                "INSERT INTO files (path, content_hash, size, modified_at, indexed_at, node_count)
             VALUES ('a.rs', '', 0, 0, 0, 7)",
                (),
            )
            .await
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO ambiguous_calls VALUES ('c', 'old', 'a.rs', 3, '[\"run1\",\"run2\"]')",
                (),
            )
            .await
            .unwrap();
        // A persistent trigger also fires on the isolated write connection.
        // Fail after rebuilding edges and removing the old ambiguities.
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_test_ambiguity BEFORE INSERT ON ambiguous_calls
             BEGIN SELECT RAISE(ABORT, 'test write failure'); END;",
            )
            .await
            .unwrap();

        let previous = edges(&db).await;
        let dispatch_triggers = trait_dispatch_triggers(&db).await;
        assert_eq!(dispatch_triggers.len(), 4);
        let replacements = [Edge {
            source: "c".into(),
            target: "run2".into(),
            kind: EdgeKind::Calls,
            line: Some(3),
            resolved_by: Some(ResolvedBy::QualifiedMatch),
        }];
        let ambiguities = [AmbiguousCall {
            from_node_id: "c".into(),
            reference_name: "new".into(),
            file_path: "a.rs".into(),
            line: 4,
            column: 0,
            candidate_node_ids: vec!["run1".into(), "run3".into()],
        }];
        let error = db
            .replace_full_resolution(&replacements, &ambiguities)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("test write failure"), "{error}");
        assert_eq!(edges(&db).await, previous);
        assert_eq!(trait_dispatch_triggers(&db).await, dispatch_triggers);
        assert_eq!(
            db.get_ambiguous_calls(None, 10).await.unwrap()[0].reference_name,
            "old"
        );

        db.conn()
            .execute("DROP TRIGGER reject_test_ambiguity", ())
            .await
            .unwrap();
        db.replace_full_resolution(&replacements, &ambiguities)
            .await
            .unwrap();
        assert_eq!(
            edges(&db).await,
            [
                row("c", "run2", "calls", 3),
                row("c", "run3", "calls", 3),
                row("d", "stop", "calls", 2),
            ]
        );
        assert_eq!(trait_dispatch_triggers(&db).await, dispatch_triggers);
        let saved = db.get_ambiguous_calls(None, 10).await.unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].reference_name, "new");
        assert_eq!(
            saved[0].candidate_node_ids,
            ambiguities[0].candidate_node_ids
        );
    }

    #[tokio::test]
    async fn full_replacement_rebuilds_variant_edges_from_the_new_graph() {
        let (_dir, db) = temp_db().await;
        node(&db, "caller", "caller").await;
        for id in ["linux", "windows"] {
            node(&db, id, "platform").await;
            db.conn()
                .execute(
                    "UPDATE nodes SET file_path = ?1 WHERE id = ?2",
                    params![format!("platform_{id}.go"), id],
                )
                .await
                .unwrap();
        }
        let new_edge = Edge {
            source: "caller".into(),
            target: "linux".into(),
            kind: EdgeKind::Calls,
            line: Some(5),
            resolved_by: Some(ResolvedBy::ExactMatch),
        };
        db.replace_full_resolution(&[new_edge], &[]).await.unwrap();
        assert_eq!(
            edges(&db).await,
            [
                row("caller", "linux", "calls", 5),
                row("caller", "windows", "calls", 5)
            ]
        );
        db.replace_full_resolution(&[], &[]).await.unwrap();
        assert!(edges(&db).await.is_empty());
    }

    #[test]
    fn keys_are_deduplicated_by_site_kind_and_leaf() {
        let refs = [
            reference("c", "run", EdgeKind::Calls, 3, 1),
            reference("c", "run", EdgeKind::Calls, 3, 9),
            reference("c", "Foo::run", EdgeKind::Calls, 3, 12),
            reference("c", "self.run", EdgeKind::Calls, 3, 20),
            reference("c", "run", EdgeKind::Uses, 3, 1),
            reference("c", "stop", EdgeKind::Calls, 3, 1),
        ];
        let keys = invalidation_keys(&refs);
        assert_eq!(
            keys,
            vec![
                ("c", 3, "calls", Some("run")),
                ("c", 3, "calls", Some("stop")),
                ("c", 3, "uses", Some("run"))
            ]
        );
    }

    #[tokio::test]
    async fn deletes_every_resolved_edge_of_a_key_and_nothing_else() {
        let (_dir, db) = fixture().await;
        db.delete_resolved_edges_for_refs(&[
            reference("c", "run", EdgeKind::Calls, 3, 1),
            reference("c", "Foo::run", EdgeKind::Calls, 3, 7),
        ])
        .await
        .unwrap();
        assert_eq!(
            edges(&db).await,
            vec![
                row("c", "run1", "calls", 4),
                row("c", "run1", "uses", 3),
                row("c", "run3", "calls", 3),
                row("c", "stop", "calls", 3),
                row("c", "upper", "calls", 3),
                row("d", "run1", "calls", 3),
            ]
        );
    }

    #[tokio::test]
    async fn null_provenance_edges_survive_a_matching_key() {
        let (_dir, db) = fixture().await;
        db.delete_resolved_edges_for_refs(&[reference("c", "run", EdgeKind::Calls, 3, 1)])
            .await
            .unwrap();
        let after = edges(&db).await;
        assert!(after.contains(&row("c", "run3", "calls", 3)));
        assert!(!after.contains(&row("c", "run1", "calls", 3)));
        assert!(!after.contains(&row("c", "run2", "calls", 3)));
    }

    #[tokio::test]
    async fn site_invalidation_preserves_both_orders_of_overlapping_writes() {
        let (_dir, db) = fixture().await;
        let direct = Edge {
            source: "c".into(),
            target: "run1".into(),
            kind: EdgeKind::Calls,
            line: Some(3),
            resolved_by: None,
        };
        // run1 already has resolver provenance. run3 was inserted directly.
        db.insert_edge(&direct).await.unwrap();
        db.insert_edge(&Edge {
            target: "run3".into(),
            resolved_by: Some(ResolvedBy::ExactMatch),
            ..direct.clone()
        })
        .await
        .unwrap();

        let counts = db
            .delete_resolved_edges_for_refs_counted(&[reference("c", "run", EdgeKind::Calls, 3, 1)])
            .await
            .unwrap();
        assert_eq!(counts, (1, 1));
        let after = db
            .calls_edges_into(&["run1".into(), "run2".into(), "run3".into()])
            .await
            .unwrap();
        assert_eq!(
            after
                .iter()
                .filter(|edge| edge.source == "c" && edge.line == Some(3))
                .count(),
            2
        );
        assert!(after.contains(&direct));
        assert!(after.contains(&Edge {
            target: "run3".into(),
            ..direct
        }));
    }

    #[tokio::test]
    async fn empty_and_unmatched_refs_change_nothing() {
        let (_dir, db) = fixture().await;
        let before = edges(&db).await;
        db.delete_resolved_edges_for_refs(&[]).await.unwrap();
        db.delete_resolved_edges_for_refs(&[
            reference("c", "missing", EdgeKind::Calls, 3, 1),
            reference("nobody", "run", EdgeKind::Calls, 3, 1),
        ])
        .await
        .unwrap();
        assert_eq!(edges(&db).await, before);
    }

    #[tokio::test]
    async fn stale_call_sites_clear_only_matching_resolver_ownership() {
        let (_dir, db) = fixture().await;
        db.conn()
            .execute("UPDATE edges SET also_direct = 1 WHERE target = 'run2'", ())
            .await
            .unwrap();
        let mut expected = edges(&db).await;
        expected.retain(|edge| *edge != row("c", "run1", "calls", 3));
        let site = ("c".into(), 3, "run".into());
        let sites = [site.clone(), ("c".into(), 3, "missing".into()), site];

        assert_eq!(
            db.delete_call_edges_at_sites_counted(&sites).await.unwrap(),
            1
        );
        assert_eq!(edges(&db).await, expected);
        let mut rows = db
            .conn()
            .query(
                "SELECT resolved_by, also_direct FROM edges WHERE target = 'run2'",
                (),
            )
            .await
            .unwrap();
        let overlap = rows.next().await.unwrap().unwrap();
        assert_eq!(overlap.get::<Option<i64>>(0).unwrap(), None);
        assert_eq!(overlap.get::<i64>(1).unwrap(), 0);
    }

    #[tokio::test]
    async fn stale_call_sites_restore_direct_ownership_if_delete_fails() {
        let (_dir, db) = fixture().await;
        db.conn()
            .execute("UPDATE edges SET also_direct = 1 WHERE target = 'run2'", ())
            .await
            .unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_stale_call_delete BEFORE DELETE ON edges
                 BEGIN SELECT RAISE(ABORT, 'injected delete failure'); END;",
            )
            .await
            .unwrap();
        let before = edges(&db).await;
        let sites = [("c".into(), 3, "run".into())];
        assert!(db.delete_call_edges_at_sites(&sites).await.is_err());
        assert_eq!(edges(&db).await, before);
        let mut rows = db
            .conn()
            .query(
                "SELECT resolved_by, also_direct FROM edges WHERE target = 'run2'",
                (),
            )
            .await
            .unwrap();
        let overlap = rows.next().await.unwrap().unwrap();
        assert_eq!(
            overlap.get::<i64>(0).unwrap(),
            ResolvedBy::ExactMatch.code()
        );
        assert_eq!(overlap.get::<i64>(1).unwrap(), 1);
        drop(rows);

        db.conn()
            .execute("DROP TRIGGER reject_stale_call_delete", ())
            .await
            .unwrap();
        assert_eq!(
            db.delete_call_edges_at_sites_counted(&sites).await.unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn stale_call_sites_respect_query_only() {
        let (_dir, db) = fixture().await;
        let before = edges(&db).await;
        let sites = [("c".into(), 3, "run".into())];
        db.conn()
            .execute_batch("PRAGMA query_only = ON;")
            .await
            .unwrap();
        assert!(db.delete_call_edges_at_sites(&sites).await.is_err());
        assert_eq!(edges(&db).await, before);

        db.conn()
            .execute_batch("PRAGMA query_only = OFF;")
            .await
            .unwrap();
        db.delete_call_edges_at_sites(&sites).await.unwrap();
        assert_ne!(edges(&db).await, before);
    }

    #[test]
    fn site_key_batches_are_bounded_and_complete() {
        let long = "x".repeat(200);
        let keys: Vec<SiteKey<'_>> = vec![
            ("a", 1, "calls", "f"),
            ("a", 2, "calls", "f"),
            ("a", 3, "calls", &long),
            ("b", 1, "calls", "f"),
        ];
        let batches: Vec<_> = site_key_batches(&keys, 70).collect();
        let sizes: Vec<_> = batches.iter().map(|batch| batch.len()).collect();
        assert_eq!(sizes, [2, 1, 1]);
        assert_eq!(batches.concat(), keys);
        assert_eq!(site_key_batches(&[], 70).count(), 0);
    }

    #[tokio::test]
    async fn stale_call_sites_are_deleted_across_batches() {
        let (_dir, db) = fixture().await;
        // The matching site sorts last, behind more than one batch of others.
        let filler = "x".repeat(SITE_KEY_BATCH_BYTES / 4);
        let mut sites: Vec<_> = (0..6)
            .map(|line| ("a".into(), line, filler.clone()))
            .collect();
        sites.push(("c".into(), 3, "run".into()));
        assert!(db.delete_call_edges_at_sites_counted(&sites).await.unwrap() > 0);
        let left = edges(&db).await;
        assert!(!left.contains(&row("c", "run1", "calls", 3)));
    }

    #[tokio::test]
    async fn high_fanout_invalidation_probes_source_kind_and_line() {
        for popular_names in [false, true] {
            let (_dir, db) = temp_db().await;
            node(&db, "c", "caller").await;
            let exact = Some(ResolvedBy::ExactMatch.code());
            let mut refs = Vec::new();
            for line in 1..=1_000 {
                let target = format!("target_{line}");
                let name = if popular_names { "run" } else { &target };
                node(&db, &target, name).await;
                edge(&db, "c", &target, "calls", line, exact).await;
                refs.push(reference("c", name, EdgeKind::Calls, line, 0));
            }

            for analyzed in [false, true] {
                if analyzed {
                    db.conn().execute("ANALYZE", ()).await.unwrap();
                }
                let json = serde_json::to_string(&invalidation_keys(&refs)).unwrap();
                let mut rows = db
                    .conn()
                    .query(
                        &format!(
                            "EXPLAIN QUERY PLAN {}",
                            delete_resolved_edges_for_keys_sql()
                        ),
                        params![json],
                    )
                    .await
                    .unwrap();
                let mut plan = Vec::new();
                while let Some(row) = rows.next().await.unwrap() {
                    plan.push(row.get::<String>(3).unwrap());
                }
                assert!(
                    plan.iter().any(|step| step
                        .contains("idx_edges_source_kind_line (source=? AND kind=? AND line=?)")),
                    "{plan:?}"
                );
                assert!(
                    plan.iter()
                        .any(|step| step.contains("sqlite_autoindex_nodes_1 (id=?)")),
                    "{plan:?}"
                );
                assert!(
                    plan.iter()
                        .all(|step| !["SCAN edges", "SCAN nodes", "SCAN e ", "SCAN n "]
                            .iter()
                            .any(|scan| step.starts_with(scan))
                            && step != "SCAN e"
                            && step != "SCAN n"),
                    "{plan:?}"
                );
            }

            let counts = db
                .delete_resolved_edges_for_refs_counted(&refs)
                .await
                .unwrap();
            assert_eq!(counts, (refs.len() as u64, refs.len() as u64));
            assert!(edges(&db).await.is_empty());
        }
    }

    #[tokio::test]
    async fn edge_site_index_is_migrated_and_restored_after_bulk_load() {
        let (_dir, db) = fixture().await;
        let before = edges(&db).await;
        assert!(!db.needs_bulk_load_finalization().await.unwrap());

        db.conn()
            .execute_batch(
                "DROP INDEX idx_edges_source_kind_line;
             CREATE INDEX idx_edges_source_kind ON edges(source, kind);
             PRAGMA user_version = 19;",
            )
            .await
            .unwrap();
        assert!(crate::db::migrations::migrate(db.conn()).await.unwrap());
        assert!(!db.needs_bulk_load_finalization().await.unwrap());
        let installed = "SELECT name FROM pragma_index_list('edges')
                         WHERE name IN ('idx_edges_source_kind', 'idx_edges_source_kind_line')";
        let assert_site_index = async || {
            let mut rows = db.conn().query(installed, ()).await.unwrap();
            let index: String = rows.next().await.unwrap().unwrap().get(0).unwrap();
            assert_eq!(index, "idx_edges_source_kind_line");
            assert!(rows.next().await.unwrap().is_none());
        };
        assert_site_index().await;

        db.begin_bulk_load().await.unwrap();
        assert!(db.needs_bulk_load_finalization().await.unwrap());
        db.end_bulk_load().await.unwrap();
        assert!(!db.needs_bulk_load_finalization().await.unwrap());
        assert_site_index().await;
        assert_eq!(edges(&db).await, before);
    }

    /// Matches the per-reference DELETE this replaced, over a batch of keys
    /// with duplicates, in one statement.
    #[tokio::test]
    async fn batched_deletion_matches_per_reference_deletion() {
        let (_dir, db) = temp_db().await;
        node(&db, "c", "caller").await;
        let targets = 7;
        for t in 0..targets {
            node(&db, &format!("t{t}"), &format!("f{}", t % 3)).await;
        }
        let lines = 1_250;
        let exact = Some(ResolvedBy::ExactMatch.code());
        for line in 0..lines {
            let by = if line % 5 == 0 { None } else { exact };
            edge(&db, "c", &format!("t{}", line % targets), "calls", line, by).await;
        }
        let mut refs: Vec<UnresolvedRef> = (0..lines)
            .filter(|line| line % 2 == 0)
            .map(|line| reference("c", &format!("f{}", line % 3), EdgeKind::Calls, line, 0))
            .collect();
        refs.extend(refs.clone());

        let mut expected = edges(&db).await;
        let names = ["f0", "f1", "f2"];
        expected.retain(|(_, target, _, line)| {
            let line = u32::try_from(*line).unwrap();
            let t: usize = target[1..].parse().unwrap();
            let name = names[t % 3];
            let resolved = line % 5 != 0;
            let keyed = line % 2 == 0 && names[(line % 3) as usize] == name;
            !(resolved && keyed)
        });

        db.delete_resolved_edges_for_refs(&refs).await.unwrap();
        assert_eq!(edges(&db).await, expected);
    }

    /// A failure on a later key restores the edges the same statement had
    /// already deleted for earlier keys.
    #[tokio::test]
    async fn a_failure_part_way_rolls_back_the_whole_call() {
        let (_dir, db) = fixture().await;
        let exact = Some(ResolvedBy::ExactMatch.code());
        edge(&db, "c", "stop", "calls", 5_000, exact).await;
        let before = edges(&db).await;
        db.conn()
            .execute_batch(
                "CREATE TRIGGER fail_invalidation BEFORE DELETE ON edges
                 WHEN OLD.target = 'stop' AND OLD.line = 5000
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )
            .await
            .unwrap();
        // Keys sort by line: `run` at line 3 comes before `stop` at line
        // 5000, past a thousand fillers.
        let mut refs = vec![reference("c", "run", EdgeKind::Calls, 3, 1)];
        refs.extend((10..1_010).map(|line| reference("c", "zzz", EdgeKind::Calls, line, 0)));
        refs.push(reference("c", "stop", EdgeKind::Calls, 5_000, 0));

        let error = db.delete_resolved_edges_for_refs(&refs).await.unwrap_err();
        assert!(error.to_string().contains("injected failure"), "{error}");
        assert_eq!(edges(&db).await, before);

        // No transaction was left open: the next call commits.
        db.conn()
            .execute_batch("DROP TRIGGER fail_invalidation")
            .await
            .unwrap();
        db.delete_resolved_edges_for_refs(&refs).await.unwrap();
        let after = edges(&db).await;
        assert!(!after.contains(&row("c", "run1", "calls", 3)));
        assert!(!after.contains(&row("c", "stop", "calls", 5_000)));
        assert!(after.contains(&row("c", "stop", "calls", 3)));
    }

    /// The call opens no transaction of its own, so it cannot collide with
    /// one another writer already has open on the shared connection (#563):
    /// it runs inside that transaction and follows its outcome.
    #[tokio::test]
    async fn runs_inside_an_open_transaction_without_beginning_one() {
        let (_dir, db) = fixture().await;
        let before = edges(&db).await;
        db.conn().execute("BEGIN", ()).await.unwrap();
        db.delete_resolved_edges_for_refs(&[reference("c", "run", EdgeKind::Calls, 3, 1)])
            .await
            .unwrap();
        assert!(!edges(&db).await.contains(&row("c", "run1", "calls", 3)));
        db.conn().execute("ROLLBACK", ()).await.unwrap();
        assert_eq!(edges(&db).await, before);
    }
}
