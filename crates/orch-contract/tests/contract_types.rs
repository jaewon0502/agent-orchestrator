//! Every contract type, generically (DESIGN.md §27.1, §33): a sample with every optional field
//! set and every list non-empty round-trips unchanged; an unknown key, a missing required key
//! and a struct field given twice are refused; a key with a default may be left out. Then the
//! structural checks of §33: no `DisplayText` reachable from `ActionSpec`, `CommandSpec`,
//! `TargetRef` or `StatusJson`, and the quality-strategy actions, to-do kinds, events and
//! queries exist.

mod common;

use common::samples;
use orch_contract::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::fmt::Debug;

fn obj<T: Serialize>(v: &T) -> Map<String, Value> {
    match serde_json::to_value(v).expect("encode") {
        Value::Object(m) => m,
        other => panic!("not an object: {other}"),
    }
}

fn decodes<T: DeserializeOwned>(m: &Map<String, Value>) -> Result<T, String> {
    serde_json::from_value(Value::Object(m.clone())).map_err(|e| e.to_string())
}

pub fn check_struct<T>(sample: &T, defaulted: &[&str])
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let name = std::any::type_name::<T>();
    let text = serde_json::to_string(sample).expect("encode");
    let back: T = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}\n{text}"));
    assert_eq!(&back, sample, "{name} round trip");

    let m = obj(sample);
    let mut extra = m.clone();
    extra.insert("zz_unknown".into(), Value::Bool(true));
    let err = decodes::<T>(&extra).expect_err(&format!("{name} took an unknown key"));
    assert!(err.contains("unknown field"), "{name}: {err}");

    for k in m.keys() {
        let mut less = m.clone();
        less.remove(k);
        let got = decodes::<T>(&less);
        if defaulted.contains(&k.as_str()) {
            got.unwrap_or_else(|e| panic!("{name}.{k} has a default but: {e}"));
        } else {
            let err = got.expect_err(&format!("{name} decoded without required `{k}`"));
            // ActionSpec without its one target fails its own rule instead.
            let rule = err.contains("exactly one of action, query and copy");
            assert!(err.contains("missing field") || rule, "{name}.{k}: {err}");
        }
    }

    let (k, v) = m.iter().next().expect("a field");
    let twice = format!("{{{}:{},{}", Value::String(k.clone()), v, &text[1..]);
    let err = serde_json::from_str::<T>(&twice).expect_err(&format!("{name}: `{k}` twice"));
    assert!(err.to_string().contains("duplicate field"), "{name}: {err}");
}

pub fn check_union<U>(all: &[U], defaulted: &[&[&str]])
where
    U: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let name = std::any::type_name::<U>();
    let mut tags = Vec::new();
    assert_eq!(all.len(), defaulted.len());
    for (v, defaulted) in all.iter().zip(defaulted) {
        let text = serde_json::to_string(v).expect("encode");
        let back: U = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}\n{text}"));
        assert_eq!(&back, v, "{name} round trip");
        let m = obj(v);
        let tag = m
            .get("kind")
            .and_then(Value::as_str)
            .expect("kind tag")
            .to_owned();
        assert!(!tags.contains(&tag), "{name}: tag {tag} twice");
        tags.push(tag.clone());

        let mut extra = m.clone();
        extra.insert("zz_unknown".into(), Value::Bool(true));
        let err = decodes::<U>(&extra).expect_err(&format!("{name}: unknown key in {text}"));
        assert!(err.contains("unknown field"), "{name}: {err}");

        let mut untagged = m.clone();
        untagged.remove("kind");
        decodes::<U>(&untagged).expect_err(&format!("{name}: no kind in {text}"));

        for k in m.keys().filter(|k| *k != "kind") {
            let mut less = m.clone();
            less.remove(k);
            let got = decodes::<U>(&less);
            if defaulted.contains(&k.as_str()) {
                got.unwrap_or_else(|e| panic!("{name} {tag}.{k} has a default but: {e}"));
            } else {
                let err = got.expect_err(&format!("{name} {tag} decoded without `{k}`"));
                assert!(err.contains("missing field"), "{name} {tag}.{k}: {err}");
            }
            let twice = format!("{{{}:{},{}", Value::String(k.clone()), m[k], &text[1..]);
            let err =
                serde_json::from_str::<U>(&twice).expect_err(&format!("{name} {tag}: `{k}` twice"));
            assert!(
                err.to_string().contains("duplicate field"),
                "{name} {tag}.{k}: {err}"
            );
        }

        let mut wrong = m.clone();
        wrong.insert("kind".into(), Value::String("zz_unknown".into()));
        decodes::<U>(&wrong).expect_err(&format!("{name}: unknown kind"));
    }
}

pub fn check_enum<E>(all: &[(E, &str)])
where
    E: Serialize + DeserializeOwned + PartialEq + Debug + Copy,
{
    let name = std::any::type_name::<E>();
    let mut seen = std::collections::BTreeSet::new();
    for (v, s) in all {
        assert!(seen.insert(*s), "{name}: value {s} twice");
        assert_eq!(
            serde_json::to_value(v).unwrap(),
            Value::String((*s).to_owned()),
            "{name}"
        );
        assert_eq!(
            &serde_json::from_value::<E>(Value::String((*s).to_owned())).unwrap(),
            v
        );
    }
    serde_json::from_value::<E>(Value::String("zz_unknown".into()))
        .expect_err(&format!("{name} took an unknown value"));
}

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

pub fn refuses_to_encode<T: Serialize>(what: &str, v: &T) {
    match serde_json::to_string(v) {
        Ok(_) => panic!("{what}: a non-finite number encoded"),
        Err(e) => assert!(
            e.to_string().contains("is not a JSON number"),
            "{what}: {e}"
        ),
    }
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
