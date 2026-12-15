//! Parity of `orch_engine::peercheck` with the frozen Python reference
//! (`src/orch/peercheck.py`).
//!
//! The driver (`tests/parity/peercheck_driver.py`) takes the `ps` captures and the
//! parametrized (comm, args) lists of `tests/test_peercheck.py`, adds seeded random rows,
//! `ps` text and process tables, and prints each case with the reference's answer. This test
//! asks the port the same and compares: `parse_ps`, the agent name, host app and CLI name of
//! a row, `ancestry`, `agent_cli_above`, `check_human_peer` (level, every reason, agent and
//! code) and `check_commander_peer`.
//!
//! Where `check_human_peer` departs from the reference on purpose (`FOREGROUND_UNKNOWN`),
//! the case is compared with the engine's verdict written out from the reference's; every
//! other answer is compared with the reference as it is.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::peercheck::{
    self, HumanCheck, PeerIdentity, PeerVerdict, ProcRow, ProcTable, ProcessTableError,
};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/peercheck_driver.py"))
        .arg(root.join("src"))
        .arg(root.join("tests/test_peercheck.py"))
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
});

fn s(v: &Value) -> String {
    v.as_str().expect("a string").to_string()
}

fn opt_s(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

fn i(v: &Value) -> i64 {
    v.as_i64().expect("an integer")
}

fn row_of(v: &Value) -> ProcRow {
    ProcRow {
        pid: i(&v["pid"]),
        ppid: i(&v["ppid"]),
        pgid: i(&v["pgid"]),
        uid: i(&v["uid"]),
        tty: opt_s(&v["tty"]),
        comm: s(&v["comm"]),
        args: s(&v["args"]),
        tpgid: v["tpgid"].as_i64(),
    }
}

fn row_json(r: &ProcRow) -> Value {
    json!({
        "pid": r.pid, "ppid": r.ppid, "pgid": r.pgid, "uid": r.uid, "tty": r.tty,
        "comm": r.comm, "args": r.args, "tpgid": r.tpgid,
    })
}

fn verdict_json(v: &PeerVerdict) -> Value {
    json!({"level": v.level.as_str(), "reasons": v.reasons, "agent": v.agent, "code": v.code()})
}

/// (id, reason) of the one place `check_human_peer` departs from the reference on purpose.
const FOREGROUND_UNKNOWN: (&str, &str) = (
    "GA-6",
    "a tty whose foreground group ps cannot tell is read-only, not trusted",
);

/// The engine's verdict where `FOREGROUND_UNKNOWN` applies, from the reference's `want`:
/// read-only, with `terminal_foreground_unknown` as the first reason and the code. `None`
/// where it does not apply (no row, no tty, a known group, foreground not required, deny).
fn foreground_unknown(row: Option<&ProcRow>, ck: &HumanCheck, want: &Value) -> Option<Value> {
    let row = row?;
    if row.tty.is_none() || row.tpgid.is_some() || !ck.require_foreground || want["level"] == "deny"
    {
        return None;
    }
    let mut reasons = vec![json!(format!(
        "terminal_foreground_unknown:pgid={}",
        row.pgid
    ))];
    reasons.extend(want["reasons"].as_array().expect("reasons").iter().cloned());
    Some(json!({
        "level": "readonly", "reasons": reasons, "agent": want["agent"],
        "code": "terminal_foreground_unknown",
    }))
}

/// Collects up to a few mismatches, then fails with them and the total.
#[derive(Default)]
struct Diffs {
    total: usize,
    shown: Vec<String>,
}

impl Diffs {
    fn check(&mut self, what: &str, case: &Value, want: &Value, got: &Value) {
        if want != got {
            self.total += 1;
            if self.shown.len() < 8 {
                self.shown.push(format!(
                    "{what}\n  case: {case}\n  want: {want}\n  got:  {got}"
                ));
            }
        }
    }

    fn finish(self, cases: usize) {
        assert!(cases > 0, "the driver gave no cases");
        assert!(
            self.total == 0,
            "{} of {cases} cases differ from the reference:\n{}",
            self.total,
            self.shown.join("\n")
        );
    }
}

#[test]
fn parse_ps_matches_the_reference() {
    let cases = REFERENCE["parse"].as_array().unwrap();
    let mut diffs = Diffs::default();
    for case in cases {
        let want = match case.get("error") {
            Some(e) => json!({"error": e}),
            None => json!({"rows": case["rows"]}),
        };
        let got = match peercheck::parse_ps(case["text"].as_str().unwrap()) {
            Ok(t) => json!({"rows": t.values().map(row_json).collect::<Vec<_>>()}),
            Err(ProcessTableError(e)) => json!({"error": e}),
        };
        diffs.check("parse_ps", &case["text"], &want, &got);
    }
    // The captures parse to rows, and some random text has a duplicate pid.
    assert!(cases[0]["rows"].as_array().is_some_and(|r| r.len() > 10));
    assert!(cases.iter().any(|c| c.get("error").is_some()));
    diffs.finish(cases.len());
}

#[test]
fn agent_detection_matches_the_reference() {
    let cases = REFERENCE["rows"].as_array().unwrap();
    let mut diffs = Diffs::default();
    for case in cases {
        let r = ProcRow {
            pid: 1000,
            ppid: 1,
            pgid: 1000,
            uid: 501,
            tty: Some("ttys001".into()),
            comm: s(&case["comm"]),
            args: s(&case["args"]),
            tpgid: None,
        };
        let home = case["home"].as_str();
        let want = json!([case["agent_name"], case["host_app"], case["cli_name"]]);
        let got = json!([
            peercheck::agent_name(&r),
            peercheck::agent_host_app(&r, home),
            peercheck::agent_cli_name(&r, home),
        ]);
        diffs.check("agent detection", case, &want, &got);
    }
    // Every kind of answer is covered.
    let has = |f: &str| cases.iter().any(|c| !c[f].is_null());
    assert!(has("host_app") && has("cli_name"));
    assert!(cases.iter().any(|c| c["agent_name"].is_null()));
    diffs.finish(cases.len());
}

#[test]
fn verdicts_match_the_reference() {
    let tables = REFERENCE["tables"].as_array().unwrap();
    let mut diffs = Diffs::default();
    let mut cases = 0;
    let mut departed = 0;
    let mut levels = BTreeSet::new();
    for t in tables {
        let table: ProcTable = t["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (i(&r["pid"]), row_of(r)))
            .collect();
        for case in t["human"].as_array().unwrap() {
            cases += 1;
            let pid = i(&case["pid"]);
            let ident = PeerIdentity {
                pid,
                uid: i(&case["uid"]),
                pidversion: None,
            };
            let ck = HumanCheck {
                my_uid: i(&case["my_uid"]),
                manager_spawned_pgids: case["pgids"].as_array().unwrap().iter().map(i).collect(),
                manager_pid: i(&case["manager_pid"]),
                require_foreground: case["require_foreground"].as_bool().unwrap(),
                own_home: opt_s(&case["home"]),
            };
            let v = peercheck::check_human_peer(&ident, &table, &ck);
            levels.insert(v.level);
            let home = ck.own_home.as_deref();
            let got = json!({
                "verdict": verdict_json(&v),
                "above": peercheck::agent_cli_above(pid, &table, home),
                "ancestry": peercheck::ancestry(pid, &table).iter().map(|r| r.pid).collect::<Vec<_>>(),
            });
            let mut verdict = case["verdict"].clone();
            if let Some(engine) = foreground_unknown(table.get(&pid), &ck, &verdict) {
                verdict = engine;
                departed += 1;
            }
            let want = json!({
                "verdict": verdict, "above": case["above"], "ancestry": case["ancestry"],
            });
            diffs.check("check_human_peer", case, &want, &got);
        }
        for case in t["commander"].as_array().unwrap() {
            cases += 1;
            let ident = PeerIdentity {
                pid: i(&case["pid"]),
                uid: i(&case["uid"]),
                pidversion: None,
            };
            let v = peercheck::check_commander_peer(
                &ident,
                &table,
                case["lease"].as_i64(),
                i(&case["my_uid"]),
            );
            diffs.check(
                "check_commander_peer",
                case,
                &case["verdict"],
                &verdict_json(&v),
            );
        }
    }
    assert_eq!(levels.len(), 4, "every level is reached: {levels:?}");
    let (id, why) = FOREGROUND_UNKNOWN;
    assert!(departed > 0, "{id} ({why}) has driver cases");
    diffs.finish(cases);
}
