//! Read handles on database files that this process never closes (#1372).
//!
//! POSIX advisory locks belong to the process and the inode, not to a file
//! descriptor: closing *any* descriptor of a database file drops every lock
//! the process holds on it, including the locks of `SQLite` connections that
//! are still open. The other connections then no longer see this process as
//! a reader or writer, and a checkpoint, a WAL reset or the last-connection
//! cleanup in another process can corrupt the database
//! (<https://www.sqlite.org/howtocorrupt.html#_posix_advisory_locks_canceled_by_a_separate_thread_doing_close_>).
//!
//! Code that reads a database file outside `SQLite` (the WAL page-size check,
//! a branch snapshot copy) therefore goes through [`with_file`], which keeps
//! one descriptor per inode open for the life of the process and reuses it.
//! Each handle sits behind its own mutex, so concurrent readers never share a
//! file position.
//!
//! On platforms without POSIX locks (Windows) closing a handle releases only
//! that handle's locks, so the file is opened and closed per call.

use std::fs::File;
use std::path::Path;

#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Held handles beyond which those whose file has since been deleted are
/// released. Closing such a handle can still drop the locks of a connection
/// on the deleted file, but no other process can open that file any more.
#[cfg(unix)]
const MAX_HELD_HANDLES: usize = 64;

/// `(device, inode)` of a file.
#[cfg(unix)]
type InodeKey = (u64, u64);

#[cfg(unix)]
type HeldHandles = HashMap<InodeKey, Arc<Mutex<File>>>;

#[cfg(unix)]
fn held() -> &'static Mutex<HeldHandles> {
    static HELD: OnceLock<Mutex<HeldHandles>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Runs `f` on a read handle of the database file at `path`, or returns
/// `Ok(None)` when the file does not exist. The handle's position is
/// unspecified on entry; `f` must seek before reading.
pub(crate) fn with_file<T>(
    path: &Path,
    f: impl FnOnce(&mut File) -> std::io::Result<T>,
) -> std::io::Result<Option<T>> {
    #[cfg(unix)]
    {
        let Some(handle) = held_handle(path)? else {
            return Ok(None);
        };
        let mut file = handle.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut file).map(Some)
    }
    #[cfg(not(unix))]
    {
        match File::open(path) {
            Ok(mut file) => f(&mut file).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// The held handle of the inode now at `path`, opened on first use.
#[cfg(unix)]
fn held_handle(path: &Path) -> std::io::Result<Option<Arc<Mutex<File>>>> {
    use std::os::unix::fs::MetadataExt;

    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let key = (metadata.dev(), metadata.ino());
    let mut handles = held().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(handle) = handles.get(&key) {
        return Ok(Some(Arc::clone(handle)));
    }
    // Opened under the map lock, so no two threads open the same inode and
    // then close one of the copies.
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // The path may name another inode by now (a rename over it); key the
    // handle by what was actually opened, and never close it.
    let opened = file.metadata()?;
    let key = (opened.dev(), opened.ino());
    if let Some(existing) = handles.get(&key) {
        let existing = Arc::clone(existing);
        // A second descriptor on a held inode must not be closed either.
        std::mem::forget(file);
        return Ok(Some(existing));
    }
    if handles.len() >= MAX_HELD_HANDLES {
        handles.retain(|_, handle| {
            handle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .metadata()
                .is_ok_and(|m| m.nlink() > 0)
        });
    }
    let handle = Arc::new(Mutex::new(file));
    handles.insert(key, Arc::clone(&handle));
    Ok(Some(handle))
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn reuses_one_handle_per_inode_and_reports_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        std::fs::write(&path, b"hello").unwrap();
        let read = |p: &Path| {
            with_file(p, |file| {
                file.seek(SeekFrom::Start(0))?;
                let mut s = String::new();
                file.read_to_string(&mut s)?;
                Ok(s)
            })
            .unwrap()
        };
        assert_eq!(read(&path).as_deref(), Some("hello"));
        assert_eq!(read(&path).as_deref(), Some("hello"));
        let first = held_handle(&path).unwrap().unwrap();
        let second = held_handle(&path).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(read(&dir.path().join("missing.db")).is_none());
    }
}
