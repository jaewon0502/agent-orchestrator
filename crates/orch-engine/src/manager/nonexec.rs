//! §8.1 item 1 on a worker or merge diff against its start tree.
//! P1a cards cannot opt into symlinks. Deletions still have to satisfy the path rules.

use super::pytest_collect::PytestCollect;
use crate::decisions::{self, Decision};
use crate::gitops::{
    Canonical, CanonicalError, Change, EXEC_MODE, FILE_MODE, GITLINK_MODE, SYMLINK_MODE, glob_text,
    tree_path_parts,
};
use crate::model::{CardKind, CardSpec};
use crate::{dependencies, guardrails, protected, testfiles};

const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 4 * 1024 * 1024;

fn clean(path: &str) -> bool {
    !path.starts_with('~')
        && !path.bytes().any(|b| b == b'\\' || b.is_ascii_control())
        && tree_path_parts(path).is_ok()
}

// A doctest removed from the candidate still counts as a modified test.
// Treat a blob that cannot be inspected faithfully as containing an example.
pub(super) fn doctest(git: &Canonical, change: &Change) -> Result<bool, CanonicalError> {
    for (mode, oid) in [
        (change.old_mode.as_str(), &change.old_blob),
        (change.new_mode.as_str(), &change.new_blob),
    ] {
        if let (FILE_MODE | EXEC_MODE, Some(oid)) = (mode, oid) {
            let blob = git.blob_text(oid, MAX_SCAN_BYTES)?;
            if blob.binary
                || blob.truncated
                || blob.text.contains(char::REPLACEMENT_CHARACTER)
                || blob
                    .text
                    .split('\n')
                    .any(|s| s.trim_start_matches([' ', '\t']).starts_with(">>>"))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// Absence is distinct from an unreadable version. In the latter case the
// manager cannot prove that the runner's settings were left intact.
fn manifest_changed(
    git: &Canonical,
    change: &Change,
    compare: impl Fn(Option<&[u8]>, Option<&[u8]>) -> bool,
) -> Result<bool, CanonicalError> {
    let mut old = None;
    let mut new = None;
    for (mode, oid, side) in [
        (&change.old_mode, &change.old_blob, &mut old),
        (&change.new_mode, &change.new_blob, &mut new),
    ] {
        if mode != GITLINK_MODE
            && let Some(oid) = oid
        {
            let blob = git.blob_text(oid, MAX_MANIFEST_BYTES)?;
            if blob.binary || blob.truncated || blob.text.contains(char::REPLACEMENT_CHARACTER) {
                return Ok(true);
            }
            *side = Some(blob.text.into_bytes());
        }
    }
    Ok(compare(old.as_deref(), new.as_deref()))
}

/// The code for a change of the test settings in a manifest, or of the guardrails that were set
/// up in it. It is protected only there.
fn test_config_changed(
    git: &Canonical,
    change: &Change,
    path: &str,
) -> Result<Option<&'static str>, CanonicalError> {
    let code = if protected::is_pyproject(path) {
        manifest_changed(git, change, protected::pyproject_protected_change)?
            .then_some("pyproject_test_config")
    } else if protected::is_package_json(path) {
        manifest_changed(git, change, protected::package_json_protected_change)?
            .then_some("package_json_test_config")
    } else {
        None
    };
    if code.is_some() || !guardrails::shared(path) {
        return Ok(code);
    }
    let changed = manifest_changed(git, change, |old, new| guardrails::changed(path, old, new))?;
    Ok(changed.then_some("guardrail_config"))
}

/// How many of `changes` [`check`] refuses in a card of `kind` because §9.3 protects the file.
pub(crate) fn protected_edits(
    git: &Canonical,
    changes: &[Change],
    kind: CardKind,
) -> Result<usize, CanonicalError> {
    let mut edits = 0;
    for change in changes {
        let path = glob_text(&change.path);
        let refused = match protected::is_protected::<&str>(&path, &[]) {
            Some(protected::CONTROL) => true,
            _ if kind == CardKind::Plan => false,
            Some(_) => true,
            None => test_config_changed(git, change, &path)?.is_some(),
        };
        edits += usize::from(refused);
    }
    Ok(edits)
}

/// The paths where the diff touches a dependency entry or a lock file, which the manager alone
/// changes (§9.3, X27). A card of any kind asks for a package instead (§25.5). The reference
/// has no such rule.
pub(super) fn dependencies(
    git: &Canonical,
    changes: &[Change],
) -> Result<Vec<String>, CanonicalError> {
    let mut out = Vec::new();
    for change in changes.iter().filter(|c| c.old_blob != c.new_blob) {
        let path = glob_text(&change.path);
        if dependencies::watched(&path)
            && manifest_changed(git, change, |old, new| {
                dependencies::changed(&path, old, new)
            })?
        {
            out.push(path.into_owned());
        }
    }
    Ok(out)
}

/// Keep all rule hits in diff order, including distinct violations on one path.
pub(super) fn check(
    git: &Canonical,
    changes: &[Change],
    spec: &CardSpec,
    acceptance_paths: &[String],
    decisions: &[Decision],
    collect: &PytestCollect,
    shadow_names: Option<&[String]>,
) -> Result<Vec<(&'static str, String)>, CanonicalError> {
    let mut out = Vec::new();
    for change in changes {
        let path = glob_text(&change.path);
        let mut fail = |code| out.push((code, path.to_string()));
        if !clean(&path) {
            fail("bad_path");
            continue;
        }
        let status = change.status.as_str();
        if !matches!(status, "A" | "M" | "D" | "T") {
            fail("bad_status");
            continue;
        }
        if !protected::matches_any(&path, &spec.owns_paths, false) {
            fail("outside_owns");
        } else if decisions::forbidding(decisions, &path).is_some() {
            fail("decision_path");
        }
        let reason = protected::is_protected::<&str>(&path, &[]);
        if reason == Some(protected::CONTROL) {
            fail("control_file");
        } else if spec.kind != CardKind::Plan {
            // Deleting a shadowing module lets the runner import its own.
            if protected::is_import_hijack(&path, status != "D", &collect.plugins, shadow_names)
                || (status == "A" && protected::is_stdlib_module(&path))
            {
                fail("import_hijack");
            } else if reason.is_some() {
                fail("protected");
            }
            if let Some(code) = test_config_changed(git, change, &path)? {
                fail(code);
            }
        }

        if protected::matches_any(&path, acceptance_paths, true) {
            if matches!(spec.kind, CardKind::Chore | CardKind::Build) {
                fail("acceptance_modified");
            }
        } else if spec.kind == CardKind::Build
            && (testfiles::is_test_file(&path, &collect.test_roots)
                || protected::matches_any(&path, &collect.test_globs, true)
                || (protected::matches_any(&path, &collect.doctest_globs, true)
                    && doctest(git, change)?))
        {
            fail(if status == "A" {
                "test_added"
            } else {
                "test_modified"
            });
        }
        if status != "D" {
            match change.new_mode.as_str() {
                GITLINK_MODE => fail("submodule"),
                SYMLINK_MODE => fail("symlink"),
                _ => {}
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitops::{CollectOpts, Git, GitOptions, Run, TreeEntry};
    use crate::manager::pytest_collect::pytest_collect;
    use std::fs;
    use std::path::Path;

    fn repo(root: &Path) -> Canonical {
        let git = Git::new(&root.join("gitconfig"), GitOptions::default()).unwrap();
        let dir = root.join("repo.git");
        git.run(
            &["init", "--bare", "-q", dir.to_str().unwrap()],
            &Run::default(),
        )
        .unwrap();
        Canonical::new(git, &dir)
    }

    fn tree(git: &Canonical, files: &[(&str, &[u8])]) -> String {
        let dir = tempfile::tempdir().unwrap();
        for (name, data) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }
        git.collect_tree(dir.path(), &CollectOpts::default())
            .unwrap()
    }

    fn spec(kind: CardKind) -> CardSpec {
        let mut spec = CardSpec::new("sample", kind, "Sample", "Update files");
        spec.owns_paths.push("**".into());
        spec
    }

    #[test]
    fn a_dependency_file_is_named_for_its_entries_and_not_for_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let git = repo(tmp.path());
        let package = |rest: &str| format!("{{\"dependencies\": {{}}{rest}}}");
        let old = tree(
            &git,
            &[
                ("package.json", package("").as_bytes()),
                ("web/package.json", package("").as_bytes()),
                ("uv.lock", b"version = 1\n"),
            ],
        );
        let new = tree(
            &git,
            &[
                (
                    "package.json",
                    package(", \"scripts\": {\"a\": \"b\"}").as_bytes(),
                ),
                (
                    "web/package.json",
                    b"{\"dependencies\": {\"left-pad\": \"1\"}}",
                ),
                // What cannot be read as text cannot be shown to be harmless.
                ("requirements.txt", b"\xff\xfe"),
            ],
        );
        let delta = git.changes::<&str>(&old, &new, &[]).unwrap();
        assert_eq!(
            dependencies(&git, &delta).unwrap(),
            ["requirements.txt", "uv.lock", "web/package.json"]
        );
    }

    #[test]
    fn ownership_and_acceptance_have_different_case_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let git = repo(tmp.path());
        let old = tree(&git, &[]);
        let new = tree(
            &git,
            &[
                ("Tests/test_one.py", b""),
                ("policy.toml", b""),
                ("pytest.ini", b""),
            ],
        );
        let delta = git.changes::<&str>(&old, &new, &[]).unwrap();
        let run = |kind| {
            let mut s = spec(kind);
            s.owns_paths = vec!["tests/**".into(), "*.toml".into(), "*.ini".into()];
            check(
                &git,
                &delta,
                &s,
                &["tests/**".into()],
                &[],
                &PytestCollect::default(),
                None,
            )
            .unwrap()
            .into_iter()
            .map(|(code, _)| code)
            .collect::<Vec<_>>()
        };
        for kind in [CardKind::Chore, CardKind::Build] {
            assert_eq!(
                run(kind),
                [
                    "outside_owns",
                    "acceptance_modified",
                    "control_file",
                    "protected"
                ]
            );
        }
        assert_eq!(
            run(CardKind::Test),
            ["outside_owns", "control_file", "protected"]
        );
        assert_eq!(run(CardKind::Plan), ["outside_owns", "control_file"]);
    }

    #[test]
    fn build_checks_old_and_new_examples_and_the_original_pytest_config() {
        let tmp = tempfile::tempdir().unwrap();
        let git = repo(tmp.path());
        let config =
            b"[pytest]\npython_files = case_*.py\ntestpaths = specs\naddopts = -p custom.plugin\n";
        let old = tree(
            &git,
            &[
                ("pytest.ini", config),
                ("specs/test_a.txt", b"example\n \t>>> 1\n1\n"),
            ],
        );
        let new = tree(
            &git,
            &[
                ("pytest.ini", config),
                ("custom/plugin.py", b""),
                ("myfw/test/client.py", b""),
                ("specs/CASE_1.py", b""),
                ("specs/test_a.txt", b"example removed"),
                ("specs/test_b.txt", b">>> 2\n2"),
                ("specs/test_c.txt", b"prose >>> 2"),
                ("specs/test_d.txt", b"\xff"),
            ],
        );
        let delta = git.changes::<&str>(&old, &new, &[]).unwrap();
        let collect = pytest_collect(&git, &old, &[]).unwrap();
        assert_eq!(
            check(
                &git,
                &delta,
                &spec(CardKind::Build),
                &[],
                &[],
                &collect,
                None
            )
            .unwrap(),
            [
                ("import_hijack", "custom/plugin.py".into()),
                ("test_added", "specs/CASE_1.py".into()),
                ("test_modified", "specs/test_a.txt".into()),
                ("test_added", "specs/test_b.txt".into()),
                ("test_added", "specs/test_d.txt".into()),
            ]
        );
    }

    #[test]
    fn a_protected_file_counts_when_it_moved_and_a_manifest_only_for_its_test_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let git = repo(tmp.path());
        let hook = b"import pytest\n\n\ndef pytest_configure(config):\n    pass\n";
        let pyproject = |tests: &str, version: &str| {
            format!(
                "[project]\nversion = '{version}'\n[tool.pytest.ini_options]\naddopts = '{tests}'\n"
            )
        };
        let count = |old: &[(&str, &[u8])], new: &[(&str, &[u8])], kind| {
            let delta = git.changes::<&str>(&tree(&git, old), &tree(&git, new), &[]);
            protected_edits(&git, &delta.unwrap(), kind).unwrap()
        };
        let before = pyproject("-q", "1");
        for (old, new, edits) in [
            (("conftest.py", &hook[..]), ("helpers.py", &hook[..]), 1),
            (
                ("pyproject.toml", before.as_bytes()),
                ("pyproject.toml", pyproject("-x", "1").as_bytes()),
                1,
            ),
            (
                ("pyproject.toml", before.as_bytes()),
                ("pyproject.toml", pyproject("-q", "2").as_bytes()),
                0,
            ),
            (
                ("package.json", b"{}"),
                ("package.json", br#"{"jest":{}}"#),
                1,
            ),
            (("src/a.py", b""), ("src/a.py", b"a = 1\n"), 0),
        ] {
            assert_eq!(count(&[old], &[new], CardKind::Build), edits, "{}", new.0);
            assert_eq!(count(&[old], &[new], CardKind::Plan), 0, "{}", new.0);
        }
        let control = [("policy.toml", &b""[..])];
        assert_eq!(count(&[], &control, CardKind::Plan), 1);
    }

    #[test]
    fn only_runner_settings_and_unreadable_manifests_are_protected() {
        let tmp = tempfile::tempdir().unwrap();
        let git = repo(tmp.path());
        let old = tree(
            &git,
            &[
                ("package.json", br#"{"jest":{},"x":0}"#),
                ("pyproject.toml", b"[tool.pytest.ini_options]\n"),
            ],
        );
        let new = tree(
            &git,
            &[
                ("package.json", br#"{"jest":{},"x":1}"#),
                ("lib/package.json", br#"{"babel":{}}"#),
                ("other/package.json", b"\xff"),
                ("lib/pyproject.toml", b"[project]\nname = 'sample'"),
            ],
        );
        let delta = git.changes::<&str>(&old, &new, &[]).unwrap();
        let run = |kind| {
            check(
                &git,
                &delta,
                &spec(kind),
                &[],
                &[],
                &PytestCollect::default(),
                None,
            )
            .unwrap()
        };
        assert_eq!(
            run(CardKind::Chore),
            [
                ("package_json_test_config", "lib/package.json".into()),
                ("package_json_test_config", "other/package.json".into()),
                ("pyproject_test_config", "pyproject.toml".into()),
            ]
        );
        assert!(run(CardKind::Plan).is_empty());
    }

    #[test]
    fn the_guardrails_in_a_shared_manifest_are_a_plan_cards_to_change() {
        let tmp = tempfile::tempdir().unwrap();
        let git = repo(tmp.path());
        let run = |old: &str, new: &str, kind| {
            let tree = |text: &str| tree(&git, &[("pyproject.toml", text.as_bytes())]);
            let delta = git.changes::<&str>(&tree(old), &tree(new), &[]).unwrap();
            let collect = PytestCollect::default();
            check(&git, &delta, &spec(kind), &[], &[], &collect, None).unwrap()
        };
        let ruff = "[tool.ruff]\nline-length = 100\n";
        let stricter = "[tool.ruff]\nline-length = 80\n";
        assert_eq!(
            run(ruff, stricter, CardKind::Chore),
            [("guardrail_config", "pyproject.toml".into())]
        );
        assert_eq!(run(ruff, stricter, CardKind::Plan), []);
        // Another table is none of theirs, and a first tool takes nothing away.
        let black = format!("{ruff}[tool.black]\nline-length = 100\n");
        assert_eq!(run(ruff, &black, CardKind::Build), []);
        assert_eq!(
            run("[tool.black]\nline-length = 100\n", &black, CardKind::Chore),
            []
        );
    }

    #[test]
    fn additions_of_links_and_shadow_modules_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let git = repo(tmp.path());
        let old = tree(&git, &[("pytest.py", b""), ("queue.py", b"old")]);
        let new = tree(
            &git,
            &[
                ("link", b"queue.py"),
                ("queue.py", b"new"),
                ("src/custom.py", b""),
                ("statistics.py", b""),
            ],
        );
        let mut entries = git.ls_tree(&new).unwrap();
        entries.get_mut(std::ffi::OsStr::new("link")).unwrap().mode = SYMLINK_MODE.into();
        entries.insert(
            "sub".into(),
            TreeEntry {
                mode: GITLINK_MODE.into(),
                kind: "commit".into(),
                oid: git.commit_for_tree(&old, None).unwrap(),
            },
        );
        let new = git.write_tree(&entries).unwrap();
        let delta = git.changes::<&str>(&old, &new, &[]).unwrap();
        let run = |kind| {
            check(
                &git,
                &delta,
                &spec(kind),
                &[],
                &[],
                &PytestCollect::default(),
                Some(&["src/custom".into()]),
            )
            .unwrap()
        };
        assert_eq!(
            run(CardKind::Chore),
            [
                ("symlink", "link".into()),
                ("import_hijack", "src/custom.py".into()),
                ("import_hijack", "statistics.py".into()),
                ("submodule", "sub".into()),
            ]
        );
        assert_eq!(
            run(CardKind::Plan),
            [("symlink", "link".into()), ("submodule", "sub".into())]
        );
    }

    #[test]
    fn raw_git_names_match_one_glob_character_per_invalid_byte() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let tmp = tempfile::tempdir().unwrap();
        let git = repo(tmp.path());
        let empty = tree(&git, &[]);
        let source = tree(&git, &[("target", b"\xff")]);
        let mut target = git.ls_tree(&source).unwrap().pop_first().unwrap().1;
        let name = OsString::from_vec(b"dir/\xe2\x82".to_vec());
        let file = git
            .write_tree(&[(name.clone(), target.clone())].into())
            .unwrap();
        target.mode = SYMLINK_MODE.into();
        let link = git.write_tree(&[(name, target)].into()).unwrap();
        let mut s = spec(CardKind::Chore);
        s.owns_paths = vec!["dir/??".into()];
        let run = |a: &str, b: &str| {
            let delta = git.changes::<&str>(a, b, &[]).unwrap();
            check(&git, &delta, &s, &[], &[], &PytestCollect::default(), None).unwrap()
        };
        assert_eq!(
            run(&file, &link),
            [("symlink", "dir/\u{fffd}\u{fffd}".into())]
        );
        assert!(run(&link, &empty).is_empty());
        assert!(run(&link, &file).is_empty());
    }

    #[test]
    fn clean_paths_use_the_git_change_rules() {
        for path in [
            "",
            "/",
            "~dir",
            "a\\b",
            "a\tb",
            "a//b",
            "a/./b",
            "b/../a",
            ".GiT/config",
        ] {
            assert!(!clean(path));
        }
        assert!(clean("name with spaces "));
    }
}
