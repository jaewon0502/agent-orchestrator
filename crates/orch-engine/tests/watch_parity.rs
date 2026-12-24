//! Manager watch parity with Python. Only a fake clock and process table are used.
//!
//! Where `is_our_manager` departs from the reference on purpose, the command line is in
//! `DEPARTURES` with the engine's answer, and every other command line still matches the
//! reference.

use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use orch_engine::manager::ports::Clock;
use orch_engine::manager::watch::{self, GRACE_S, Runtime, Signal, Stop, watch_once};
use orch_engine::peercheck::ProcRow;
use orch_engine::state::{StatePaths, write_heartbeat};
use serde_json::{Value, json};

fn old_lock(path: &Path) {
    fs::write(path, "42\n").unwrap();
    fs::File::open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
}

fn reference(tmp: &Path, rows: &Value) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/watch.py"))
        .arg(root.join("src"))
        .arg(tmp)
        .arg(rows.to_string())
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn manager() -> ProcRow {
    ProcRow {
        pid: 42,
        ppid: 1,
        pgid: 42,
        uid: 501,
        tty: None,
        comm: "python".into(),
        args: "python -m orch.manager".into(),
        tpgid: None,
    }
}

fn row(comm: &str, args: &str) -> ProcRow {
    ProcRow {
        comm: comm.into(),
        args: args.into(),
        ..manager()
    }
}

/// Launch forms of a live manager (kernel short name, command line): `orch.launchd` starts
/// `PYTHON -m orch.manager`, and `orch` runs `__manager --resident-local REPO PYTHON`.
const MANAGERS: &[(&str, &str)] = &[
    ("python", "python -m orch.manager"),
    (
        "Python",
        "/Library/Frameworks/Python.framework/Versions/3.14/Resources/Python.app/Contents/MacOS/Python -m orch.manager",
    ),
    (
        "python3.14",
        "/opt/venv/bin/python3 -IB -X utf8 -Wd -m orch.manager",
    ),
    (
        "orch",
        "/usr/local/bin/orch __manager --resident-local R1 /usr/bin/python3",
    ),
    (
        "orch",
        "orch __manager --resident-local R1 /opt/venv/bin/python",
    ),
];

/// What a stale lock's pid may run once another process of the same user reuses it: a
/// command that only mentions the manager, an interpreter spelling `orch.launchd` never
/// starts, or a launch form `ps` cannot give back because a path in it holds white space
/// (GA-3).
const NOT_MANAGERS: &[(&str, &str)] = &[
    ("echo", "echo __manager --resident-local"),
    ("orch", "orch status --resident-local __manager"),
    (
        "orch",
        "orch --resident-local __manager R1 /usr/bin/python3",
    ),
    ("orch", "orch __manager --resident-local R1"),
    ("orch", "orch __manager --resident-local R1 python3"),
    (
        "orch",
        "orch __manager --resident-local R1 /usr/bin/python3 extra",
    ),
    (
        "orch",
        "orch __manager --worker-once R1 C1 --resident-local",
    ),
    (
        "echo",
        "/bin/echo orch __manager --resident-local R1 /usr/bin/python3",
    ),
    (
        "bash",
        "orch __manager --resident-local R1 /usr/bin/python3",
    ),
    ("echo", "echo orch.manager"),
    ("echo", "echo -m orch.manager"),
    ("grep", "grep -rn orch.manager src"),
    ("python3", "python3 orch.manager"),
    ("python3", "python3 -c orch.manager"),
    ("python3", "python3 -m pydoc orch.manager"),
    ("python3", "python3 -m orch.manager extra"),
    ("python3", "python3 -W -m orch.manager"),
    ("python", "python -m orch.manager.watch"),
    ("bash", "/opt/venv/bin/python -m orch.manager"),
    ("python3", "python3 -Im orch.manager"),
    ("python3", "python3 -morch.manager"),
    (
        "python3",
        "python3 --check-hash-based-pycs never -m orch.manager",
    ),
    ("python3.14d", "python3.14d -m orch.manager"),
    (
        "python3.14",
        "/Library/Application Support/py/bin/python3 -m orch.manager",
    ),
    (
        "orch",
        "/opt/my tools/orch __manager --resident-local R1 /usr/bin/python3",
    ),
    (
        "orch",
        "orch __manager --resident-local R1 /opt/my py/bin/python3",
    ),
];

/// Why `is_our_manager` departs from the reference's `MANAGER_MARK in row.args.split()`, by
/// id. GA-1 and GA-3 keep the watchdog from signalling a process that reused the pid.
const WHY: &[(&str, &str)] = &[
    (
        "GA-1",
        "only `PYTHON [options] -m orch.manager` counts, as `orch.launchd` starts it, with an \
         interpreter as the kernel short name too; spellings it never uses (`-Im`, long \
         options, a debug build's name) do not",
    ),
    (
        "GA-2",
        "`orch __manager --resident-local REPO PYTHON`, the Rust resident manager, counts",
    ),
    (
        "GA-3",
        "`ps` joins arguments with spaces: a launch with white space in a path is ambiguous",
    ),
];

/// (id, command line, the engine's answer).
type Departure = (&'static str, &'static str, bool);

/// Command lines where `is_our_manager` departs from the reference on purpose.
const DEPARTURES: &[Departure] = &[
    ("GA-1", "echo orch.manager", false),
    ("GA-1", "echo -m orch.manager", false),
    ("GA-1", "grep -rn orch.manager src", false),
    ("GA-1", "python3 orch.manager", false),
    ("GA-1", "python3 -c orch.manager", false),
    ("GA-1", "python3 -m pydoc orch.manager", false),
    ("GA-1", "python3 -m orch.manager extra", false),
    ("GA-1", "python3 -W -m orch.manager", false),
    ("GA-1", "/opt/venv/bin/python -m orch.manager", false),
    ("GA-1", "python3 -Im orch.manager", false),
    (
        "GA-1",
        "python3 --check-hash-based-pycs never -m orch.manager",
        false,
    ),
    ("GA-1", "python3.14d -m orch.manager", false),
    (
        "GA-2",
        "/usr/local/bin/orch __manager --resident-local R1 /usr/bin/python3",
        true,
    ),
    (
        "GA-2",
        "orch __manager --resident-local R1 /opt/venv/bin/python",
        true,
    ),
    (
        "GA-3",
        "/Library/Application Support/py/bin/python3 -m orch.manager",
        false,
    ),
];

fn why(id: &str) -> &'static str {
    WHY.iter().find(|(i, _)| *i == id).expect("a reason").1
}

#[derive(Default)]
struct Fake {
    row: Option<ProcRow>,
    elapsed: f64,
    sent: Vec<&'static str>,
    exit_at: Option<f64>,
    gone_on: Option<String>,
    probes: u32,
    reuse_at: Option<u32>,
    after_term: Option<Box<dyn FnOnce()>>,
    /// Runs during the first wait.
    asleep: Option<Box<dyn FnOnce()>>,
}

impl Clock for Fake {
    fn now(&self) -> f64 {
        1000.0 + self.elapsed
    }
}

impl Runtime for Fake {
    fn uid(&self) -> i64 {
        501
    }

    fn process(&mut self, pid: i32) -> Option<ProcRow> {
        assert_eq!(pid, 42);
        self.probes += 1;
        if !self.sent.is_empty() && self.exit_at.is_some_and(|t| self.elapsed >= t) {
            return None;
        }
        let mut row = self.row.clone().unwrap_or_else(manager);
        if self.reuse_at.is_some_and(|n| self.probes >= n) {
            row.args = "python -m orch.manager.watch".into();
        }
        Some(row)
    }

    fn signal(&mut self, pid: i32, signal: Signal) -> io::Result<bool> {
        assert_eq!(pid, 42);
        let name = match signal {
            Signal::Term => "SIGTERM",
            Signal::Kill => "SIGKILL",
        };
        if self.gone_on.as_deref() == Some(name) {
            return Ok(false);
        }
        self.sent.push(name);
        if signal == Signal::Term
            && let Some(change) = self.after_term.take()
        {
            change();
        }
        Ok(true)
    }

    fn monotonic(&self) -> f64 {
        self.elapsed
    }

    fn sleep(&mut self, seconds: f64) {
        self.elapsed += seconds;
        if let Some(change) = self.asleep.take() {
            change();
        }
    }
}

#[test]
fn decisions_state_reads_and_grace_match_python() {
    let tmp = tempfile::tempdir().unwrap();
    let cases = reference(tmp.path(), &json!([]));
    for c in cases["decisions"].as_array().unwrap() {
        let d = watch::decide(
            1000.,
            c[0].as_f64(),
            c[1].as_f64(),
            serde_json::from_value(c[2].clone()).unwrap(),
            c[3].as_bool().unwrap(),
            c[4].as_f64().unwrap(),
        );
        assert_eq!(
            json!({"kill":d.kill, "pid":d.pid, "reason":d.reason}),
            c[5],
            "{c}"
        );
    }
    for c in cases["files"].as_array().unwrap() {
        let path = tmp.path().join(c[0].to_string());
        assert_eq!(json!(watch::read_lock(&path)), c[1], "{c}");
        assert_eq!(json!(watch::read_heartbeat(&path)), c[2], "{c}");
    }
    let paths = StatePaths::new(tmp.path());
    old_lock(&paths.manager_lock());
    for c in cases["stops"].as_array().unwrap() {
        let mut fake = Fake {
            // The reference signals without a second look, so its time starts after ours.
            elapsed: -watch::WAKE_S,
            exit_at: c[1].as_f64(),
            gone_on: c[2].as_str().map(str::to_owned),
            ..Fake::default()
        };
        let (d, outcome) = watch_once(&paths, &mut fake, c[0].as_f64().unwrap()).unwrap();
        assert!(d.kill);
        assert_eq!(json!(fake.sent), c[3], "{c}");
        assert!((fake.elapsed - c[4].as_f64().unwrap()).abs() < 1e-9, "{c}");
        assert_eq!(
            format!("{:?}", outcome.unwrap()).to_lowercase(),
            c[5],
            "{c}"
        );
    }
}

#[test]
fn never_follow_links_or_probe_an_invalid_pid() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StatePaths::new(tmp.path());
    let mut fake = Fake::default();
    assert_eq!(watch_once(&paths, &mut fake, GRACE_S).unwrap().1, None);
    for pid in ["1", "0", "-42", "2147483648", "junk"] {
        fs::write(paths.manager_lock(), pid).unwrap();
        assert_eq!(watch_once(&paths, &mut fake, GRACE_S).unwrap().1, None);
    }
    assert_eq!(fake.probes, 0);
    let target = tmp.path().join("target");
    fs::write(&target, "42 1").unwrap();
    symlink(target, paths.heartbeat()).unwrap();
    for path in [tmp.path(), &paths.heartbeat()] {
        assert_eq!(watch::read_lock(path), (None, None));
        assert_eq!(watch::read_heartbeat(path), None);
    }
}

#[test]
fn check_identity_initially_before_term_and_during_grace() {
    let row = manager();
    assert!(watch::is_our_manager(42, 501, &row));
    assert!(!watch::is_our_manager(42, 502, &row));
    assert!(!watch::is_our_manager(7, 501, &row));
    let tmp = tempfile::tempdir().unwrap();
    let paths = StatePaths::new(tmp.path());
    old_lock(&paths.manager_lock());
    for probe in 1..=3 {
        let mut fake = Fake {
            reuse_at: Some(probe),
            ..Fake::default()
        };
        let (decision, stop) = watch_once(&paths, &mut fake, GRACE_S).unwrap();
        assert_eq!(decision.kill, probe != 1);
        assert_eq!(stop, (probe != 1).then_some(Stop::Changed));
        assert_eq!(fake.sent.len(), usize::from(probe == 3));
    }
}

#[test]
fn a_fresh_heartbeat_or_replaced_lock_cancels_escalation() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StatePaths::new(tmp.path());
    old_lock(&paths.manager_lock());
    for replace in [true, false] {
        let p = paths.clone();
        let mut fake = Fake {
            after_term: Some(Box::new(move || {
                if replace {
                    // Same pid and timestamp, different file.
                    let new = p.root.join("replacement");
                    old_lock(&new);
                    fs::rename(new, p.manager_lock()).unwrap();
                } else {
                    write_heartbeat(&p.heartbeat(), 42, 1000.).unwrap();
                }
            })),
            ..Fake::default()
        };
        assert_eq!(
            watch_once(&paths, &mut fake, 0.2).unwrap().1,
            Some(Stop::Changed)
        );
        assert_eq!(fake.sent, ["SIGTERM"]);
    }
    old_lock(&paths.manager_lock());
    fs::remove_file(paths.heartbeat()).unwrap();
    let woken = paths.clone();
    let mut awake = Fake {
        asleep: Some(Box::new(move || {
            write_heartbeat(&woken.heartbeat(), 42, 1000.).unwrap();
        })),
        ..Fake::default()
    };
    let (decision, stop) = watch_once(&paths, &mut awake, GRACE_S).unwrap();
    assert!(decision.kill);
    assert_eq!(stop, Some(Stop::Changed));
    assert!(awake.sent.is_empty(), "it only slept with the machine");
    let mut fresh = Fake::default();
    assert_eq!(watch_once(&paths, &mut fresh, GRACE_S).unwrap().1, None);
    assert!(fresh.sent.is_empty());
}

#[test]
fn manager_identity_matches_python_apart_from_planned_departures() {
    let tmp = tempfile::tempdir().unwrap();
    let rows: Vec<_> = MANAGERS.iter().chain(NOT_MANAGERS).collect();
    let cases = reference(tmp.path(), &json!(rows));
    let mut departed = std::collections::HashSet::new();
    for c in cases["identities"].as_array().unwrap() {
        let (comm, args) = (c[0].as_str().unwrap(), c[1].as_str().unwrap());
        let reference = c[2].as_bool().unwrap();
        let engine = watch::is_our_manager(42, 501, &row(comm, args));
        assert_eq!(engine, MANAGERS.contains(&(comm, args)), "{c}");
        if let Some(departure) = DEPARTURES.iter().find(|(_, a, _)| *a == args) {
            let (id, _, answer) = *departure;
            assert_eq!(engine, answer, "{id} ({}): {c}", why(id));
            assert_ne!(reference, answer, "{id} no longer departs: {c}");
            departed.insert(departure);
        } else {
            assert_eq!(engine, reference, "{c}");
        }
    }
    assert_eq!(
        departed.len(),
        DEPARTURES.len(),
        "every departure is a case"
    );
}

#[test]
fn a_reused_pid_that_only_mentions_the_manager_gets_no_signal() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StatePaths::new(tmp.path());
    old_lock(&paths.manager_lock());
    let mut signalled = Vec::new();
    for (comm, args) in NOT_MANAGERS {
        let mut fake = Fake {
            row: Some(row(comm, args)),
            ..Fake::default()
        };
        let (decision, stop) = watch_once(&paths, &mut fake, GRACE_S).unwrap();
        if decision.kill || stop.is_some() || !fake.sent.is_empty() {
            signalled.push(format!("{args}: {stop:?} {:?}", fake.sent));
        }
    }
    assert!(signalled.is_empty(), "{signalled:#?}");
}

#[test]
fn a_manager_launch_form_still_gets_term_then_kill() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = StatePaths::new(tmp.path());
    old_lock(&paths.manager_lock());
    for (comm, args) in MANAGERS {
        let mut fake = Fake {
            row: Some(row(comm, args)),
            ..Fake::default()
        };
        let (decision, stop) = watch_once(&paths, &mut fake, GRACE_S).unwrap();
        assert!(decision.kill, "{args}");
        assert_eq!(stop, Some(Stop::Killed), "{args}");
        assert_eq!(fake.sent, ["SIGTERM", "SIGKILL"], "{args}");
        assert!(fake.elapsed >= GRACE_S, "{args}: {}", fake.elapsed);
    }
}
