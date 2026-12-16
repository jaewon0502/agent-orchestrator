//! Parity of `orch_engine::problem_codes` with the frozen Python reference
//! (`src/orch/problem_codes.py`): every code, in declaration order, and every group.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::{Path, PathBuf};
use std::process::Command;

use orch_engine::problem_codes as pc;
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn reference() -> Value {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/problem_codes_driver.py"))
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("a list")
        .iter()
        .map(|s| s.as_str().expect("a string").to_string())
        .collect()
}

#[test]
fn codes_and_groups_match_the_reference() {
    let reference = reference();
    assert_eq!(strings(&reference["all"]), pc::ALL);

    let groups: [(&str, &[&str]); 8] = [
        ("PRECHECK", pc::PRECHECK),
        ("INIT_CHECK", pc::INIT_CHECK),
        ("PROC", pc::PROC),
        ("DETECT", pc::DETECT),
        ("JUDGE", pc::JUDGE),
        ("ATTEMPT", pc::ATTEMPT),
        ("HARNESS_DRIFT", pc::HARNESS_DRIFT),
        ("ALL", pc::ALL),
    ];
    let reference_groups = reference["groups"].as_object().expect("groups");
    let mut names: Vec<&str> = reference_groups.keys().map(String::as_str).collect();
    names.sort_unstable();
    let mut ours: Vec<&str> = groups.iter().map(|(n, _)| *n).collect();
    ours.sort_unstable();
    assert_eq!(names, ours, "the reference has other groups");
    for (name, codes) in groups {
        assert_eq!(strings(&reference_groups[name]), codes, "group {name}");
    }
}

#[test]
fn every_code_is_known_once() {
    let mut seen = std::collections::BTreeSet::new();
    for code in pc::ALL {
        assert!(seen.insert(*code), "{code} twice");
        assert!(pc::is_known(code));
    }
    assert!(!pc::is_known("not_a_code"));
    assert!(pc::is_harness_drift(pc::INIT_TIMEOUT));
    assert!(!pc::is_harness_drift(pc::FLAG_BARE));
}
