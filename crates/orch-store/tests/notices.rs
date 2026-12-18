//! Manager notice lifetimes and compatibility with the Python V3 rows.

use orch_store::notices::{self, NewNotice};
use orch_store::{Connection, StoreError, migrate, write};
use serde_json::json;

fn notice(key: &str) -> NewNotice<'_> {
    NewNotice {
        key,
        kind: "source_ahead",
        level: "warn",
        target_id: None,
        text_ko: "Source has new work",
        op: None,
        args: None,
    }
}

#[test]
fn repeated_checks_compare_stored_content_and_preserve_creation_time() -> Result<(), StoreError> {
    let mut db = Connection::open_in_memory()?;
    migrate(&mut db)?;
    let key = notices::key("source_ahead", Some("R1"));
    assert_eq!(key, "source_ahead:R1");
    assert_eq!(
        notices::key("state_root_instructions", None),
        "state_root_instructions"
    );
    let text = "é".repeat(1000);
    let long = format!("{text}ignored");
    let args = json!({"z": 1, "a": 0.00001});
    write(&mut db, |tx| {
        let mut n = notice(&key);
        n.text_ko = &long;
        assert!(notices::set(tx, &n, 12.)?);
        n.text_ko = &text;
        assert!(!notices::set(tx, &n, 13.)?);
        let row = notices::get(tx, &key)?.unwrap();
        assert_eq!(row.text_ko, text);
        assert_eq!(row.updated_at, 12.);
        assert_eq!(row.args, json!({}));
        n.target_id = Some("R1");
        assert!(notices::set(tx, &n, 14.)?);
        n.op = Some("policy_apply");
        assert!(notices::set(tx, &n, 15.)?);
        n.args = Some(&args);
        assert!(notices::set(tx, &n, 16.)?);
        assert!(!notices::set(tx, &n, 17.)?);
        Ok(())
    })?;
    let row = notices::get(&db, &key)?.unwrap();
    assert_eq!((row.created_at, row.updated_at), (12., 16.));
    assert_eq!(row.args, args);
    assert_eq!(row.target_id.as_deref(), Some("R1"));
    assert_eq!(row.op.as_deref(), Some("policy_apply"));
    let stored: String = db.query_row("SELECT args FROM notices", [], |r| r.get(0))?;
    assert_eq!(stored, r#"{"a":1e-05,"z":1}"#);
    Ok(())
}

#[test]
fn list_orders_by_level_age_and_key_and_clear_uses_literal_prefixes() -> Result<(), StoreError> {
    let mut db = Connection::open_in_memory()?;
    migrate(&mut db)?;
    write(&mut db, |tx| {
        for (key, kind, level, at) in [
            ("a_2", "source_ahead", "warn", 3.),
            ("a_1", "source_ahead", "warn", 3.),
            ("aa", "source_ahead", "warn", 2.),
            ("a_3", "result_fetch", "info", 1.),
            ("b", "cli_stopped", "high", 4.),
        ] {
            assert!(notices::set(
                tx,
                &NewNotice {
                    kind,
                    level,
                    ..notice(key)
                },
                at
            )?);
        }
        let rows = notices::list(tx)?;
        let keys: Vec<_> = rows.iter().map(|n| n.key.as_str()).collect();
        assert_eq!(keys, ["b", "aa", "a_1", "a_2", "a_3"]);
        assert!(notices::clear_matching(tx, None, None).is_err());
        assert!(notices::clear_matching(tx, Some("future"), None).is_err());
        assert_eq!(
            notices::clear_matching(tx, Some("source_ahead"), Some("a_"))?,
            2
        );
        assert_eq!(notices::clear_matching(tx, None, Some("a_"))?, 1);
        assert_eq!(notices::clear_matching(tx, Some("source_ahead"), None)?, 1);
        assert!(notices::clear(tx, "b")?);
        assert!(!notices::clear(tx, "b")?);
        assert!(notices::list(tx)?.is_empty());
        Ok(())
    })
}

#[test]
fn readers_skip_future_kinds_and_tolerate_old_or_malformed_rows() -> Result<(), StoreError> {
    let mut db = Connection::open_in_memory()?;
    assert!(notices::list(&db)?.is_empty());
    migrate(&mut db)?;
    write(&mut db, |tx| {
        let mut n = notice("bad");
        n.level = "urgent";
        assert!(notices::set(tx, &n, 1.).is_err());
        n.level = "warn";
        n.kind = "future";
        assert!(notices::set(tx, &n, 1.).is_err());
        tx.execute_batch(
            "INSERT INTO notices(key, kind, level, text_ko, args, created_at, updated_at) VALUES
             ('future', 'future', 'info', 'future', '{}', 0, 0),
             ('old', 'source_ahead', 'urgent', 'old', 'bad json', 1, 1),
             ('list', 'result_fetch', 'info', 'list', '[]', 0, 0)",
        )?;
        Ok(())
    })?;
    assert!(notices::get(&db, "future")?.is_none());
    let rows = notices::list(&db)?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].key, "old");
    assert_eq!(rows[0].level, "warn");
    assert!(rows.iter().all(|row| row.args == json!({})));
    Ok(())
}
