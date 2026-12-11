//! Every contract type, generically (DESIGN.md §27.1, §33): a sample with every optional field
//! set and every list non-empty round-trips unchanged; an unknown key, a missing required key
//! and a struct field given twice are refused; a key with a default may be left out. Then the
//! structural checks of §33: no `DisplayText` reachable from `ActionSpec`, `CommandSpec`,
//! `TargetRef` or `StatusJson`, and the quality-strategy actions, to-do kinds, events and
//! queries exist.

mod common;

use common::checks::{decodes, obj};
use common::samples;
use orch_contract::*;
use serde_json::Value;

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

#[test]
fn no_display_text_where_the_screens_act_or_scripts_read() {
    // §27.2 rule (4), §31 I4. The samples fill every optional field and list, so a DisplayText
    // anywhere inside these types would show up as an object with `tainted`.
    let probe = serde_json::to_value(samples::message_ref()).unwrap();
    assert!(
        has_display_text(&probe),
        "the probe must see a DisplayText where there is one"
    );
    for (what, v) in [
        (
            "ActionSpec",
            serde_json::to_value(samples::action_spec()).unwrap(),
        ),
        (
            "CommandSpec",
            serde_json::to_value(samples::command_spec()).unwrap(),
        ),
        (
            "TargetRef",
            serde_json::to_value(TargetRef::new(ids::Kind::Card, "C00001").unwrap()).unwrap(),
        ),
        (
            "StatusJson",
            serde_json::to_value(samples::status_json()).unwrap(),
        ),
        (
            "ChoiceOption",
            serde_json::to_value(samples::choice_option()).unwrap(),
        ),
    ] {
        assert!(!has_display_text(&v), "{what} carries a DisplayText: {v}");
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
    ] {
        assert!(actions.contains(&a), "action {a}");
        if a != "skills_confirm" {
            let kind = *ActionKind::ALL.iter().find(|k| k.as_str() == a).unwrap();
            assert!(!kind.always_human_only(), "{a} is not always human-only");
        }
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
