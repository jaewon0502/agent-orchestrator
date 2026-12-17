//! Parity with the frozen Python reference for the path globs of `orch.gitops` and the pure
//! parts of `orch.acceptance`: pin refs, narrowing a pin and the pinned-file check.
//!
//! `tests/parity/acceptance_driver.py` builds seeded inputs and prints the reference's
//! answers; this test rebuilds each input, runs the engine and compares. Korean problem
//! texts are rendered here, never by the engine (R5).
//!
//! Needs python3 3.12 or newer on PATH; the test fails rather than skips without one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::acceptance::{self as acc, HashProblem, NarrowError, Pin};
use orch_engine::gitops::{self, BadGlob, BadGlobKind};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let driver = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/parity/acceptance_driver.py");
    let out = Command::new("python3")
        .arg("-I")
        .arg(&driver)
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity tests");
    assert!(
        out.status.success(),
        "acceptance_driver.py failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("driver prints JSON")
});

fn s(v: &Value) -> &str {
    v.as_str().expect("string")
}

fn arr(v: &Value) -> &Vec<Value> {
    v.as_array().expect("array")
}

fn strings(v: &Value) -> Vec<String> {
    arr(v).iter().map(|x| s(x).to_owned()).collect()
}

fn map(v: &Value) -> BTreeMap<String, String> {
    v.as_object()
        .expect("object")
        .iter()
        .map(|(k, x)| (k.clone(), s(x).to_owned()))
        .collect()
}

fn bad_json(e: &BadGlob) -> Value {
    let kind = match e.kind {
        BadGlobKind::NotRelative => "not_relative",
        BadGlobKind::BadSegment => "bad_segment",
    };
    json!({"error": [kind, e.glob]})
}

fn problem_ko(p: &HashProblem) -> String {
    match p {
        HashProblem::Missing(p) => format!("수락 테스트 파일이 없습니다: {p}"),
        HashProblem::NotRegular(p) => format!("수락 테스트 파일이 일반 파일이 아닙니다: {p}"),
        HashProblem::Differs(p) => format!("수락 테스트 파일이 고정본과 다릅니다: {p}"),
        HashProblem::Unpinned(p) => {
            format!("고정되지 않은 파일이 수락 테스트 경로에 있습니다: {p}")
        }
    }
}

#[test]
fn constants_match_python() {
    let c = &REFERENCE["constants"];
    assert_eq!(s(&c["prefix"]), acc::ACCEPTANCE_REF_PREFIX);
    let mut regular = acc::REGULAR_MODES.to_vec();
    regular.sort_unstable();
    assert_eq!(strings(&c["regular"]), regular);
    assert_eq!(
        strings(&c["modes"]),
        [gitops::FILE_MODE, gitops::EXEC_MODE, gitops::GITLINK_MODE]
    );
}

#[test]
fn path_globs_match_python() {
    let mut hits = 0;
    for case in arr(&REFERENCE["matches"]) {
        let got = match gitops::path_matches(s(&case["path"]), s(&case["glob"])) {
            Ok(b) => {
                hits += usize::from(b);
                json!(b)
            }
            Err(e) => bad_json(&e),
        };
        assert_eq!(got, case["got"], "{case}");
    }
    assert!(hits >= 1500, "matches: {hits}");
    for case in arr(&REFERENCE["any"]) {
        let got = match gitops::matches_any(s(&case["path"]), &strings(&case["globs"])) {
            Ok(b) => json!(b),
            Err(e) => bad_json(&e),
        };
        assert_eq!(got, case["got"], "{case}");
    }
}

#[test]
fn pin_refs_match_python() {
    for case in arr(&REFERENCE["refs"]) {
        let got = acc::pin_ref(s(&case["id"])).ok();
        assert_eq!(json!(got), case["got"], "{case}");
    }
}

#[test]
fn narrowing_matches_python() {
    for case in arr(&REFERENCE["narrow"]) {
        let pin = Pin {
            card_id: "C00001".into(),
            git_ref: "refs/orch/acceptance/C00001".into(),
            commit: "c".into(),
            tree: "t".into(),
            paths: strings(&case["pin"]["paths"]),
            file_hashes: map(&case["pin"]["hashes"]),
        };
        let record: Vec<Value> = pin
            .hashes_record()
            .into_iter()
            .map(|(p, h)| json!([p, h]))
            .collect();
        assert_eq!(Value::Array(record), case["record"], "{case}");
        let got = match acc::narrow(&pin, &strings(&case["paths"])) {
            Ok(n) => json!({
                "paths": n.paths,
                "hashes": n.file_hashes,
                "same": n.git_ref == pin.git_ref && n.commit == pin.commit && n.tree == pin.tree,
            }),
            Err(NarrowError::NoPaths) => json!({"error": ["no_paths"]}),
            Err(NarrowError::BadGlob(e)) => bad_json(&e),
        };
        assert_eq!(got, case["got"], "{case}");
    }
}

#[test]
fn pinned_file_checks_match_python() {
    let mut problems = 0;
    for case in arr(&REFERENCE["verify"]) {
        let expected = map(&case["expected"]);
        let entries: Vec<(String, String)> = arr(&case["entries"])
            .iter()
            .map(|e| (s(&e[0]).to_owned(), s(&e[1]).to_owned()))
            .collect();
        let paths = case["paths"].as_array().map(|_| strings(&case["paths"]));
        let mut globs: Vec<&str> = acc::hashed_globs(&expected, paths.as_deref());
        // As the caller does: no globs, no hashes read.
        let actual = if globs.is_empty() {
            BTreeMap::new()
        } else {
            map(&case["actual"])
        };
        let asked = if globs.is_empty() {
            Value::Null
        } else {
            let mut want = strings(&case["asked"]);
            want.sort();
            globs.sort_unstable();
            assert_eq!(globs, want, "globs hashed: {case}");
            case["asked"].clone()
        };
        assert_eq!(asked, case["asked"], "{case}");
        let got = match acc::hash_problems(&entries, &actual, &expected, paths.as_deref()) {
            Ok(ps) => {
                problems += ps.len();
                json!(ps.iter().map(problem_ko).collect::<Vec<_>>())
            }
            Err(e) => bad_json(&e),
        };
        assert_eq!(got, case["got"], "{case}");
    }
    assert!(problems >= 3000, "problems: {problems}");
}
