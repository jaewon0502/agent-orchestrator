//! Parity of the manager loop's writes (`orch_store::work`) with the frozen Python
//! reference (`store.repo`: repos, goals, cards and holds, lineages and strikes, attempts,
//! verdicts, the merge queue).
//!
//! A seeded script of ops runs here on one new database and through the reference
//! (`tests/parity/driver.py work`) on another. Each op's answer must match, then every row
//! of both databases as the reference dumps them. The script mostly names rows that exist,
//! and now and then one that does not, a card state a compare-and-set does not expect, or
//! a dependency on a missing card, so the refusals are compared too.
//!
//! A missing `python3` or an unimportable reference fails the test: it never skips.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use orch_store::StoreError;
use orch_store::work::{
    self as w, Finish, Hold, MergeMove, NewAttempt, NewCard, NewGoal, NewVerdict,
};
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

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

const CARD_STATES: &[&str] = &[
    "waiting",
    "ready",
    "running",
    "checking",
    "red_check",
    "judging",
    "pinned",
    "queued",
    "merging",
    "merged",
    "held",
    "stopped",
    "cancelled",
];
const HOLD_KINDS: &[&str] = &["card_problem", "strikes", "blocked", "infra", "overlap"];
const OUTCOMES: &[&str] = &[
    "succeeded",
    "task_fail",
    "verifier_fail",
    "quota_exhausted",
    "transient",
    "superseded",
];
const MERGE_STATUSES: &[&str] = &[
    "queued",
    "committing",
    "merged",
    "conflict",
    "failed",
    "reverted",
];
const TEXTS: &[&str] = &["", "plain", "\u{d55c}\u{ae00} text", "quote \" \\", "a\nb"];
const PATHS: &[&str] = &[
    "src/a.py",
    "src/**",
    "tests/acceptance/test_a.py",
    "docs/*.md",
];
const TESTS: &[&str] = &[
    "tests/acceptance/test_a.py::test_one",
    "t::two",
    "t::\u{e9}",
];
const TIMES: &[f64] = &[1_765_459_200.0, 1_765_459_200.125, 0.5, 1e9];

fn strings(rng: &mut Rng, from: &[&str]) -> Vec<String> {
    (0..rng.below(3))
        .map(|_| (*rng.pick(from)).to_string())
        .collect()
}

fn opt_text(rng: &mut Rng) -> Value {
    if rng.chance(2) {
        Value::Null
    } else {
        json!(rng.pick(TEXTS))
    }
}

/// A whole card spec as `asdict(CardSpec)` makes it.
fn spec(rng: &mut Rng, slug: &str, deps: &[String], acc_card: Option<&str>) -> Value {
    let acceptance = match acc_card {
        Some(card) => {
            json!({"card": card, "paths": strings(rng, PATHS), "test_ids": strings(rng, TESTS)})
        }
        None => Value::Null,
    };
    let criteria: Vec<Value> = (0..rng.below(2))
        .map(|_| {
            json!({"runner": "pytest", "argv": ["pytest", "-q"], "expect": {
                "tests_min": rng.below(3), "failed": 0, "skipped": rng.below(2)}})
        })
        .collect();
    json!({
        "slug": slug,
        "kind": rng.pick(&["build", "test", "plan", "chore"]),
        "title": rng.pick(TEXTS),
        "instructions": rng.pick(TEXTS),
        "depends_on": deps,
        "owns_paths": strings(rng, PATHS),
        "acceptance": acceptance,
        "done_criteria": criteria,
        "size_planned": rng.pick(&["trivial", "small", "standard", "large"]),
        "effect_request": rng.pick(&["SE0", "SE1", "SE2"]),
        "untrusted_inputs": rng.chance(3),
        "timeout_min": rng.pick(&[45, 10, 90]),
        "context_files": strings(rng, PATHS),
        "milestone": opt_text(rng),
        "artifact_out_est_gb": if rng.chance(2) { Value::Null } else { json!(rng.pick(&[0.5, 2.0, 1.25])) },
        "input_refs": strings(rng, &["a", "b"]),
        "end_to_end": rng.chance(4),
    })
}

fn fingerprint(rng: &mut Rng) -> Value {
    if rng.chance(2) {
        return Value::Null;
    }
    let mut images: Vec<Value> = Vec::new();
    for _ in 0..rng.below(3) {
        images.push(json!([
            rng.pick(&["mac", "linux"]),
            rng.pick(&["img1", "img2"])
        ]));
    }
    json!({
        "spec_sha256": "ab".repeat(32),
        "base_tree": opt_text(rng),
        "policy_hash": opt_text(rng),
        "acceptance_ref": opt_text(rng),
        "r2_images": images,
    })
}

fn facts(rng: &mut Rng) -> Value {
    if rng.chance(2) {
        return Value::Null;
    }
    let mut m = Map::new();
    for _ in 0..rng.below(3) {
        m.insert(
            (*rng.pick(&["checks", "why", "\u{e9}"])).to_string(),
            json!(rng.pick(TEXTS)),
        );
    }
    Value::Object(m)
}

/// The script's world so far: ids the ops can name.
#[derive(Default)]
struct World {
    repos: Vec<String>,
    goals: Vec<String>,
    lineages: Vec<String>,
    cards: Vec<String>,
    attempts: Vec<String>,
    verdicts: Vec<(String, String, Value)>,
    merges: usize,
    lineage_count: usize,
    card_count: usize,
    attempt_count: usize,
    strike_ids: i64,
    held: Vec<String>,
}

impl World {
    /// An existing id, or now and then one that is not there.
    fn some(rng: &mut Rng, ids: &[String], missing: &str) -> String {
        if ids.is_empty() || rng.chance(12) {
            missing.to_string()
        } else {
            rng.pick(ids).clone()
        }
    }
}

#[allow(clippy::too_many_lines)]
fn script(rng: &mut Rng) -> Vec<Value> {
    let mut wd = World::default();
    let mut ops = Vec::new();
    let mut now = 1_765_459_200.0_f64;
    for _ in 0..2 {
        let id = format!("R{}", wd.repos.len() + 1);
        ops.push(json!(["insert_repo", {"id": id, "source_path": format!("/src/{id}"),
            "canonical_path": format!("/repos/{id}.git"), "default_branch": "main",
            "remote_url": opt_text(rng), "public": rng.pick(&[Value::Null, json!(true), json!(false)]),
            "now": now}]));
        wd.repos.push(id);
    }
    for i in 0..900 {
        now += 0.25;
        let repo = rng.pick(&wd.repos).clone();
        let op = match rng.below(34) {
            0 => {
                let id = format!("G{}", wd.goals.len() + 1);
                let created = if rng.chance(2) {
                    Value::Null
                } else {
                    json!(rng.pick(TIMES))
                };
                let op = json!(["insert_goal", {"id": id, "repo_id": World::some(rng, &wd.repos, "R9"),
                    "prompt": rng.pick(TEXTS), "state": rng.pick(&["needs_cards", "active"]),
                    "milestone": opt_text(rng), "allowed_effects": strings(rng, &["SE0", "SE1", "SE2"]),
                    "created_at": created, "now": now}]);
                wd.goals.push(id);
                op
            }
            1 => json!(["set_goal_state", {"goal_id": World::some(rng, &wd.goals, "G99"),
                "state": rng.pick(&["active", "done", "cancelled"]), "now": now}]),
            2 => {
                wd.lineage_count += 1;
                wd.lineages.push(format!("L{}", wd.lineage_count));
                json!(["create_lineage", {"repo_id": repo, "owns_paths": strings(rng, PATHS),
                    "test_ids": strings(rng, TESTS), "now": now}])
            }
            3 => json!(["extend_lineage", {"lineage_id": World::some(rng, &wd.lineages, "L99"),
                "owns_paths": strings(rng, PATHS), "test_ids": strings(rng, TESTS), "now": now}]),
            4 | 5 if !wd.goals.is_empty() && !wd.lineages.is_empty() => {
                let mut batch = Vec::new();
                let mut fresh: Vec<String> = Vec::new();
                for _ in 0..=rng.below(3) {
                    wd.card_count += 1;
                    let id = format!("C{:05}", wd.card_count);
                    let mut deps: Vec<String> = Vec::new();
                    if !wd.cards.is_empty() && rng.chance(2) {
                        deps.push(rng.pick(&wd.cards).clone());
                    }
                    if !fresh.is_empty() && rng.chance(3) {
                        deps.push(rng.pick(&fresh).clone());
                    }
                    if rng.chance(25) {
                        deps.push("C99999".into());
                    }
                    let acc = if rng.chance(2) && !wd.cards.is_empty() {
                        Some(rng.pick(&wd.cards).clone())
                    } else {
                        None
                    };
                    let hashes: Vec<Value> = (0..rng.below(3))
                        .map(|k| json!([format!("t/{k}.py"), "0f".repeat(32)]))
                        .collect();
                    let created = if rng.chance(2) {
                        Value::Null
                    } else {
                        json!(rng.pick(TIMES))
                    };
                    batch.push(json!({
                        "id": id, "goal_id": rng.pick(&wd.goals), "repo_id": repo,
                        "lineage_id": rng.pick(&wd.lineages),
                        "spec": spec(rng, &format!("s{}", wd.card_count), &deps, acc.as_deref()),
                        "state": rng.pick(&["waiting", "ready", "pinned"]),
                        "acceptance_ref": opt_text(rng), "acceptance_hashes": hashes,
                        "hold_reason": opt_text(rng),
                        "hold_kind": if rng.chance(3) { json!(rng.pick(HOLD_KINDS)) } else { Value::Null },
                        "created_at": created,
                    }));
                    fresh.push(id);
                }
                wd.cards.extend(fresh);
                json!(["insert_cards", {"cards": batch, "now": now}])
            }
            6 | 7 => {
                let expect = if rng.chance(2) {
                    Value::Null
                } else {
                    json!(
                        (0..=rng.below(3))
                            .map(|_| *rng.pick(CARD_STATES))
                            .collect::<Vec<_>>()
                    )
                };
                json!(["set_card_state", {"card_id": World::some(rng, &wd.cards, "C99998"),
                    "state": rng.pick(CARD_STATES), "expect": expect, "now": now}])
            }
            8 => {
                let hashes: Vec<Value> = (0..rng.below(4))
                    .map(|_| json!([rng.pick(&["z.py", "a.py", "m/x.py"]), "1e".repeat(32)]))
                    .collect();
                json!(["set_acceptance", {"card_id": World::some(rng, &wd.cards, "C99998"),
                    "ref": format!("refs/orch/acceptance/C{i}"), "hashes": hashes, "now": now}])
            }
            9 | 10 => {
                let card = World::some(rng, &wd.cards, "C99998");
                wd.held.push(card.clone());
                json!(["hold_card", {"card_id": card,
                "reason": rng.pick(TEXTS),
                "kind": if rng.chance(3) { Value::Null } else { json!(rng.pick(HOLD_KINDS)) },
                "fingerprint": fingerprint(rng), "facts": facts(rng), "now": now}])
            }
            11 => json!(["unhold_card", {"card_id": World::some(rng, &wd.cards, "C99998"),
                "to_state": if rng.chance(2) { Value::Null } else { json!(rng.pick(&["ready", "waiting"])) },
                "now": now}]),
            12 => {
                let card = if wd.held.is_empty() || rng.chance(4) {
                    World::some(rng, &wd.cards, "C99998")
                } else {
                    wd.held[wd.held.len() - 1 - rng.below(wd.held.len().min(3))].clone()
                };
                json!(["card_hold", {"card_id": card}])
            }
            13 | 14 => {
                let lid = World::some(rng, &wd.lineages, "L99");
                if wd.lineages.contains(&lid) {
                    wd.strike_ids += 1;
                }
                json!(["add_strike", {"lineage_id": lid,
                    "card_id": if wd.cards.is_empty() || rng.chance(3) { Value::Null } else { json!(rng.pick(&wd.cards)) },
                    "test_ids": strings(rng, TESTS), "attempt_id": opt_text(rng), "verdict_id": opt_text(rng),
                    "reason": opt_text(rng), "now": now}])
            }
            15 => json!([*rng.pick(&["reset_strikes", "reset_superseded", "unhold_lineage"]),
                {"lineage_id": World::some(rng, &wd.lineages, "L99"), "now": now}]),
            16 => {
                let top = wd.strike_ids.max(1);
                let ids: Vec<i64> = (0..rng.below(4))
                    .map(|_| 1 + (rng.next() % top as u64) as i64)
                    .collect();
                json!(["clear_strikes", {"lineage_id": World::some(rng, &wd.lineages, "L99"), "ids": ids, "now": now}])
            }
            17 => json!(["open_strikes", {"lineage_id": World::some(rng, &wd.lineages, "L99")}]),
            18 => {
                json!(["add_superseded", {"lineage_id": World::some(rng, &wd.lineages, "L99"), "now": now}])
            }
            19 => json!(["hold_lineage", {"lineage_id": World::some(rng, &wd.lineages, "L99"),
                "reason": rng.pick(TEXTS), "now": now}]),
            20 | 21 if !wd.cards.is_empty() && !wd.lineages.is_empty() => {
                wd.attempt_count += 1;
                let id = format!("A{}", wd.attempt_count);
                wd.attempts.push(id.clone());
                json!(["insert_attempt", {"id": id, "card_id": rng.pick(&wd.cards),
                    "lineage_id": rng.pick(&wd.lineages), "role": rng.pick(&["build", "test", "verify"]),
                    "offering_id": "claude.claude_plan.opus.high", "host_id": "mac",
                    "base_sha": "a".repeat(40), "start_tree": "b".repeat(40), "started_at": now,
                    "pgid": if rng.chance(2) { Value::Null } else { json!(4242) }}])
            }
            22 => {
                let usage = json!({"served_model": opt_text(rng), "tokens_in": rng.below(900),
                    "tokens_out": rng.below(90), "cache_read_tokens": 0, "cache_write_tokens": rng.below(5),
                    "usd_est": if rng.chance(2) { Value::Null } else { json!(0.125) }});
                json!(["finish_attempt", {"attempt_id": World::some(rng, &wd.attempts, "A99"),
                    "outcome": rng.pick(OUTCOMES), "reason": opt_text(rng),
                    "result_tree": if rng.chance(2) { Value::Null } else { json!("c".repeat(40)) },
                    "counts_as_failure": rng.chance(2), "usage": usage, "ended_at": now}])
            }
            23 => match rng.below(3) {
                0 => {
                    json!(["set_attempt_pgid", {"attempt_id": World::some(rng, &wd.attempts, "A99"), "pgid": 7}])
                }
                1 => {
                    json!(["set_attempt_content_id", {"attempt_id": World::some(rng, &wd.attempts, "A99"),
                    "content_id": rng.pick(&[Value::Null, json!(""), json!("cid1")])}])
                }
                _ => {
                    json!(["set_attempt_size", {"attempt_id": World::some(rng, &wd.attempts, "A99"),
                    "size": rng.pick(&[Value::Null, json!("small"), json!("large")])}])
                }
            },
            24 | 30 | 31 if !wd.attempts.is_empty() => {
                let card = rng.pick(&wd.cards).clone();
                let patch = (*rng.pick(&["p1", "p2"])).to_string();
                let cid = rng
                    .pick(&[Value::Null, json!(""), json!("cid1"), json!("cid2")])
                    .clone();
                wd.verdicts.push((card.clone(), patch.clone(), cid.clone()));
                let findings: Vec<Value> = (0..rng.below(3))
                    .map(|_| json!({"text": rng.pick(TEXTS), "path": opt_text(rng), "severity": opt_text(rng)}))
                    .collect();
                json!(["insert_verdict", {"card_id": card, "attempt_id": rng.pick(&wd.attempts),
                    "head_sha": "d".repeat(40), "patch_id": patch, "diff_sha256": "e".repeat(64),
                    "verifier_offering": "agy.google_plan.default.high", "served_model": opt_text(rng),
                    "diversity": rng.pick(&["cross_vendor", "same_vendor_diff_model", "same_model_fresh"]),
                    "rubric_version": "r1", "verdict": rng.pick(&["PASS", "PASS_CONDITIONAL", "FAIL", "ERROR"]),
                    "findings": findings, "repro_tests": strings(rng, TESTS),
                    "cost_usd": if rng.chance(2) { Value::Null } else { json!(0.5) },
                    "content_id": cid, "now": now}])
            }
            25 | 32 | 33 => {
                // Mostly the card, patch and content of a stored verdict, so lookups find rows.
                let (card, patch, cid) = if !wd.verdicts.is_empty() && !rng.chance(4) {
                    let (c, p, v) = rng.pick(&wd.verdicts).clone();
                    let v = if v == json!("") { Value::Null } else { v };
                    (c, p, if rng.chance(4) { json!("cid2") } else { v })
                } else {
                    (
                        World::some(rng, &wd.cards, "C99998"),
                        (*rng.pick(&["p1", "p2", "p3"])).to_string(),
                        rng.pick(&[Value::Null, json!("cid1"), json!("cid2")])
                            .clone(),
                    )
                };
                match rng.below(4) {
                    0 => json!(["find_pass", {"card_id": card, "patch_id": patch,
                        "merge_eligible": rng.chance(2), "content_id": cid}]),
                    1 => {
                        json!(["verdicts_by_patch_id", {"card_id": card, "patch_id": patch, "content_id": cid}])
                    }
                    2 => {
                        json!(["lineage_fails", {"card_id": card, "patch_id": patch, "content_id": cid}])
                    }
                    _ => json!(["latest_verdict", {"card_id": card}]),
                }
            }
            26 if !wd.cards.is_empty() => {
                wd.merges += 1;
                json!(["enqueue_merge", {"repo_id": repo, "card_id": rng.pick(&wd.cards),
                    "patch_id": rng.pick(&[Value::Null, json!("p1")]), "now": now}])
            }
            27 | 28 => {
                let mid = if wd.merges == 0 || rng.chance(12) {
                    "M99".to_string()
                } else {
                    format!("M{}", 1 + rng.below(wd.merges))
                };
                let sha = |rng: &mut Rng, c: char| -> Value {
                    match rng.below(3) {
                        0 => Value::Null,
                        1 => json!(""),
                        _ => json!(c.to_string().repeat(40)),
                    }
                };
                let cand = sha(rng, 'f');
                let old = sha(rng, '0');
                json!(["set_merge_status", {"merge_id": mid, "status": rng.pick(MERGE_STATUSES),
                    "candidate_sha": cand, "expected_old_sha": old, "reason": opt_text(rng), "now": now}])
            }
            _ => match rng.below(5) {
                0 => json!(["list_queued_merges", {"repo_id": repo}]),
                1 => {
                    json!(["get_committing", {"repo_id": if rng.chance(2) { Value::Null } else { json!(repo) }}])
                }
                2 => json!(["card_merged_at", {"card_id": World::some(rng, &wd.cards, "C99998")}]),
                3 => json!(["get_repo", {"id": World::some(rng, &wd.repos, "R9")}]),
                _ => json!(["list_repos", {}]),
            },
        };
        ops.push(op);
    }
    ops
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("an array")
        .iter()
        .map(|s| s.as_str().expect("a string").to_string())
        .collect()
}

fn pairs(v: &Value) -> Vec<(String, String)> {
    v.as_array()
        .expect("an array")
        .iter()
        .map(|p| {
            (
                p[0].as_str().expect("path").to_string(),
                p[1].as_str().expect("hash").to_string(),
            )
        })
        .collect()
}

fn ids<T>(rows: Vec<T>, id: impl Fn(&T) -> &str) -> Value {
    Value::Array(rows.iter().map(|r| json!(id(r))).collect())
}

/// Run one op here, in its own transaction, as the reference's `with conn:` does.
#[allow(clippy::too_many_lines)]
fn run(conn: &mut orch_store::Connection, name: &str, a: &Value) -> Value {
    let s = |k: &str| a[k].as_str().expect("a string field").to_string();
    let o = |k: &str| a[k].as_str().map(str::to_string);
    let f = |k: &str| a[k].as_f64().expect("a number field");
    let now = a["now"].as_f64().unwrap_or(0.0);
    let res: Result<Value, StoreError> = orch_store::write(conn, |tx| {
        Ok(match name {
            "insert_repo" => {
                w::insert_repo(
                    tx,
                    &w::RepoRow {
                        id: s("id"),
                        source_path: s("source_path"),
                        canonical_path: s("canonical_path"),
                        default_branch: s("default_branch"),
                        remote_url: o("remote_url"),
                        public: a["public"].as_bool(),
                    },
                    now,
                )?;
                Value::Null
            }
            "get_repo" => serde_json::to_value(w::get_repo(tx, &s("id"))?).expect("json"),
            "list_repos" => ids(w::list_repos(tx)?, |r| &r.id),
            "insert_goal" => {
                let effects = strs(&a["allowed_effects"]);
                w::insert_goal(
                    tx,
                    &NewGoal {
                        id: &s("id"),
                        repo_id: &s("repo_id"),
                        prompt: &s("prompt"),
                        state: &s("state"),
                        milestone: o("milestone").as_deref(),
                        allowed_effects: &effects,
                        created_at: a["created_at"].as_f64(),
                    },
                    now,
                )?;
                Value::Null
            }
            "set_goal_state" => {
                w::set_goal_state(tx, &s("goal_id"), &s("state"), now)?;
                Value::Null
            }
            "create_lineage" => json!(w::create_lineage(
                tx,
                &s("repo_id"),
                &strs(&a["owns_paths"]),
                &strs(&a["test_ids"]),
                now
            )?),
            "insert_lineage" => {
                w::insert_lineage(
                    tx,
                    &s("lineage_id"),
                    &s("repo_id"),
                    &strs(&a["owns_paths"]),
                    &strs(&a["test_ids"]),
                    now,
                )?;
                Value::Null
            }
            "extend_lineage" => serde_json::to_value(w::extend_lineage(
                tx,
                &s("lineage_id"),
                &strs(&a["owns_paths"]),
                &strs(&a["test_ids"]),
                now,
            )?)
            .expect("json"),
            "insert_cards" => {
                let raw = a["cards"].as_array().expect("cards");
                let owned: Vec<_> = raw
                    .iter()
                    .map(|c| {
                        let t = |k: &str| c[k].as_str().map(str::to_string);
                        (
                            t("id").expect("id"),
                            t("goal_id").expect("goal"),
                            t("repo_id").expect("repo"),
                            t("lineage_id").expect("lineage"),
                            c["spec"]["slug"].as_str().expect("slug").to_string(),
                            c["spec"]["kind"].as_str().expect("kind").to_string(),
                            strs(&c["spec"]["depends_on"]),
                            t("state").expect("state"),
                            t("acceptance_ref"),
                            pairs(&c["acceptance_hashes"]),
                            t("hold_reason"),
                            t("hold_kind"),
                        )
                    })
                    .collect();
                let cards: Vec<NewCard<'_>> = owned
                    .iter()
                    .zip(raw)
                    .map(|(x, c)| NewCard {
                        id: &x.0,
                        goal_id: &x.1,
                        repo_id: &x.2,
                        lineage_id: &x.3,
                        slug: &x.4,
                        kind: &x.5,
                        spec: &c["spec"],
                        depends_on: &x.6,
                        state: &x.7,
                        acceptance_ref: x.8.as_deref(),
                        acceptance_hashes: &x.9,
                        hold_reason: x.10.as_deref(),
                        hold_kind: x.11.as_deref(),
                        created_at: c["created_at"].as_f64(),
                    })
                    .collect();
                w::insert_cards(tx, &cards, now)?;
                Value::Null
            }
            "set_card_state" => {
                let exp: Option<Vec<String>> = a["expect"].as_array().map(|_| strs(&a["expect"]));
                let exp_ref: Option<Vec<&str>> =
                    exp.as_ref().map(|v| v.iter().map(String::as_str).collect());
                json!(w::set_card_state(
                    tx,
                    &s("card_id"),
                    &s("state"),
                    exp_ref.as_deref(),
                    now
                )?)
            }
            "set_acceptance" => {
                w::set_acceptance(tx, &s("card_id"), &s("ref"), &pairs(&a["hashes"]), now)?;
                Value::Null
            }
            "hold_card" => {
                let kind = o("kind");
                let fp = w::HoldFingerprint::from_value(&a["fingerprint"]);
                let hold = Hold {
                    kind: kind.as_deref(),
                    fingerprint: fp.as_ref(),
                    facts: Some(&a["facts"]).filter(|v| !v.is_null()),
                };
                json!(w::hold_card(tx, &s("card_id"), &s("reason"), &hold, now)?)
            }
            "unhold_card" => json!(w::unhold_card(
                tx,
                &s("card_id"),
                o("to_state").as_deref(),
                now
            )?),
            "card_hold" => match orch_store::read::card_hold(tx, &s("card_id"))? {
                None => Value::Null,
                Some(h) => json!({"kind": h.kind, "reason": h.reason,
                    "fingerprint": h.fingerprint, "facts": h.facts}),
            },
            "add_strike" => {
                let tests = strs(&a["test_ids"]);
                json!(w::add_strike(
                    tx,
                    &s("lineage_id"),
                    &w::Strike {
                        card_id: o("card_id").as_deref(),
                        test_ids: &tests,
                        attempt_id: o("attempt_id").as_deref(),
                        verdict_id: o("verdict_id").as_deref(),
                        reason: o("reason").as_deref(),
                    },
                    now
                )?)
            }
            "reset_strikes" => {
                w::reset_strikes(tx, &s("lineage_id"), now)?;
                Value::Null
            }
            "clear_strikes" => {
                let ids: Vec<i64> = a["ids"]
                    .as_array()
                    .expect("ids")
                    .iter()
                    .map(|v| v.as_i64().expect("an id"))
                    .collect();
                json!(w::clear_strikes(tx, &s("lineage_id"), &ids, now)?)
            }
            "open_strikes" => {
                serde_json::to_value(w::open_strikes(tx, &s("lineage_id"))?).expect("json")
            }
            "add_superseded" => json!(w::add_superseded(tx, &s("lineage_id"), now)?),
            "reset_superseded" => {
                w::reset_superseded(tx, &s("lineage_id"), now)?;
                Value::Null
            }
            "hold_lineage" => {
                w::hold_lineage(tx, &s("lineage_id"), &s("reason"), now)?;
                Value::Null
            }
            "unhold_lineage" => {
                w::unhold_lineage(tx, &s("lineage_id"), now)?;
                Value::Null
            }
            "insert_attempt" => {
                w::insert_attempt(
                    tx,
                    &NewAttempt {
                        id: &s("id"),
                        card_id: &s("card_id"),
                        lineage_id: &s("lineage_id"),
                        role: &s("role"),
                        offering_id: &s("offering_id"),
                        host_id: &s("host_id"),
                        base_sha: &s("base_sha"),
                        start_tree: &s("start_tree"),
                        started_at: f("started_at"),
                        pgid: a["pgid"].as_i64(),
                    },
                )?;
                Value::Null
            }
            "set_attempt_pgid" => {
                w::set_attempt_pgid(tx, &s("attempt_id"), a["pgid"].as_i64().expect("pgid"))?;
                Value::Null
            }
            "finish_attempt" => {
                let u = &a["usage"];
                let served = u["served_model"].as_str().map(str::to_string);
                let n = |k: &str| u[k].as_i64().expect("a count");
                json!(w::finish_attempt(
                    tx,
                    &s("attempt_id"),
                    &Finish {
                        outcome: &s("outcome"),
                        reason: o("reason").as_deref(),
                        result_tree: o("result_tree").as_deref(),
                        counts_as_failure: a["counts_as_failure"].as_bool().expect("bool"),
                        usage: (!u.is_null()).then(|| w::Usage {
                            served_model: served.as_deref(),
                            tokens_in: n("tokens_in"),
                            tokens_out: n("tokens_out"),
                            cache_read_tokens: n("cache_read_tokens"),
                            cache_write_tokens: n("cache_write_tokens"),
                            usd_est: u["usd_est"].as_f64(),
                        }),
                        ended_at: f("ended_at"),
                    }
                )?)
            }
            "set_attempt_content_id" => {
                w::set_attempt_content_id(tx, &s("attempt_id"), o("content_id").as_deref())?;
                Value::Null
            }
            "set_attempt_size" => {
                w::set_attempt_size(tx, &s("attempt_id"), o("size").as_deref())?;
                Value::Null
            }
            "insert_verdict" => {
                let findings = a["findings"].as_array().expect("findings").clone();
                let repro = strs(&a["repro_tests"]);
                json!(w::insert_verdict(
                    tx,
                    &NewVerdict {
                        card_id: &s("card_id"),
                        attempt_id: &s("attempt_id"),
                        head_sha: &s("head_sha"),
                        patch_id: &s("patch_id"),
                        diff_sha256: &s("diff_sha256"),
                        verifier_offering: &s("verifier_offering"),
                        served_model: o("served_model").as_deref(),
                        diversity: &s("diversity"),
                        rubric_version: &s("rubric_version"),
                        verdict: &s("verdict"),
                        findings: &findings,
                        repro_tests: &repro,
                        cost_usd: a["cost_usd"].as_f64(),
                        content_id: o("content_id").as_deref(),
                    },
                    now
                )?)
            }
            "find_pass" => match w::find_pass_by_patch_id(
                tx,
                &s("card_id"),
                &s("patch_id"),
                a["merge_eligible"].as_bool().expect("bool"),
                o("content_id").as_deref(),
            )? {
                None => Value::Null,
                Some(v) => json!(v.id),
            },
            "verdicts_by_patch_id" => ids(
                w::verdicts_by_patch_id(
                    tx,
                    &s("card_id"),
                    &s("patch_id"),
                    o("content_id").as_deref(),
                )?,
                |v| &v.id,
            ),
            "lineage_fails" => ids(
                w::lineage_fails_by_patch_id(
                    tx,
                    &s("card_id"),
                    &s("patch_id"),
                    o("content_id").as_deref(),
                )?,
                |v| &v.id,
            ),
            "latest_verdict" => match w::latest_verdict_for_card(tx, &s("card_id"))? {
                None => Value::Null,
                Some(v) => json!(v.id),
            },
            "enqueue_merge" => json!(w::enqueue_merge(
                tx,
                &s("repo_id"),
                &s("card_id"),
                o("patch_id").as_deref(),
                now
            )?),
            "set_merge_status" => {
                let (cand, old, reason) = (o("candidate_sha"), o("expected_old_sha"), o("reason"));
                serde_json::to_value(w::set_merge_status(
                    tx,
                    &s("merge_id"),
                    &MergeMove {
                        status: &s("status"),
                        candidate_sha: cand.as_deref(),
                        expected_old_sha: old.as_deref(),
                        reason: reason.as_deref(),
                        no_commit: false,
                    },
                    now,
                )?)
                .expect("json")
            }
            "list_queued_merges" => ids(w::list_queued_merges(tx, &s("repo_id"))?, |m| &m.id),
            "get_committing" => ids(w::get_committing(tx, o("repo_id").as_deref())?, |m| &m.id),
            "card_merged_at" => json!(w::card_merged_at(tx, &s("card_id"))?),
            other => panic!("unknown op {other}"),
        })
    });
    match res {
        Ok(v) => v,
        Err(StoreError::NotFound { .. }) => json!("not_found"),
        Err(StoreError::Invalid(_)) => json!("invalid"),
        Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(e, _)))
            if e.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            json!("integrity")
        }
        Err(e) => panic!("op {name} {a} failed: {e}"),
    }
}

/// Run `ops` here and through the reference, on two new databases, and require the same
/// answer to every op and the same rows in every table. Returns the answers.
fn compare(ops: &[Value]) -> Vec<Value> {
    let dir = tempfile::tempdir().expect("a temp dir");
    let here = dir.path().join("rust.db");
    let there = dir.path().join("python.db");

    let mut conn = orch_store::open(&here).expect("open");
    orch_store::migrate_to(&mut conn, 3).expect("migrate to V3 for reference parity");
    let got: Vec<Value> = ops
        .iter()
        .map(|op| {
            let op = op.as_array().expect("an op");
            run(&mut conn, op[0].as_str().expect("a name"), &op[1])
        })
        .collect();
    drop(conn);

    let want = reference("work", &there, &serde_json::to_string(ops).expect("ops"));
    let want = want.as_array().expect("results");
    assert_eq!(got.len(), want.len());
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        assert_eq!(g, w, "op {i} {}", ops[i]);
    }

    let a = reference("dump", &here, "");
    let b = reference("dump", &there, "");
    for table in [
        "repos",
        "goals",
        "cards",
        "card_deps",
        "lineages",
        "lineage_strikes",
        "attempts",
        "verdicts",
        "merges",
        "id_counters",
    ] {
        let (ra, rb) = (&a["tables"][table], &b["tables"][table]);
        if ra == rb {
            continue;
        }
        // Name the first cell that differs, not two pages of rows.
        for (x, y) in ra
            .as_array()
            .into_iter()
            .flatten()
            .zip(rb.as_array().into_iter().flatten())
        {
            let cells = x
                .as_array()
                .into_iter()
                .flatten()
                .zip(y.as_array().into_iter().flatten());
            for (k, (cx, cy)) in cells.enumerate() {
                assert_eq!(cx, cy, "table {table} column {k} row {}", x[0]);
            }
        }
        assert_eq!(ra, rb, "table {table}");
    }
    assert_eq!(a, b, "the whole databases");
    got
}

fn count(got: &[Value], ops: &[Value], op: &str, hit: impl Fn(&Value) -> bool) -> usize {
    got.iter()
        .zip(ops)
        .filter(|(r, o)| o[0] == op && hit(r))
        .count()
}

#[test]
fn loop_writes_match_the_reference() {
    let (mut held, mut passes, mut refusals) = (0, 0, std::collections::BTreeSet::new());
    for seed in [0x5eed_2026_1213, 0x0c0f_fee0, 0x1234_5678_9abc, 0xdead_beef] {
        let ops = script(&mut Rng(seed));
        let got = compare(&ops);
        held += count(&got, &ops, "card_hold", |r| !r.is_null());
        passes += count(&got, &ops, "find_pass", |r| !r.is_null());
        for r in &got {
            if let Some(t @ ("not_found" | "invalid" | "integrity")) = r.as_str() {
                refusals.insert(t.to_string());
            }
        }
    }
    assert_eq!(
        refusals.len(),
        3,
        "the scripts should hit every refusal: {refusals:?}"
    );
    assert!(held > 10, "the scripts should read some holds ({held})");
    assert!(passes > 3, "the scripts should find some passes ({passes})");
}

/// The rules of a PASS lookup, each once: a fresh same-model PASS serves a recheck but not
/// a merge; a FAIL of the same change anywhere in the lineage wins over any PASS; a content
/// id narrows the lookup to the same patch content.
#[test]
fn pass_lookup_rules_match_the_reference() {
    let now = 1_765_459_200.0;
    let card = |id: &str| {
        let mut rng = Rng(7);
        json!({"id": id, "goal_id": "G1", "repo_id": "R1", "lineage_id": "L1",
            "spec": spec(&mut rng, id, &[], None), "state": "ready", "acceptance_ref": null,
            "acceptance_hashes": [], "hold_reason": null, "hold_kind": null, "created_at": null})
    };
    let attempt = |id: &str, card: &str| {
        json!(["insert_attempt", {"id": id, "card_id": card, "lineage_id": "L1", "role": "build",
            "offering_id": "o", "host_id": "mac", "base_sha": "a".repeat(40),
            "start_tree": "b".repeat(40), "started_at": now, "pgid": null}])
    };
    let verdict = |card: &str, att: &str, v: &str, diversity: &str, cid: Value| {
        json!(["insert_verdict", {"card_id": card, "attempt_id": att, "head_sha": "d".repeat(40),
            "patch_id": "p1", "diff_sha256": "e".repeat(64), "verifier_offering": "v",
            "served_model": null, "diversity": diversity, "rubric_version": "r1", "verdict": v,
            "findings": [], "repro_tests": [], "cost_usd": null, "content_id": cid, "now": now}])
    };
    let find = |card: &str, eligible: bool, cid: Value| {
        json!(["find_pass", {"card_id": card, "patch_id": "p1", "merge_eligible": eligible,
            "content_id": cid}])
    };
    let ops = vec![
        json!(["insert_repo", {"id": "R1", "source_path": "/s", "canonical_path": "/c",
            "default_branch": "main", "remote_url": null, "public": null, "now": now}]),
        json!(["insert_goal", {"id": "G1", "repo_id": "R1", "prompt": "p", "state": "active",
            "milestone": null, "allowed_effects": [], "created_at": null, "now": now}]),
        json!(["create_lineage", {"repo_id": "R1", "owns_paths": [], "test_ids": [], "now": now}]),
        json!(["insert_lineage", {"lineage_id": "L7", "repo_id": "R1", "owns_paths": ["a/**"],
            "test_ids": ["t::x"], "now": now}]),
        json!(["insert_lineage", {"lineage_id": "L7", "repo_id": "R1", "owns_paths": [],
            "test_ids": [], "now": now}]),
        json!(["insert_lineage", {"lineage_id": "L0", "repo_id": "R1", "owns_paths": [],
            "test_ids": [], "now": now}]),
        json!(["insert_lineage", {"lineage_id": "L08", "repo_id": "R1", "owns_paths": [],
            "test_ids": [], "now": now}]),
        json!(["insert_cards", {"cards": [card("C1"), card("C2")], "now": now}]),
        attempt("A1", "C1"),
        attempt("A2", "C2"),
        verdict("C1", "A1", "PASS", "same_model_fresh", json!("cid1")),
        find("C1", true, Value::Null),
        find("C1", false, Value::Null),
        find("C1", false, json!("cid1")),
        find("C1", false, json!("cid2")),
        verdict("C1", "A1", "PASS", "cross_vendor", json!("cid1")),
        find("C1", true, json!("cid1")),
        verdict("C2", "A2", "FAIL", "cross_vendor", json!("cid2")),
        find("C1", true, json!("cid1")),
        find("C1", true, Value::Null),
        json!(["lineage_fails", {"card_id": "C1", "patch_id": "p1", "content_id": null}]),
        json!(["verdicts_by_patch_id", {"card_id": "C1", "patch_id": "p1", "content_id": "cid1"}]),
        json!(["latest_verdict", {"card_id": "C1"}]),
    ];
    let got = compare(&ops);
    let finds: Vec<&Value> = got
        .iter()
        .zip(&ops)
        .filter(|(_, o)| o[0] == "find_pass")
        .map(|(r, _)| r)
        .collect();
    // The fresh same-model PASS: not for a merge, yes for a recheck, only for its content.
    assert!(finds[0].is_null() && !finds[1].is_null() && !finds[2].is_null() && finds[3].is_null());
    assert!(!finds[4].is_null(), "a cross-vendor PASS serves a merge");
}

/// Intended departures from the reference, each run through both stores: the id, why, the
/// last op, the `attempts` cells of row A1 where the results differ, and the Rust and the
/// reference value. With those cells set to the Rust value, the databases must match.
#[test]
fn intended_departures_from_the_reference() {
    let now = 1_765_459_200.0;
    let usage = [
        "tokens_in",
        "tokens_out",
        "cache_read_tokens",
        "cache_write_tokens",
    ];
    let departures = [(
        "GA-1",
        "an attempt that ended unmeasured keeps NULL usage, so the slop report counts it",
        json!(["finish_attempt", {"attempt_id": "A1", "outcome": "transient", "reason": null,
            "result_tree": null, "counts_as_failure": false, "usage": null, "ended_at": now}]),
        &usage,
        None::<i64>,
        Some(0_i64),
    )];
    for (id, why, last, cells, ours, theirs) in departures {
        let mut rng = Rng(7);
        let ops = vec![
            json!(["insert_repo", {"id": "R1", "source_path": "/s", "canonical_path": "/c",
                "default_branch": "main", "remote_url": null, "public": null, "now": now}]),
            json!(["insert_goal", {"id": "G1", "repo_id": "R1", "prompt": "p", "state": "active",
                "milestone": null, "allowed_effects": [], "created_at": null, "now": now}]),
            json!(["create_lineage", {"repo_id": "R1", "owns_paths": [], "test_ids": [], "now": now}]),
            json!(["insert_cards", {"cards": [{"id": "C1", "goal_id": "G1", "repo_id": "R1",
                "lineage_id": "L1", "spec": spec(&mut rng, "C1", &[], None), "state": "running",
                "acceptance_ref": null, "acceptance_hashes": [], "hold_reason": null,
                "hold_kind": null, "created_at": null}], "now": now}]),
            json!(["insert_attempt", {"id": "A1", "card_id": "C1", "lineage_id": "L1",
                "role": "build", "offering_id": "o", "host_id": "mac", "base_sha": "a".repeat(40),
                "start_tree": "b".repeat(40), "started_at": now, "pgid": null}]),
            last,
        ];
        let dir = tempfile::tempdir().expect("a temp dir");
        let (here, there) = (dir.path().join("rust.db"), dir.path().join("python.db"));
        let mut conn = orch_store::open(&here).expect("open");
        orch_store::migrate_to(&mut conn, 3).expect("migrate to V3 for reference parity");
        let got: Vec<Value> = ops
            .iter()
            .map(|op| run(&mut conn, op[0].as_str().expect("a name"), &op[1]))
            .collect();
        let want = reference("work", &there, &serde_json::to_string(&ops).expect("ops"));
        assert_eq!(json!(got), want, "{id}: the op results");
        let theirs_db = orch_store::Connection::open(&there).expect("open the reference db");
        for cell in cells {
            let read = |db: &orch_store::Connection| -> Option<i64> {
                db.query_row(
                    &format!("SELECT {cell} FROM attempts WHERE id = 'A1'"),
                    [],
                    |r| r.get(0),
                )
                .expect("the attempt row")
            };
            assert_eq!(read(&conn), ours, "{id} ({why}): Rust {cell}");
            assert_eq!(read(&theirs_db), theirs, "{id}: reference {cell}");
            theirs_db
                .execute(
                    &format!("UPDATE attempts SET {cell} = ?1 WHERE id = 'A1'"),
                    [ours],
                )
                .expect("set the Rust value");
        }
        drop((conn, theirs_db));
        assert_eq!(
            reference("dump", &here, ""),
            reference("dump", &there, ""),
            "{id}: every other cell"
        );
    }
}
