//! Parity of `orch_engine::events::emit` with the frozen Python reference (`events.emit`).
//!
//! The test makes a seeded list of events (valid and refused kinds, levels and subjects;
//! payloads with control characters, ANSI sequences, secrets, angle brackets, sensitive keys
//! and strings past the length cap, all ASCII), stores them here on one new database and
//! through the reference (`tests/parity/events_driver.py`) on another, and compares each
//! result, every stored row as text and the id counters. A fixed list of Unicode payloads
//! (Korean text, NFKC forms, format and private-use characters, line separators, Korean
//! keys) is compared the same way. Payloads with two keys that are stored as the same key
//! are refused here; the driver does not emit them, and reports what the reference would
//! have stored, which for some depends on the order of the keys. It also checks that the
//! kind, level and subject lists are the reference's. The port's intentional departures
//! from the reference (`departures`) are asserted with the port's own answer, and the
//! reference gets the payloads with those values already masked, so the rest compares
//! exactly.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use orch_engine::events::{self, EmitError, Level};
use orch_engine::redact;
use serde_json::{Map, Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn reference(db: &Path, cases: &str) -> Value {
    let root = repo_root();
    let mut child = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/events_driver.py"))
        .arg(root.join("src"))
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("python3 must be on PATH for the parity test");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(cases.as_bytes())
        .expect("write the cases");
    let out = child.wait_with_output().expect("the driver runs");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
}

/// xorshift64*: a fixed sequence, so a failure repeats.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }

    fn run(&mut self, alphabet: &[u8], n: usize) -> String {
        (0..n).map(|_| char::from(*self.pick(alphabet))).collect()
    }
}

const B62: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// No unfinished "\x1b]": the reference drops all that follows one, and the engine keeps it.
fn piece(rng: &mut Rng) -> String {
    match rng.below(12) {
        0 => format!("ghp_{}", rng.run(B62, 36)),
        1 => format!("sk-ant-oat01-{}", rng.run(B62, 30)),
        2 => format!("password={}", rng.run(B62, 20)),
        3 => (*rng.pick(&[
            "\x1b[31m",
            "\x1b[0m",
            "\x1b]0;title\x07",
            "\x1b]x\x1b\\",
            "\x1bM",
            "\x1b[",
            "\x1b",
        ]))
        .to_string(),
        4 => char::from(u8::try_from(rng.below(0x20)).expect("a byte")).to_string(),
        5 => (*rng.pick(&["\x7f", "\r\n", "\r", "\n", "\t", "<", ">", "</event>"])).to_string(),
        6 => "x".repeat(*rng.pick(&[990, 999, 1000, 1001, 1500])),
        7 => (*rng.pick(&["[REDACTED:x]", "settings.API_KEY", "Bearer "])).to_string(),
        _ => {
            let n = rng.below(12);
            rng.run(b"abc XYZ 019_.-:/", n)
        }
    }
}

fn text(rng: &mut Rng) -> String {
    (0..=rng.below(4)).map(|_| piece(rng)).collect()
}

fn value(rng: &mut Rng, depth: u32) -> Value {
    match rng.below(if depth >= 2 { 5 } else { 7 }) {
        0 => json!(*rng.pick(&[0i64, 7, -3])),
        1 => json!(*rng.pick(&[1.5f64, 0.00001, 1e16])),
        2 => Value::Null,
        3 | 4 => Value::String(text(rng)),
        5 => Value::Array((0..rng.below(3)).map(|_| value(rng, depth + 1)).collect()),
        _ => Value::Object(object(rng, depth + 1)),
    }
}

fn object(rng: &mut Rng, depth: u32) -> Map<String, Value> {
    let mut m = Map::new();
    for _ in 0..rng.below(4) {
        let key = match rng.below(5) {
            0 => (*rng.pick(&["password", "Token", "api_key", "secret"])).to_string(),
            1 => text(rng),
            // Keys that are stored as the same key "k".
            2 => (*rng.pick(&["k", "k\x01", "\x1b[0mk"])).to_string(),
            _ => (*rng.pick(&["target", "reason", "attempts", "since"])).to_string(),
        };
        m.insert(key, value(rng, depth));
    }
    m
}

fn subjects(rng: &mut Rng) -> Value {
    rng.pick(&[
        json!({}),
        json!({"scope": "all"}),
        json!({"card": "C00012", "offering": "claude.opus"}),
        json!({"card": "C0012"}),
        json!({"card": "C00012\n"}),
        json!({"goal": "G0"}),
        json!({"repo": "R1\n\n"}),
        json!({"attempt": "A7", "merge": "M3", "verdict": "V01"}),
        json!({"lineage": "L000"}),
        json!({"scope": "a b"}),
        json!({"vendor": "x".repeat(128)}),
        json!({"host": "x".repeat(129)}),
        json!({"limit_owner": "pool:1"}),
        json!({"bogus": "x"}),
        json!({"event": "E1"}),
    ])
    .clone()
}

fn cases(rng: &mut Rng) -> Vec<Value> {
    (0..600)
        .map(|i| {
            let kind = if rng.below(20) == 0 {
                (*rng.pick(&["nope", "PAUSED", ""])).to_string()
            } else {
                (*rng.pick(events::KINDS)).to_string()
            };
            let level = if rng.below(25) == 0 {
                "urgent"
            } else {
                *rng.pick(&["info", "warn", "high"])
            };
            json!([
                kind,
                level,
                subjects(rng),
                object(rng, 0),
                1_765_459_200.0 + f64::from(i) * 0.5
            ])
        })
        .collect()
}

fn emit_here(conn: &mut orch_store::Connection, case: &[Value]) -> Value {
    let Some(level) = Level::parse(case[1].as_str().expect("a level")) else {
        return json!("error");
    };
    let subjects: BTreeMap<String, String> =
        serde_json::from_value(case[2].clone()).expect("string subjects");
    let payload = case[3].as_object().expect("an object");
    let now = case[4].as_f64().expect("a time");
    let mut refused = None;
    let id = orch_store::write(conn, |tx| {
        match events::emit(
            tx,
            case[0].as_str().expect("a kind"),
            level,
            &subjects,
            payload,
            now,
        ) {
            Ok(id) => Ok(Some(id)),
            Err(EmitError::Store(e)) => Err(e),
            Err(e) => {
                refused = Some(e);
                Ok(None)
            }
        }
    })
    .expect("the store works");
    match (id, refused) {
        (Some(id), _) => json!(id),
        (None, Some(EmitError::KeyCollision)) => json!("collision"),
        (None, _) => json!("error"),
    }
}

fn rows(path: &Path) -> (Value, Value) {
    let conn = orch_store::open_read_only(path).expect("open");
    let mut stmt = conn
        .prepare("SELECT n, id, ts, kind, level, subject_ids, payload FROM events ORDER BY n")
        .expect("prepare");
    let events: Vec<Value> = stmt
        .query_map([], |r| {
            Ok(json!([
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?
            ]))
        })
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    let mut stmt = conn
        .prepare("SELECT kind, last FROM id_counters ORDER BY kind")
        .expect("prepare");
    let counters: Vec<Value> = stmt
        .query_map([], |r| {
            Ok(json!([r.get::<_, String>(0)?, r.get::<_, i64>(1)?]))
        })
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    (Value::Array(events), Value::Array(counters))
}

/// The port's intentional departures from the reference (secret masking, as GA-1 and GA-2
/// of `redact_parity.rs`): id, reason, payload and the payload the port stores.
fn departures() -> Vec<(&'static str, &'static str, Value, Value)> {
    let gh = format!("ghp_{}", "a1B2".repeat(9));
    let masked = "[REDACTED:sensitive_field]";
    vec![
        (
            "GA-1",
            "a sensitive key's value is masked whole, also after a partial pattern match",
            json!({"api_key": format!("[REDACTED:x]{gh}"), "secret": gh}),
            json!({"api_key": masked, "secret": "[REDACTED:github_token]"}),
        ),
        (
            "GA-2",
            "a value under the key Token is masked as under the other sensitive keys",
            json!({"Token": "plainvalue", "target": "plainvalue"}),
            json!({"Token": masked, "target": "plainvalue"}),
        ),
    ]
}

#[test]
fn departures_from_the_reference_give_the_ports_answer() {
    for (id, reason, payload, port) in departures() {
        let payload = payload.as_object().expect("an object");
        let stored = events::clean_payload(payload).expect("no key collision");
        assert_eq!(stored, port, "{id}: {reason}");
    }
}

/// `^\[REDACTED:[a-z_]+\]$` as Python reads it.
fn is_marker(s: &str) -> bool {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.strip_prefix("[REDACTED:")
        .and_then(|r| r.strip_suffix(']'))
        .is_some_and(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
}

/// `value` with each string that the port masks whole under a sensitive key (GA-1, GA-2)
/// already masked: the reference keeps such a mask as it is.
fn with_departures(value: &Value) -> Value {
    match value {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    let masked = matches!(v, Value::String(s)
                        if redact::SENSITIVE_KEYS.contains(&k.to_lowercase().as_str())
                            && s.chars().count() >= redact::MIN_SECRET_LEN
                            && !is_marker(s)
                            && !is_marker(&redact::redact(s)));
                    let v = if masked {
                        json!("[REDACTED:sensitive_field]")
                    } else {
                        with_departures(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(with_departures).collect()),
        other => other.clone(),
    }
}

/// Store the cases (a JSON list, sent to the reference as it is written when
/// `apply_departures` is false so key order stays untouched) here and through the
/// reference, and compare each result, every stored row and the id counters.
fn compare_with(cases: &str, apply_departures: bool) -> (Vec<Value>, Vec<Value>) {
    let script: Vec<Value> = serde_json::from_str(cases).expect("cases");
    let dir = tempfile::tempdir().expect("a temp dir");
    let here = dir.path().join("rust.db");
    let mut conn = orch_store::open(&here).expect("open");
    orch_store::migrate(&mut conn).expect("migrate");
    let got: Vec<Value> = script
        .iter()
        .map(|c| emit_here(&mut conn, c.as_array().expect("a case")))
        .collect();
    drop(conn);

    let sent_owned;
    let sent_cases = if apply_departures {
        let sent: Vec<Value> = script
            .iter()
            .map(|c| {
                let mut c = c.clone();
                c[3] = with_departures(&c[3]);
                c
            })
            .collect();
        sent_owned = serde_json::to_string(&sent).expect("cases");
        sent_owned.as_str()
    } else {
        cases
    };
    let want = reference(&dir.path().join("python.db"), sent_cases);
    let results = want["results"].as_array().expect("results").clone();
    for (i, (g, w)) in got.iter().zip(&results).enumerate() {
        let w = if w.get("collision").is_some() {
            &json!("collision")
        } else {
            w
        };
        assert_eq!(g, w, "case {i}: {}", script[i]);
    }
    assert_eq!(got.len(), results.len());

    let (events_here, counters_here) = rows(&here);
    let events_there = want["rows"].as_array().expect("rows");
    for (g, w) in events_here
        .as_array()
        .expect("rows")
        .iter()
        .zip(events_there)
    {
        assert_eq!(g, w);
    }
    assert_eq!(events_here, want["rows"]);
    assert_eq!(counters_here, want["counters"]);
    (got, results)
}

fn compare(cases: &str) -> (Vec<Value>, Vec<Value>) {
    compare_with(cases, false)
}

#[test]
fn emit_matches_the_reference() {
    let mut rng = Rng(0x00e7_e275_2026);
    let script = cases(&mut rng);
    let (got, _) = compare_with(&serde_json::to_string(&script).expect("cases"), true);
    assert!(got.iter().any(|r| r == "error"), "some cases are refused");
    assert!(got.iter().any(|r| r == "collision"), "some keys collide");
    assert!(
        got.iter()
            .any(|r| r.as_str().is_some_and(|id| id.starts_with('E'))),
        "some cases are stored"
    );
}

#[test]
fn keys_stored_alike_are_refused_whatever_their_order() {
    let token = |c: &str| format!("ghp_{}", c.repeat(36));
    let long = |n: usize| "x".repeat(n);
    let payloads = [
        // The same keys and values in two orders: the reference would store {"k": 2} for
        // the first and {"k": 1} for the second.
        r#"{"k\u0001": 1, "k": 2}"#.to_string(),
        r#"{"k": 2, "k\u0001": 1}"#.to_string(),
        format!(r#"{{"{}": 1, "{}": 2}}"#, long(1001), long(1002)),
        format!(r#"{{"{}": 1, "{}": 2}}"#, token("a"), token("b")),
        r#"{"a": [0, {"k": 1, "\u001b[0mk": 2}]}"#.to_string(),
        r#"{"a": {"b": {"k\u0001": 1, "k": 2}}}"#.to_string(),
        // Alike to the eye, but still different keys once masked, cleaned and cut: stored.
        r#"{"k": 1, "K": 2, "k ": 3, "<k>": 4}"#.to_string(),
        format!(r#"{{"{}": 1, "{}": 2}}"#, long(999), long(1000)),
        // Masked before it is cleaned, so the first keeps "bbbb" after the token's marker.
        format!(r#"{{"{}\u0001bbbb": 1, "{}": 2}}"#, token("a"), token("a")),
        "{}".to_string(),
    ];
    let cases: Vec<String> = payloads
        .iter()
        .enumerate()
        .map(|(i, p)| format!(r#"["paused", "info", {{}}, {p}, {i}.0]"#))
        .collect();
    let (got, want) = compare(&format!("[{}]", cases.join(", ")));
    let collisions = got.iter().take_while(|r| *r == "collision").count();
    assert_eq!(collisions, 6, "{got:?}");
    assert_eq!(
        &got[6..],
        &[json!("E1"), json!("E2"), json!("E3"), json!("E4")]
    );
    assert_eq!(want[0], json!({"collision": {"k": 2}}));
    assert_eq!(want[1], json!({"collision": {"k": 1}}));
}

#[test]
fn kinds_levels_and_subjects_are_the_reference_lists() {
    let want = reference(
        &tempfile::tempdir().expect("a temp dir").path().join("db"),
        "[]",
    );
    assert_eq!(json!(events::KINDS), want["kinds"]);
    assert_eq!(json!(["info", "warn", "high"]), want["levels"]);
    for l in ["info", "warn", "high"] {
        assert_eq!(Level::parse(l).map(Level::as_str), Some(l));
    }
    let ids: BTreeMap<&str, &str> = events::ID_SUBJECTS
        .iter()
        .map(|(k, kind)| (*k, kind.prefix()))
        .collect();
    assert_eq!(json!(ids), want["id_subjects"]);
    let mut names = events::NAME_SUBJECTS.to_vec();
    names.sort_unstable();
    assert_eq!(json!(names), want["name_subjects"]);
    assert_eq!(json!(events::PAYLOAD_STR_MAX), want["payload_str_max"]);
}

/// Unicode payloads: each one is stored cleaned as the reference cleans it
/// (`session.clean_text`), Korean included. Invisible and compatibility characters are
/// written as escapes.
fn unicode_cases() -> Vec<Value> {
    let payloads = [
        json!({"why": "카드 제목 <b>굵게</b>"}),
        json!({
            "제목": "값",
            "note": "\u{ff26}\u{ff35}\u{ff2c}\u{ff2c}\u{3000}\u{ff57}ide \u{2460}",
        }),
        // Zero-width, bidi, BOM, line and paragraph separators, private use, Ogham space, NEL.
        json!({"text": "a\u{200b}b\u{202e}c\u{feff}d\u{2028}e\u{2029}f\u{e000}g\u{1680}h\u{85}i"}),
        // Decomposed Hangul jamo and a combining accent compose under NFKC.
        json!({"jamo": "\u{1112}\u{1161}\u{11ab}", "cafe": ["caf\u{e9}", "cafe\u{301}"]}),
        json!({"long": "가".repeat(1001), "edge": "가".repeat(1000)}),
        // NFKC turns the ligature into two letters, so the string passes the cap.
        json!({"ligature": format!("{}\u{fb01}", "가".repeat(999))}),
        // Two keys that clean to the same text via NFKC are refused with KeyCollision.
        json!({"key": 1, "\u{ff4b}\u{ff45}\u{ff59}": 2}),
        json!({"msg": format!("토큰 ghp_{} 끝", "a".repeat(36))}),
        json!({"paths": ["문서/메모.txt", ["ㄱㅏ"]], "n": 3}),
        json!({"reason": "\x1b[31m실패\x1b[0m\t이유\r\n</event>"}),
    ];
    let kinds = ["held", "unheld", "uncollected_files", "merge_conflict"];
    payloads
        .into_iter()
        .zip(kinds.iter().cycle())
        .zip(0u32..)
        .map(|((payload, kind), i)| {
            json!([
                kind,
                "warn",
                {"card": "C00012"},
                payload,
                1_765_459_200.0 + f64::from(i)
            ])
        })
        .collect()
}

#[test]
fn unicode_payloads_match_the_reference() {
    let script = unicode_cases();
    let (got, want) = compare(&serde_json::to_string(&script).expect("cases"));
    assert!(
        got.iter().all(|r| r != "error"),
        "no unexpected error: {got:?}"
    );
    assert_eq!(got[6], json!("collision"));
    assert_eq!(want[6], json!({"collision": {"key": 2}}));
    assert!(
        got.iter()
            .enumerate()
            .filter(|(i, _)| *i != 6)
            .all(|(_, r)| r.as_str().is_some_and(|id| id.starts_with('E'))),
        "all non-colliding unicode cases are stored: {got:?}"
    );
    let stored = events::clean_payload(script[0][3].as_object().expect("obj")).expect("clean");
    assert_eq!(
        stored["why"],
        "카드 제목 \u{2039}b\u{203a}굵게\u{2039}/b\u{203a}"
    );
}
