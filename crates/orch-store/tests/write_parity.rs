//! Parity of the stop and pause writes (`orch_store::write`, `orch_store::canon`) with the
//! frozen Python reference (`store.repo.next_number`, `add_stop`, `clear_stop`, `kv_set`,
//! `dumps`, `ids.format_id` and the insert in `events.emit`).
//!
//! The test makes a seeded list of write ops, runs it here on one new database and through
//! the reference (`tests/parity/driver.py ops`) on another, and compares each op's result and
//! then every row of both databases as the reference dumps them, JSON text included. The
//! `kv` values and event payloads cover the float shapes (values exactly halfway between two
//! shortest candidates included), escapes and key orders canonical JSON has to get right. The ops also format ids of every kind, numbers below 1 included, and store events
//! with a level the reference refuses.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use orch_store::write::{self as w, IdKind, NewEvent, StopScope};
use orch_store::{StoreError, canon};
use serde_json::{Map, Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn reference(cmd: &str, db: &Path, stdin: &str) -> Value {
    let root = repo_root();
    let mut child = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-store/tests/parity/driver.py"))
        .arg(root.join("src"))
        .arg(cmd)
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
        .write_all(stdin.as_bytes())
        .expect("write the ops");
    let out = child.wait_with_output().expect("the driver runs");
    assert!(
        out.status.success(),
        "reference driver `{cmd}` failed: {}",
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
}

const FLOATS: &[f64] = &[
    0.0,
    -0.0,
    1.0,
    -2.5,
    0.1,
    0.0001,
    0.00001,
    1.25e-7,
    1e15,
    1e16,
    1.5e16,
    123.456,
    1e300,
    5e-324,
    1_765_459_200.125,
    9_007_199_254_740_993.0,
    2.0e-308,
    // Exactly halfway between two shortest candidates (Python keeps the even digit).
    f64::from_bits(0x3ff0_0008_0000_0000),
    f64::from_bits(0xc1da_3a56_9000_4000),
    f64::from_bits(0x430c_6bf5_2634_0002),
];
const STRINGS: &[&str] = &[
    "",
    "plain",
    "quote \" and back \\ slash",
    "line\nbreak\ttab\r",
    "\u{1}\u{1f}\u{7f}",
    "\u{e9}t\u{e9}",
    "\u{d55c}\u{ae00}",
    "\u{1f600}",
    "\u{2028}\u{2029}",
    "\u{feff}bom",
    "</script>",
];
const KEYS: &[&str] = &[
    "a",
    "B",
    "b",
    "aa",
    "_",
    "z",
    "\u{e9}",
    "\u{ff21}",
    "\u{1f600}",
    "10",
    "9",
];

fn value(rng: &mut Rng, depth: u32) -> Value {
    match rng.below(if depth >= 3 { 6 } else { 8 }) {
        0 => Value::Null,
        1 => Value::Bool(rng.below(2) == 0),
        2 => json!(*rng.pick(&[0i64, -1, 7, i64::MAX, i64::MIN, 1 << 53])),
        3 => json!(*rng.pick(FLOATS)),
        4 | 5 => Value::String((*rng.pick(STRINGS)).to_string()),
        6 => Value::Array((0..rng.below(4)).map(|_| value(rng, depth + 1)).collect()),
        _ => {
            let mut m = Map::new();
            for _ in 0..rng.below(5) {
                m.insert((*rng.pick(KEYS)).to_string(), value(rng, depth + 1));
            }
            Value::Object(m)
        }
    }
}

/// A payload `events.emit` stores as it is: short ASCII words, numbers, no secrets.
fn payload(rng: &mut Rng) -> Value {
    let mut m = Map::new();
    for _ in 0..rng.below(4) {
        let v = match rng.below(4) {
            0 => json!(rng.pick(&["all", "card", "x y", "since"])),
            1 => json!(*rng.pick(FLOATS)),
            2 => json!(rng.below(1000)),
            _ => json!([rng.below(9), "w"]),
        };
        m.insert((*rng.pick(&["target", "since", "why", "n"])).to_string(), v);
    }
    Value::Object(m)
}

fn script(rng: &mut Rng) -> Vec<Value> {
    let scopes = ["all", "card", "offering", "vendor"];
    let targets = [
        Value::Null,
        json!("C00012"),
        json!("claude.opus"),
        json!("anthropic"),
    ];
    let mut ops = Vec::new();
    for kind in ["R", "G", "C", "L", "A", "V", "M", "E"] {
        for n in [-1, 0, 1, 9, 12, 99_999, 100_000, 123_456] {
            ops.push(json!(["format_id", kind, n]));
        }
    }
    // Every float shape once in a stored value and in an event payload, before the random part.
    for (i, x) in (0u32..).zip(FLOATS) {
        let now = 1_765_459_100.0 + f64::from(i);
        ops.push(json!(["kv_set", format!("float{i}"), {"x": x, "xs": [x, -x]}, now]));
        ops.push(json!(["event", "paused", "info", {}, {"n": x, "since": -x}, now]));
    }
    for i in 0..400 {
        let now = 1_765_459_200.0 + f64::from(i) * 0.37;
        ops.push(match rng.below(5) {
            0 => json!(["next_number", rng.pick(&["E", "C", "G", "A", "M"])]),
            1 => json!([
                "kv_set",
                rng.pick(&["paused", "k", "\u{e9}"]),
                value(rng, 0),
                now
            ]),
            2 | 3 => json!([
                if rng.below(2) == 0 {
                    "add_stop"
                } else {
                    "clear_stop"
                },
                rng.pick(&scopes),
                rng.pick(&targets),
                now
            ]),
            _ => {
                let subjects = match rng.below(3) {
                    0 => json!({}),
                    1 => json!({"scope": "all"}),
                    _ => json!({"card": "C00012", "offering": "claude.opus"}),
                };
                json!([
                    "event",
                    rng.pick(&["paused", "resumed", "stopped", "peer_refused"]),
                    rng.pick(&["info", "warn", "high", "debug"]),
                    subjects,
                    payload(rng),
                    now
                ])
            }
        });
    }
    ops
}

fn id_kind(prefix: &str) -> IdKind {
    match prefix {
        "R" => IdKind::Repo,
        "G" => IdKind::Goal,
        "C" => IdKind::Card,
        "L" => IdKind::Lineage,
        "A" => IdKind::Attempt,
        "V" => IdKind::Verdict,
        "M" => IdKind::Merge,
        "E" => IdKind::Event,
        other => panic!("no id kind {other}"),
    }
}

/// Run one op here, in its own transaction as the reference's `with conn:` does.
fn run(conn: &mut orch_store::Connection, op: &[Value]) -> Value {
    let s = |v: &Value| v.as_str().expect("a string").to_string();
    let f = |v: &Value| v.as_f64().expect("a number");
    let res: Result<Value, StoreError> = orch_store::write(conn, |tx| match s(&op[0]).as_str() {
        "next_number" => Ok(json!(w::next_number(tx, id_kind(&s(&op[1])))?)),
        "format_id" => Ok(json!(w::format_id(
            id_kind(&s(&op[1])),
            op[2].as_i64().expect("an integer")
        )?)),
        "kv_set" => w::kv_set(tx, &s(&op[1]), &op[2], f(&op[3])).map(|()| Value::Null),
        name @ ("add_stop" | "clear_stop") => {
            let scope = StopScope::parse(&s(&op[1])).expect("a scope");
            let target = op[2].as_str();
            if name == "add_stop" {
                Ok(json!(w::add_stop(tx, scope, target, f(&op[3]))?))
            } else {
                Ok(json!(w::clear_stop(tx, scope, target, f(&op[3]))?))
            }
        }
        "event" => {
            let subjects: BTreeMap<String, String> =
                serde_json::from_value(op[3].clone()).expect("string subjects");
            let id = w::insert_event(
                tx,
                &NewEvent {
                    kind: &s(&op[1]),
                    level: &s(&op[2]),
                    subject_ids: &subjects,
                    payload: &op[4],
                    ts: f(&op[5]),
                },
            )?;
            Ok(json!(id))
        }
        other => panic!("unknown op {other}"),
    });
    match res {
        Ok(v) => v,
        Err(StoreError::Invalid(_)) => json!("error"),
        Err(e) => panic!("op {op:?} failed: {e}"),
    }
}

#[test]
fn writes_match_the_reference() {
    let mut rng = Rng(0x5eed_2026_1212);
    let ops = script(&mut rng);
    let dir = tempfile::tempdir().expect("a temp dir");
    let here = dir.path().join("rust.db");
    let there = dir.path().join("python.db");

    let mut conn = orch_store::open(&here).expect("open");
    orch_store::migrate_to(&mut conn, 3).expect("migrate to V3 for reference parity");
    let got: Vec<Value> = ops
        .iter()
        .map(|op| run(&mut conn, op.as_array().expect("an op")))
        .collect();
    drop(conn);

    let want = reference("ops", &there, &serde_json::to_string(&ops).expect("ops"));
    for (i, (g, w)) in got
        .iter()
        .zip(want.as_array().expect("results"))
        .enumerate()
    {
        assert_eq!(g, w, "op {i} {}", ops[i]);
    }
    let refused = |name: &str| {
        got.iter()
            .zip(&ops)
            .any(|(r, op)| r == "error" && op[0] == name)
    };
    assert!(
        refused("add_stop") && refused("clear_stop"),
        "the script should hit refused stops"
    );
    assert!(refused("event"), "the script should hit a refused level");
    assert!(refused("format_id"), "the script should hit an id below 1");
    assert!(
        got.iter()
            .any(|r| r.as_str().is_some_and(|id| id.starts_with("C0"))),
        "the script should format a padded card id"
    );

    let a = reference("dump", &here, "");
    let b = reference("dump", &there, "");
    for table in ["id_counters", "events", "stops", "kv"] {
        assert_eq!(a["tables"][table], b["tables"][table], "table {table}");
    }
    assert_eq!(a, b, "the whole databases");
}

/// Floats exactly halfway between two shortest candidates, and their neighbours: `a + 2**-m`
/// for integer parts of every size, both signs, stored by the reference and compared as text.
#[test]
fn halfway_floats_match_python_dumps() {
    let mut values = Vec::new();
    for a in [
        0.0,
        1.0,
        3.0,
        7.0,
        1001.0,
        123_456.0,
        1_760_123_456.0,
        1e15,
        4_503_599_627_370_496.0,
    ] {
        for m in 1..80 {
            let x: f64 = a + 2f64.powi(-m);
            values.push(x);
            values.push(-x);
        }
    }
    let ops: Vec<Value> = values
        .iter()
        .enumerate()
        .map(|(i, v)| json!(["kv_set", format!("h{i}"), v, 1.5]))
        .collect();
    let dir = tempfile::tempdir().expect("a temp dir");
    let there = dir.path().join("python.db");
    reference("ops", &there, &serde_json::to_string(&ops).expect("ops"));
    let dump = reference("dump", &there, "");
    let rows = dump["tables"]["kv"].as_array().expect("kv rows");
    let stored: BTreeMap<&str, &str> = rows
        .iter()
        .map(|r| (r[0].as_str().expect("key"), r[1].as_str().expect("value")))
        .collect();
    for (i, v) in values.iter().enumerate() {
        assert_eq!(
            canon::dumps(&json!(v)),
            stored[format!("h{i}").as_str()],
            "value {v:e} ({:#x})",
            v.to_bits()
        );
    }
    // The sweep must reach the halfway case: shortest digits `{:e}` alone gets wrong.
    let halfway = values
        .iter()
        .filter(|v| {
            let shortest = format!("{v:e}");
            let len = shortest
                .split('e')
                .next()
                .map_or(1, |m| m.chars().filter(char::is_ascii_digit).count());
            shortest != format!("{v:.prec$e}", prec = len - 1)
        })
        .count();
    assert!(halfway >= 20, "only {halfway} halfway values in the sweep");
}

#[test]
fn canonical_json_matches_python_dumps() {
    let mut rng = Rng(0x0dd5_eed5);
    let values: Vec<Value> = (0..2000).map(|_| value(&mut rng, 0)).collect();
    let ops: Vec<Value> = values
        .iter()
        .enumerate()
        .map(|(i, v)| json!(["kv_set", format!("k{i}"), v, 1.5]))
        .collect();
    let dir = tempfile::tempdir().expect("a temp dir");
    let there = dir.path().join("python.db");
    reference("ops", &there, &serde_json::to_string(&ops).expect("ops"));
    let dump = reference("dump", &there, "");
    let rows = dump["tables"]["kv"].as_array().expect("kv rows");
    let stored: BTreeMap<&str, &str> = rows
        .iter()
        .map(|r| (r[0].as_str().expect("key"), r[1].as_str().expect("value")))
        .collect();
    for (i, v) in values.iter().enumerate() {
        let key = format!("k{i}");
        assert_eq!(canon::dumps(v), stored[key.as_str()], "value {v}");
    }
}
