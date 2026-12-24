//! Opening the database: file mode, symlinks, read-only, newer schemas, transactions.

use std::os::unix::fs::PermissionsExt;

use orch_store::{StoreError, read};

fn mode(p: &std::path::Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn a_new_file_is_0600_and_wal() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("orch.db");
    let mut conn = orch_store::open(&p).unwrap();
    orch_store::migrate(&mut conn).unwrap();
    assert_eq!(mode(&p), 0o600);
    let journal: String = conn
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
    let fk: i64 = conn
        .pragma_query_value(None, "foreign_keys", |r| r.get(0))
        .unwrap();
    assert_eq!(fk, 1);
    let sync: i64 = conn
        .pragma_query_value(None, "synchronous", |r| r.get(0))
        .unwrap();
    assert_eq!(sync, 2, "synchronous stays FULL");
}

#[test]
fn an_open_file_is_tightened_to_0600() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("orch.db");
    std::fs::write(&p, b"").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    orch_store::open(&p).unwrap();
    assert_eq!(mode(&p), 0o600);
}

#[test]
fn a_symlink_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("elsewhere.db");
    let link = tmp.path().join("orch.db");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(orch_store::open(&link).is_err());
    assert!(!target.exists(), "nothing is created through the link");
}

#[test]
fn a_symlinked_directory_on_the_way_is_followed() {
    // macOS keeps temp dirs under /var, itself a link to /private/var: only the last
    // component has to be a plain file.
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let via = tmp.path().join("via");
    std::os::unix::fs::symlink(&real, &via).unwrap();
    let mut conn = orch_store::open(via.join("orch.db")).unwrap();
    orch_store::migrate(&mut conn).unwrap();
    drop(conn);
    assert_eq!(mode(&real.join("orch.db")), 0o600);
    let ro = orch_store::open_read_only(via.join("orch.db")).unwrap();
    assert_eq!(
        orch_store::user_version(&ro).unwrap(),
        orch_store::SCHEMA_VERSION
    );
}

#[test]
fn read_only_needs_the_file_and_refuses_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("orch.db");
    assert!(matches!(
        orch_store::open_read_only(&p),
        Err(StoreError::Missing(_))
    ));
    {
        let mut conn = orch_store::open(&p).unwrap();
        orch_store::migrate(&mut conn).unwrap();
    }
    let conn = orch_store::open_read_only(&p).unwrap();
    assert!(
        conn.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES ('k', '1', 0)",
            []
        )
        .is_err()
    );
    assert_eq!(read::kv_get(&conn, "k").unwrap(), None);
}

#[test]
fn a_newer_schema_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
    conn.pragma_update(None, "user_version", 99).unwrap();
    assert!(matches!(
        orch_store::migrate(&mut conn),
        Err(StoreError::NewerSchema {
            found: 99,
            supported: orch_store::SCHEMA_VERSION
        })
    ));
}

#[test]
fn a_failed_write_leaves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
    orch_store::migrate(&mut conn).unwrap();
    let r: Result<(), StoreError> = orch_store::write(&mut conn, |tx| {
        tx.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES ('k', '1', 0)",
            [],
        )?;
        Err(StoreError::BadId("stop here".into()))
    });
    assert!(r.is_err());
    assert_eq!(read::kv_get(&conn, "k").unwrap(), None);
    orch_store::write(&mut conn, |tx| {
        tx.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES ('k', '[1]', 0)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        read::kv_get(&conn, "k").unwrap(),
        Some(serde_json::json!([1]))
    );
}

#[test]
fn event_ids_are_e_and_a_positive_number() {
    assert_eq!(read::event_number("E42"), Some(42));
    for bad in ["E0", "E", "C42", "E4a", "e4", "E-1", "E٣"] {
        assert_eq!(read::event_number(bad), None, "{bad}");
    }
}

#[test]
fn fresh_migration_creates_the_newest_schema_without_v3_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("orch.db");
    let mut conn = orch_store::open(&p).unwrap();
    let outcome = orch_store::migrate_with_report(&mut conn).unwrap();
    assert_eq!(outcome.from, 0);
    assert_eq!(outcome.to, orch_store::SCHEMA_VERSION);
    assert_eq!(outcome.backup, None);
    assert!(!tmp.path().join("orch.db.v3.bak").exists());
}

#[test]
fn v3_upgrade_takes_consistent_private_backup_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let canon_dir = tmp.path().canonicalize().unwrap();
    let p = tmp.path().join("orch.db");
    let mut conn = orch_store::open(&p).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 3).unwrap(), 3);
    // Write WAL rows without checkpointing so VACUUM INTO must capture live WAL state.
    orch_store::write(&mut conn, |tx| {
        tx.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES ('pre_v4', '\"alive\"', 12.0)",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    let outcome = orch_store::migrate_with_report(&mut conn).unwrap();
    assert_eq!(outcome.from, 3);
    assert_eq!(outcome.to, orch_store::SCHEMA_VERSION);
    let backup = outcome.backup.expect("pre-v4 backup path");
    assert_eq!(backup, canon_dir.join("orch.db.v3.bak"));
    assert_eq!(mode(&backup), 0o600);

    // Backup is standalone, passes integrity_check, stays at V3, and contains WAL rows.
    let bak = orch_store::open_read_only(&backup).unwrap();
    assert_eq!(orch_store::user_version(&bak).unwrap(), 3);
    let integrity: String = bak
        .pragma_query_value(None, "integrity_check", |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    assert_eq!(
        read::kv_get(&bak, "pre_v4").unwrap(),
        Some(serde_json::json!("alive"))
    );

    // Main database is at the newest version with the data preserved, and re-migrating makes no second backup.
    assert_eq!(
        orch_store::user_version(&conn).unwrap(),
        orch_store::SCHEMA_VERSION
    );
    assert_eq!(
        read::kv_get(&conn, "pre_v4").unwrap(),
        Some(serde_json::json!("alive"))
    );
    let again = orch_store::migrate_with_report(&mut conn).unwrap();
    assert_eq!(again.from, orch_store::SCHEMA_VERSION);
    assert_eq!(again.to, orch_store::SCHEMA_VERSION);
    assert_eq!(again.backup, None);
    assert!(!p.with_file_name("orch.db.v3.bak.1").exists());
}

#[test]
fn v3_backup_never_overwrites_existing_file_or_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let canon_real = real.canonicalize().unwrap();
    let alias = tmp.path().join("via");
    std::os::unix::fs::symlink(&real, &alias).unwrap();

    let p = alias.join("orch.db");
    let first_bak = real.join("orch.db.v3.bak");
    let link_target = real.join("victim");
    std::fs::write(&link_target, b"keep-me").unwrap();
    std::os::unix::fs::symlink(&link_target, &first_bak).unwrap();

    let mut conn = orch_store::open(&p).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 3).unwrap(), 3);
    let outcome = orch_store::migrate_with_report(&mut conn).unwrap();
    let backup = outcome.backup.expect("fallback backup path");
    assert_eq!(backup, canon_real.join("orch.db.v3.bak.1"));
    assert_eq!(mode(&backup), 0o600);
    assert_eq!(std::fs::read(&link_target).unwrap(), b"keep-me");
}

#[test]
fn v3_upgrade_refuses_when_backup_cannot_be_written() {
    // Only enforceable when not running as root (root bypasses directory write bits).
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("locked");
    std::fs::create_dir(&dir).unwrap();
    let p = dir.join("orch.db");
    let mut conn = orch_store::open(&p).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 3).unwrap(), 3);
    // Force WAL files to exist before locking directory so SQLite can still open them if needed.
    orch_store::write(&mut conn, |tx| {
        tx.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES ('k', '1', 1.0)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let can_still_create = std::fs::create_dir(dir.join(".probe")).is_ok();
    if can_still_create {
        let _ = std::fs::remove_dir(dir.join(".probe"));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }

    let err = orch_store::migrate_with_report(&mut conn);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(err.is_err(), "upgrade must fail when backup fails");
    assert_eq!(
        orch_store::user_version(&conn).unwrap(),
        3,
        "database must stay at version 3 when backup fails"
    );
}
