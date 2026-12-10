//! Parity with the frozen Python reference (`src/orch/mergeq.py`).
//!
//! The same situations go to the reference, through `parity/driver.py` (real git and a real
//! database in a temporary directory), and to this crate's machines, driven here with the
//! observations each situation makes. The outcome kind, the merge row status, the card state
//! and where main ends up must agree, and the situations must reach every outcome of
//! `commit_merge` and `recover`.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it
//! never skips.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use orch_mergeq::{
    CasResult, Commit, CommitOutcome, Next, Observation, Record, RecoveryKind, Request, Settle,
    Step,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Call {
    Commit,
    Recover,
}

/// One situation. Positions of main are labels: `old` (what the candidate was built on),
/// `candidate`, `other` (a commit on `old` by someone else), `descendant` (a commit on the
/// candidate), `missing` (no main ref).
#[derive(Clone, Copy, Debug)]
struct Scenario {
    name: &'static str,
    call: Call,
    lock_busy: bool,
    repo_known: bool,
    /// commit: main when the lock is taken; recover: main when recovery runs.
    main: &'static str,
    /// commit: the compare-and-swap result (`swapped`, `lost`, `failed`), `-` if not reached.
    cas: &'static str,
    /// commit, after a failed compare-and-swap: where main is.
    main_after: &'static str,
    /// recover: the COMMITTING row holds its candidate (the store always writes it; a row
    /// written outside the store may not).
    cand_recorded: bool,
}

const fn commit(name: &'static str, lock_busy: bool, main: &'static str) -> Scenario {
    Scenario {
        name,
        call: Call::Commit,
        lock_busy,
        repo_known: true,
        main,
        cas: "-",
        main_after: "-",
        cand_recorded: true,
    }
}

const fn cas(name: &'static str, cas: &'static str, main_after: &'static str) -> Scenario {
    Scenario {
        cas,
        main_after,
        ..commit(name, false, "old")
    }
}

const fn recover(
    name: &'static str,
    lock_busy: bool,
    repo_known: bool,
    main: &'static str,
) -> Scenario {
    Scenario {
        name,
        call: Call::Recover,
        lock_busy,
        repo_known,
        main,
        cas: "-",
        main_after: "-",
        cand_recorded: true,
    }
}

const fn without_candidate(name: &'static str, main: &'static str) -> Scenario {
    Scenario {
        cand_recorded: false,
        ..recover(name, false, true, main)
    }
}

const SCENARIOS: &[Scenario] = &[
    cas("commit_merges", "swapped", "-"),
    commit("commit_main_moved_before_record", false, "other"),
    commit("commit_main_missing_before_record", false, "missing"),
    cas("commit_cas_lost", "lost", "-"),
    commit("commit_lock_busy", true, "old"),
    // A stale refs/heads/main.lock: git refuses and main stays.
    cas("commit_update_ref_fails", "failed", "old"),
    cas(
        "commit_update_ref_fails_after_moving",
        "failed",
        "candidate",
    ),
    cas("commit_update_ref_fails_main_elsewhere", "failed", "other"),
    cas("commit_update_ref_fails_main_gone", "failed", "missing"),
    recover("recover_main_is_candidate", false, true, "candidate"),
    recover("recover_main_past_candidate", false, true, "descendant"),
    recover("recover_main_still_old", false, true, "old"),
    recover("recover_main_elsewhere", false, true, "other"),
    recover("recover_main_missing", false, true, "missing"),
    recover("recover_lock_busy", true, true, "old"),
    recover(
        "recover_lock_busy_main_is_candidate",
        true,
        true,
        "candidate",
    ),
    recover(
        "recover_lock_busy_main_past_candidate",
        true,
        true,
        "descendant",
    ),
    recover("recover_no_canonical_repo", false, false, "old"),
    without_candidate("recover_no_candidate_main_still_old", "old"),
    without_candidate("recover_no_candidate_main_elsewhere", "other"),
    without_candidate("recover_no_candidate_main_is_candidate", "candidate"),
];

/// kind, row status, card state, main.
type Result4 = (String, String, String, String);

fn label(main: &'static str) -> Option<&'static str> {
    (main != "missing").then_some(main)
}

/// Row and card as the reference stores them, moved by the machines' records.
struct World {
    row: &'static str,
    card: &'static str,
    main: &'static str,
}

impl World {
    fn write(&mut self, record: &Option<Record<&'static str>>) {
        match record {
            None => {}
            Some(Record::Committing { .. }) => self.row = "committing",
            Some(Record::Requeued { .. }) => (self.row, self.card) = ("queued", "queued"),
            Some(Record::Merged { .. }) => (self.row, self.card) = ("merged", "merged"),
        }
    }

    fn result(&self, kind: &str) -> Result4 {
        let s = |x: &str| x.to_string();
        (s(kind), s(self.row), s(self.card), s(self.main))
    }
}

fn run_rust(sc: &Scenario) -> Result4 {
    match sc.call {
        Call::Commit => run_commit(sc),
        Call::Recover => run_recover(sc),
    }
}

fn run_commit(sc: &Scenario) -> Result4 {
    let mut w = World {
        row: "queued",
        card: "merging",
        main: sc.main,
    };
    let (mut m, mut step): (_, Step<&'static str, CommitOutcome>) =
        Commit::start("candidate", "old");
    loop {
        w.write(&step.record);
        let obs = match &step.next {
            Next::Done(kind) => return w.result(kind.as_str()),
            Next::Unsettled => return w.result("raised"),
            Next::Ask(Request::TakeLock) if sc.lock_busy => Observation::LockBusy,
            Next::Ask(Request::TakeLock) => Observation::LockTaken,
            Next::Ask(Request::ReadMain) => Observation::Main(label(w.main)),
            Next::Ask(Request::CompareAndSwap { new, .. }) => {
                let result = match sc.cas {
                    "swapped" => {
                        w.main = *new;
                        CasResult::Swapped
                    }
                    "lost" => {
                        w.main = "other"; // someone moved main between the record and the swap
                        CasResult::Lost
                    }
                    "failed" => {
                        w.main = sc.main_after;
                        CasResult::Failed
                    }
                    other => panic!("{}: no compare-and-swap result {other:?}", sc.name),
                };
                Observation::Cas(result)
            }
            other => panic!("{}: Commit asked {other:?}", sc.name),
        };
        step = m.observe(obs).expect("the test answers what is asked");
    }
}

fn run_recover(sc: &Scenario) -> Result4 {
    let mut w = World {
        row: "committing",
        card: "merging",
        main: sc.main,
    };
    let cand = sc.cand_recorded.then_some("candidate");
    let (mut m, mut step) = Settle::start(cand, Some("old"), sc.repo_known);
    loop {
        w.write(&step.record);
        let obs = match &step.next {
            Next::Done(kind) => return w.result(RecoveryKind::as_str(*kind)),
            Next::Unsettled => return w.result("raised"),
            Next::Ask(Request::TakeLock) if sc.lock_busy => Observation::LockBusy,
            Next::Ask(Request::TakeLock) => Observation::LockTaken,
            Next::Ask(Request::ReadMain) => Observation::Main(label(w.main)),
            // The only ancestry among the labels the question can be about.
            Next::Ask(Request::IsAncestor { older, newer }) => {
                Observation::Ancestor(*older == "candidate" && *newer == "descendant")
            }
            other => panic!("{}: Settle asked {other:?}", sc.name),
        };
        step = m.observe(obs).expect("the test answers what is asked");
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

fn run_python() -> Vec<(String, Result4)> {
    let root = repo_root();
    let driver = root.join("crates/orch-mergeq/tests/parity/driver.py");
    let src = root.join("src");
    let mut input = String::new();
    for sc in SCENARIOS {
        let call = match sc.call {
            Call::Commit => "commit",
            Call::Recover => "recover",
        };
        let lock = if sc.lock_busy { "busy" } else { "free" };
        let repo = if sc.repo_known { "present" } else { "missing" };
        let cand = if sc.cand_recorded { "recorded" } else { "none" };
        input += &format!(
            "{} {call} {lock} {repo} {} {} {} {cand}\n",
            sc.name, sc.main, sc.cas, sc.main_after
        );
    }
    let mut child = Command::new("python3")
        .arg("-I")
        .arg(&driver)
        .arg(&src)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| {
            panic!(
                "python3 could not be started ({e}): this test compares orch-mergeq with the \
                 Python reference and needs python3 (3.12 or newer) on PATH"
            )
        });
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "the Python reference driver failed ({}):\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
        stdout
    );
    stdout
        .lines()
        .map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            assert_eq!(f.len(), 5, "driver line {line:?}");
            let s = |i: usize| f[i].to_string();
            (s(0), (s(1), s(2), s(3), s(4)))
        })
        .collect()
}

#[test]
fn orch_mergeq_agrees_with_the_python_reference() {
    let python = run_python();
    assert_eq!(
        python.len(),
        SCENARIOS.len(),
        "the driver answered {} of {} situations",
        python.len(),
        SCENARIOS.len()
    );
    let mut diffs = Vec::new();
    for (sc, (name, py)) in SCENARIOS.iter().zip(&python) {
        assert_eq!(*name, sc.name);
        let rust = run_rust(sc);
        eprintln!("{:<40} python {py:?}  rust {rust:?}", sc.name);
        if rust != *py {
            diffs.push(format!("{}: python {py:?}, rust {rust:?}", sc.name));
        }
    }
    assert!(diffs.is_empty(), "disagreements:\n{}", diffs.join("\n"));

    // Every outcome of commit_merge and recover is covered.
    let kinds = |call| -> BTreeSet<String> {
        SCENARIOS
            .iter()
            .zip(&python)
            .filter(|(sc, _)| sc.call == call)
            .map(|(_, (_, py))| py.0.clone())
            .collect()
    };
    let commit: BTreeSet<String> = [
        CommitOutcome::Merged,
        CommitOutcome::Requeued,
        CommitOutcome::Busy,
        CommitOutcome::GitError,
    ]
    .iter()
    .map(|k| k.as_str().to_string())
    .collect();
    let recover: BTreeSet<String> = [
        RecoveryKind::Merged,
        RecoveryKind::Retry,
        RecoveryKind::Rebuild,
        RecoveryKind::Skipped,
    ]
    .iter()
    .map(|k| k.as_str().to_string())
    .collect();
    assert!(
        kinds(Call::Commit).is_superset(&commit),
        "{:?}",
        kinds(Call::Commit)
    );
    assert_eq!(kinds(Call::Recover), recover);
}
