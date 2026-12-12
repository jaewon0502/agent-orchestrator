//! Compare all pytest collection facts against Python on the same bare git trees.

use std::path::Path;
use std::process::Command;

use orch_engine::gitops::{Canonical, Git, GitOptions};
use orch_engine::manager::pytest_collect::pytest_collect;
use orch_engine::model::{DoneCriterion, Expect};
use serde_json::Value;

#[test]
fn pytest_settings_and_criterion_directories_match_python() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = tempfile::tempdir()?;
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new("python3")
        .arg("-I")
        .arg(manifest.join("tests/parity/pytest_collect.py"))
        .arg(manifest.join("../../src"))
        .arg(tmp.path())
        .output()?;
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cases: Vec<(String, Vec<Vec<String>>, Value)> = serde_json::from_slice(&out.stdout)?;
    assert!(!cases.is_empty());
    let git = Git::new(&tmp.path().join("gitconfig"), GitOptions::default())?;
    let repo = Canonical::new(git, &tmp.path().join("canon.git"));
    for (i, (tree, commands, expected)) in cases.into_iter().enumerate() {
        let criteria: Vec<_> = commands
            .into_iter()
            .map(|argv| DoneCriterion {
                runner: argv[0].clone(),
                argv,
                expect: Expect {
                    tests_min: 1,
                    failed: 0,
                    skipped: 0,
                },
            })
            .collect();
        let got = pytest_collect(&repo, &tree, &criteria)?;
        assert_eq!(serde_json::to_value(got)?, expected, "case {i}");
    }
    Ok(())
}
