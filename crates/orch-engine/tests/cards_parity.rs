//! Parity of `orch_engine::cards` (card file reading and the per-card checks) with the frozen
//! Python reference (`src/orch/cards.py`).
//!
//! The driver (`tests/parity/cards_driver.py`) builds seeded card files, some cut short or
//! changed as text, and prints the reference's answer for each: the specs, or every refusal
//! with its code, card and Korean message. This test renders the engine's reasons into the
//! same sentences, so the comparison is on the exact text the person sees. For `bad_json`
//! the JSON reader's own detail is compared on its wording and character position; the
//! line and column Python adds are left out.
//!
//! Where the reference crashes (a bare `ValueError` from the run plan on an empty argv
//! entry), the engine must refuse the file with `bad_argv` instead.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::cards::{self as c, Code, IntakeError, Why};
use orch_engine::criteria::Refused;
use orch_engine::model::{CardKind, CardSpec, Effect, Runner, kind_str};
use serde_json::{Value, json};

mod cards_ko;
use cards_ko::{flag_ko, ko, path_ko, placement_ko};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/cards_driver.py"))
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

fn arr(v: &Value) -> &Vec<Value> {
    v.as_array().expect("an array")
}

fn strings(v: &Value) -> Vec<String> {
    arr(v).iter().map(|x| s(x).to_owned()).collect()
}

// ---------------------------------------------------------------------------
// Comparison

fn spec_json(spec: &CardSpec) -> Value {
    json!({
        "slug": spec.slug,
        "kind": kind_str(spec.kind),
        "title": spec.title,
        "instructions": spec.instructions,
        "depends_on": spec.depends_on,
        "owns_paths": spec.owns_paths,
        "acceptance": spec.acceptance.as_ref().map(|a| json!([a.card, a.paths, a.test_ids])),
        "done_criteria": spec.done_criteria.iter().map(|d| json!([
            d.runner, d.argv, [d.expect.tests_min, d.expect.failed, d.expect.skipped]
        ])).collect::<Vec<_>>(),
        "size_planned": spec.size_planned.as_str(),
        "effect_request": spec.effect_request.as_str(),
        "untrusted_inputs": spec.untrusted_inputs,
        "timeout_min": spec.timeout_min,
        "context_files": spec.context_files,
        "milestone": spec.milestone,
        "artifact_out_est_gb": spec.artifact_out_est_gb,
        "input_refs": spec.input_refs,
        "end_to_end": spec.end_to_end,
    })
}

fn error_json(e: &IntakeError) -> Value {
    json!([e.code.as_str(), e.slug, ko(&e.why)])
}

/// The JSON reader's detail, as the engine words it: Python's `line L column C (char N)`
/// is kept as `(char N)`, and the integer-length message is the engine's shorter one.
fn reference_error(v: &Value) -> Value {
    let e = arr(v);
    let mut msg = s(&e[2]).to_owned();
    if s(&e[0]) == "bad_json" {
        static POS: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r": line \d+ column \d+ \(char (\d+)\)$").unwrap());
        msg = POS.replace(&msg, " (char $1)").into_owned();
        if let Some((head, _)) = msg.split_once(": Exceeds the limit (4300 digits)") {
            msg = format!("{head}: integer of more than 4300 digits");
        }
    }
    json!([e[0], e[1], msg])
}

/// Python 3.12 has no trailing-comma message (3.13 added it): its scanner reads on and
/// reports the closing bracket, `Expecting property name enclosed in double quotes` for an
/// object and `Expecting value` for an array. With a 3.12 reference, the engine's 3.13
/// wording is put in that form before comparing.
fn as_python_312(e: Value, text: &str) -> Value {
    static COMMA: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r": Illegal trailing comma before end of (object|array) \(char (\d+)\)$")
            .unwrap()
    });
    let mut e = e;
    let msg = s(&e[2]).to_owned();
    if let Some(m) = COMMA.captures(&msg) {
        let comma: usize = m[2].parse().unwrap();
        let close = text
            .chars()
            .enumerate()
            .skip(comma + 1)
            .find(|(_, ch)| !matches!(ch, ' ' | '\t' | '\n' | '\r'))
            .map(|(i, _)| i)
            .unwrap();
        let what = if &m[1] == "object" {
            "Expecting property name enclosed in double quotes"
        } else {
            "Expecting value"
        };
        let head = &msg[..m.get(0).unwrap().start()];
        e[2] = json!(format!("{head}: {what} (char {close})"));
    }
    e
}

#[test]
fn card_files_match_python() {
    let python_312 = REFERENCE["python"] == json!([3, 12]);
    let files = arr(&REFERENCE["files"]);
    let (mut ok, mut refused, mut crashed) = (0, 0, 0);
    for (n, case) in files.iter().enumerate() {
        let text = s(&case["text"]);
        let got = c::parse_cards(text);
        if let Some(crash) = case.get("crash") {
            assert_eq!(
                s(crash),
                "ValueError",
                "case {n}: unexpected reference crash"
            );
            let errs = got.expect_err("the engine refuses what the reference crashes on");
            assert!(
                errs.iter()
                    .any(|e| e.code == Code::Argv
                        && matches!(e.why, Why::Junit(Refused::Invalid(_)))),
                "case {n}: {text:?} -> {errs:?}"
            );
            crashed += 1;
        } else if let Some(specs) = case.get("specs") {
            let got = got.unwrap_or_else(|e| panic!("case {n}: {text:?} refused: {e:?}"));
            let got: Vec<Value> = got.iter().map(spec_json).collect();
            assert_eq!(&Value::Array(got), specs, "case {n}: {text:?}");
            ok += 1;
        } else {
            let want: Vec<Value> = arr(&case["errors"]).iter().map(reference_error).collect();
            let errs = got.expect_err(&format!("case {n}: {text:?} must be refused"));
            let mut got: Vec<Value> = errs.iter().map(error_json).collect();
            if python_312 {
                got = got.into_iter().map(|e| as_python_312(e, text)).collect();
            }
            assert_eq!(got, want, "case {n}: {text:?}");
            refused += 1;
        }
    }
    assert!(
        ok > 1000 && refused > 2000 && crashed > 0,
        "{ok} {refused} {crashed}"
    );
}

#[test]
fn refused_flags_match_python() {
    for case in arr(&REFERENCE["flags"]) {
        let argv = strings(&case["argv"]);
        let index = usize::try_from(case["index"].as_u64().expect("index")).expect("index");
        let got = c::refused_flag(s(&case["runner"]), &argv, index).map(|f| flag_ko(&f));
        assert_eq!(got.as_deref(), case["out"].as_str(), "{case}");
    }
}

#[test]
fn path_problems_match_python() {
    for case in arr(&REFERENCE["paths"]) {
        let got = c::path_problem(s(&case["path"])).map(path_ko);
        assert_eq!(got, case["out"].as_str(), "{case}");
    }
}

#[test]
fn placements_match_python() {
    for case in arr(&REFERENCE["placements"]) {
        let mut spec = CardSpec::new("a", CardKind::Build, "t", "i");
        spec.effect_request = Effect::parse(s(&case["effect"])).expect("effect");
        spec.untrusted_inputs = case["untrusted"].as_bool().expect("bool");
        let runners: Vec<Runner> = strings(&case["runners"])
            .iter()
            .map(|r| {
                *Runner::ALL
                    .iter()
                    .find(|x| x.as_str() == r)
                    .expect("runner")
            })
            .collect();
        assert_eq!(c::runner_for(&spec).as_str(), s(&case["need"]), "{case}");
        let got = c::placement_problem(&spec, &runners).map(|p| placement_ko(&p));
        assert_eq!(got.as_deref(), case["out"].as_str(), "{case}");
    }
}

#[test]
fn constants_match_python() {
    let k = &REFERENCE["constants"];
    let mut codes: Vec<&str> = Code::ALL.iter().map(|c| c.as_str()).collect();
    codes.sort_unstable();
    assert_eq!(json!(codes), k["codes"]);
    let prefixes: serde_json::Map<String, Value> = c::RUNNER_PREFIXES
        .iter()
        .map(|(name, p)| ((*name).to_owned(), json!(p)))
        .collect();
    assert_eq!(Value::Object(prefixes), k["prefixes"]);
    let limits = json!([
        c::TIMEOUT_MIN,
        c::TIMEOUT_MAX,
        c::MAX_CARDS,
        c::TITLE_MAX,
        c::INSTRUCTIONS_MAX,
        c::LIST_MAX,
        c::ARGV_MAX,
        c::ARG_MAX_CHARS,
        c::PATH_MAX_CHARS
    ]);
    assert_eq!(limits, k["limits"]);
    let workers: Vec<&str> = c::WORKER_RUNNERS.iter().map(|r| r.as_str()).collect();
    assert_eq!(json!(workers), k["worker_runners"]);
}
