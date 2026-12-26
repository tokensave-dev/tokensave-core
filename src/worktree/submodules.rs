//! Read-only discovery of Git checkouts for hosts that initialize nested projects.
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use gix::index::entry::{Mode, Stage};
use gix::worktree::Index;

/// A gitlink in a checkout's index, including missing checkouts.
#[derive(Debug, PartialEq, Eq)]
pub struct Submodule {
    /// Absolute path under the requested root.
    pub path: PathBuf,
    /// Only checked-out roots are candidates for initialization.
    pub state: SubmoduleState,
}

/// Whether a gitlink points to an available, separate checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmoduleState {
    /// The checkout has its own readable Git index.
    CheckedOut,
    /// The directory or its Git metadata is absent.
    Unpopulated,
    /// An unsafe path, invalid checkout or repeated Git directory.
    Unavailable,
}

/// Return submodules in breadth-first Git index order without fetching or
/// populating anything. Unrelated nested repositories are ignored. A directory
/// outside Git or different from the configured worktree root has no
/// submodules of its own. Missing or unreadable child indexes are reported
/// as [`SubmoduleState::Unavailable`] without interrupting sibling discovery.
///
/// # Errors
/// Returns an error for an unreadable root or root index, or an invalid gitlink path.
pub fn discover_submodules(root: &Path) -> io::Result<Vec<Submodule>> {
    let root = root.canonicalize()?;
    if !root.join(".git").try_exists()? {
        return Ok(Vec::new());
    }
    let repo = gix::open(&root).map_err(io::Error::other)?;
    if !repo
        .workdir()
        .is_some_and(|dir| super::same_path(dir, &root))
    {
        return Ok(Vec::new());
    }
    // An unborn root may have no index yet. For children require an actual
    // index before reporting CheckedOut and reuse that snapshot in the queue.
    let index = repo.index_or_empty().map_err(io::Error::other)?;
    let mut seen = HashSet::from([repo.git_dir().canonicalize()?]);
    let mut queue = VecDeque::from([(root, index)]);
    let mut found = Vec::new();
    while let Some((parent, index)) = queue.pop_front() {
        for entry in index.entries() {
            if entry.mode != Mode::COMMIT || entry.stage() != Stage::Unconflicted {
                continue;
            }
            let relative = gix::path::from_bstr(entry.path(&index)).map_err(io::Error::other)?;
            if relative.as_os_str().is_empty()
                || relative
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid gitlink path",
                ));
            }
            let path = parent.join(&relative);
            let state = match checkout(&parent, &relative, &mut seen) {
                Ok(child) => {
                    queue.push_back((path.clone(), child));
                    SubmoduleState::CheckedOut
                }
                Err(state) => state,
            };
            found.push(Submodule { path, state });
        }
    }
    Ok(found)
}

// Check each segment before descending. A directory replacing a gitlink's
// ancestor may itself be a symlink into an unrelated project.
fn checkout(
    parent: &Path,
    relative: &Path,
    seen: &mut HashSet<PathBuf>,
) -> Result<Index, SubmoduleState> {
    let mut path = parent.to_owned();
    for part in relative {
        path.push(part);
        if !metadata(&path)?.is_dir() {
            return Err(SubmoduleState::Unavailable);
        }
    }
    let marker = metadata(&path.join(".git"))?;
    if !marker.is_file() && !marker.is_dir() {
        return Err(SubmoduleState::Unavailable);
    }
    let repo = gix::open(&path).map_err(|_| SubmoduleState::Unavailable)?;
    let git_dir = repo
        .git_dir()
        .canonicalize()
        .map_err(|_| SubmoduleState::Unavailable)?;
    if !repo
        .workdir()
        .is_some_and(|dir| super::same_path(dir, &path))
        || !seen.insert(git_dir)
    {
        return Err(SubmoduleState::Unavailable);
    }
    repo.index().map_err(|_| SubmoduleState::Unavailable)
}

fn metadata(path: &Path) -> Result<fs::Metadata, SubmoduleState> {
    fs::symlink_metadata(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => SubmoduleState::Unpopulated,
        _ => SubmoduleState::Unavailable,
    })
}
