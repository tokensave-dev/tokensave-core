//! Search queries.
use super::*;
use crate::profile::DbOp;

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// Converts a raw user query into a safe FTS5 MATCH expression.
///
/// Parameter binding stops SQL injection but does **not** stop FTS5 from
/// parsing the bound string as a query *expression* — `-`, `.`, `:`, `*`,
/// and friends are FTS5 syntax, so a term like `data-api` raises a syntax
/// error (#218). Each whitespace token is stripped of `"` and wrapped as a
/// quoted prefix term (`"token"*`), joined with `OR`. Returns `None` when
/// no tokenizable content remains.
pub(crate) fn to_fts_match_query(query: &str) -> Option<String> {
    let fts_query = query
        .split_whitespace()
        .filter_map(|w| {
            let sanitized: String = w.chars().filter(|c| *c != '"').collect();
            (!sanitized.is_empty()).then(|| format!("\"{sanitized}\"*"))
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    (!fts_query.is_empty()).then_some(fts_query)
}

/// Converts a multi-word query into an FTS5 *phrase* expression.
///
/// [`to_fts_match_query`] joins tokens with `OR`, which is right for a
/// natural-language query but loses an exact phrase entirely: every symbol
/// matching just the common word competes on equal footing, and BM25 then
/// ranks a unique hit inside a large field — a localization catalog stored as
/// one symbol's signature — below hundreds of short generic matches (#362).
/// Matching the phrase as a phrase gives the exact hit its own channel.
/// Returns `None` for single-word queries, where the two forms are identical.
pub(crate) fn to_fts_phrase_query(query: &str) -> Option<String> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|w| w.chars().filter(|c| *c != '"').collect::<String>())
        .filter(|w| !w.is_empty())
        .collect();
    (words.len() >= 2).then(|| format!("\"{}\"", words.join(" ")))
}

fn ranked_search_params(query: &str, limit: usize, paths_json: Option<&str>) -> Vec<libsql::Value> {
    let mut params = vec![
        libsql::Value::Text(query.to_string()),
        libsql::Value::Integer(limit as i64),
    ];
    params.extend(paths_json.map(|paths| libsql::Value::Text(paths.to_string())));
    params
}

/// The identity of a node that a given caller calls.
pub(crate) struct CalleeName {
    pub(crate) caller_id: String,
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) qualified_name: String,
    pub(crate) file_path: String,
}

impl Database {
    /// Replaces executable-body FTS documents in one prepared-statement
    /// transaction. Callers delete stale documents by file before supplying
    /// replacements for incremental indexing; full indexing starts from an
    /// empty table.
    pub async fn insert_executable_body_documents(
        &self,
        documents: &[ExecutableBodyDocument],
    ) -> Result<()> {
        self.replace_executable_body_documents(&[], documents).await
    }

    /// Replaces the bodies of `file_paths` with `documents` in one transaction.
    pub(crate) async fn replace_executable_body_documents(
        &self,
        file_paths: &[&str],
        documents: &[ExecutableBodyDocument],
    ) -> Result<()> {
        crate::profile::measure_write(
            DbOp::InsertExecutableBodyDocuments,
            documents.len(),
            self.replace_executable_body_documents_unprofiled(file_paths, documents),
        )
        .await
    }

    /// Unprofiled body of [`Self::replace_executable_body_documents`].
    async fn replace_executable_body_documents_unprofiled(
        &self,
        file_paths: &[&str],
        documents: &[ExecutableBodyDocument],
    ) -> Result<()> {
        if file_paths.is_empty() && documents.is_empty() {
            return Ok(());
        }
        let tx = self
            .begin_write()
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to begin executable body insert: {e}"),
                operation: "insert_executable_body_documents".to_string(),
            })?;
        if !file_paths.is_empty() {
            // The index has no key for the path, so every statement reads all of it.
            tx.execute(
                "DELETE FROM executable_body_fts
                 WHERE file_path IN (SELECT value FROM json_each(?1))",
                params![serde_json::to_string(file_paths)?],
            )
            .await?;
        }
        let stmt = self
            .conn()
            .prepare(
                "INSERT INTO executable_body_fts (node_id, file_path, body) VALUES (?1, ?2, ?3)",
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to prepare executable body insert: {e}"),
                operation: "insert_executable_body_documents".to_string(),
            })?;
        for document in documents {
            stmt.execute(params![
                document.node_id.as_str(),
                document.file_path.as_str(),
                document.body.as_str(),
            ])
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to insert executable body: {e}"),
                operation: "insert_executable_body_documents".to_string(),
            })?;
            stmt.reset();
        }
        tx.commit().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to commit executable body insert: {e}"),
            operation: "insert_executable_body_documents".to_string(),
        })?;
        Ok(())
    }

    /// Searches the persistent executable-body index and returns nodes matched
    /// by at least two distinct conceptual terms. Each term uses a conservative
    /// five-character prefix so prose such as `preconditioner` can retrieve the
    /// conventional local abbreviation `precond`.
    pub async fn search_executable_bodies(
        &self,
        terms: &[String],
        candidate_limit: usize,
    ) -> Result<Vec<(Node, usize)>> {
        if terms.len() < 2 || candidate_limit == 0 {
            return Ok(Vec::new());
        }
        let mut seen = std::collections::HashSet::new();
        let prefixes: Vec<String> = terms
            .iter()
            .filter_map(|term| {
                let prefix = term
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .take(5)
                    .collect::<String>()
                    .to_lowercase();
                (prefix.len() >= 4 && seen.insert(prefix.clone())).then_some(prefix)
            })
            .collect();
        if prefixes.len() < 2 {
            return Ok(Vec::new());
        }

        // Ask FTS for documents containing any pair of distinct concepts. This
        // guarantees useful co-occurrence candidates. The order decides which
        // ones pass LIMIT, so it must not depend on when a file was last synced:
        // bodies are written file by file, in source order within each file.
        // A BM25 ORDER BY would cost more, as it scores every matching body.
        let fts_query = (0..prefixes.len())
            .flat_map(|left| {
                let prefixes = &prefixes;
                ((left + 1)..prefixes.len()).map(move |right| {
                    format!("(\"{}\"* AND \"{}\"*)", prefixes[left], prefixes[right])
                })
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let mut rows = self
            .profiled_query(
                DbOp::SearchExecutableBodies,
                "SELECT node_id, body FROM executable_body_fts
                 WHERE executable_body_fts MATCH ?1
                 ORDER BY file_path, rowid
                 LIMIT ?2",
                params![fts_query, candidate_limit as i64],
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to search executable bodies: {e}"),
                operation: "search_executable_bodies".to_string(),
            })?;
        let mut hits = std::collections::HashMap::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read executable body hit: {e}"),
            operation: "search_executable_bodies".to_string(),
        })? {
            let node_id: String = row.get(0).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read executable body node id: {e}"),
                operation: "search_executable_bodies".to_string(),
            })?;
            let body: String = row.get(1).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read executable body hit: {e}"),
                operation: "search_executable_bodies".to_string(),
            })?;
            let body = body.to_lowercase();
            let matched = prefixes
                .iter()
                .filter(|prefix| {
                    body.split(|c: char| !c.is_alphanumeric())
                        .any(|token| token.starts_with(prefix.as_str()))
                })
                .count();
            if matched >= 2 {
                hits.insert(node_id, matched);
            }
        }

        let ids: Vec<String> = hits.keys().cloned().collect();
        let mut nodes: Vec<(Node, usize)> = self
            .get_nodes_by_ids(&ids)
            .await?
            .into_iter()
            .filter_map(|node| hits.get(&node.id).copied().map(|count| (node, count)))
            .collect();
        nodes.sort_by(|(a, a_hits), (b, b_hits)| {
            b_hits.cmp(a_hits).then_with(|| {
                a.end_line
                    .saturating_sub(a.start_line)
                    .cmp(&b.end_line.saturating_sub(b.start_line))
            })
        });
        Ok(nodes)
    }

    /// Searches nodes by name, qualified name, docstring, or signature.
    ///
    /// Attempts an FTS5 prefix match first. If the FTS index is corrupted,
    /// it is automatically rebuilt and the query retried. If FTS returns no
    /// results, falls back to a `LIKE` query.
    /// Returns symbols whose indexed text contains `query` as an exact phrase.
    ///
    /// Empty for a single-word query, where an ordinary term match is the same
    /// thing. Best-effort: an FTS error yields no hits rather than failing the
    /// caller's search, since this is a supplementary channel (#362).
    pub async fn search_nodes_phrase(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        self.search_nodes_phrase_scoped(query, limit, None).await
    }

    pub(crate) async fn search_nodes_phrase_scoped(
        &self,
        query: &str,
        limit: usize,
        paths_json: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        match to_fts_phrase_query(query) {
            Some(phrase) => Ok(self
                .search_nodes_fts(&phrase, limit, paths_json)
                .await
                .unwrap_or_default()),
            None => Ok(Vec::new()),
        }
    }

    pub async fn search_nodes(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        self.search_nodes_scoped(query, limit, None).await
    }

    pub(crate) async fn search_nodes_scoped(
        &self,
        query: &str,
        limit: usize,
        paths_json: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        debug_assert!(!query.is_empty(), "search_nodes called with empty query");
        debug_assert!(limit > 0, "search_nodes limit must be positive");
        let Some(fts_query) = to_fts_match_query(query) else {
            return Ok(Vec::new());
        };

        // Exact-phrase channel. A caller who types a quoted-sounding phrase is
        // giving the most specific evidence they have; it must not lose to
        // symbols that merely share one common word (#362). Best-effort: any
        // error here falls through to the ordinary path below.
        let phrase_hits: Vec<SearchResult> = match to_fts_phrase_query(query) {
            Some(phrase) => self
                .search_nodes_fts(&phrase, limit, paths_json)
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let merge = |general: Vec<SearchResult>| -> Vec<SearchResult> {
            if phrase_hits.is_empty() {
                return general;
            }
            let seen: HashSet<String> = phrase_hits.iter().map(|r| r.node.id.clone()).collect();
            let mut merged = phrase_hits.clone();
            merged.extend(general.into_iter().filter(|r| !seen.contains(&r.node.id)));
            merged.truncate(limit);
            merged
        };

        // Try FTS search, with one self-healing retry on corruption.
        let fts_result = self.search_nodes_fts(&fts_query, limit, paths_json).await;
        match fts_result {
            Ok(results) if !results.is_empty() => return Ok(merge(results)),
            Ok(_) => {} // empty — fall through to LIKE
            Err(ref e) if Self::is_corruption_error(e) => {
                eprintln!("[tokensave] FTS index corruption detected — rebuilding…");
                if self.rebuild_fts().await.is_ok() {
                    match self.search_nodes_fts(&fts_query, limit, paths_json).await {
                        Ok(results) if !results.is_empty() => return Ok(merge(results)),
                        Ok(_) => {} // fall through to LIKE
                        Err(e) => return Err(e),
                    }
                }
                // rebuild_fts failed — fall through to LIKE as last resort
            }
            Err(e) => return Err(e),
        }

        // Fallback: LIKE query
        let like_pattern = format!("%{}%", escape_like(query));
        let scope = if paths_json.is_some() {
            "AND file_path IN (SELECT value FROM json_each(?3))
             ORDER BY file_path, start_line, id"
        } else {
            "ORDER BY id"
        };
        let mut rows = self.profiled_query(DbOp::SearchNodes,
                &format!("SELECT id, kind, name, qualified_name, file_path,
                    start_line, end_line, start_column, end_column,
                    docstring, signature, visibility, is_async, branches, loops, returns, max_nesting, unsafe_blocks, unchecked_calls, assertions, updated_at, attrs_start_line, parent_id, cognitive_complexity, distinct_operators, distinct_operands, total_operators, total_operands
                 FROM nodes
                 WHERE (name LIKE ?1 ESCAPE '\\' OR qualified_name LIKE ?1 ESCAPE '\\' OR docstring LIKE ?1 ESCAPE '\\' OR signature LIKE ?1 ESCAPE '\\')
                 {scope}
                 LIMIT ?2"),
                ranked_search_params(&like_pattern, limit, paths_json),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to execute LIKE query: {e}"),
                operation: "search_nodes".to_string(),
            })?;

        let mut results = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read search result: {e}"),
            operation: "search_nodes".to_string(),
        })? {
            let node = row_to_node(&row).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map search result: {e}"),
                operation: "search_nodes".to_string(),
            })?;
            results.push(SearchResult { node, score: 1.0 });
        }
        Ok(merge(results))
    }

    /// Returns the BM25-ranked top-`limit` FTS candidates for one search term.
    ///
    /// Ranking is per term, not repository-wide: the caller quotes a single
    /// prefix term, so `ORDER BY bm25(...)` only scores rows matching that
    /// term before `LIMIT` applies. Without the ordering the returned rows are
    /// effectively arbitrary (ascending rowid), which made context building
    /// miss strongly matching symbols for generic terms like "icon" (#264).
    /// Scores carry the negated BM25 rank (higher = better), matching
    /// `search_nodes_fts` — flattening them to `1.0` erased FTS relevance
    /// before context building's multi-signal reranking ever saw it.
    ///
    /// `file` and `doc` nodes are excluded: this fetch feeds the context
    /// builder's *symbol* candidate pool, and both kinds have their own
    /// surfacing channels (related-files collection, `tokensave_doc`). Left
    /// in, artifact file nodes (#323) and companion docs win raw-BM25 slots
    /// for common terms and displace the code symbols the query is about —
    /// rerank-time down-weighting cannot repair a pool polluted at fetch
    /// time.
    pub async fn search_nodes_bounded(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        debug_assert!(
            !query.is_empty(),
            "search_nodes_bounded called with empty query"
        );
        debug_assert!(limit > 0, "search_nodes_bounded limit must be positive");
        let sanitized: String = query.chars().filter(|c| *c != '"').collect();
        if sanitized.is_empty() {
            return Ok(Vec::new());
        }
        let fts_query = format!("\"{sanitized}\"*");
        let result = self.search_nodes_bounded_fts(&fts_query, limit).await;
        if result.as_ref().is_err_and(Self::is_corruption_error) {
            eprintln!("[tokensave] FTS index corruption detected — rebuilding…");
            self.rebuild_fts().await?;
            return self.search_nodes_bounded_fts(&fts_query, limit).await;
        }
        result
    }

    async fn search_nodes_bounded_fts(
        &self,
        fts_query: &str,
        limit: usize,
    ) -> Result<Vec<SearchResult>> {
        let mut rows = self.profiled_query(DbOp::SearchNodesBounded,
                "SELECT n.id, n.kind, n.name, n.qualified_name, n.file_path,
                    n.start_line, n.end_line, n.start_column, n.end_column,
                    n.docstring, n.signature, n.visibility, n.is_async, n.branches, n.loops, n.returns, n.max_nesting, n.unsafe_blocks, n.unchecked_calls, n.assertions, n.updated_at, n.attrs_start_line, n.parent_id, n.cognitive_complexity, n.distinct_operators, n.distinct_operands, n.total_operators, n.total_operands,
                    bm25(nodes_fts, 10.0, 5.0, 1.0, 2.0, 3.0) AS rank
                 FROM nodes_fts
                 JOIN nodes n ON nodes_fts.rowid = n.rowid
                 WHERE nodes_fts MATCH ?1
                   AND n.kind NOT IN ('file', 'doc')
                 ORDER BY rank, n.id
                 LIMIT ?2",
                params![fts_query, limit as i64],
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to execute bounded FTS query: {e}"),
                operation: "search_nodes_bounded".to_string(),
            })?;

        let mut results = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read bounded search result: {e}"),
            operation: "search_nodes_bounded".to_string(),
        })? {
            let node = row_to_node(&row).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map bounded search result: {e}"),
                operation: "search_nodes_bounded".to_string(),
            })?;
            let rank: f64 = row.get::<f64>(28).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read bounded rank: {e}"),
                operation: "search_nodes_bounded".to_string(),
            })?;
            results.push(SearchResult { node, score: -rank });
        }
        Ok(results)
    }

    /// Executes the FTS5 query and returns ranked results.
    async fn search_nodes_fts(
        &self,
        fts_query: &str,
        limit: usize,
        paths_json: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        let (scope, tie_breakers) = if paths_json.is_some() {
            (
                "AND n.file_path IN (SELECT value FROM json_each(?3))",
                ", n.file_path, n.start_line, n.id",
            )
        } else {
            ("", ", n.id")
        };
        let mut rows = self.profiled_query(DbOp::SearchNodesFts,
                &format!("SELECT n.id, n.kind, n.name, n.qualified_name, n.file_path,
                    n.start_line, n.end_line, n.start_column, n.end_column,
                    n.docstring, n.signature, n.visibility, n.is_async, n.branches, n.loops, n.returns, n.max_nesting, n.unsafe_blocks, n.unchecked_calls, n.assertions, n.updated_at, n.attrs_start_line, n.parent_id, n.cognitive_complexity, n.distinct_operators, n.distinct_operands, n.total_operators, n.total_operands,
                    bm25(nodes_fts, 10.0, 5.0, 1.0, 2.0, 3.0) AS rank
                 FROM nodes_fts
                 JOIN nodes n ON nodes_fts.rowid = n.rowid
                 WHERE nodes_fts MATCH ?1
                 {scope}
                 ORDER BY bm25(nodes_fts, 10.0, 5.0, 1.0, 2.0, 3.0){tie_breakers}
                 LIMIT ?2"),
                ranked_search_params(fts_query, limit, paths_json),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to execute FTS query: {e}"),
                operation: "search_nodes".to_string(),
            })?;

        let mut results = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read search result: {e}"),
            operation: "search_nodes".to_string(),
        })? {
            let node = row_to_node(&row).map_err(|e| TokenSaveError::Database {
                message: format!("failed to map search result: {e}"),
                operation: "search_nodes".to_string(),
            })?;
            let rank: f64 = row.get::<f64>(28).map_err(|e| TokenSaveError::Database {
                message: format!("failed to read rank: {e}"),
                operation: "search_nodes".to_string(),
            })?;
            results.push(SearchResult { node, score: -rank });
        }
        Ok(results)
    }

    /// Returns a map of `node_id` → incoming "calls" edge count for the given IDs.
    /// IDs not found in any edge target are omitted from the result.
    pub async fn batch_incoming_call_counts(
        &self,
        node_ids: &[String],
    ) -> Result<std::collections::HashMap<String, u64>> {
        let mut counts = std::collections::HashMap::new();
        if node_ids.is_empty() {
            return Ok(counts);
        }
        let placeholders = build_qmark_placeholders(node_ids.len());
        let sql = format!(
            "SELECT target, COUNT(*) AS cnt FROM edges WHERE target IN ({placeholders}) AND kind = 'calls' GROUP BY target",
        );
        let param_values: Vec<libsql::Value> = node_ids
            .iter()
            .map(|id| libsql::Value::Text(id.clone()))
            .collect();
        let mut rows = self
            .profiled_query(
                DbOp::BatchIncomingCallCounts,
                &sql,
                libsql::params_from_iter(param_values),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to batch count incoming calls: {e}"),
                operation: "batch_incoming_call_counts".to_string(),
            })?;
        while let Some(row) = rows.next().await.map_err(|e| TokenSaveError::Database {
            message: format!("failed to read batch call count row: {e}"),
            operation: "batch_incoming_call_counts".to_string(),
        })? {
            let id: String = row.get(0).unwrap_or_default();
            let cnt: u64 = row.get::<u64>(1).unwrap_or(0);
            counts.insert(id, cnt);
        }
        Ok(counts)
    }

    /// Returns the nodes that each of `caller_ids` calls, once per pair, in a
    /// stable order. `paths_json` limits the callees to the listed files.
    pub(crate) async fn callee_names(
        &self,
        caller_ids: &[String],
        paths_json: Option<&str>,
    ) -> Result<Vec<CalleeName>> {
        if caller_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = build_qmark_placeholders(caller_ids.len());
        let scope = if paths_json.is_some() {
            "AND n.file_path IN (SELECT value FROM json_each(?))"
        } else {
            ""
        };
        // The unary `+` keeps SQLite from choosing the index on `kind`, which
        // would read every call edge of the project.
        let sql = format!(
            "SELECT DISTINCT e.source, n.id, n.name, n.qualified_name, n.file_path
             FROM edges e JOIN nodes n ON n.id = e.target
             WHERE e.source IN ({placeholders}) AND +e.kind = 'calls' {scope}
             ORDER BY n.file_path, n.start_line, n.id",
        );
        let mut param_values: Vec<libsql::Value> = caller_ids
            .iter()
            .map(|id| libsql::Value::Text(id.clone()))
            .collect();
        param_values.extend(paths_json.map(|paths| libsql::Value::Text(paths.to_string())));
        let mut rows = self
            .profiled_query(
                DbOp::CalleeNames,
                &sql,
                libsql::params_from_iter(param_values),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to query callee names: {e}"),
                operation: "callee_names".to_string(),
            })?;
        let to_callee = |row: &libsql::Row| -> std::result::Result<CalleeName, libsql::Error> {
            Ok(CalleeName {
                caller_id: get_string_lossy(row, 0)?,
                id: get_string_lossy(row, 1)?,
                name: get_string_lossy(row, 2)?,
                qualified_name: get_string_lossy(row, 3)?,
                file_path: get_string_lossy(row, 4)?,
            })
        };
        collect_rows(&mut rows, to_callee, "callee_names").await
    }

    /// Returns how many different nodes call each of `node_ids`. Unlike
    /// [`Self::batch_incoming_call_counts`], several calls from one caller
    /// count once. Nodes without callers are omitted.
    pub(crate) async fn distinct_caller_counts(
        &self,
        node_ids: &[String],
    ) -> Result<HashMap<String, u64>> {
        if node_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = build_qmark_placeholders(node_ids.len());
        let sql = format!(
            "SELECT target, COUNT(DISTINCT source) FROM edges
             WHERE target IN ({placeholders}) AND kind = 'calls' GROUP BY target",
        );
        let param_values: Vec<libsql::Value> = node_ids
            .iter()
            .map(|id| libsql::Value::Text(id.clone()))
            .collect();
        let mut rows = self
            .profiled_query(
                DbOp::DistinctCallerCounts,
                &sql,
                libsql::params_from_iter(param_values),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to count callers: {e}"),
                operation: "distinct_caller_counts".to_string(),
            })?;
        let to_count = |row: &libsql::Row| -> std::result::Result<(String, u64), libsql::Error> {
            Ok((get_string_lossy(row, 0)?, row.get::<u64>(1)?))
        };
        let counts = collect_rows(&mut rows, to_count, "distinct_caller_counts").await?;
        Ok(counts.into_iter().collect())
    }

    /// Finds nodes whose `name` column exactly matches one of the given names
    /// (case-insensitive). Used to supplement FTS results so that perfect
    /// matches are never buried by BM25 noise.
    pub async fn search_nodes_by_exact_name(
        &self,
        names: &[String],
        limit: usize,
    ) -> Result<Vec<Node>> {
        self.search_nodes_by_exact_name_scoped(names, limit, None)
            .await
    }

    pub(crate) async fn search_nodes_by_exact_name_scoped(
        &self,
        names: &[String],
        limit: usize,
        paths_json: Option<&str>,
    ) -> Result<Vec<Node>> {
        if names.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let placeholders = build_qmark_placeholders(names.len());
        let scope = if paths_json.is_some() {
            "AND file_path IN (SELECT value FROM json_each(?))
             ORDER BY file_path, start_line, id"
        } else {
            "ORDER BY LOWER(name), id"
        };
        let sql = format!(
            "SELECT id, kind, name, qualified_name, file_path,
                    start_line, end_line, start_column, end_column,
                    docstring, signature, visibility, is_async,
                    branches, loops, returns, max_nesting,
                    unsafe_blocks, unchecked_calls, assertions, updated_at, attrs_start_line, parent_id, cognitive_complexity, distinct_operators, distinct_operands, total_operators, total_operands
             FROM nodes
             WHERE LOWER(name) IN ({placeholders})
             {scope}
             LIMIT ?",
        );
        let mut param_values: Vec<libsql::Value> = names
            .iter()
            .map(|n| libsql::Value::Text(n.to_lowercase()))
            .collect();
        param_values.extend(paths_json.map(|paths| libsql::Value::Text(paths.to_string())));
        param_values.push(libsql::Value::Integer(limit as i64));

        let mut rows = self
            .profiled_query(
                DbOp::SearchNodesByExactName,
                &sql,
                libsql::params_from_iter(param_values),
            )
            .await
            .map_err(|e| TokenSaveError::Database {
                message: format!("failed to search by exact name: {e}"),
                operation: "search_nodes_by_exact_name".to_string(),
            })?;

        collect_rows(&mut rows, row_to_node, "search_nodes_by_exact_name").await
    }

    /// Returns `true` if the error is a failed schema migration (see
    /// [`crate::db::migrations::MIGRATION_FAILED`]).
    pub fn is_migration_error(e: &TokenSaveError) -> bool {
        matches!(
            e,
            TokenSaveError::Database { operation, .. }
                if operation == crate::db::migrations::MIGRATION_FAILED
        )
    }

    /// Returns `true` if the error indicates `SQLite` database corruption.
    pub fn is_corruption_error(e: &TokenSaveError) -> bool {
        match e {
            TokenSaveError::Database { message, .. } => {
                message.contains("file is not a database")
                    || message.contains("malformed")
                    || message.contains("corrupt")
                    || message.contains("disk image")
            }
            _ => false,
        }
    }
}
