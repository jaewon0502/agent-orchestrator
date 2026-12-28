//! DN-33: remove changes the resumed worker cannot undo under its write restrictions.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;

use super::attempt::goal_inputs;
use super::nonexec;
use super::ports::Work;
use super::pytest_collect;
use crate::decisions::{self, Decision};
use crate::gitops::{Canonical, CanonicalError, TreeEntry, glob_text};
use crate::model::CardKind;
use crate::{dependencies, protected, testfiles};

type Entries = BTreeMap<OsString, TreeEntry>;

/// Set in the stored seed of a card that waited for the answer to a package request.
pub(super) const WAITED: &str = "waited";

/// What an attempt on the tree `start` goes on from, by the stored `seed` of an earlier one.
/// Work on another start tree is dropped, unless its card waited for a package: the change of
/// the packages moves `main` itself, and an answer can take long. That work goes on top of
/// `start` (§25.5 step 5) when the two fit together.
pub(super) fn tree(git: &Canonical, seed: &Value, start: &str) -> Option<String> {
    let tree = git.tree_of(seed["tree"].as_str()?).ok()?;
    let from = seed["start_tree"].as_str()?;
    if from == start {
        return Some(tree);
    }
    if seed[WAITED] != true {
        return None;
    }
    on_top(git, from, tree, start).ok().flatten()
}

/// The change from the tree `from` to `tree`, made to `start`. `None` when both changed the
/// same lines, except in the dependency files: those are the manager's (§9.3, X27).
fn on_top(
    git: &Canonical,
    from: &str,
    mut tree: String,
    start: &str,
) -> Result<Option<String>, CanonicalError> {
    let base = git.commit_for_tree(from, None)?;
    let ours = git.commit_for_tree(start, Some(&base))?;
    for _ in 0..2 {
        let theirs = git.commit_for_tree(&tree, Some(&base))?;
        let merged = git.merge_trees(&base, &ours, &theirs)?;
        if merged.tree.is_some() {
            return Ok(merged.tree);
        }
        let names = merged.conflicts.iter().map(|p| glob_text(p).into_owned());
        let names: Vec<String> = names.collect();
        if !names.iter().all(|name| dependencies::watched(name)) {
            break;
        }
        tree = git.overlay(&tree, from, &names)?;
    }
    Ok(None)
}

/// The tree to go on from, and the paths in it that were put back. Unlike in
/// schedule._seed_without_denied, git trouble is an error: the seed as it is may break rules
/// that no work on it can satisfy.
pub(super) fn prepare(job: &Work<'_>) -> Result<(String, Vec<String>), CanonicalError> {
    let Some(seed) = job.seed_tree else {
        return Ok((job.start_tree.to_owned(), Vec::new()));
    };
    let mut entries = job.git.ls_tree(seed)?;
    let start = job.git.ls_tree(job.start_tree)?;
    let mut globs = restrictions(job, Some(&start));
    // The manager alone changes these, and may have by now (§9.3, X27).
    let changes = job.git.changes::<&str>(job.start_tree, seed, &[])?;
    globs.extend(nonexec::dependencies(job.git, &changes)?);
    let owns = &job.card.spec.owns_paths;
    let reset = restore(&mut entries, &start, &globs, owns, job.decisions);
    if reset.is_empty() {
        return Ok((seed.to_owned(), reset));
    }
    Ok((job.git.write_tree(&entries)?, reset))
}

pub(super) fn restrictions(job: &Work<'_>, start: Option<&Entries>) -> Vec<String> {
    let (acceptance, _) = goal_inputs(job.card, job.cards);

    // A config read failure leaves only the independent restrictions in
    // force. Doctest text globs alone are never enough to deny a write.
    let collect =
        if job.card.spec.kind == CardKind::Build {
            let criteria = job.card.spec.done_criteria.iter().chain(job.full_test);
            match start {
                Some(entries) => pytest_collect::from_entries(job.git, entries, criteria).ok(),
                None => job.git.ls_tree(job.start_tree).ok().and_then(|entries| {
                    pytest_collect::from_entries(job.git, &entries, criteria).ok()
                }),
            }
        } else {
            None
        };
    write_deny_globs(
        job.card.spec.kind,
        &acceptance,
        collect.as_ref().map_or(&[], |c| c.test_globs.as_slice()),
        collect.as_ref().map(|c| c.test_roots.as_slice()),
    )
}

fn restore(
    seed: &mut Entries,
    start: &Entries,
    globs: &[String],
    owns: &[String],
    decisions: &[Decision],
) -> Vec<String> {
    let mut paths: BTreeSet<_> = seed
        .keys()
        .chain(start.keys())
        .filter(|p| seed.get(*p) != start.get(*p))
        .filter(|p| {
            let path = glob_text(p);
            // The worktree is made of the seed alone, so no worker could put such a path back.
            !protected::matches_any(&path, owns, false)
                || protected::matches_any(&path, globs, false)
                || decisions::forbidding(decisions, &path).is_some()
        })
        .cloned()
        .collect();
    // No tree has a file and a folder of one name: what is in the way of an original goes too.
    let originals = paths.iter().filter(|p| start.contains_key(*p));
    let originals: HashSet<_> = originals.map(Path::new).collect();
    let folders: HashSet<_> = originals
        .iter()
        .flat_map(|p| p.ancestors().skip(1))
        .collect();
    let in_the_way = seed.keys().filter(|p| {
        let path = Path::new(p);
        folders.contains(path) || path.ancestors().skip(1).any(|dir| originals.contains(dir))
    });
    let in_the_way: Vec<_> = in_the_way.cloned().collect();
    paths.extend(in_the_way);
    let mut reset = Vec::with_capacity(paths.len());
    for path in paths {
        reset.push(glob_text(&path).into_owned());
        if let Some(original) = start.get(&path) {
            seed.insert(path, original.clone());
        } else {
            seed.remove(&path);
        }
    }
    reset
}

/// attempt.write_deny_globs. Keep the order and case of the first occurrence.
pub(super) fn write_deny_globs(
    kind: CardKind,
    acceptance_paths: &[String],
    test_globs: &[String],
    test_roots: Option<&[String]>,
) -> Vec<String> {
    let mut out: Vec<String> = if kind == CardKind::Plan {
        protected::CONTROL_GLOBS
            .iter()
            .map(|g| (*g).to_owned())
            .collect()
    } else {
        // The protected list already starts with all control files.
        protected::protected().map(|(g, _)| g.to_owned()).collect()
    };
    if matches!(kind, CardKind::Build | CardKind::Chore) {
        out.extend_from_slice(acceptance_paths);
    }
    if kind == CardKind::Build {
        out.extend(
            [
                "**/test_*.py",
                "**/*_test.py",
                "**/__tests__/**",
                "**/*_test.go",
                "**/testdata/**",
            ]
            .map(str::to_owned),
        );
        // A .spec.yaml or .test.json is product data. Only code suffixes count.
        for word in ["test", "spec"] {
            for (suffix, _) in testfiles::CODE_SUFFIXES {
                out.push(format!("**/*.{word}{suffix}"));
                out.push(format!("**/*.{word}.*{suffix}"));
            }
        }
        out.extend_from_slice(test_globs);
        if matches!(test_roots, Some([])) {
            out.extend(["**/tests/**".to_owned(), "**/test/**".to_owned()]);
        }
    }
    let mut seen = HashSet::new();
    out.retain(|g| deny_glob_ok(g) && seen.insert(g.clone()));
    out
}

fn deny_glob_ok(glob: &str) -> bool {
    !glob.starts_with(['/', '~'])
        && !glob.bytes().any(|b| b.is_ascii_control())
        && glob
            .strip_suffix('/')
            .unwrap_or(glob)
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_rules_depend_on_kind_and_collection_roots() {
        let acceptance = ["qa/**".into(), "qa/**".into(), "./bad".into()];
        let globs =
            |kind, roots| write_deny_globs(kind, &acceptance, &["**/check_*.py".into()], roots);
        let plan = globs(CardKind::Plan, None);
        assert_eq!(plan, protected::CONTROL_GLOBS);
        let test = globs(CardKind::Test, None);
        assert!(protected::matches_any("pytest.ini", &test, false));
        assert!(!protected::matches_any("qa/data", &test, false));
        let chore = globs(CardKind::Chore, None);
        assert_eq!(&chore[test.len()..], ["qa/**"]);
        assert!(!protected::matches_any("src/test_a.py", &chore, false));
        let narrowed = ["qa/**".to_owned()];
        for roots in [None, Some(&narrowed[..])] {
            let build = globs(CardKind::Build, roots);
            let denied = |p| protected::matches_any(p, &build, false);
            assert!(denied("src/check_x.py") && denied("src/x.spec.unit.ts"));
            assert!(!denied("api/x.spec.yaml") && !denied("src/test/client.py"));
            assert!(!denied("src/TEST_A.PY"));
        }
        let whole = globs(CardKind::Build, Some(&[]));
        assert!(protected::matches_any("src/test/client.py", &whole, false));
    }

    #[test]
    fn restores_deleted_and_modified_paths_and_drops_additions_in_path_order() {
        let entry = |oid: &str| TreeEntry {
            mode: "100644".into(),
            kind: "blob".into(),
            oid: oid.into(),
        };
        let start = Entries::from([
            ("pytest.ini".into(), entry("original")),
            ("conftest.py".into(), entry("deleted")),
        ]);
        let mut seed = Entries::from([
            ("pytest.ini".into(), entry("changed")),
            ("qa/extra".into(), entry("added")),
            ("notes.txt".into(), entry("draft")),
        ]);
        let globs = write_deny_globs(CardKind::Chore, &["qa/**".into()], &[], None);
        assert_eq!(
            restore(&mut seed, &start, &globs, &["**".into()], &[]),
            ["conftest.py", "pytest.ini", "qa/extra"]
        );
        let mut expected = start;
        expected.insert("notes.txt".into(), entry("draft"));
        assert_eq!(seed, expected);
    }

    #[test]
    fn build_resets_files_collected_by_start_config_card_and_full_test()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::gitops::{CollectOpts, Git, GitOptions, Run};
        use crate::model::{Card, CardSpec, CardState, DoneCriterion, Expect};
        use crate::router::Offering;
        use std::fs;

        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo.git");
        let git = Git::new(&tmp.path().join("gitconfig"), GitOptions::default())?;
        git.run(
            &["init", "--bare", "-q", repo.to_str().unwrap()],
            &Run::default(),
        )?;
        let git = crate::gitops::Canonical::new(git, &repo);
        let files = tmp.path().join("work");
        for dir in ["qa/unit", "card", "full", "src/myfw/test"] {
            fs::create_dir_all(files.join(dir))?;
            fs::write(files.join(dir).join("existing.py"), "")?;
        }
        fs::write(
            files.join("pytest.ini"),
            "[pytest]\ntestpaths=qa/./unit\npython_files=check_*.py\naddopts=--doctest-glob=*.rst\n",
        )?;
        fs::write(files.join("requirements.txt"), "attrs\n")?;
        fs::write(files.join("package.json"), "{\"scripts\": {}}")?;
        fs::write(files.join("file"), "")?;
        fs::create_dir(files.join("folder"))?;
        fs::write(files.join("folder/a.txt"), "")?;
        let snapshot = || git.collect_tree(&files, &CollectOpts::default());
        let start = snapshot()?;

        // Product modules outside test roots and prose survive even if the
        // doctest plugin would inspect the prose for examples.
        fs::write(files.join("src/myfw/test/client.py"), "product")?;
        fs::write(files.join("qa/unit/guide.rst"), "documentation")?;
        fs::write(files.join("package.json"), "{\"scripts\": {\"a\": \"b\"}}")?;
        let expected = snapshot()?;
        fs::write(files.join("pytest.ini"), "[pytest]\n")?;
        // A package the last worker added by itself is asked for, and not carried on (§25.5).
        fs::write(files.join("requirements.txt"), "attrs\npandas\n")?;
        for dir in ["qa/unit", "card", "full"] {
            fs::write(files.join(dir).join("check_x.py"), "changed")?;
        }
        fs::create_dir(files.join("old"))?;
        fs::write(files.join("old/a.py"), "forbidden by a decision")?;
        fs::write(files.join("other.txt"), "of no path of the card")?;
        // The card may write both, but neither fits in a tree with the original beside it.
        fs::remove_file(files.join("file"))?;
        fs::create_dir(files.join("file"))?;
        fs::write(files.join("file/a.txt"), "in the way of a file")?;
        fs::remove_dir_all(files.join("folder"))?;
        fs::write(files.join("folder"), "in the way of a folder")?;
        let seed = snapshot()?;
        let criterion = |dir: &str| DoneCriterion {
            runner: "pytest".into(),
            argv: vec!["pytest".into(), dir.into()],
            expect: Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        };
        let mut spec = CardSpec::new("app", CardKind::Build, "Build", "Implement");
        spec.done_criteria.push(criterion("card"));
        spec.owns_paths = [
            "src/**", "qa/**", "card/**", "full/**", "old/**", "*.ini", "*.json", "req*", "file/*",
            "folder",
        ]
        .map(str::to_owned)
        .to_vec();
        let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Running);
        let job = Work {
            git: &git,
            card: &card,
            cards: std::slice::from_ref(&card),
            goal_prompt: "Build",
            full_test: Some(&criterion("full")),
            mocks: &[],
            handoff: None,
            skills: "",
            decisions: &[crate::decisions::record(
                "0001-a.md",
                "scope = [\"**\"]\nforbid_paths = [\"Old/**\"]",
            )
            .unwrap()],
            review: &[],
            test_after_build: false,
            on_base: orch_contract::BasePolarity::MustFail,
            attempt_id: "A1",
            offering: &Offering {
                id: "fake".into(),
                harness: "fake".into(),
                route: "local".into(),
                model_alias: "fake".into(),
                model: "fake".into(),
                effort: None,
                model_vendor: "fake".into(),
                limit_owner: "fake".into(),
            },
            effort: None,
            base_sha: &start,
            start_tree: &start,
            seed_tree: Some(&seed),
            stop: None,
            scope: None,
        };
        let (tree, paths) = prepare(&job)?;
        assert_eq!(
            paths,
            [
                "card/check_x.py",
                "file",
                "file/a.txt",
                "folder",
                "folder/a.txt",
                "full/check_x.py",
                "old/a.py",
                "other.txt",
                "pytest.ini",
                "qa/unit/check_x.py",
                "requirements.txt"
            ]
        );
        assert_eq!(tree, expected);
        let unread = "1".repeat(40);
        let job = Work {
            seed_tree: Some(&unread),
            ..job
        };
        assert!(prepare(&job).is_err());
        Ok(())
    }
}
