//! Parity of `orch_engine::sizing` with the frozen Python reference (`src/orch/sizing.py`).
//!
//! The driver (`tests/parity/sizing_driver.py`) builds seeded cases and prints each with the
//! reference's answer: path tokens and classes, `pyproject.toml` dependency changes, and whole
//! assessments with the effective size and the raise note. The reference speaks Korean; this
//! test renders the engine's reasons into the same sentences with the labels the driver
//! prints, so the comparison is on the exact text the dashboard shows.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::sizing::{self as z, RaiseWhy, SensitiveLabel, Size, SizeReason};
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/sizing_driver.py"))
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
});

fn s(v: &Value) -> &str {
    v.as_str().expect("a string")
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("a list")
        .iter()
        .map(|x| s(x).to_string())
        .collect()
}

fn cases(key: &str) -> &'static [Value] {
    REFERENCE[key].as_array().expect("cases")
}

fn labels(key: &str) -> HashMap<String, String> {
    REFERENCE[key]
        .as_object()
        .expect("a map")
        .iter()
        .map(|(k, v)| (k.clone(), s(v).to_string()))
        .collect()
}

fn bytes(v: &Value) -> Option<Vec<u8>> {
    let hex = v.as_str()?;
    Some(
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
            .collect(),
    )
}

fn opt_u64(v: &Value) -> Option<u64> {
    v.as_u64()
}

struct Ko {
    reason: HashMap<String, String>,
    sensitive: HashMap<String, String>,
}

impl Ko {
    fn label(&self, l: &SensitiveLabel) -> String {
        match l {
            SensitiveLabel::Protected(r) => format!("보호 파일({})", self.reason[*r]),
            SensitiveLabel::Class(c) => self.sensitive[c.as_str()].clone(),
            SensitiveLabel::OneWay(kind) => unreachable!("not in the reference: {kind:?}"),
        }
    }

    fn reason(&self, r: &SizeReason) -> String {
        match r {
            SizeReason::Files(n) => format!("변경 파일 {n}개"),
            SizeReason::Lines(n) => format!("변경 줄 {n}줄"),
            SizeReason::Binary(p) => format!("바이너리 파일 변경: {}", named(p)),
            SizeReason::PublicApi(p) => format!("공개 API일 수 있는 파일: {}", named(p)),
            SizeReason::Dependency(p) => format!("의존성 변경: {}", named(p)),
            SizeReason::Sensitive(items) => {
                let items: Vec<String> = items
                    .iter()
                    .map(|(p, l)| format!("{p} ({})", self.label(l)))
                    .collect();
                format!("민감 경로: {}", named(&items))
            }
        }
    }
}

fn named(paths: &[String]) -> String {
    let shown = paths.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    if paths.len() > 3 {
        format!("{shown} 외 {}개", paths.len() - 3)
    } else {
        shown
    }
}

fn ko() -> Ko {
    Ko {
        reason: labels("reason_ko"),
        sensitive: labels("sensitive_ko"),
    }
}

#[test]
fn path_classes_match_python() {
    let cases = cases("classes");
    assert!(cases.len() > 1000);
    for c in cases {
        let path = s(&c[0]);
        assert_eq!(z::tokens(path), strings(&c[1]), "tokens of {path:?}");
        assert_eq!(
            z::sensitive_class(path).map(|x| x.as_str()),
            c[2].as_str(),
            "class of {path:?}"
        );
        assert_eq!(
            z::is_dependency_manifest(path),
            c[3].as_bool().unwrap(),
            "manifest {path:?}"
        );
        assert_eq!(
            z::is_public_api_path(path),
            c[4].as_bool().unwrap(),
            "public API {path:?}"
        );
    }
}

#[test]
fn pyproject_dependency_change_matches_python() {
    let cases = cases("dep_changes");
    assert!(cases.len() > 1000);
    let mut seen = [0usize; 2];
    for c in cases {
        let (old, new) = (bytes(&c[0]), bytes(&c[1]));
        let want = c[2].as_bool().unwrap();
        seen[usize::from(want)] += 1;
        assert_eq!(
            z::pyproject_dependency_change(old.as_deref(), new.as_deref()),
            want,
            "old {:?} new {:?}",
            old.as_deref().map(String::from_utf8_lossy),
            new.as_deref().map(String::from_utf8_lossy)
        );
    }
    assert!(seen[0] > 100 && seen[1] > 100, "both answers: {seen:?}");
}

fn size(v: &Value) -> Size {
    Size::parse(s(v)).expect("a size")
}

#[test]
fn assessments_match_python() {
    let ko = ko();
    let cases = cases("assessments");
    assert!(cases.len() > 1000);
    let mut notes = 0;
    for (i, c) in cases.iter().enumerate() {
        let numstat: Vec<z::NumStat> = c["numstat"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| z::NumStat {
                path: s(&n[0]).to_string(),
                added: opt_u64(&n[1]),
                deleted: opt_u64(&n[2]),
            })
            .collect();
        let paths = strings(&c["paths"]);
        let acceptance = strings(&c["acceptance"]);
        let texts: Vec<(String, z::Texts)> = c["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (s(&t[0]).to_string(), (bytes(&t[1]), bytes(&t[2]))))
            .collect();
        let th: Vec<u64> = c["thresholds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_u64().unwrap())
            .collect();
        let thresholds = z::SizeThresholds {
            trivial_files: th[0],
            trivial_lines: th[1],
            small_files: th[2],
            small_lines: th[3],
            standard_files: th[4],
            standard_lines: th[5],
        };
        let got = z::actual_size(&numstat, &paths, &acceptance, &texts, &thresholds);
        let ctx = format!("case {i}: {c}");
        assert_eq!(got.size, size(&c["size"]), "{ctx}");
        assert_eq!(got.sensitive, c["sensitive"].as_bool().unwrap(), "{ctx}");
        assert_eq!(got.files, c["files"].as_u64().unwrap(), "{ctx}");
        assert_eq!(got.lines, c["lines"].as_u64().unwrap(), "{ctx}");
        assert_eq!(got.binary_files, strings(&c["binary"]), "{ctx}");
        assert_eq!(got.dependency_paths, strings(&c["deps"]), "{ctx}");
        assert_eq!(got.public_api_paths, strings(&c["api"]), "{ctx}");
        let sens: Vec<(String, String)> = got
            .sensitive_paths
            .iter()
            .map(|(p, l)| (p.clone(), ko.label(l)))
            .collect();
        let want_sens: Vec<(String, String)> = c["sensitive_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| (s(&x[0]).to_string(), s(&x[1]).to_string()))
            .collect();
        assert_eq!(sens, want_sens, "{ctx}");
        let reasons: Vec<String> = got.reasons.iter().map(|r| ko.reason(r)).collect();
        assert_eq!(reasons, strings(&c["reasons"]), "{ctx}");

        let planned = size(&c["planned"]);
        let untrusted = c["untrusted"].as_bool().unwrap();
        assert_eq!(
            z::effective_size(planned, got.size, untrusted),
            size(&c["effective"]),
            "{ctx}"
        );
        let note = z::raise_note(planned, &got, untrusted).map(|n| {
            let why: Vec<String> = n
                .why
                .iter()
                .map(|w| match w {
                    RaiseWhy::Signal(r) => ko.reason(r),
                    RaiseWhy::UntrustedInputs => "오염된 지휘관 조언을 받은 카드".to_string(),
                })
                .collect();
            let head = format!(
                "크기 상향: {} → {}",
                n.planned.as_str(),
                n.final_size.as_str()
            );
            if why.is_empty() {
                head
            } else {
                format!("{head} ({})", why.join("; "))
            }
        });
        notes += usize::from(note.is_some());
        assert_eq!(note.as_deref(), c["note"].as_str(), "{ctx}");
    }
    assert!(notes > 100, "raise notes seen: {notes}");
}

#[test]
fn constants_match_python() {
    let c = &REFERENCE["constants"];
    // The reference keeps the names casefolded; matching casefolds both sides.
    let mut names: Vec<String> = z::DEPENDENCY_NAMES
        .iter()
        .map(|x| x.to_ascii_lowercase())
        .collect();
    names.sort();
    assert_eq!(names, strings(&c["dependency_names"]));
    assert_eq!(z::DEPENDENCY_GLOBS, strings(&c["dependency_globs"]));
    assert_eq!(z::PUBLIC_API_GLOBS, strings(&c["public_api_globs"]));
    assert_eq!(z::EXTRA_CI_GLOBS, strings(&c["extra_ci_globs"]));
    let t = z::DEFAULT_THRESHOLDS;
    let want: Vec<u64> = c["default_thresholds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_u64().unwrap())
        .collect();
    assert_eq!(
        [
            t.trivial_files,
            t.trivial_lines,
            t.small_files,
            t.small_lines,
            t.standard_files,
            t.standard_lines
        ],
        want[..]
    );
    let sizes: Vec<&str> = [
        z::DEPENDENCY_SIZE,
        z::PUBLIC_API_SIZE,
        z::BINARY_SIZE,
        z::SENSITIVE_SIZE,
        z::UNTRUSTED_INPUTS_SIZE,
    ]
    .iter()
    .map(|x| x.as_str())
    .collect();
    assert_eq!(sizes, strings(&c["sizes"]));
    let order = strings(&c["size_order"]);
    let parsed: Vec<Size> = order.iter().map(|x| Size::parse(x).unwrap()).collect();
    assert!(parsed.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    assert_eq!(parsed.len(), 4);
}

#[test]
fn pyproject_dependency_change_rejects_bom_and_toml_1_1_extensions_like_tomllib() {
    let base = br#"tool.pytest.ini_options = {addopts = "-q"}"#;
    let trailing_comma = br#"tool.pytest.ini_options = {addopts = "-q",}"#;
    let bom = b"\xef\xbb\xbftool.pytest.ini_options = {addopts = \"-q\"}";
    let hex_escape = br#"tool.pytest.ini_options = {addopts = "\x2dq"}"#;
    let esc_escape = br#"tool.pytest.ini_options = {addopts = "\eq"}"#;
    let inline_nl = b"tool.pytest.ini_options = {\naddopts = \"-q\"\n}";
    let no_seconds = b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nt = 12:30\n";
    // Python's datetime has no leap second and no year 0, on every supported version.
    let leap_second = b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nt = 23:59:60\n";
    let year_zero = b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nd = 0000-01-01\n";
    // The same values inside an inline table in an array.
    let nested =
        b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nw = [{t = 23:59:60}, 0000-01-01]\n";

    for rejected in [
        &trailing_comma[..],
        &bom[..],
        &hex_escape[..],
        &esc_escape[..],
        &inline_nl[..],
        &no_seconds[..],
        &leap_second[..],
        &year_zero[..],
        &nested[..],
    ] {
        assert!(
            z::pyproject_dependency_change(Some(base), Some(rejected)),
            "{:?}",
            String::from_utf8_lossy(rejected)
        );
        assert!(
            z::pyproject_dependency_change(Some(rejected), Some(base)),
            "reverse {:?}",
            String::from_utf8_lossy(rejected)
        );
        assert!(!z::pyproject_dependency_change(
            Some(rejected),
            Some(rejected)
        ));
    }

    let ws = br#"tool.pytest.ini_options = {  addopts = "-q"  }
"#;
    let edges = b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nt = 23:59:59\nd = 0001-01-01\n";
    assert!(!z::pyproject_dependency_change(Some(base), Some(edges)));
    let value_changed = br#"tool.pytest.ini_options = {addopts = "-v"}"#;
    let dep_changed =
        b"tool.pytest.ini_options = {addopts = \"-q\"}\n[project]\ndependencies = [\"httpx\"]\n";
    assert!(!z::pyproject_dependency_change(Some(base), Some(base)));
    assert!(!z::pyproject_dependency_change(Some(base), Some(ws)));
    assert!(!z::pyproject_dependency_change(
        Some(base),
        Some(value_changed)
    ));
    assert!(z::pyproject_dependency_change(
        Some(base),
        Some(dep_changed)
    ));
}
