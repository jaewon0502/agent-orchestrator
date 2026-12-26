//! Opening the database and bringing its schema up to date (Python reference
//! `src/orch/store/db.py`).
//!
//! One file, WAL mode, one writer: the manager writes, `orch status` opens it read-only.
//! Schema changes go through `PRAGMA user_version`: migration `n` turns version `n - 1` into
//! `n`, so a database the Python reference made stays readable.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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
    include_str!("../migrations/V4.sql"),
    include_str!("../migrations/V5.sql"),
    include_str!("../migrations/V6.sql"),
    include_str!("../migrations/V7.sql"),
];

/// The schema version this program writes and understands.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;
/// Oldest schema version read-only viewers (`orch status`) still open directly.
pub const MIN_READ_VERSION: u32 = 3;

/// Summary of a [`migrate_with_report`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateOutcome {
    /// `PRAGMA user_version` before migration.
    pub from: u32,
    /// `PRAGMA user_version` after migration.
    pub to: u32,
    /// Path of the consistent pre-V4 backup taken when upgrading an existing pre-V4 file.
    pub backup: Option<PathBuf>,
}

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
///
/// When upgrading an existing on-disk pre-V4 database to V4 or newer, a consistent standalone
/// backup is written beside the database first (`<name>.v3.bak`); if the backup fails, the
/// upgrade is refused and the database is left untouched.
pub fn migrate(conn: &mut Connection) -> Result<u32, StoreError> {
    migrate_with_report(conn).map(|o| o.to)
}

/// Like [`migrate`], returning the version transition and any pre-V4 backup path created.
pub fn migrate_with_report(conn: &mut Connection) -> Result<MigrateOutcome, StoreError> {
    migrate_to_with_report(conn, SCHEMA_VERSION)
}

/// Bring the schema up to `target` (at most [`SCHEMA_VERSION`]). Intended for compatibility
/// tests pinned to an older schema such as the frozen Python reference (version 3).
pub fn migrate_to(conn: &mut Connection, target: u32) -> Result<u32, StoreError> {
    migrate_to_with_report(conn, target).map(|o| o.to)
}

fn migrate_to_with_report(
    conn: &mut Connection,
    target: u32,
) -> Result<MigrateOutcome, StoreError> {
    migrate_to_with_sync(conn, target, sync_parent_dir)
}

fn sync_parent_dir(parent: &Path) -> io::Result<()> {
    File::open(parent)?.sync_all()
}

/// Internal hook allowing tests to inject a parent-directory sync failure (`EIO`) during
/// pre-V4 backup commit without modifying production behavior.
#[doc(hidden)]
pub fn migrate_with_report_and_sync(
    conn: &mut Connection,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<MigrateOutcome, StoreError> {
    migrate_to_with_sync(conn, SCHEMA_VERSION, sync_parent)
}

fn migrate_to_with_sync(
    conn: &mut Connection,
    target: u32,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<MigrateOutcome, StoreError> {
    if target > SCHEMA_VERSION {
        return Err(StoreError::Invalid(
            "target schema exceeds supported version",
        ));
    }
    let current = user_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::NewerSchema {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    if current >= target {
        return Ok(MigrateOutcome {
            from: current,
            to: current,
            backup: None,
        });
    }
    let backup = if current > 0 && current < 4 && target >= 4 {
        match main_db_path(conn)? {
            Some(db_path) => Some(backup_before_v4(conn, &db_path, sync_parent)?),
            None => None,
        }
    } else {
        None
    };
    for (i, script) in MIGRATIONS.iter().take(target as usize).enumerate() {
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
    Ok(MigrateOutcome {
        from: current,
        to: user_version(conn)?,
        backup,
    })
}

fn main_db_path(conn: &Connection) -> Result<Option<PathBuf>, StoreError> {
    let mut stmt = conn.prepare("PRAGMA database_list")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == "main" {
            let file: String = row.get(2)?;
            if !file.is_empty() {
                return Ok(Some(PathBuf::from(file)));
            }
        }
    }
    Ok(None)
}

struct StagingDir(PathBuf);

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Write a consistent, standalone, `0600` backup of `conn` beside `db_path` before V4 runs.
///
/// Uses SQLite `VACUUM INTO` into a private `0700` staging directory so all committed WAL
/// frames are merged into one self-contained file and the backup is never group/world-readable,
/// then atomically links it to `<name>.v3.bak` (or `.v3.bak.<n>`) without following symlinks
/// or overwriting an existing file.
fn backup_before_v4(
    conn: &Connection,
    db_path: &Path,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<PathBuf, StoreError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = db_path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "database has no parent dir"))?;
    let file_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "database name is not UTF-8"))?;

    let pid = std::process::id();
    let mut staging_path = None;
    for _ in 0..64 {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".orch-v3-bak-{pid}-{seq}"));
        match DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => {
                staging_path = Some(candidate);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let staging = StagingDir(staging_path.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate backup staging directory",
        )
    })?);

    let staged = staging.0.join("snapshot.db");
    let staged_str = staged.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup staging path is not UTF-8",
        )
    })?;
    conn.execute("VACUUM INTO ?1", [staged_str])?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(DB_MODE))?;
    File::open(&staged)?.sync_all()?;

    let mut dest = None;
    for attempt in 0..1000u32 {
        let candidate = if attempt == 0 {
            parent.join(format!("{file_name}.v3.bak"))
        } else {
            parent.join(format!("{file_name}.v3.bak.{attempt}"))
        };
        match fs::hard_link(&staged, &candidate) {
            Ok(()) => {
                dest = Some(candidate);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let dest = dest.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate backup file name",
        )
    })?;
    fs::remove_file(&staged)?;
    if let Err(e) = sync_parent(parent) {
        let _ = fs::remove_file(&dest);
        return Err(e.into());
    }
    Ok(dest)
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

    #[test]
    fn parent_dir_sync_eio_refuses_v4_upgrade_and_preserves_v3() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("orch.db");
        let mut conn = open(&db).unwrap();
        assert_eq!(migrate_to(&mut conn, 3).unwrap(), 3);
        let err = migrate_to_with_sync(&mut conn, 4, |_| {
            Err(io::Error::from_raw_os_error(libc::EIO))
        })
        .unwrap_err();
        assert!(
            matches!(err, StoreError::Io(ref e) if e.raw_os_error() == Some(libc::EIO)),
            "expected EIO error, got {err:?}"
        );
        assert_eq!(user_version(&conn).unwrap(), 3);
        assert!(!dir.path().join("orch.db.v3.bak").exists());
    }
}
