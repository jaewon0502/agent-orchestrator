//! The ledger of rules and the ratchet (`gates`).

use std::collections::BTreeSet;

use orch_store::gates::{self, Counts};
use orch_store::{Connection, StoreError, migrate, write};

fn db(goals: u32) -> Result<Connection, StoreError> {
    let mut db = Connection::open_in_memory()?;
    migrate(&mut db)?;
    db.execute(
        "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at) \
         VALUES ('R1', '/s', '/c', 'main', 1)",
        [],
    )?;
    for n in 1..=goals {
        db.execute(
            "INSERT INTO goals(id, repo_id, prompt, state, allowed_effects, created_at, updated_at) \
             VALUES (?1, 'R1', 'p', 'active', '[]', ?2, ?2)",
            (format!("G{n}"), n),
        )?;
    }
    Ok(db)
}

#[test]
fn each_rule_that_fires_is_one_row_and_only_the_last_thirty_goals_keep_theirs()
-> Result<(), StoreError> {
    let mut db = db(31)?;
    let fire = |db: &mut Connection, goal: &str, rules: &[&str]| {
        let rules: BTreeSet<&str> = rules.iter().copied().collect();
        write(db, |tx| {
            gates::rules_fired(tx, "check", goal, None, &rules, 5.0)
        })
    };
    fire(&mut db, "G2", &["a", "b"])?;
    fire(&mut db, "G2", &["a"])?;
    // The oldest of 31 goals has its rows only until the next one is written.
    fire(&mut db, "G1", &["a"])?;
    let rows = |db: &Connection| -> Result<Vec<(String, String, String)>, StoreError> {
        let mut q = db.prepare("SELECT goal_id, rule_id, source FROM rule_firings ORDER BY id")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let row = |rule: &str| ("G2".to_owned(), rule.to_owned(), "check".to_owned());
    assert_eq!(rows(&db)?, [row("a"), row("b"), row("a")]);
    Ok(())
}

#[test]
fn the_baseline_only_sinks() -> Result<(), StoreError> {
    let mut db = db(0)?;
    let counts = |all: &[(&str, &str, i64)]| -> Counts {
        let pair =
            |(rule, path, n): &(&str, &str, i64)| (((*rule).to_owned(), (*path).to_owned()), *n);
        all.iter().map(pair).collect()
    };
    let first = counts(&[
        ("F401", "a.py", 3),
        ("F401", "b.py", 1),
        ("B006", "a.py", 0),
    ]);
    write(&mut db, |tx| gates::start_ratchet(tx, "R1", &first, 1.0))?;
    let kept = counts(&[("F401", "a.py", 3), ("F401", "b.py", 1)]);
    assert_eq!(gates::ratchet(&db, "R1")?, kept);

    // More than before, and a pair that had none, change nothing. Fewer lower it.
    let merged = counts(&[
        ("F401", "a.py", 9),
        ("F401", "b.py", 0),
        ("E501", "c.py", 2),
    ]);
    write(&mut db, |tx| gates::sink_ratchet(tx, "R1", &merged, 2.0))?;
    write(&mut db, |tx| gates::start_ratchet(tx, "R1", &first, 3.0))?;
    assert_eq!(
        gates::ratchet(&db, "R1")?[&("F401".into(), "a.py".into())],
        3
    );
    write(&mut db, |tx| {
        gates::sink_ratchet(tx, "R1", &counts(&[("F401", "a.py", 2)]), 4.0)
    })?;
    assert_eq!(
        gates::ratchet(&db, "R1")?[&("F401".into(), "a.py".into())],
        2
    );
    Ok(())
}
