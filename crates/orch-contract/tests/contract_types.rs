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
use serde_json::Value;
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
    let mut seen = 0;
    for (path, text) in contract_sources() {
        for (line, attr) in serde_attributes(&text) {
            seen += 1;
            assert!(
                !attr.contains("schemars("),
                "{path}:{line}: `{attr}`: a schemars attribute can hide a field's type from the \
                 compile-time check"
            );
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
