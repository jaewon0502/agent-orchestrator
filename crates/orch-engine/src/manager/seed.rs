//! DN-33: remove changes the resumed worker cannot undo under its write restrictions.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};

use super::attempt::goal_inputs;
use super::ports::Work;
use crate::gitops::{CanonicalError, TreeEntry, glob_text};
use crate::model::CardKind;
use crate::{protected, testfiles};

type Entries = BTreeMap<OsString, TreeEntry>;

/// As in schedule._seed_without_denied, git trouble leaves the seed intact.
/// Post-run checks still compare the result to the original start tree.
pub(super) fn prepare(job: &Work<'_>) -> (String, Vec<String>) {
    let Some(seed) = job.seed_tree else {
        return (job.start_tree.to_owned(), Vec::new());
    };
    prepare_seed(job, seed).unwrap_or_else(|_| (seed.to_owned(), Vec::new()))
}

fn prepare_seed(job: &Work<'_>, seed: &str) -> Result<(String, Vec<String>), CanonicalError> {
    let mut entries = job.git.ls_tree(seed)?;
    let start = job.git.ls_tree(job.start_tree)?;
    let (acceptance, _) = goal_inputs(job.card, job.cards);

    // Without a root pytest config the whole tree is searched. Until the
    // pipeline supplies pytest_collect, use the unread-config fallback for
    // possible custom roots (a product module may live at myfw/test/client.py).
    let config = [
        "pytest.ini",
        ".pytest.ini",
        "tox.ini",
        "setup.cfg",
        "pytest.toml",
        ".pytest.toml",
        "pyproject.toml",
    ]
    .iter()
    .any(|name| start.contains_key(OsStr::new(name)));
    let roots = if config { None } else { Some(&[][..]) };
    let globs = write_deny_globs(job.card.spec.kind, &acceptance, &[], roots);
    let reset = restore(&mut entries, &start, &globs);
    if reset.is_empty() {
        return Ok((seed.to_owned(), reset));
    }
    Ok((job.git.write_tree(&entries)?, reset))
}

fn restore(seed: &mut Entries, start: &Entries, globs: &[String]) -> Vec<String> {
    let paths: BTreeSet<_> = seed
        .keys()
        .chain(start.keys())
        .filter(|p| seed.get(*p) != start.get(*p))
        .filter(|p| protected::matches_any(&glob_text(p), globs, false))
        .cloned()
        .collect();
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
            restore(&mut seed, &start, &globs),
            ["conftest.py", "pytest.ini", "qa/extra"]
        );
        let mut expected = start;
        expected.insert("notes.txt".into(), entry("draft"));
        assert_eq!(seed, expected);
    }
}
