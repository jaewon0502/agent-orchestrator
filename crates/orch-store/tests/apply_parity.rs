//! Parity of what `orch policy apply` records (`orch_store::policy`) with the frozen Python
//! reference (`store.repo.insert_policy_snapshot`, `upsert_offerings`, `upsert_hosts`).
//!
//! The test makes a seeded list of applies, offerings disabled between them, runs it here on
//! one new database and through the reference (`tests/parity/driver.py apply`) on another,
//! and compares each op's result and then every row of both databases as the reference dumps
//! them. The applies take offerings back, change them in place and leave them out, empty
//! lists included, and disable offerings no apply has made; host entries and bundle texts carry the JSON shapes canonical JSON has to
//! get right.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use orch_store::policy::{self as p, Host};
use orch_store::routes::Offering;
use serde_json::{Value, json};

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

const IDS: &[&str] = &[
    "claude.claude_plan.opus.none",
    "claude.claude_plan.opus.max",
    "agy.google_plan.gpro.none",
    "agy.google_plan.copus.high",
    "codex.codex_chatgpt.writer.high",
    "codex.codex_chatgpt.writer.none",
];
const MODELS: &[&str] = &[
    "claude-opus-5-5",
    "gemini-3-pro",
    "모델",
    "test-model",
    "a\"b\\c",
];
const TEXTS: &[&str] = &[
    "",
    "[memory]\nmode = \"max\"\n",
    "# 정책 \u{1f600}\n",
    "tab\there\r\nquote \" backslash \\ nul \u{0} del \u{7f}\n",
    "\u{2028}\u{2029}\u{feff}",
];
const HOSTS: &[&str] = &["mac", "local", "vm1", "dr"];

fn offering(rng: &mut Rng, id: &str) -> Value {
    let effort = id.rsplit('.').next().filter(|e| *e != "none");
    json!({
        "id": id,
        "harness": id.split('.').next(),
        "route": id.split('.').nth(1),
        "model_alias": id.split('.').nth(2),
        "model": rng.pick(MODELS),
        "effort": effort,
        "model_vendor": rng.pick(&["anthropic", "google", "openai"]),
        "limit_owner": rng.pick(&["anthropic:subscription", "google:subscription"]),
    })
}

fn host_config(rng: &mut Rng, id: &str) -> Value {
    let kind = if id == "mac" {
        "mac"
    } else {
        *rng.pick(&["docker_local", "vm", "ssh"])
    };
    json!({
        "id": id,
        "kind": kind,
        "enabled": rng.below(2) == 0,
        "memory_gib_hint": rng.pick(&[json!(null), json!(8.0), json!(0.5), json!(1e-7), json!(1e22)]),
        "r2_image": rng.pick(&[json!(null), json!("checks:latest"), json!("이미지")]),
        "usd_per_hour": rng.pick(&[json!(null), json!(0.1), json!(2.0)]),
        "spot": rng.below(2) == 0,
        "agy_worker_users": rng.pick(&[json!([]), json!(["w1", "w2"])]),
        "parent": rng.pick(&[json!(null), json!("mac")]),
    })
}

/// Some of `pool`, in a shuffled order.
fn some<'a>(rng: &mut Rng, pool: &[&'a str]) -> Vec<&'a str> {
    let mut out: Vec<&str> = pool.iter().copied().filter(|_| rng.below(3) > 0).collect();
    for i in (1..out.len()).rev() {
        out.swap(i, rng.below(i + 1));
    }
    out
}

fn script(rng: &mut Rng) -> Vec<Value> {
    let mut out = Vec::new();
    let mut now = 1_765_000_000.25;
    for i in 0..40 {
        now += 1.5;
        if i == 25 {
            // An apply whose config lists no offerings and no hosts leaves every row out.
            out.push(json!(["offerings", [], now]));
            out.push(json!(["hosts", [], now]));
        }
        match rng.below(5) {
            0 => {
                let mut files = BTreeMap::new();
                for name in ["policy.toml", "routes.toml", "rubrics/기준.md"] {
                    if rng.below(4) > 0 {
                        files.insert(name, *rng.pick(TEXTS));
                    }
                }
                out.push(json!([
                    "snapshot",
                    format!("{:016x}", rng.next()),
                    files,
                    now
                ]));
            }
            1 | 2 => {
                let items: Vec<Value> = some(rng, IDS)
                    .into_iter()
                    .map(|id| offering(rng, id))
                    .collect();
                out.push(json!(["offerings", items, now]));
            }
            3 => {
                let items: Vec<Value> = some(rng, HOSTS)
                    .into_iter()
                    .map(|id| json!([id, host_config(rng, id)]))
                    .collect();
                out.push(json!(["hosts", items, now]));
            }
            _ => out.push(json!([
                "disable",
                rng.pick(IDS),
                rng.pick(&["harness_drift", "사람이 끔"]),
                now
            ])),
        }
    }
    // A fixed end, so the last rows hold each state: an offering kept disabled through an
    // apply (t1), one the last apply left out (t2) and one it added (t3).
    let [t1, t2, t3] = ["t1", "t2", "t3"].map(|m| format!("claude.claude_plan.{m}.none"));
    let (o1, o2) = (offering(rng, &t1), offering(rng, &t2));
    out.push(json!(["offerings", [o1, o2], now + 1.0]));
    out.push(json!(["disable", t1, "harness_drift", now + 2.0]));
    let (o1, o3) = (offering(rng, &t1), offering(rng, &t3));
    out.push(json!(["offerings", [o1, o3], now + 3.0]));
    out
}

fn s(v: &Value) -> &str {
    v.as_str().expect("a string")
}

fn run(conn: &mut orch_store::Connection, op: &[Value]) -> Value {
    let now = op.last().and_then(Value::as_f64).expect("a time");
    orch_store::write(conn, |tx| match s(&op[0]) {
        "snapshot" => {
            let files: BTreeMap<String, String> =
                serde_json::from_value(op[2].clone()).expect("files");
            Ok(json!(p::insert_policy_snapshot(tx, s(&op[1]), &files, now)?))
        }
        "offerings" => {
            let items = op[1].as_array().expect("offerings");
            let offerings: Vec<Offering<'_>> = items
                .iter()
                .map(|o| Offering {
                    id: s(&o["id"]),
                    harness: s(&o["harness"]),
                    route: s(&o["route"]),
                    model_alias: s(&o["model_alias"]),
                    model: s(&o["model"]),
                    effort: o["effort"].as_str(),
                    model_vendor: s(&o["model_vendor"]),
                    limit_owner: s(&o["limit_owner"]),
                })
                .collect();
            p::upsert_offerings(tx, &offerings, now)?;
            Ok(Value::Null)
        }
        "hosts" => {
            let items = op[1].as_array().expect("hosts");
            let hosts: Vec<Host<'_>> = items
                .iter()
                .map(|pair| Host {
                    id: s(&pair[0]),
                    kind: s(&pair[1]["kind"]),
                    enabled: pair[1]["enabled"].as_bool().expect("a flag"),
                    config: &pair[1],
                })
                .collect();
            p::upsert_hosts(tx, &hosts, now)?;
            Ok(Value::Null)
        }
        // The reference's `disable_offering`, between applies.
        "disable" => {
            let n = tx.execute(
                "UPDATE offerings SET disabled = 1, disabled_reason = ?, updated_at = ? WHERE id = ?",
                (s(&op[2]), now, s(&op[1])),
            )?;
            Ok(if n == 0 { json!("not_found") } else { Value::Null })
        }
        other => panic!("unknown op {other}"),
    })
    .expect("the op runs")
}

#[test]
fn applies_record_what_the_reference_records() {
    let mut rng = Rng(0x00ab_17c0_2026_1217);
    let ops = script(&mut rng);
    for (op, least) in [
        ("snapshot", 5),
        ("offerings", 10),
        ("hosts", 5),
        ("disable", 5),
    ] {
        let n = ops.iter().filter(|o| o[0] == op).count();
        assert!(n >= least, "only {n} {op} ops");
    }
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

    let want = reference("apply", &there, &serde_json::to_string(&ops).expect("ops"));
    assert_eq!(Value::Array(got.clone()), want, "each op's result");
    let disables = |hit: bool| {
        ops.iter()
            .zip(&got)
            .any(|(op, r)| op[0] == "disable" && r.is_null() == hit)
    };
    assert!(
        disables(true) && disables(false),
        "disables that hit and miss"
    );
    let a = reference("dump", &here, "");
    let b = reference("dump", &there, "");
    for table in ["policy_snapshots", "offerings", "hosts"] {
        assert_eq!(a["tables"][table], b["tables"][table], "table {table}");
        assert!(
            a["tables"][table]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "{table} has rows"
        );
    }
    assert_eq!(a, b, "the whole databases");
    // offerings columns: id (0) ... in_config (8), disabled (9).
    let state = |m: &str| {
        let id = format!("claude.claude_plan.{m}.none");
        a["tables"]["offerings"]
            .as_array()
            .expect("rows")
            .iter()
            .find(|r| r[0] == json!(id))
            .map(|r| (r[8].clone(), r[9].clone()))
    };
    assert_eq!(state("t1"), Some((json!(1), json!(1))), "kept disabled");
    assert_eq!(state("t2"), Some((json!(0), json!(0))), "left out");
    assert_eq!(state("t3"), Some((json!(1), json!(0))), "added");
}
