//! Compare R1 report validation, text cleaning and claim limits with handoff.py.

use std::path::Path;
use std::process::Command;

use orch_engine::manager::worker_status::parse_worker_status;
use serde_json::Value;

#[test]
fn reports_match_the_reference() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/worker_status.py"))
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cases: Vec<(Value, Value)> =
        serde_json::from_slice(&out.stdout).expect("the driver prints JSON");
    assert!(!cases.is_empty());
    for (i, (input, expected)) in cases.iter().enumerate() {
        let actual = serde_json::to_value(parse_worker_status(input)).unwrap();
        assert_eq!(&actual, expected, "report {i}");
    }
}
