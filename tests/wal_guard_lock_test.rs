//! The WAL page-size check must not drop this process's `SQLite` locks
//! (tokensave-dev/tokensave-cli#1372).
//!
//! POSIX locks belong to the process and inode: closing any descriptor of the
//! database releases the locks of every open connection to it. The check
//! used to read the database header through a fresh `File` and close it, so
//! a second open of a database this process already had open (the MCP
//! server's per-call `GlobalDb`) silently unlocked the first connection.

#![cfg(target_os = "linux")]

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use tokensave_core::db::compatibility::check_wal_sidecar;

/// The POSIX locks this process holds on the inode of `path`, from
/// `/proc/locks` (`N: POSIX ADVISORY READ <pid> <maj>:<min>:<inode> <start> <end>`).
fn own_locks_on(path: &Path) -> Vec<String> {
    let inode = std::fs::metadata(path).expect("stat database").ino();
    let pid = std::process::id().to_string();
    std::fs::read_to_string("/proc/locks")
        .expect("read /proc/locks")
        .lines()
        .filter(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            fields.get(1) == Some(&"POSIX")
                && fields.get(4) == Some(&pid.as_str())
                && fields
                    .get(5)
                    .and_then(|id| id.rsplit(':').next())
                    .is_some_and(|ino| ino == inode.to_string())
        })
        .map(|line| {
            line.split_whitespace()
                .skip(2)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

#[tokio::test]
async fn wal_check_keeps_the_locks_of_open_connections() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("global.db");
    let db = libsql::Builder::new_local(&path)
        .build()
        .await
        .expect("open database");
    let conn = db.connect().expect("connect");
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE t (x INTEGER);
         INSERT INTO t VALUES (1);",
    )
    .await
    .expect("write through the WAL");
    let mut rows = conn
        .query("SELECT count(*) FROM t", ())
        .await
        .expect("query");
    while rows.next().await.expect("row").is_some() {}

    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    assert!(
        std::fs::metadata(&wal).expect("stat WAL").len() > 0,
        "the check only reads the database header when the WAL holds frames"
    );
    let before = own_locks_on(&path);
    assert!(!before.is_empty(), "the open connection holds a lock");

    for _ in 0..3 {
        check_wal_sidecar(&path).expect("matching WAL passes");
        assert_eq!(own_locks_on(&path), before, "the check dropped a lock");
    }

    // The connection still works afterwards.
    conn.execute("INSERT INTO t VALUES (2)", ())
        .await
        .expect("write after the check");
}
