//! Every contract type, generically (DESIGN.md §27.1, §33): a sample with every optional field
//! set and every list non-empty round-trips unchanged; an unknown key, a missing required key
//! and a struct field given twice are refused; a key with a default may be left out. Then the
//! structural checks of §33: no `DisplayText` reachable from `ActionSpec`, `CommandSpec`,
//! `TargetRef` or `StatusJson` (in their samples, with no field left empty so that the scan sees
//! every field, and at compile time, for the variants no sample picks), no contract name for
//! what the 2026-12-09 isolation decision removed, and the quality-strategy actions, to-do
//! kinds, events and queries exist.

mod common;

use common::checks::{decodes, obj};
use common::samples;
use orch_contract::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[test]
fn every_contract_type_round_trips_and_refuses_bad_json() {
    samples::check_every_type();
}

fn has_display_text(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.contains_key("tainted") || m.values().any(has_display_text),
        Value::Array(a) => a.iter().any(has_display_text),
        _ => false,
    }
}

/// The samples of the types §31 I4 keeps free of `DisplayText`, as JSON, each with the places
/// (JSON pointers) it may leave empty. An `ActionSpec` holds exactly one of action, query and
/// copy, so each of its three samples leaves the other two `null`; together they fill all three.
fn display_text_free() -> [(&'static str, Value, &'static [&'static str]); 7] {
    fn json<T: serde::Serialize>(v: &T) -> Value {
        serde_json::to_value(v).unwrap()
    }
    [
        (
            "ActionSpec",
            json(&samples::action_spec()),
            &["/copy", "/query"],
        ),
        (
            "ActionSpec (query)",
            json(&samples::action_spec_query()),
            &["/action", "/copy"],
        ),
        (
            "ActionSpec (copy)",
            json(&samples::action_spec_copy()),
            &["/action", "/query"],
        ),
        ("CommandSpec", json(&samples::command_spec()), &[]),
        (
            "TargetRef",
            json(&TargetRef::new(ids::Kind::Card, "C00001").unwrap()),
            &[],
        ),
        ("StatusJson", json(&samples::status_json()), &[]),
        ("ChoiceOption", json(&samples::choice_option()), &[]),
    ]
}

#[test]
fn no_display_text_where_the_screens_act_or_scripts_read() {
    // §27.2 rule (4), §31 I4. A DisplayText anywhere inside these types would show up as an
    // object with `tainted`; the next test makes sure the samples leave no field empty. An enum
    // variant a sample does not pick is left to `display_text_cannot_compile_into_the_four_types`.
    let probe = serde_json::to_value(samples::message_ref()).unwrap();
    assert!(
        has_display_text(&probe),
        "the probe must see a DisplayText where there is one"
    );
    for (what, v, _) in display_text_free() {
        assert!(!has_display_text(&v), "{what} carries a DisplayText: {v}");
    }
}

#[cfg(feature = "schema")]
#[test]
fn display_text_cannot_compile_into_the_four_types() {
    // §31 I4 at compile time: every type these four reach derives `JsonSchema` under the
    // `schema` feature, which every workspace build has (xtask turns it on), and `DisplayText`
    // has none (next test). So a `DisplayText` anywhere inside them does not compile, in an enum
    // variant no sample picks too, and this stops compiling if one of them loses the derive.
    fn i4<T: schemars::JsonSchema>() {}
    i4::<ActionSpec>();
    i4::<CommandSpec>();
    i4::<TargetRef>();
    i4::<StatusJson>();
}

#[cfg(feature = "schema")]
#[test]
fn display_text_has_no_json_schema() {
    // The check above holds only while `DisplayText` has no `JsonSchema` impl. An inherent
    // const shadows the trait's default only where its bound holds. Checked when compiling.
    struct Probe<T: ?Sized>(std::marker::PhantomData<T>);
    trait Fallback {
        const HAS: bool = false;
    }
    impl<T: ?Sized> Fallback for Probe<T> {}
    impl<T: ?Sized + schemars::JsonSchema> Probe<T> {
        const HAS: bool = true;
    }
    const {
        assert!(
            Probe::<StatusJson>::HAS,
            "the probe must see an impl where there is one"
        );
        assert!(
            !Probe::<DisplayText>::HAS,
            "DisplayText has a JsonSchema impl, so the I4 check above passes it"
        );
    }
}

/// The JSON pointers of the `null`s, `[]`s and `{}`s in `v`.
fn empty_places(v: &Value, at: &str, out: &mut Vec<String>) {
    match v {
        Value::Null => out.push(at.to_owned()),
        Value::Array(a) if a.is_empty() => out.push(at.to_owned()),
        Value::Object(m) if m.is_empty() => out.push(at.to_owned()),
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                empty_places(x, &format!("{at}/{i}"), out);
            }
        }
        Value::Object(m) => {
            for (k, x) in m {
                empty_places(x, &format!("{at}/{k}"), out);
            }
        }
        _ => {}
    }
}

/// Every source file of the contract crate (`src/**/*.rs`), by its path in the crate.
fn contract_sources() -> Vec<(String, String)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let name = p.strip_prefix(root).unwrap().display().to_string();
                out.push((name, std::fs::read_to_string(&p).unwrap()));
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut out = Vec::new();
    walk(root, &root.join("src"), &mut out);
    assert!(
        out.iter().any(|(name, _)| name.ends_with("lib.rs")),
        "no contract sources"
    );
    out
}

/// The fields added after the contract was fixed (§27.1), by source file and line: two of one
/// name in one file are two entries.
const ADDED_LATER: [(&str, &str); 59] = [
    ("src/todo.rs", "pub proof: Option<ProofFailedRef>,"),
    ("src/todo.rs", "pub control_apply: Option<ControlApplyRef>,"),
    ("src/todo.rs", "pub covers: Option<Vec<String>>,"),
    ("src/todo.rs", "pub repo_changes: Option<Vec<MessageRef>>,"),
    ("src/todo.rs", "pub stalled: Option<Vec<StalledCard>>,"),
    ("src/snapshot.rs", "pub hold_reason: Option<DisplayText>,"),
    ("src/snapshot.rs", "pub retry_at: Option<f64>,"),
    ("src/snapshot.rs", "pub stall: Option<StallReason>,"),
    ("src/snapshot.rs", "pub eta: Option<EtaEstimate>,"),
    ("src/snapshot.rs", "pub size_raised: Option<SizeRaise>,"),
    ("src/snapshot.rs", "pub cause_ask: Option<CauseAskState>,"),
    ("src/snapshot.rs", "pub eta: Option<EtaEstimate>,"),
    ("src/snapshot.rs", "pub stage: Option<MessageRef>,"),
    ("src/snapshot.rs", "pub single_judge: Option<ConfirmInfo>,"),
    (
        "src/phase0.rs",
        "pub requirements: Option<Vec<Requirement>>,",
    ),
    ("src/phase0.rs", "pub follows_goal: Option<String>,"),
    ("src/phase0.rs", "pub skipped_detail: Option<MessageRef>,"),
    ("src/phase0.rs", "pub requirement_ids: Option<Vec<String>>,"),
    ("src/phase0.rs", "pub difficulty: Option<Difficulty>,"),
    ("src/phase0.rs", "pub route: Option<String>,"),
    ("src/phase0.rs", "pub model: Option<ModelInfo>,"),
    ("src/phase0.rs", "pub skills: Option<Vec<String>>,"),
    (
        "src/phase0.rs",
        "pub playbook_guess: Option<PlaybookGuess>,",
    ),
    ("src/phase0.rs", "pub waiting: Option<PlanningWait>,"),
    ("src/views.rs", "pub failed_tests_left_out: Option<i64>,"),
    ("src/views.rs", "pub check_counts: Option<CheckCounts>,"),
    ("src/views.rs", "pub change_size: Option<ChangeSize>,"),
    (
        "src/views.rs",
        "pub requirements: Option<Vec<RequirementResult>>,",
    ),
    ("src/views.rs", "pub judge_notes: Option<Vec<JudgeNote>>,"),
    ("src/views.rs", "pub cause_ask: Option<CauseAsk>,"),
    ("src/action.rs", "base_hash: Option<String>,"),
    ("src/action.rs", "base_hash: Option<String>,"),
    ("src/action.rs", "branch: Option<String>,"),
    ("src/snapshot.rs", "pub approval: Option<ConfirmInfo>,"),
    ("src/snapshot.rs", "pub paths_left_out: Option<i64>,"),
    ("src/views.rs", "pub one_way_left_out: Option<i64>,"),
    ("src/snapshot.rs", "pub origin: Option<GoalOrigin>,"),
    ("src/snapshot.rs", "pub free_disk_gib: Option<f64>,"),
    ("src/snapshot.rs", "pub effective_width: Option<f64>,"),
    ("src/todo.rs", "pub route_off: Option<RouteSkip>,"),
    ("src/todo.rs", "pub violations: Option<Vec<Violation>>,"),
    ("src/phase0.rs", "pub remote_public: Option<bool>,"),
    ("src/phase0.rs", "pub reason: Option<DisplayText>,"),
    ("src/phase0.rs", "pub one_way: Option<Vec<OneWayFlag>>,"),
    ("src/phase0.rs", "pub one_way: Option<Vec<OneWayFlag>>,"),
    ("src/phase0.rs", "pub notes: Option<Vec<MessageRef>>,"),
    ("src/phase0.rs", "pub running: Option<StageRun>,"),
    ("src/views.rs", "pub protected_changes: Option<i64>,"),
    ("src/views.rs", "pub false_tests_blocked: Option<i64>,"),
    ("src/views.rs", "pub pairs: Option<Vec<ModelPair>>,"),
    ("src/views.rs", "pub card_ids: Option<Vec<String>>,"),
    ("src/views.rs", "pub card_kinds: Option<Vec<CardKind>>,"),
    ("src/action.rs", "note: Option<String>,"),
    ("src/action.rs", "put_back: Option<Vec<String>>,"),
    ("src/action.rs", "put_back_left_out: Option<i64>,"),
    ("src/action.rs", "moved_to: Option<String>,"),
    (
        "src/phase0.rs",
        "pub suites_left_out: Option<Vec<SuiteLeftOut>>,",
    ),
    (
        "src/event.rs",
        "suites_left_out: Option<Vec<SuiteLeftOut>>,",
    ),
    (
        "src/views.rs",
        "pub suites_left_out: Option<Vec<SuiteLeftOut>>,",
    ),
];

/// The five of them the engine does not send to a screen: `orch status --json` has no peer, and
/// the others are in what a screen sends.
const NOT_SENT_TO_A_SCREEN: [&str; 5] = [
    "pub stalled: Option<Vec<StalledCard>>,",
    "base_hash: Option<String>,",
    "base_hash: Option<String>,",
    "branch: Option<String>,",
    "note: Option<String>,",
];

/// `v` without what a peer of another version cannot read, and the keys that went, by the path of
/// their object. The object is reached through every list, so `*` is any element.
fn trimmed(name: &str, v: &Value) -> (Value, BTreeSet<String>) {
    fn gone(old: &Value, new: &Value, at: &str, out: &mut BTreeSet<String>) {
        match (old, new) {
            (Value::Object(o), Value::Object(n)) => {
                assert!(n.keys().all(|k| o.contains_key(k)), "{at}");
                for (k, x) in o {
                    match n.get(k) {
                        Some(y) => gone(x, y, &format!("{at}/{k}"), out),
                        None => {
                            out.insert(format!("{at}/{k}"));
                        }
                    }
                }
            }
            (Value::Array(o), Value::Array(n)) => {
                // The items of a briefing name its `suites_left_out` instead, here one.
                let named = usize::from(at.ends_with("/items"));
                assert_eq!(o.len() + named, n.len(), "{at}");
                for (x, y) in o.iter().zip(n) {
                    gone(x, y, &format!("{at}/*"), out);
                }
            }
            _ => assert_eq!(old, new, "{at}"),
        }
    }
    let mut new = v.clone();
    assert!(trim_for_older(name, &mut new), "{name}");
    let mut out = BTreeSet::new();
    gone(v, &new, "", &mut out);
    (new, out)
}

#[test]
fn an_older_peer_gets_everything_but_the_fields_added_later() {
    let json = |v: Result<Value, serde_json::Error>| v.unwrap();
    // Each type with such a field, in the sample that fills them all, and where the engine sends
    // it: a query's answer or an event's body, and the path there.
    type Sent = &'static [(&'static str, &'static str)];
    // The part of an action's answer that has such a field: the list of `violations`, and the
    // folder of `workspace_path`. Both in one value, so that one pass sees them.
    let mut workspace_path = json!({});
    for r in samples::action_result_all() {
        if let ActionResult::WorkspacePath { .. } | ActionResult::Violations { .. } = r {
            let Value::Object(m) = json(serde_json::to_value(r)) else {
                unreachable!()
            };
            workspace_path.as_object_mut().unwrap().extend(m);
        }
    }
    let types: [(&str, Value, Sent); 21] = [
        (
            "GoalRow",
            json(serde_json::to_value(samples::goal_row())),
            &[("snapshot", "/goals/*"), ("goal_upsert", "/goal")],
        ),
        (
            "CardRow",
            json(serde_json::to_value(samples::card_row())),
            &[("snapshot", "/cards/*"), ("card_upsert", "/card")],
        ),
        (
            "TodoItem",
            json(serde_json::to_value(samples::todo_item())),
            &[
                ("snapshot", "/todo/decide_now/*"),
                ("snapshot", "/todo/fyi/*"),
                ("todo_upsert", "/item"),
            ],
        ),
        (
            "Phase0Session",
            json(serde_json::to_value(samples::phase0_session())),
            &[("snapshot", "/phase0/*"), ("phase0_update", "/session")],
        ),
        (
            "Blueprint",
            json(serde_json::to_value(samples::blueprint())),
            &[
                ("snapshot", "/phase0/*/blueprint"),
                ("phase0_update", "/session/blueprint"),
                ("blueprint", ""),
            ],
        ),
        (
            "PrepareProgress",
            json(serde_json::to_value(samples::prepare_progress())),
            &[
                ("snapshot", "/phase0/*/prepare"),
                ("phase0_update", "/session/prepare"),
            ],
        ),
        (
            "UxEventBody::PrepareProgress",
            json!({"suites_left_out": [samples::suite_left_out()]}),
            &[("prepare_progress", "")],
        ),
        (
            "PlanCard",
            json(serde_json::to_value(samples::plan_card())),
            &[
                ("snapshot", "/phase0/*/plan/cards/*"),
                ("phase0_update", "/session/plan/cards/*"),
                ("plan", "/cards/*"),
                (
                    "snapshot",
                    "/todo/decide_now/*/premise_report/replan/cards/*",
                ),
                ("snapshot", "/todo/fyi/*/premise_report/replan/cards/*"),
                ("todo_upsert", "/item/premise_report/replan/cards/*"),
                ("diagnosis", "/premise_report/replan/cards/*"),
            ],
        ),
        (
            "PlanPreview",
            json(serde_json::to_value(samples::plan_preview())),
            &[
                ("snapshot", "/phase0/*/plan"),
                ("phase0_update", "/session/plan"),
                ("plan", ""),
                ("snapshot", "/todo/decide_now/*/premise_report/replan"),
                ("snapshot", "/todo/fyi/*/premise_report/replan"),
                ("todo_upsert", "/item/premise_report/replan"),
                ("diagnosis", "/premise_report/replan"),
            ],
        ),
        (
            "Violation",
            json(serde_json::to_value(samples::violation())),
            &[
                ("snapshot", "/phase0/*/blueprint/violations/*"),
                ("phase0_update", "/session/blueprint/violations/*"),
                ("blueprint", "/violations/*"),
                ("snapshot", "/phase0/*/plan/violations/*"),
                ("phase0_update", "/session/plan/violations/*"),
                ("plan", "/violations/*"),
                (
                    "snapshot",
                    "/todo/decide_now/*/premise_report/replan/violations/*",
                ),
                ("snapshot", "/todo/fyi/*/premise_report/replan/violations/*"),
                ("todo_upsert", "/item/premise_report/replan/violations/*"),
                ("diagnosis", "/premise_report/replan/violations/*"),
                ("ux_act", "/violations/*"),
            ],
        ),
        (
            "LandingPlan",
            json(serde_json::to_value(samples::landing_plan())),
            &[
                ("snapshot", "/phase0/*/blueprint/contracts/work/landing"),
                ("phase0_update", "/session/blueprint/contracts/work/landing"),
                ("blueprint", "/contracts/work/landing"),
            ],
        ),
        (
            "OneWayFlag",
            json(serde_json::to_value(samples::one_way_flag())),
            &[
                ("snapshot", "/todo/decide_now/*/one_way/*"),
                ("snapshot", "/todo/fyi/*/one_way/*"),
                ("todo_upsert", "/item/one_way/*"),
                ("briefing", "/one_way/*"),
                ("briefings", "/*/one_way/*"),
            ],
        ),
        (
            "PlaceRow",
            json(serde_json::to_value(samples::place_row())),
            &[("snapshot", "/places/*")],
        ),
        (
            "OrchestrationView",
            json(serde_json::to_value(samples::orchestration_view())),
            &[
                ("snapshot", "/orchestration"),
                ("orchestration", "/orchestration"),
            ],
        ),
        (
            "TrustedBase",
            json(serde_json::to_value(samples::trusted_base())),
            &[
                ("briefing", "/trusted_base"),
                ("briefings", "/*/trusted_base"),
            ],
        ),
        (
            "DiffFile",
            json(serde_json::to_value(samples::diff_file())),
            &[("diff", "/files/*")],
        ),
        ("WorkspacePath", workspace_path.clone(), &[("ux_act", "")]),
        (
            "Briefing",
            json(serde_json::to_value(samples::briefing())),
            &[("briefing", ""), ("briefings", "/*")],
        ),
        (
            "BriefStats",
            json(serde_json::to_value(samples::brief_stats())),
            &[("briefing", "/stats"), ("briefings", "/*/stats")],
        ),
        (
            "FailureDiagnosis",
            json(serde_json::to_value(samples::failure_diagnosis())),
            &[("diagnosis", "")],
        ),
        (
            "AttemptBrief",
            json(serde_json::to_value(samples::attempt_brief())),
            &[("diagnosis", "/attempts/*")],
        ),
    ];
    let mut sent: Vec<(&str, Value)> = vec![
        ("snapshot", json(serde_json::to_value(samples::snapshot()))),
        (
            "blueprint",
            json(serde_json::to_value(samples::blueprint())),
        ),
        ("plan", json(serde_json::to_value(samples::plan_preview()))),
        ("briefing", json(serde_json::to_value(samples::briefing()))),
        (
            "briefings",
            json(serde_json::to_value([samples::briefing()])),
        ),
        (
            "diagnosis",
            json(serde_json::to_value(samples::failure_diagnosis())),
        ),
        ("diff", json(serde_json::to_value(samples::diff_view()))),
        ("ux_act", workspace_path),
    ];
    let bodies: Vec<Value> = samples::ux_event_body_all()
        .iter()
        .map(|b| serde_json::to_value(b).unwrap())
        .filter(|b| b["kind"] != "places")
        .collect();
    sent.extend(
        bodies
            .iter()
            .map(|b| (b["kind"].as_str().unwrap(), b.clone())),
    );
    let names: BTreeSet<&str> = ADDED_LATER
        .iter()
        .map(|(_, line)| line.trim_start_matches("pub ").split(':').next().unwrap())
        .collect();
    let mut fields = 0;
    let mut want: Vec<(&str, String)> = Vec::new();
    for (what, sample, places) in &types {
        let (name, path) = places[0];
        // The keys of this one type: those that go where it stands and are not inside a field.
        let whole = sent.iter().find(|(n, _)| *n == name).unwrap();
        let (_, gone) = trimmed(name, &whole.1);
        let keys: Vec<&str> = gone
            .iter()
            .filter_map(|p| p.strip_prefix(&format!("{path}/")))
            .filter(|k| !k.contains('/'))
            .collect();
        assert!(!keys.is_empty(), "{what}");
        for k in keys {
            assert!(names.contains(k), "{what}.{k} was there from the start");
            assert!(!sample[k].is_null(), "{what}.{k} sample");
            fields += 1;
            want.extend(places.iter().map(|(n, p)| (*n, format!("{p}/{k}"))));
        }
    }
    assert_eq!(fields, ADDED_LATER.len() - NOT_SENT_TO_A_SCREEN.len());
    for (name, v) in &sent {
        let (_, gone) = trimmed(name, v);
        let want: BTreeSet<String> = want
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, p)| p.clone())
            .collect();
        assert_eq!(gone, want, "{name}");
    }
    // The query of the event's name answers with the view alone.
    let view = json(serde_json::to_value(samples::orchestration_view()));
    let (_, gone) = trimmed("orchestration", &view);
    assert_eq!(gone, BTreeSet::from(["/effective_width".to_owned()]));
}

#[test]
fn an_older_peer_gets_no_line_action_query_or_setting_added_later() {
    // The first and the last word of each list that is new, and the last one that is not.
    let line = |key: &str| json!({"key": key, "args": {}, "text_args": {}});
    let action = |a: Value, q: Value| json!({"action": a, "query": q, "copy": null, "key": "x", "label": line("action.stop.label")});
    for (word, v, ok) in [
        ("key", line("todo.proof_failed.optional.title"), true),
        ("key", line("todo.unhold.group.title"), false),
        ("key", line("view.events"), false),
        ("key", line("action.card_start.label"), false),
        ("key", line("action.blueprint_hold.label"), false),
        ("key", line("value.vendor.google"), true),
        ("key", line("value.vendor.openai"), false),
        ("action", action(json!("settings_pin"), Value::Null), true),
        (
            "action",
            action(json!("blueprint_hold"), Value::Null),
            false,
        ),
        (
            "action",
            action(json!("hold_retry_group"), Value::Null),
            false,
        ),
        ("action", action(json!("card_start"), Value::Null), false),
        ("op", json!({"op": "resume"}), true),
        ("op", json!({"op": "hold_retry_group"}), false),
        ("query", action(Value::Null, json!("feature_maps")), true),
        ("query", action(Value::Null, json!("card_spec")), false),
        ("query", action(Value::Null, json!("events")), false),
    ] {
        assert_eq!(trim_for_older("x", &mut v.clone()), ok, "{word}: {v}");
        // An entry goes, the list stays.
        let mut list = json!([v]);
        assert!(trim_for_older("x", &mut list));
        assert_eq!(list.as_array().unwrap().len(), usize::from(ok), "{v}");
    }
    // A row whose title it cannot read goes from the board; a stage it cannot read goes from the
    // feed line, and the line stays.
    let mut snapshot = samples::snapshot();
    snapshot.todo.decide_now[0].title.key = MessageKey::TodoUnholdGroupTitle;
    snapshot.cards[0].activity.as_mut().unwrap().stage = Some(MessageRef {
        key: MessageKey::StageJudgePassed,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    });
    let mut v = serde_json::to_value(&snapshot).unwrap();
    assert!(trim_for_older("snapshot", &mut v));
    let got: Snapshot = serde_json::from_value(v).unwrap();
    assert_eq!(got.todo.decide_now, []);
    assert_eq!(got.todo.fyi.len(), snapshot.todo.fyi.len());
    let line = got.cards[0].activity.as_ref().unwrap();
    assert_eq!(line.stage, None);
    assert_eq!(line.verb, snapshot.cards[0].activity.as_ref().unwrap().verb);
    // A row whose title only says more than an older one keeps the older one.
    for (new, former) in [
        (
            MessageKey::TodoCredentialMissingCliTitle,
            MessageKey::TodoCredentialMissingTitle,
        ),
        (
            MessageKey::TodoCliStoppedCliTitle,
            MessageKey::TodoCliStoppedTitle,
        ),
        (
            MessageKey::TodoCliRefusedCliTitle,
            MessageKey::TodoCliRefusedTitle,
        ),
        (
            MessageKey::TodoResumeScopeRepoChangedTitle,
            MessageKey::TodoResumeScopeTitle,
        ),
        (
            MessageKey::ConfirmGoalSetAuto,
            MessageKey::ActionGoalSetApprovalModeLabel,
        ),
        (
            MessageKey::PlaceBlockedMemoryGrowth,
            MessageKey::PlaceBlockedMemory,
        ),
        (
            MessageKey::PlaybookSignalNoScorer,
            MessageKey::PlaybookSignalNone,
        ),
    ] {
        assert!(former.args().is_empty() && former.text_args().is_empty());
        let mut title = json!({"key": new, "args": {"harness": "agy"}, "text_args": {}});
        assert!(trim_for_older("x", &mut title));
        let want = json!({"key": former, "args": {}, "text_args": {}});
        assert_eq!(title, want);
    }
    // An event that is nothing without the word is not sent.
    let mut row = serde_json::to_value(UxEventBody::TodoUpsert {
        item: snapshot.todo.decide_now[0].clone(),
    })
    .unwrap();
    assert!(!trim_for_older("todo_upsert", &mut row));
    let mut places = serde_json::to_value(UxEventBody::Places {
        places: vec![samples::place_row()],
    })
    .unwrap();
    assert!(!trim_for_older("places", &mut places));
    // The settings answer loses the row of a key it does not know (§27.1), and a row loses the
    // choice it cannot name.
    let mut view = samples::settings_view();
    view.rows = vec![
        samples::setting_row(),
        samples::setting_row(),
        samples::setting_row_list(),
    ];
    view.rows[0].key = SettingKey::UiMouse;
    view.rows[1].key = SettingKey::MemoryMaxWorkers;
    let vendor = |key: MessageKey| {
        let mut option = view.rows[2].options[0].clone();
        option.label.key = key;
        option
    };
    view.rows[2].options = vec![
        vendor(MessageKey::ValueVendorGoogle),
        vendor(MessageKey::ValueVendorOpenai),
    ];
    let mut v = serde_json::to_value(&view).unwrap();
    assert!(trim_for_older("settings", &mut v));
    let keys: Vec<&Value> = v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["key"])
        .collect();
    assert_eq!(keys, ["ui.mouse", "quota.save_order"]);
    let options = v["rows"][1]["options"].as_array().unwrap();
    assert_eq!(options.len(), 1);
    assert_eq!(options[0]["label"]["key"], "value.vendor.google");
}

#[test]
fn the_display_text_scan_sees_every_field() {
    // §33: the scan above sees what a field holds only through the sample's value, and `None`,
    // `[]` and `{}` encode the same whatever they would hold: a new `Option<DisplayText>` field
    // whose sample is `None` would pass it. Struct literals name every field, so a new field
    // reaches these samples, and here none may stay empty, the sub-samples inside them
    // (`ParamSpec`, `ChoiceOption`, `EnvVar`, `EngineHealth`, `LimitRow`, `GoalStatus`,
    // `TodoBrief`, ...) included.
    for (what, v, may_be_empty) in display_text_free() {
        let mut empty = Vec::new();
        empty_places(&v, "", &mut empty);
        empty.sort();
        assert_eq!(
            empty, may_be_empty,
            "{what}: the sample leaves these empty, so the DisplayText scan cannot see what \
             they hold; give each a value"
        );
    }
    // A field must also be on the wire to be scanned: §27.1 writes `None` as `null`, so no serde
    // attribute in the contract skips a field when encoding or flattens one (a flattened `None`
    // writes no key at all). Nor one that encodes a field or type through another type (`with`,
    // `into`): schemars takes that type's schema, so a `DisplayText` behind it would get past the
    // compile-time check. And no schemars attribute: `skip`, `with` and `schema_with` hide a
    // field's type from the compile-time check, as a serde `skip` does.
    const OFF_WIRE: [&str; 6] = [
        "skip",
        "skip_serializing",
        "skip_serializing_if",
        "flatten",
        "with",
        "into",
    ];
    //
    // One exception, the fields added after the contract was fixed (§27.1 '판 고정 뒤 더한 칸'):
    // each writes no key while it is `None`, because a peer built before it refuses the key,
    // `null` included. Each sample holds a value, so the field is on the wire wherever a scan
    // looks; `StatusJson.stalled` is in a type the scan above covers, which finds it filled there.
    const SKIP_NONE: &str = r#"#[serde(default, skip_serializing_if = "Option::is_none")]"#;
    assert!(
        samples::status_json().stalled.is_some(),
        "StatusJson sample"
    );
    // The other exception, the two folders added later: the top writes no key.
    const SKIP_TOP: &str = r#"#[serde( default = "crate::defaults::top_folder", skip_serializing_if = "crate::json::is_top_folder", serialize_with = "crate::json::folder", deserialize_with = "crate::json::folder_from" )] pub cwd: String,"#;
    let (mut seen, mut later, mut folders) = (0, 0, 0);
    for (path, text) in contract_sources() {
        let lines: Vec<&str> = text.lines().collect();
        for (line, attr) in serde_attributes(&text) {
            seen += 1;
            assert!(
                !attr.contains("schemars("),
                "{path}:{line}: `{attr}`: a schemars attribute can hide a field's type from the \
                 compile-time check"
            );
            let field = lines.get(line).map(|l| l.trim());
            if lines[line - 1].trim() == SKIP_NONE
                && ADDED_LATER.contains(&(path.as_str(), field.unwrap_or_default()))
            {
                later += 1;
                continue;
            }
            let with_field = lines[line - 1..].iter().take(attr.lines().count() + 1);
            if with_field.map(|l| l.trim()).collect::<Vec<_>>().join(" ") == SKIP_TOP {
                folders += 1;
                continue;
            }
            let off_wire = attr
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .find(|w| OFF_WIRE.contains(w));
            assert!(
                off_wire.is_none(),
                "{path}:{line}: `{attr}` skips, flattens or re-types a field, so the scan or the \
                 compile-time check may not see it (§27.1 writes `None` as `null`)"
            );
        }
    }
    assert!(seen > 0, "the attribute scan found nothing");
    assert_eq!(folders, 2, "`JUnitCheck.cwd` and `PackageSpec.cwd`");
    assert_eq!(
        later,
        ADDED_LATER.len(),
        "a field added later lost `{SKIP_NONE}`"
    );
}

/// The serde, schemars and `cfg_attr` attributes of a source file, with their line numbers:
/// each `#[serde(`, `#[schemars(` and `#[cfg_attr(` before any `//` on its line, up to its `)]`.
/// String literals are emptied, so that a value (`rename = "skip"`) is not read as a word.
fn serde_attributes(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut start = 0;
    for (n, line) in text.split_inclusive('\n').enumerate() {
        let code = line.find("//").map_or(line, |c| &line[..c]);
        for (at, _) in code.match_indices("#[") {
            let rest = &text[start + at..];
            if !["#[serde(", "#[schemars(", "#[cfg_attr("]
                .iter()
                .any(|p| rest.starts_with(p))
            {
                continue;
            }
            let (mut attr, mut chars, mut quoted) = (String::new(), rest.chars(), false);
            while let Some(c) = chars.next() {
                if quoted {
                    match c {
                        '\\' => {
                            chars.next();
                        }
                        '"' => {
                            attr.push(c);
                            quoted = false;
                        }
                        _ => {}
                    }
                } else if c == '"' {
                    attr.push(c);
                    quoted = true;
                } else {
                    attr.push(c);
                    if attr.ends_with(")]") {
                        break;
                    }
                }
            }
            out.push((n + 1, attr));
        }
        start += line.len();
    }
    out
}

#[test]
fn no_contract_name_for_what_the_isolation_decision_removed() {
    // §33 scope note: the 2026-12-09 isolation decision removed the isolation mode
    // (`IsolationMode`), the confirmation code (`IdentityChallenge`, `identity_confirm`) and the
    // Claude sandbox premise, and the contract has no field, enum or value for them. Every
    // contract name is spelled in its sources (a Rust name, a serde `rename`, an `as_str`
    // value) and `status_schema.json` is made from them, so each name in a line (a run of
    // letters, digits and `_.-:`) is folded to lower-case letters and digits and searched:
    // `IdentityConfirm`, `identity_confirm`, `identity.confirm` and `sandbox_backend` all match,
    // and so does a comment, but separate words do not run together (`tabs and boxes`). agy's
    // `--sandbox` flag stays, but in its adapter. Not covered: another word for the same thing,
    // a name built by a macro or split across lines, and the Mock scenarios (orch-mock's lane).
    const REMOVED: [&str; 4] = [
        "isolationmode",
        "identitychallenge",
        "identityconfirm",
        "sandbox",
    ];
    let schema = Path::new(env!("CARGO_MANIFEST_DIR")).join("status_schema.json");
    let mut files = contract_sources();
    files.push((
        "status_schema.json".to_owned(),
        std::fs::read_to_string(schema).unwrap(),
    ));
    for (path, text) in files {
        for (n, line) in text.lines().enumerate() {
            for word in line.split(|c: char| !(c.is_alphanumeric() || "_.-:".contains(c))) {
                let folded: String = word
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .flat_map(char::to_lowercase)
                    .collect();
                for name in REMOVED {
                    assert!(
                        !folded.contains(name),
                        "{path}:{}: names `{name}`, which the 2026-12-09 isolation decision \
                         removed (DESIGN.md §33): {line}",
                        n + 1
                    );
                }
            }
        }
    }
}

#[test]
fn an_action_spec_is_exactly_one_of_action_query_and_copy() {
    let mut m = obj(&samples::action_spec());
    m.insert("query".into(), Value::String("diff".into()));
    let err = decodes::<ActionSpec>(&m).unwrap_err();
    assert!(err.contains("exactly one"), "{err}");
    m.insert("action".into(), Value::Null);
    decodes::<ActionSpec>(&m).unwrap();
    m.insert("query".into(), Value::Null);
    assert!(
        decodes::<ActionSpec>(&m)
            .unwrap_err()
            .contains("exactly one")
    );
}

#[test]
fn proof_open_takes_only_an_artifact_id_and_replan_is_human_only() {
    // §33, §31 I2 and I5: proof_open names an engine artifact, never a path or a command.
    let open = samples::action_params_all()
        .into_iter()
        .find(|p| matches!(p, ActionParams::ProofOpen { .. }))
        .unwrap();
    let keys: Vec<String> = obj(&open).keys().cloned().collect();
    assert_eq!(keys, ["artifact_id", "kind"]);
    assert!(ActionKind::HoldAcceptReplan.always_human_only());
    assert!(!ActionKind::OneWayApprove.always_human_only());
    // Every action with params has its variant, with the action's own name as the tag.
    let tags: Vec<String> = samples::action_params_all()
        .iter()
        .map(|p| obj(p)["kind"].as_str().unwrap().to_owned())
        .collect();
    let actions: Vec<&str> = ActionKind::ALL.iter().map(|a| a.as_str()).collect();
    assert_eq!(tags, actions);
}

#[test]
fn proof_open_answers_one_path_and_nothing_beside_it() {
    // §33, §27.5 proof_open and §31 I4, I5: the answer is the path of one file the engine made in
    // its state folder, with no command, argv or text beside it for the screen to run or show.
    let path = samples::action_result_all()
        .into_iter()
        .find(|r| matches!(r, ActionResult::ProofFilePath { .. }))
        .unwrap();
    let m = obj(&path);
    let keys: Vec<&str> = m.keys().map(String::as_str).collect();
    assert_eq!(keys, ["kind", "path"]);
    assert_eq!(m["kind"], "proof_file_path");
    assert!(m["path"].is_string());
}

#[test]
fn the_quality_strategy_names_of_section_33_exist() {
    let actions: Vec<&str> = ActionKind::ALL.iter().map(|a| a.as_str()).collect();
    for a in [
        "blueprint_set_playbook",
        "lesson_accept",
        "lesson_dismiss",
        "proof_open",
        "proof_rerun",
        "proof_fix_card",
        "arena_pick",
        "arena_drop_graft",
        "hold_accept_replan",
        "hillclimb_decide",
        "one_way_approve",
        "one_way_hold",
    ] {
        assert!(actions.contains(&a), "action {a}");
    }
    let todo: Vec<&str> = TodoKind::ALL.iter().map(|t| t.as_str()).collect();
    for t in [
        "lesson_suggest",
        "proof_failed",
        "arena_result",
        "one_way_review",
        "hillclimb_decision",
        "unhold",
    ] {
        assert!(todo.contains(&t), "todo kind {t}");
    }
    let events: Vec<String> = samples::ux_event_body_all()
        .iter()
        .map(|b| obj(b)["kind"].as_str().unwrap().to_owned())
        .collect();
    for e in [
        "proof_ready",
        "lesson_suggested",
        "premise_review_started",
        "arena_started",
        "arena_decided",
    ] {
        assert!(events.iter().any(|x| x == e), "event {e}");
    }
    for q in [
        "proof",
        "proof_text",
        "lesson",
        "lessons",
        "arena",
        "feature_maps",
    ] {
        assert!(QUERIES.contains(&q), "query {q}");
    }
    assert_eq!(
        serde_json::to_value(Outcome::NegativeResult).unwrap(),
        "negative_result"
    );
    assert!(ActivityVerb::ALL.contains(&ActivityVerb::Proving));
    assert!(ActivityVerb::ALL.contains(&ActivityVerb::PremiseReview));
}

#[test]
fn every_number_field_refuses_nan_and_infinity_when_encoding() {
    samples::check_every_number_field();
}

#[test]
fn an_action_request_names_the_action_of_its_params() {
    let mut m = obj(&samples::action_request());
    assert_eq!(m["action"], "phase0_start");
    m.insert("action".into(), Value::String("stop".into()));
    let err = decodes::<ActionRequest>(&m).unwrap_err();
    assert!(
        err.contains("params are for phase0_start, the request is stop"),
        "{err}"
    );
    for p in samples::action_params_all() {
        let mut m = obj(&samples::action_request());
        m.insert("action".into(), Value::String(p.action().as_str().into()));
        m.insert("params".into(), serde_json::to_value(&p).unwrap());
        decodes::<ActionRequest>(&m).unwrap();
    }
}

#[test]
fn the_section_27_14_extensions_exist() {
    // §27.14 '액션·질의 확장': actions, the `hold_ask_ai` answer, queries and setting keys.
    let actions: Vec<&str> = ActionKind::ALL.iter().map(|a| a.as_str()).collect();
    for a in [
        "hold_ask_ai",
        "card_set_model",
        "goal_set_models",
        "undo_goal",
        "skill_set_excluded",
        "skills_confirm",
        "settings_set_list",
        "settings_pin",
    ] {
        assert!(actions.contains(&a), "action {a}");
        if a != "skills_confirm" {
            let kind = *ActionKind::ALL.iter().find(|k| k.as_str() == a).unwrap();
            assert!(!kind.always_human_only(), "{a} is not always human-only");
        }
        // Every action has its label key (§27.12 `action.<kind>.label`), with no args.
        let label = format!("action.{a}.label");
        let key = MessageKey::ALL
            .into_iter()
            .find(|m| m.as_str() == label)
            .unwrap_or_else(|| panic!("{label}"));
        assert!(
            key.args().is_empty() && key.text_args().is_empty(),
            "{label}"
        );
    }
    let results: Vec<String> = samples::action_result_all()
        .iter()
        .map(|r| obj(r)["kind"].as_str().unwrap().to_owned())
        .collect();
    assert!(results.contains(&"cause_explain".to_owned()));
    for q in ["doctor", "skills", "autocomplete", "feature_maps"] {
        assert!(QUERIES.contains(&q), "query {q}");
    }
    let settings: Vec<&str> = SettingKey::ALL.iter().map(|k| k.as_str()).collect();
    for k in [
        "ui.mouse",
        "quota.save_order",
        "credits.api_daily_cap_usd",
        "credits.api_use_when",
        "skills.auto_scan",
        "parser.enabled",
        "parser.pins",
    ] {
        assert!(settings.contains(&k), "setting {k}");
        let label = format!("setting.{k}");
        assert!(
            MessageKey::ALL.iter().any(|m| m.as_str() == label),
            "{label}"
        );
    }
    // §27.14 'FailureDiagnosis 확장' and 'Blueprint·PlanPreview 확장': the keys are on the wire.
    let has = |v: serde_json::Map<String, serde_json::Value>, keys: &[&str]| {
        for k in keys {
            assert!(v.contains_key(*k), "{k}");
        }
    };
    has(
        obj(&samples::failure_diagnosis()),
        &[
            "blocked_dependents",
            "recommended_route",
            "recommended_reason",
            "premise_report",
            "same_gate",
        ],
    );
    has(
        obj(&samples::blueprint()),
        &["field_origins", "eta", "applied_skills"],
    );
    has(
        obj(&samples::plan_preview()),
        &["m1_eta", "total_eta", "limit_safety"],
    );
}

#[test]
fn a_brief_item_kind_is_a_todo_kind_or_another_word() {
    // §27.10 `kind: TodoKind | str`: a to-do kind decodes as one, any other word stays a word.
    for k in TodoKind::ALL {
        let v: BriefItemKind = serde_json::from_value(Value::String(k.as_str().into())).unwrap();
        assert_eq!(v, BriefItemKind::Todo(k));
    }
    let v: BriefItemKind = serde_json::from_value(Value::String("weekly_digest".into())).unwrap();
    assert_eq!(v, BriefItemKind::Other("weekly_digest".into()));
    assert_eq!(
        serde_json::to_value(&v).unwrap(),
        Value::String("weekly_digest".into())
    );
    serde_json::from_value::<BriefItemKind>(Value::Bool(true)).unwrap_err();
}

/// The message key of this name; panics on a name that is not a key.
fn key(name: &str) -> MessageKey {
    MessageKey::ALL
        .into_iter()
        .find(|k| k.as_str() == name)
        .unwrap_or_else(|| panic!("no key {name}"))
}

/// The part after `prefix` of every key that starts with it.
fn key_suffixes(prefix: &str) -> BTreeSet<&'static str> {
    MessageKey::ALL
        .iter()
        .filter_map(|k| k.as_str().strip_prefix(prefix))
        .collect()
}

#[test]
fn setting_shapes_follow_the_keys() {
    // §27.10 '목록·맵 설정 값': `quota.save_order` is the one list key and `parser.pins` the one
    // map key; every other key holds one `Scalar` in `value`.
    let of = |shape: SettingShape| -> Vec<&str> {
        SettingKey::ALL
            .iter()
            .filter(|k| k.shape() == shape)
            .map(|k| k.as_str())
            .collect()
    };
    assert_eq!(of(SettingShape::List), ["quota.save_order"]);
    assert_eq!(of(SettingShape::Map), ["parser.pins"]);
    assert_eq!(of(SettingShape::Scalar).len(), SettingKey::ALL.len() - 2);
}

#[test]
fn the_worker_limit_is_auto_or_a_whole_number_and_any_change_is_an_ordinary_one() {
    // §27.10 `memory.max_workers`: one scalar, the word `auto` or a whole number; both travel in
    // `value` as they are, and each has its label. Raising the limit weakens nothing (the memory
    // protection still applies), so there is no `confirm.setting.*` line for it: the ordinary
    // modal shows the row's name (§27.12).
    let k = SettingKey::MemoryMaxWorkers;
    assert_eq!(k.shape(), SettingShape::Scalar);
    for value in [Scalar::Str("auto".into()), Scalar::Int(3)] {
        let set = ActionParams::SettingsSet { key: k, value };
        let back: ActionParams =
            serde_json::from_value(serde_json::to_value(&set).unwrap()).unwrap();
        assert_eq!(back, set);
        assert_eq!(
            set.confirm_need(ConfirmState::default()),
            ConfirmNeed::Enter
        );
    }
    assert!(key("value.max_workers.auto").args().is_empty());
    assert_eq!(key("value.max_workers.up_to").args(), ["value"]);
    assert!(
        key_suffixes("confirm.setting.")
            .iter()
            .all(|s| !s.starts_with("memory.")),
        "no change of the limit weakens a protection"
    );
}

#[test]
fn blueprint_hold_names_the_goal_whose_countdown_it_stops() {
    // §27.5 `blueprint_hold`: unlike `launch_hold`, the goal is a parameter.
    let hold = ActionParams::BlueprintHold {
        goal_id: "G1".into(),
    };
    assert_eq!(hold.action(), ActionKind::BlueprintHold);
    let v = serde_json::to_value(&hold).unwrap();
    assert_eq!(v, json!({"kind": "blueprint_hold", "goal_id": "G1"}));
    assert_eq!(serde_json::from_value::<ActionParams>(v).unwrap(), hold);
    let err = serde_json::from_value::<ActionParams>(json!({"kind": "blueprint_hold"}));
    assert!(
        err.unwrap_err()
            .to_string()
            .contains("missing field `goal_id`")
    );
}

#[test]
fn list_and_map_options_are_labelled_without_text() {
    // §27.10, §27.12: a save-order option is a vendor's name (`value.vendor.<vendor>`, one key per
    // vendor), a pin option an offering id or the parser's own choice; the role is in the
    // option's `entry`, never in a label arg.
    let vendors = key_suffixes("value.vendor.");
    assert!(!vendors.is_empty());
    for v in vendors {
        let k = key(&format!("value.vendor.{v}"));
        assert!(k.args().is_empty() && k.text_args().is_empty(), "{v}");
    }
    let offering = key("value.offering");
    assert_eq!(
        (offering.args(), offering.text_args()),
        (&["offering_id"][..], &[][..])
    );
    let auto = key("value.pin_auto");
    assert!(auto.args().is_empty() && auto.text_args().is_empty());
    // The confirm title of both actions is the row's name, which takes no args.
    for k in [SettingKey::QuotaSaveOrder, SettingKey::ParserPins] {
        let title = key(&format!("setting.{}", k.as_str()));
        assert!(
            title.args().is_empty() && title.text_args().is_empty(),
            "{k:?}"
        );
    }
}

#[test]
fn settings_requests_and_rows_decode_whatever_the_shape() {
    // The shape rule is the engine's (it answers `rejected`, `error.bad_request`) and the Mock
    // tests', not the decoder's, so the change stays additive (note 20261212-setting-lists.md):
    // a later decode-time refusal of these needs a breaking note.
    let request = |params: Value| {
        let mut m = obj(&samples::action_request());
        m.insert("action".into(), params["kind"].clone());
        m.insert("params".into(), params);
        decodes::<ActionRequest>(&m)
    };
    let set = request(json!({"kind": "settings_set", "key": "parser.pins", "value": "agy-a"}));
    assert_eq!(
        set.unwrap().params,
        ActionParams::SettingsSet {
            key: SettingKey::ParserPins,
            value: Scalar::Str("agy-a".into()),
        }
    );
    let list = request(json!({"kind": "settings_set_list", "key": "ui.mouse", "values": ["s"]}));
    assert_eq!(
        list.unwrap().params,
        ActionParams::SettingsSetList {
            key: SettingKey::UiMouse,
            values: vec!["s".into()],
        }
    );
    // A pin names its offering or `null`, which unpins; leaving the key out is refused, so a
    // request that forgets it cannot unpin silently.
    let unpin = request(json!({"kind": "settings_pin", "role": "verify", "offering_id": null}));
    assert_eq!(
        unpin.unwrap().params,
        ActionParams::SettingsPin {
            role: "verify".into(),
            offering_id: None,
        }
    );
    let err = request(json!({"kind": "settings_pin", "role": "verify"})).unwrap_err();
    assert!(err.contains("missing field `offering_id`"), "{err}");
    // A scalar row that also carries a list decodes.
    let mut row = obj(&samples::setting_row_list());
    row.insert("key".into(), json!("ui.mouse"));
    row.insert("value".into(), json!(true));
    let r = decodes::<SettingRow>(&row).unwrap();
    assert_eq!((r.key, r.list.len()), (SettingKey::UiMouse, 1));
    // A row written before `list`, `map` and `entry` decodes with the defaults ...
    let old = json!({
        "key": "ui.mouse",
        "scope": null,
        "value": true,
        "options": [{"value": true, "label": {"key": "value.on"}, "security": "neutral"}],
        "disabled_reason": null,
    });
    let r: SettingRow = serde_json::from_value(old).unwrap();
    assert!(r.list.is_empty() && r.map.is_empty() && r.options[0].entry.is_none());
    // ... and the encoder writes them, so a scalar row says it has no list and no map.
    let back = obj(&r);
    assert_eq!((&back["list"], &back["map"]), (&json!([]), &json!({})));
    let option = back["options"][0].as_object().unwrap();
    assert_eq!(option.get("entry"), Some(&Value::Null));
}

#[test]
fn the_doctor_answer_and_its_checks() {
    // §27.10 '감지와 doctor 점검 항목' and §27.14: the read-only query `doctor` answers a
    // `DoctorReport`; its codes, their levels and fixes are the ones DESIGN lists.
    assert!(QUERIES.contains(&"doctor"));
    let table: Vec<(&str, Level, bool)> = DOCTOR_CHECKS
        .iter()
        .map(|c| (c.code, c.level, c.has_fix))
        .collect();
    use Level::{High, Info, Warn};
    assert_eq!(
        table,
        [
            ("no_cli", High, true),
            ("no_route", High, true),
            ("git_missing", High, true),
            ("secrets_perms", High, true),
            ("login_missing", Warn, true),
            ("credential_expiring", Warn, true),
            ("cli_untested", Warn, false),
            ("cli_detect_only", Info, false),
            ("docker_unavailable", Info, false),
        ]
    );
    // High first, then warn, then info: findings of one level keep this order.
    let rank = |l: Level| match l {
        Level::High => 0,
        Level::Warn => 1,
        Level::Info => 2,
        other => panic!("no rank for {other:?}"),
    };
    assert!(
        DOCTOR_CHECKS
            .windows(2)
            .all(|w| rank(w[0].level) <= rank(w[1].level))
    );
    let codes: BTreeSet<&str> = DOCTOR_CHECKS.iter().map(|c| c.code).collect();
    assert_eq!(codes.len(), DOCTOR_CHECKS.len(), "a code twice");
    for c in &codes {
        for removed in ["isolation", "sandbox", "identity"] {
            assert!(!c.contains(removed), "{c}: no isolation check (2026-12-09)");
        }
    }
    // Each code has its check line, and its fix line exactly when it has a fix. Every check line
    // is a doctor code or the blocker-only `agent_terminal`, which has a fix (`Blocker.fix` is
    // not optional) and is no doctor code: the agent-app terminal cannot ask the doctor (§27.5).
    let (checks, fixes) = (key_suffixes("onboard.check."), key_suffixes("onboard.fix."));
    for c in DOCTOR_CHECKS {
        assert!(checks.contains(c.code), "onboard.check.{}", c.code);
        assert_eq!(fixes.contains(c.code), c.has_fix, "onboard.fix.{}", c.code);
    }
    let mut with_blocker = codes.clone();
    with_blocker.insert("agent_terminal");
    assert_eq!(checks, with_blocker);
    assert!(!codes.contains("agent_terminal") && fixes.contains("agent_terminal"));
    // Fixed args (§27.12): engine values only, and a line about one CLI names it.
    let want: [(&str, &[&str]); 9] = [
        ("no_cli", &[]),
        ("no_route", &[]),
        ("git_missing", &["min_version"]),
        ("secrets_perms", &["account"]),
        ("login_missing", &["harness"]),
        ("credential_expiring", &["harness"]),
        ("cli_untested", &["harness", "version"]),
        ("cli_detect_only", &["harness"]),
        ("docker_unavailable", &[]),
    ];
    for (code, args) in want {
        let has_fix = DOCTOR_CHECKS.iter().any(|c| c.code == code && c.has_fix);
        let lines = [Some("check"), has_fix.then_some("fix")];
        for family in lines.into_iter().flatten() {
            let k = key(&format!("onboard.{family}.{code}"));
            assert_eq!(
                (k.args(), k.text_args()),
                (args, &[][..]),
                "{family} {code}"
            );
        }
    }
}
