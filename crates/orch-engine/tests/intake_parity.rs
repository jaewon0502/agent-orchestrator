//! Parity with the frozen Python reference for card intake (`orch.cards.intake`), the
//! start-tree checks and the test-file classification of `orch.checks`.
//!
//! `tests/parity/intake_driver.py` builds seeded runs and prints the reference's answers;
//! this test rebuilds each input, runs the engine and compares. Korean messages are
//! rendered here (`cards_ko`), never by the engine (R5).
//!
//! The reference has no runner for cards that read outside input or have effect SE2. The
//! engine runs them like the others (the isolation decision of 2026-12-09, DESIGN §6.1).
//!
//! Needs python3 3.12 or newer on PATH; the test fails rather than skips without one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_contract::ids::{Kind, format_id};
use orch_engine::cards::{Code, IntakeError, Why};
use orch_engine::intake::{
    self as i, AcceptedCard, Base, BaseTreeProblem, IntakeInput, LineageInfo, Note,
};
use orch_engine::model::{
    Acceptance, Card, CardSpec, CardState, DoneCriterion, Effect, Expect, Goal, GoalState,
    kind_str, parse_kind,
};
use orch_engine::sizing::Size;
use orch_engine::testfiles as tf;
use serde_json::{Value, json};

mod cards_ko;
use cards_ko::{NEW_STDLIB_MODULE_KO, ko};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let driver = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/parity/intake_driver.py");
    let out = Command::new("python3")
        .arg("-I")
        .arg(&driver)
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity tests");
    assert!(
        out.status.success(),
        "intake_driver.py failed: {}",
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

// ---------------------------------------------------------------------------
// Input

fn spec_from(v: &Value) -> CardSpec {
    let mut spec = CardSpec::new(
        s(&v["slug"]),
        parse_kind(s(&v["kind"])).expect("kind"),
        s(&v["title"]),
        s(&v["instructions"]),
    );
    spec.depends_on = strings(&v["depends_on"]);
    spec.owns_paths = strings(&v["owns_paths"]);
    spec.acceptance = v["acceptance"].as_array().map(|a| Acceptance {
        card: s(&a[0]).to_owned(),
        paths: strings(&a[1]),
        test_ids: strings(&a[2]),
    });
    spec.done_criteria = arr(&v["done_criteria"])
        .iter()
        .map(|d| {
            let e = arr(&d[2]);
            DoneCriterion {
                runner: s(&d[0]).to_owned(),
                argv: strings(&d[1]),
                expect: Expect {
                    tests_min: e[0].as_i64().unwrap(),
                    failed: e[1].as_i64().unwrap(),
                    skipped: e[2].as_i64().unwrap(),
                },
            }
        })
        .collect();
    spec.size_planned = Size::parse(s(&v["size_planned"])).expect("size");
    spec.effect_request = Effect::parse(s(&v["effect_request"])).expect("effect");
    spec.untrusted_inputs = v["untrusted_inputs"].as_bool().unwrap();
    spec.timeout_min = v["timeout_min"].as_i64().unwrap();
    spec.context_files = strings(&v["context_files"]);
    spec.milestone = v["milestone"].as_str().map(str::to_owned);
    spec.artifact_out_est_gb = v["artifact_out_est_gb"].as_f64();
    spec.input_refs = strings(&v["input_refs"]);
    spec.end_to_end = v["end_to_end"].as_bool().unwrap();
    spec
}

fn state_from(v: &Value) -> CardState {
    serde_json::from_value(v.clone()).expect("card state")
}

fn card_from(v: &Value) -> Card {
    let mut card = Card::new(
        s(&v["id"]),
        s(&v["goal_id"]),
        s(&v["repo_id"]),
        s(&v["lineage_id"]),
        spec_from(&v["spec"]),
        state_from(&v["state"]),
    );
    card.created_at = v["created_at"].as_f64().unwrap();
    card
}

fn lineage_from(v: &Value) -> LineageInfo {
    LineageInfo {
        id: s(&v[0]).to_owned(),
        owns_paths: strings(&v[1]),
        test_ids: strings(&v[2]),
        held: v[3].as_bool().unwrap(),
    }
}

// ---------------------------------------------------------------------------
// Output, in the reference's shape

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

fn card_json(card: &Card) -> Value {
    json!({
        "id": card.id,
        "goal_id": card.goal_id,
        "repo_id": card.repo_id,
        "lineage_id": card.lineage_id,
        "spec": spec_json(&card.spec),
        "state": serde_json::to_value(card.state).unwrap(),
        "created_at": card.created_at,
    })
}

fn lineage_json(l: &LineageInfo) -> Value {
    json!([l.id, l.owns_paths, l.test_ids, l.held])
}

fn error_json(e: &IntakeError) -> Value {
    json!([e.code.as_str(), e.slug, ko(&e.why)])
}

/// The Korean note, as `cards._accept` and `cards._check_base_tree` word it.
fn note_ko(n: &Note) -> String {
    match n {
        Note::InstructionTestFile(p) => format!(
            "지시문의 '{p}'는 테스트 파일입니다. build 카드는 테스트 파일을 바꿀 수 없습니다\
             (§8.1 1번). 고쳐야 하면 chore나 test 카드로 나누세요"
        ),
        Note::InstructionOutside(p) => format!(
            "지시문의 '{p}'가 owns_paths·context_files·수락 테스트 경로 밖입니다. 고칠 파일이면 \
             owns_paths에, 읽을 파일이면 context_files에 넣으세요"
        ),
        Note::SizeRaised => {
            "보호 파일을 바꿀 수 있는 plan 카드라 크기를 standard로 올렸습니다".into()
        }
        Note::JoinedOldest(l, others) => format!(
            "여러 계보와 겹쳐 가장 오래된 {l}에 붙였습니다(함께 겹친 계보: {})",
            others.join(", ")
        ),
        Note::HeldLineages(ids) => format!(
            "보류된 계보({})와 겹쳐 보류가 풀릴 때까지 시작하지 않습니다",
            ids.join(", ")
        ),
    }
}

fn accepted_json(a: &AcceptedCard) -> Value {
    json!({
        "card": card_json(&a.card),
        "new_lineage": a.new_lineage,
        "blocked_by_hold": a.blocked_by_hold,
        "held_lineages": a.held_lineages,
        "also_overlapped": a.also_overlapped,
        "notes": a.notes.iter().map(note_ko).collect::<Vec<_>>(),
    })
}

fn problem_ko(p: &BaseTreeProblem) -> String {
    match p {
        BaseTreeProblem::ContextMissing(c) => {
            format!("context_files가 시작 트리에 없습니다: {}", c.join(", "))
        }
        BaseTreeProblem::NewStdlib(g) => format!("{NEW_STDLIB_MODULE_KO} ({})", g.join(", ")),
    }
}

// ---------------------------------------------------------------------------

#[test]
#[allow(clippy::too_many_lines)]
fn intake_matches_python() {
    let cases = arr(&REFERENCE["intake"]);
    let (mut passed, mut refused, mut joined, mut held, mut noted) = (0, 0, 0, 0, 0);
    let mut unplaced = 0;
    for (n, case) in cases.iter().enumerate() {
        let specs: Vec<CardSpec> = arr(&case["specs"]).iter().map(spec_from).collect();
        let g = arr(&case["goal"]);
        let mut goal = Goal::new(
            s(&g[0]),
            s(&g[1]),
            "goal",
            GoalState::parse(s(&g[2])).expect("goal state"),
        );
        goal.allowed_effects = arr(&g[3])
            .iter()
            .map(|e| Effect::parse(s(e)).unwrap())
            .collect();
        let stored: Vec<Card> = arr(&case["stored"]).iter().map(card_from).collect();
        let lineages: Vec<LineageInfo> = arr(&case["lineages"]).iter().map(lineage_from).collect();
        let base = case["base"].as_array().map(|_| Base {
            paths: strings(&case["base"]),
            ..Base::default()
        });
        let mut next_card = case["issuer"]["C"].as_u64().unwrap();
        let mut next_lineage = case["issuer"]["L"].as_u64().unwrap();
        let mut calls: Vec<String> = Vec::new();
        let mut issue = |kind: Kind| -> String {
            let counter = match kind {
                Kind::Card => {
                    calls.push("C".into());
                    &mut next_card
                }
                Kind::Lineage => {
                    calls.push("L".into());
                    &mut next_lineage
                }
                other => panic!("intake asked for a {other:?} id"),
            };
            *counter += 1;
            format_id(kind, *counter - 1).unwrap()
        };
        let input = IntakeInput {
            goal: &goal,
            existing_cards: &stored,
            lineages: &lineages,
            now: case["now"].as_f64().unwrap(),
            base: base.as_ref(),
            repair: false,
        };
        let res = i::intake(&specs, &input, &mut issue);
        let got = json!({
            "errors": res.errors.iter().map(error_json).collect::<Vec<_>>(),
            "cards": res.cards.iter().map(accepted_json).collect::<Vec<_>>(),
            "new_lineages": res.new_lineages.iter().map(lineage_json).collect::<Vec<_>>(),
            "calls": calls,
        });
        // Where the reference has no runner for a card, the engine asks only whether the goal
        // allows its effect.
        let errors: Vec<Value> = arr(&case["errors"])
            .iter()
            .filter_map(|e| {
                if e[0] != "no_runner_for_card" {
                    return Some(e.clone());
                }
                let of = |s: &&CardSpec| Some(s.slug.as_str()) == e[1].as_str();
                let effect = specs.iter().find(of).expect("the card").effect_request;
                (!goal
                    .allowed_effects
                    .iter()
                    .any(|a| a.rank() >= effect.rank()))
                .then(|| {
                    error_json(&IntakeError {
                        code: Code::Effect,
                        slug: e[1].as_str().map(str::to_owned),
                        why: Why::EffectAboveGoal(effect),
                    })
                })
            })
            .collect();
        if errors.is_empty() && !arr(&case["errors"]).is_empty() {
            // The reference stopped here, so there is no more to compare with.
            assert!(
                res.ok() && res.cards.len() == specs.len(),
                "intake case {n}"
            );
            unplaced += 1;
            continue;
        }
        let want = json!({
            "errors": errors,
            "cards": case["cards"],
            "new_lineages": case["new_lineages"],
            "calls": case["calls"],
        });
        assert_eq!(
            got, want,
            "intake case {n}:\nspecs {}\ngoal {}\nstored {}\nlineages {}\nbase {}",
            case["specs"], case["goal"], case["stored"], case["lineages"], case["base"]
        );
        if res.ok() {
            passed += 1;
        } else {
            refused += 1;
        }
        joined += res.cards.iter().filter(|a| !a.new_lineage).count();
        held += res.cards.iter().filter(|a| a.blocked_by_hold).count();
        noted += res.cards.iter().filter(|a| !a.notes.is_empty()).count();
    }
    // The seeded runs must reach both sides and the lineage rules, or the comparison says little.
    assert!(
        passed >= 200 && refused >= 1000,
        "{passed} passed, {refused} refused"
    );
    assert!(
        unplaced >= 10,
        "{unplaced} cards the reference cannot place"
    );
    assert!(
        joined >= 100 && held >= 30 && noted >= 300,
        "{joined} joined, {held} held, {noted} noted"
    );
}

#[test]
fn start_tree_checks_match_python() {
    let cases = arr(&REFERENCE["trees"]);
    let mut seen = 0;
    for (n, case) in cases.iter().enumerate() {
        let spec = spec_from(&case["spec"]);
        let stored: Vec<Card> = arr(&case["stored"]).iter().map(card_from).collect();
        let tree = strings(&case["tree"]);
        let problems: Vec<String> = i::base_tree_problems(&spec, &tree)
            .iter()
            .map(problem_ko)
            .collect();
        assert_eq!(
            json!(problems),
            case["problems"],
            "base_tree_problems case {n}: {case}"
        );
        let provided = i::provided_paths(&spec, &stored);
        assert_eq!(
            json!(provided),
            case["provided"],
            "provided_paths case {n}: {case}"
        );
        seen += usize::from(!problems.is_empty());
    }
    assert!(seen >= 500, "only {seen} start trees had a problem");
}

#[test]
fn test_file_classification_matches_python() {
    let cases = arr(&REFERENCE["testfiles"]);
    for case in cases {
        let path = s(&case["path"]);
        let roots = strings(&case["roots"]);
        assert_eq!(
            json!(tf::is_test_file(path, &roots)),
            case["is_test"],
            "is_test_file {case}"
        );
        assert_eq!(
            json!(tf::runs_as_test(path)),
            case["runs"],
            "runs_as_test {case}"
        );
        assert_eq!(
            json!(tf::language(path)),
            case["language"],
            "language {case}"
        );
        assert_eq!(
            json!(tf::is_doc_file(path)),
            case["doc"],
            "is_doc_file {case}"
        );
    }
}

#[test]
fn constants_match_python() {
    let k = &REFERENCE["constants"];
    assert_eq!(json!(tf::TEST_FILE_GLOBS), k["test_file_globs"]);
    assert_eq!(
        json!(tf::RUNNER_TEST_NAME_GLOBS),
        k["runner_test_name_globs"]
    );
    let code: BTreeMap<&str, &str> = tf::CODE_SUFFIXES.iter().copied().collect();
    assert_eq!(json!(code), k["code_suffixes"]);
    assert_eq!(json!(tf::DOC_SUFFIXES), k["doc_suffixes"]);
    assert_eq!(json!(i::INSTRUCTION_NOTES_MAX), k["instruction_notes_max"]);
}
