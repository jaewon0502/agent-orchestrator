//! Parity with the frozen Python reference (`src/orch/store/`, `src/orch/events.py`).
//!
//! - A new database migrated here has the same `sqlite_master` and version as one the
//!   reference migrates.
//! - A schema 2 database a P1a manager left (rows included) migrates here to exactly what the
//!   reference makes of it, the V3 strike backfill included.
//! - The reference opens and writes a database this crate made.
//! - On a database the reference filled, this crate's read queries answer what the
//!   reference's answer (every field the reference reads; the order of every list).
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::{Path, PathBuf};
use std::process::Command;

use orch_store::read::{self, CardFilter};
use serde::Serialize;
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn reference(cmd: &str, db: &Path) -> Value {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-store/tests/parity/driver.py"))
        .arg(root.join("src"))
        .arg(cmd)
        .arg(db)
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver `{cmd}` failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
}

fn schema(conn: &rusqlite::Connection) -> Value {
    let mut stmt = conn
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_master \
             WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
        )
        .unwrap();
    let rows: Vec<Value> = stmt
        .query_map([], |r| {
            Ok(json!([
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?
            ]))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    json!({"version": orch_store::user_version(conn).unwrap(), "master": rows})
}

#[test]
fn a_new_database_has_the_reference_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let want = reference("schema", &tmp.path().join("py.db"));
    let mut conn = orch_store::open(tmp.path().join("rs.db")).unwrap();
    assert_eq!(
        orch_store::migrate(&mut conn).unwrap(),
        orch_store::SCHEMA_VERSION
    );
    assert_eq!(schema(&conn), want);
    // Migrating again changes nothing.
    assert_eq!(
        orch_store::migrate(&mut conn).unwrap(),
        orch_store::SCHEMA_VERSION
    );
    assert_eq!(schema(&conn), want);
}

#[test]
fn a_schema_2_database_migrates_as_the_reference_migrates_it() {
    let tmp = tempfile::tempdir().unwrap();
    let ours = tmp.path().join("rs.db");
    let theirs = tmp.path().join("py.db");
    assert_eq!(reference("old", &ours), json!("ok"));
    std::fs::copy(&ours, &theirs).unwrap();
    {
        let mut conn = orch_store::open(&ours).unwrap();
        assert_eq!(orch_store::user_version(&conn).unwrap(), 2);
        assert_eq!(orch_store::migrate(&mut conn).unwrap(), 3);
    }
    assert_eq!(reference("migrate", &theirs), json!(3));
    let got = reference("dump", &ours);
    let want = reference("dump", &theirs);
    assert_eq!(got, want);
    assert_eq!(
        got["tables"]["lineage_strikes"].as_array().unwrap().len(),
        5,
        "the V3 backfill turns 2 + 0 + 3 strikes into five rows"
    );
}

#[test]
fn the_reference_writes_a_database_made_here() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rs.db");
    {
        let mut conn = orch_store::open(&path).unwrap();
        orch_store::migrate(&mut conn).unwrap();
    }
    assert_eq!(
        reference("write", &path),
        json!({"version": 3, "goal": "G9"})
    );
    let conn = orch_store::open_read_only(&path).unwrap();
    let goal = read::get_goal(&conn, "G9").unwrap().unwrap();
    assert_eq!(
        (goal.prompt.as_str(), goal.state.as_str()),
        ("from python", "active")
    );
}

fn v<T: Serialize>(x: T) -> Value {
    serde_json::to_value(x).unwrap()
}

/// `got` holds every field of `want` with the same value; lists match item by item.
fn covers(got: &Value, want: &Value) -> bool {
    match (got, want) {
        (Value::Object(g), Value::Object(w)) => w
            .iter()
            .all(|(k, wv)| g.get(k).is_some_and(|gv| covers(gv, wv))),
        (Value::Array(g), Value::Array(w)) => {
            g.len() == w.len() && g.iter().zip(w).all(|(a, b)| covers(a, b))
        }
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        _ => got == want,
    }
}

/// The one planned difference: a hold kind this program does not know stays as text here
/// (the engine decides what to show), while the reference reads it as no kind. Card rows
/// carry it as `hold_kind`, hold rows (they have `fingerprint`) as `kind`.
fn forget_unknown_hold_kinds(v: &mut Value, known: &[String]) {
    match v {
        Value::Object(m) => {
            let key = if m.contains_key("fingerprint") {
                "kind"
            } else {
                "hold_kind"
            };
            let unknown = matches!(m.get(key), Some(Value::String(s)) if !known.contains(s));
            if unknown {
                m.insert(key.to_string(), Value::Null);
            }
        }
        Value::Array(a) => a
            .iter_mut()
            .for_each(|x| forget_unknown_hold_kinds(x, known)),
        _ => {}
    }
}

#[test]
fn read_queries_answer_what_the_reference_answers() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("py.db");
    let want = reference("seed", &path);
    let cards: Vec<String> = serde_json::from_value(want["cards"].clone()).unwrap();
    let conn = orch_store::open_read_only(&path).unwrap();
    let l1 = read::get_card(&conn, &cards[0])
        .unwrap()
        .unwrap()
        .lineage_id;

    let mut got = serde_json::Map::new();
    let mut put = |k: &str, x: Value| {
        got.insert(k.to_string(), x);
    };
    put("get_goal G2", v(read::get_goal(&conn, "G2").unwrap()));
    put("get_goal G9", v(read::get_goal(&conn, "G9").unwrap()));
    put(
        "list_goals",
        v(read::list_goals(&conn, None, None).unwrap()),
    );
    put(
        "list_goals R1",
        v(read::list_goals(&conn, Some("R1"), None).unwrap()),
    );
    put(
        "list_goals active,done",
        v(read::list_goals(&conn, None, Some(&["active", "done"])).unwrap()),
    );
    put(
        "list_goals R2 done",
        v(read::list_goals(&conn, Some("R2"), Some(&["done"])).unwrap()),
    );
    put("get_card 0", v(read::get_card(&conn, &cards[0]).unwrap()));
    put(
        "list_cards",
        v(read::list_cards(&conn, CardFilter::default()).unwrap()),
    );
    put(
        "list_cards G1 ready",
        v(read::list_cards(
            &conn,
            CardFilter {
                goal_id: Some("G1"),
                states: Some(&["ready"]),
                ..CardFilter::default()
            },
        )
        .unwrap()),
    );
    put(
        "list_cards lineage",
        v(read::list_cards(
            &conn,
            CardFilter {
                lineage_id: Some(&l1),
                ..CardFilter::default()
            },
        )
        .unwrap()),
    );
    put(
        "list_cards R2 held,waiting",
        v(read::list_cards(
            &conn,
            CardFilter {
                repo_id: Some("R2"),
                states: Some(&["held", "waiting"]),
                ..CardFilter::default()
            },
        )
        .unwrap()),
    );
    put(
        "deps 3",
        v(read::card_dependencies(&conn, &cards[3]).unwrap()),
    );
    put(
        "dependents 0",
        v(read::card_dependents(&conn, &cards[0]).unwrap()),
    );
    for i in [0, 2, 3] {
        put(
            &format!("hold {i}"),
            v(read::card_hold(&conn, &cards[i]).unwrap()),
        );
    }
    let l2 = read::get_card(&conn, &cards[2])
        .unwrap()
        .unwrap()
        .lineage_id;
    put("get_lineage 2", v(read::get_lineage(&conn, &l2).unwrap()));
    put(
        "list_lineages R1",
        v(read::list_lineages(&conn, "R1", None).unwrap()),
    );
    put(
        "list_lineages R1 held",
        v(read::list_lineages(&conn, "R1", Some(true)).unwrap()),
    );
    put(
        "list_lineages R1 free",
        v(read::list_lineages(&conn, "R1", Some(false)).unwrap()),
    );
    put("get_attempt A2", v(read::get_attempt(&conn, "A2").unwrap()));
    put("running", v(read::list_running_attempts(&conn).unwrap()));
    put(
        "attempts 0",
        v(read::list_attempts_for_card(&conn, &cards[0]).unwrap()),
    );
    put(
        "events",
        v(read::list_events(&conn, None, None, 200).unwrap()),
    );
    put(
        "events limit 3",
        v(read::list_events(&conn, None, None, 3).unwrap()),
    );
    put(
        "events warn",
        v(read::list_events(&conn, None, Some("warn"), 200).unwrap()),
    );
    put(
        "events since E2 limit 3",
        v(read::list_events(&conn, Some("E2"), None, 3).unwrap()),
    );
    put(
        "events since E5 high",
        v(read::list_events(&conn, Some("E5"), Some("high"), 200).unwrap()),
    );
    put("stops", v(read::active_stops(&conn).unwrap()));
    put("kv paused", v(read::kv_get(&conn, "paused").unwrap()));
    put("kv missing", v(read::kv_get(&conn, "nothing").unwrap()));

    let known: Vec<String> = serde_json::from_value(want["hold_kinds"].clone()).unwrap();
    let mut bad = Vec::new();
    for (k, w) in want.as_object().unwrap() {
        if k == "cards" || k == "hold_kinds" {
            continue;
        }
        let mut g = got
            .get(k)
            .unwrap_or_else(|| panic!("no Rust answer for {k}"))
            .clone();
        forget_unknown_hold_kinds(&mut g, &known);
        if !covers(&g, w) {
            bad.push(format!("{k}\n  reference: {w}\n  rust:      {g}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} queries differ:\n{}",
        bad.len(),
        bad.join("\n")
    );
}
