//! Which files Git tracks for a project, its checked-out submodules included.
//!
//! The parent scan enters a submodule with a `.git` pointer file, so the
//! tracked-file rules apply to its files as well. The Git index of the parent
//! holds one entry for the whole submodule (a gitlink); the files are in the
//! index of the submodule. `git ls-files --recurse-submodules` would read both,
//! but one damaged submodule makes it fail for the whole project, it also
//! lists nested checkouts that the scan does not enter, and Git before 2.11
//! does not have it. So each submodule is asked on its own.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use crate::config::path_exclusion;
use crate::config::TokenSaveConfig;

/// Mode of a submodule entry in the output of `git ls-files --stage`.
const GITLINK_MODE: &str = "160000";

/// Variables that select a repository. A Git hook sets them for its own
/// repository, so they must not reach a command for a submodule.
const REPOSITORY_VARIABLES: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
];

struct IndexEntry {
    path: String,
    is_gitlink: bool,
}

/// The Git indexes read for one batch of files, by checkout. Each value says
/// for a path whether its entry is a gitlink. `None` is an unreadable index.
#[derive(Default)]
pub(super) struct GitIndexes(HashMap<PathBuf, Option<HashMap<String, bool>>>);

impl GitIndexes {
    /// Whether the entry of `path` is a gitlink, or `None` without an entry.
    fn is_gitlink(&mut self, checkout: &Path, path: &str, in_submodule: bool) -> Option<bool> {
        if !self.0.contains_key(checkout) {
            let index = index_entries(checkout, in_submodule).map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| (entry.path, entry.is_gitlink))
                    .collect()
            });
            self.0.insert(checkout.to_path_buf(), index);
        }
        self.0.get(checkout)?.as_ref()?.get(path).copied()
    }
}

/// Every file Git tracks for the project, as forward-slashed paths relative to
/// `project_root`. Files of submodules take the place of the submodule's
/// entry, at any depth.
///
/// `None` when the project is not a git repository, git is unavailable, or the
/// command fails — every caller treats that as "cannot tell" and stays silent
/// rather than reporting an empty answer as a complete one. A submodule keeps
/// its own entry and does not affect the other files when it is not checked
/// out, is a nested checkout that the scan does not enter, is itself in an
/// excluded folder, or cannot be read.
///
/// Note that these are *index* entries: a path here may not exist on disk
/// (sparse checkout, a staged deletion), so callers that care check.
pub(crate) fn list_git_tracked_files(
    project_root: &Path,
    config: &TokenSaveConfig,
) -> Option<Vec<String>> {
    let entries = index_entries(project_root, false)?;
    let mut listing = Listing {
        config,
        visited: HashSet::new(),
        files: Vec::with_capacity(entries.len()),
    };
    listing.add(project_root, "", entries);
    Some(listing.files)
}

/// Whether Git tracks the file `rel`, by the rules of
/// [`list_git_tracked_files`]. Reads only the indexes on the way to the file,
/// each one once per `indexes`.
pub(super) fn is_git_tracked_file(
    project_root: &Path,
    config: &TokenSaveConfig,
    rel: &str,
    indexes: &mut GitIndexes,
) -> bool {
    let mut checkout = project_root.to_path_buf();
    let mut in_submodule = false;
    // Start of the part of `rel` that is relative to `checkout`.
    let mut start = 0;
    for (end, _) in rel.match_indices('/') {
        let dir = project_root.join(&rel[..end]);
        // Git leaves the pointer file behind when it checks out a branch that
        // tracks the same files itself, so the enclosing index decides.
        if !is_submodule_checkout(&dir, config)
            || indexes.is_gitlink(&checkout, &rel[start..end], in_submodule) != Some(true)
        {
            continue;
        }
        if is_in_excluded_folder(&rel[..end], config) {
            return false;
        }
        checkout = dir;
        in_submodule = true;
        start = end + 1;
    }
    indexes.is_gitlink(&checkout, &rel[start..], in_submodule) == Some(false)
}

/// Whether the scan leaves out the submodule at `path` (relative to the
/// project). The exception for tracked files covers files in the excluded
/// folders of a scanned checkout. It does not add whole submodules.
fn is_in_excluded_folder(path: &str, config: &TokenSaveConfig) -> bool {
    path_exclusion(&format!("{path}/_"), config, false).is_some()
}

struct Listing<'a> {
    config: &'a TokenSaveConfig,
    /// Submodules entered so far. Symbolic links could otherwise lead back to
    /// one that contains the current one.
    visited: HashSet<PathBuf>,
    files: Vec<String>,
}

impl Listing<'_> {
    fn add(&mut self, checkout: &Path, prefix: &str, entries: Vec<IndexEntry>) {
        for entry in entries {
            let path = format!("{prefix}{}", entry.path);
            if entry.is_gitlink && !is_in_excluded_folder(&path, self.config) {
                let dir = checkout.join(&entry.path);
                if let Some(entries) = self.submodule_entries(&dir) {
                    self.add(&dir, &format!("{path}/"), entries);
                    continue;
                }
            }
            self.files.push(path);
        }
    }

    fn submodule_entries(&mut self, dir: &Path) -> Option<Vec<IndexEntry>> {
        if !is_submodule_checkout(dir, self.config)
            || !self.visited.insert(dir.canonicalize().ok()?)
        {
            return None;
        }
        index_entries(dir, true)
    }
}

/// Whether `dir` is a checkout that the parent scan enters. Without this
/// check, Git would answer for the parent in a folder that is not checked out.
fn is_submodule_checkout(dir: &Path, config: &TokenSaveConfig) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir())
        && dir.join(".git").is_file()
        && !crate::config::is_nested_checkout_root(dir, config.exclude_submodules)
}

/// The entries of the Git index at `checkout`.
fn index_entries(checkout: &Path, in_submodule: bool) -> Option<Vec<IndexEntry>> {
    let mut command = Command::new("git");
    command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .arg("-C")
        .arg(checkout)
        // -z: NUL-separated output, no C-quoting of non-ASCII paths.
        .args(["ls-files", "--stage", "-z"]);
    if in_submodule {
        for name in REPOSITORY_VARIABLES {
            command.env_remove(name);
        }
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .filter_map(parse_stage_entry)
            .collect(),
    )
}

/// Parses `<mode> <object> <stage>\t<path>`.
fn parse_stage_entry(entry: &str) -> Option<IndexEntry> {
    let (details, path) = entry.split_once('\t')?;
    Some(IndexEntry {
        path: path.to_string(),
        is_gitlink: details.split(' ').next() == Some(GITLINK_MODE),
    })
}
