//! Stored full-test baselines of a base tree (r2places `load_baseline` and
//! `save_baselines`, DN-13). One base tree's full suite is measured once and
//! then read from `check_results`, so a dispatch, a check and a restart do
//! not run main's full tests again.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use orch_store::work::{CheckRecord, put_check_result};
use orch_store::{Connection, StoreError, Transaction};
use serde_json::{Value, json};

use super::engine::{Error, Result};
use crate::junit::{
    CARGO, CaseResult, CaseStatus, GENERIC, GO, GOTESTSUM, JEST, JunitReport, NEXTEST, PYTEST,
    VITEST,
};

const FORMATS: &[&str] = &[PYTEST, JEST, VITEST, GOTESTSUM, NEXTEST, GENERIC, GO, CARGO];

/// r2places `junit_to_json`: statuses only, messages stay out.
fn to_json(r: &JunitReport) -> Value {
    json!({
        "format": r.format,
        "cases": r.cases.iter().map(|c| json!([
            c.id, c.status.as_str(), i64::from(c.xfail), i64::from(c.xpass_strict),
            i64::from(c.retried),
        ])).collect::<Vec<_>>(),
        "collection_errors": r.collection_errors,
        "deselected": r.deselected,
    })
}

/// r2places `junit_from_json`: None for anything it cannot read whole.
fn from_json(d: &Value) -> Option<JunitReport> {
    let format = d["format"].as_str()?;
    let format = FORMATS.iter().copied().find(|f| *f == format)?;
    let flag = |v: &Value| match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|n| n != 0),
        _ => None,
    };
    let mut cases = Vec::new();
    for c in d["cases"].as_array()? {
        let c = c.as_array()?;
        if c.len() < 5 {
            return None;
        }
        let status = match c[1].as_str()? {
            "passed" => CaseStatus::Passed,
            "failed" => CaseStatus::Failed,
            "error" => CaseStatus::Error,
            "skipped" => CaseStatus::Skipped,
            _ => return None,
        };
        cases.push(CaseResult {
            id: c[0].as_str()?.to_owned(),
            status,
            xfail: flag(&c[2])?,
            xpass_strict: flag(&c[3])?,
            retried: flag(&c[4])?,
            message: String::new(),
        });
    }
    let collection_errors = match d.get("collection_errors") {
        None => Vec::new(),
        Some(v) => v
            .as_array()?
            .iter()
            .map(|e| e.as_str().map(str::to_owned))
            .collect::<Option<_>>()?,
    };
    let deselected = match d.get("deselected") {
        None => 0,
        Some(v) => v.as_u64()?,
    };
    Some(JunitReport {
        format,
        cases,
        collection_errors,
        deselected,
        collection_missing: Vec::new(),
    })
}

/// r2places `_baseline_outcome`.
fn outcome(r: &JunitReport) -> &'static str {
    if !r.collection_errors.is_empty() {
        "collect_error"
    } else if r
        .cases
        .iter()
        .any(|c| matches!(c.status, CaseStatus::Failed | CaseStatus::Error))
    {
        "fail"
    } else {
        "pass"
    }
}

/// The latest stored baseline of `tree`: its report, then its reruns. Only a
/// pass or fail counts. Unreadable reruns are dropped, so they run again.
pub(super) fn stored(
    conn: &Connection,
    repo: &str,
    tree: &str,
    key: &str,
) -> Result<Option<Vec<JunitReport>>> {
    let row = conn
        .prepare(
            "SELECT report FROM check_results WHERE repo_id=? AND purpose='baseline'
             AND from_tree='' AND tree=? AND config_key=? AND outcome IN ('pass', 'fail')
             ORDER BY checked_at DESC, id DESC LIMIT 1",
        )
        .and_then(|mut q| {
            q.query_map((repo, tree, key), |r| r.get::<_, String>(0))?
                .next()
                .transpose()
        })
        .map_err(|_| Error::Invalid("cannot read stored baselines"))?;
    let Some(rec) = row.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()) else {
        return Ok(None);
    };
    let Some(report) = from_json(&rec["report"]) else {
        return Ok(None);
    };
    let reruns = rec["reruns"]
        .as_array()
        .and_then(|r| r.iter().map(from_json).collect::<Option<Vec<_>>>())
        .unwrap_or_default();
    Ok(Some(std::iter::once(report).chain(reruns).collect()))
}

/// Store one base tree's runs (r2places `save_baselines`).
pub(super) fn save(
    tx: &Transaction<'_>,
    repo: &str,
    tree: &str,
    key: &str,
    runs: &[JunitReport],
    now: f64,
) -> std::result::Result<(), StoreError> {
    let Some((first, reruns)) = runs.split_first() else {
        return Ok(());
    };
    put_check_result(
        tx,
        &CheckRecord {
            repo_id: repo,
            purpose: "baseline",
            from_tree: "",
            tree,
            config_key: key,
            outcome: outcome(first),
            report: &json!({"report": to_json(first), "reruns": reruns.iter().map(to_json).collect::<Vec<_>>()}),
            card_id: None,
            attempt_id: None,
            checked_at: now,
        },
    )?;
    Ok(())
}

/// One check's baseline cache: base tree to its full-test runs, the first
/// report and then its reruns, and how many of them are already stored.
/// Shared, so that a check can run on a helper thread (`ports::aside`); no lock is
/// held while a run is measured.
#[derive(Default)]
pub(super) struct Baselines {
    runs: Mutex<BTreeMap<String, Vec<JunitReport>>>,
    saved: Mutex<BTreeMap<String, usize>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Baselines {
    /// r2places `load_baseline`: put the stored baseline of `tree` into the cache.
    pub fn load(&self, conn: &Connection, repo: &str, tree: &str, key: &str) -> Result<()> {
        if lock(&self.runs).contains_key(tree) {
            return Ok(());
        }
        if let Some(runs) = stored(conn, repo, tree, key)? {
            lock(&self.saved).insert(tree.to_owned(), runs.len());
            lock(&self.runs).insert(tree.to_owned(), runs);
        }
        Ok(())
    }

    /// The `n`th full-test run of `tree`, measuring it with `measure` the first time.
    pub fn run<E>(
        &self,
        tree: &str,
        n: usize,
        measure: impl FnOnce() -> std::result::Result<JunitReport, E>,
    ) -> std::result::Result<JunitReport, E> {
        let cached = lock(&self.runs).get(tree).and_then(|r| r.get(n)).cloned();
        if let Some(report) = cached {
            return Ok(report);
        }
        let report = measure()?;
        let mut runs = lock(&self.runs);
        let runs = runs.entry(tree.to_owned()).or_default();
        // Only a run in order extends the cache.
        if runs.len() == n {
            runs.push(report.clone());
        }
        Ok(report)
    }

    /// Store every base tree whose runs grew since they were loaded or saved.
    pub fn save(
        &self,
        conn: &mut Connection,
        repo: &str,
        key: &str,
        now: f64,
    ) -> std::result::Result<(), StoreError> {
        let pending: Vec<(String, Vec<JunitReport>)> = {
            let saved = lock(&self.saved);
            lock(&self.runs)
                .iter()
                .filter(|(tree, runs)| !runs.is_empty() && saved.get(*tree) != Some(&runs.len()))
                .map(|(tree, runs)| (tree.clone(), runs.clone()))
                .collect()
        };
        for (tree, runs) in pending {
            orch_store::write(conn, |tx| save(tx, repo, &tree, key, &runs, now))?;
            lock(&self.saved).insert(tree, runs.len());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(id: &str, status: CaseStatus) -> CaseResult {
        CaseResult {
            id: id.into(),
            status,
            xfail: false,
            xpass_strict: true,
            retried: false,
            message: "dropped".into(),
        }
    }

    #[test]
    fn a_stored_report_keeps_its_statuses_and_drops_messages() {
        let report = JunitReport {
            format: PYTEST,
            cases: vec![
                case("t::a", CaseStatus::Passed),
                case("t::b", CaseStatus::Failed),
            ],
            collection_errors: vec![],
            deselected: 2,
            collection_missing: vec![],
        };
        let back = from_json(&to_json(&report)).unwrap();
        assert_eq!(back.cases.len(), 2);
        assert_eq!(back.cases[1].status, CaseStatus::Failed);
        assert!(back.cases[0].xpass_strict);
        assert_eq!(back.cases[0].message, "");
        assert_eq!(back.deselected, 2);
        assert_eq!(outcome(&back), "fail");
        let mut bad = to_json(&report);
        bad["cases"][0][1] = json!("unknown");
        assert!(from_json(&bad).is_none());
        bad["format"] = json!("other");
        assert!(from_json(&bad).is_none());
    }

    #[test]
    fn the_cache_measures_each_run_once_and_in_order() {
        let cache = Baselines::default();
        let report = |n| JunitReport {
            format: PYTEST,
            cases: vec![],
            collection_errors: vec![],
            deselected: n,
            collection_missing: vec![],
        };
        let mut calls = 0;
        for n in [0, 0, 1, 1] {
            let got = cache
                .run("T", n, || {
                    calls += 1;
                    Ok::<_, ()>(report(n as u64))
                })
                .unwrap();
            assert_eq!(got.deselected, n as u64);
        }
        assert_eq!(calls, 2);
        // A run out of order is measured but not kept.
        cache.run("T", 5, || Ok::<_, ()>(report(5))).unwrap();
        assert_eq!(lock(&cache.runs)["T"].len(), 2);
    }
}
