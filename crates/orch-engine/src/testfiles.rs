//! Which files are code, docs and tests: the shared classification of `src/orch/checks/__init__.py`
//! (DESIGN §8.1). The non-executing checks, intake (`intake`) and the pins all ask it.

use crate::casefold::casefold;
use crate::protected::{glob_match, globs_may_overlap};

/// Source code extensions the tripwires read (§8.1 item 2), with their language.
pub const CODE_SUFFIXES: &[(&str, &str)] = &[
    (".py", "python"),
    (".pyi", "python"),
    (".js", "js"),
    (".jsx", "js"),
    (".mjs", "js"),
    (".cjs", "js"),
    (".ts", "js"),
    (".tsx", "js"),
    (".mts", "js"),
    (".cts", "js"),
    (".go", "go"),
    (".rs", "rust"),
];

/// Prose files. Hook-bypass words in docs are usually advice, not a bypass.
pub const DOC_SUFFIXES: &[&str] = &[".md", ".markdown", ".rst", ".txt", ".adoc"];

/// Test files per language (P1a-DEFAULT). A build card may not add, change or delete them
/// (§8.1 item 1), and the tripwires skip them (§8.1 item 2). Directory names count anywhere
/// in the path.
pub const TEST_FILE_GLOBS: &[&str] = &[
    // Python
    "**/test_*.py",
    "**/*_test.py",
    // JS / TS
    "**/*.test.*",
    "**/*.spec.*",
    "**/__tests__/**",
    // Go
    "**/*_test.go",
    "**/testdata/**",
    // Rust integration tests, and test directories in general
    "**/tests/**",
    "**/test/**",
];

/// Names a test runner collects by default (pytest `python_files`, jest/vitest, go test,
/// cargo integration tests). See [`runs_as_test`].
pub const RUNNER_TEST_NAME_GLOBS: &[&str] = &[
    "**/test_*.py",
    "**/*_test.py",
    "**/*.test.*",
    "**/*.spec.*",
    "**/__tests__/**",
    "**/*_test.go",
    "**/tests/*.rs",
];

/// The JS/TS name patterns name test files only for code a runner loads, or a jest/vitest
/// snapshot next to one (`x.test.ts.snap`): `openapi.spec.yaml` is product data.
const CODE_ONLY_GLOBS: &[&str] = &["**/*.test.*", "**/*.spec.*"];
const SNAPSHOT_SUFFIX: &str = ".snap";

/// Directory names that make a file a test file by where it is, not by its name.
const TEST_DIR_GLOBS: &[&str] = &["**/tests/**", "**/test/**"];
const TEST_DIR_NAMES: &[&str] = &["tests", "test"];

/// The language of a code file, from its folded extension; `None` for other files and for
/// names that only start with a dot.
#[must_use]
pub fn language(path: &str) -> Option<&'static str> {
    let name = casefold(path.rsplit('/').next().unwrap_or(path));
    let dot = name.rfind('.').filter(|&d| d > 0)?;
    CODE_SUFFIXES
        .iter()
        .find(|(suffix, _)| *suffix == &name[dot..])
        .map(|(_, lang)| *lang)
}

#[must_use]
pub fn is_doc_file(path: &str) -> bool {
    let folded = casefold(path);
    DOC_SUFFIXES.iter().any(|s| folded.ends_with(s))
}

fn code_or_snapshot(path: &str) -> bool {
    language(path).is_some() || casefold(path).ends_with(SNAPSHOT_SUFFIX)
}

/// A file a test runner collects by its name alone ([`RUNNER_TEST_NAME_GLOBS`]); as in
/// [`is_test_file`], `*.test.*` and `*.spec.*` count only for code or a snapshot.
#[must_use]
pub fn runs_as_test(path: &str) -> bool {
    let code = code_or_snapshot(path);
    RUNNER_TEST_NAME_GLOBS
        .iter()
        .filter(|g| code || !CODE_ONLY_GLOBS.contains(g))
        .any(|g| glob_match(path, g, true))
}

/// A `test`/`tests` directory on `path` holds (or lies in) a test root: its other modules
/// are that test tree's helpers, and stay test files.
fn holds_a_test_root<S: AsRef<str>>(path: &str, test_roots: &[S]) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let dirs = &parts[..parts.len() - 1];
    dirs.iter().enumerate().any(|(i, seg)| {
        TEST_DIR_NAMES.contains(&casefold(seg).as_str()) && {
            let here = format!("{}/**", dirs[..=i].join("/"));
            test_roots
                .iter()
                .any(|r| globs_may_overlap(&here, r.as_ref(), true))
        }
    })
}

/// Files the language's test runner treats as tests (P1a-DEFAULT patterns).
///
/// `test_roots`: the directories the repo's pytest config searches, as globs (empty: not
/// known, the whole tree). A Python module that is a test file only by a `test`/`tests`
/// directory name, lies outside them, and whose `test`/`tests` directories hold none of them
/// is product code (a framework's `myfw/test/client.py`).
#[must_use]
pub fn is_test_file<S: AsRef<str>>(path: &str, test_roots: &[S]) -> bool {
    let code = code_or_snapshot(path);
    let hits: Vec<&str> = TEST_FILE_GLOBS
        .iter()
        .copied()
        .filter(|g| code || !CODE_ONLY_GLOBS.contains(g))
        .filter(|g| glob_match(path, g, true))
        .collect();
    if hits.is_empty() {
        return false;
    }
    !(!test_roots.is_empty()
        && hits.iter().all(|h| TEST_DIR_GLOBS.contains(h))
        && language(path) == Some("python")
        && !test_roots
            .iter()
            .any(|r| glob_match(path, r.as_ref(), true))
        && !holds_a_test_root(path, test_roots))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: &[&str] = &[];

    #[test]
    fn names_and_directories() {
        assert!(is_test_file("pkg/test_a.py", NONE));
        assert!(is_test_file("web/a.test.ts", NONE));
        assert!(!is_test_file("api/openapi.spec.yaml", NONE));
        assert!(is_test_file("web/a.test.ts.snap", NONE));
        assert!(is_test_file("myfw/test/client.py", NONE));
        assert!(!is_test_file("myfw/test/client.py", &["tests/**"]));
        assert!(is_test_file(
            "src/pkg/tests/helpers.py",
            &["src/pkg/tests/unit/**"]
        ));
        assert_eq!(language(".py"), None);
        assert_eq!(language("a/B.PY"), Some("python"));
        assert!(runs_as_test("crates/x/tests/a.rs"));
        assert!(!runs_as_test("crates/x/tests/sub/a.rs"));
    }
}
