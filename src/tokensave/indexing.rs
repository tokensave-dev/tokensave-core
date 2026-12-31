//! Full and incremental indexing.
use super::query::resolve_symbol_for_edit;
use super::tracked_files::is_git_tracked_file;
use super::tracked_files::list_git_tracked_files;
use super::*;
use crate::debug_log::{event, Level};
use crate::profile::{IndexPhase, ResolvePhase, SyncPhase};
use crate::resolution::RustCrates;

const RAILS_ROUTE_REFERENCES_METADATA: &str = "rails_route_references_v3";
const RESOLUTION_PENDING_METADATA: &str = "resolution_pending";

const RUBY_SINGLETON_KIND_METADATA: &str = "ruby_singleton_method_kind_v1";
const CPP_EXTRACTION_METADATA: &str = "cpp_extraction_revision";
// Re-extract C++ files for the names of functions defined outside their class
// and for the argument counts of calls to overloads (#133).
const CPP_EXTRACTION_REVISION: &str = "1";
const JAVA_CALL_EVIDENCE_METADATA: &str = "java_call_evidence_v3";
/// Fingerprint of the Rust packages that the references were resolved with.
const RUST_CRATES_METADATA: &str = "rust_crates";
// Refresh existing Java rows so bare calls carry overload evidence.
// Re-extract Java files to mark lambda calls as deferred and record method references as uses.
const JAVA_CALL_EVIDENCE_REVISION: &str = "6";
const C_EXTRACTION_METADATA: &str = "c_extraction_revision";
// Re-extract C files for the functions that a parse error hid (#134).
const C_EXTRACTION_REVISION: &str = "1";
const PYTHON_IMPORT_METADATA: &str = "python_import_revision";
// Re-extract Python files for the imports that references go through (#131).
const PYTHON_IMPORT_REVISION: &str = "1";
const JS_EXTRACTION_METADATA: &str = "js_extraction_revision";
// Re-extract JavaScript files for their base classes (#135).
const JS_EXTRACTION_REVISION: &str = "1";
const RUST_EXTRACTION_METADATA: &str = "rust_extraction_revision";
// Re-extract Rust and Rattle files to drop false associated type edges (#147)
// and to tell macros, conditions and method calls from other calls (#159).
const RUST_EXTRACTION_REVISION: &str = "3";

/// From this number of extracted files, a sync empties the reverse-dispatch
/// caller map first instead of updating it with every deleted call. Below it,
/// the map stays usable for queries during the sync.
const BULK_EXTRACTION_FILES: usize = 100;

fn append_missing_site_refs(refs: &mut Vec<UnresolvedRef>, members: Vec<UnresolvedRef>) {
    fn key(reference: &UnresolvedRef) -> (&str, u32, &str, EdgeKind) {
        (
            &reference.from_node_id,
            reference.line,
            &reference.reference_name,
            reference.reference_kind,
        )
    }

    // Borrow the keys from both inputs while selecting the new rows. Each
    // membership check is independent of the number of refs already selected.
    let mut seen: HashSet<_> = refs.iter().map(key).collect();
    let missing: Vec<_> = members
        .iter()
        .map(|member| seen.insert(key(member)))
        .collect();
    drop(seen);
    refs.extend(
        members
            .into_iter()
            .zip(missing)
            .filter_map(|(member, missing)| missing.then_some(member)),
    );
}

/// Ruby source whose every change rebuilds the reopening table. ERB and
/// Slim templates are Ruby too, but they almost never declare a class or
/// module, so they go through `template_changes_reopenings` instead of
/// rebuilding the whole table on every view save.
fn is_ruby_source(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rb") || ext.eq_ignore_ascii_case("rake"))
}

/// C# source whose every change rebuilds the reopening table, which links
/// the declarations of a `partial` type across files (#1310).
/// Whether a file can declare a part of a type that `rebuild_reopenings`
/// links by name: C# and VB.NET partial types, Objective-C categories and
/// implementations, reopened Perl packages. A `.h` header is shared by C,
/// C++ and Objective-C, so it is checked by content instead (see
/// [`is_c_header`] and [`declares_objc_parts`]).
fn is_reopening_source(path: &str) -> bool {
    std::path::Path::new(path).extension().is_some_and(|ext| {
        ["cs", "vb", "m", "mm", "pm", "pl"]
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
    })
}

fn is_python_source(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext == "py")
}

/// A `.h` header, which may hold C, C++ or Objective-C.
fn is_c_header(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("h"))
}

/// Whether extracted nodes declare an Objective-C class part
/// (`@interface` or `@implementation`), the only header content the
/// reopening table depends on.
fn declares_objc_parts(nodes: &[Node]) -> bool {
    nodes.iter().any(|n| {
        matches!(n.kind, NodeKind::Class | NodeKind::Impl)
            && n.signature.as_deref().is_some_and(|sig| {
                sig.starts_with("@interface") || sig.starts_with("@implementation")
            })
    })
}

fn is_ruby_template(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("erb") || ext.eq_ignore_ascii_case("slim"))
}

fn declares_ruby_namespace<'a>(mut kinds: impl Iterator<Item = &'a NodeKind>) -> bool {
    kinds.any(|kind| matches!(kind, NodeKind::Class | NodeKind::Module))
}

/// Whether re-indexing or removing a template can change the Ruby reopening
/// table: only when it declared a class or module before the change (`old`,
/// read before its rows are deleted) or declares one after it (`new`).
fn template_changes_reopenings(
    path: &str,
    old: &[crate::resolution::TouchedNode],
    new: &[Node],
) -> bool {
    is_ruby_template(path)
        && (declares_ruby_namespace(old.iter().map(|n| &n.kind))
            || declares_ruby_namespace(new.iter().map(|n| &n.kind)))
}

fn legacy_ruby_repair_complete(
    repair_required: bool,
    scheduled: &[String],
    extracted: &HashSet<&str>,
) -> bool {
    !repair_required
        || scheduled
            .iter()
            .all(|path| extracted.contains(path.as_str()))
}

/// Extensions that are never source code — binary assets, media, archives,
/// lockfiles, and plain-data formats. These are excluded from the
/// skipped-extension diagnostic (#262, #270) so a verbose sync highlights
/// genuinely unsupported languages instead of `.png` / `.lock` noise.
const NON_SOURCE_EXTS: &[&str] = &[
    // Images / fonts
    "png",
    "jpg",
    "jpeg",
    "gif",
    "bmp",
    "ico",
    "icns",
    "svg",
    "webp",
    "avif",
    "tiff",
    "psd",
    "woff",
    "woff2",
    "ttf",
    "otf",
    "eot", // Audio / video
    "mp3",
    "mp4",
    "m4a",
    "wav",
    "ogg",
    "flac",
    "avi",
    "mov",
    "webm",
    "mkv",
    // Archives / packages
    "zip",
    "gz",
    "tgz",
    "tar",
    "bz2",
    "xz",
    "zst",
    "7z",
    "rar",
    "jar",
    "war",
    "whl",
    "deb",
    "rpm",
    "dmg",
    "pkg",
    "apk",
    "nupkg",
    "crate", // Compiled / binary artifacts
    "exe",
    "dll",
    "so",
    "dylib",
    "a",
    "o",
    "obj",
    "lib",
    "bin",
    "dat",
    "wasm",
    "class",
    "pyc",
    "pyo",
    "pdb",
    "rlib",
    "rmeta",
    "node",
    "onnx",
    "pt",
    "safetensors",
    // Databases / caches / logs / locks
    "db",
    "sqlite",
    "sqlite3",
    "lock",
    "log",
    "tmp",
    "bak",
    "cache",
    "sum",
    // Documents
    "pdf",
    "doc",
    "docx",
    "xls",
    "xlsx",
    "ppt",
    "pptx",
    "odt",
    "rtf",
    // Plain data / config formats (structured data, not code)
    "json",
    "jsonl",
    "yaml",
    "yml",
    "xml",
    "plist",
    "csv",
    "tsv",
    "txt",
    "map",
    "min",
    "properties",
    "env",
    "cfg",
    "ini",
    "conf",
];

/// Cap on how many per-extension lines the verbose skipped-extension
/// summary emits; anything beyond the cap is rolled up into one line.
const MAX_SKIPPED_EXT_LINES: usize = 15;

/// Emit one verbose line per skipped extension, e.g.
/// `.mcfunction: 12 file(s) skipped (no registered extractor)`.
fn report_skipped_extensions<V: Fn(&str)>(skipped: &[(String, usize)], on_verbose: &V) {
    for (ext, count) in skipped.iter().take(MAX_SKIPPED_EXT_LINES) {
        on_verbose(&format!(
            ".{ext}: {count} file(s) skipped (no registered extractor)"
        ));
    }
    let rest = skipped.len().saturating_sub(MAX_SKIPPED_EXT_LINES);
    if rest > 0 {
        on_verbose(&format!(
            "…and {rest} more extension(s) skipped (no registered extractor)"
        ));
    }
}

/// Notes in `partly_indexed` what an extractor could not read in a file that it
/// otherwise extracted.
fn note_partly_indexed(
    path: &str,
    result: &ExtractionResult,
    partly_indexed: &mut Vec<(String, String)>,
) {
    if !result.errors.is_empty() {
        partly_indexed.push((path.to_string(), result.errors.join("; ")));
    }
}

/// Logs how many files a run indexed only in part. The debug log holds no
/// paths, so the files themselves are only in the returned result.
fn log_partly_indexed(partly_indexed: &[(String, String)]) {
    if partly_indexed.is_empty() {
        return;
    }
    event(
        Level::Warn,
        "index",
        "partly_indexed",
        || serde_json::json!({ "files": partly_indexed.len() }),
    );
}

/// Is `target` the project root itself, or one of the root's ancestors?
///
/// Both arguments must already be canonical. Comparison is component-wise, so
/// a sibling that merely shares the root's string prefix (`/home/user2` next to
/// `/home/user`) is not an ancestor.
fn path_contains_root(target: &Path, canonical_root: &Path) -> bool {
    canonical_root.starts_with(target)
}

/// Would descending the directory symlink at `path` re-enter the project root?
///
/// True when the link resolves to the root itself or to one of the root's
/// ancestors, which every Wine prefix produces with `dosdevices/z: -> /`. Such
/// a link only re-exposes paths the walk already covers, plus the whole rest of
/// the filesystem, so the walkers prune it instead of following it (#327). A
/// link into a disjoint tree is not affected and is still followed and indexed
/// (#34). Fails open: if either side cannot be canonicalized, the entry keeps
/// its previous treatment.
fn reenters_project_root(path: &Path, canonical_root: Option<&Path>) -> bool {
    let Some(root) = canonical_root else {
        return false;
    };
    path.canonicalize()
        .is_ok_and(|target| path_contains_root(&target, root))
}

/// Resolves the `path` of `tokensave_create_file` (#920) to the absolute path
/// to write and its project-relative, forward-slash form.
///
/// Refuses, with a message for the caller: an empty path, any `..` component,
/// a path whose nearest existing ancestor resolves outside the project root
/// (which covers an absolute path elsewhere and a symlinked parent that leaves
/// the root), the root itself, and paths inside `.git` or tokensave's state
/// directory. The target itself is not followed here: the caller refuses a
/// target that is a symlink.
pub(crate) fn resolve_new_file_target(
    project_root: &Path,
    state_dir: &Path,
    path: &str,
) -> std::result::Result<(PathBuf, String), String> {
    use std::path::Component;
    let path = path.trim();
    if path.is_empty() {
        return Err("path is empty".to_string());
    }
    let given = Path::new(path);
    if given
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!("`..` is not allowed in path: {path}"));
    }
    let given: PathBuf = given
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    let canonical_root = project_root
        .canonicalize()
        .map_err(|e| format!("cannot resolve the project root: {e}"))?;
    let candidate = if given.is_absolute() {
        given
    } else {
        project_root.join(given)
    };
    let Some(file_name) = candidate.file_name().map(std::ffi::OsStr::to_os_string) else {
        return Err(format!("path names no file: {path}"));
    };

    // Canonicalize the nearest existing ancestor of the parent, so a symlink
    // anywhere above the file is resolved before the containment check. The
    // missing components below it cannot be symlinks yet.
    let mut existing = candidate.parent().unwrap_or(Path::new(""));
    let mut missing = Vec::new();
    while std::fs::symlink_metadata(existing).is_err() {
        let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
            return Err(format!("{path} is outside the project root"));
        };
        missing.push(name.to_os_string());
        existing = parent;
    }
    let mut target = existing
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", existing.display()))?;
    for name in missing.iter().rev() {
        target.push(name);
    }
    target.push(&file_name);

    let rel = target
        .strip_prefix(&canonical_root)
        .map_err(|_| format!("{path} is outside the project root"))?;
    if rel.as_os_str().is_empty() {
        return Err(format!("path names the project root: {path}"));
    }
    // Case-insensitive, as `.GIT` is `.git` on Windows and default macOS.
    let named = |component: Component<'_>, name: &str| {
        component
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(name)
    };
    if rel.components().any(|component| named(component, ".git")) {
        return Err(format!("refusing to write inside .git: {path}"));
    }
    let in_state_dir = rel
        .components()
        .next()
        .is_some_and(|first| named(first, crate::config::TOKENSAVE_DIR))
        || state_dir
            .canonicalize()
            .is_ok_and(|state| target.starts_with(state));
    if in_state_dir {
        return Err(format!(
            "refusing to write inside tokensave's state: {path}"
        ));
    }
    let rel_str = rel
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok((project_root.join(rel), rel_str))
}

/// The canonical location an edit of `abs` would touch, with every symlink
/// resolved.
///
/// A target that does not exist yet resolves through its nearest existing
/// ancestor, so the containment check still applies and the caller's own read
/// reports the missing file. A missing tail that contains `..` cannot be
/// resolved without following it, so it is an error.
fn canonicalize_edit_target(abs: &Path) -> std::io::Result<PathBuf> {
    match abs.canonicalize() {
        Ok(target) => return Ok(target),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        Err(_) => {}
    }
    let mut existing = abs;
    let mut missing = Vec::new();
    while std::fs::symlink_metadata(existing).is_err() {
        let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no existing ancestor",
            ));
        };
        missing.push(name);
        existing = parent;
    }
    let mut target = existing.canonicalize()?;
    for name in missing.iter().rev() {
        target.push(name);
    }
    Ok(target)
}

/// Why the edit tools refuse `rel`, a path relative to the project root or a
/// worktree root whose resolved form is `target`: it is inside `.git` or
/// tokensave's state, which `tokensave_create_file` refuses too (#920).
/// `None` when neither applies.
fn protected_edit_path(rel: &Path, target: &Path, state_dir: &Path) -> Option<&'static str> {
    use std::path::Component;
    // Case-insensitive, as `.GIT` is `.git` on Windows and default macOS.
    let named = |component: Component<'_>, name: &str| {
        component
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(name)
    };
    if rel.components().any(|component| named(component, ".git")) {
        return Some("it is inside .git");
    }
    let in_state_dir = rel
        .components()
        .next()
        .is_some_and(|first| named(first, crate::config::TOKENSAVE_DIR))
        || state_dir
            .canonicalize()
            .is_ok_and(|state| target.starts_with(state));
    in_state_dir.then_some("it is inside tokensave's state")
}

/// Decides whether the edit tools may write `target`, a canonical path (see
/// [`canonicalize_edit_target`]), for the project whose canonical root is
/// `canonical_root` (#866).
///
/// Allowed: a path under the project root, or under one of `worktrees` (the
/// other checkouts of the same git repository, listed only when the target is
/// outside the root). Refused: anything else, and any path inside `.git` or
/// tokensave's state.
///
/// Returns the target's root-relative, forward-slash path, the key the index
/// stores it under, or `None` for a target in another worktree, which the
/// index does not cover.
pub(crate) fn check_edit_target(
    target: &Path,
    canonical_root: &Path,
    state_dir: &Path,
    worktrees: impl FnOnce() -> Vec<PathBuf>,
) -> std::result::Result<Option<String>, EditRefusal> {
    let (base, in_project) = if target.starts_with(canonical_root) {
        (canonical_root.to_path_buf(), true)
    } else {
        let worktree = worktrees()
            .iter()
            .filter_map(|root| root.canonicalize().ok())
            .find(|root| target.starts_with(root))
            .ok_or(EditRefusal::Outside)?;
        (worktree, false)
    };
    let rel = target
        .strip_prefix(&base)
        .map_err(|_| EditRefusal::Outside)?;
    if let Some(reason) = protected_edit_path(rel, target, state_dir) {
        return Err(EditRefusal::Protected(reason));
    }
    Ok(in_project.then(|| crate::tokensave::normalize_rel_path(&rel.to_string_lossy())))
}

/// Why [`check_edit_target`] refused a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditRefusal {
    /// Outside the project root and every worktree of its repository.
    Outside,
    /// Inside `.git` or tokensave's state; the reason names which.
    Protected(&'static str),
}

impl EditRefusal {
    fn reason(self) -> &'static str {
        match self {
            Self::Outside => {
                "it resolves outside the project root and the repository's git worktrees"
            }
            Self::Protected(reason) => reason,
        }
    }
}

/// `abs` relative to `project_root` when it names a path below the root
/// without any `..` or `.` component, before symlinks are resolved. `None`
/// otherwise.
fn lexical_project_rel<'a>(abs: &'a Path, project_root: &Path) -> Option<&'a Path> {
    use std::path::Component;
    let rel = abs.strip_prefix(project_root).ok()?;
    let plain = rel
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    (plain && !rel.as_os_str().is_empty()).then_some(rel)
}

/// The directory-pruning rule of the gitignore-aware scan walk.
///
/// Shared by [`TokenSave::scan_files_with_gitignore`] and the opt-in
/// filesystem watcher (#937), which registers only the directories this rule
/// keeps, so a directory the scan never enters is never watched either.
pub(super) struct ScanDirPrune {
    root: PathBuf,
    config: TokenSaveConfig,
    canonical_root: Option<PathBuf>,
    manifest: Option<std::sync::Arc<crate::project_manifest::CompiledManifest>>,
}

impl ScanDirPrune {
    pub(super) fn new(cg: &TokenSave) -> Self {
        Self {
            root: cg.project_root.clone(),
            config: cg.config.clone(),
            canonical_root: cg.project_root.canonicalize().ok(),
            manifest: cg.manifest(),
        }
    }

    /// Whether the walk descends into the directory at `path`, found at
    /// `depth` below the walk root.
    pub(super) fn keeps(&self, path: &Path, depth: usize, is_symlink: bool) -> bool {
        self.keeps_with_scope(path, depth, is_symlink, false)
    }

    fn keeps_with_scope(
        &self,
        path: &Path,
        depth: usize,
        is_symlink: bool,
        git_tracked: bool,
    ) -> bool {
        // A linked worktree below the root is a second working tree of the
        // same repository (#865). No include glob re-admits it. The root is
        // exempt: a worktree with an index of its own is a project.
        if depth > 0 && crate::config::is_nested_checkout_root(path) {
            return false;
        }
        let rel_str = path
            .strip_prefix(&self.root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"));
        if let Ok(rel_str) = &rel_str {
            if crate::config::directory_excluded(rel_str, &self.config, git_tracked) {
                return false;
            }
        }
        // Hidden directories stay pruned exactly as the crate's disabled
        // hidden filter pruned them; an include glob or manifest entry
        // re-admits one (#194).
        let hidden = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'));
        if depth > 0 && hidden {
            let rel_str = rel_str.unwrap_or_default();
            let manifest_allows = self.manifest.as_deref().is_some_and(|m| {
                m.matches_local_file(&rel_str) || m.local_dir_may_contain(&rel_str)
            });
            if !is_included(&rel_str, &self.config) && !manifest_allows {
                return false;
            }
        }
        // A link back onto the root or one of its ancestors would re-walk the
        // project plus the rest of the filesystem (#327). The walk root itself
        // is exempt so a project opened through a symlinked path still scans.
        !(depth > 0 && is_symlink && reenters_project_root(path, self.canonical_root.as_deref()))
    }
}

impl ScanDirPrune {
    /// Whether the scan walk reaches the file at `rel` (relative to the
    /// root, `/`-separated): every ancestor directory is kept by
    /// [`Self::keeps`], and a hidden file name is admitted the same way the
    /// walk admits it. Gitignore rules are not evaluated here.
    pub(super) fn reaches_file(&self, rel: &str) -> bool {
        self.reaches_file_with_scope(rel, false)
    }

    pub(super) fn reaches_tracked_file(&self, rel: &str) -> bool {
        self.reaches_file_with_scope(rel, true)
    }

    fn reaches_file_with_scope(&self, rel: &str, git_tracked: bool) -> bool {
        let mut end = 0;
        let mut dirs = rel.split('/').collect::<Vec<_>>();
        let Some(name) = dirs.pop() else {
            return false;
        };
        for (depth, dir) in dirs.iter().enumerate() {
            end += dir.len() + usize::from(end > 0);
            let path = self.root.join(&rel[..end]);
            let is_symlink = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink());
            if (git_tracked && is_symlink)
                || !self.keeps_with_scope(&path, depth + 1, is_symlink, git_tracked)
            {
                return false;
            }
        }
        if !name.starts_with('.') || crate::config::is_dependency_lockfile(&self.root.join(rel)) {
            return true;
        }
        is_included(rel, &self.config)
            || self.manifest.as_deref().is_some_and(|manifest| {
                manifest.matches_local_file(rel) || manifest.local_dir_may_contain(rel)
            })
    }
}

// ---------------------------------------------------------------------------
// Indexing
// ---------------------------------------------------------------------------

/// Whether incremental reference invalidation is active (#484 phase 5).
///
/// A missed invalidation shows up as a silently absent edge, which no user
/// reports as a bug, so there has to be a way back to resolving everything
/// without waiting for a release: `TOKENSAVE_FULL_RESOLVE=1` makes every sync
/// re-attempt the whole reference table, exactly as it did before #484.
/// `tests/incremental_resolution_test.rs` drives both modes over the same edits
/// and asserts they agree, which is also what makes the flag a real fallback
/// rather than a dead branch.
fn incremental_resolution_enabled() -> bool {
    std::env::var_os("TOKENSAVE_FULL_RESOLVE").is_none()
}

/// The name-index fields of freshly extracted nodes, for the touched set (#484).
fn node_touch_records(nodes: &[Node]) -> Vec<TouchedNode> {
    nodes.iter().map(TouchedNode::from).collect()
}

/// What one streamed resolution pass produced.
///
/// `total` counts the references the table holds; `attempted` counts the ones
/// this pass actually resolved, which an incremental pass narrows to those the
/// sync could have changed the answer for (#484). `attempted_refs` identifies
/// those references, and bounds which ambiguity records may be replaced; it is
/// collected only for an incremental pass, since for a full one it would be the
/// whole table — exactly the materialisation #482 removed.
struct StreamedResolution {
    resolved: Vec<ResolvedRef>,
    ambiguous: Vec<AmbiguousCall>,
    total: usize,
    attempted: usize,
    attempted_refs: Vec<AmbiguityRefKey>,
}

/// Set to `1` while the index holds a detached checkout that no branch names.
pub(super) const UNNAMED_CHECKOUT_METADATA: &str = "unnamed_checkout";

impl TokenSave {
    /// Builds `Doc` nodes and `Documents` edges for companion documentation.
    ///
    /// Discovery uses the already-extracted node set as the source of truth for
    /// what is indexed, so a doc can only ever claim files that made it into
    /// the graph. Reading doc content is best-effort: an unreadable doc is
    /// skipped rather than failing the index.
    fn build_companion_docs(
        &self,
        project_root: &Path,
        all_nodes: &[Node],
    ) -> (Vec<Node>, Vec<Edge>) {
        let mut indexed_files: Vec<String> = Vec::new();
        let mut file_node_ids: HashMap<String, String> = HashMap::new();
        for node in all_nodes {
            if node.kind == NodeKind::File {
                file_node_ids.insert(node.file_path.clone(), node.id.clone());
            }
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for node in all_nodes {
            if seen.insert(node.file_path.as_str()) {
                indexed_files.push(node.file_path.clone());
            }
        }
        indexed_files.sort_unstable();

        let markdown_files: Vec<String> = indexed_files
            .iter()
            .filter(|p| {
                let ext = std::path::Path::new(p.as_str())
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                ext == "md" || ext == "markdown"
            })
            .cloned()
            .collect();
        if markdown_files.is_empty() {
            return (Vec::new(), Vec::new());
        }

        let read_doc = |relative: &str| -> Option<String> {
            std::fs::read_to_string(crate::docs::absolute_doc_path(project_root, relative)).ok()
        };
        let docs = crate::docs::discover_docs(
            &markdown_files,
            &indexed_files,
            &self.config.docs_dir,
            read_doc,
        );
        if docs.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut summaries: HashMap<String, String> = HashMap::new();
        for doc in &docs {
            if let Some(content) = read_doc(&doc.path) {
                if let Some(summary) = crate::docs::doc_summary(&content) {
                    summaries.insert(doc.path.clone(), summary);
                }
            }
        }
        crate::docs::build_doc_graph(&docs, &file_node_ids, &summaries)
    }

    /// Appends runtime skip-folder patterns to the exclude list.
    ///
    /// Each folder name is converted to a `folder/**` glob so that all
    /// files underneath it are excluded during scanning.
    pub fn add_skip_folders(&mut self, folders: &[String]) {
        for folder in folders {
            self.config.exclude.push(format!("{folder}/**"));
        }
    }

    /// Performs a full index: clears existing data, scans all Rust files,
    /// extracts nodes and edges, resolves references, and stores everything
    /// in the database.
    pub async fn index_all(&self) -> Result<IndexResult> {
        self.index_all_with_progress(|_, _, _| {}).await
    }

    /// Like `index_all()`, but calls `on_file(current, total, path)` before
    /// processing each file. Use this to drive a progress spinner with ETA in
    /// the CLI.
    pub async fn index_all_with_progress<F>(&self, on_file: F) -> Result<IndexResult>
    where
        F: Fn(usize, usize, &str),
    {
        self.index_all_with_progress_verbose(on_file, |_| {}).await
    }

    /// Like `index_all_with_progress()`, but also calls `on_verbose` after
    /// each phase completes with a diagnostic summary line.
    pub async fn index_all_with_progress_verbose<F, V>(
        &self,
        on_file: F,
        on_verbose: V,
    ) -> Result<IndexResult>
    where
        F: Fn(usize, usize, &str),
        V: Fn(&str),
    {
        let lock = try_acquire_sync_lock(&self.project_root)?;
        self.index_all_with_lock(on_file, on_verbose, lock).await
    }

    /// Keep recovery and indexing inside the same writer critical section.
    pub(super) async fn index_all_with_lock<F, V>(
        &self,
        on_file: F,
        on_verbose: V,
        _lock: SyncLockGuard,
    ) -> Result<IndexResult>
    where
        F: Fn(usize, usize, &str),
        V: Fn(&str),
    {
        debug_assert!(self.project_root.exists(), "project root does not exist");
        debug_assert!(
            self.project_root.is_dir(),
            "project root is not a directory"
        );
        // Fail loudly on a broken project.json (unknown language, bad glob)
        // instead of silently indexing without the manifest (#194).
        self.ensure_current_checkout()?;
        self.validate_manifest()?;
        let dispatch_revision = self.dispatch_revision();
        write_dirty_sentinel(&self.project_root, &self.dirty_database_name());
        let start = Instant::now();
        // Profiling (#754): phase spans keep the verbose timings above
        // unchanged; an early `?` return records the open phase as failed.
        let run_span = crate::profile::span(IndexPhase::Total);

        // 1. Enter bulk-load mode, then clear existing data. Order matters:
        // `begin_bulk_load` can fail while another process holds the table
        // lock, and clearing first would leave the project with an empty index
        // that the MCP server then keeps serving (#320).
        // Before the destructive step, not after: `clear()` empties the index
        // and a shutdown observed a moment later would leave nothing to serve
        // until the next sync. Leaving here costs the caller nothing (#450).
        crate::cancel::check("index")?;
        self.db.begin_bulk_load().await?;
        self.db.clear().await?;

        // 2. Scan for source files
        let phase_start = Instant::now();
        let scan_span = crate::profile::span(IndexPhase::Scan);
        let detection_before = crate::language_detection::statistics();
        let (files, skipped_extensions) = self.scan_files_diagnostics();
        event(Level::Debug, "index", "full_scan", || {
            serde_json::json!({
                "selected": files.len(),
                "unsupported": skipped_extensions.iter().map(|(_, count)| count).sum::<usize>(),
            })
        });
        let total = files.len();
        scan_span.finish();
        on_verbose(&format!(
            "scanned {} files in {:.1}s",
            total,
            phase_start.elapsed().as_secs_f64()
        ));
        report_skipped_extensions(&skipped_extensions, &on_verbose);

        // 3. Parallel extraction: read + parse + hash on all cores
        let project_root = self.project_root.clone();
        let registry = &self.registry;

        let phase_start = Instant::now();
        let extract_span = crate::profile::span(IndexPhase::Extract);
        crate::memstats::record("index:extract");
        let (files, artifact_files) = self.partition_artifacts(files, &self.artifact_extensions());
        if self.config.language_detection.enabled {
            let d = crate::language_detection::statistics() - detection_before;
            on_verbose(&format!("automatic language detection: {} examined, {} shebang, {} content, {} unsupported, {} cache hits, {:.3}ms (process-local counters)", d.examined, d.shebang, d.content, d.unsupported, d.cache_hits, d.micros as f64 / 1000.0));
        }
        let (extractions, _skipped) = extract_files_isolated(
            &project_root,
            registry,
            files.clone(),
            self.cpu_usage(),
            self.config.memory_usage,
        )?;
        // Extraction stops early on a shutdown, so a short result here means
        // abandoned work, not an empty project. Committing it would write a
        // partial graph that looks complete.
        crate::cancel::check("index")?;

        self.ensure_current_checkout()?;
        // 4. Collect all data
        let mut all_nodes = Vec::new();
        let mut all_edges = Vec::new();
        let mut all_unresolved = Vec::new();
        let mut file_records = Vec::new();
        let mut body_documents = Vec::new();
        let mut partly_indexed = Vec::new();
        let mut total_nodes = 0;

        let extraction_count = extractions.len();
        for (idx, (file_path, result, hash, size, mtime)) in extractions.into_iter().enumerate() {
            on_file(idx + 1, total, &file_path);
            note_partly_indexed(&file_path, &result, &mut partly_indexed);
            total_nodes += result.nodes.len();
            if let Ok(source) = sync::read_source_file(&project_root.join(&file_path)) {
                body_documents.extend(build_executable_body_documents(
                    &file_path,
                    &source,
                    &result.nodes,
                ));
            }
            file_records.push(FileRecord {
                path: file_path,
                content_hash: hash,
                size,
                modified_at: mtime,
                indexed_at: current_timestamp(),
                node_count: result.nodes.len() as u32,
                kind: FileKind::Code,
            });
            // Transfer ownership instead of retaining a second, deep-cloned
            // graph through resolution and database insertion.
            all_nodes.extend(result.nodes);
            all_edges.extend(result.edges);
            all_unresolved.extend(result.unresolved_refs);
        }

        extract_span.finish();
        log_partly_indexed(&partly_indexed);
        on_verbose(&format!(
            "extracted {} nodes, {} edges from {} files in {:.1}s",
            total_nodes,
            all_edges.len(),
            extraction_count,
            phase_start.elapsed().as_secs_f64()
        ));

        // 4b. Companion documentation (#154): map sidecar and docs-directory
        // Markdown onto the source files they describe, as `Doc` nodes with
        // `Documents` edges to the covered `File` nodes. Purely additive — a
        // project with no docs produces nothing here.
        let (doc_nodes, doc_edges) = self.build_companion_docs(&project_root, &all_nodes);
        let doc_count = doc_nodes.len();
        all_nodes.extend(doc_nodes);
        all_edges.extend(doc_edges);
        if doc_count > 0 {
            on_verbose(&format!("discovered {doc_count} companion doc(s)"));
        }

        // Make containment available to resolution before `Contains` edges are
        // denormalized into `nodes.parent_id` during the later DB insert.
        let mut parent_ids: HashMap<&str, &str> = HashMap::new();
        for edge in &all_edges {
            if edge.kind == EdgeKind::Contains {
                parent_ids
                    .entry(edge.target.as_str())
                    .or_insert(edge.source.as_str());
            }
        }
        for node in &mut all_nodes {
            if node.parent_id.is_none() {
                node.parent_id = parent_ids.get(node.id.as_str()).map(|id| (*id).to_string());
            }
        }

        // 5. Resolve references in-memory (parallel) before DB insert
        let phase_start = Instant::now();
        let resolve_span = crate::profile::span(IndexPhase::Resolve);
        crate::memstats::set_graph_nodes(all_nodes.len() as u64);
        // Last point before anything is written in the full-index path: the
        // inserts all happen after resolution, so leaving here still commits
        // nothing (#450). Resolution itself is a single whole-graph pass with
        // no safe interior seam, hence the check in front of it rather than
        // inside it.
        crate::cancel::check("index")?;
        let mut ambiguities = Vec::new();
        let rust_crates = self.load_rust_crates(&all_nodes);
        let rust_crates_fingerprint = rust_crates.fingerprint().to_string();
        if !all_unresolved.is_empty() {
            let mut pass_span = crate::profile::span(ResolvePhase::PassFullIndex);
            // #253: `from_nodes` borrows from `all_nodes` rather than
            // cloning it into its caches; the remaining peak here is
            // `all_nodes` itself (#306).
            let mut caches_span = crate::profile::span(ResolvePhase::BuildCaches);
            let resolver = ReferenceResolver::from_nodes(&all_nodes).with_rust_crates(rust_crates);
            caches_span.add_rows(all_nodes.len() as u64, 0);
            caches_span.finish();
            crate::memstats::record("index:resolve:build_caches");
            let mut match_span = crate::profile::span(ResolvePhase::Match);
            let resolution = self
                .cpu_usage()
                .run(|| resolver.resolve_all(&all_unresolved))?;
            let resolved_count = resolution.resolved.len() as u64;
            match_span.add_rows(all_unresolved.len() as u64, resolved_count);
            match_span.finish();
            crate::memstats::record("index:resolve:refs");
            // Ties are recorded rather than dropped, so a caller can pick the
            // intended target and `dead_code` can tell "referenced, target
            // unknown" from "uncalled" (#412).
            ambiguities = resolution.ambiguous;
            let mut edge_span = crate::profile::span(ResolvePhase::EdgeInsert);
            let resolved_edges = resolver.create_edges(&resolution.resolved);
            edge_span.add_rows(0, resolved_edges.len() as u64);
            edge_span.finish();
            all_edges.extend(resolved_edges);
            // Propagate call edges across build-config variants (Rust `#[cfg]`
            // twins, Go platform files) so an inactive-platform definition is
            // not seen as dead merely because the call bound to its sibling (#141).
            let mut variant_span = crate::profile::span(ResolvePhase::VariantPropagation);
            let variant_edges = crate::resolution::propagate_variant_edges(&all_nodes, &all_edges);
            variant_span.add_rows(0, variant_edges.len() as u64);
            variant_span.finish();
            all_edges.extend(variant_edges);
            pass_span.add_rows(all_unresolved.len() as u64, resolved_count);
            pass_span.finish();
        }
        crate::memstats::record("index:resolve:done");
        resolve_span.finish();
        on_verbose(&format!(
            "resolved {} references in {:.1}s",
            all_unresolved.len(),
            phase_start.elapsed().as_secs_f64()
        ));

        // 6. Sort by PK order + dedup edges
        all_nodes.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        // Keep the strongest resolution provenance and, if present, one
        // direct copy so the edge upsert can record both contributions.
        all_edges.sort_unstable_by(|a, b| {
            (
                &a.source,
                &a.target,
                a.kind.as_str(),
                &a.line,
                a.provenance_key(),
            )
                .cmp(&(
                    &b.source,
                    &b.target,
                    b.kind.as_str(),
                    &b.line,
                    b.provenance_key(),
                ))
        });
        let mut overlapping_edges = 0;
        all_edges.dedup_by(|a, b| {
            let same_edge = a.source == b.source
                && a.target == b.target
                && a.kind == b.kind
                && a.line == b.line;
            if same_edge && a.resolved_by.is_some() != b.resolved_by.is_some() {
                overlapping_edges += 1;
                return false;
            }
            same_edge
        });
        // Artifacts contribute a `files` row and nothing else — no nodes, no
        // edges, no body documents (#323).
        file_records.extend(self.artifact_file_records(&artifact_files)?);
        file_records.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let total_edges = all_edges.len() - overlapping_edges;

        // 7. Bulk-insert via prepared statements (zero SQL re-parsing)
        let phase_start = Instant::now();
        let write_span = crate::profile::span(IndexPhase::DbWrite);
        crate::memstats::record("index:insert");
        self.db.insert_nodes(&all_nodes).await?;
        self.db
            .insert_executable_body_documents(&body_documents)
            .await?;
        self.db.insert_edges(&all_edges).await?;
        self.db.upsert_files(&file_records).await?;
        // The clear already removed every old ambiguity. The new records can
        // be written once their callers and files exist.
        self.db.replace_ambiguous_calls(&[], &ambiguities).await?;

        // Durably record every raw unresolved reference extracted this pass —
        // not just the leftovers `resolve_all` couldn't bind. A full index
        // resolves cross-file refs in-memory in one shot and, until now, never
        // wrote them to the `unresolved_refs` table. That left a later
        // incremental `sync` with no record of e.g. "file A calls a symbol
        // defined in file B": when B is edited, `delete_nodes_by_file` cascades
        // away every edge touching B's (old) node ids — including inbound
        // edges from untouched files like A — and `sync`'s resolution step
        // only replays refs durably stored here, so A's call into B was
        // silently dropped forever (never in the table to retry). Persisting
        // the full set here lets `sync` re-resolve and recreate those edges
        // the next time it runs, keeping `sync` convergent with a full
        // reindex instead of monotonically losing cross-file call edges as
        // files get touched over time.
        if !all_unresolved.is_empty() {
            self.db.insert_unresolved_refs(&all_unresolved).await?;
        }

        write_span.finish();

        // 8. Restore indexes and normal durability
        let fts_span = crate::profile::span(IndexPhase::FtsMaintenance);
        self.db.end_bulk_load().await?;
        fts_span.finish();
        let edge_span = crate::profile::span(IndexPhase::EdgeBuild);
        self.db.rebuild_reopenings().await?;
        self.rebuild_rails_routes_best_effort(true).await;
        self.db.rebuild_trait_dispatch_callers().await?;
        edge_span.finish();
        on_verbose(&format!(
            "wrote to database in {:.1}s",
            phase_start.elapsed().as_secs_f64()
        ));

        let duration_ms = start.elapsed().as_millis() as u64;
        let commit_span = crate::profile::span(IndexPhase::Commit);
        let now_str = current_timestamp().to_string();
        self.db.set_metadata("last_full_sync_at", &now_str).await?;
        self.db
            .set_metadata(
                "language_detection",
                &format!(
                    "v2:{:?}:{:?}",
                    self.config.language_detection,
                    self.registry.supported_extensions()
                ),
            )
            .await?;
        self.db.set_metadata("last_sync_at", &now_str).await?;
        self.db
            .set_metadata("last_full_index_version", crate::host::version())
            .await?;
        self.touch_branch_synced();
        self.db
            .set_metadata("last_sync_duration_ms", &duration_ms.to_string())
            .await?;
        if self.registry.extractor_for_language("ruby").is_some() {
            self.db
                .set_metadata(RUBY_SINGLETON_KIND_METADATA, "1")
                .await?;
            self.db
                .set_metadata(RAILS_ROUTE_REFERENCES_METADATA, "1")
                .await?;
        }
        self.db
            .set_metadata(CPP_EXTRACTION_METADATA, CPP_EXTRACTION_REVISION)
            .await?;
        // A full index leaves no rows without call evidence, even for the
        // files it skipped.
        if self.registry.extractor_for_language("java").is_some() {
            self.db
                .set_metadata(JAVA_CALL_EVIDENCE_METADATA, JAVA_CALL_EVIDENCE_REVISION)
                .await?;
        }
        self.db
            .set_metadata(C_EXTRACTION_METADATA, C_EXTRACTION_REVISION)
            .await?;
        self.db
            .set_metadata(PYTHON_IMPORT_METADATA, PYTHON_IMPORT_REVISION)
            .await?;
        self.db
            .set_metadata(JS_EXTRACTION_METADATA, JS_EXTRACTION_REVISION)
            .await?;
        self.db
            .set_metadata(RUST_EXTRACTION_METADATA, RUST_EXTRACTION_REVISION)
            .await?;

        self.db
            .set_metadata("language_dispatch_revision", &dispatch_revision)
            .await?;
        self.db
            .set_metadata(RUST_CRATES_METADATA, &rust_crates_fingerprint)
            .await?;
        self.name_unnamed_index().await?;
        self.db
            .set_metadata(RESOLUTION_PENDING_METADATA, "0")
            .await?;
        self.db
            .set_metadata(crate::db::migrations::REBUILD_PENDING_METADATA, "0")
            .await?;
        commit_span.finish();
        if let Some(elapsed_us) = run_span.end(true) {
            crate::profile::record_run(true, total, elapsed_us, total_nodes + total_edges);
        }
        let result = IndexResult {
            file_count: extraction_count,
            node_count: total_nodes,
            edge_count: total_edges,
            duration_ms,
            skipped_extensions,
            partly_indexed,
        };
        debug_assert!(
            result.node_count >= result.file_count || result.file_count == 0,
            "fewer nodes than files is unexpected"
        );
        debug_assert!(
            result.duration_ms > 0 || result.file_count == 0,
            "non-empty index completed in zero milliseconds"
        );
        clear_dirty_sentinel(&self.project_root, &self.dirty_database_name());
        self.record_indexed_version();
        crate::memstats::record("index:done");
        Ok(result)
    }

    /// Records the running version as the one that produced the current index.
    ///
    /// Without this, a project indexed by the CLI keeps `last_indexed_version`
    /// empty, which `bump_kind` classifies as a major bump — so the MCP server
    /// forces a full reindex on the first tool call of every session (#320).
    ///
    /// Best-effort: failing to persist the marker must not fail an index that
    /// otherwise succeeded.
    fn record_indexed_version(&self) {
        let running = crate::host::version();
        match crate::config::load_config(&self.project_root) {
            Ok(mut config) if config.last_indexed_version != running => {
                config.last_indexed_version = running.to_string();
                if let Err(e) = crate::config::save_config(&self.project_root, &config) {
                    eprintln!("[tokensave] failed to record indexed version: {e}");
                }
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("[tokensave] failed to load config to record indexed version: {e}");
            }
        }
    }

    /// Records whether re-extracting (or removing, with no `new_nodes`) a Java
    /// file changed the declarations Java call resolution reads, or a Python
    /// file the imports that others go through. Must run before the file's
    /// stored nodes are deleted.
    async fn touch_java_surface(
        &self,
        touched: &mut TouchedSet,
        path: &str,
        new_nodes: &[Node],
    ) -> Result<()> {
        if crate::extraction::java_calls::is_java_path(path) {
            let old = self.db.java_surface_by_file(path).await?;
            touched.touch_java_surface(&old, &crate::extraction::java_calls::surface(new_nodes));
        }
        if is_python_source(path) {
            let old = self.db.python_import_surface_by_file(path).await?;
            let imports = new_nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Use)
                .filter_map(|node| node.signature.as_deref());
            let new = crate::resolution::import_surface(!new_nodes.is_empty(), imports);
            touched.touch_python_surface(path, &old, &new);
        }
        Ok(())
    }

    /// Performs an incremental sync: detects changed, new, and removed files
    /// and re-indexes only those that need updating.
    pub async fn sync(&self) -> Result<SyncResult> {
        self.sync_with_progress(|_, _, _| {}).await
    }

    /// Like `sync()`, but calls `on_progress` for spinner updates.
    /// Equivalent to `sync_with_progress_verbose(on_progress, |_| {})`.
    pub async fn sync_with_progress<F>(&self, on_progress: F) -> Result<SyncResult>
    where
        F: Fn(usize, usize, &str),
    {
        self.sync_with_progress_verbose(on_progress, |_| {}).await
    }

    /// Sync only the specified files if they are stale, then recheck.
    ///
    /// Returns `Ok(false)` if all files are now in sync after the call.
    /// Returns `Ok(true)` if files are still stale after sync (either sync
    /// didn't update these specific files, or sync failed to acquire lock).
    /// Returns `Err` on sync failure.
    pub async fn sync_if_stale(&self, stale_files: &[String]) -> Result<bool> {
        if self.dispatch_changed().await? {
            self.sync().await?;
            return Ok(false);
        }
        if self.resolution_pending().await? {
            let Ok(lock) = try_acquire_sync_lock(&self.project_root) else {
                return Ok(true);
            };
            self.sync_with_lock(lock, |_, _, _| {}, |_| {}, false)
                .await?;
            return Ok(false);
        }
        if stale_files.is_empty() {
            return Ok(false);
        }
        // Normalize once at the entry; downstream helpers can rely on
        // forward-slash form matching the walker's canonical path
        // (defends against #87 — Windows duplicate-row corruption).
        let stale_files = normalize_rel_paths(stale_files);

        let still_stale_before = self.check_file_staleness(&stale_files).await;
        if still_stale_before.is_empty() {
            return Ok(false);
        }

        let Ok(lock) = try_acquire_sync_lock(&self.project_root) else {
            return Ok(true);
        };

        // Only the files that need work: a fresh path or one no sync
        // indexes (an excluded or unsupported file) must not get a row.
        let result = self.sync_single_files(&still_stale_before).await;
        drop(lock);

        match result {
            Ok(()) => {
                let still_stale_after = self.check_file_staleness(&stale_files).await;
                Ok(!still_stale_after.is_empty())
            }
            Err(_) => Ok(true),
        }
    }

    /// Like `sync_if_stale` but treats lock contention as success.
    ///
    /// Use this from the MCP server's connect-time catch-up and its per-call
    /// staleness check, when another MCP (or any peer process) already holds
    /// the project sync lock. If the peer holds the lock, wait (bounded) for
    /// it to release so the DB is fresh by the time the caller refreshes its
    /// view; if the peer covered our files, return without doing extra work,
    /// otherwise sync ourselves.
    /// How many unresolved references to resolve at a time (#482).
    ///
    /// The whole table used to be materialised: 189,446 records and +74.6 MiB
    /// on this repository, on every sync. 25,000 keeps that page under ~10 MiB
    /// while making the paging overhead — one indexed query per page — a
    /// rounding error against resolving the batch.
    const RESOLVE_BATCH: usize = 25_000;

    /// Indexed selection pays off when only a small portion of the path/name
    /// inventory needs inspection. Complex invalidation paths are included
    /// whole, and broad passes retain the sequential row-id scan.
    async fn affected_reference_filter(
        &self,
        touched: &TouchedSet,
    ) -> Result<Option<(String, String)>> {
        const MAX_TOUCHED_NAMES: usize = 256;
        const MAX_SELECTED_FILES: usize = 32;
        if touched.name_count() > MAX_TOUCHED_NAMES || touched.files().len() > MAX_SELECTED_FILES {
            return Ok(None);
        }

        let paths = self.db.unresolved_reference_paths().await?;
        let candidates: Vec<_> = paths
            .iter()
            .filter(|path| touched.files().contains(*path) || touched.needs_file_candidates(path))
            .collect();
        if candidates.len() > MAX_SELECTED_FILES || candidates.len() == paths.len() {
            return Ok(None);
        }

        let files = serde_json::to_string(&candidates)?;
        let names = serde_json::to_string(&touched.reference_keys())?;
        Ok(Some((files, names)))
    }

    /// Resolve every unresolved reference, a page at a time (#482).
    ///
    /// The resolver's name index is built once and stays global; only the
    /// input is paged. That is what makes this safe where chunking the *node*
    /// slice is not — each reference resolves independently, so a page cannot
    /// lose a target the way a chunked index would.
    ///
    /// What still accumulates is small and bounded by the *answers* rather than
    /// the questions: on this repository 28,849 resolved and 11,713 ambiguity
    /// records, against 189,446 inputs. The Go selector suppression runs once
    /// over the accumulated set, since nothing guarantees a selector and its
    /// bare-name sibling land in the same page.
    ///
    /// `incremental` narrows the pass to the references `touched` says this
    /// sync could have changed; without it every reference is re-attempted.
    async fn resolve_all_streamed(
        &self,
        resolver: &ReferenceResolver<'_>,
        touched: &TouchedSet,
        incremental: bool,
    ) -> Result<StreamedResolution> {
        let stale_sites = if incremental {
            self.clear_stale_gdscript_sites(touched).await?
        } else {
            HashSet::new()
        };
        let filter = if incremental && stale_sites.is_empty() {
            self.affected_reference_filter(touched).await?
        } else {
            None
        };
        let touched = incremental.then_some(touched);
        let mut cursor = 0i64;
        let mut resolved: Vec<ResolvedRef> = Vec::new();
        let mut ambiguous: Vec<AmbiguousCall> = Vec::new();
        let mut total = if filter.is_some() {
            self.db.count_unresolved_refs().await?
        } else {
            0
        };
        let mut attempted = 0usize;
        let mut attempted_refs: Vec<AmbiguityRefKey> = Vec::new();

        loop {
            let mut fetch_span = crate::profile::span(ResolvePhase::RefFetch);
            let page = if let Some((files, names)) = &filter {
                self.db
                    .get_affected_unresolved_refs_after(cursor, Self::RESOLVE_BATCH, files, names)
                    .await?
            } else {
                self.db
                    .get_raw_unresolved_refs_after(cursor, Self::RESOLVE_BATCH)
                    .await?
            };
            fetch_span.add_rows(page.len() as u64, 0);
            fetch_span.finish();
            let Some((last_id, _)) = page.last() else {
                break;
            };
            cursor = *last_id;
            let mut refs: Vec<UnresolvedRef> = page.into_iter().map(|(_, r)| r).collect();
            if filter.is_none() {
                total += refs.len();
            }
            let mut filter_span = touched.map(|_| {
                let mut span = crate::profile::span(ResolvePhase::RefFilter);
                span.add_rows(refs.len() as u64, 0);
                span
            });
            // Incremental invalidation (#484): drop the references this sync
            // provably cannot have changed the answer for. Their edges are
            // already in the table and their ambiguity records already written,
            // so re-deriving them produces byte-identical rows at full cost.
            if let Some(touched) = touched {
                refs.retain(|uref| {
                    touched.needs_resolve(&uref.file_path, &uref.reference_name)
                        || (!stale_sites.is_empty()
                            && uref.reference_kind == EdgeKind::Calls
                            && stale_sites.contains(&(
                                uref.from_node_id.clone(),
                                uref.line,
                                crate::resolution::simple_ref_name(&uref.reference_name)
                                    .to_string(),
                            )))
                });
            }
            if refs.is_empty() {
                if let Some(span) = filter_span.take() {
                    span.finish();
                }
                continue;
            }
            // A re-attempted reference's cleanup deletes by site, so every
            // reference recorded at the same (caller, line) must re-resolve
            // with it — a same-named sibling can hold a different target whose
            // edge would otherwise be deleted and never rewritten (#630).
            // Same pairing as the GDScript site path above (#597).
            if touched.is_some() {
                let mut sites: Vec<(String, u32)> = refs
                    .iter()
                    .map(|r| (r.from_node_id.clone(), r.line))
                    .collect();
                sites.sort_unstable();
                sites.dedup();
                let members = self.db.get_raw_unresolved_refs_at_sites(&sites).await?;
                append_missing_site_refs(&mut refs, members);
            }
            if let Some(mut span) = filter_span.take() {
                span.add_rows(0, refs.len() as u64);
                span.finish();
            }
            attempted += refs.len();
            crate::cancel::check("resolve")?;
            if touched.is_some() {
                attempted_refs.extend(refs.iter().map(AmbiguityRefKey::from));
                let mut invalidate_span = crate::profile::span(ResolvePhase::Invalidate);
                let (keys, deleted) = self
                    .db
                    .delete_resolved_edges_for_refs_counted(&refs)
                    .await?;
                invalidate_span.add_rows(keys, deleted);
                invalidate_span.finish();
            }
            let mut match_span = crate::profile::span(ResolvePhase::Match);
            let (batch_resolved, batch_ambiguous) =
                self.cpu_usage().run(|| resolver.resolve_batch(&refs))?;
            match_span.add_rows(refs.len() as u64, batch_resolved.len() as u64);
            match_span.finish();
            resolved.extend(batch_resolved);
            ambiguous.extend(batch_ambiguous);
        }

        let mut finalize_span = crate::profile::span(ResolvePhase::Finalize);
        resolver.finalize_ambiguous(&resolved, &mut ambiguous);
        resolver.finalize_resolved(&mut resolved);
        finalize_span.add_rows(resolved.len() as u64, ambiguous.len() as u64);
        finalize_span.finish();
        Ok(StreamedResolution {
            resolved,
            ambiguous,
            total,
            attempted,
            attempted_refs,
        })
    }

    /// Clears the `calls` edges of `GDScript` typed-receiver call sites whose
    /// answer this sync may have changed while their file stayed put, and
    /// returns those sites (#597).
    ///
    /// A typed edge depends on declarations in other files: a member's
    /// `: Type`, a method's `-> Type`, a class's `extends`. When one changes,
    /// the touched set re-attempts the typed ref, but its caller's file was
    /// not re-extracted, so the edge it wrote last time is still in the table
    /// and would survive a re-attempt that no longer finds it. Edges carry no
    /// column, so a site is (caller, line, bare callee name): every edge such
    /// a site could have produced is deleted here, and the caller re-attempts
    /// every reference at the site — the typed ref, its receiver-qualified
    /// sibling, and any other same-named call on that line — so the table
    /// ends up exactly as a full index would leave it.
    ///
    /// A file this sync re-extracted is skipped: re-extraction already
    /// dropped its edges along with its nodes.
    async fn clear_stale_gdscript_sites(
        &self,
        touched: &TouchedSet,
    ) -> Result<HashSet<(String, u32, String)>> {
        let sites: HashSet<(String, u32, String)> = self
            .db
            .get_gdscript_typed_refs()
            .await?
            .into_iter()
            .filter(|uref| !touched.files().contains(&uref.file_path))
            .filter(|uref| touched.needs_resolve(&uref.file_path, &uref.reference_name))
            .map(|uref| {
                let name = crate::resolution::simple_ref_name(&uref.reference_name).to_string();
                (uref.from_node_id, uref.line, name)
            })
            .collect();
        let list: Vec<(String, u32, String)> = sites.iter().cloned().collect();
        let mut span = (!list.is_empty()).then(|| crate::profile::span(ResolvePhase::Invalidate));
        let deleted = self.db.delete_call_edges_at_sites_counted(&list).await?;
        if let Some(mut span) = span.take() {
            span.add_rows(list.len() as u64, deleted);
            span.finish();
        }
        Ok(sites)
    }

    async fn persist_sync_resolution(
        &self,
        resolver: &ReferenceResolver<'_>,
        resolution: &StreamedResolution,
        incremental: bool,
    ) -> Result<()> {
        let edges = resolver.create_edges(&resolution.resolved);
        if !incremental {
            return self
                .db
                .replace_full_resolution(&edges, &resolution.ambiguous)
                .await;
        }

        // Incremental passes refresh only the references they re-attempted.
        let mut ambiguity_span = crate::profile::span(ResolvePhase::AmbiguityWrite);
        self.db
            .replace_ambiguous_calls_for_refs(&resolution.attempted_refs, &resolution.ambiguous)
            .await?;
        ambiguity_span.add_rows(0, resolution.ambiguous.len() as u64);
        ambiguity_span.finish();

        let mut edge_span = crate::profile::span(ResolvePhase::EdgeInsert);
        if !edges.is_empty() {
            self.db.insert_edges(&edges).await?;
        }
        edge_span.add_rows(0, edges.len() as u64);
        edge_span.finish();
        if !edges.is_empty() {
            let mut variant_span = crate::profile::span(ResolvePhase::VariantPropagation);
            let variant_edges = self.propagate_variant_edges_bounded().await;
            crate::memstats::record("sync:variants");
            if !variant_edges.is_empty() {
                self.db.insert_edges(&variant_edges).await?;
            }
            variant_span.add_rows(0, variant_edges.len() as u64);
            variant_span.finish();
        }
        Ok(())
    }

    /// File hashes can be committed before reference resolution publishes.
    /// A retry must resolve those references even when every hash is current.
    async fn resolution_pending(&self) -> Result<bool> {
        Ok(self
            .db
            .get_metadata(RESOLUTION_PENDING_METADATA)
            .await?
            .as_deref()
            == Some("1"))
    }

    fn load_rust_crates(&self, nodes: &[Node]) -> RustCrates {
        let files = nodes.iter().filter(|node| node.kind == NodeKind::File);
        RustCrates::load(
            &self.project_root,
            files.map(|node| node.file_path.as_str()),
        )
    }

    /// Whether the references in the index were resolved with other Rust
    /// packages or dependencies, or before they were taken into account.
    async fn rust_crates_changed(&self, rust_crates: &RustCrates) -> Result<bool> {
        let stored = self.db.get_metadata(RUST_CRATES_METADATA).await?;
        Ok(stored.unwrap_or_default() != rust_crates.fingerprint())
    }

    /// Re-propagate build-variant call edges without a whole-graph load (#481).
    ///
    /// The old shape loaded every `annotates` and `calls` edge — and did it
    /// while the resolver's node slice was still alive, so two graph-sized
    /// allocations were resident at once and the sync's peak RSS landed here.
    /// On this repository that was 12.9 MiB and the run's high-water mark, to
    /// emit **zero** edges: the grouping keeps 3 groups out of 19,331 nodes,
    /// and a call has to point into one of them to propagate at all.
    ///
    /// The output set is small by construction, so ask SQL for it. Two bounded
    /// queries — the variant groups, then only the `calls` edges targeting a
    /// member — feed the same emitter the whole-graph path uses, so behaviour
    /// is unchanged. The common case, no multi-member group, returns before
    /// touching the edges table at all.
    ///
    /// Best-effort: a query failure yields no propagated edges rather than
    /// failing the sync, matching the `unwrap_or_default()` this replaces.
    async fn propagate_variant_edges_bounded(&self) -> Vec<Edge> {
        let rust = self.db.variant_group_candidates().await.unwrap_or_default();
        let go = self.db.go_variant_candidates().await.unwrap_or_default();
        let groups = crate::resolution::variant_groups_from_candidates(&rust, &go);
        if groups.is_empty() {
            return Vec::new();
        }
        let members: Vec<String> = groups
            .values()
            .flatten()
            .map(|id| (*id).to_string())
            .collect();
        let edges = self.db.calls_edges_into(&members).await.unwrap_or_default();
        crate::resolution::emit_variant_edges(&groups, &edges)
    }

    /// Sync stale files (or the whole index after an extractor dispatch
    /// change) without reporting progress. A live peer's sync lock is waited
    /// out for a bounded time; if it is still held, the call returns `Ok`
    /// without refreshing. Genuine lock failures are returned as errors.
    pub async fn sync_if_stale_silent(&self, stale_files: &[String]) -> Result<()> {
        self.refresh_if_stale_bounded(stale_files, SyncLockWaitPolicy::default())
            .await
            .map(|_| ())
    }

    /// [`Self::sync_if_stale_silent`] with explicit wait bounds, reporting
    /// whether the refresh happened or the wait timed out (#1123).
    pub(crate) async fn refresh_if_stale_bounded(
        &self,
        stale_files: &[String],
        policy: SyncLockWaitPolicy,
    ) -> Result<RefreshOutcome> {
        if self.dispatch_changed().await? || self.resolution_pending().await? {
            return match acquire_sync_lock_bounded(&self.project_root, policy).await? {
                SyncLockWait::TimedOut { holder_pid } => {
                    Ok(RefreshOutcome::LockTimedOut { holder_pid })
                }
                SyncLockWait::Acquired { guard, .. } => {
                    // A peer may have refreshed the index while we waited.
                    if !self.dispatch_changed().await? && !self.resolution_pending().await? {
                        return Ok(RefreshOutcome::PeerRefreshed);
                    }
                    self.sync_with_lock(guard, |_, _, _| {}, |_| {}, true)
                        .await?;
                    Ok(RefreshOutcome::Refreshed)
                }
            };
        }
        if stale_files.is_empty() {
            return Ok(RefreshOutcome::Refreshed);
        }
        // Normalize once at the entry — see `sync_if_stale` and #87.
        let stale_files = normalize_rel_paths(stale_files);

        let still_stale_before = self.check_file_staleness(&stale_files).await;
        if still_stale_before.is_empty() {
            return Ok(RefreshOutcome::Refreshed);
        }

        // If a peer is syncing, wait for it to release the lock so the caller
        // (e.g. the MCP server's refresh hook) sees the post-sync DB state —
        // returning early would leave the caller refreshing against pre-sync
        // data and silently drop the update.
        let lock = match acquire_sync_lock_bounded(&self.project_root, policy).await? {
            SyncLockWait::TimedOut { holder_pid } => {
                return Ok(RefreshOutcome::LockTimedOut { holder_pid })
            }
            SyncLockWait::Acquired { guard, contended } => {
                // If the peer covered our files, the DB is fresh.
                if contended && self.check_file_staleness(&stale_files).await.is_empty() {
                    return Ok(RefreshOutcome::PeerRefreshed);
                }
                guard
            }
        };

        // Only the files that need work: a fresh path or one no sync
        // indexes (an excluded or unsupported file) must not get a row.
        let _ = self.sync_single_files(&still_stale_before).await;
        drop(lock);
        Ok(RefreshOutcome::Refreshed)
    }

    /// Whether the project-relative `path` lies below a nested Git checkout that
    /// is inside the project. The scan does not enter such a directory (#865).
    pub(super) fn is_below_nested_checkout(&self, path: &str) -> bool {
        if Path::new(path).is_absolute() {
            return false;
        }
        let mut dir = self.project_root.clone();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                // The last part is the file name.
                break;
            }
            dir.push(part);
            if crate::config::is_nested_checkout_root(&dir) {
                return true;
            }
        }
        false
    }

    /// Whether ignore rules leave the existing file at `path` in the index: a
    /// default-excluded artifact must be tracked by Git, and any other file
    /// must be admitted by the ignore files or a force-include glob.
    pub(super) fn rules_admit_existing_file(
        &self,
        prune: &mut Option<ScanDirPrune>,
        ignore: &mut super::WatchIgnore,
        path: &str,
        absolute: &Path,
    ) -> bool {
        if self.uses_tracked_artifact_policy(path) {
            let prune = prune.get_or_insert_with(|| ScanDirPrune::new(self));
            self.is_tracked_artifact_in_scope(prune, ignore, path, absolute)
        } else {
            self.gitignore_admits_file(path, absolute, ignore)
        }
    }

    /// Index/reexamine the given file paths, updating their graph nodes and edges.
    /// This is a focused, single-shot operation used by `sync_if_stale`.
    pub(crate) async fn sync_single_files(&self, file_paths: &[String]) -> Result<()> {
        use crate::sync as sync_mod;

        self.ensure_current_checkout()?;
        let retry_resolution = self.resolution_pending().await?;
        // This path mutates the graph like a full sync, so it gets the same
        // crash contract: the sentinel is cleared only on the single success
        // exit below, and an interrupted pass is recovered on the next open
        // instead of silently losing resolver edges (#630, #450).
        write_dirty_sentinel(&self.project_root, &self.dirty_database_name());
        let start = Instant::now();
        let project_root = &self.project_root;
        let registry = &self.registry;

        // Defence-in-depth: even though the public `sync_if_stale[_silent]`
        // entry points already normalize, this is the single chokepoint
        // where paths get written to the DB — so we normalize again here
        // in case a future internal caller skips the wrappers. The DB's
        // canonical form is forward-slash (#87).
        let file_paths = normalize_rel_paths(file_paths);
        let mark_resolution_pending = !file_paths.is_empty() || retry_resolution;
        if mark_resolution_pending && !retry_resolution {
            self.db
                .set_metadata(RESOLUTION_PENDING_METADATA, "1")
                .await?;
        }
        let mut ruby_changed = file_paths.iter().any(|path| is_ruby_source(path));
        let mut reopening_changed = file_paths.iter().any(|path| is_reopening_source(path));
        // A header changes the reopening table when it declared Objective-C
        // class parts before this sync (read before its rows are deleted)
        // or declares them after it (checked on extraction below).
        for path in file_paths.iter().filter(|path| is_c_header(path)) {
            if reopening_changed {
                break;
            }
            reopening_changed |= self.db.file_declares_objc_parts(path).await?;
        }

        // Files deleted from disk produce no extraction, so the replace-on-
        // reindex path below would never drop their rows — prune them here,
        // mirroring the removal branch of the full sync (#108).
        let mut touched = TouchedSet::new();
        let mut existing: Vec<String> = Vec::with_capacity(file_paths.len());
        let mut tracked_prune = None;
        let mut gitignore_cache = super::WatchIgnore::default();
        for path in file_paths {
            let absolute = project_root.join(&path);
            // A file below a nested Git checkout is outside the scan (#865), as
            // is one the ignore rules now exclude. Its row is from an earlier
            // index, so it takes the removal branch.
            if absolute.exists()
                && !self.is_below_nested_checkout(&path)
                && self.rules_admit_existing_file(
                    &mut tracked_prune,
                    &mut gitignore_cache,
                    &path,
                    &absolute,
                )
            {
                // A previously detected source can become unsupported. Targeted
                // MCP refreshes must remove its old symbols as full sync does.
                if self.config.language_detection.enabled
                    && crate::project_manifest::resolve_extractor(registry, project_root, &path)
                        .is_none()
                    && (!std::fs::metadata(&absolute)
                        .is_ok_and(|m| m.len() <= self.config.max_file_size)
                        || crate::language_detection::detect_file(
                            registry,
                            &absolute,
                            self.config.language_detection,
                        )
                        .is_none())
                    && !self.artifact_extensions().iter().any(|ext| {
                        absolute.extension().and_then(|s| s.to_str()) == Some(ext.as_str())
                    })
                {
                    touched.touch_file(&path);
                    touched.touch_nodes(&self.db.touched_nodes_by_file(&path).await?);
                    self.touch_java_surface(&mut touched, &path, &[]).await?;
                    self.db.delete_file(&path).await?;
                    continue;
                }
                existing.push(path);
            } else {
                // Mirror the removal branch of the full sync, so references
                // that resolved through the removed declarations are retried.
                touched.touch_file(&path);
                let old = self.db.touched_nodes_by_file(&path).await?;
                if is_ruby_template(&path) {
                    ruby_changed |= template_changes_reopenings(&path, &old, &[]);
                }
                touched.touch_nodes(&old);
                self.touch_java_surface(&mut touched, &path, &[]).await?;
                self.db.delete_file(&path).await?;
            }
        }
        let (file_paths, artifacts) = if self.config.language_detection.enabled {
            self.partition_artifacts(existing, &self.artifact_extensions())
        } else {
            (existing, Vec::new())
        };
        for record in self.artifact_file_records(&artifacts)? {
            touched.touch_file(&record.path);
            touched.touch_nodes(&self.db.touched_nodes_by_file(&record.path).await?);
            self.touch_java_surface(&mut touched, &record.path, &[])
                .await?;
            self.db.delete_file(&record.path).await?;
            self.db.upsert_file(&record).await?;
        }

        // Read and hash the files
        let mut hash_map: HashMap<String, String> = HashMap::new();
        let mut stat_map: HashMap<String, (i64, u64)> = HashMap::new();

        for path in &file_paths {
            let abs_path = project_root.join(path);
            if let Some((mtime, size)) = sync_mod::file_stat(&abs_path) {
                stat_map.insert(path.clone(), (mtime, size));
            }
            if let Ok(source) = sync_mod::read_source_file(&abs_path) {
                let hash = sync_mod::content_hash(&source);
                hash_map.insert(path.clone(), hash);
            }
        }

        // Extract graph data from the files in parallel (subprocess-isolated)
        let _ = stat_map; // worker re-stats internally; map kept for potential future use
        crate::memstats::record("sync:extract");
        let (sync_extractions, _skipped_extractions) = extract_files_isolated(
            project_root,
            registry,
            file_paths.clone(),
            self.cpu_usage(),
            self.config.memory_usage,
        )?;

        self.ensure_current_checkout()?;
        // Phase 1: insert all nodes (and metadata) so cross-file edges
        // can reference them. Edges are queued for phase 2 (#58).
        let mut queued_edges: Vec<Edge> = Vec::new();
        let mut file_records = Vec::new();
        let mut body_documents = Vec::new();
        // Which files and names this sync touched, so resolution can skip the
        // references it provably cannot have changed (#484). The deleted half
        // has to be read before `delete_nodes_by_file` removes the rows.
        let mut partly_indexed = Vec::new();
        for (file_path, result, hash, size, mtime) in sync_extractions {
            note_partly_indexed(&file_path, &result, &mut partly_indexed);
            touched.touch_file(&file_path);
            let old_nodes = self.db.touched_nodes_by_file(&file_path).await?;
            ruby_changed |= template_changes_reopenings(&file_path, &old_nodes, &result.nodes);
            reopening_changed |= is_c_header(&file_path) && declares_objc_parts(&result.nodes);
            touched.touch_nodes(&old_nodes);
            touched.touch_nodes(&node_touch_records(&result.nodes));
            self.touch_java_surface(&mut touched, &file_path, &result.nodes)
                .await?;
            self.db.delete_nodes_except_bodies(&file_path).await?;
            self.db.insert_nodes(&result.nodes).await?;
            if let Ok(source) = sync::read_source_file(&project_root.join(&file_path)) {
                body_documents.extend(build_executable_body_documents(
                    &file_path,
                    &source,
                    &result.nodes,
                ));
            }
            queued_edges.extend(result.edges);
            if !result.unresolved_refs.is_empty() {
                self.db
                    .insert_unresolved_refs(&result.unresolved_refs)
                    .await?;
            }

            file_records.push(FileRecord {
                path: file_path,
                content_hash: hash,
                size,
                modified_at: mtime,
                indexed_at: current_timestamp(),
                node_count: result.nodes.len() as u32,
                kind: FileKind::Code,
            });
        }
        log_partly_indexed(&partly_indexed);
        let extracted: Vec<&str> = file_records.iter().map(|file| file.path.as_str()).collect();
        self.db
            .replace_executable_body_documents(&extracted, &body_documents)
            .await?;

        // Phase 2: insert all queued edges now that every node is present.
        // The conditional INSERT in `insert_edges` silently skips edges
        // whose endpoints are truly missing (e.g. unindexed files).
        if !queued_edges.is_empty() {
            self.db.insert_edges(&queued_edges).await?;
        }
        // A retry can trust the hash only after the extracted graph is written.
        for record in &file_records {
            self.db.upsert_file(record).await?;
        }

        crate::cancel::check_partial("sync")?;

        // Resolve references for any new/changed unresolved refs
        if retry_resolution || !file_paths.is_empty() || touched.name_count() > 0 {
            // #253: `from_nodes` borrows rather than clones. #306: the load
            // drops `docstring` and `signature`, which resolution never
            // reads and which are unbounded TEXT — a const's whole
            // initializer lives in `signature` (43 KB for one node in
            // #362). The remaining peak is the node count itself: the
            // resolver borrows from this slice for its whole life and needs
            // a global name index, so the pass cannot be chunked without a
            // redesign.
            // Samples are taken after the work they name; see the sibling
            // site for why that matters (#409).
            let all_nodes = self.db.get_all_nodes_for_resolution().await?;
            crate::memstats::set_graph_nodes(all_nodes.len() as u64);
            crate::memstats::record("sync:resolve:load_nodes");
            let rust_crates = self.load_rust_crates(&all_nodes);
            let rust_crates_changed = self.rust_crates_changed(&rust_crates).await?;
            let rust_crates_fingerprint = rust_crates.fingerprint().to_string();
            touched.follow_python_imports(&all_nodes);
            let resolver = ReferenceResolver::from_nodes(&all_nodes).with_rust_crates(rust_crates);
            touched.follow_js_reexports(&resolver);
            crate::memstats::record("sync:resolve:build_caches");
            // Paged rather than materialised (#482), and narrowed to the
            // references this sync could have changed (#484).
            let incremental =
                !retry_resolution && !rust_crates_changed && incremental_resolution_enabled();
            let resolution = self
                .resolve_all_streamed(&resolver, &touched, incremental)
                .await?;
            crate::memstats::record("sync:resolve:refs");
            if !incremental || resolution.attempted > 0 {
                self.persist_sync_resolution(&resolver, &resolution, incremental)
                    .await?;
            }
            if rust_crates_changed {
                self.db
                    .set_metadata(RUST_CRATES_METADATA, &rust_crates_fingerprint)
                    .await?;
            }
        }

        if retry_resolution || ruby_changed || reopening_changed {
            self.db.rebuild_reopenings().await?;
        }
        self.rebuild_rails_routes_best_effort(retry_resolution || ruby_changed)
            .await;
        self.db.rebuild_trait_dispatch_callers().await?;
        self.db
            .set_metadata("last_sync_at", &current_timestamp().to_string())
            .await?;
        self.touch_branch_synced();
        self.db
            .set_metadata(
                "last_sync_duration_ms",
                &start.elapsed().as_millis().to_string(),
            )
            .await?;

        if mark_resolution_pending {
            self.db
                .set_metadata(RESOLUTION_PENDING_METADATA, "0")
                .await?;
        }
        clear_dirty_sentinel(&self.project_root, &self.dirty_database_name());
        crate::memstats::record("sync:done");
        Ok(())
    }

    /// Like `sync()`, but calls `on_progress` with a description and the
    /// current step for each phase of work, and `on_verbose` after each phase
    /// completes with a diagnostic summary line (count + timing).
    ///
    /// The progress callback receives `(current_file_index, total_files, message)`
    /// where `current_file_index` and `total_files` are zero during non-file phases
    /// (scanning, hashing, detecting, resolving) and populated during the
    /// per-file syncing phase.
    pub async fn sync_with_progress_verbose<F, V>(
        &self,
        on_progress: F,
        on_verbose: V,
    ) -> Result<SyncResult>
    where
        F: Fn(usize, usize, &str),
        V: Fn(&str),
    {
        self.sync_with_progress_internal(on_progress, on_verbose, false)
            .await
    }

    /// Checkout transitions must compare content even when Git restores the
    /// same timestamp and size. Extraction remains limited to changed files.
    /// Fails at once on a live sync lock; the MCP runtime uses
    /// [`Self::sync_branch_context_bounded`].
    #[cfg(test)]
    pub(crate) async fn sync_branch_context(&self) -> Result<SyncResult> {
        self.sync_with_progress_internal(|_, _, _| {}, |_| {}, true)
            .await
    }

    /// Branch-transition sync that waits (bounded) for a live peer's sync lock
    /// instead of failing on it (#1123).
    ///
    /// When a peer held the lock and synced this database meanwhile, the
    /// transition is not repeated unless files are still stale or extractor
    /// dispatch still differs. The peer's sync detects changes by timestamp
    /// and size, which a Git checkout updates for every file it rewrites.
    pub(crate) async fn sync_branch_context_bounded(
        &self,
        policy: SyncLockWaitPolicy,
    ) -> Result<RefreshOutcome> {
        let synced_before = self.last_sync_timestamp().await;
        let (guard, contended) = match acquire_sync_lock_bounded(&self.project_root, policy).await?
        {
            SyncLockWait::Acquired { guard, contended } => (guard, contended),
            SyncLockWait::TimedOut { holder_pid } => {
                return Ok(RefreshOutcome::LockTimedOut { holder_pid })
            }
        };
        if contended
            && self.last_sync_timestamp().await != synced_before
            && !self.dispatch_changed().await?
            && matches!(
                self.find_stale_files_bounded().await,
                AutoSyncScope::Sync(ref stale) if stale.is_empty()
            )
        {
            return Ok(RefreshOutcome::PeerRefreshed);
        }
        self.sync_with_lock(guard, |_, _, _| {}, |_| {}, true)
            .await?;
        Ok(RefreshOutcome::Refreshed)
    }

    async fn sync_with_progress_internal<F, V>(
        &self,
        on_progress: F,
        on_verbose: V,
        branch_transition: bool,
    ) -> Result<SyncResult>
    where
        F: Fn(usize, usize, &str),
        V: Fn(&str),
    {
        let lock = try_acquire_sync_lock(&self.project_root)?;
        self.sync_with_lock(lock, on_progress, on_verbose, branch_transition)
            .await
    }

    /// The sync body. `_lock` is the caller's sync lock, held until return.
    pub(super) async fn sync_with_lock<F, V>(
        &self,
        _lock: SyncLockGuard,
        on_progress: F,
        on_verbose: V,
        branch_transition: bool,
    ) -> Result<SyncResult>
    where
        F: Fn(usize, usize, &str),
        V: Fn(&str),
    {
        debug_assert!(
            self.project_root.exists(),
            "sync: project root does not exist"
        );
        debug_assert!(
            self.project_root.is_dir(),
            "sync: project root is not a directory"
        );
        self.ensure_current_checkout()?;
        self.validate_manifest()?;
        let dispatch_revision = self.dispatch_revision();
        let resolution_pending = self.resolution_pending().await?;
        write_dirty_sentinel(&self.project_root, &self.dirty_database_name());
        let start = Instant::now();
        // Profiling (#754): see `index_all_with_progress_verbose`.
        let run_span = crate::profile::span(SyncPhase::Total);

        crate::cancel::check("sync")?;
        on_progress(0, 0, "scanning files");
        let phase_start = Instant::now();
        let scan_span = crate::profile::span(SyncPhase::Scan);
        let detection_before = crate::language_detection::statistics();
        let (current_files, skipped_extensions) = self.scan_files_diagnostics();
        event(Level::Debug, "index", "sync_scan", || {
            serde_json::json!({
                "selected": current_files.len(),
                "unsupported": skipped_extensions.iter().map(|(_, count)| count).sum::<usize>(),
            })
        });
        if self.config.language_detection.enabled {
            let d = crate::language_detection::statistics() - detection_before;
            on_verbose(&format!("automatic language detection: {} examined, {} shebang, {} content, {} unsupported, {} cache hits, {:.3}ms (process-local counters)", d.examined, d.shebang, d.content, d.unsupported, d.cache_hits, d.micros as f64 / 1000.0));
        }
        on_verbose(&format!(
            "scanned {} files in {:.1}s",
            current_files.len(),
            phase_start.elapsed().as_secs_f64()
        ));
        report_skipped_extensions(&skipped_extensions, &on_verbose);

        // Stat all files in parallel to get (mtime, size) — ~11ms for 20k files
        on_progress(0, 0, "checking file timestamps");
        let phase_start = Instant::now();
        let project_root = &self.project_root;
        let file_stats: Vec<(String, i64, u64)> = self.cpu_usage().run(|| {
            current_files
                .par_iter()
                .filter_map(|path| {
                    let abs_path = project_root.join(path);
                    let (mtime, size) = sync::file_stat(&abs_path)?;
                    Some((path.clone(), mtime, size))
                })
                .collect()
        })?;
        scan_span.finish();
        on_verbose(&format!(
            "stat-checked {} files in {:.1}s",
            file_stats.len(),
            phase_start.elapsed().as_secs_f64()
        ));

        crate::cancel::check("sync")?;

        let rust_crates = RustCrates::load(project_root, current_files.iter().map(String::as_str));
        let rust_crates_fingerprint = rust_crates.fingerprint().to_string();
        // Changed dependencies can change the target of any Rust reference.
        let retry_resolution = resolution_pending || self.rust_crates_changed(&rust_crates).await?;

        // Load all DB file records into a map for O(1) lookups
        let dispatch_changed = self.dispatch_changed().await?;
        let db_files = self.db.get_all_files().await?;
        let db_map: HashMap<String, FileRecord> =
            db_files.into_iter().map(|f| (f.path.clone(), f)).collect();
        let repair_legacy_ruby_singletons = !db_map.is_empty()
            && self
                .db
                .get_metadata(RUBY_SINGLETON_KIND_METADATA)
                .await?
                .is_none();
        let repair_route_references = self.registry.extractor_for_language("ruby").is_some()
            && self
                .db
                .get_metadata(RAILS_ROUTE_REFERENCES_METADATA)
                .await?
                .is_none();
        // The automatic sync after a branch switch has a limit of files, which
        // unchanged ones must not use up. The next full sync refreshes them.
        let backfill_cpp = !branch_transition
            && self
                .db
                .get_metadata(CPP_EXTRACTION_METADATA)
                .await?
                .as_deref()
                != Some(CPP_EXTRACTION_REVISION);
        let legacy_cpp = |path: &str| {
            backfill_cpp
                && db_map
                    .get(path)
                    .is_some_and(|record| record.kind == FileKind::Code)
                && self.may_be_cpp(path)
        };
        let backfill_java = !branch_transition
            && self.registry.extractor_for_language("java").is_some()
            && self
                .db
                .get_metadata(JAVA_CALL_EVIDENCE_METADATA)
                .await?
                .as_deref()
                != Some(JAVA_CALL_EVIDENCE_REVISION);
        let legacy_java = |path: &str| {
            backfill_java
                && crate::extraction::java_calls::is_java_path(path)
                && db_map
                    .get(path)
                    .is_some_and(|record| record.kind == FileKind::Code)
        };
        let backfill_c = !branch_transition
            && self
                .db
                .get_metadata(C_EXTRACTION_METADATA)
                .await?
                .as_deref()
                != Some(C_EXTRACTION_REVISION);
        let legacy_c = |path: &str| {
            backfill_c
                && self
                    .registry
                    .extractor_for_file(path)
                    .is_some_and(|extractor| extractor.language_name() == "C")
        };
        // The same applies to Python files.
        let backfill_python = !branch_transition
            && self
                .db
                .get_metadata(PYTHON_IMPORT_METADATA)
                .await?
                .as_deref()
                != Some(PYTHON_IMPORT_REVISION);
        let legacy_python = |path: &str| {
            backfill_python
                && self
                    .registry
                    .extractor_for_file(path)
                    .is_some_and(|extractor| extractor.language_name() == "Python")
        };
        // The same applies to JavaScript files.
        let backfill_js = !branch_transition
            && self
                .db
                .get_metadata(JS_EXTRACTION_METADATA)
                .await?
                .as_deref()
                != Some(JS_EXTRACTION_REVISION);
        let legacy_js = |path: &str| {
            backfill_js
                && crate::extraction::typescript_extractor::may_hold_javascript(path)
                && db_map
                    .get(path)
                    .is_some_and(|record| record.kind == FileKind::Code)
        };
        let backfill_rust = !branch_transition
            && self
                .db
                .get_metadata(RUST_EXTRACTION_METADATA)
                .await?
                .as_deref()
                != Some(RUST_EXTRACTION_REVISION);
        let legacy_rust = |path: &str| {
            backfill_rust
                && self
                    .registry
                    .extractor_for_file(path)
                    .is_some_and(|extractor| matches!(extractor.language_name(), "Rust" | "Rattle"))
        };

        let detection_fingerprint = format!(
            "v2:{:?}:{:?}",
            self.config.language_detection,
            self.registry.supported_extensions()
        );
        let previous_detection = self.db.get_metadata("language_detection").await?;
        // A legacy index with detection disabled needs no reclassification.
        let detection_changed = previous_detection.as_deref()
            != Some(detection_fingerprint.as_str())
            && (self.config.language_detection.enabled || previous_detection.is_some());

        // Settings can change unknown source decisions and artifact promotion,
        // including artifacts with a registered extension and a manifest override.
        let artifact_exts = self.artifact_extensions();
        let detection_can_change = |path: &str| {
            self.registry.extractor_for_file(path).is_none()
                || crate::config::is_dependency_lockfile(std::path::Path::new(path))
                || std::path::Path::new(path)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| artifact_exts.contains(&ext.to_ascii_lowercase()))
        };

        // Partition files by comparing (mtime, size) against stored values
        let mut new_files: Vec<String> = Vec::new();
        let mut stat_changed: Vec<String> = Vec::new();
        let mut current_set: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(file_stats.len());
        let mut stat_map: HashMap<String, (i64, u64)> = HashMap::with_capacity(file_stats.len());

        for (path, mtime, size) in &file_stats {
            current_set.insert(path.as_str());
            stat_map.insert(path.clone(), (*mtime, *size));
            match db_map.get(path) {
                None => new_files.push(path.clone()),
                Some(record) => {
                    if dispatch_changed
                        || legacy_cpp(path)
                        || branch_transition
                        || legacy_java(path)
                        || legacy_c(path)
                        || legacy_python(path)
                        || legacy_js(path)
                        || legacy_rust(path)
                        || (detection_changed && detection_can_change(path))
                        || record.modified_at != *mtime
                        || record.size != *size
                    {
                        stat_changed.push(path.clone());
                    }
                }
            }
        }

        // Detect removed files from the same DB map
        let removed: Vec<String> = db_map
            .keys()
            .filter(|path| !current_set.contains(path.as_str()))
            .cloned()
            .collect();

        on_verbose(&format!(
            "changes: {} new, {} stat-changed, {} removed, {} unchanged",
            new_files.len(),
            stat_changed.len(),
            removed.len(),
            file_stats.len() - new_files.len() - stat_changed.len()
        ));

        // Read + hash only files with changed stats or new files
        on_progress(0, 0, "hashing changed files");
        let phase_start = Instant::now();
        let hash_span = crate::profile::span(SyncPhase::Hash);
        let needs_read: Vec<&String> = new_files.iter().chain(stat_changed.iter()).collect();
        let hash_results: Vec<_> = self.cpu_usage().run(|| {
            needs_read
                .par_iter()
                .map(|path| {
                    let abs_path = project_root.join(path.as_str());
                    match sync::read_source_file(&abs_path) {
                        Ok(source) => Ok(((*path).clone(), sync::content_hash(&source))),
                        Err(e) => Err(((*path).clone(), e.to_string())),
                    }
                })
                .collect()
        })?;

        let mut skipped: Vec<(String, String)> = Vec::new();
        let mut hash_map: HashMap<String, String> = HashMap::new();
        for result in hash_results {
            match result {
                Ok((path, hash)) => {
                    hash_map.insert(path, hash);
                }
                Err((path, reason)) => {
                    skipped.push((path, reason));
                }
            }
        }
        hash_span.finish();
        on_verbose(&format!(
            "hashed {} files in {:.1}s ({} read errors)",
            hash_map.len(),
            phase_start.elapsed().as_secs_f64(),
            skipped.len()
        ));

        // Among stat_changed files, find those with actually different content
        on_progress(0, 0, "detecting changes");
        let mut stale: Vec<String> = Vec::new();
        let mut mtime_only_changed: Vec<String> = Vec::new();
        for path in &stat_changed {
            if let Some(new_hash) = hash_map.get(path) {
                if let Some(record) = db_map.get(path) {
                    if !dispatch_changed
                        && !legacy_cpp(path)
                        && record.content_hash == *new_hash
                        && !(detection_changed && detection_can_change(path))
                        && !legacy_java(path)
                        && !legacy_c(path)
                        && !legacy_python(path)
                        && !legacy_js(path)
                        && !legacy_rust(path)
                    {
                        // mtime changed but content identical (e.g. touch) —
                        // update stored mtime so we skip it next time
                        mtime_only_changed.push(path.clone());
                    } else {
                        stale.push(path.clone());
                    }
                }
            }
        }
        event(Level::Debug, "index", "sync_changes", || {
            serde_json::json!({
                "new": new_files.len(), "changed": stale.len(),
                "removed": removed.len(), "metadata_only": mtime_only_changed.len(),
                "read_failures": skipped.len(), "branch_transition": branch_transition,
            })
        });
        if branch_transition {
            let count = new_files.len() + stale.len() + removed.len();
            if self.max_auto_sync_files > 0 && count > self.max_auto_sync_files {
                clear_dirty_sentinel(&self.project_root, &self.dirty_database_name());
                return Err(TokenSaveError::Config {
                    message: format!("branch context has {count} changed files, exceeding max_auto_sync_files={}; run `tokensave sync`", self.max_auto_sync_files),
                });
            }
        }
        self.ensure_current_checkout()?;
        let legacy_ruby_files: Vec<String> = if repair_legacy_ruby_singletons {
            db_map
                .keys()
                .filter(|path| {
                    current_set.contains(path.as_str())
                        && self
                            .registry
                            .extractor_for_file(path)
                            .is_some_and(|extractor| {
                                extractor.language_name().eq_ignore_ascii_case("ruby")
                            })
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        for path in &legacy_ruby_files {
            if !stale.contains(path) {
                stale.push(path.clone());
            }
        }
        // Re-extract indexed Ruby sources once, when the project has routes, for
        // route targets and the evidence they are resolved with, without changing
        // the DB schema. Templates hold no controllers or route declarations.
        let backfill_routes = repair_route_references
            && current_set.iter().any(|path| {
                matches!(
                    crate::extraction::rails_support::route_file(path),
                    Some(
                        crate::extraction::rails_support::RouteFile::Main { .. }
                            | crate::extraction::rails_support::RouteFile::Drawn { .. }
                    )
                )
            });
        if backfill_routes {
            for (path, record) in &db_map {
                if is_ruby_source(path)
                    && record.kind == FileKind::Code
                    && current_set.contains(path.as_str())
                    && !stale.contains(path)
                {
                    stale.push(path.clone());
                }
            }
        }
        on_verbose(&format!(
            "content check: {} modified, {} mtime-only",
            stale.len(),
            mtime_only_changed.len()
        ));

        // Update mtime for false-positive files so future syncs skip them
        for path in &mtime_only_changed {
            if let (Some(record), Some(&(mtime, size))) = (db_map.get(path), stat_map.get(path)) {
                let updated = FileRecord {
                    modified_at: mtime,
                    size,
                    ..record.clone()
                };
                self.db.upsert_file(&updated).await?;
            }
        }

        // Which files and names this sync touched, so resolution can skip the
        // references it provably cannot have changed (#484). Deletions count as
        // much as insertions: removing a file takes the edges pointing *into*
        // it with them, and only the touched-name set brings those back.
        let mut touched = TouchedSet::new();
        // Whether this sync can change the Ruby reopening table; templates
        // join it below only when they declare a class or module.
        let mut ruby_changed = removed
            .iter()
            .chain(stale.iter())
            .chain(new_files.iter())
            .any(|path| is_ruby_source(path));
        let mut reopening_changed = removed
            .iter()
            .chain(stale.iter())
            .chain(new_files.iter())
            .any(|path| is_reopening_source(path));
        // Removed or stale headers: their indexed rows show whether they
        // declared Objective-C class parts; new and re-extracted headers are
        // checked on extraction below.
        for path in removed
            .iter()
            .chain(stale.iter())
            .filter(|path| is_c_header(path))
        {
            if reopening_changed {
                break;
            }
            reopening_changed |= self.db.file_declares_objc_parts(path).await?;
        }

        let mark_resolution_pending =
            !removed.is_empty() || !stale.is_empty() || !new_files.is_empty() || retry_resolution;
        if mark_resolution_pending && !resolution_pending {
            self.db
                .set_metadata(RESOLUTION_PENDING_METADATA, "1")
                .await?;
        }

        // Remove deleted files
        for path in &removed {
            on_progress(0, 0, &format!("removing {path}"));
            touched.touch_file(path);
            let old_nodes = self.db.touched_nodes_by_file(path).await?;
            ruby_changed |= template_changes_reopenings(path, &old_nodes, &[]);
            touched.touch_nodes(&old_nodes);
            self.touch_java_surface(&mut touched, path, &[]).await?;
            self.db.delete_file(path).await?;
        }

        // Re-index stale and new files — extract in parallel, insert sequentially
        let to_index: Vec<String> = stale.iter().chain(new_files.iter()).cloned().collect();
        // Artifacts take the same add/modify/remove path as source but skip
        // extraction entirely; their row is the whole record (#323).
        let (to_index, changed_artifacts) =
            self.partition_artifacts(to_index, &self.artifact_extensions());
        for record in self.artifact_file_records(&changed_artifacts)? {
            // Only a file that was indexed as source has nodes and edges to
            // clear. An artifact that was already an artifact is simply
            // re-stamped with its new hash.
            if db_map
                .get(&record.path)
                .is_some_and(|old| old.kind == FileKind::Code)
            {
                touched.touch_file(&record.path);
                let old_nodes = self.db.touched_nodes_by_file(&record.path).await?;
                touched.touch_nodes(&old_nodes);
                self.touch_java_surface(&mut touched, &record.path, &[])
                    .await?;
                self.db.delete_file(&record.path).await?;
            }
            self.db.upsert_file(&record).await?;
        }
        let registry = &self.registry;

        let phase_start = Instant::now();
        let extract_span = crate::profile::span(SyncPhase::Extract);
        let _ = stat_map; // worker re-stats internally
        crate::memstats::record("sync:extract");
        let (sync_extractions, sync_skipped): (Vec<_>, Vec<_>) = extract_files_isolated(
            project_root,
            registry,
            to_index.clone(),
            self.cpu_usage(),
            self.config.memory_usage,
        )?;
        let extracted_paths: HashSet<&str> = sync_extractions
            .iter()
            .map(|(path, _, _, _, _)| path.as_str())
            .collect();
        let ruby_repair_complete = legacy_ruby_repair_complete(
            repair_legacy_ruby_singletons,
            &legacy_ruby_files,
            &extracted_paths,
        );
        // Surface extractor timeouts/crashes in `SyncResult.skipped_paths`
        // so the user can see them in `tokensave sync --doctor`.
        skipped.extend(sync_skipped);

        // Extraction is the long phase and stops early on a shutdown, so this
        // is the last point at which nothing has been written yet (#450).
        crate::cancel::check("sync")?;

        // Phase 1: insert all nodes (and metadata) so cross-file edges
        // can reference them. Edges are queued for phase 2 (#58).
        let total = sync_extractions.len();
        let mut total_nodes = 0usize;
        let mut total_edges = 0usize;
        let mut queued_edges: Vec<Edge> = Vec::new();
        let mut file_records = Vec::with_capacity(total);
        let mut partly_indexed = Vec::new();
        let mut body_documents = Vec::new();
        if total >= BULK_EXTRACTION_FILES {
            self.db.clear_trait_dispatch_callers().await?;
        }
        for (idx, (file_path, result, hash, size, mtime)) in
            sync_extractions.into_iter().enumerate()
        {
            // Past this point rows are being written per file, so an
            // interruption leaves a partially updated index rather than an
            // untouched one — reported as such (#450). Checked per file
            // because on a large tree this loop is minutes of work.
            crate::cancel::check_partial("sync")?;
            on_progress(idx + 1, total, &file_path);
            note_partly_indexed(&file_path, &result, &mut partly_indexed);

            total_nodes += result.nodes.len();
            total_edges += result.edges.len();

            touched.touch_file(&file_path);
            let old_nodes = self.db.touched_nodes_by_file(&file_path).await?;
            ruby_changed |= template_changes_reopenings(&file_path, &old_nodes, &result.nodes);
            reopening_changed |= is_c_header(&file_path) && declares_objc_parts(&result.nodes);
            touched.touch_nodes(&old_nodes);
            touched.touch_nodes(&node_touch_records(&result.nodes));
            self.touch_java_surface(&mut touched, &file_path, &result.nodes)
                .await?;
            self.db.delete_nodes_except_bodies(&file_path).await?;
            self.db.insert_nodes(&result.nodes).await?;
            if let Ok(source) = sync::read_source_file(&project_root.join(&file_path)) {
                body_documents.extend(build_executable_body_documents(
                    &file_path,
                    &source,
                    &result.nodes,
                ));
            }
            queued_edges.extend(result.edges);
            if !result.unresolved_refs.is_empty() {
                self.db
                    .insert_unresolved_refs(&result.unresolved_refs)
                    .await?;
            }

            file_records.push(FileRecord {
                path: file_path,
                content_hash: hash,
                size,
                modified_at: mtime,
                indexed_at: current_timestamp(),
                node_count: result.nodes.len() as u32,
                kind: FileKind::Code,
            });
        }
        log_partly_indexed(&partly_indexed);
        let extracted: Vec<&str> = file_records.iter().map(|file| file.path.as_str()).collect();
        self.db
            .replace_executable_body_documents(&extracted, &body_documents)
            .await?;

        // Phase 2: insert all queued edges now that every node is present.
        if !queued_edges.is_empty() {
            self.db.insert_edges(&queued_edges).await?;
        }
        for record in &file_records {
            self.db.upsert_file(record).await?;
        }
        extract_span.finish();

        if !to_index.is_empty() {
            on_verbose(&format!(
                "indexed {} files ({} nodes, {} edges) in {:.1}s",
                to_index.len(),
                total_nodes,
                total_edges,
                phase_start.elapsed().as_secs_f64()
            ));
        }

        // Resolve references (call edges, uses, etc.) across all files.
        // This must run after all files are indexed so cross-file references
        // can find their targets. A deletion alone can also remove an
        // ambiguity and make a reference in an unchanged file resolvable.
        if retry_resolution || !to_index.is_empty() || touched.name_count() > 0 {
            on_progress(0, 0, "resolving references");
            let phase_start = Instant::now();
            let resolve_span = crate::profile::span(SyncPhase::Resolve);
            // Every sample here is taken *after* the work it names. They used
            // to be taken before it, so each one reported the RSS of the
            // previous step under the next step's name — which is how the
            // whole-graph node load came to be blamed for 73 MiB that
            // belonged to the reference load (#409).
            let pending_refs = self.db.count_unresolved_refs().await?;
            let mut attempted_refs = 0usize;
            let incremental = !retry_resolution && incremental_resolution_enabled();
            if pending_refs > 0 || !incremental {
                let mut pass_span = crate::profile::span(if incremental {
                    ResolvePhase::PassIncremental
                } else {
                    ResolvePhase::PassForcedFull
                });
                // #253: `from_nodes` borrows rather than clones. #306: the
                // load drops `docstring` and `signature`, which resolution
                // never reads and which are unbounded TEXT. The remaining
                // peak is the node count itself — see the sibling site in
                // the incremental path for why it cannot be chunked.
                let mut load_span = crate::profile::span(ResolvePhase::NodeLoad);
                let all_nodes = self.db.get_all_nodes_for_resolution().await?;
                load_span.add_rows(all_nodes.len() as u64, 0);
                load_span.finish();
                crate::memstats::set_graph_nodes(all_nodes.len() as u64);
                crate::memstats::record("sync:resolve:load_nodes");
                touched.follow_python_imports(&all_nodes);
                let mut caches_span = crate::profile::span(ResolvePhase::BuildCaches);
                let resolver =
                    ReferenceResolver::from_nodes(&all_nodes).with_rust_crates(rust_crates);
                touched.follow_js_reexports(&resolver);
                caches_span.add_rows(all_nodes.len() as u64, 0);
                caches_span.finish();
                crate::memstats::record("sync:resolve:build_caches");
                // Paged rather than materialised (#482), and narrowed to the
                // references this sync could have changed (#484).
                let resolution = self
                    .resolve_all_streamed(&resolver, &touched, incremental)
                    .await?;
                attempted_refs = resolution.attempted;
                debug_assert!(resolution.attempted <= resolution.total);
                crate::memstats::record("sync:resolve:refs");
                self.persist_sync_resolution(&resolver, &resolution, incremental)
                    .await?;
                pass_span.add_rows(attempted_refs as u64, resolution.resolved.len() as u64);
                pass_span.finish();
            }
            // Reports what was re-attempted against what the table holds, so
            // the incremental narrowing (#484) is visible rather than implied.
            resolve_span.finish();
            on_verbose(&format!(
                "resolved {attempted_refs} of {pending_refs} references ({} names touched) in {:.1}s",
                touched.name_count(),
                phase_start.elapsed().as_secs_f64()
            ));
        }

        let edge_span = crate::profile::span(SyncPhase::EdgeBuild);
        if retry_resolution || ruby_changed || reopening_changed {
            self.db.rebuild_reopenings().await?;
        }
        self.rebuild_rails_routes_best_effort(
            retry_resolution
                || removed
                    .iter()
                    .chain(to_index.iter())
                    .any(|path| is_ruby_source(path)),
        )
        .await;
        self.db.rebuild_trait_dispatch_callers().await?;
        edge_span.finish();
        let duration_ms = start.elapsed().as_millis() as u64;
        let commit_span = crate::profile::span(SyncPhase::Commit);
        self.db
            .set_metadata("last_sync_at", &current_timestamp().to_string())
            .await?;
        self.db
            .set_metadata("language_detection", &detection_fingerprint)
            .await?;
        self.touch_branch_synced();
        self.db
            .set_metadata("last_sync_duration_ms", &duration_ms.to_string())
            .await?;
        if self.registry.extractor_for_language("ruby").is_some() && ruby_repair_complete {
            self.db
                .set_metadata(RUBY_SINGLETON_KIND_METADATA, "1")
                .await?;
        }
        // One attempt is enough: a file the extractor skipped keeps its old rows
        // until it changes, instead of re-extracting every Ruby file on each sync.
        if backfill_routes {
            self.db
                .set_metadata(RAILS_ROUTE_REFERENCES_METADATA, "1")
                .await?;
        }
        if backfill_cpp {
            self.db
                .set_metadata(CPP_EXTRACTION_METADATA, CPP_EXTRACTION_REVISION)
                .await?;
        }
        // Likewise for the Java backfill: a skipped file keeps its old rows,
        // which resolve through the evidence-free path.
        if backfill_java {
            self.db
                .set_metadata(JAVA_CALL_EVIDENCE_METADATA, JAVA_CALL_EVIDENCE_REVISION)
                .await?;
        }
        if backfill_c {
            self.db
                .set_metadata(C_EXTRACTION_METADATA, C_EXTRACTION_REVISION)
                .await?;
        }
        if backfill_python {
            self.db
                .set_metadata(PYTHON_IMPORT_METADATA, PYTHON_IMPORT_REVISION)
                .await?;
        }
        if backfill_js {
            self.db
                .set_metadata(JS_EXTRACTION_METADATA, JS_EXTRACTION_REVISION)
                .await?;
        }
        if backfill_rust {
            self.db
                .set_metadata(RUST_EXTRACTION_METADATA, RUST_EXTRACTION_REVISION)
                .await?;
        }

        self.db
            .set_metadata("language_dispatch_revision", &dispatch_revision)
            .await?;
        self.db
            .set_metadata(RUST_CRATES_METADATA, &rust_crates_fingerprint)
            .await?;
        self.name_unnamed_index().await?;
        if mark_resolution_pending {
            self.db
                .set_metadata(RESOLUTION_PENDING_METADATA, "0")
                .await?;
        }
        commit_span.finish();
        if let Some(elapsed_us) = run_span.end(true) {
            crate::profile::record_run(
                false,
                file_stats.len(),
                elapsed_us,
                total_nodes + total_edges,
            );
        }
        clear_dirty_sentinel(&self.project_root, &self.dirty_database_name());
        crate::memstats::record("sync:done");
        Ok(SyncResult {
            files_added: new_files.len(),
            files_modified: stale.len(),
            files_removed: removed.len(),
            duration_ms,
            added_paths: new_files,
            modified_paths: stale,
            skipped_paths: skipped,
            removed_paths: removed,
            skipped_extensions,
            partly_indexed,
        })
    }

    /// Whether the C++ extractor may read `path`: a C++, CUDA or Metal file, a
    /// `.h` header, whose text decides its language, or a file that the
    /// project manifest assigns to one of them.
    fn may_be_cpp(&self, path: &str) -> bool {
        let is_cpp = |language: &str| matches!(language, "C++" | "CUDA" | "Metal");
        let extension = std::path::Path::new(path).extension();
        extension.is_some_and(|extension| extension.eq_ignore_ascii_case("h"))
            || crate::project_manifest::resolve_extractor(&self.registry, &self.project_root, path)
                .is_some_and(|extractor| is_cpp(extractor.language_name()))
    }

    /// Revision of project-local extractor dispatch, scoped to this handle's database.
    pub(crate) fn dispatch_revision(&self) -> String {
        self.manifest()
            .map_or_else(String::new, |m| m.fingerprint().to_string())
    }

    pub(crate) async fn dispatch_changed(&self) -> Result<bool> {
        Ok(self
            .db
            .get_metadata("language_dispatch_revision")
            .await?
            .unwrap_or_default()
            != self.dispatch_revision())
    }

    /// Validate project patterns and aliases before changing any indexed rows.
    pub(crate) fn validate_manifest(&self) -> Result<()> {
        crate::project_manifest::load_manifest(&self.project_root, &self.registry).map(|_| ())
    }

    /// Cached `.tokensave/project.json` manifest, if one is configured.
    pub(crate) fn manifest(
        &self,
    ) -> Option<std::sync::Arc<crate::project_manifest::CompiledManifest>> {
        crate::project_manifest::manifest_for(&self.project_root, &self.registry)
    }

    /// Returns a warning message if git-tracked files in hidden directories were skipped by indexing.
    pub fn warn_skipped_hidden_dirs(&self) -> Option<String> {
        detect_skipped_hidden_dirs(
            &self.project_root,
            &self.config,
            self.manifest().as_deref(),
            &self.registry.supported_extensions(),
        )
    }

    /// Compatibility entry point for the former build-output exclusion warning.
    pub fn warn_tracked_ambiguous_excludes(&self) -> Option<String> {
        None
    }

    /// Whether the index began on a detached HEAD and no branch names it yet.
    pub(super) async fn is_unnamed_index(&self) -> bool {
        let unnamed = self.db.get_metadata(UNNAMED_CHECKOUT_METADATA).await;
        matches!(unnamed, Ok(Some(value)) if value == "1")
    }

    /// Records the default branch for an index that began on a detached HEAD,
    /// once a complete pass has indexed that branch. Tracking other branches
    /// needs a named default to copy from.
    ///
    /// Reads the current checkout, not the one this handle was opened on: an
    /// unnamed index follows the checkout, also through a handle kept open.
    async fn name_unnamed_index(&self) -> Result<()> {
        if !self.is_unnamed_index().await {
            return Ok(());
        }
        let Some(active) = crate::branch::current_branch(&self.project_root) else {
            return Ok(());
        };
        if crate::branch::detect_default_branch(&self.project_root).as_ref() != Some(&active) {
            return Ok(());
        }
        let dir = get_tokensave_dir(&self.project_root);
        if branch_meta::load_branch_meta(&dir).is_none() {
            branch_meta::save_branch_meta(&dir, &branch_meta::BranchMeta::new(&active))?;
        }
        self.db.set_metadata(UNNAMED_CHECKOUT_METADATA, "0").await
    }

    /// Advances `last_synced_at` on the branch this handle serves.
    ///
    /// Called wherever `last_sync_at` metadata is written, so the DB-level
    /// timestamp and the per-branch one cannot drift apart. Before #399
    /// `touch_synced` had a single caller in `branch add`, so the field
    /// recorded when a branch entry was *created* and never moved again —
    /// while `tokensave branch list`, `tokensave_branch_list`, and the
    /// `tokensave://branches` resource all render it as live freshness.
    ///
    /// Best-effort: a sync that indexed correctly must not fail because a
    /// metadata file could not be rewritten. Silent on projects with no
    /// branch metadata, and on a branch with no entry of its own.
    fn touch_branch_synced(&self) {
        let Some(branch) = self.serving_branch.as_ref().or(self.active_branch.as_ref()) else {
            return;
        };
        let dir = get_tokensave_dir(&self.project_root);
        let Some(mut meta) = branch_meta::load_branch_meta(&dir) else {
            return;
        };
        meta.touch_synced(branch);
        let _ = branch_meta::save_branch_meta(&dir, &meta);
    }

    pub(crate) fn scan_files(&self) -> Vec<String> {
        self.scan_files_diagnostics().0
    }

    /// Like [`Self::scan_files`], but also reports how many source-like
    /// files were skipped because no registered extractor handles their
    /// extension (#262, #270). Returns `(files, skipped_extensions)` where
    /// `skipped_extensions` is sorted by count (descending), then name.
    ///
    /// Known non-source extensions (images, archives, lockfiles, …) are
    /// excluded from the summary so it highlights genuinely unsupported
    /// languages instead of asset noise; exclude globs, gitignore rules,
    /// and the hidden-directory filter all apply before a file is counted.
    pub(crate) fn scan_files_diagnostics(&self) -> (Vec<String>, Vec<(String, usize)>) {
        debug_assert!(
            self.project_root.is_dir(),
            "scan_files: project_root is not a directory"
        );
        // Artifacts ride the same walk as source rather than getting a second
        // one (#323). Everything that decides whether a path is in the project
        // — exclude globs, gitignore, the symlink-cycle prune, the size limit —
        // lives in that walk, and a parallel implementation would drift from it.
        // Declared before the borrowed list so it outlives the `&str`s taken from it.
        let artifact_exts = self.artifact_extensions();

        let mut supported_exts = self.registry.supported_extensions();
        debug_assert!(
            !supported_exts.is_empty(),
            "scan_files: no supported extensions registered"
        );
        supported_exts.extend(artifact_exts.iter().map(String::as_str));
        let manifest = self.manifest();
        if let Some(m) = &manifest {
            supported_exts.extend(m.alias_extensions());
        }

        let mut skipped_map: HashMap<String, usize> = HashMap::new();
        let mut files = self.scan_project_files(&supported_exts, &mut skipped_map);
        files.extend(self.scan_tracked_artifact_files(&supported_exts, &mut skipped_map));
        if !self.config.force_include.is_empty() {
            files.extend(self.scan_force_included_files(&supported_exts));
            files.sort();
            files.dedup();
        }
        // Manifest external entries (absolute / `~` paths) are additive
        // opt-ins indexed under their resolved absolute path (#194).
        if let Some(manifest) = self.manifest() {
            files.extend(manifest.expand_external_files(self.config.max_file_size));
            files.sort();
            files.dedup();
        }
        let mut skipped: Vec<(String, usize)> = skipped_map.into_iter().collect();
        skipped.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        (files, skipped)
    }

    fn scan_project_files(
        &self,
        supported_exts: &[&str],
        skipped_exts: &mut HashMap<String, usize>,
    ) -> Vec<String> {
        if self.config.git_ignore {
            self.scan_files_with_gitignore(supported_exts, skipped_exts)
        } else {
            self.scan_files_walkdir(supported_exts, skipped_exts)
        }
    }

    /// Recover exact Git index entries from default artifact directories. The
    /// ordinary walk still prunes those directories, including their untracked
    /// siblings and any output trees below them.
    pub(super) fn scan_tracked_artifact_files(
        &self,
        supported_exts: &[&str],
        skipped_exts: &mut HashMap<String, usize>,
    ) -> Vec<String> {
        let patterns = crate::config::tracked_artifact_patterns(&self.config);
        if patterns.is_empty() {
            return Vec::new();
        }
        let Some(tracked) = list_git_tracked_files(&self.project_root, &self.config) else {
            return Vec::new();
        };
        let prune = ScanDirPrune::new(self);
        let mut ignore = super::WatchIgnore::default();
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for rel in tracked {
            if !crate::config::matches_tracked_artifact(&rel, &patterns)
                || !seen.insert(rel.clone())
            {
                continue;
            }
            let path = self.project_root.join(&rel);
            if self.tracked_artifact_in_scope(&prune, &mut ignore, &rel, &path) {
                files.extend(self.accept_file_with_scope(
                    &path,
                    supported_exts,
                    skipped_exts,
                    true,
                ));
            }
        }
        files
    }

    fn tracked_artifact_in_scope(
        &self,
        prune: &ScanDirPrune,
        ignore: &mut super::WatchIgnore,
        rel: &str,
        path: &Path,
    ) -> bool {
        lexical_project_rel(path, &self.project_root).is_some()
            && !rel.contains('\\')
            && std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
            && crate::config::path_exclusion(rel, &self.config, true).is_none()
            && prune.reaches_tracked_file(rel)
            && self.gitignore_admits_file(rel, path, ignore)
    }

    pub(super) fn is_tracked_artifact_in_scope(
        &self,
        prune: &ScanDirPrune,
        ignore: &mut super::WatchIgnore,
        rel: &str,
        path: &Path,
    ) -> bool {
        self.uses_tracked_artifact_policy(rel)
            && self.tracked_artifact_in_scope(prune, ignore, rel, path)
            && std::fs::metadata(path)
                .is_ok_and(|metadata| metadata.len() <= self.config.max_file_size)
            && is_git_tracked_file(
                &self.project_root,
                &self.config,
                rel,
                &mut ignore.git_indexes,
            )
    }

    pub(super) fn uses_tracked_artifact_policy(&self, rel: &str) -> bool {
        crate::config::matches_tracked_artifact(
            rel,
            &crate::config::tracked_artifact_patterns(&self.config),
        )
    }

    /// Files matched by a `force_include` glob, found without consulting any
    /// ignore rule (#571).
    ///
    /// The `ignore` crate drops a gitignored entry before `filter_entry` sees
    /// it, so the main walk cannot re-admit one. Its `OverrideBuilder` is no
    /// help either: a single whitelist override makes every path that matches
    /// none of them ignored. So each glob gets its own walk, rooted at the
    /// glob's literal prefix so it stays scoped to what the user listed, and
    /// the caller merges the result into the main walk's. `exclude` globs,
    /// the symlink-cycle prune and the size limit still apply.
    fn scan_force_included_files(&self, supported_exts: &[&str]) -> Vec<String> {
        let root = &self.project_root;
        let config = &self.config;
        let canonical_root = root.canonicalize().ok();
        // Unsupported-extension tallies were already taken by the main walk.
        let mut skipped = HashMap::new();
        let mut files = Vec::new();
        for pattern in &config.force_include {
            let base = root.join(crate::config::force_include_base(pattern));
            if !base.starts_with(root) || !base.exists() {
                continue;
            }
            for entry in WalkDir::new(&base)
                .follow_links(true)
                .into_iter()
                .filter_entry(|e| {
                    if e.path_is_symlink()
                        && e.file_type().is_dir()
                        && reenters_project_root(e.path(), canonical_root.as_deref())
                    {
                        return false;
                    }
                    if e.file_type().is_dir() {
                        if let Ok(rel) = e.path().strip_prefix(root) {
                            let rel_str = rel.to_string_lossy().replace('\\', "/");
                            if is_excluded_dir(&rel_str, config) {
                                return false;
                            }
                        }
                    }
                    true
                })
            {
                let Ok(entry) = entry else { continue };
                if !entry.file_type().is_file() {
                    continue;
                }
                let Ok(rel) = entry.path().strip_prefix(root) else {
                    continue;
                };
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if !crate::config::is_force_included(&rel_str, config) {
                    continue;
                }
                // The worktree rule of the main walk applies here too (#865).
                if self.is_below_nested_checkout(&rel_str) {
                    continue;
                }
                if let Some(rel_str) = self.accept_file(entry.path(), supported_exts, &mut skipped)
                {
                    files.push(rel_str);
                }
            }
        }
        files
    }

    /// Walk using `walkdir`, skipping hidden and excluded directories.
    ///
    /// Hidden (dot-prefixed) entries that match a configured `include` glob
    /// are allowed through despite the default filter.
    pub(crate) fn scan_files_walkdir(
        &self,
        supported_exts: &[&str],
        skipped_exts: &mut HashMap<String, usize>,
    ) -> Vec<String> {
        let mut files = Vec::new();
        let root = &self.project_root;
        let config = &self.config;
        let manifest = self.manifest();
        let canonical_root = root.canonicalize().ok();
        for entry in WalkDir::new(root)
            .follow_links(true)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                // The same rule as `ScanDirPrune::keeps` (#865).
                if e.file_type().is_dir() && crate::config::is_nested_checkout_root(e.path()) {
                    return false;
                }
                // Checked before every other rule so no `include` glob or
                // manifest entry can re-enable a link that swallows the
                // filesystem (#327).
                if e.path_is_symlink()
                    && e.file_type().is_dir()
                    && reenters_project_root(e.path(), canonical_root.as_deref())
                {
                    return false;
                }
                let name = e.file_name().to_string_lossy();
                if name.starts_with('.') {
                    // The dependency lockfile is the one hidden file admitted
                    // without an include glob: committed by convention and
                    // classified as an artifact by basename downstream.
                    if !e.file_type().is_dir() && crate::config::is_dependency_lockfile(e.path()) {
                        return true;
                    }
                    // Allow if the relative path matches an include glob or a
                    // manifest entry (#194).
                    if let Ok(rel) = e.path().strip_prefix(root) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        return is_included(&rel_str, config)
                            || manifest.as_deref().is_some_and(|m| {
                                m.matches_local_file(&rel_str) || m.local_dir_may_contain(&rel_str)
                            });
                    }
                    return false;
                }
                // Prune directories covered by an exclude glob before descending.
                // This prevents entering large trees (e.g. node_modules) and
                // avoids following symlinks that cycle back into source directories.
                if e.file_type().is_dir() {
                    if let Ok(rel) = e.path().strip_prefix(root) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        if is_excluded_dir(&rel_str, config) {
                            return false;
                        }
                    }
                }
                true
            })
        {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_file() {
                continue;
            }
            if let Some(rel_str) = self.accept_file(entry.path(), supported_exts, skipped_exts) {
                files.push(rel_str);
            }
        }
        files
    }

    /// Walk that respects `.gitignore` and `.ignore` files,
    /// `.git/info/exclude`, and the user's global gitignore.
    ///
    /// [`super::watch::ScanIgnore`] evaluates the rules, as it does for the
    /// watcher and targeted refreshes. The `ignore` crate's own filters stay
    /// off because they cannot rank `.gitignore` above `.ignore` and also stop
    /// it at a repository boundary.
    ///
    /// The crate's built-in hidden filter is disabled and hidden entries are
    /// filtered manually instead (directories pruned in `filter_entry`, files
    /// skipped in the walk loop), so that include globs, manifest entries,
    /// and the dependency lockfile basename can admit specific dot-paths.
    fn scan_files_with_gitignore(
        &self,
        supported_exts: &[&str],
        skipped_exts: &mut HashMap<String, usize>,
    ) -> Vec<String> {
        let manifest = self.manifest();
        // Manifest entries behave like include globs for hidden-path
        // filtering, so the crate's hidden filter is disabled when either
        // exists — and unconditionally now that the dependency lockfile is
        // admitted by basename: the crate-level `hidden(true)` filter drops
        // dot-prefixed entries before `filter_entry` can see them, so the
        // lockfile exemption below could never run. Hidden-entry semantics
        // are preserved manually: directories are pruned in `filter_entry`,
        // files are skipped in the walk loop.
        let mut files = Vec::new();
        // Prune directories covered by an `exclude` glob *before* descending.
        // The `ignore` crate honors `.gitignore` but not our `config.exclude`,
        // so without this a symlink inside an excluded directory (e.g. a Wine
        // prefix's `dosdevices/z: -> /`) is followed and the whole filesystem
        // gets walked (#170). Mirrors the `is_excluded_dir` prune in
        // `scan_files_walkdir` and applies equally to `--skip-folder`, which
        // feeds the same exclude list.
        let prune = ScanDirPrune::new(self);
        let mut builder = ignore::WalkBuilder::new(&self.project_root);
        let ignore = super::watch::ScanIgnore::new(&self.project_root, true);
        let walker = builder
            .standard_filters(false) // hidden entries are filtered manually below
            .follow_links(true)
            .filter_entry(move |e| {
                let is_dir = e.file_type().is_some_and(|ft| ft.is_dir());
                // Files are filtered further by accept_file.
                if is_dir && !prune.keeps(e.path(), e.depth(), e.path_is_symlink()) {
                    return false;
                }
                e.depth() == 0 || ignore.allows(e.path(), is_dir)
            })
            .build();

        for entry in walker {
            let Ok(entry) = entry else { continue };
            let Some(ft) = entry.file_type() else {
                continue;
            };

            // The crate's hidden filter is disabled (see above), so hidden
            // files are skipped manually unless an include glob or manifest
            // entry admits them — with one exemption: the dependency
            // lockfile, admitted by basename so it can be tracked as an
            // artifact without an include glob.
            if entry.depth() > 0 && ft.is_file() {
                let name = entry.file_name().to_string_lossy();
                if name.starts_with('.') && !crate::config::is_dependency_lockfile(entry.path()) {
                    if let Ok(rel) = entry.path().strip_prefix(&self.project_root) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        let manifest_allows = manifest.as_deref().is_some_and(|m| {
                            m.matches_local_file(&rel_str) || m.local_dir_may_contain(&rel_str)
                        });
                        if !is_included(&rel_str, &self.config) && !manifest_allows {
                            continue;
                        }
                    } else {
                        continue;
                    }
                }
            }

            if !ft.is_file() {
                continue;
            }
            if let Some(rel_str) = self.accept_file(entry.path(), supported_exts, skipped_exts) {
                files.push(rel_str);
            }
        }
        files
    }

    /// Checks whether a file should be included: correct extension, not
    /// excluded by config globs, and within the max file size.
    ///
    /// Files rejected because no registered extractor handles their
    /// extension are tallied into `skipped_exts` (source-like extensions
    /// only) so verbose sync can report them (#262, #270).
    pub(crate) fn accept_file(
        &self,
        path: &Path,
        supported_exts: &[&str],
        skipped_exts: &mut HashMap<String, usize>,
    ) -> Option<String> {
        self.accept_file_with_scope(path, supported_exts, skipped_exts, false)
    }

    pub(super) fn accept_file_with_scope(
        &self,
        path: &Path,
        supported_exts: &[&str],
        skipped_exts: &mut HashMap<String, usize>,
        git_tracked: bool,
    ) -> Option<String> {
        let relative = path.strip_prefix(&self.project_root).ok()?;
        // Normalize to forward slashes so paths are consistent across
        // platforms and between different directory walkers on Windows.
        let rel_str = relative.to_string_lossy().replace('\\', "/");
        if !git_tracked && is_excluded(&rel_str, &self.config) {
            return None;
        }
        if !self.has_indexable_format(path, &rel_str, supported_exts) {
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            let ext_lower = ext.to_ascii_lowercase();
            if !ext_lower.is_empty() && !NON_SOURCE_EXTS.contains(&ext_lower.as_str()) {
                *skipped_exts.entry(ext_lower).or_insert(0) += 1;
            }
            return None;
        }
        let metadata = std::fs::metadata(path).ok()?;
        if metadata.len() > self.config.max_file_size {
            return None;
        }
        Some(rel_str)
    }

    /// File formats accepted by discovery, including extension aliases,
    /// manifest entries, basename artifacts, and bounded language detection.
    pub(super) fn has_indexable_format(
        &self,
        path: &Path,
        rel: &str,
        supported_exts: &[&str],
    ) -> bool {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        supported_exts.contains(&ext)
            || self
                .manifest()
                .is_some_and(|m| m.matches_local_file(rel) || m.language_for(rel).is_some())
            || crate::config::is_dependency_lockfile(path)
            || (self.config.language_detection.enabled
                && std::fs::metadata(path)
                    .is_ok_and(|m| m.is_file() && m.len() <= self.config.max_file_size)
                && crate::language_detection::detect_file(
                    &self.registry,
                    path,
                    self.config.language_detection,
                )
                .is_some())
    }
}

/// Detects git-tracked, indexable files that the hidden-directory filter
/// skipped. Returns a formatted warning string if any exist.
///
/// Mirrors the walker's pruning rule exactly (`scan_files_walkdir` /
/// `scan_files_with_gitignore`): a dot-prefixed *directory* blocks descent
/// unless that directory path itself matches an include glob or manifest
/// entry. Matching only the files inside (e.g. `.github/**` without a bare
/// `.github` entry) does not re-enable descent, so this check walks each
/// ancestor prefix the same way the walker does instead of testing the file
/// path — otherwise the warning would go silent in exactly that trap.
pub fn detect_skipped_hidden_dirs(
    project_root: &Path,
    config: &TokenSaveConfig,
    manifest: Option<&crate::project_manifest::CompiledManifest>,
    supported_exts: &[&str],
) -> Option<String> {
    let tracked = list_git_tracked_files(project_root, config)?;

    let mut dir_counts: HashMap<String, usize> = HashMap::new();
    // Sibling files share the same verdict, so evaluate the globs once per
    // parent directory instead of once per file. `Some(prefix)` = the hidden
    // ancestor the walker would prune at; `None` = reachable or deliberately
    // excluded.
    let mut dir_cache: HashMap<String, Option<String>> = HashMap::new();

    for rel_path in tracked.iter().map(String::as_str) {
        // Only count files an extractor could actually index; otherwise every
        // repo with a tracked `.github/workflows/*.yml` would warn.
        let ext = Path::new(rel_path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if !supported_exts.contains(&ext) {
            continue;
        }
        // File-level excludes are a deliberate opt-out; including the dir
        // would not index these files, so warning about them is a false
        // promise.
        if is_excluded(rel_path, config) {
            continue;
        }
        // Root-level dotfiles have no hidden ancestor directory.
        let Some((dirs, _file)) = rel_path.rsplit_once('/') else {
            continue;
        };

        let blocked = dir_cache.entry(dirs.to_string()).or_insert_with(|| {
            // Apply the walker's hidden-directory test at each ancestor prefix.
            let mut end = 0;
            for comp in dirs.split('/') {
                end += comp.len() + usize::from(end > 0);
                if !comp.starts_with('.') {
                    continue;
                }
                let prefix = &dirs[..end];
                // Explicitly excluded dirs are a deliberate opt-out, not a trap.
                if is_excluded_dir(prefix, config) {
                    return None;
                }
                let allowed = is_included(prefix, config)
                    || manifest.is_some_and(|m| {
                        m.matches_local_file(prefix) || m.local_dir_may_contain(prefix)
                    });
                if !allowed {
                    return Some(prefix.to_string());
                }
            }
            None
        });
        if let Some(prefix) = blocked {
            // `git ls-files` lists index entries that may not exist on disk
            // (sparse checkouts, deletions staged but not committed); the
            // walker never would have seen those, so don't warn about them.
            if !project_root.join(rel_path).is_file() {
                continue;
            }
            *dir_counts.entry(prefix.clone()).or_insert(0) += 1;
        }
    }

    if dir_counts.is_empty() {
        return None;
    }

    let total: usize = dir_counts.values().sum();
    let mut dir_vec: Vec<(String, usize)> = dir_counts.into_iter().collect();
    dir_vec.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let dir_summary = dir_vec
        .iter()
        .map(|(dir, count)| format!("{dir}: {count}"))
        .collect::<Vec<_>>()
        .join(", ");

    let top_dir = &dir_vec[0].0;
    let file_word = if total == 1 { "file" } else { "files" };

    Some(format!(
        "\x1b[33mwarning:\x1b[0m skipped {total} tracked {file_word} in hidden directories ({dir_summary}) — add \"{top_dir}\" and \"{top_dir}/**\" to include[] in .tokensave/config.json, then run `tokensave sync -f` to index them (or add \"{top_dir}/**\" to exclude[] to silence this warning)"
    ))
}

/// Compatibility entry point for hosts that report skipped tracked sources.
/// The built-in artifact exclusions now admit tracked files, so they no longer
/// trigger this warning.
pub fn detect_tracked_ambiguous_excludes(
    _project_root: &Path,
    _config: &TokenSaveConfig,
    _supported_exts: &[&str],
) -> Option<String> {
    None
}

impl TokenSave {
    /// Tracked files the index holds no `files` row for, in `git ls-files`
    /// order.
    ///
    /// A file gets a row when a language extractor handles its extension, or
    /// when the extension is listed in `artifact_extensions` (#323) — and a
    /// row is what makes a file reachable by literal search, which reads bytes
    /// and needs no parser. Everything else is tracked by git, invisible to
    /// the index, and therefore silently absent from a literal answer (#442).
    ///
    /// Deliberately *not* filtered by extension: `NON_SOURCE_EXTS` exists to
    /// keep asset noise out of the skipped-*language* diagnostic and contains
    /// `txt`, `xml`, `ini`, `conf` and `csv`, which are exactly the text
    /// formats a literal search might be looking in. Reporting every
    /// unindexed extension and letting the caller decide which are worth
    /// adding is honest; filtering them here would recreate the same silent
    /// gap one level down.
    ///
    /// Config `exclude` globs are applied, since an excluded file is a
    /// deliberate opt-out rather than an omission, and index entries with no
    /// file on disk (sparse checkouts, staged deletions) are dropped: the
    /// walker would never have seen those either.
    ///
    /// `None` when git cannot answer, so a caller can distinguish "nothing is
    /// missing" from "cannot tell".
    pub fn unindexed_tracked_files(
        &self,
        indexed: &std::collections::HashSet<&str>,
    ) -> Option<Vec<String>> {
        let tracked = list_git_tracked_files(&self.project_root, &self.config)?;
        Some(
            tracked
                .into_iter()
                .filter(|path| !indexed.contains(path.as_str()))
                .filter(|path| crate::config::path_exclusion(path, &self.config, true).is_none())
                .filter(|path| self.project_root.join(path).is_file())
                .collect(),
        )
    }

    /// Returns the artifact extensions actually in effect for this project.
    ///
    /// An extension a language extractor already handles is dropped: the symbol
    /// pass owns those files and records them with their symbols, so listing
    /// one here would only race the two passes to write the same row.
    pub(crate) fn artifact_extensions(&self) -> Vec<String> {
        let supported = self.registry.supported_extensions();
        self.config
            .artifact_extensions
            .iter()
            .map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
            .filter(|ext| !ext.is_empty() && !supported.contains(&ext.as_str()))
            .collect()
    }

    /// Splits scanned paths into source files and artifacts.
    ///
    /// Artifacts are never handed to the extractor: they have no symbols by
    /// definition, and routing them through extraction would mean teaching both
    /// the in-process and subprocess paths to return an empty result.
    ///
    /// A path is an artifact when its extension is configured as one or when
    /// its basename names a dependency lockfile (`is_dependency_lockfile`):
    /// the lockfile's `.hcl` extension is deliberately not an artifact
    /// extension, since that would classify every HCL document as one.
    pub(crate) fn partition_artifacts(
        &self,
        files: Vec<String>,
        artifact_exts: &[String],
    ) -> (Vec<String>, Vec<String>) {
        // The manifest is consulted whether or not detection is on: an
        // explicit language override outranks an artifact extension on its
        // own (#725), independently of the detector (#727).
        let manifest = self.manifest();
        files.into_iter().partition(|path| {
            if manifest
                .as_ref()
                .is_some_and(|m| m.language_for(path).is_some())
            {
                return true;
            }
            let path_ref = std::path::Path::new(path);
            let artifact = crate::config::is_dependency_lockfile(path_ref)
                || path_ref
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| artifact_exts.contains(&ext.to_ascii_lowercase()));
            if !artifact {
                return true;
            }
            // Preserve the old artifact fast path unless detection was opted in.
            if !self.config.language_detection.enabled {
                return false;
            }
            // The detector only promotes a file the extension registry cannot
            // handle on its own. A registered extension keeps its artifact
            // fallback, so enabling detection does not turn every `README.md`
            // or `.sql` file into indexed source.
            self.registry.extractor_for_file(path).is_none()
                && crate::language_detection::detect_file(
                    &self.registry,
                    &self.project_root.join(path),
                    self.config.language_detection,
                )
                .is_some()
        })
    }

    /// Builds the `files` row for an artifact, hashing it like any other file.
    ///
    /// The hash and stat are what incremental sync compares against, so an
    /// artifact whose row omitted them would be re-processed on every sync.
    fn artifact_file_record(&self, rel_path: &str) -> Option<FileRecord> {
        let abs_path = self.project_root.join(rel_path);
        let source = sync::read_source_file(&abs_path).ok()?;
        if source.contains('\0') {
            return None;
        }
        let (modified_at, size) = sync::file_stat(&abs_path)
            .unwrap_or_else(|| (current_timestamp(), source.len() as u64));
        Some(FileRecord {
            path: rel_path.to_string(),
            content_hash: sync::content_hash(&source),
            size,
            modified_at,
            indexed_at: current_timestamp(),
            node_count: 0,
            kind: FileKind::Artifact,
        })
    }

    /// Builds `files` rows for every artifact path, in parallel.
    fn artifact_file_records(&self, paths: &[String]) -> Result<Vec<FileRecord>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        self.cpu_usage().run(|| {
            paths
                .par_iter()
                .filter_map(|path| self.artifact_file_record(path))
                .collect()
        })
    }

    /// Resolves an edit tool's `path` (or a symbol's DB-recorded relative
    /// path) to the absolute filesystem location that should actually be
    /// read/written, plus — when that location falls under the *indexed*
    /// project root — the root-relative path used as the DB reindex key.
    ///
    /// Resolution rules:
    ///
    /// - An **absolute** `path` is taken as given; a **relative** `path`
    ///   resolves against `root_override` when given (a worktree caller's
    ///   per-call retarget), falling back to the indexed project root. This
    ///   keeps a caller working in a git worktree from having edits silently
    ///   redirected into the primary checkout.
    /// - The result, with symlinks and `..` resolved, must lie inside the
    ///   indexed project root or inside another worktree of the same git
    ///   repository, and not inside `.git` or tokensave's state (#866; see
    ///   [`check_edit_target`]). Anything else is refused with an error, so
    ///   an absolute path, a `..` escape, a symlink or a `project_root`
    ///   override cannot point an edit at an arbitrary file.
    /// - One exception keeps the edit scope equal to the index scope: the
    ///   indexer follows a symlink inside the root into a tree outside it
    ///   (#34), so a file the index tracks under a plain root-relative path
    ///   (no `..`) stays editable through that link, unless it resolves
    ///   into a `.git` directory.
    /// - The DB reindex key is only populated when the target is under the
    ///   indexed project root; writes to another worktree skip reindexing
    ///   since the DB has no record of that tree.
    ///
    /// The check and the caller's later read and write are not atomic: a
    /// symlink swapped in between them is followed.
    pub(crate) async fn resolve_edit_target(
        &self,
        path: &str,
        root_override: Option<&str>,
    ) -> Result<(PathBuf, Option<String>)> {
        let p = Path::new(path);
        let abs_path = if p.is_absolute() {
            p.to_path_buf()
        } else {
            match root_override {
                Some(root) => Path::new(root).join(p),
                None => self.project_root.join(p),
            }
        };
        let refuse = |reason: String| TokenSaveError::Config {
            message: format!("refusing to edit {path}: {reason}"),
        };
        let canonical_root = self
            .project_root
            .canonicalize()
            .map_err(|e| refuse(format!("cannot resolve the project root: {e}")))?;
        let target = canonicalize_edit_target(&abs_path)
            .map_err(|e| refuse(format!("cannot resolve {}: {e}", abs_path.display())))?;
        let state_dir = crate::config::get_tokensave_dir(&self.project_root);
        let refusal = match check_edit_target(&target, &canonical_root, &state_dir, || {
            crate::worktree::repository_worktree_roots(&self.project_root)
        }) {
            Ok(rel_for_index) => return Ok((abs_path, rel_for_index)),
            Err(refusal) => refusal,
        };
        if refusal == EditRefusal::Outside {
            if let Some(key) = self.indexed_link_key(&abs_path, &target, &state_dir).await {
                return Ok((abs_path, Some(key)));
            }
        }
        Err(refuse(refusal.reason().to_string()))
    }

    /// The index key of `abs` when it names a file the index tracks through a
    /// symlink inside the project root that leads outside it (#34), and
    /// `target`, its resolved form, is not inside a `.git` directory. See
    /// [`Self::resolve_edit_target`].
    async fn indexed_link_key(
        &self,
        abs: &Path,
        target: &Path,
        state_dir: &Path,
    ) -> Option<String> {
        let rel = lexical_project_rel(abs, &self.project_root)?;
        let into_git = target
            .components()
            .any(|component| component.as_os_str().eq_ignore_ascii_case(".git"));
        if into_git || protected_edit_path(rel, target, state_dir).is_some() {
            return None;
        }
        let key = crate::tokensave::normalize_rel_path(&rel.to_string_lossy());
        match self.db.get_file(&key).await {
            Ok(Some(_)) => Some(key),
            _ => None,
        }
    }

    async fn rebuild_rails_routes_best_effort(&self, ruby_changed: bool) {
        if ruby_changed {
            if let Err(error) = self.db.invalidate_rails_routes().await {
                eprintln!("[tokensave] Rails route invalidation failed: {error}");
                return;
            }
        }
        if let Err(error) = self.db.rebuild_rails_routes().await {
            eprintln!("[tokensave] Rails route wiring pending: {error}");
        }
    }

    /// Re-indexes a single file after an edit.
    ///
    /// Goes through `sync_single_files`, the path `sync` takes for a changed
    /// file: extract, then resolve what the file touched. Deleting the file's
    /// nodes drops every edge into them, including calls from other files, so
    /// re-inserting nodes and unresolved refs without resolving them left the
    /// file's symbols with no callers, and a later `sync` saw the new hash and
    /// never brought them back (the cause #633 fixed for `tokensave_rename`).
    pub(crate) async fn reindex_file(&self, file_path: &str) -> Result<()> {
        let _lock = try_acquire_sync_lock(&self.project_root)?;
        self.sync_single_files(&[file_path.to_string()]).await
    }

    /// Creates `path` with `content` and indexes it (`tokensave_create_file`,
    /// #920).
    ///
    /// Stricter than [`Self::resolve_edit_target`]: the file must land inside
    /// the indexed project root, so a path in another git worktree, a `..`
    /// component and a symlink leaving the root are refused (see
    /// [`resolve_new_file_target`]). An existing file is replaced only with
    /// `overwrite`; a directory or a symlink never is. Content is bounded by
    /// the project's `max_file_size`, the largest file the index accepts.
    ///
    /// Refusals come back as `success: false` with a message, like the other
    /// edit tools; only I/O failures after the checks are errors.
    ///
    /// The checks and the write are not atomic: a symlink created in a parent
    /// directory between them is followed. Without `overwrite` the write uses
    /// `create_new`, so an existing file is never replaced by that race.
    pub async fn create_file(
        &self,
        path: &str,
        content: &str,
        overwrite: bool,
    ) -> Result<crate::types::CreateFileResult> {
        let refuse = |message: String| crate::types::CreateFileResult {
            success: false,
            file_path: path.to_string(),
            resolved_path: String::new(),
            bytes: 0,
            overwritten: false,
            indexed: false,
            message,
            digest: String::new(),
        };
        if content.len() as u64 > self.config.max_file_size {
            return Ok(refuse(format!(
                "content is {} bytes, over the project's max_file_size of {} bytes",
                content.len(),
                self.config.max_file_size
            )));
        }
        let state_dir = crate::config::get_tokensave_dir(&self.project_root);
        let (abs_path, rel_path) =
            match resolve_new_file_target(&self.project_root, &state_dir, path) {
                Ok(target) => target,
                Err(reason) => return Ok(refuse(reason)),
            };
        let resolved_path = abs_path.to_string_lossy().into_owned();
        let existing = std::fs::symlink_metadata(&abs_path).ok();
        if let Some(meta) = &existing {
            let reason = if meta.file_type().is_symlink() {
                Some("the target is a symlink; it is never replaced")
            } else if meta.is_dir() {
                Some("the target is a directory")
            } else if !overwrite {
                Some("the file exists; pass overwrite: true to replace it")
            } else {
                None
            };
            if let Some(reason) = reason {
                let mut refused = refuse(format!("{reason}: {rel_path}"));
                refused.file_path = rel_path;
                refused.resolved_path = resolved_path;
                return Ok(refused);
            }
        }

        if let Some(parent) = abs_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| TokenSaveError::Config {
                message: format!("failed to create {}: {e}", parent.display()),
            })?;
        }
        let write = || -> std::io::Result<()> {
            use std::io::Write as _;
            let mut options = std::fs::OpenOptions::new();
            options.write(true);
            if overwrite {
                options.create(true).truncate(true);
            } else {
                options.create_new(true);
            }
            let mut file = options.open(&abs_path)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()
        };
        write().map_err(|e| TokenSaveError::Config {
            message: format!("failed to write {resolved_path}: {e}"),
        })?;
        let digest = crate::context::read_cache::digest_bytes(content.as_bytes());
        let overwritten = existing.is_some();

        // The write landed; a reindex failure is reported, not raised, so the
        // caller does not retry a write that already happened (#563).
        let (indexed, message) = match self.reindex_file(&rel_path).await {
            Ok(()) => {
                let indexed = self.db.get_file(&rel_path).await?.is_some();
                let message = if indexed {
                    "file written and indexed"
                } else {
                    "file written; not indexed (tokensave does not index this kind of file)"
                };
                (indexed, message.to_string())
            }
            Err(e) => (false, format!("file written but reindex failed: {e}")),
        };
        Ok(crate::types::CreateFileResult {
            success: true,
            file_path: rel_path,
            resolved_path,
            bytes: content.len(),
            overwritten,
            indexed,
            message,
            digest,
        })
    }

    /// 1-based inclusive line range covered by a byte span in `source`.
    fn byte_span_lines(source: &str, start: usize, end: usize) -> (u32, u32) {
        let start_line = source[..start].bytes().filter(|&b| b == b'\n').count() as u32 + 1;
        let mut end_line = source[..end].bytes().filter(|&b| b == b'\n').count() as u32 + 1;
        if end > start && source.as_bytes()[end - 1] == b'\n' {
            end_line = end_line.saturating_sub(1);
        }
        (start_line, end_line.max(start_line))
    }

    /// Performs a single string replacement.
    /// Fails if `old_str` is not found or matches more than once.
    ///
    /// `root_override` retargets resolution of a *relative* `path` to a
    /// directory other than the indexed project root (e.g. a git worktree).
    /// An absolute `path` is always honored verbatim regardless of this
    /// parameter. See [`Self::resolve_edit_target`] for full semantics.
    pub async fn str_replace(
        &self,
        path: &str,
        old_str: &str,
        new_str: &str,
        root_override: Option<&str>,
    ) -> Result<EditResult> {
        let (abs_path, rel_path) = self.resolve_edit_target(path, root_override).await?;
        let resolved_path = abs_path.to_string_lossy().to_string();
        let display_path = rel_path.clone().unwrap_or_else(|| resolved_path.clone());

        let source = std::fs::read_to_string(&abs_path).map_err(|e| TokenSaveError::Config {
            message: format!("failed to read {resolved_path}: {e}"),
        })?;

        let matches: Vec<_> = source.match_indices(old_str).collect();
        match matches.len() {
            0 => {
                let needle = crate::text::utf8_prefix_at_or_before(old_str, 20);
                let nearest = source
                    .lines()
                    .find(|line| line.contains(needle))
                    .map(str::to_string);
                return Ok(EditResult {
                    success: false,
                    file_path: display_path,
                    resolved_path,
                    matched_str: old_str.to_string(),
                    new_str: new_str.to_string(),
                    message: format!("old_str not found in {path}"),
                    changed_lines: (0, 0),
                    digest: String::new(),
                    nearest,
                });
            }
            1 => {}
            n => {
                return Ok(EditResult {
                    success: false,
                    file_path: display_path,
                    resolved_path,
                    matched_str: old_str.to_string(),
                    new_str: new_str.to_string(),
                    message: format!("old_str matches {n} times, must match exactly once"),
                    changed_lines: (0, 0),
                    digest: String::new(),
                    nearest: None,
                })
            }
        }

        let match_start = matches[0].0;
        let modified = source.replacen(old_str, new_str, 1);

        tokio::fs::write(&abs_path, &modified)
            .await
            .map_err(|e| TokenSaveError::Config {
                message: format!("failed to write {resolved_path}: {e}"),
            })?;

        let changed_lines =
            Self::byte_span_lines(&source, match_start, match_start + old_str.len());
        let digest = crate::context::read_cache::digest_bytes(modified.as_bytes());

        if let Some(rel) = &rel_path {
            if let Err(e) = self.reindex_file(rel).await {
                // The write landed; do not report a bare failure that makes
                // the caller think nothing changed and retry (#563).
                return Ok(EditResult {
                    success: false,
                    file_path: display_path,
                    resolved_path,
                    matched_str: old_str.to_string(),
                    new_str: new_str.to_string(),
                    message: format!("write landed but reindex failed: {e}"),
                    changed_lines,
                    digest,
                    nearest: None,
                });
            }
        }

        Ok(EditResult {
            success: true,
            file_path: display_path,
            resolved_path,
            matched_str: old_str.to_string(),
            new_str: new_str.to_string(),
            message: "replacement successful".to_string(),
            changed_lines,
            digest,
            nearest: None,
        })
    }

    /// Applies multiple string replacements atomically.
    /// Fails if any `old_str` doesn't match exactly once.
    ///
    /// `root_override` retargets resolution of a *relative* `path` to a
    /// directory other than the indexed project root (e.g. a git worktree).
    /// An absolute `path` is always honored verbatim regardless of this
    /// parameter. See [`Self::resolve_edit_target`] for full semantics.
    pub async fn multi_str_replace(
        &self,
        path: &str,
        replacements: &[(&str, &str)],
        root_override: Option<&str>,
    ) -> Result<MultiEditResult> {
        let (abs_path, rel_path) = self.resolve_edit_target(path, root_override).await?;
        let resolved_path = abs_path.to_string_lossy().to_string();
        let display_path = rel_path.clone().unwrap_or_else(|| resolved_path.clone());

        let source = std::fs::read_to_string(&abs_path).map_err(|e| TokenSaveError::Config {
            message: format!("failed to read {resolved_path}: {e}"),
        })?;

        for (old, _) in replacements {
            let count = source.matches(old).count();
            if count != 1 {
                return Ok(MultiEditResult {
                    success: false,
                    file_path: display_path,
                    resolved_path,
                    applied_count: 0,
                    message: format!(
                        "replacement '{}' matches {} times, must match exactly once",
                        crate::text::utf8_prefix_at_or_before(old, 20),
                        count
                    ),
                });
            }
        }

        let mut modified = source;
        for (old, new) in replacements {
            modified = modified.replacen(old, new, 1);
        }

        tokio::fs::write(&abs_path, &modified)
            .await
            .map_err(|e| TokenSaveError::Config {
                message: format!("failed to write {resolved_path}: {e}"),
            })?;

        if let Some(rel) = &rel_path {
            self.reindex_file(rel).await?;
        }

        Ok(MultiEditResult {
            success: true,
            file_path: display_path,
            resolved_path,
            applied_count: replacements.len(),
            message: format!("applied {} replacements", replacements.len()),
        })
    }

    /// Inserts content before or after a unique anchor.
    /// Anchor can be a string or 1-indexed line number.
    ///
    /// `root_override` retargets resolution of a *relative* `path` to a
    /// directory other than the indexed project root (e.g. a git worktree).
    /// An absolute `path` is always honored verbatim regardless of this
    /// parameter. See [`Self::resolve_edit_target`] for full semantics.
    pub async fn insert_at(
        &self,
        path: &str,
        anchor: &str,
        content: &str,
        before: bool,
        root_override: Option<&str>,
    ) -> Result<InsertResult> {
        let (abs_path, rel_path) = self.resolve_edit_target(path, root_override).await?;
        let resolved_path = abs_path.to_string_lossy().to_string();
        let display_path = rel_path.clone().unwrap_or_else(|| resolved_path.clone());

        let source = std::fs::read_to_string(&abs_path).map_err(|e| TokenSaveError::Config {
            message: format!("failed to read {resolved_path}: {e}"),
        })?;

        let lines: Vec<&str> = source.lines().collect();

        let anchor_line = if anchor.chars().all(|c| c.is_ascii_digit()) {
            let line_num: usize = anchor.parse().map_err(|_| TokenSaveError::Config {
                message: format!("invalid line number: {anchor}"),
            })?;
            if line_num == 0 || line_num > lines.len() {
                return Ok(InsertResult {
                    success: false,
                    file_path: display_path,
                    resolved_path,
                    anchor_line: line_num as u32,
                    content: content.to_string(),
                    before,
                    message: format!(
                        "line number {line_num} out of range (file has {} lines)",
                        lines.len()
                    ),
                    changed_lines: (0, 0),
                    digest: String::new(),
                    nearest: None,
                });
            }
            line_num - 1
        } else {
            let anchor_prefix = crate::text::utf8_prefix_at_or_before(anchor, 100);
            let matching_lines: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(_, line)| line.contains(anchor_prefix))
                .map(|(i, _)| i)
                .collect();

            if matching_lines.is_empty() {
                let nearest = lines
                    .iter()
                    .find(|line| line.contains(anchor_prefix))
                    .map(|line| (*line).to_string());
                return Ok(InsertResult {
                    success: false,
                    file_path: display_path,
                    resolved_path,
                    anchor_line: 0,
                    content: content.to_string(),
                    before,
                    message: format!("anchor '{anchor}' not found"),
                    changed_lines: (0, 0),
                    digest: String::new(),
                    nearest,
                });
            }
            if matching_lines.len() > 1 {
                return Ok(InsertResult {
                    success: false,
                    file_path: display_path,
                    resolved_path,
                    anchor_line: matching_lines.len() as u32,
                    content: content.to_string(),
                    before,
                    message: format!(
                        "anchor '{anchor}' matches {} lines, must match exactly one",
                        matching_lines.len()
                    ),
                    changed_lines: (0, 0),
                    digest: String::new(),
                    nearest: None,
                });
            }
            matching_lines[0]
        };

        let insert_idx = if before { anchor_line } else { anchor_line + 1 };
        let mut new_lines: Vec<&str> = lines[..insert_idx].to_vec();
        new_lines.push(content);
        new_lines.extend_from_slice(&lines[insert_idx..]);
        let mut modified = new_lines.join("\n");
        if source.ends_with('\n') {
            modified.push('\n');
        }

        tokio::fs::write(&abs_path, &modified)
            .await
            .map_err(|e| TokenSaveError::Config {
                message: format!("failed to write {resolved_path}: {e}"),
            })?;

        if let Some(rel) = &rel_path {
            self.reindex_file(rel).await?;
        }

        let start_line = if before {
            (anchor_line + 1) as u32
        } else {
            (anchor_line + 2) as u32
        };
        let end_line = start_line + content.matches('\n').count() as u32;
        let changed_lines = (start_line, end_line);
        let digest = crate::context::read_cache::digest_bytes(modified.as_bytes());
        Ok(InsertResult {
            success: true,
            file_path: display_path,
            resolved_path,
            anchor_line: (anchor_line + 1) as u32,
            content: content.to_string(),
            before,
            message: format!("inserted at line {}", anchor_line + 1),
            changed_lines,
            digest,
            nearest: None,
        })
    }

    /// Replaces the full source of a named symbol (function, method, struct,
    /// etc.) with `new_source`. Resolves the symbol via exact qualified-name
    /// match — if the name is ambiguous, callable definitions win; if still
    /// ambiguous after that filter, the edit is refused so we don't clobber
    /// the wrong site.
    ///
    /// `root_override` retargets where the symbol's (index-relative) file
    /// path is written to — e.g. a git worktree that shares the same
    /// relative layout as the indexed project root but lives at a different
    /// absolute location. See [`Self::resolve_edit_target`] for semantics.
    pub async fn replace_symbol(
        &self,
        symbol: &str,
        new_source: &str,
        root_override: Option<&str>,
    ) -> Result<EditResult> {
        let target = resolve_symbol_for_edit(self, symbol).await?;
        let (abs_path, rel_path) = self
            .resolve_edit_target(&target.file_path, root_override)
            .await?;
        let resolved_path = abs_path.to_string_lossy().to_string();
        let display_path = rel_path.clone().unwrap_or_else(|| resolved_path.clone());
        let source = std::fs::read_to_string(&abs_path).map_err(|e| TokenSaveError::Config {
            message: format!("failed to read {resolved_path}: {e}"),
        })?;
        let lines: Vec<&str> = source.lines().collect();
        let start = target.start_line as usize;
        let end_inclusive = (target.end_line as usize).min(lines.len().saturating_sub(1));
        if start >= lines.len() || start > end_inclusive {
            return Ok(EditResult {
                success: false,
                file_path: display_path,
                resolved_path,
                matched_str: symbol.to_string(),
                new_str: String::new(),
                message: format!(
                    "symbol range [{}..={}] out of bounds for {}-line file",
                    target.start_line,
                    target.end_line,
                    lines.len()
                ),
                changed_lines: (0, 0),
                digest: String::new(),
                nearest: None,
            });
        }
        let trailing_newline = source.ends_with('\n');
        let mut rebuilt: Vec<String> = Vec::with_capacity(lines.len());
        rebuilt.extend(lines[..start].iter().map(|s| (*s).to_string()));
        rebuilt.push(new_source.trim_end_matches('\n').to_string());
        rebuilt.extend(lines[end_inclusive + 1..].iter().map(|s| (*s).to_string()));
        let mut modified = rebuilt.join("\n");
        if trailing_newline {
            modified.push('\n');
        }
        tokio::fs::write(&abs_path, &modified)
            .await
            .map_err(|e| TokenSaveError::Config {
                message: format!("failed to write {resolved_path}: {e}"),
            })?;
        if let Some(rel) = &rel_path {
            self.reindex_file(rel).await?;
        }
        let changed_lines = (target.start_line + 1, target.end_line + 1);
        let digest = crate::context::read_cache::digest_bytes(modified.as_bytes());
        Ok(EditResult {
            success: true,
            file_path: display_path,
            resolved_path,
            matched_str: format!("{} ({})", target.name, target.kind.as_str()),
            new_str: new_source.to_string(),
            message: format!(
                "replaced {}:{}-{}",
                target.file_path,
                target.start_line + 1,
                target.end_line + 1
            ),
            changed_lines,
            digest,
            nearest: None,
        })
    }

    /// Deletes a named symbol, including its leading doc comment/attribute
    /// block and one adjacent blank line. Resolves the symbol via exact
    /// qualified-name match — if the name is ambiguous, callable definitions
    /// win; if still ambiguous after that filter, the edit is refused so we
    /// don't clobber the wrong site.
    ///
    /// `root_override` retargets where the symbol's (index-relative) file
    /// path is written to — e.g. a git worktree that shares the same
    /// relative layout as the indexed project root but lives at a different
    /// absolute location. See [`Self::resolve_edit_target`] for semantics.
    pub async fn delete_symbol(
        &self,
        symbol: &str,
        include_doc_comment: bool,
        root_override: Option<&str>,
    ) -> Result<EditResult> {
        let target = resolve_symbol_for_edit(self, symbol).await?;
        let (abs_path, rel_path) = self
            .resolve_edit_target(&target.file_path, root_override)
            .await?;
        let resolved_path = abs_path.to_string_lossy().to_string();
        let display_path = rel_path.clone().unwrap_or_else(|| resolved_path.clone());
        let source = std::fs::read_to_string(&abs_path).map_err(|e| TokenSaveError::Config {
            message: format!("failed to read {resolved_path}: {e}"),
        })?;
        let lines: Vec<&str> = source.lines().collect();
        let mut start = if include_doc_comment {
            target.attrs_start_line as usize
        } else {
            target.start_line as usize
        };
        if include_doc_comment {
            // `attrs_start_line` covers attributes but not every language's
            // doc-comment marker, so scan upward for a contiguous doc-comment
            // block directly above the symbol and include it when present.
            let mut doc_start = target.start_line as usize;
            while doc_start > 0 {
                let line = lines[doc_start - 1].trim();
                if line.starts_with("///")
                    || line.starts_with("/**")
                    || line.starts_with("/*")
                    || line.starts_with('#')
                    || line.starts_with("--")
                    || line.starts_with(';')
                    || line.starts_with('\'')
                    || line.starts_with('"')
                {
                    doc_start -= 1;
                } else {
                    break;
                }
            }
            start = start.min(doc_start);
        }
        let end_inclusive = (target.end_line as usize).min(lines.len().saturating_sub(1));
        if start >= lines.len() || start > end_inclusive {
            return Ok(EditResult {
                success: false,
                file_path: display_path,
                resolved_path,
                matched_str: symbol.to_string(),
                new_str: String::new(),
                message: format!(
                    "symbol range [{}..={}] out of bounds for {}-line file",
                    target.start_line,
                    target.end_line,
                    lines.len()
                ),
                changed_lines: (0, 0),
                digest: String::new(),
                nearest: None,
            });
        }
        let mut remove_start = start;
        let mut remove_end = end_inclusive;
        if remove_end + 1 < lines.len() && lines[remove_end + 1].trim().is_empty() {
            remove_end += 1;
        } else if remove_start > 0 && lines[remove_start - 1].trim().is_empty() {
            remove_start -= 1;
        }
        let mut rebuilt: Vec<String> = Vec::with_capacity(lines.len());
        rebuilt.extend(lines[..remove_start].iter().map(|s| (*s).to_string()));
        rebuilt.extend(lines[remove_end + 1..].iter().map(|s| (*s).to_string()));
        let mut modified = rebuilt.join("\n");
        if source.ends_with('\n') && !rebuilt.is_empty() {
            modified.push('\n');
        }
        tokio::fs::write(&abs_path, &modified)
            .await
            .map_err(|e| TokenSaveError::Config {
                message: format!("failed to write {resolved_path}: {e}"),
            })?;
        if let Some(rel) = &rel_path {
            self.reindex_file(rel).await?;
        }
        let digest = crate::context::read_cache::digest_bytes(modified.as_bytes());
        Ok(EditResult {
            success: true,
            file_path: display_path,
            resolved_path,
            matched_str: symbol.to_string(),
            new_str: String::new(),
            message: format!(
                "deleted {}:{}-{}",
                target.file_path,
                remove_start + 1,
                remove_end + 1
            ),
            changed_lines: ((remove_start + 1) as u32, (remove_end + 1) as u32),
            digest,
            nearest: None,
        })
    }

    /// Replaces a contiguous 1-based inclusive line range in a file with
    /// `new_content`. `expected_digest` (from `tokensave_read`) makes a stale
    /// range fail instead of corrupting the file; `new_content: ""` deletes
    /// the block.
    ///
    /// `root_override` retargets resolution of a *relative* `path` to a
    /// directory other than the indexed project root (e.g. a git worktree).
    /// An absolute `path` is always honored verbatim regardless of this
    /// parameter. See [`Self::resolve_edit_target`] for full semantics.
    pub async fn replace_lines(
        &self,
        path: &str,
        start: u32,
        end: u32,
        new_content: &str,
        expected_digest: Option<&str>,
        root_override: Option<&str>,
    ) -> Result<LineReplaceResult> {
        let (abs_path, rel_path) = self.resolve_edit_target(path, root_override).await?;
        let resolved_path = abs_path.to_string_lossy().to_string();
        let display_path = rel_path.clone().unwrap_or_else(|| resolved_path.clone());
        let source = std::fs::read_to_string(&abs_path).map_err(|e| TokenSaveError::Config {
            message: format!("failed to read {resolved_path}: {e}"),
        })?;
        let before_digest = crate::context::read_cache::digest_bytes(source.as_bytes());
        if let Some(expected) = expected_digest {
            if before_digest != expected {
                return Ok(LineReplaceResult {
                    success: false,
                    file_path: display_path,
                    resolved_path,
                    changed_lines: (0, 0),
                    digest: before_digest.clone(),
                    message: format!("digest mismatch: expected {expected}, got {before_digest}"),
                });
            }
        }
        let lines: Vec<&str> = source.lines().collect();
        let start_idx = start.saturating_sub(1) as usize;
        let end_idx = (end as usize).min(lines.len());
        if start == 0 || start_idx >= lines.len() || start_idx >= end_idx {
            return Ok(LineReplaceResult {
                success: false,
                file_path: display_path,
                resolved_path,
                changed_lines: (0, 0),
                digest: before_digest,
                message: format!(
                    "line range {start}-{end} out of bounds (file has {} lines)",
                    lines.len()
                ),
            });
        }
        let trailing_newline = source.ends_with('\n');
        let mut rebuilt: Vec<String> = Vec::with_capacity(lines.len());
        rebuilt.extend(lines[..start_idx].iter().map(|s| (*s).to_string()));
        let replacement = new_content.trim_end_matches('\n');
        if !replacement.is_empty() {
            rebuilt.push(replacement.to_string());
        }
        rebuilt.extend(lines[end_idx..].iter().map(|s| (*s).to_string()));
        let mut modified = rebuilt.join("\n");
        // Deleting the whole file leaves `rebuilt` empty; do not invent a
        // trailing newline for an empty result (#564).
        if trailing_newline && !modified.is_empty() {
            modified.push('\n');
        }
        tokio::fs::write(&abs_path, &modified)
            .await
            .map_err(|e| TokenSaveError::Config {
                message: format!("failed to write {resolved_path}: {e}"),
            })?;
        if let Some(rel) = &rel_path {
            self.reindex_file(rel).await?;
        }
        let digest = crate::context::read_cache::digest_bytes(modified.as_bytes());
        Ok(LineReplaceResult {
            success: true,
            file_path: display_path,
            resolved_path,
            changed_lines: (start, end),
            digest,
            message: format!("replaced lines {start}-{end}"),
        })
    }

    /// Inserts `content` immediately before or after a named symbol. `position`
    /// is one of `"before"` or `"after"`. Uses the same resolution logic as
    /// `replace_symbol`.
    ///
    /// `root_override` retargets where the symbol's (index-relative) file
    /// path is written to. See [`Self::resolve_edit_target`] for semantics.
    pub async fn insert_at_symbol(
        &self,
        symbol: &str,
        content: &str,
        position: &str,
        root_override: Option<&str>,
    ) -> Result<InsertResult> {
        let before = match position {
            "before" => true,
            "after" => false,
            other => {
                return Err(TokenSaveError::Config {
                    message: format!("position must be \"before\" or \"after\", got {other:?}"),
                });
            }
        };
        let target = resolve_symbol_for_edit(self, symbol).await?;
        let (abs_path, rel_path) = self
            .resolve_edit_target(&target.file_path, root_override)
            .await?;
        let resolved_path = abs_path.to_string_lossy().to_string();
        let display_path = rel_path.clone().unwrap_or_else(|| resolved_path.clone());
        let source = std::fs::read_to_string(&abs_path).map_err(|e| TokenSaveError::Config {
            message: format!("failed to read {resolved_path}: {e}"),
        })?;
        let lines: Vec<&str> = source.lines().collect();
        let anchor_line = if before {
            target.start_line as usize
        } else {
            (target.end_line as usize).saturating_add(1)
        };
        if anchor_line > lines.len() {
            return Ok(InsertResult {
                success: false,
                file_path: display_path,
                resolved_path,
                anchor_line: anchor_line as u32,
                content: content.to_string(),
                before,
                message: format!("anchor line {anchor_line} past EOF ({})", lines.len()),
                changed_lines: (0, 0),
                digest: String::new(),
                nearest: None,
            });
        }
        let trailing_newline = source.ends_with('\n');
        let mut rebuilt: Vec<String> = Vec::with_capacity(lines.len() + 1);
        rebuilt.extend(lines[..anchor_line].iter().map(|s| (*s).to_string()));
        rebuilt.push(content.trim_end_matches('\n').to_string());
        rebuilt.extend(lines[anchor_line..].iter().map(|s| (*s).to_string()));
        let mut modified = rebuilt.join("\n");
        if trailing_newline {
            modified.push('\n');
        }
        tokio::fs::write(&abs_path, &modified)
            .await
            .map_err(|e| TokenSaveError::Config {
                message: format!("failed to write {resolved_path}: {e}"),
            })?;
        if let Some(rel) = &rel_path {
            self.reindex_file(rel).await?;
        }
        let start_line = (anchor_line + 1) as u32;
        let end_line = start_line + content.matches('\n').count() as u32;
        let changed_lines = (start_line, end_line);
        let digest = crate::context::read_cache::digest_bytes(modified.as_bytes());
        Ok(InsertResult {
            success: true,
            file_path: display_path,
            resolved_path,
            anchor_line: (anchor_line + 1) as u32,
            content: content.to_string(),
            before,
            message: format!(
                "inserted {} {} ({}) at line {}",
                position,
                target.name,
                target.kind.as_str(),
                anchor_line + 1
            ),
            changed_lines,
            digest,
            nearest: None,
        })
    }

    /// Performs structural rewrite using ast-grep CLI.
    ///
    /// `root_override` retargets resolution of a *relative* `path` to a
    /// directory other than the indexed project root (e.g. a git worktree).
    /// An absolute `path` is always honored verbatim regardless of this
    /// parameter. See [`Self::resolve_edit_target`] for full semantics.
    pub async fn ast_grep_rewrite(
        &self,
        path: &str,
        pattern: &str,
        rewrite: &str,
        root_override: Option<&str>,
    ) -> Result<AstGrepResult> {
        use std::process::Command;

        let (abs_path, rel_path) = self.resolve_edit_target(path, root_override).await?;
        let resolved_path = abs_path.to_string_lossy().to_string();
        let display_path = rel_path.clone().unwrap_or_else(|| resolved_path.clone());

        let check_output = Command::new("ast-grep")
            .args(["--version"])
            .stdin(std::process::Stdio::null())
            .output();

        if check_output.is_err() {
            if can_use_literal_rewrite_fallback(pattern) {
                let mut source = std::fs::read_to_string(&abs_path).map_err(TokenSaveError::Io)?;
                if !source.contains(pattern) {
                    return Ok(AstGrepResult {
                        success: false,
                        file_path: display_path,
                        resolved_path,
                        pattern: pattern.to_string(),
                        rewrite: rewrite.to_string(),
                        message: "pattern not found (built-in literal fallback)".to_string(),
                    });
                }
                source = source.replace(pattern, rewrite);
                std::fs::write(&abs_path, source).map_err(TokenSaveError::Io)?;
                if let Some(rel) = &rel_path {
                    self.reindex_file(rel).await?;
                }
                return Ok(AstGrepResult {
                    success: true,
                    file_path: display_path,
                    resolved_path,
                    pattern: pattern.to_string(),
                    rewrite: rewrite.to_string(),
                    message: "literal rewrite completed using built-in fallback".to_string(),
                });
            }
            return Ok(AstGrepResult {
                success: false,
                file_path: display_path,
                resolved_path,
                pattern: pattern.to_string(),
                rewrite: rewrite.to_string(),
                message: "ast-grep is not installed and this pattern needs SGPattern matching. Simple literal rewrites are handled by the built-in fallback.".to_string(),
            });
        }

        let output = Command::new("ast-grep")
            .stdin(std::process::Stdio::null())
            .args([
                "run",
                "-p",
                pattern,
                "-r",
                rewrite,
                "-U",
                abs_path.to_string_lossy().as_ref(),
            ])
            .output()
            .map_err(|e| TokenSaveError::Config {
                message: format!("failed to run ast-grep: {e}"),
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr_trim = stderr.trim();
            let stdout_trim = stdout.trim();
            let exit = output
                .status
                .code()
                .map_or_else(|| "killed by signal".to_string(), |c| c.to_string());
            let message = if !stderr_trim.is_empty() {
                format!("ast-grep failed (exit {exit}): {stderr_trim}")
            } else if !stdout_trim.is_empty() {
                format!("ast-grep failed (exit {exit}). stdout: {stdout_trim}")
            } else {
                format!(
                    "ast-grep failed (exit {exit}) with no output. Likely causes: \
                     pattern matched 0 nodes, language not inferred from file extension \
                     (e.g. .txt has no parser), or invalid pattern syntax. \
                     File: {display_path}, pattern: {pattern:?}"
                )
            };
            return Ok(AstGrepResult {
                success: false,
                file_path: display_path,
                resolved_path,
                pattern: pattern.to_string(),
                rewrite: rewrite.to_string(),
                message,
            });
        }

        if let Some(rel) = &rel_path {
            self.reindex_file(rel).await?;
        }

        Ok(AstGrepResult {
            success: true,
            file_path: display_path,
            resolved_path,
            pattern: pattern.to_string(),
            rewrite: rewrite.to_string(),
            message: "ast-grep rewrite completed".to_string(),
        })
    }
}

fn build_executable_body_documents(
    file_path: &str,
    source: &str,
    nodes: &[Node],
) -> Vec<ExecutableBodyDocument> {
    let lines: Vec<&str> = source.lines().collect();
    nodes
        .iter()
        .filter(|node| {
            matches!(
                node.kind,
                NodeKind::Function
                    | NodeKind::Method
                    | NodeKind::SingletonMethod
                    | NodeKind::StructMethod
                    | NodeKind::Constructor
                    | NodeKind::AbstractMethod
                    | NodeKind::Procedure
                    | NodeKind::ArrowFunction
            )
        })
        .filter_map(|node| {
            let start = node.start_line as usize;
            let end = (node.end_line as usize).saturating_add(1).min(lines.len());
            (start < end).then(|| ExecutableBodyDocument {
                node_id: node.id.clone(),
                file_path: file_path.to_string(),
                body: lines[start..end].join("\n"),
            })
        })
        .collect()
}

pub(crate) fn can_use_literal_rewrite_fallback(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    !trimmed.is_empty()
        && trimmed == pattern
        && !pattern.contains('$')
        && !pattern.contains('\n')
        && !pattern.contains('\r')
}

#[cfg(test)]
mod site_reference_tests {
    use super::append_missing_site_refs;
    use crate::types::{EdgeKind, UnresolvedRef};

    #[test]
    fn keeps_distinct_site_members_and_preserves_the_first_reference() {
        let reference = UnresolvedRef {
            from_node_id: "caller".to_string(),
            reference_name: "target".to_string(),
            reference_kind: EdgeKind::Calls,
            line: 1,
            column: 1,
            file_path: "source.rs".to_string(),
        };
        let duplicate = UnresolvedRef {
            column: 2,
            ..reference.clone()
        };
        let other_kind = UnresolvedRef {
            reference_kind: EdgeKind::Returns,
            ..reference.clone()
        };
        let same_line_sibling = UnresolvedRef {
            reference_name: "sibling".to_string(),
            ..reference.clone()
        };
        let mut refs = vec![reference];

        append_missing_site_refs(
            &mut refs,
            vec![
                duplicate,
                other_kind,
                same_line_sibling.clone(),
                same_line_sibling,
            ],
        );

        assert_eq!(refs.len(), 3);
        assert_eq!(refs[0].column, 1);
        assert_eq!(refs[1].reference_kind, EdgeKind::Returns);
        assert_eq!(refs[2].reference_name, "sibling");
    }
}

#[cfg(test)]
mod ruby_singleton_repair_tests {
    use super::legacy_ruby_repair_complete;
    use std::collections::HashSet;

    #[test]
    fn marker_requires_every_scheduled_legacy_ruby_file() {
        let scheduled = vec!["publisher.rb".to_string(), "report.rb".to_string()];
        let incomplete = HashSet::from(["publisher.rb"]);
        assert!(!legacy_ruby_repair_complete(true, &scheduled, &incomplete));

        let complete = HashSet::from(["publisher.rb", "report.rb"]);
        assert!(legacy_ruby_repair_complete(true, &scheduled, &complete));
        assert!(legacy_ruby_repair_complete(false, &scheduled, &incomplete));
    }
}

/// Unit coverage for the #327 walk-scope predicate. Pure path relations run on
/// every platform (including the Windows verbatim spellings `canonicalize`
/// returns there); the filesystem-resolving wrapper is exercised through real
/// symlinks in `tests/symlink_walk_scope_test.rs`.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod walk_scope_tests {
    use super::{path_contains_root, reenters_project_root};
    use std::path::Path;
    use tempfile::TempDir;

    #[test]
    fn root_itself_contains_root() {
        let root = Path::new("/home/user/proj");
        assert!(path_contains_root(root, root));
    }

    #[test]
    fn ancestor_contains_root() {
        let root = Path::new("/home/user/proj");
        assert!(path_contains_root(Path::new("/"), root));
        assert!(path_contains_root(Path::new("/home"), root));
        assert!(path_contains_root(Path::new("/home/user"), root));
    }

    #[test]
    fn descendant_does_not_contain_root() {
        let root = Path::new("/home/user/proj");
        assert!(!path_contains_root(Path::new("/home/user/proj/src"), root));
    }

    #[test]
    fn disjoint_tree_does_not_contain_root() {
        let root = Path::new("/home/user/proj");
        assert!(!path_contains_root(Path::new("/home/user/other"), root));
        assert!(!path_contains_root(Path::new("/opt/src"), root));
    }

    #[test]
    fn prefix_sharing_sibling_does_not_contain_root() {
        let root = Path::new("/home/user/proj");
        assert!(!path_contains_root(Path::new("/home/user2"), root));
        assert!(!path_contains_root(Path::new("/home/user/proj-old"), root));
    }

    // Only Windows parses the verbatim prefixes into components; on Unix the
    // whole spelling is a single opaque file name.
    #[cfg(windows)]
    #[test]
    fn windows_verbatim_relations_compare_by_component() {
        // `canonicalize` yields `\\?\C:\…` / `\\?\UNC\…` spellings on Windows;
        // both sides go through it, so the comparison stays component-wise.
        let root = Path::new(r"\\?\C:\repo");
        assert!(path_contains_root(Path::new(r"\\?\C:\"), root));
        assert!(path_contains_root(root, root));
        assert!(!path_contains_root(Path::new(r"\\?\C:\repo-old"), root));
        assert!(!path_contains_root(Path::new(r"\\?\C:\repo\src"), root));

        let unc = Path::new(r"\\?\UNC\server\share\repo");
        assert!(path_contains_root(Path::new(r"\\?\UNC\server\share"), unc));
        assert!(!path_contains_root(
            Path::new(r"\\?\UNC\server\share\repo-old"),
            unc
        ));
    }

    #[test]
    fn unknown_root_never_prunes() {
        assert!(!reenters_project_root(Path::new("/"), None));
    }

    #[test]
    fn unresolvable_path_never_prunes() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let missing = root.join("tokensave-327-does-not-exist");
        assert!(!missing.exists(), "the fixture path must not exist");
        assert!(!reenters_project_root(&missing, Some(&root)));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod extraction_ownership_tests {
    use super::*;

    async fn fixture(files: usize) -> (tempfile::TempDir, TokenSave) {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..files {
            std::fs::write(dir.path().join(format!("file_{i}.rs")), format!(
                "/// Documentation for target {i}.\npub fn target_{i}() -> u32 {{ {i} }}\n\npub fn caller_{i}() -> u32 {{ target_{i}() }}\n"
            )).unwrap();
        }
        let cg = TokenSave::init(dir.path()).await.unwrap();
        (dir, cg)
    }

    #[tokio::test]
    async fn moved_extractions_preserve_full_and_incremental_graphs() {
        let (_dir, cg) = fixture(8).await;
        let indexed = cg.index_all().await.unwrap();
        assert_eq!(indexed.file_count, 8);
        let nodes = cg.db().get_all_nodes().await.unwrap();
        assert_eq!(
            nodes
                .iter()
                .filter(|n| n.name.starts_with("target_"))
                .count(),
            8
        );
        assert!(nodes
            .iter()
            .filter(|n| n.name.starts_with("target_"))
            .all(|n| n
                .docstring
                .as_deref()
                .is_some_and(|d| d.contains("Documentation"))));
        let refs = cg.db().get_unresolved_refs().await.unwrap();
        assert!(!refs.is_empty());
        let edges = cg.db().get_all_edges().await.unwrap();
        let calls = edges.iter().filter(|e| e.kind == EdgeKind::Calls).count();
        assert!(calls >= 8);
        cg.sync_single_files(&(0..8).map(|i| format!("file_{i}.rs")).collect::<Vec<_>>())
            .await
            .unwrap();
        let updated = cg.db().get_all_edges().await.unwrap();
        assert_eq!(
            updated.iter().filter(|e| e.kind == EdgeKind::Calls).count(),
            calls
        );
        assert_eq!(
            cg.db().get_unresolved_refs().await.unwrap().len(),
            refs.len()
        );
        let reindexed = cg.index_all().await.unwrap();
        assert_eq!(reindexed.node_count, indexed.node_count);
        assert_eq!(reindexed.edge_count, indexed.edge_count);
    }

    #[tokio::test]
    #[ignore = "manual index CPU/RSS benchmark; run alone with --ignored --nocapture"]
    async fn benchmark_owned_extraction_indexing() {
        let (_dir, cg) = fixture(200).await;
        let start = Instant::now();
        let result = cg.index_all().await.unwrap();
        eprintln!(
            "index {} nodes: {:?}, RSS {} bytes",
            result.node_count,
            start.elapsed(),
            crate::memstats::current_rss_bytes()
        );
        assert_eq!(result.file_count, 200);
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "a failed fixture step should fail the test"
)]
mod affected_reference_tests {
    use super::*;

    #[tokio::test]
    async fn indexed_candidates_cover_full_invalidations_across_pages() {
        const TEMPLATE_REFERENCE: &str = "smarty:file:templates/header.tpl";

        let dir = tempfile::tempdir().expect("temporary graph");
        std::fs::write(dir.path().join("caller.c"), "void caller(void) {}\n")
            .expect("write fixture");
        let index = TokenSave::init(dir.path()).await.expect("initialize");
        index.index_all().await.expect("index");
        let caller = index
            .get_all_nodes()
            .await
            .expect("load nodes")
            .into_iter()
            .find(|node| node.name == "caller")
            .expect("caller");
        let inputs = [
            ("caller.c", "local"),
            ("other.c", "Target"),
            ("other.c", "scope.Target"),
            ("other.c", "scope::Target"),
            ("other.c", "unrelated"),
            ("other.c", "another_unrelated"),
            ("user.rs", "Target::method"),
            ("user.go", "other.Target"),
            ("ui.cs", "new Target<X>(input)"),
            ("ui.axaml", "xaml::Binding::ViewModel.Target"),
            ("script.py", "os.unrelated"),
            ("Plain.java", "new Target"),
            ("Plain.java", "new scope.Target"),
            ("Generic.java", "new Target<scope.Argument>"),
            ("Generic.java", "new scope.Target<scope.Argument>"),
            ("Wrapped.java", "new scope.\n    Target"),
            ("Plain.scala", "new Target"),
            ("Plain.java", "new Unrelated"),
            // Exact template paths have the leaf `tpl`.
            ("page.php", TEMPLATE_REFERENCE),
        ];
        let refs: Vec<_> = inputs
            .into_iter()
            .enumerate()
            .map(|(line, (file, name))| UnresolvedRef {
                from_node_id: caller.id.clone(),
                reference_name: name.into(),
                reference_kind: EdgeKind::Calls,
                line: u32::try_from(line).expect("fixture line"),
                column: 0,
                file_path: file.into(),
            })
            .collect();
        index
            .db
            .insert_unresolved_refs(&refs)
            .await
            .expect("seed refs");
        let mut touched = TouchedSet::new();
        touched.touch_file("caller.c");
        touched.touch_file("changed.cs");
        touched.touch_nodes([&crate::resolution::TouchedNode {
            kind: NodeKind::Struct,
            name: "Target".into(),
            qualified_name: "target.c::Target".into(),
        }]);
        touched.touch_nodes([&crate::resolution::TouchedNode {
            kind: NodeKind::File,
            name: "templates/header.tpl".into(),
            qualified_name: "templates/header.tpl".into(),
        }]);
        let (files, names) = index
            .affected_reference_filter(&touched)
            .await
            .expect("plan candidates")
            .expect("selective fixture");
        let full = index
            .db
            .get_raw_unresolved_refs_after(0, 100)
            .await
            .expect("full scan");
        let mut selected = Vec::new();
        let mut cursor = 0;
        loop {
            let page = index
                .db
                .get_affected_unresolved_refs_after(cursor, 2, &files, &names)
                .await
                .expect("candidate page");
            let Some((id, _)) = page.last() else { break };
            assert!(*id > cursor);
            cursor = *id;
            selected.extend(page);
        }
        assert!(selected.len() < full.len());
        let is_selected = |name: &str| selected.iter().any(|(_, row)| row.reference_name == name);
        assert!(is_selected(TEMPLATE_REFERENCE), "template path was skipped");
        assert!(
            !is_selected("new Unrelated"),
            "unrelated constructor was read"
        );
        let affected_ids = |rows: &[(i64, UnresolvedRef)]| {
            rows.iter()
                .filter(|(_, row)| touched.needs_resolve(&row.file_path, &row.reference_name))
                .map(|(id, _)| *id)
                .collect::<Vec<_>>()
        };
        assert_eq!(affected_ids(&selected), affected_ids(&full));
    }
}
