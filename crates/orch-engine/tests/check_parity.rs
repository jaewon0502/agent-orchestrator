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
    /// The repository's full test, which `Checks::early_failure` adds to the criteria.
    full_test: Option<Value>,
    /// Import-shadow names measured on the check image (DN-32).
    shadows: Option<Vec<String>>,
    failures: Vec<String>,
    /// The Rust result must equal the reference's; otherwise it may only leave some out.
    exact: bool,
    /// Codes the Rust checks leave out on purpose (PORTING.md section 6, question 1): every
    /// one of them, which the reference must report.
    rust_drops: Vec<String>,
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
    assert!(reference.cases.iter().any(|c| c.full_test.is_some()));
    assert!(reference.cases.iter().any(|c| c.shadows.is_some()));
    for case in reference.cases {
        let spec = spec_from_value(&case.spec)?;
        let full_test = match &case.full_test {
            Some(criterion) => {
                let mut v = case.spec.clone();
                v["done_criteria"] = serde_json::json!([criterion]);
                spec_from_value(&v)?.done_criteria.pop()
            }
            None => None,
        };
        let mut result = inspect(
            &repo,
            &spec,
            &reference.start,
            &case.tree,
            &reference.paths,
            &[],
            &reference.ids,
            full_test.as_ref(),
            case.shadows.as_deref(),
        )?;
        assert!(result.complete, "completeness of {}", case.name);
        result.failures.sort_unstable();
        let mut expected = case.failures.clone();
        for code in &case.rust_drops {
            assert!(
                expected.contains(code),
                "{}: the reference reports no {code}",
                case.name
            );
        }
        expected.retain(|c| !case.rust_drops.contains(c));
        if case.exact {
            assert_eq!(result.failures, expected, "{}", case.name);
        } else {
            // An incomplete inspection can find fewer failures, never other ones.
            let mut rest = expected;
            for code in &result.failures {
                let at = rest.iter().position(|c| c == code);
                assert!(at.is_some(), "{}: {code} beyond the reference", case.name);
                rest.remove(at.unwrap_or_default());
            }
        }
    }
    Ok(())
}
