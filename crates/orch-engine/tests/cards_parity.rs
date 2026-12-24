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
//! Where the engine refuses a Jest or Vitest option on purpose that the reference lets
//! through, the entry is in `FLAG_DEPARTURES` with the engine's refusal; everything else is
//! still compared with the reference.
//!
//! The engine also reads what `go test` and `cargo test` print, which the reference refuses
//! (DESIGN.md §3.1): a file with such a criterion (`own_report`) is not compared.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::cards::{self as c, Code, FlagRefusal, IntakeError, Why};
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
// Departures

/// Why `refused_flag` departs from the reference, by id. Each Jest or Vitest entry sets the
/// config file or rewrites snapshots, which would let a build card pass its own criteria
/// without the tests it may not edit.
const WHY: &[(&str, &str)] = &[
    ("GA-3", "-c or -u with a value after ="),
    ("GA-4", "-c with its value attached"),
    ("GA-5", "-c in a cluster not all letters"),
    ("GA-8", "-c or -u spelled with two dashes"),
];

/// (id, argv entry, the engine's refusal of it).
type FlagDeparture = (&'static str, &'static str, fn(String) -> FlagRefusal);

/// Jest and Vitest argv entries the engine refuses where the reference lets them through.
const FLAG_DEPARTURES: &[FlagDeparture] = &[
    ("GA-3", "-c=x.js", FlagRefusal::ConfigOrSnapshot),
    ("GA-3", "-u=all", FlagRefusal::ConfigOrSnapshot),
    ("GA-4", "-cx.js", FlagRefusal::ConfigOrSnapshot),
    ("GA-4", "-c./x.js", FlagRefusal::ConfigOrSnapshot),
    ("GA-4", "-c\u{2160}", FlagRefusal::ConfigOrSnapshot),
    ("GA-5", "-xc=x.js", FlagRefusal::ConfigOrSnapshot),
    ("GA-5", "-t5c", FlagRefusal::ConfigOrSnapshot),
    ("GA-5", "-=c", FlagRefusal::ConfigOrSnapshot),
    ("GA-8", "--c", FlagRefusal::ConfigOrSnapshot),
    ("GA-8", "--c=x.js", FlagRefusal::ConfigOrSnapshot),
    ("GA-8", "--u", FlagRefusal::ConfigOrSnapshot),
];

fn why(id: &str) -> &'static str {
    WHY.iter().find(|(i, _)| *i == id).expect("a reason").1
}

fn flag_departure(runner: &str, arg: &str) -> Option<&'static FlagDeparture> {
    if !matches!(runner, "jest" | "vitest") {
        return None;
    }
    FLAG_DEPARTURES.iter().find(|(_, a, _)| *a == arg)
}

/// A refusal in a card file that only the engine makes (a `FLAG_DEPARTURES` entry).
fn departed_refusal(e: &IntakeError) -> bool {
    e.code == Code::ReportFlag
        && FLAG_DEPARTURES
            .iter()
            .any(|(_, arg, engine)| e.why == Why::Flag(engine((*arg).to_owned())))
}

/// Whether the file has a criterion only the engine can run: plain `go test` or `cargo test`.
fn own_report(file: &Value) -> bool {
    match file {
        Value::Array(items) => items.iter().any(own_report),
        Value::Object(map) => {
            let starts = |runner: &str, argv: [&str; 2]| {
                map.get("runner").and_then(Value::as_str) == Some(runner)
                    && map
                        .get("argv")
                        .and_then(Value::as_array)
                        .is_some_and(|a| a.len() > 1 && a[0] == argv[0] && a[1] == argv[1])
            };
            starts("go", ["go", "test"])
                || starts("cargo", ["cargo", "test"])
                || map.values().any(own_report)
        }
        _ => false,
    }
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
    let (mut ok, mut refused, mut crashed, mut departed, mut own) = (0, 0, 0, 0, 0);
    for (n, case) in files.iter().enumerate() {
        let text = s(&case["text"]);
        let got = c::parse_cards(text);
        if serde_json::from_str(text).is_ok_and(|file: Value| own_report(&file)) {
            let refusals = got.err().unwrap_or_default();
            assert!(
                !refusals
                    .iter()
                    .any(|e| matches!(e.why, Why::Junit(Refused::GoTestWithoutGotestsum))),
                "case {n}: {text:?} -> {refusals:?}"
            );
            own += 1;
            continue;
        }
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
            let mut errs = got.expect_err(&format!("case {n}: {text:?} must be refused"));
            let before = errs.len();
            errs.retain(|e| !departed_refusal(e));
            departed += before - errs.len();
            let mut got: Vec<Value> = errs.iter().map(error_json).collect();
            if python_312 {
                got = got.into_iter().map(|e| as_python_312(e, text)).collect();
            }
            assert_eq!(got, want, "case {n}: {text:?}");
            refused += 1;
        }
    }
    assert!(
        ok > 1000 && refused > 2000 && crashed > 0 && departed > 0 && own > 0,
        "{ok} {refused} {crashed} {departed} {own}"
    );
}

#[test]
fn refused_flags_match_python() {
    let mut departed = std::collections::HashSet::new();
    for case in arr(&REFERENCE["flags"]) {
        let argv = strings(&case["argv"]);
        let index = usize::try_from(case["index"].as_u64().expect("index")).expect("index");
        let runner = s(&case["runner"]);
        let got = c::refused_flag(runner, &argv, index);
        if let Some(row) = flag_departure(runner, &argv[index]) {
            let (id, arg, engine) = *row;
            assert_eq!(
                got,
                Some(engine(arg.to_owned())),
                "{id} ({}): {case}",
                why(id)
            );
            assert!(case["out"].is_null(), "{id} no longer departs: {case}");
            departed.insert((runner, arg));
        } else {
            let got = got.map(|f| flag_ko(&f));
            assert_eq!(got.as_deref(), case["out"].as_str(), "{case}");
        }
    }
    // Every entry is a driver case under both runners.
    assert_eq!(departed.len(), 2 * FLAG_DEPARTURES.len(), "{departed:?}");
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
        .map(|(name, p)| {
            // The engine reads what `cargo test` prints; the reference has no such reader.
            let shared: Vec<_> = p.iter().filter(|p| **p != ["cargo", "test"]).collect();
            ((*name).to_owned(), json!(shared))
        })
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
