//! `cargo run -p xtask -- python-suite`: whether a CI test job may skip the frozen Python
//! suite. Prints `skip=true` or `skip=false` (a step output of ci.yml) and the reason on
//! stderr.
//!
//! The one case that skips: a pull request whose merge commit changes, against its base, only
//! files under `crates/` that the suite does not read. Everything else runs the suite: a
//! change anywhere else (src/, tests/, scripts/, verify.sh, the Python config, the documents
//! the tests read, the workflows, xtask/, a new top-level file), a push to main, a manual run,
//! and any doubt (no event, not the merge commit, git failing).
//!
//! On macOS documents count as unread: the tests that read them do the same on every system, and
//! the Linux jobs run them. The suite takes 13 minutes of a macOS runner, 4 of a Linux one.
//!
//! The `crates/` files the suite does read are listed in [`INPUTS`]. tests/conftest.py fails a
//! test that reads any other, so the list cannot fall behind unnoticed.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The files under [`SKIPPABLE`] that the Python suite reads, one path per line.
pub const INPUTS: &str = ".github/python-suite-crates-inputs.txt";
/// The only tree whose changes can leave the suite's result as it was on the base.
const SKIPPABLE: &str = "crates/";

/// Whether the suite reads `path` as text only.
fn document(path: &str) -> bool {
    path.starts_with("docs/") || (path.ends_with(".md") && !path.contains('/'))
}

/// Whether to skip, and why, for the step's log.
pub struct Decision {
    pub skip: bool,
    pub reason: String,
}

/// Decide for this checkout, from the variables GitHub Actions sets.
pub fn run() -> Decision {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    let var = |name| std::env::var(name).ok();
    decide(
        &root,
        var("GITHUB_EVENT_NAME").as_deref(),
        var("GITHUB_SHA").as_deref(),
        var("RUNNER_OS").as_deref() == Some("macOS"),
    )
}

fn decide(root: &Path, event: Option<&str>, sha: Option<&str>, macos: bool) -> Decision {
    match may_skip_here(root, event, sha, macos) {
        Ok(n) => Decision {
            skip: true,
            reason: format!(
                "skipped: all {n} changed file(s) are under {SKIPPABLE} and none is listed in \
                 {INPUTS}{}",
                if macos {
                    ", or are documents, which the Linux jobs check"
                } else {
                    ""
                }
            ),
        },
        Err(why) => Decision {
            skip: false,
            reason: format!("runs: {why}"),
        },
    }
}

/// The number of changed files when the suite may be skipped, else why it runs.
fn may_skip_here(
    root: &Path,
    event: Option<&str>,
    sha: Option<&str>,
    macos: bool,
) -> Result<usize, String> {
    if event != Some("pull_request") {
        return Err(format!(
            "the event is {}, not pull_request",
            event.unwrap_or("unknown")
        ));
    }
    let inputs =
        std::fs::read_to_string(root.join(INPUTS)).map_err(|e| format!("{INPUTS}: {e}"))?;
    may_skip(&changed(root, sha)?, &listed(&inputs), macos)
}

/// The paths named in [`INPUTS`]: its lines without blanks and `#` comments.
pub fn listed(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

fn may_skip(changed: &[String], inputs: &[&str], macos: bool) -> Result<usize, String> {
    if changed.is_empty() {
        return Err("no changed file found".into());
    }
    match changed
        .iter()
        .filter(|p| !(macos && document(p)))
        .find(|p| !p.starts_with(SKIPPABLE) || inputs.contains(&p.as_str()))
    {
        Some(p) => Err(format!("{p} changed")),
        None => Ok(changed.len()),
    }
}

/// The files the checked-out pull request merge commit changes against the base (its first
/// parent). Renames count as a removal and an addition, so both paths are judged.
fn changed(root: &Path, sha: Option<&str>) -> Result<Vec<String>, String> {
    // `<commit> <parent> ...`; a shallow checkout needs fetch-depth 2 to hold the parents.
    let commits = git(root, &["rev-list", "--parents", "-n", "1", "HEAD"])?;
    let commits: Vec<&str> = commits.split_whitespace().collect();
    let [head, _, _] = commits[..] else {
        return Err("HEAD is not a two-parent merge commit".into());
    };
    if sha != Some(head) {
        return Err("HEAD is not the commit the event names (GITHUB_SHA)".into());
    }
    let names = git(
        root,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            "HEAD^1",
            "HEAD",
        ],
    )?;
    Ok(names
        .split('\0')
        .filter(|n| !n.is_empty())
        .map(String::from)
        .collect())
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8(out.stdout)
        .map_err(|_| format!("git {} printed a path that is not UTF-8", args[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn only_unread_files_under_crates_skip() {
        let inputs = ["crates/orch/src/workers.rs"];
        assert_eq!(
            may_skip(
                &paths(&["crates/a/src/lib.rs", "crates/b/x.snap"]),
                &inputs,
                false
            ),
            Ok(2)
        );
        assert!(may_skip(&[], &inputs, true).is_err());
        for other in [
            "crates/orch/src/workers.rs",
            "src/orch/model.py",
            "tests/test_x.py",
            "scripts/test_parallel.py",
            "verify.sh",
            "pyproject.toml",
            "DESIGN.md",
            "tests/README.md",
            "Cargo.lock",
            "xtask/src/python_suite.rs",
            ".github/workflows/ci.yml",
            "crates-new/x",
            "a-new-file",
        ] {
            let changed = paths(&["crates/a/src/lib.rs", other]);
            assert_eq!(
                may_skip(&changed, &inputs, false),
                Err(format!("{other} changed")),
                "{other}"
            );
            let on_macos = may_skip(&changed, &inputs, true);
            assert_eq!(on_macos.is_ok(), other == "DESIGN.md", "{other}");
        }
    }

    #[test]
    fn the_committed_list_names_existing_files_under_crates() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let text = std::fs::read_to_string(root.join(INPUTS)).unwrap();
        let inputs = listed(&text);
        assert!(!inputs.is_empty());
        for path in inputs {
            assert!(path.starts_with(SKIPPABLE), "{path}");
            assert!(root.join(path).is_file(), "{path} is gone: update {INPUTS}");
        }
    }

    /// A throwaway repository, removed on drop.
    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Repo {
            let dir = std::env::temp_dir().join(format!("orch-xtask-pys-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join(".github")).unwrap();
            let repo = Repo(dir);
            repo.git(&["init", "--quiet", "--initial-branch=main"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let mut all = vec![
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ];
            all.extend(args);
            git(&self.0, &all).unwrap().trim().to_string()
        }

        fn commit(&self, files: &[(&str, &str)]) {
            for (path, text) in files {
                let path = self.0.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            self.git(&["add", "--all"]);
            self.git(&["commit", "--quiet", "-m", "c"]);
        }

        /// Merge a branch holding `change` into main, as GitHub builds a pull request's
        /// merge commit, and return its id.
        fn merge(&self, branch: &str, change: impl FnOnce(&Repo)) -> String {
            self.git(&["checkout", "--quiet", "-b", branch, "main"]);
            change(self);
            self.git(&["checkout", "--quiet", "--detach", "main"]);
            self.git(&["merge", "--quiet", "--no-ff", "-m", "m", branch]);
            self.git(&["rev-parse", "HEAD"])
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_merge_commit_is_diffed_against_its_base() {
        let repo = Repo::new();
        repo.commit(&[(INPUTS, "# c\ncrates/a/read.rs\n"), ("src/x.py", "1\n")]);
        // A commit on a root or a plain branch is not a merge: run.
        let head = repo.git(&["rev-parse", "HEAD"]);
        let plain = decide(&repo.0, Some("pull_request"), Some(&head), false);
        assert!(!plain.skip, "{}", plain.reason);

        let sha = repo.merge("unread", |r| r.commit(&[("crates/a/new.rs", "x\n")]));
        let skipped = decide(&repo.0, Some("pull_request"), Some(&sha), false);
        assert!(skipped.skip, "{}", skipped.reason);
        for (event, sha) in [
            (Some("push"), Some(sha.as_str())),
            (Some("workflow_dispatch"), Some(sha.as_str())),
            (None, Some(sha.as_str())),
            (Some("pull_request"), None),
            (Some("pull_request"), Some(head.as_str())),
        ] {
            assert!(
                !decide(&repo.0, event, sha, false).skip,
                "{event:?} {sha:?}"
            );
        }

        // Moving a file out of src/ into crates/ still names the src/ path.
        let sha = repo.merge("moved", |r| {
            std::fs::create_dir_all(r.0.join("crates/a")).unwrap();
            r.git(&["mv", "src/x.py", "crates/a/x.py"]);
            r.git(&["commit", "--quiet", "-m", "mv"]);
        });
        let moved = decide(&repo.0, Some("pull_request"), Some(&sha), false);
        assert_eq!(moved.reason, "runs: src/x.py changed");
    }
}
