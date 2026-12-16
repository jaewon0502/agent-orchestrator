//! Opening the database and bringing its schema up to date (Python reference
//! `src/orch/store/db.py`).
//!
//! One file, WAL mode, one writer: the manager writes, `orch status` opens it read-only.
//! Schema changes go through `PRAGMA user_version`: migration `n` turns version `n - 1` into
//! `n`, so a database the Python reference made stays readable.

use std::fs::OpenOptions;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::error::StoreError;

/// Mode of the database file and, through SQLite, its `-wal` and `-shm` files.
pub const DB_MODE: u32 = 0o600;
/// How long a statement waits for another connection's lock.
pub const BUSY_TIMEOUT_MS: u64 = 5000;

/// The migration scripts, version 1 first. Contract files: append only.
pub const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/V1.sql"),
    include_str!("../migrations/V2.sql"),
    include_str!("../migrations/V3.sql"),
];

/// The schema version this program writes and understands.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// `path` made absolute with its directory resolved, so that only the last component can be
/// a symlink. SQLite's `NOFOLLOW` refuses a link anywhere on the way (macOS puts temp dirs
/// under `/var`, a link to `/private/var`); the file itself is still opened `O_NOFOLLOW`.
fn resolved(path: &Path) -> PathBuf {
    let p = absolute(path);
    match (p.parent(), p.file_name()) {
        (Some(dir), Some(name)) => dir.canonicalize().map(|d| d.join(name)).unwrap_or(p),
        _ => p,
    }
}

fn configure(conn: &Connection, read_only: bool) -> Result<(), StoreError> {
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    if read_only {
        conn.pragma_update(None, "query_only", "ON")?;
    } else {
        // Enforce synchronous = FULL explicitly: the two-phase merge record must be on disk
        // before the compare-and-swap update-ref runs, even across a power loss.
        conn.pragma_update(None, "synchronous", "FULL")?;
        let mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::NotWal(mode));
        }
    }
    Ok(())
}

/// Open the database for writing. A missing file is created with mode 0600; an existing
/// file open to group or others is tightened to 0600 (the manager owns it). A symlink is
/// refused.
pub fn open(path: impl AsRef<Path>) -> Result<Connection, StoreError> {
    let p = resolved(path.as_ref());
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(DB_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&p)?;
    let meta = file.metadata()?;
    if meta.permissions().mode() & 0o077 != 0 {
        file.set_permissions(std::fs::Permissions::from_mode(DB_MODE))?;
    }
    drop(file);
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&p, flags)?;
    configure(&conn, false)?;
    Ok(conn)
}

/// Open an existing database read-only, with `query_only` set. A missing file or symlink
/// is an error.
pub fn open_read_only(path: impl AsRef<Path>) -> Result<Connection, StoreError> {
    let p = resolved(path.as_ref());
    if !p.symlink_metadata().is_ok_and(|m| m.file_type().is_file()) {
        return Err(StoreError::Missing(p));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&p, flags)?;
    configure(&conn, true)?;
    Ok(conn)
}

/// The database's `PRAGMA user_version`.
pub fn user_version(conn: &Connection) -> Result<u32, StoreError> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

/// Run `f` in one `BEGIN IMMEDIATE` transaction: committed when it returns `Ok`, rolled
/// back otherwise. Inner groups use `Transaction::savepoint`.
pub fn write<T>(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

/// Bring the schema to [`SCHEMA_VERSION`]. Idempotent; returns the version. Each step runs
/// in its own transaction and reads the version again inside it, so two processes migrating
/// at once do not apply a step twice. A database newer than this program is an error.
pub fn migrate(conn: &mut Connection) -> Result<u32, StoreError> {
    let current = user_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::NewerSchema {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    for (i, script) in MIGRATIONS.iter().enumerate() {
        let version = i as u32 + 1;
        if version <= current {
            continue;
        }
        write(conn, |tx| {
            if user_version(tx)? >= version {
                return Ok(());
            }
            tx.execute_batch(script)?;
            tx.pragma_update(None, "user_version", version)?;
            Ok(())
        })?;
    }
    user_version(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn open_read_only_refuses_symlinks_and_write_enforces_full_sync() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("orch.db");
        let conn = open(&db).unwrap();
        let sync: i64 = conn
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2); // FULL
        drop(conn);

        let link = dir.path().join("link.db");
        symlink(&db, &link).unwrap();
        assert!(matches!(open_read_only(&link), Err(StoreError::Missing(_))));
        assert!(open_read_only(&db).is_ok());
    }
}
