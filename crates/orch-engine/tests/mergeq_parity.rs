//! Parity with the frozen Python reference for the merge queue's pure decisions
//! (`orch.mergeq`): sensitive paths, PASS reuse, predicted conflicts, queue order and the
//! gates on merging.
//!
//! `tests/parity/mergeq_driver.py` builds seeded inputs and prints the reference's answers;
//! this test rebuilds each input, runs the engine and compares. Korean reasons are rendered
//! here, never by the engine (R5).
//!
//! Needs python3 3.12 or newer on PATH; the test fails rather than skips without one.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::mergeq::{
    self as mq, Candidate, GateWhy, NotEndToEnd, PassSeen, QueuedMerge, Reuse, ReuseRefused,
    ReuseWhy, VerdictLookup,
};
use orch_engine::model::{Card, CardSpec, CardState, parse_kind};
use orch_engine::sizing::Size;
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let driver = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/parity/mergeq_driver.py");
    let out = Command::new("python3")
        .arg("-I")
        .arg(&driver)
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity tests");
    assert!(
        out.status.success(),
        "mergeq_driver.py failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("driver prints JSON")
});

fn s(v: &Value) -> &str {
    v.as_str().expect("string")
}

fn arr(v: &Value) -> &Vec<Value> {
    v.as_array().expect("array")
}

fn strings(v: &Value) -> Vec<String> {
    arr(v).iter().map(|x| s(x).to_owned()).collect()
}

fn opt(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

/// `[id, goal, kind, end_to_end, state, acceptance_ref, depends_on]`.
fn card_from(v: &Value) -> Card {
    let mut spec = CardSpec::new("s", parse_kind(s(&v[2])).expect("kind"), "t", "i");
    spec.end_to_end = v[3].as_bool().unwrap();
    spec.depends_on = strings(&v[6]);
    let state: CardState = serde_json::from_value(v[4].clone()).expect("card state");
    let mut card = Card::new(s(&v[0]), s(&v[1]), "R1", "L1", spec, state);
    card.acceptance_ref = opt(&v[5]);
    card
}

// ---------------------------------------------------------------------------
// Korean, as the reference words it

fn paths_ko(paths: &[String]) -> String {
    let shown = paths
        .iter()
        .take(mq::REASON_PATHS_MAX)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let more = paths.len().saturating_sub(mq::REASON_PATHS_MAX);
    if more > 0 {
        format!("{shown} 외 {more}개")
    } else {
        shown
    }
}

fn reuse_ko(why: &ReuseWhy) -> String {
    match why {
        ReuseWhy::AlreadyInMain => "main에 이미 같은 내용이 있어 합칠 변경이 없습니다".into(),
        ReuseWhy::Failed(id) => format!("이 변경은 {id}에서 FAIL 판정을 받아 병합할 수 없습니다"),
        ReuseWhy::ChecksOnly => "종단 수락 테스트는 결정적 검사만 다시 통과하면 됩니다".into(),
        ReuseWhy::ChangeDiffers => "후보 변경이 판정받은 변경과 달라 다시 판정받습니다".into(),
        ReuseWhy::OtherMain => "판정받은 main이 달라 후보로 다시 판정받습니다".into(),
        ReuseWhy::Context(p) => {
            format!(
                "main이 이 카드의 참고 파일을 바꿔 다시 판정받습니다: {}",
                paths_ko(p)
            )
        }
        ReuseWhy::Sensitive(p) => {
            format!("main이 민감 경로를 바꿔 다시 판정받습니다: {}", paths_ko(p))
        }
        ReuseWhy::Reused(id) => format!("같은 변경의 PASS 판정({id})을 다시 씁니다"),
    }
}

fn gate_ko(why: &GateWhy) -> String {
    match why {
        GateWhy::NotPinned => "종단 수락 테스트가 아직 고정되지 않았습니다".into(),
        GateWhy::Waiting(ids) => format!(
            "아직 병합되지 않은 카드가 있어 종단 수락 테스트를 기다립니다: {}",
            paths_ko(ids)
        ),
        GateWhy::Ready => {
            "목표의 카드가 모두 병합되어 종단 수락 테스트를 병합할 수 있습니다".into()
        }
    }
}

// ---------------------------------------------------------------------------

#[test]
fn constants_match_python() {
    let c = &REFERENCE["constants"];
    assert_eq!(c["reason_paths_max"], json!(mq::REASON_PATHS_MAX));
    assert_eq!(strings(&c["sensitive_words"]), mq::SENSITIVE_WORDS);
}

#[test]
fn sensitive_paths_match_python() {
    let cases = arr(&REFERENCE["sensitive"]);
    let mut seen = HashSet::new();
    for case in cases {
        let acc = strings(&case["acc"]);
        let got = mq::sensitive_reason(s(&case["path"]), &acc);
        assert_eq!(got, case["reason"].as_str(), "{case}");
        seen.insert(got);
    }
    assert!(seen.len() >= 12, "reasons reached: {seen:?}");
}

/// The store, as the driver faked it; each read is logged.
struct Fake {
    fails: Vec<String>,
    passed: Option<PassSeen>,
    calls: Vec<Value>,
}

impl VerdictLookup for Fake {
    fn last_lineage_fail(
        &mut self,
        card_id: &str,
        patch_id: &str,
        content_id: Option<&str>,
    ) -> Option<String> {
        self.calls
            .push(json!(["fail", card_id, patch_id, content_id]));
        self.fails.last().cloned()
    }

    fn pass(
        &mut self,
        card_id: &str,
        patch_id: &str,
        content_id: Option<&str>,
    ) -> Option<PassSeen> {
        self.calls
            .push(json!(["pass", card_id, patch_id, content_id]));
        self.passed.clone()
    }
}

fn candidate_from(v: &Value, end_to_end: bool) -> Candidate {
    Candidate {
        card_id: s(&v["card_id"]).to_owned(),
        end_to_end,
        main_ref: "refs/heads/main".into(),
        main_old: "m".into(),
        base_commit: "b".into(),
        tree: opt(&v["tree"]),
        commit: opt(&v["commit"]),
        conflicts: Vec::new(),
        patch_id: s(&v["patch_id"]).to_owned(),
        diff_sha256: "d".into(),
        content_id: s(&v["content_id"]).to_owned(),
        touched_context: v["touched_context"].as_bool().unwrap(),
        context_hits: strings(&v["context_hits"]),
        touched_sensitive: v["touched_sensitive"].as_bool().unwrap(),
        sensitive_hits: strings(&v["sensitive_hits"]),
        card_sensitive: v["card_sensitive"].as_bool().unwrap(),
        subject: "s".into(),
        verdict_id: None,
        attempt_id: None,
        judged_head: opt(&v["judged_head"]),
        in_main: false,
    }
}

fn reuse_json(r: &Reuse) -> Value {
    json!({
        "code": r.code.as_str(),
        "verdict_id": r.verdict_id,
        "needs_fresh_judge": r.needs_fresh_judge,
        "blocked": r.blocked,
        "reason_ko": reuse_ko(&r.why),
        "prior_verdict_id": r.prior_verdict_id,
        "may_merge": r.may_merge(),
    })
}

#[test]
fn reuse_decisions_match_python() {
    let cases = arr(&REFERENCE["reuse"]);
    let mut codes = HashSet::new();
    for case in cases {
        let card = card_from(&case["card"]);
        let cand = candidate_from(&case["candidate"], card.spec.end_to_end);
        assert_eq!(json!(cand.ok()), case["ok"], "{case}");
        assert_eq!(json!(cand.empty()), case["empty"], "{case}");
        let size = Size::parse(s(&case["size"])).expect("size");
        let mut fake = Fake {
            fails: strings(&case["fails"]),
            passed: case["pass"].as_array().map(|p| PassSeen {
                verdict_id: s(&p[0]).to_owned(),
                head_sha: s(&p[1]).to_owned(),
            }),
            calls: Vec::new(),
        };
        let got = match mq::reuse_decision(&card, &cand, size, &mut fake) {
            Ok(r) => {
                codes.insert(r.code.as_str());
                reuse_json(&r)
            }
            Err(ReuseRefused::OtherCard) => json!({"error": "candidate belongs to another card"}),
            Err(ReuseRefused::Conflicting) => {
                json!({"error": "a conflicting candidate cannot be judged; record_conflict it"})
            }
        };
        assert_eq!(got, case["result"], "{case}");
        assert_eq!(
            Value::Array(fake.calls),
            case["calls"],
            "store reads: {case}"
        );
    }
    assert_eq!(codes.len(), 7, "codes reached: {codes:?}");
}

#[test]
fn conflict_counts_match_python() {
    for case in arr(&REFERENCE["conflicts"]) {
        let paths: Vec<(String, HashSet<String>)> = arr(&case["paths"])
            .iter()
            .map(|p| (s(&p[0]).to_owned(), strings(&p[1]).into_iter().collect()))
            .collect();
        let got: Vec<Value> = mq::conflict_counts(&paths)
            .into_iter()
            .map(|(c, n)| json!([c, n]))
            .collect();
        assert_eq!(Value::Array(got), case["counts"], "{case}");
    }
}

fn cards_from(v: &Value) -> Vec<Card> {
    arr(v).iter().map(card_from).collect()
}

#[test]
fn queue_order_matches_python() {
    let mut reordered = 0;
    for case in arr(&REFERENCE["order"]) {
        let rows: Vec<QueuedMerge> = arr(&case["rows"])
            .iter()
            .map(|r| QueuedMerge {
                id: s(&r[0]).to_owned(),
                card_id: s(&r[1]).to_owned(),
                enqueued_at: r[2].as_f64().unwrap(),
            })
            .collect();
        let cards: HashMap<String, Card> = cards_from(&case["cards"])
            .into_iter()
            .map(|c| (c.id.clone(), c))
            .collect();
        let conflicts: HashMap<String, usize> = case["conflicts"]
            .as_array()
            .map(|cs| {
                cs.iter()
                    .map(|c| {
                        (
                            s(&c[0]).to_owned(),
                            usize::try_from(c[1].as_u64().unwrap()).unwrap(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let got: Vec<usize> = mq::order_queue(&rows, &cards, &conflicts)
            .into_iter()
            .map(|g| rows.iter().position(|r| std::ptr::eq(r, g)).unwrap())
            .collect();
        let want: Vec<usize> = arr(&case["order"])
            .iter()
            .map(|i| usize::try_from(i.as_u64().unwrap()).unwrap())
            .collect();
        assert_eq!(got, want, "{case}");
        if want.windows(2).any(|w| w[0] > w[1]) {
            reordered += 1;
        }
    }
    assert!(reordered >= 1000, "reordered queues: {reordered}");
}

#[test]
fn e2e_gates_match_python() {
    let mut ready = 0;
    for case in arr(&REFERENCE["gates"]) {
        let card = card_from(&case["card"]);
        let others = cards_from(&case["goal_cards"]);
        let got = match mq::e2e_gate(&card, &others) {
            Ok(g) => {
                ready += usize::from(g.ready);
                json!({"ready": g.ready, "waiting_on": g.waiting_on, "reason_ko": gate_ko(&g.why)})
            }
            Err(NotEndToEnd) => json!({"error": "not an end-to-end card"}),
        };
        assert_eq!(got, case["result"], "{case}");
    }
    assert!(ready >= 50, "ready gates: {ready}");
}

#[test]
fn merge_blockers_match_python() {
    let mut blocked = 0;
    for case in arr(&REFERENCE["blockers"]) {
        let card = card_from(&case["card"]);
        let cards = cards_from(&case["cards"]);
        let got = mq::merge_blockers(&card, &cards);
        assert_eq!(json!(got), case["blockers"], "{case}");
        blocked += usize::from(!got.is_empty());
    }
    assert!(blocked >= 500, "blocked cards: {blocked}");
}
