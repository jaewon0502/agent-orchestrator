//! Parity of `orch_engine::events::emit` with the frozen Python reference (`events.emit`).
//!
//! The test makes a seeded list of events (valid and refused kinds, levels and subjects;
//! payloads with control characters, ANSI sequences, secrets, angle brackets, sensitive keys
//! and strings past the length cap, all ASCII), stores them here on one new database and
//! through the reference (`tests/parity/events_driver.py`) on another, and compares each
//! result, every stored row as text and the id counters. It also checks that the kind,
//! level and subject lists are the reference's, and that a non-ASCII payload is refused
//! here (see the module notes of `orch_engine::events`). Payloads with two keys that are stored
//! as the same key are refused here; the driver does not emit them, and reports what the
//! reference would have stored, which for some depends on the order of the keys.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use orch_engine::events::{self, EmitError, Level};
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
            "\x1b]open",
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
        (None, Some(EmitError::NotAscii)) => panic!("the script holds only ASCII"),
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

/// Store the cases (a JSON list, sent to the reference as it is written, so in its order)
/// here and through the reference, and compare each result, every stored row and the id
/// counters. Returns the results here and the reference's.
fn compare(cases: &str) -> (Vec<Value>, Vec<Value>) {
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

    let want = reference(&dir.path().join("python.db"), cases);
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

#[test]
fn emit_matches_the_reference() {
    let mut rng = Rng(0x00e7_e275_2026);
    let script = cases(&mut rng);
    let (got, _) = compare(&serde_json::to_string(&script).expect("cases"));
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

#[test]
fn a_non_ascii_payload_is_refused_and_uses_no_number() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("db");
    let mut conn = orch_store::open(&path).expect("open");
    orch_store::migrate(&mut conn).expect("migrate");
    let payload: Map<String, Value> =
        serde_json::from_value(json!({"why": "caf\u{e9}"})).expect("an object");
    let res = orch_store::write(&mut conn, |tx| {
        Ok(events::emit(
            tx,
            "paused",
            Level::Info,
            &BTreeMap::new(),
            &payload,
            1.0,
        ))
    })
    .expect("the store works");
    assert!(matches!(res, Err(EmitError::NotAscii)));
    let id = orch_store::write(&mut conn, |tx| {
        events::emit(
            tx,
            "paused",
            Level::Info,
            &BTreeMap::new(),
            &Map::new(),
            2.0,
        )
        .map_err(|e| panic!("{e}"))
    })
    .expect("stored");
    assert_eq!(id, "E1");
}
