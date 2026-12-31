//! Opt-in Smarty templates. Scan only tags, keeping byte offsets in the original file.
use std::time::Instant;

use super::ts_state::ExtractionState;
use super::{LanguageExtractor, PhpExtractor};
use crate::resolution::{js_specifier::normalize_join, SMARTY_FILE};
use crate::types::{EdgeKind, ExtractionResult, UnresolvedRef};

pub(super) struct SmartyExtractor;

impl LanguageExtractor for SmartyExtractor {
    fn extensions(&self) -> &[&str] {
        // Helm and Terraform also use .tpl. Require a project override or alias.
        &[]
    }

    fn language_name(&self) -> &'static str {
        "Smarty"
    }

    fn extract(&self, file_path: &str, source: &str) -> ExtractionResult {
        let start = Instant::now();
        let mut state = ExtractionState::new(file_path, source);
        state.nodes.push(PhpExtractor::file_node(&state, source));
        let mut offset = 0;
        let mut line = 0;
        let mut line_start = 0;
        let mut previous = 0;
        while let Some(open) = source[offset..].find('{').map(|n| offset + n) {
            let rest = &source[open + 1..];
            if let Some(body) = rest.strip_prefix('*') {
                let Some(end) = body.find("*}") else { break };
                offset = open + 2 + end + 2;
                continue;
            }
            if let Some(body) = rest.strip_prefix("literal}") {
                let Some(end) = body.find("{/literal}") else {
                    break;
                };
                offset = open + "{literal}".len() + end + "{/literal}".len();
                continue;
            }
            if rest.starts_with('{') {
                // Double braces are a different template language.
                offset = open + 2;
                continue;
            }
            if rest.starts_with(char::is_whitespace) {
                offset = open + 1;
                continue;
            }
            let Some(end) = tag_end(rest.as_bytes()) else {
                break;
            };
            offset = open + end + 2;
            let tag = &rest[..end];
            scan_tag(tag, file_path, |at, kind, name| {
                let position = open + 1 + at;
                for (idx, _) in source[previous..position].match_indices('\n') {
                    line += 1;
                    line_start = previous + idx + 1;
                }
                previous = position;
                state.unresolved_refs.push(UnresolvedRef {
                    from_node_id: state.nodes[0].id.clone(),
                    reference_name: name,
                    reference_kind: kind,
                    line,
                    column: (position - line_start) as u32,
                    file_path: file_path.to_owned(),
                });
            });
        }
        state.build_result(start)
    }
}

// Return the byte after the closing quote. Escaped quotes are data.
fn quoted(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == bytes[start] {
            return Some(i + 1);
        }
        i += if bytes[i] == b'\\' { 2 } else { 1 };
    }
    None
}

fn tag_end(bytes: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'}' => return Some(i),
            b'\'' | b'"' => i = quoted(bytes, i)?,
            _ => i += 1,
        }
    }
    None
}

fn template_path(file: &str, literal: &str) -> Option<String> {
    if literal.is_empty()
        || literal.starts_with('/')
        || literal.contains(['$', ':', '\\', '{', '}', '`'])
    {
        return None;
    }
    let dir = file.rsplit_once('/').map_or("", |(dir, _)| dir);
    let path = normalize_join(dir, literal)?;
    Some(format!("{SMARTY_FILE}{path}"))
}

fn builtin(name: &str) -> bool {
    matches!(
        name,
        "if" | "elseif"
            | "else"
            | "foreach"
            | "foreachelse"
            | "for"
            | "forelse"
            | "while"
            | "section"
            | "sectionelse"
            | "assign"
            | "append"
            | "capture"
            | "block"
            | "extends"
            | "include"
            | "include_php"
            | "insert"
            | "config_load"
            | "function"
            | "call"
            | "literal"
            | "strip"
            | "nocache"
            | "debug"
            | "eval"
            | "php"
            | "ldelim"
            | "rdelim"
            | "break"
            | "continue"
            | "setfilter"
    )
}

fn scan_tag(tag: &str, file: &str, mut emit: impl FnMut(usize, EdgeKind, String)) {
    let bytes = tag.as_bytes();
    let mut i = 0;
    let mut include = false;
    while i < bytes.len() {
        if matches!(bytes[i], b'\'' | b'"') {
            let Some(end) = quoted(bytes, i) else { return };
            i = end;
            continue;
        }
        if !bytes[i].is_ascii_alphabetic() && bytes[i] != b'_' {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let name = &tag[start..i];
        let after = tag[i..].trim_start();
        if start == 0 {
            include = matches!(name, "include" | "extends");
            if !builtin(name)
                && (i == bytes.len() || bytes[i].is_ascii_whitespace())
                && !after.starts_with("::")
                && !after.starts_with("->")
                && !after.starts_with('(')
            {
                emit(start, EdgeKind::Calls, format!("smarty_function_{name}"));
            }
            continue;
        }
        if include && name == "file" && bytes[start - 1].is_ascii_whitespace() {
            if let Some(value) = after.strip_prefix('=').map(str::trim_start) {
                let at = tag.len() - value.len();
                if matches!(bytes.get(at), Some(b'\'' | b'"')) {
                    let Some(end) = quoted(bytes, at) else { return };
                    if end == bytes.len() || bytes[end].is_ascii_whitespace() {
                        if let Some(path) = template_path(file, &tag[at + 1..end - 1]) {
                            emit(at + 1, EdgeKind::Uses, path);
                        }
                    }
                    i = end;
                }
            }
            continue;
        }
        let before = tag[..start].trim_end();
        if before.ends_with("->") && after.starts_with('(') {
            emit(start, EdgeKind::Calls, name.to_owned());
        } else if let Some(prefix) = before.strip_suffix("::").filter(|_| after.starts_with('(')) {
            let class = prefix
                .trim_end()
                .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .next()
                .unwrap_or_default();
            if !class.is_empty()
                && !prefix
                    .trim_end()
                    .strip_suffix(class)
                    .is_some_and(|s| s.ends_with('$'))
            {
                emit(start, EdgeKind::Calls, format!("{class}::{name}"));
            }
        } else if before.ends_with('|') && !before.ends_with("||") {
            emit(start, EdgeKind::Calls, format!("smarty_modifier_{name}"));
        }
    }
}
