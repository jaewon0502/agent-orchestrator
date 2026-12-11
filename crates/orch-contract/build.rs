//! Derives `CONTRACT_VERSION` from the change notes under `changes/` (DESIGN.md §27.1,
//! docs/collab/p1b-contract-outline.md): major = the number of `kind: breaking` notes, minor =
//! the number of `kind: additive` notes after the last breaking one, in file name order
//! (`<yyyymmdd>-<topic>.md`). Nobody writes the version by hand, so parallel `c/` PRs never
//! conflict on a version line. A note whose first line is neither kind fails the build.

use std::fs;
use std::path::Path;

fn main() {
    let dir = Path::new("changes");
    println!("cargo::rerun-if-changed=changes");
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("orch-contract: cannot read changes/")
        .map(|e| e.expect("orch-contract: cannot read changes/").file_name())
        .map(|n| {
            n.into_string()
                .expect("orch-contract: a note name is not UTF-8")
        })
        .filter(|n| n.ends_with(".md"))
        .collect();
    names.sort();
    let (mut major, mut minor) = (0u32, 0u32);
    for name in &names {
        let text = fs::read_to_string(dir.join(name)).expect("orch-contract: cannot read a note");
        match text.lines().next().map(str::trim) {
            Some("kind: breaking") => (major, minor) = (major + 1, 0),
            Some("kind: additive") => minor += 1,
            _ => panic!(
                "orch-contract: changes/{name}: the first line must be 'kind: additive' or \
                 'kind: breaking'"
            ),
        }
    }
    println!("cargo::rustc-env=ORCH_CONTRACT_VERSION={major}.{minor}");
}
