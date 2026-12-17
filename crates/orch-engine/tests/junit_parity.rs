//! Parity of `orch_engine::junit` with the frozen Python reference
//! (`src/orch/checks/junit.py`, which reads XML with ElementTree and expat).
//!
//! The driver (`tests/parity/junit_driver.py`) builds seeded cases and prints each with the
//! reference's answer: raw XML documents (ElementTree's tree or a refusal), JUnit files in
//! every format (the report or the kind of error), pytest output against a report,
//! deselected counts, import errors and runner names. It also prints expat's name characters
//! (and the XML 1.0 fifth edition's, which the reader follows), the Python and expat versions,
//! and the characters `str.isdigit` accepts that `int()` refuses.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::junit::{self as j, JunitError, xml};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/junit_driver.py"))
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

fn cases(key: &str) -> &'static [Value] {
    REFERENCE[key].as_array().expect("cases")
}

fn hex(v: &Value) -> Vec<u8> {
    let s = v.as_str().expect("hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
        .collect()
}

fn ranges(v: &Value) -> Vec<(u32, u32)> {
    v.as_array()
        .expect("ranges")
        .iter()
        .map(|r| {
            let a = r[0].as_u64().expect("start") as u32;
            let b = r[1].as_u64().expect("end") as u32;
            (a, b)
        })
        .collect()
}

/// The Python and expat the reference ran with, for failure messages.
fn versions() -> String {
    format!(
        "Python {}, {}",
        REFERENCE["python"].as_str().unwrap_or("?"),
        REFERENCE["expat"].as_str().unwrap_or("?")
    )
}

/// Whether every character of `inner` is in `outer`.
fn within(inner: &[(u32, u32)], outer: &[(u32, u32)]) -> bool {
    inner
        .iter()
        .all(|&(a, b)| outer.iter().any(|&(lo, hi)| lo <= a && b <= hi))
}

#[test]
fn name_tables_are_expats() {
    // expat 2.11.0 checks names against the XML 1.0 fifth edition, and the reader follows it.
    // An older expat has a smaller table of its own: the reader's must still contain it, and the
    // driver leaves out the documents whose answer depends on which one runs.
    let v = versions();
    assert_eq!(
        REFERENCE["fifth_edition"], REFERENCE["plane_1_names"],
        "{v}: an expat that takes names outside the Basic Multilingual Plane takes the fifth \
         edition's exactly"
    );
    let fifth = (
        ranges(&REFERENCE["fifth_start"]),
        ranges(&REFERENCE["fifth_char"]),
    );
    assert_eq!(xml::NAME_START, fifth.0.as_slice(), "fifth edition ({v})");
    assert_eq!(xml::NAME_CHAR, fifth.1.as_slice(), "fifth edition ({v})");
    let live = (
        ranges(&REFERENCE["name_start"]),
        ranges(&REFERENCE["name_char"]),
    );
    if REFERENCE["fifth_edition"] == true {
        assert_eq!(xml::NAME_START, live.0.as_slice(), "{v}");
        assert_eq!(xml::NAME_CHAR, live.1.as_slice(), "{v}");
    } else {
        assert!(
            within(&live.0, xml::NAME_START),
            "{v}: a name start the reader refuses"
        );
        assert!(
            within(&live.1, xml::NAME_CHAR),
            "{v}: a name character the reader refuses"
        );
    }
}

#[test]
fn digit_table_is_pythons() {
    let python: Vec<u32> = REFERENCE["digit_not_decimal"]
        .as_array()
        .expect("list")
        .iter()
        .map(|v| v.as_u64().expect("code point") as u32)
        .collect();
    let ours: Vec<u32> = j::DIGIT_NOT_DECIMAL
        .iter()
        .flat_map(|&(a, b)| a..=b)
        .collect();
    if REFERENCE["unicode"] == "15.1.0" {
        assert_eq!(ours, python);
    } else {
        // A later Unicode may add digits; every listed one must still be one.
        assert!(ours.iter().all(|c| python.contains(c)));
    }
}

fn tree(doc: &xml::Document) -> Value {
    let nodes: Vec<Value> = doc
        .root()
        .descendants()
        .map(|n| {
            let attrs: Vec<Value> = n.attrs().iter().map(|(k, v)| json!([k, v])).collect();
            json!([n.tag(), attrs, n.text(), n.children().count()])
        })
        .collect();
    Value::Array(nodes)
}

#[test]
fn xml_matches_elementtree() {
    let mut accepted = 0;
    for c in cases("xml") {
        let data = hex(&c[0]);
        let text = std::str::from_utf8(&data).expect("checked documents are UTF-8");
        let got = match xml::parse(text) {
            Ok(doc) => json!({ "tree": tree(&doc) }),
            Err(_) => json!({ "err": true }),
        };
        if got.get("tree").is_some() {
            accepted += 1;
        }
        assert_eq!(got, c[1], "document {text:?} ({})", versions());
    }
    assert!(accepted > 500, "too few well-formed documents: {accepted}");
}

fn report(r: &j::JunitReport) -> Value {
    let cases: Vec<Value> = r
        .cases
        .iter()
        .map(|c| {
            json!([
                c.id,
                c.status.as_str(),
                c.xfail,
                c.xpass_strict,
                c.retried,
                c.message
            ])
        })
        .collect();
    let counts: serde_json::Map<String, Value> = r
        .counts()
        .iter()
        .map(|(k, v)| ((*k).to_owned(), json!(v)))
        .collect();
    json!({
        "format": r.format,
        "cases": cases,
        "collection_errors": r.collection_errors,
        "collection_missing": r.collection_missing.iter().map(|(a, b, c)| json!([a, b, c])).collect::<Vec<_>>(),
        "counts": counts,
    })
}

fn outcome(result: Result<j::JunitReport, JunitError>) -> Value {
    match result {
        Ok(r) => json!({ "ok": report(&r) }),
        Err(e) => {
            let (kind, detail) = match &e {
                JunitError::TooLarge { .. } => ("too_large", Value::Null),
                JunitError::NotUtf8 => ("not_utf8", Value::Null),
                JunitError::Dtd => ("dtd", Value::Null),
                JunitError::Xml(_) => ("xml", Value::Null),
                JunitError::NotRoot(tag) => ("not_root", json!(tag)),
                JunitError::Totals { .. } => ("totals", Value::Null),
                JunitError::UnreadableTotal { .. } => ("unreadable_total", Value::Null),
            };
            json!({ "err": kind, "detail": detail })
        }
    }
}

#[test]
fn junit_reports_match() {
    for c in cases("junit") {
        let data = hex(&c[0]);
        let runner = c[1].as_str();
        let max = c[2].as_u64().expect("max bytes") as usize;
        let got = outcome(j::parse_junit(&data, runner, max));
        assert_eq!(
            got,
            c[3],
            "file {:?} runner {runner:?}",
            String::from_utf8_lossy(&data)
        );
    }
}

#[test]
fn output_problems_match() {
    let mut hits = 0;
    for c in cases("output") {
        let data = hex(&c[0]);
        let output = c[2].as_str().expect("output");
        let report =
            j::parse_junit(&data, c[1].as_str(), j::MAX_JUNIT_BYTES).expect("the driver parsed it");
        let got = match j::pytest_output_problem(&report, output) {
            Some(p) => json!([p.outcome, p.id]),
            None => Value::Null,
        };
        if !got.is_null() {
            hits += 1;
        }
        assert_eq!(
            got,
            c[3],
            "output {output:?} file {:?}",
            String::from_utf8_lossy(&data)
        );
    }
    assert!(hits > 20, "too few problems found: {hits}");
}

#[test]
fn deselected_counts_match() {
    for c in cases("deselected") {
        let output = c[0].as_str().expect("output");
        assert_eq!(
            j::pytest_deselected(output),
            c[1].as_u64().expect("count"),
            "output {output:?}"
        );
    }
}

#[test]
fn import_errors_match() {
    for c in cases("import_error") {
        let text = c[0].as_str().expect("text");
        let got = match j::import_error(text) {
            Some((m, n)) => json!([m, n]),
            None => Value::Null,
        };
        assert_eq!(got, c[1], "text {text:?}");
    }
}

#[test]
fn runner_formats_match() {
    for c in cases("runner") {
        let runner = c[0].as_str().expect("runner");
        assert_eq!(
            j::format_for_runner(runner)
                .map(Value::from)
                .unwrap_or(Value::Null),
            c[1],
            "runner {runner:?}"
        );
    }
}
