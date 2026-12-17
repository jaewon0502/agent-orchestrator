//! Manager watch parity with Python. Only a fake clock and process table are used.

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

#[derive(Default)]
struct Fake {
    elapsed: f64,
    sent: Vec<&'static str>,
    exit_at: Option<f64>,
    gone_on: Option<String>,
    probes: u32,
    reuse_at: Option<u32>,
    after_term: Option<Box<dyn FnOnce()>>,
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
        let mut row = manager();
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
    }
}

#[test]
fn decisions_state_reads_and_grace_match_python() {
    let tmp = tempfile::tempdir().unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/watch.py"))
        .arg(root.join("src"))
        .arg(tmp.path())
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cases: Value = serde_json::from_slice(&out.stdout).unwrap();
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
    let mut fresh = Fake::default();
    assert_eq!(watch_once(&paths, &mut fresh, GRACE_S).unwrap().1, None);
    assert!(fresh.sent.is_empty());
}
