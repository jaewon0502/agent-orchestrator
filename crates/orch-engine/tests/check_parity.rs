//! Run the frozen Python and Rust non-executing checks on identical bare Git trees.

use std::path::Path;
use std::process::Command;

use orch_engine::gitops::{Canonical, Git, GitOptions};
use orch_engine::manager::{checker::inspect, codec::spec_from_value};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Fixture {
    start: String,
    paths: Vec<String>,
    ids: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    tree: String,
    spec: Value,
    failures: Vec<String>,
}

#[test]
fn nonexec_findings_match_python_including_multiplicity() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = tempfile::tempdir()?;
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new("python3")
        .args(["-I", "-B"])
        .arg(manifest.join("tests/parity/checks.py"))
        .arg(manifest.join("../../src"))
        .arg(tmp.path())
        .output()?;
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reference: Fixture = serde_json::from_slice(&out.stdout)?;
    let git = Git::new(&tmp.path().join("gitconfig"), GitOptions::default())?;
    let repo = Canonical::new(git, &tmp.path().join("canon.git"));
    assert!(reference.cases.iter().any(|c| c.failures.is_empty()));
    assert!(reference.cases.iter().any(|c| c.failures.len() > 1));
    for case in reference.cases {
        let spec = spec_from_value(&case.spec)?;
        let mut result = inspect(
            &repo,
            &spec,
            &reference.start,
            &case.tree,
            &reference.paths,
            &reference.ids,
            None,
        )?;
        assert!(result.complete, "incomplete inspection for {}", case.name);
        result.failures.sort_unstable();
        assert_eq!(result.failures, case.failures, "{}", case.name);
    }
    Ok(())
}
