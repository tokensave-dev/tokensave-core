//! Lists the shared function next to a search match that calls it.
//!
//! Full-text ranking scores each symbol on its own text, and that text
//! includes the file path. A private wrapper in `clone/clone.go` therefore
//! matches `clone url` on both words, while the shared function that it calls
//! matches only `url` and can rank hundreds of places lower (#172). The call
//! edge supplies the evidence that the text of the shared function lacks.
use std::collections::{HashMap, HashSet};

use super::TokenSave;
use crate::context::ranking::{is_test_path, test_symbol_penalty};
use crate::db::CalleeName;
use crate::errors::Result;
use crate::text::split_compound;
use crate::types::SearchResult;

/// Fewest different callers that make a function shared.
const MIN_SHARED_CALLERS: u64 = 2;

/// Shorter query words must equal a word of the name. As prefixes they would
/// match unrelated words, for example `to` in `token`.
const MIN_PREFIX_LEN: usize = 3;

impl TokenSave {
    /// Places the shared function that a match calls directly after the match.
    ///
    /// A callee qualifies when its name contains every query word that the
    /// caller's name contains, and when it has at least
    /// [`MIN_SHARED_CALLERS`] callers and more than the caller has. Each match
    /// adds at most one callee, the one with the most callers. A callee that
    /// is ranked lower moves up, and one that is ranked higher stays.
    ///
    /// The caller can also be a test: a test in the results brings in the
    /// function that it tests. A callee that is itself test code never
    /// qualifies.
    ///
    /// The first match never moves. A query of one word returns unchanged,
    /// because there the call edge adds no evidence that the callee's own text
    /// lacks. An added result carries the score of its caller, so the list can
    /// be longer than `ranked`.
    pub(super) async fn list_shared_callees(
        &self,
        query: &str,
        ranked: Vec<SearchResult>,
        paths_json: Option<&str>,
    ) -> Result<Vec<SearchResult>> {
        if query.split_whitespace().nth(1).is_none() {
            return Ok(ranked);
        }
        let query_words = name_words(query);
        let mut matched_by_caller = HashMap::new();
        for hit in &ranked {
            let matched = matched_words(&query_words, &hit.node.name);
            if !matched.is_empty() {
                matched_by_caller.insert(hit.node.id.as_str(), matched);
            }
        }
        let caller_ids: Vec<String> = matched_by_caller.keys().map(ToString::to_string).collect();
        let mut callees = self.db.callee_names(&caller_ids, paths_json).await?;
        callees.retain(|callee| {
            matched_by_caller
                .get(callee.caller_id.as_str())
                .is_some_and(|matched| {
                    matched.is_subset(&matched_words(&query_words, &callee.name))
                })
                && callee.id != callee.caller_id
                && !is_test_symbol(callee)
        });
        if callees.is_empty() {
            return Ok(ranked);
        }

        let shared = self.most_shared_callees(callees).await?;
        let shared_ids: Vec<String> = shared.values().cloned().collect();
        let nodes = self.db.get_nodes_by_ids(&shared_ids).await?;
        let nodes: HashMap<_, _> = nodes.into_iter().map(|n| (n.id.clone(), n)).collect();

        let mut listed = HashSet::new();
        let mut results = Vec::with_capacity(ranked.len() + nodes.len());
        for hit in ranked {
            if !listed.insert(hit.node.id.clone()) {
                continue;
            }
            let callee = shared.get(&hit.node.id).and_then(|id| nodes.get(id));
            let score = hit.score;
            results.push(hit);
            if let Some(node) = callee {
                if listed.insert(node.id.clone()) {
                    results.push(SearchResult {
                        node: node.clone(),
                        score,
                    });
                }
            }
        }
        Ok(results)
    }

    /// Returns the callee with the most callers for each caller ID, leaving
    /// out callees that are not shared. The first of equal callees wins.
    async fn most_shared_callees(
        &self,
        callees: Vec<CalleeName>,
    ) -> Result<HashMap<String, String>> {
        let ids: HashSet<&String> = callees.iter().flat_map(|c| [&c.caller_id, &c.id]).collect();
        let ids: Vec<String> = ids.into_iter().cloned().collect();
        let counts = self.db.distinct_caller_counts(&ids).await?;
        let count_of = |id: &str| counts.get(id).copied().unwrap_or(0);

        let mut best: HashMap<String, (u64, String)> = HashMap::new();
        for callee in callees {
            let count = count_of(&callee.id);
            let current = best
                .get(&callee.caller_id)
                .map_or_else(|| count_of(&callee.caller_id), |(count, _)| *count);
            if count >= MIN_SHARED_CALLERS && count > current {
                best.insert(callee.caller_id, (count, callee.id));
            }
        }
        Ok(best
            .into_iter()
            .map(|(caller, (_, callee))| (caller, callee))
            .collect())
    }
}

fn is_test_symbol(callee: &CalleeName) -> bool {
    is_test_path(&callee.file_path)
        || test_symbol_penalty(&callee.name, &callee.qualified_name) < 1.0
}

/// Splits `text` into lowercase words, also inside compound names.
fn name_words(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .flat_map(split_compound)
        .map(str::to_lowercase)
        .collect()
}

/// Returns the query words that occur in `name`. Like the full-text query, a
/// query word also matches as a prefix. A plural `s` is ignored.
fn matched_words<'q>(query_words: &'q HashSet<String>, name: &str) -> HashSet<&'q str> {
    let name_words = name_words(name);
    let occurs = |word: &str| {
        if word.chars().count() < MIN_PREFIX_LEN {
            return name_words.contains(word);
        }
        let stem = match word.strip_suffix('s') {
            Some(stem) if stem.chars().count() >= MIN_PREFIX_LEN => stem,
            _ => word,
        };
        name_words
            .iter()
            .any(|name_word| name_word.starts_with(stem))
    };
    query_words
        .iter()
        .map(String::as_str)
        .filter(|word| occurs(word))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matched(query: &str, name: &str) -> Vec<String> {
        let query_words = name_words(query);
        let mut words: Vec<String> = matched_words(&query_words, name)
            .into_iter()
            .map(str::to_string)
            .collect();
        words.sort();
        words
    }

    #[test]
    fn matches_words_inside_compound_names() {
        assert_eq!(matched("clone url", "FormatRemoteURL"), ["url"]);
        assert_eq!(
            matched("remoteURL parser", "parse_remote_url"),
            ["remote", "url"]
        );
    }

    #[test]
    fn matches_prefixes_and_plurals_but_not_short_prefixes() {
        assert_eq!(matched("norm urls", "normalizeURL"), ["norm", "urls"]);
        assert!(matched("add to", "addressToken").contains(&"add".to_string()));
        assert!(!matched("add to", "addressToken").contains(&"to".to_string()));
    }

    #[test]
    fn splits_text_that_is_not_ascii() {
        assert_eq!(matched("größe url", "GrößeURL"), ["größe", "url"]);
        assert_eq!(matched("日本 語", "clone"), [] as [String; 0]);
    }
}
