//! Parity of `orch_engine::manager::diff_view::render` with the frozen Python reference
//! (`judge.render_diff` in `src/orch/judge.py`).
//!
//! The driver (`tests/parity/diff_view_driver.py`) builds seeded random diffs and prints
//! each with the reference's view. This test renders the same diff with the same budget
//! and compares every field: the shown lines, the cut flag, the counts, the omitted
//! headers and the cut paths the prompt names.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::Path;
use std::process::Command;

use orch_engine::manager::diff_view::render;
use serde_json::{Value, json};

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex"))
        .collect()
}

#[test]
fn render_matches_the_python_reference() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/diff_view_driver.py"))
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reference: Value = serde_json::from_slice(&out.stdout).expect("the driver prints JSON");
    let marker = reference["marker"].as_str().expect("a marker");
    let cases = reference["cases"].as_array().expect("cases");
    assert!(cases.len() > 60);
    let mut failures = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let diff = unhex(case["diff"].as_str().expect("a diff"));
        let budget = usize::try_from(case["budget"].as_u64().expect("a budget")).unwrap();
        let v = render(&diff, marker, budget);
        let got = json!([
            v.lines,
            v.cut,
            v.total_bytes,
            v.files_total,
            v.files_shown,
            v.omitted_headers,
            v.omitted_files,
            v.named_cut_paths
        ]);
        if got != case["view"] {
            failures.push(i);
        }
    }
    assert!(failures.is_empty(), "cases that differ: {failures:?}");
}
