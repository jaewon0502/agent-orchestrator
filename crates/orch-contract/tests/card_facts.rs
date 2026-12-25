//! The card facts of change note `20261224-card-facts.md`: the fixed list of reasons why an
//! unfinished card does not move (DESIGN.md §27.3 `StallReason`), and the fields on `CardRow`,
//! `AttemptBrief` and `StatusJson` read by a peer built before them, and the other way round
//! (§27.1 '판 고정 뒤 더한 칸').

mod common;

use common::samples;
use orch_contract::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// The list by hand: whose matter each reason is, and whether it names another card. The engine
/// gives each of them (`manager/stall.rs`), except `worker_limit`, which comes with the setting
/// `memory.max_workers`.
const REASONS: [(&str, &str, bool); 33] = [
    ("held_strikes", "implementation", false),
    ("held_infra", "environment", false),
    ("lease_lost", "environment", false),
    ("retry_at", "environment", false),
    ("no_route", "environment", false),
    ("waiting_env", "environment", false),
    ("environment_check_failed", "environment", false),
    ("baseline_unusable", "environment", false),
    ("worker_unavailable", "environment", false),
    ("admission", "environment", false),
    ("merge_queue_stopped", "environment", false),
    ("repo_changed", "environment", false),
    ("no_cross_verifier", "environment", false),
    ("held_overlap", "order", false),
    ("goal_not_active", "order", false),
    ("dependency", "order", true),
    ("awaits_build", "order", true),
    ("lineage_held", "order", false),
    ("behind", "order", true),
    ("merge_queue_full", "order", false),
    ("undo_checks", "order", false),
    ("held_human_undo", "person", false),
    ("held_one_way", "person", false),
    ("stopped", "person", false),
    ("paused", "person", false),
    ("worker_limit", "person", false),
    ("one_way_review", "person", false),
    ("mac_off", "person", false),
    ("held_card_problem", "card", false),
    ("held_blocked", "card", false),
    ("dependency_skipped", "card", true),
    ("no_build", "card", false),
    ("unreadable", "card", false),
];

fn read<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, String> {
    serde_json::from_value(v).map_err(|e| e.to_string())
}

#[test]
fn every_reason_has_its_class_and_only_some_name_a_card() {
    let known: Vec<(String, String, bool)> = StallCode::KNOWN
        .iter()
        .map(|c| {
            (
                c.as_str().to_owned(),
                c.class().expect("a known reason").as_str().to_owned(),
                c.names_a_card(),
            )
        })
        .collect();
    let want: Vec<(String, String, bool)> = REASONS
        .iter()
        .map(|&(r, c, card)| (r.to_owned(), c.to_owned(), card))
        .collect();
    assert_eq!(known, want);
    let words: BTreeSet<&str> = REASONS.iter().map(|r| r.0).collect();
    assert_eq!(words.len(), REASONS.len(), "a reason twice");
    let classes: BTreeSet<&str> = REASONS.iter().map(|r| r.1).collect();
    let all: BTreeSet<&str> = StallClass::KNOWN.iter().map(StallClass::as_str).collect();
    assert_eq!(classes, all, "every class has a reason");
    // Each hold kind has its reason, so a held card never goes without one.
    for kind in [
        HoldKind::Strikes,
        HoldKind::CardProblem,
        HoldKind::Blocked,
        HoldKind::Infra,
        HoldKind::Overlap,
        HoldKind::HumanUndo,
        HoldKind::OneWay,
    ] {
        let kind = serde_json::to_value(kind).unwrap();
        let reason = format!("held_{}", kind.as_str().unwrap());
        assert!(words.contains(reason.as_str()), "{reason}");
    }
}

#[test]
fn a_reason_or_class_of_a_newer_engine_is_read_and_kept() {
    // The screen still knows whose matter an unknown reason is, and what it reads it can write
    // again (`orch status --json` passes it on).
    for (class, reason, _) in REASONS.map(|(r, c, n)| (c, r, n)) {
        let v = json!({"class": class, "reason": reason, "blocked_by": null});
        let s: StallReason = read(v.clone()).unwrap();
        assert!(!matches!(s.reason, StallCode::Other(_)), "{reason}");
        assert!(!matches!(s.class, StallClass::Other(_)), "{class}");
        assert_eq!(serde_json::to_value(&s).unwrap(), v);
    }
    let v = json!({"class": "environment", "reason": "disk_slow", "blocked_by": null});
    let s: StallReason = read(v.clone()).unwrap();
    assert_eq!(
        (&s.class, &s.reason),
        (
            &StallClass::Environment,
            &StallCode::Other("disk_slow".into())
        )
    );
    assert_eq!((s.reason.class(), s.reason.names_a_card()), (None, false));
    assert_eq!(serde_json::to_value(&s).unwrap(), v);
    let v = json!({"class": "weather", "reason": "rain", "blocked_by": null});
    let s: StallReason = read(v.clone()).unwrap();
    assert_eq!(s.class, StallClass::Other("weather".into()));
    assert_eq!(serde_json::to_value(&s).unwrap(), v);
}

#[test]
fn a_reason_is_one_plain_word_both_ways() {
    // §27.1 '쓸 때도 같은 규칙'. `StatusJson` carries it, so no sentence can hide in it (§31 I4).
    let long = "a".repeat(65);
    for bad in ["", "two words", "Held", "a:b", "\u{1b}[31m", "가", &long] {
        for key in ["class", "reason"] {
            let mut v = json!({"class": "order", "reason": "behind", "blocked_by": null});
            v[key] = json!(bad);
            let err = read::<StallReason>(v).unwrap_err();
            assert!(err.contains("is not a word"), "{key} {bad:?}: {err}");
        }
        let mut s = samples::stall_reason();
        s.reason = StallCode::Other(bad.into());
        assert!(serde_json::to_value(&s).is_err(), "{bad:?}");
        let mut s = samples::stall_reason();
        s.class = StallClass::Other(bad.into());
        assert!(serde_json::to_value(&s).is_err(), "{bad:?}");
    }
    read::<StallCode>(json!(7)).unwrap_err();
}

#[test]
fn the_hold_and_the_worker_limit_have_their_labels() {
    // §27.12: the action and the setting are drawn by name, the options of the limit by theirs.
    assert_eq!(ActionKind::BlueprintHold.as_str(), "blueprint_hold");
    assert!(!ActionKind::BlueprintHold.always_human_only());
    assert_eq!(SettingKey::MemoryMaxWorkers.as_str(), "memory.max_workers");
    assert_eq!(SettingKey::MemoryMaxWorkers.shape(), SettingShape::Scalar);
    let args = |key: &str| {
        let m = MessageKey::ALL
            .into_iter()
            .find(|m| m.as_str() == key)
            .unwrap_or_else(|| panic!("{key}"));
        assert!(m.text_args().is_empty(), "{key}");
        m.args().to_vec()
    };
    assert!(args("action.blueprint_hold.label").is_empty());
    assert!(args("setting.memory.max_workers").is_empty());
    assert!(args("value.max_workers.auto").is_empty());
    assert_eq!(args("value.max_workers.up_to"), ["value"]);
}

#[test]
fn of_the_actions_of_screens_0_to_3_only_the_blueprint_hold_names_its_goal_in_the_params() {
    // §27.5 '목표를 매개변수로 받지 않는 액션': 3 of phase0, 7 of blueprint, 4 of prepare and 5
    // of launch take the goal from `target`. `phase0_start` has no goal yet.
    let mut by_target = std::collections::BTreeMap::new();
    let mut by_params = Vec::new();
    for p in samples::action_params_all() {
        let kind = p.action().as_str();
        let screen = kind.split('_').next().unwrap();
        if !["phase0", "blueprint", "prepare", "launch"].contains(&screen) || kind == "phase0_start"
        {
            continue;
        }
        if serde_json::to_value(&p).unwrap().get("goal_id").is_some() {
            by_params.push(kind);
        } else {
            *by_target.entry(screen).or_insert(0) += 1;
        }
    }
    assert_eq!(by_params, ["blueprint_hold"]);
    let want = [
        ("blueprint", 7),
        ("launch", 5),
        ("phase0", 3),
        ("prepare", 4),
    ];
    assert_eq!(by_target, want.into());
}

/// `CardRow` as a peer built before this note reads it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct CardRowBefore {
    card_id: String,
    goal_id: String,
    lineage_id: String,
    lineage_name: DisplayText,
    title: DisplayText,
    kind: CardKind,
    playbook: PlaybookKind,
    milestone: Option<Milestone>,
    state: CardState,
    activity: Option<ActivityLine>,
    attempt_id: Option<String>,
    attempt_mode: Option<AttemptMode>,
    #[serde(default)]
    arena_peer: Option<String>,
    #[serde(default)]
    one_way: Vec<OneWayKind>,
    route: Option<String>,
    model: Option<ModelInfo>,
    place: Option<String>,
    elapsed_s: Option<u64>,
    hold: Option<HoldBrief>,
}

/// `AttemptBrief` as a peer built before this note reads it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct AttemptBriefBefore {
    attempt_id: String,
    route: String,
    model: ModelInfo,
    outcome: Outcome,
    check_stage: Option<String>,
    failed_tests: Vec<DisplayText>,
    verdict: Option<VerdictValue>,
    verdict_model: Option<ModelInfo>,
    diversity: Option<JudgeDiversity>,
    started_at: f64,
    duration_s: u64,
    mode: AttemptMode,
}

/// `StatusJson` as a script built before this note reads it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StatusJsonBefore {
    contract_version: String,
    at: f64,
    engine: EngineHealth,
    modes: Modes,
    counters: Counters,
    limits: Vec<LimitRow>,
    goals: Vec<GoalStatus>,
    todo: Vec<TodoBrief>,
}

/// `full` with a value in each of `keys` and `empty` the same without: `empty` writes none of the
/// keys and the old reader takes it, `null` and a missing key both read as `empty`, and the old
/// reader refuses each key whatever it holds.
fn added_later<T, Before>(full: &T, empty: &T, keys: &[&str])
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    Before: serde::de::DeserializeOwned + std::fmt::Debug,
{
    let with = serde_json::to_value(full).unwrap();
    let without = serde_json::to_value(empty).unwrap();
    assert_eq!(&read::<T>(with.clone()).unwrap(), full);
    assert_eq!(&read::<T>(without.clone()).unwrap(), empty);
    read::<Before>(without.clone()).unwrap();
    let mut nulls = without.clone();
    for k in keys {
        assert!(without.get(*k).is_none(), "{k} is written while empty");
        nulls[*k] = Value::Null;
        for v in [&with[*k], &Value::Null] {
            let mut one = without.clone();
            one[*k] = v.clone();
            let err = read::<Before>(one).unwrap_err();
            assert!(err.contains(&format!("unknown field `{k}`")), "{err}");
        }
    }
    assert_eq!(&read::<T>(nulls).unwrap(), empty);
}

#[test]
fn an_older_peer_reads_rows_without_the_facts_and_refuses_any_of_them() {
    let full = samples::card_row();
    let empty = CardRow {
        hold_reason: None,
        retry_at: None,
        stall: None,
        eta: None,
        size_raised: None,
        cause_ask: None,
        ..full.clone()
    };
    added_later::<_, CardRowBefore>(&full, &empty, &["hold_reason", "retry_at", "stall"]);
    // The same inside what the engine sends to a peer of another contract version.
    let event = UxEvent {
        body: UxEventBody::CardUpsert {
            card: empty.clone(),
        },
        ..samples::ux_event()
    };
    let v = serde_json::to_value(&event).unwrap();
    read::<CardRowBefore>(v["body"]["card"].clone()).unwrap();
    let mut snapshot = samples::snapshot();
    snapshot.cards = vec![empty];
    let v = serde_json::to_value(&snapshot).unwrap();
    read::<CardRowBefore>(v["cards"][0].clone()).unwrap();

    let full = samples::attempt_brief();
    let empty = AttemptBrief {
        failed_tests_left_out: None,
        ..full.clone()
    };
    added_later::<_, AttemptBriefBefore>(&full, &empty, &["failed_tests_left_out"]);

    let full = samples::status_json();
    let empty = StatusJson {
        stalled: None,
        ..full.clone()
    };
    added_later::<_, StatusJsonBefore>(&full, &empty, &["stalled"]);
}

#[test]
fn an_upsert_replaces_the_facts_of_a_card() {
    // The reducer takes the whole row, so a fact that no longer holds goes with the next one.
    let mut before = samples::snapshot();
    before.cards = vec![samples::card_row()];
    let moving = CardRow {
        hold_reason: None,
        retry_at: None,
        stall: None,
        eta: None,
        size_raised: None,
        cause_ask: None,
        ..samples::card_row()
    };
    let event = UxEvent {
        run_id: before.run_id.clone(),
        seq: before.seq + 1,
        at: before.at,
        body: UxEventBody::CardUpsert {
            card: moving.clone(),
        },
    };
    assert_eq!(reduce(&before, &event).unwrap().cards, [moving]);
}

#[cfg(feature = "schema")]
#[test]
fn the_status_schema_requires_every_key_but_the_one_added_later() {
    let schema = status_schema();
    let keys: BTreeSet<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let required: BTreeSet<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let optional: Vec<&&str> = keys.difference(&required).collect();
    assert_eq!(optional, [&"stalled"]);
    // Inside it nothing is optional, and a reason is any plain word, not only a known one.
    assert_eq!(
        schema["$defs"]["StalledCard"]["required"],
        json!(["card_id", "goal_id", "retry_at", "stall"])
    );
    for name in ["StallClass", "StallCode"] {
        let def = &schema["$defs"][name];
        assert_eq!(
            (&def["type"], &def["pattern"]),
            (&json!("string"), &json!("^[a-z0-9_]{1,64}$")),
            "{name}"
        );
    }
}
