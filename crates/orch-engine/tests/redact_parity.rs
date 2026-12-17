//! Parity of `orch_engine::redact` with the frozen Python reference (`src/orch/redact.py`).
//!
//! The driver (`tests/parity/redact_driver.py`) builds seeded random texts from the
//! patterns' own pieces, with lengths on the patterns' bounds and Python's
//! case-insensitive look-alikes mixed in, and prints each with the reference's findings
//! and redaction. This test asks the port the same and compares: `find` (kind, span,
//! fingerprint, registered), `redact`, `redact_obj`, registered secrets and fingerprints,
//! `looks_random` and the short-secret refusal, apart from the departures listed in
//! `departures` (GA-1 to GA-4). It also checks that the port's white space
//! class and `\d` match the characters Python's `\s` and `\d` match, apart from characters
//! the reference's or the `regex` crate's Unicode database does not know.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::redact::{self, Finding, Redactor};
use regex::Regex;
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/redact_driver.py"))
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

fn list(v: &Value) -> &Vec<Value> {
    v.as_array().expect("a list")
}

/// A finding as the reference prints it: offsets in code points.
fn as_reference(text: &str, f: &Finding) -> Value {
    let cp = |b: usize| text[..b].chars().count();
    json!([f.kind, cp(f.start), cp(f.end), f.fingerprint, f.registered])
}

fn compare_texts(cases: &Value, redactor: &Redactor, what: &str) {
    let mut failures = Vec::new();
    for case in list(cases) {
        let text = s(&case[0]);
        let found: Vec<Value> = redactor
            .find(text)
            .iter()
            .map(|f| as_reference(text, f))
            .collect();
        if Value::Array(found.clone()) != case[1] {
            failures.push(format!(
                "find({text:?}):\n  port      {found:?}\n  reference {}",
                case[1]
            ));
        }
        let red = redactor.redact(text);
        if red != s(&case[2]) {
            failures.push(format!(
                "redact({text:?}):\n  port      {red:?}\n  reference {:?}",
                s(&case[2])
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{what}: {} of {} cases differ; first ones:\n{}",
        failures.len(),
        list(cases).len(),
        failures
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn find_and_redact_match_the_reference() {
    compare_texts(&REFERENCE["texts"], &redact::DEFAULT, "pattern texts");
}

#[test]
fn registered_secrets_and_fingerprints_match_the_reference() {
    let secrets: Vec<&str> = list(&REFERENCE["secrets"]).iter().map(s).collect();
    let fps: Vec<String> = list(&REFERENCE["fingerprints"])
        .iter()
        .map(|v| s(v).to_string())
        .collect();
    let known = Redactor::new(secrets.iter().copied(), fps).expect("long secrets");
    compare_texts(&REFERENCE["registered"], &known, "registered texts");

    let tok = s(&REFERENCE["fp_token"]);
    let by_fp = Redactor::new([], [redact::fingerprint(tok)]).expect("no secrets");
    let text = format!("a {tok} b");
    let found: Vec<Value> = by_fp
        .find(&text)
        .iter()
        .map(|f| as_reference(&text, f))
        .collect();
    assert_eq!(Value::Array(found), REFERENCE["fp_registered"]);

    assert_eq!(
        Redactor::new(["short"], []).is_err(),
        REFERENCE["short_refused"].as_bool().expect("a bool")
    );
}

/// Keys the port masks and the reference does not (GA-2).
const ADDED_KEYS: [&str; 5] = [
    "aws_secret_access_key",
    "cookie",
    "private_key",
    "set-cookie",
    "token",
];

/// The port's intentional departures from the reference: id, reason, input and the port's
/// own answer. `with_departures` applies GA-1 and GA-2 to the reference's answers on the
/// seeded objects; the seeded texts hold no URL password or JSON web token (GA-3, GA-4).
fn departures() -> Vec<(&'static str, &'static str, Value, Value)> {
    let gh = format!("ghp_{}", "a1B2".repeat(9));
    let pw = "Zx8qL2mN5pR7tV9wY3bC";
    let jwt = format!(
        "eyJ{}.eyJ{}.{}",
        "hbGc".repeat(4),
        "zdWI".repeat(4),
        "Sf_x-".repeat(4)
    );
    let masked = "[REDACTED:sensitive_field]";
    vec![
        (
            "GA-1",
            "a sensitive key's value is masked whole, also after a partial pattern match",
            json!({"authorization": format!("Basic {gh} tail"), "api_key": gh}),
            json!({"authorization": masked, "api_key": "[REDACTED:github_token]"}),
        ),
        (
            "GA-2",
            "token, cookie, private key and AWS secret keys are sensitive; counters are not",
            json!({"TOKEN": "plainvalue", "Cookie": "a=plainvalue", "max_tokens": "40960000"}),
            json!({"TOKEN": masked, "Cookie": masked, "max_tokens": "40960000"}),
        ),
        (
            "GA-3",
            "a random-looking URL password is masked; the reference has no URL pattern",
            json!(format!("https://bob:{pw}@git.example.com/r.git")),
            json!("https://bob:[REDACTED:url_password]@git.example.com/r.git"),
        ),
        (
            "GA-4",
            "a JSON web token is masked; the reference has no JWT pattern",
            json!(format!("id={jwt};")),
            json!("id=[REDACTED:jwt];"),
        ),
    ]
}

#[test]
fn departures_from_the_reference_give_the_ports_answer() {
    for (id, reason, input, port) in departures() {
        assert_eq!(redact::redact_obj(&input), port, "{id}: {reason}");
    }
    let reference: BTreeSet<&str> = list(&REFERENCE["sensitive_keys"]).iter().map(s).collect();
    let port: BTreeSet<&str> = redact::SENSITIVE_KEYS.into_iter().collect();
    assert!(reference.is_subset(&port), "GA-2 only adds keys");
    assert_eq!(
        port.difference(&reference).copied().collect::<Vec<_>>(),
        ADDED_KEYS,
        "GA-2"
    );
}

/// `^\[REDACTED:[a-z_]+\]$` as Python reads it.
fn is_marker(s: &str) -> bool {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_prefix("[REDACTED:")
        .and_then(|r| r.strip_suffix(']'))
        .is_some_and(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
}

/// The reference's answer `reference` for `input` with GA-1 and GA-2 applied: a string of
/// at least 8 characters under a sensitive key, which the patterns did not turn into one
/// whole marker, is masked whole.
fn with_departures(input: &Value, reference: &Value) -> Value {
    match (input, reference) {
        (Value::Object(i), Value::Object(r)) => {
            let mut out = r.clone();
            for (k, v) in i {
                let key = redact::redact(k);
                let Some(rv) = r.get(&key) else { continue };
                let new = match (v, rv) {
                    (Value::String(v), Value::String(rv))
                        if redact::SENSITIVE_KEYS.contains(&k.to_lowercase().as_str())
                            && v.chars().count() >= redact::MIN_SECRET_LEN
                            && !is_marker(v)
                            && !is_marker(rv) =>
                    {
                        json!("[REDACTED:sensitive_field]")
                    }
                    _ => with_departures(v, rv),
                };
                out.insert(key, new);
            }
            Value::Object(out)
        }
        (Value::Array(i), Value::Array(r)) if i.len() == r.len() => Value::Array(
            i.iter()
                .zip(r)
                .map(|(a, b)| with_departures(a, b))
                .collect(),
        ),
        _ => reference.clone(),
    }
}

#[test]
fn redact_obj_matches_the_reference() {
    let mut failures = Vec::new();
    for case in list(&REFERENCE["objects"]) {
        let got = redact::redact_obj(&case[0]);
        let want = with_departures(&case[0], &case[1]);
        if got != want {
            failures.push(format!(
                "redact_obj({}):\n  port      {got}\n  reference {}\n  with GA   {want}",
                case[0], case[1]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} objects differ; first ones:\n{}",
        failures.len(),
        failures
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn looks_random_matches_the_reference() {
    for case in list(&REFERENCE["looks_random"]) {
        let v = s(&case[0]);
        assert_eq!(
            redact::looks_random(v),
            case[1].as_bool().expect("a bool"),
            "looks_random({v:?})"
        );
    }
}

fn char_set(name: &str) -> BTreeSet<u32> {
    list(&REFERENCE["chars"][name])
        .iter()
        .map(|v| u32::try_from(v.as_u64().expect("a code point")).expect("a code point"))
        .collect()
}

/// The characters `class` matches that Python's set does not, or the other way round,
/// leaving out characters either Unicode database does not know: the python3 on PATH and
/// the `regex` crate each follow their own Unicode version.
fn class_differences(class: &str, python: &BTreeSet<u32>, unassigned: &BTreeSet<u32>) -> Vec<u32> {
    let re = Regex::new(&format!("^{class}$")).expect("a class");
    let unknown_here = Regex::new(r"^\p{Cn}$").expect("the unassigned class");
    (0..0x11_0000u32)
        .filter_map(char::from_u32)
        .filter(|c| {
            let cp = u32::from(*c);
            let mut buf = [0u8; 4];
            let text = c.encode_utf8(&mut buf);
            re.is_match(text) != python.contains(&cp)
                && !unassigned.contains(&cp)
                && !unknown_here.is_match(text)
        })
        .map(u32::from)
        .collect()
}

#[test]
fn white_space_and_digit_classes_match_python() {
    let unassigned = char_set("unassigned");
    let ws = class_differences(redact::WS, &char_set("space"), &unassigned);
    assert!(
        ws.is_empty(),
        "white space differs from Python's \\s at {ws:x?}"
    );
    let digit = class_differences(r"\d", &char_set("digit"), &unassigned);
    assert!(digit.is_empty(), "\\d differs from Python's at {digit:x?}");
}
