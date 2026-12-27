//! How far a call moved the limits of its account (§12, `ledger.quota_pct`): only what the CLI's
//! own reports before and after it say.

use orch_store::quota::{Aside, began, ended, manager_started};
use orch_store::work::{LedgerRow, Usage, ledger_append};
use orch_store::{Connection, migrate, v4, write};
use serde_json::{Value, json};

struct Account(Connection);

impl Account {
    fn new() -> Self {
        let mut db = Connection::open_in_memory().unwrap();
        migrate(&mut db).unwrap();
        db.execute_batch(
            "INSERT INTO offerings (id, harness, route, model_alias, model, model_vendor,
                 limit_owner, updated_at)
             VALUES ('a1', 'codex', 'r', 'm', 'm', 'openai', 'openai:subscription', 1),
                    ('a2', 'codex', 'r', 'n', 'n', 'openai', 'openai:subscription', 1),
                    ('b1', 'claude', 'r', 'm', 'm', 'anthropic', 'anthropic:subscription', 1),
                    ('c1', 'agy', 'r', 'm', 'm', 'google', 'google:subscription', 1);",
        )
        .unwrap();
        Self(db)
    }

    fn told(&mut self, vendor: &str, at: f64, window: &str, used: f64, resets_at: f64) {
        let account = format!("{vendor}:subscription");
        let source = if vendor == "google" {
            "probe"
        } else {
            "passive"
        };
        write(&mut self.0, |tx| {
            v4::record_quota_observation(tx, &account, window, used, Some(resets_at), at, source)
        })
        .unwrap();
    }

    /// Codex told with the end of a worker's turn what the short window has used.
    fn said(&mut self, at: f64, used: f64) {
        self.told("openai", at, "five_hour", used, 90_000.0);
    }

    fn ran(&mut self, offering: &str, from: f64, to: f64) -> i64 {
        write(&mut self.0, |tx| {
            let row = LedgerRow {
                attempt_id: None,
                offering_id: offering,
                usage: Usage::default(),
                duration_s: Some(to - from),
            };
            ledger_append(tx, &row, to)
        })
        .unwrap()
    }

    fn moved(&self, id: i64) -> Option<Value> {
        let sql = "SELECT quota_pct FROM ledger WHERE id = ?1";
        let text: Option<String> = self.0.query_row(sql, [id], |r| r.get(0)).unwrap();
        text.map(|t| serde_json::from_str(&t).unwrap())
    }
}

#[test]
fn a_call_moved_a_window_from_the_report_before_it_to_its_own() {
    let mut a = Account::new();
    a.said(119.0, 0.40);
    a.told("openai", 119.0, "seven_day", 0.10, 500_000.0);
    let first = a.ran("a1", 100.0, 120.0);
    // Nothing told where the account stood before the first call.
    assert_eq!(a.moved(first), None);
    a.said(159.0, 0.435);
    // The reset is the same one, rounded.
    a.told("openai", 159.0, "seven_day", 0.10, 500_001.0);
    a.told("openai", 159.0, "10m", 0.2, 500_000.0);
    // What runs on another account changes nothing.
    a.ran("b1", 105.0, 155.0);
    let second = a.ran("a2", 130.0, 160.0);
    // A window that did not move is known, one without a report before the call is not.
    assert_eq!(
        a.moved(second),
        Some(json!({"five_hour": 3.5, "seven_day": 0.0}))
    );
}

#[test]
fn a_call_whose_reports_do_not_tell_stays_empty() {
    // The call ran without a report of its own.
    let mut a = Account::new();
    a.said(119.0, 0.4);
    a.ran("a1", 100.0, 120.0);
    let id = a.ran("a1", 130.0, 160.0);
    assert_eq!(a.moved(id), None);

    // The window began anew in between.
    let mut a = Account::new();
    a.said(119.0, 0.4);
    a.ran("a1", 100.0, 120.0);
    a.told("openai", 159.0, "five_hour", 0.5, 108_000.0);
    let id = a.ran("a1", 130.0, 160.0);
    assert_eq!(a.moved(id), None);

    // The last report is from long before: the person may have used the account since.
    let mut a = Account::new();
    a.said(119.0, 0.4);
    a.ran("a1", 100.0, 120.0);
    a.said(2159.0, 0.5);
    let id = a.ran("a1", 2100.0, 2160.0);
    assert_eq!(a.moved(id), None);

    // A judge, whose reports are not kept, used the account in between.
    let mut a = Account::new();
    a.said(119.0, 0.4);
    a.ran("a1", 100.0, 120.0);
    a.ran("a2", 121.0, 129.0);
    a.said(159.0, 0.5);
    let id = a.ran("a1", 130.0, 160.0);
    assert_eq!(a.moved(id), None);
}

/// A report from early in a call leaves out what the call went on to use, so the next one's own
/// report would have that in it.
#[test]
fn a_cli_that_does_not_tell_at_the_end_of_a_call_leaves_it_empty() {
    // `claude -p` tells once, after its first answer. The run before moved the ten points.
    let mut a = Account::new();
    a.told("anthropic", 103.0, "five_hour", 0.40, 90_000.0);
    a.ran("b1", 100.0, 1300.0);
    a.told("anthropic", 1363.0, "five_hour", 0.50, 90_000.0);
    let id = a.ran("b1", 1360.0, 1900.0);
    assert_eq!(a.moved(id), None);

    // agy is asked before a turn.
    let mut a = Account::new();
    a.told("google", 101.0, "weekly", 0.4, 90_000.0);
    a.ran("c1", 100.0, 120.0);
    a.told("google", 131.0, "weekly", 0.5, 90_000.0);
    let id = a.ran("c1", 130.0, 160.0);
    assert_eq!(a.moved(id), None);
}

#[test]
fn calls_that_ran_beside_each_other_stay_empty() {
    let mut a = Account::new();
    a.said(119.0, 0.4);
    a.ran("a1", 100.0, 120.0);
    a.said(159.0, 0.5);
    let id = a.ran("a1", 130.0, 160.0);
    assert!(a.moved(id).is_some());
    // A judge that began meanwhile ends later, and only then is it in the ledger.
    let judge = a.ran("a2", 140.0, 170.0);
    assert_eq!((a.moved(id), a.moved(judge)), (None, None));

    // A worker that still runs has no row yet.
    a.0.execute_batch(
        "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
             VALUES ('R1', 'src', 'r.git', 'main', 1);
         INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
             VALUES ('G1', 'R1', 'goal', 'active', '[]', 1, 1);
         INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
             VALUES ('L1', 'R1', '[]', '[]', 1, 1);
         INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state,
                 created_at, updated_at)
             VALUES ('C1', 'G1', 'R1', 'L1', 'a', 'build', '{}', 'running', 1, 1);
         INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha,
                 start_tree, started_at)
             VALUES ('A1', 'C1', 'L1', 'build', 'a2', 'mac', '', '', 205);",
    )
    .unwrap();
    a.said(165.0, 0.5);
    a.said(229.0, 0.6);
    let id = a.ran("a1", 200.0, 230.0);
    assert_eq!(a.moved(id), None);
}

/// A judge or a planning call has no attempt, and its row comes only with its end.
#[test]
fn a_call_that_still_runs_leaves_what_ends_beside_it_empty() {
    for which in [Aside::Judge, Aside::Plan] {
        // On another account, on this one, over by then, and cut off with its manager.
        for (offering, over, restarted, known) in [
            ("b1", false, false, true),
            ("a2", false, false, false),
            ("a2", true, false, true),
            ("a2", false, true, true),
        ] {
            let mut a = Account::new();
            write(&mut a.0, |tx| {
                began(tx, which, offering, 90.0)?;
                if over {
                    ended(tx, which)?;
                }
                if restarted {
                    manager_started(tx, 95.0)?;
                }
                Ok(())
            })
            .unwrap();
            a.said(119.0, 0.4);
            a.ran("a1", 100.0, 120.0);
            a.said(159.0, 0.5);
            let id = a.ran("a1", 130.0, 160.0);
            assert_eq!(a.moved(id).is_some(), known, "{which:?} {offering}");
        }
    }
}
