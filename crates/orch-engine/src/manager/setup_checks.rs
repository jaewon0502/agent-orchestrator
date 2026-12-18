//! Read-only setup checks for instruction files (DN-06) and divergent mains (DN-09).

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::gitops::{Git, Run, check_oid};
use crate::mergeq::MAIN_REF;

const INSTRUCTION_NAMES: [&str; 4] = ["CLAUDE.md", "AGENTS.md", "GEMINI.md", ".agents"];
const SOURCE_COMPARE_TIMEOUT: Duration = Duration::from_secs(20);

/// Walk from each directory through its parents, nearest first, visiting each once.
/// A dangling symlink counts too, as in Python's `lexists`.
#[must_use]
pub fn instruction_files(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for dir in dirs.iter().flat_map(|p| p.ancestors()) {
        if seen.insert(dir) {
            for name in INSTRUCTION_NAMES {
                let path = dir.join(name);
                if path.symlink_metadata().is_ok() {
                    found.push(path);
                }
            }
        }
    }
    found
}

/// When either main cannot be read, `ok` is false and neither side is reported ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCompare {
    pub repo_id: String,
    pub ok: bool,
    pub source_main: Option<String>,
    pub canonical_main: Option<String>,
    pub source_has_canonical: bool,
    pub canonical_has_source: bool,
    pub reason: String,
}

/// Compare local main histories without fetching objects or modifying either repository.
#[must_use]
pub fn compare_source(git: &Git, repo_id: &str, source: &Path, canonical: &Path) -> SourceCompare {
    let src = [OsStr::new("-C"), source.as_os_str()];
    let mut git_dir = OsString::from("--git-dir=");
    git_dir.push(canonical);
    let can = [git_dir.as_os_str()];
    let run = |location: &[&OsStr], args: &[&str], ok: &[i32]| {
        let mut cmd = location.to_vec();
        cmd.extend(args.iter().map(OsStr::new));
        git.run(
            &cmd,
            &Run {
                ok,
                timeout: Some(SOURCE_COMPARE_TIMEOUT),
                // A partial clone may otherwise fetch on a read, even over a local transport.
                env: &[
                    ("GIT_NO_LAZY_FETCH", "1"),
                    ("GIT_ALLOW_PROTOCOL", ""),
                    ("GIT_OPTIONAL_LOCKS", "0"),
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ],
                ..Run::default()
            },
        )
        .map_err(|_| "git comparison failed")
    };
    let main = |location: &[&OsStr], missing: &'static str| {
        let rev = format!("{MAIN_REF}^{{commit}}");
        let result = run(
            location,
            &["rev-parse", "--verify", "--quiet", &rev],
            &[0, 1, 128],
        )?;
        if result.returncode != 0 {
            return Err(missing);
        }
        let oid = std::str::from_utf8(&result.stdout).map_err(|_| "invalid main commit")?;
        check_oid(oid.trim())
            .map(str::to_owned)
            .map_err(|_| "invalid main commit")
    };
    let contains = |location: &[&OsStr], old: &str, new: &str| -> Result<bool, &'static str> {
        if old == new {
            return Ok(true);
        }
        let rev = format!("{old}^{{commit}}");
        if run(location, &["cat-file", "-e", &rev], &[0, 1, 128])?.returncode != 0 {
            return Ok(false);
        }
        let result = run(
            location,
            &["merge-base", "--is-ancestor", old, new],
            &[0, 1],
        )?;
        Ok(result.returncode == 0)
    };
    let compare = || {
        let s = main(&src, "source has no main")?;
        let c = main(&can, "canonical has no main")?;
        Ok(SourceCompare {
            repo_id: repo_id.into(),
            ok: true,
            source_has_canonical: contains(&src, &c, &s)?,
            canonical_has_source: contains(&can, &s, &c)?,
            source_main: Some(s),
            canonical_main: Some(c),
            reason: String::new(),
        })
    };
    compare().unwrap_or_else(|reason: &str| SourceCompare {
        repo_id: repo_id.into(),
        ok: false,
        source_main: None,
        canonical_main: None,
        source_has_canonical: true,
        canonical_has_source: true,
        reason: reason.into(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::gitops::{Canonical, FIXED_DATE, GitOptions};

    #[test]
    fn instructions_include_broken_links_and_visit_shared_parents_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let a = root.join("state/worktrees");
        let b = root.join("state/attempts");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        symlink("missing", a.join("AGENTS.md")).unwrap();
        fs::write(a.join("CLAUDE.md"), "").unwrap();
        fs::create_dir(root.join("state/.agents")).unwrap();
        fs::write(root.join("GEMINI.md"), "").unwrap();
        fs::write(b.join("AGENTS.md"), "").unwrap();
        let mut found = instruction_files(&[a.join("missing"), b.clone(), a.clone()]);
        found.retain(|p| p.starts_with(root));
        assert_eq!(
            found,
            [
                a.join("CLAUDE.md"),
                a.join("AGENTS.md"),
                root.join("state/.agents"),
                root.join("GEMINI.md"),
                b.join("AGENTS.md"),
            ]
        );
    }

    #[test]
    fn compares_both_directions_without_importing_the_other_main() {
        let tmp = tempfile::tempdir().unwrap();
        let git = Git::new(&tmp.path().join("config"), GitOptions::default()).unwrap();
        let source = tmp.path().join("source repo");
        let canonical = tmp.path().join("canonical.git");
        let compare = || compare_source(&git, "R1", &source, &canonical);
        let missing = compare();
        assert!(!missing.ok && !missing.reason.is_empty());
        assert!(missing.source_has_canonical && missing.canonical_has_source);

        for (path, bare) in [(&source, false), (&canonical, true)] {
            let mut args = vec!["init", "-q", "--template=", "--initial-branch=main"];
            if bare {
                args.push("--bare");
            }
            args.push(path.to_str().unwrap());
            git.run(&args, &Run::default()).unwrap();
        }
        let src = Canonical::new(git.clone(), &source.join(".git"));
        let can = Canonical::new(git.clone(), &canonical);
        let tree = src.write_tree(&Default::default()).unwrap();
        let base = src.commit_for_tree(&tree, None).unwrap();
        src.set_ref(MAIN_REF, &base).unwrap();
        let unborn = compare();
        assert!(!unborn.ok && unborn.source_main.is_none() && unborn.canonical_main.is_none());
        let other_tree = can.write_tree(&Default::default()).unwrap();
        assert_eq!(can.commit_for_tree(&other_tree, None).unwrap(), base);
        can.set_ref(MAIN_REF, &base).unwrap();
        let same = compare();
        assert!(same.ok && same.source_has_canonical && same.canonical_has_source);

        let result = can.commit_for_tree(&tree, Some(&base)).unwrap();
        can.set_ref(MAIN_REF, &result).unwrap();
        let ahead = compare();
        assert!(ahead.ok && !ahead.source_has_canonical && ahead.canonical_has_source);
        assert_eq!(ahead.source_main.as_ref(), Some(&base));
        assert_eq!(ahead.canonical_main.as_ref(), Some(&result));
        assert!(!src.has_object(&result).unwrap());

        // Even once the source knows the result, only a merge makes it an ancestor.
        assert_eq!(src.commit_for_tree(&tree, Some(&base)).unwrap(), result);
        let mine = src
            .commit_tree(&tree, &[&base], "mine", Some(FIXED_DATE), None)
            .unwrap();
        src.set_ref(MAIN_REF, &mine).unwrap();
        let split = compare();
        assert!(split.ok && !split.source_has_canonical && !split.canonical_has_source);
        let merged = src
            .commit_tree(&tree, &[&mine, &result], "merge", Some(FIXED_DATE), None)
            .unwrap();
        src.set_ref(MAIN_REF, &merged).unwrap();
        let ahead = compare();
        assert!(ahead.ok && ahead.source_has_canonical && !ahead.canonical_has_source);
        assert_eq!(can.rev_parse(MAIN_REF).unwrap(), result);
        assert!(!can.has_object(&merged).unwrap());
    }
}
