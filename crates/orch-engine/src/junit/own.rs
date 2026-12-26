//! Reports in a runner's own words (DESIGN.md §3.1): `go test -json`, what `cargo test` prints,
//! and `jest --json`. They become the same [`JunitReport`] as a JUnit file, with ids that start
//! with the test's file. The text comes out of worker code, so a report that contradicts itself
//! is no report (`None`).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

use super::{CARGO, CaseResult, CaseStatus, GO, JEST, JunitReport, MAX_ID_CHARS, clean};

/// Entries of a tree looked at for Go files.
const WALK_MAX: usize = 200_000;

/// The cases of one run by id. A name used twice keeps its worst outcome.
#[derive(Default)]
struct Cases(BTreeMap<String, CaseStatus>);

impl Cases {
    fn add(&mut self, file: &str, name: &str, status: CaseStatus) {
        let id = clean(Some(&format!("{file}::{name}")), MAX_ID_CHARS, false);
        let kept = self.0.entry(id).or_insert(status);
        if status.rank() > kept.rank() {
            *kept = status;
        }
    }

    fn report(self, format: &'static str, mut errors: Vec<String>) -> JunitReport {
        errors.sort_unstable();
        errors.dedup();
        JunitReport {
            format,
            cases: self
                .0
                .into_iter()
                .map(|(id, status)| CaseResult {
                    id,
                    status,
                    xfail: false,
                    xpass_strict: false,
                    retried: false,
                    message: String::new(),
                })
                .collect(),
            collection_errors: errors,
            deselected: 0,
            collection_missing: Vec::new(),
        }
    }
}

/// The report of a suite without a single test.
#[must_use]
pub fn nothing(format: &'static str) -> JunitReport {
    Cases::default().report(format, Vec::new())
}

// ---------------------------------------------------------------------------------------- Go

/// Where the tests of a tree are written: Go reports a package and a name, never a file.
#[derive(Debug, Default)]
pub struct GoFiles {
    /// Module path to its directory, `""` for the root.
    modules: Vec<(String, String)>,
    /// (directory, test function) to its file.
    tests: BTreeMap<(String, String), String>,
    any: bool,
}

impl GoFiles {
    /// Read `root` before a run, so that the tests cannot change the answer.
    #[must_use]
    pub fn read(root: &Path) -> Self {
        static MODULE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"(?m)^module\s+"?([^\s"]+)"?"#).expect("module line"));
        static TEST: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?m)^func\s+((?:Test|Fuzz|Example|Benchmark)\w*)\s*\(").expect("test")
        });
        let mut found = Self::default();
        let mut left = WALK_MAX;
        let mut dirs = vec![String::new()];
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(root.join(&dir)) else {
                continue;
            };
            for entry in entries.flatten() {
                left = match left.checked_sub(1) {
                    Some(n) => n,
                    None => return found,
                };
                let (Ok(kind), Some(name)) = (
                    entry.file_type(),
                    entry.file_name().to_str().map(str::to_owned),
                ) else {
                    continue;
                };
                let path = if dir.is_empty() {
                    name.clone()
                } else {
                    format!("{dir}/{name}")
                };
                // Go itself passes these directories over.
                let hidden = name.starts_with(['.', '_']);
                if kind.is_dir() {
                    if !hidden && !matches!(&*name, "vendor" | "testdata" | "node_modules") {
                        dirs.push(path);
                    }
                } else if kind.is_file() {
                    found.any |= name.ends_with(".go");
                    let read = || std::fs::read_to_string(entry.path()).unwrap_or_default();
                    if name == "go.mod" {
                        if let Some(m) = MODULE.captures(&read()) {
                            found.modules.push((m[1].to_owned(), dir.clone()));
                        }
                    } else if name.ends_with("_test.go") {
                        for m in TEST.captures_iter(&read()) {
                            let key = (dir.clone(), m[1].to_owned());
                            found.tests.insert(key, path.clone());
                        }
                    }
                }
            }
        }
        found
    }

    /// The directory of a package: that of its module with the longest path, then the rest.
    fn dir(&self, package: &str) -> String {
        let hit = self
            .modules
            .iter()
            .filter_map(|(module, dir)| {
                let rest = package.strip_prefix(module.as_str())?;
                (rest.is_empty() || rest.starts_with('/')).then_some((module, dir, rest))
            })
            .max_by_key(|(module, ..)| module.len());
        match hit {
            Some((_, dir, rest)) if dir.is_empty() => rest.trim_start_matches('/').to_owned(),
            Some((_, dir, rest)) => format!("{dir}{rest}"),
            None => package.to_owned(),
        }
    }

    fn file(&self, package: &str, test: &str) -> String {
        let dir = self.dir(package);
        let top = test.split('/').next().unwrap_or(test).to_owned();
        self.tests
            .get(&(dir.clone(), top))
            .cloned()
            .unwrap_or(if dir.is_empty() { ".".to_owned() } else { dir })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct GoEvent {
    action: String,
    #[serde(default)]
    package: String,
    #[serde(default)]
    test: String,
}

/// `go test -json` with the exit code of the run.
#[must_use]
pub fn go(output: &str, files: &GoFiles, exit: i32) -> Option<JunitReport> {
    // Package to its end; test to its end. `None`: still running.
    let mut packages: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut tests: BTreeMap<(String, String), Option<CaseStatus>> = BTreeMap::new();
    for line in output.lines().filter(|l| l.starts_with('{')) {
        let Ok(event) = serde_json::from_str::<GoEvent>(line) else {
            continue;
        };
        if event.package.is_empty() {
            continue;
        }
        let ended = match event.action.as_str() {
            "pass" => Some(CaseStatus::Passed),
            "fail" => Some(CaseStatus::Failed),
            "skip" => Some(CaseStatus::Skipped),
            "start" | "run" => None,
            _ => continue,
        };
        if event.test.is_empty() {
            packages.insert(event.package, ended.map(|_| event.action));
        } else {
            packages.entry(event.package.clone()).or_default();
            tests.insert((event.package, event.test), ended);
        }
    }
    if packages.values().any(Option::is_none) {
        return None;
    }
    let mut errors = Vec::new();
    if packages.is_empty() && exit != 0 && files.any {
        errors.push("go.mod".to_owned());
    }
    for (package, end) in &packages {
        // Without a failed test, the package did not build or its TestMain gave up.
        let blamed = tests
            .iter()
            .any(|((p, _), s)| p == package && matches!(s, None | Some(CaseStatus::Failed)));
        if end.as_deref() == Some("fail") && !blamed {
            let dir = files.dir(package);
            errors.push(if dir.is_empty() { ".".to_owned() } else { dir });
        }
    }
    let mut cases = Cases::default();
    for ((package, test), status) in tests {
        // A test with no end took the whole package down with it.
        let status = status.unwrap_or(CaseStatus::Failed);
        cases.add(&files.file(&package, &test), &test, status);
    }
    Some(cases.report(GO, errors))
}

// ------------------------------------------------------------------------------------- cargo

/// What `cargo test --no-run --message-format=json` said: the source of each test program, and
/// the sources that did not compile.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CargoBuild {
    programs: BTreeMap<String, String>,
    failed: Vec<String>,
}

#[derive(Deserialize)]
struct CargoMessage {
    reason: String,
    target: Option<CargoTarget>,
    profile: Option<CargoProfile>,
    message: Option<CargoDiagnostic>,
    executable: Option<String>,
}

#[derive(Deserialize)]
struct CargoTarget {
    src_path: String,
}

#[derive(Deserialize)]
struct CargoProfile {
    test: bool,
}

#[derive(Deserialize)]
struct CargoDiagnostic {
    level: String,
}

impl CargoBuild {
    /// `root` is the tree the build ran in, without symbolic links.
    #[must_use]
    pub fn read(output: &str, root: &Path) -> Self {
        let mut build = Self::default();
        for line in output.lines().filter(|l| l.starts_with('{')) {
            let Ok(m) = serde_json::from_str::<CargoMessage>(line) else {
                continue;
            };
            let Some(target) = m.target else { continue };
            let source = Path::new(&target.src_path);
            let source = source.strip_prefix(root).unwrap_or(source);
            let source = source.to_string_lossy().into_owned();
            match m.reason.as_str() {
                "compiler-message" if m.message.is_some_and(|d| d.level.starts_with("error")) => {
                    build.failed.push(source);
                }
                "compiler-artifact" if m.profile.is_some_and(|p| p.test) => {
                    if let Some(program) = m.executable {
                        build.programs.insert(program, source);
                    }
                }
                _ => {}
            }
        }
        build
    }

    /// The report of a build that failed. `any` says whether the tree holds Rust code at all: a
    /// new project has none, and that is an empty suite, not a broken one.
    #[must_use]
    pub fn broken(mut self, any: bool) -> JunitReport {
        if self.failed.is_empty() && any {
            self.failed.push("Cargo.toml".to_owned());
        }
        Cases::default().report(CARGO, self.failed)
    }
}

/// One test program's part of the output.
struct Program {
    source: String,
    /// It printed `running N tests`: a program with a harness of its own prints what it likes.
    harness: bool,
    failed: bool,
    open: bool,
    /// In the list of what failed, where the tests' own output is quoted.
    quoting: bool,
    /// Passed, failed and ignored since the last summary.
    counts: [u64; 3],
}

/// What `cargo test --no-fail-fast` printed, standard error included.
#[must_use]
pub fn cargo(output: &str, build: &CargoBuild, root: &Path) -> Option<JunitReport> {
    static PROGRAM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s+Running .*\((.+)\)\s*$").expect("program"));
    static CASE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^.*?test (.+?) \.\.\. (ok|FAILED|ignored)(?:, .*)?$").expect("case")
    });
    static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored;")
            .expect("summary")
    });
    let mut cases = Cases::default();
    let mut errors = Vec::new();
    let mut now: Option<Program> = None;
    let mut end = |program: Option<Program>, cases: &mut Cases| {
        let Some(p) = program else { return };
        if p.open {
            // It ended in the middle of its tests.
            errors.push(if p.source.is_empty() {
                "doc-tests".to_owned()
            } else {
                p.source
            });
        } else if !p.harness && !p.source.is_empty() {
            let status = if p.failed {
                CaseStatus::Failed
            } else {
                CaseStatus::Passed
            };
            cases.add(&p.source, "main", status);
        }
    };
    for line in output.lines() {
        let started = if let Some(m) = PROGRAM.captures(line) {
            let program = root.join(&m[1]);
            // Anything else in this form was printed by a test.
            let Some(source) = build.programs.get(&*program.to_string_lossy()) else {
                continue;
            };
            Some(source.clone())
        } else {
            // Documentation tests name their file themselves.
            line.starts_with("   Doc-tests ").then(String::new)
        };
        if let Some(source) = started {
            end(now.take(), &mut cases);
            now = Some(Program {
                source,
                harness: false,
                failed: false,
                open: false,
                quoting: false,
                counts: [0; 3],
            });
            continue;
        }
        let Some(p) = &mut now else { continue };
        if line.starts_with("running ") && (line.ends_with(" test") || line.ends_with(" tests")) {
            p.harness = true;
            p.open = true;
            p.quoting = false;
        } else if matches!(line, "failures:" | "successes:") {
            p.quoting = true;
        } else if let Some(m) = CASE.captures(line).filter(|_| p.open && !p.quoting) {
            let (status, at) = match &m[2] {
                "ok" => (CaseStatus::Passed, 0),
                "FAILED" => (CaseStatus::Failed, 1),
                _ => (CaseStatus::Skipped, 2),
            };
            p.counts[at] += 1;
            let name = m[1].strip_suffix(" - should panic").unwrap_or(&m[1]);
            if p.source.is_empty() {
                // `src/lib.rs - Store::add (line 12)`: a line moves with every edit above it.
                let (file, item) = name.split_once(" - ").unwrap_or(("doc", name));
                let item = item.split(" (line ").next().unwrap_or(item);
                let item = item.split("(line ").next().unwrap_or(item).trim();
                cases.add(file, format!("doc {item}").trim_end(), status);
            } else {
                cases.add(&p.source, name, status);
            }
        } else if let Some(m) = SUMMARY.captures(line).filter(|_| p.open) {
            let told: Vec<u64> = (1..=3).filter_map(|i| m[i].parse().ok()).collect();
            if told != p.counts {
                return None;
            }
            p.open = false;
            p.counts = [0; 3];
        } else if line.starts_with("error: test failed, to rerun pass") {
            p.failed = true;
        }
    }
    end(now, &mut cases);
    Some(cases.report(CARGO, errors))
}

// -------------------------------------------------------------------------------------- jest

#[derive(Deserialize)]
struct JestReport {
    #[serde(rename = "testResults")]
    files: Vec<JestFile>,
}

#[derive(Deserialize)]
struct JestFile {
    name: String,
    status: String,
    #[serde(rename = "assertionResults", default)]
    tests: Vec<JestTest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JestTest {
    #[serde(default)]
    ancestor_titles: Vec<String>,
    title: String,
    status: String,
}

/// The file `jest --json --outputFile` wrote. Ids are `file::describe > test`, as from vitest.
#[must_use]
pub fn jest(data: &[u8], root: &Path) -> Option<JunitReport> {
    let report: JestReport = serde_json::from_slice(data).ok()?;
    let mut cases = Cases::default();
    let mut errors = Vec::new();
    for file in report.files {
        let path = Path::new(&file.name);
        let path = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
        if file.status == "failed" && file.tests.iter().all(|t| t.status != "failed") {
            errors.push(path.into_owned());
            continue;
        }
        for test in file.tests {
            let status = match test.status.as_str() {
                "passed" => CaseStatus::Passed,
                "failed" => CaseStatus::Failed,
                "pending" | "skipped" | "todo" | "disabled" => CaseStatus::Skipped,
                _ => return None,
            };
            let mut name = test.ancestor_titles;
            name.push(test.title);
            cases.add(&path, &name.join(" > "), status);
        }
    }
    Some(cases.report(JEST, errors))
}

#[cfg(test)]
mod tests {
    use super::CaseStatus::{Failed, Passed, Skipped};
    use super::*;

    fn told(report: &JunitReport) -> Vec<(&str, CaseStatus)> {
        report
            .cases
            .iter()
            .map(|c| (c.id.as_str(), c.status))
            .collect()
    }

    fn module(files: &[(&str, &str)]) -> (tempfile::TempDir, GoFiles) {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let files = GoFiles::read(dir.path());
        (dir, files)
    }

    const GO_MODULE: &[(&str, &str)] = &[
        ("go.mod", "module example.com/m\n\ngo 1.21\n"),
        ("pkg/a.go", "package pkg\n"),
        (
            "pkg/a_test.go",
            "package pkg\nfunc TestOk(t *testing.T) {}\nfunc TestBad(t *testing.T) {}\n",
        ),
        (
            "pkg/b_test.go",
            "package pkg\nfunc TestSkip(t *testing.T) {}\n",
        ),
        (
            "bad/b_test.go",
            "package bad\nfunc TestX(t *testing.T) {}\n",
        ),
    ];

    /// Lines `go test -json ./...` of Go 1.26 prints, without the times.
    const GO_EVENTS: &str = r#"
{"ImportPath":"example.com/m/bad [example.com/m/bad.test]","Action":"build-output","Output":"bad/b_test.go:3:28: undefined: Missing\n"}
{"ImportPath":"example.com/m/bad [example.com/m/bad.test]","Action":"build-fail"}
{"Action":"start","Package":"example.com/m/bad"}
{"Action":"output","Package":"example.com/m/bad","Output":"FAIL\texample.com/m/bad [build failed]\n"}
{"Action":"fail","Package":"example.com/m/bad","Elapsed":0}
{"Action":"start","Package":"example.com/m/none"}
{"Action":"skip","Package":"example.com/m/none","Elapsed":0}
{"Action":"start","Package":"example.com/m/pkg"}
{"Action":"run","Package":"example.com/m/pkg","Test":"TestOk"}
{"Action":"run","Package":"example.com/m/pkg","Test":"TestOk/sub_case"}
{"Action":"pass","Package":"example.com/m/pkg","Test":"TestOk/sub_case","Elapsed":0}
{"Action":"pass","Package":"example.com/m/pkg","Test":"TestOk","Elapsed":0}
{"Action":"run","Package":"example.com/m/pkg","Test":"TestBad"}
{"Action":"output","Package":"example.com/m/pkg","Test":"TestBad","Output":"--- FAIL: TestBad (0.00s)\n"}
{"Action":"fail","Package":"example.com/m/pkg","Test":"TestBad","Elapsed":0}
{"Action":"run","Package":"example.com/m/pkg","Test":"TestSkip"}
{"Action":"skip","Package":"example.com/m/pkg","Test":"TestSkip","Elapsed":0}
{"Action":"fail","Package":"example.com/m/pkg","Elapsed":0.366}
"#;

    #[test]
    fn go_events_become_ids_with_the_test_file() {
        let (_dir, files) = module(GO_MODULE);
        let report = go(GO_EVENTS, &files, 1).unwrap();
        assert_eq!(
            told(&report),
            [
                ("pkg/a_test.go::TestBad", Failed),
                ("pkg/a_test.go::TestOk", Passed),
                ("pkg/a_test.go::TestOk/sub_case", Passed),
                ("pkg/b_test.go::TestSkip", Skipped),
            ]
        );
        assert_eq!(report.collection_errors, ["bad"]);
    }

    #[test]
    fn a_go_run_that_is_cut_off_is_no_report() {
        let (_dir, files) = module(GO_MODULE);
        let cut: String = GO_EVENTS
            .lines()
            .take(12)
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(go(&cut, &files, 1), None);
        // A panic ends its own test and hides the ones after it.
        let panicked = r#"{"Action":"run","Package":"example.com/m/pkg","Test":"TestOk"}
{"Action":"fail","Package":"example.com/m/pkg","Elapsed":0.1}"#;
        let report = go(panicked, &files, 1).unwrap();
        assert_eq!(told(&report), [("pkg/a_test.go::TestOk", Failed)]);
        assert!(report.collection_errors.is_empty());
    }

    #[test]
    fn a_new_go_project_is_empty_and_a_broken_one_is_not() {
        let (_dir, files) = module(&[("README.md", "x")]);
        let report = go("go: go.mod file not found\n", &files, 1).unwrap();
        assert!(report.cases.is_empty() && report.collection_errors.is_empty());
        let (_dir, files) = module(GO_MODULE);
        let report = go("go: missing go.sum entry\n", &files, 1).unwrap();
        assert_eq!(report.collection_errors, ["go.mod"]);
    }

    #[test]
    fn a_nested_go_module_keeps_its_directory() {
        let (_dir, files) = module(&[
            ("go.mod", "module example.com/m\n"),
            ("tools/go.mod", "module example.com/m/tools\n"),
            (
                "tools/x/a_test.go",
                "package x\nfunc TestA(t *testing.T) {}\n",
            ),
        ]);
        assert_eq!(
            files.file("example.com/m/tools/x", "TestA/sub"),
            "tools/x/a_test.go"
        );
    }

    fn built() -> CargoBuild {
        CargoBuild::read(
            r#"{"reason":"compiler-artifact","target":{"src_path":"/w/src/lib.rs"},"profile":{"test":false},"executable":null}
{"reason":"compiler-artifact","target":{"src_path":"/w/src/lib.rs"},"profile":{"test":true},"executable":"/t/debug/deps/app-1"}
{"reason":"compiler-artifact","target":{"src_path":"/w/crates/x/tests/it.rs"},"profile":{"test":true},"executable":"/t/debug/deps/it-2"}
{"reason":"compiler-artifact","target":{"src_path":"/w/tests/own.rs"},"profile":{"test":true},"executable":"/t/debug/deps/own-3"}
{"reason":"build-finished","success":true}"#,
            Path::new("/w"),
        )
    }

    const CARGO_OUTPUT: &str = "    Finished `test` profile [unoptimized] target(s) in 0.28s
     Running unittests src/lib.rs (/t/debug/deps/app-1)

running 3 tests
test t::later ... ignored, not yet
test t::unit ... ok
test t::panics - should panic ... ok

test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s

     Running tests/it.rs (/t/debug/deps/it-2)

running 2 tests
test ok ... ok
printed by a childtest fails ... FAILED

failures:

---- fails stdout ----
test fails ... ok

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `--test it`
     Running tests/own.rs (/t/debug/deps/own-3)
my own words
error: test failed, to rerun pass `--test own`
   Doc-tests app

running 3 tests
test src/lib.rs - (line 1) ... ok
test src/lib.rs - Store::add (line 12) ... ok
test src/lib.rs - Store::add (line 30) ... FAILED

test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s
";

    #[test]
    fn cargo_output_becomes_ids_with_the_test_file() {
        let report = cargo(CARGO_OUTPUT, &built(), Path::new("/w")).unwrap();
        assert_eq!(
            told(&report),
            [
                ("crates/x/tests/it.rs::fails", Failed),
                ("crates/x/tests/it.rs::ok", Passed),
                ("src/lib.rs::doc", Passed),
                ("src/lib.rs::doc Store::add", Failed),
                ("src/lib.rs::t::later", Skipped),
                ("src/lib.rs::t::panics", Passed),
                ("src/lib.rs::t::unit", Passed),
                ("tests/own.rs::main", Failed),
            ]
        );
        assert!(report.collection_errors.is_empty());
    }

    #[test]
    fn cargo_output_that_contradicts_its_totals_is_no_report() {
        let forged = CARGO_OUTPUT.replace("test ok ... ok\n", "");
        assert_eq!(cargo(&forged, &built(), Path::new("/w")), None);
        // A program that ends in the middle never told the rest.
        let (cut, _) = CARGO_OUTPUT.split_once("test result: FAILED. 1").unwrap();
        let report = cargo(cut, &built(), Path::new("/w")).unwrap();
        assert_eq!(report.collection_errors, ["crates/x/tests/it.rs"]);
    }

    #[test]
    fn a_rust_source_that_does_not_compile_is_a_collection_error() {
        let build = CargoBuild::read(
            r#"{"reason":"compiler-message","target":{"src_path":"/w/tests/it.rs"},"message":{"level":"warning"}}
{"reason":"compiler-message","target":{"src_path":"/w/tests/new.rs"},"message":{"level":"error"}}
{"reason":"build-finished","success":false}"#,
            Path::new("/w"),
        );
        assert_eq!(build.broken(true).collection_errors, ["tests/new.rs"]);
        let nothing = || CargoBuild::default();
        assert_eq!(nothing().broken(true).collection_errors, ["Cargo.toml"]);
        assert!(nothing().broken(false).collection_errors.is_empty());
    }

    #[test]
    fn a_jest_report_becomes_the_ids_of_vitest() {
        let report = jest(
            br#"{"testResults":[
                {"name":"/w/a.test.js","status":"failed","message":"","assertionResults":[
                    {"ancestorTitles":["store","add"],"title":"keeps","fullName":"","status":"passed"},
                    {"ancestorTitles":[],"title":"fails","status":"failed"},
                    {"ancestorTitles":[],"title":"later","status":"todo"}]},
                {"name":"/w/b.test.js","status":"failed","message":"Cannot find module","assertionResults":[]}
            ]}"#,
            Path::new("/w"),
        )
        .unwrap();
        assert_eq!(
            told(&report),
            [
                ("a.test.js::fails", Failed),
                ("a.test.js::later", Skipped),
                ("a.test.js::store > add > keeps", Passed),
            ]
        );
        assert_eq!(report.collection_errors, ["b.test.js"]);
        assert_eq!(jest(b"not json", Path::new("/w")), None);
    }
}
