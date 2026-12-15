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
            supported: 3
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
