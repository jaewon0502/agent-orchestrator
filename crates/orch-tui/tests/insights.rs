//! Read-only evidence queries, including replies for rows no longer on the board.
#[path = "support/queries.rs"]
mod queries;
use orch_contract::UxEventBody;
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use queries::{Recorder, record};
use serde_json::{Value, json};

fn with_queries(replies: Value) -> EngineLink<Recorder> {
    let mut snapshot = MockEngine::load("settings_default")
        .unwrap()
        .scenario_start();
    snapshot.contract_version = "99.0".into();
    let data = json!({"about":"Read-only evidence", "snapshot":snapshot, "queries":replies});
    record(MockEngine::from_json(&data.to_string()).unwrap())
}

#[test]
fn read_the_suggested_lesson_and_both_kinds_of_repository_history() {
    let mut link = record(MockEngine::load("s5_lesson_suggest").unwrap());
    let selected = link.lesson("N3").unwrap();
    let all = link.lessons(None).unwrap();
    assert_eq!(all[0], selected);
    assert_eq!(all[1].source, "setup");
    assert_eq!(all[1].occurrences, 0);
    assert_eq!(link.lessons(Some("R1")).unwrap(), all);
    assert_eq!(
        link.client_mut().sent,
        [
            ("lesson".into(), json!({"lesson_id":"N3"})),
            ("lessons".into(), json!({})),
            ("lessons".into(), json!({"repo_id":"R1"})),
        ]
    );
    // The fixture always returns N3, regardless of which item was selected.
    assert_eq!(link.lesson("N4"), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
}

#[test]
fn invalid_ids_never_leave_the_client_and_unknown_queries_keep_the_snapshot() {
    let mut link = with_queries(json!({}));
    assert_eq!(link.lesson("G1"), Err(LinkError::InvalidAction));
    assert_eq!(link.lessons(Some("")), Err(LinkError::InvalidAction));
    assert_eq!(link.arena("N3"), Err(LinkError::InvalidAction));
    assert_eq!(link.feature_maps("../R1"), Err(LinkError::InvalidAction));
    // Aliases would be echoed back under the canonical spelling and look foreign.
    assert_eq!(link.lesson("N03"), Err(LinkError::InvalidAction));
    assert_eq!(link.lessons(Some("R01")), Err(LinkError::InvalidAction));
    assert_eq!(link.arena("G01"), Err(LinkError::InvalidAction));
    assert_eq!(link.feature_maps("R01"), Err(LinkError::InvalidAction));
    assert!(link.client_mut().sent.is_empty());
    assert_eq!(link.feature_maps("R1"), Err(LinkError::UnknownQuery));
    assert!(link.snapshot().is_some());
}

#[test]
fn dismissed_lessons_remain_readable_after_the_count_is_reset() {
    let mut link = record(MockEngine::load("s5_lesson_suggest").unwrap());
    let mut item = json!(link.lesson("N3").unwrap());
    item["state"] = json!("dismissed");
    item["occurrences"] = json!(0);
    let mut link = with_queries(json!({"lesson":item, "lessons":[item]}));
    assert_eq!(link.lesson("N3").unwrap(), link.lessons(None).unwrap()[0]);
}

// The recurrence threshold is engine policy. Only the shape of the count is checked here.
#[test]
fn any_non_negative_recurrence_count_is_accepted_in_every_state() {
    let mut link = record(MockEngine::load("s5_lesson_suggest").unwrap());
    let item = json!(link.lesson("N3").unwrap());
    assert_eq!(item["source"], "recurrence");
    for state in ["suggested", "accepted", "dismissed"] {
        for count in [0, 1, 2, 50] {
            let mut item = item.clone();
            item["state"] = json!(state);
            item["occurrences"] = json!(count);
            let mut link = with_queries(json!({"lesson":item, "lessons":[item]}));
            assert_eq!(json!(link.lesson("N3").unwrap()), item, "{state} {count}");
            assert_eq!(json!(link.lessons(None).unwrap()), json!([item]));
        }
    }
}

#[test]
fn a_matching_lesson_id_does_not_bypass_state_validation() {
    let mut link = record(MockEngine::load("s5_lesson_suggest").unwrap());
    let mut item = json!(link.lesson("N3").unwrap());
    item["state"] = json!("invalid");
    let mut link = with_queries(json!({"lesson":item}));
    assert_eq!(link.lesson("N3"), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
}

#[test]
fn duplicates_and_invalid_lesson_states_reject_the_whole_list() {
    let mut link = record(MockEngine::load("s5_lesson_suggest").unwrap());
    let items = json!(link.lessons(None).unwrap());
    for (index, field, bad) in [
        (1, "lesson_id", json!("N3")),
        (1, "lesson_id", json!("N03")),
        (1, "lesson_id", json!("G1")),
        (1, "occurrences", json!(1)),
        (0, "occurrences", json!(-1)),
        (0, "source", json!("unknown")),
        (0, "state", json!("invalid")),
    ] {
        let mut rows = items.clone();
        rows[index][field] = bad;
        let mut link = with_queries(json!({"lessons":rows}));
        assert_eq!(link.lessons(None), Err(LinkError::Protocol), "{field}");
        assert!(link.snapshot().is_none());
    }
}

// The official preview embeds an ArenaOutcome but has no standalone arena query.
fn preview_arena() -> Value {
    let mut mock = MockEngine::load("m1_preview_web").unwrap();
    mock.play_to_end().unwrap();
    mock.sent()
        .iter()
        .find_map(|event| match &event.body {
            UxEventBody::M1PreviewReady { preview, .. } => {
                preview.arena.as_ref().map(|view| json!(view))
            }
            _ => None,
        })
        .unwrap()
}

#[test]
fn an_arena_may_be_compared_pending_or_won_without_comparison() {
    let mut outcome = preview_arena();
    for state in ["compared", "pending", "unopposed"] {
        if state == "pending" {
            outcome["winner"] = Value::Null;
            outcome["by"] = Value::Null;
        } else if state == "unopposed" {
            outcome["winner"] = json!(1);
            outcome["by"] = json!("judge");
            outcome["rubric"] = json!([]);
            outcome["judge"] = Value::Null;
        }
        let mut link = with_queries(json!({"arena":outcome}));
        assert!(!link.writable());
        assert_eq!(json!(link.arena("G1").unwrap()), outcome);
        assert_eq!(
            link.client_mut().sent,
            [("arena".into(), json!({"goal_id":"G1"}))]
        );
    }
}

#[test]
fn arena_identity_options_and_scores_are_checked() {
    let mut original = preview_arena();
    original["graft"] = json!([original["rubric"][0]["criterion"]]);
    let mut link = with_queries(json!({"arena":original}));
    assert_eq!(json!(link.arena("G1").unwrap()), original);
    for (path, bad) in [
        ("/goal_id", json!("G2")),
        ("/card_id", json!("G1")),
        ("/attempt_ids/1", json!("A21")),
        ("/attempt_ids/0", json!("G1")),
        ("/attempt_ids/1", json!("G2")),
        ("/bundle_ids/1", json!("b1")),
        ("/bundle_ids/0", json!(" ")),
        ("/bundle_ids/1", json!("b\n2")),
        ("/judge", Value::Null),
        ("/rubric", json!([])),
        ("/rubric", json!(vec![&original["rubric"][0]; 2])),
        ("/rubric", json!(vec![&original["rubric"][0]; 7])),
        ("/rubric/0/criterion/origin", json!("worker")),
        ("/graft/0/origin", json!("worker")),
        ("/rubric/1/scores/0", json!(6)),
        ("/rubric/2/scores/1", json!(-1)),
        ("/winner", json!(2)),
        ("/winner", Value::Null),
        ("/by", Value::Null),
        ("/by", json!("unknown")),
    ] {
        let mut view = original.clone();
        *view.pointer_mut(path).unwrap() = bad;
        // These are typed replies. Rejection must come from the link's invariants.
        serde_json::from_value::<orch_contract::ArenaOutcome>(view.clone()).unwrap();
        let mut link = with_queries(json!({"arena":view}));
        assert_eq!(link.arena("G1"), Err(LinkError::Protocol), "{path}");
        assert!(link.snapshot().is_none());
    }
}

// Build the visible card here so the result does not depend on another scenario's IDs.
fn with_visible_card(card_id: &str, goal_id: &str) -> EngineLink<Recorder> {
    let mut mock = MockEngine::load("m1_preview_web").unwrap();
    mock.play_to_end().unwrap();
    let mut card = json!(mock.state().cards[0]);
    card["card_id"] = json!(card_id);
    card["goal_id"] = json!(goal_id);
    let mut snapshot = json!(
        MockEngine::load("settings_default")
            .unwrap()
            .scenario_start()
    );
    snapshot["cards"] = json!([card]);
    let data = json!({"about":"Visible arena card", "snapshot":snapshot,
        "queries":{"arena":preview_arena()}});
    record(MockEngine::from_json(&data.to_string()).unwrap())
}

#[test]
fn visible_card_must_belong_to_the_arena_goal() {
    let arena = preview_arena();
    let card = arena["card_id"].as_str().unwrap();
    assert_eq!(arena["goal_id"], "G1");
    let mut link = with_visible_card(card, "G1");
    assert_eq!(json!(link.arena("G1").unwrap()), arena);
    assert!(link.snapshot().is_some());

    // A padded spelling of the same card in the snapshot is still the same card.
    for row in [card.to_owned(), format!("C0{}", &card[1..])] {
        let mut link = with_visible_card(&row, "G2");
        assert_eq!(link.arena("G1"), Err(LinkError::Protocol), "{row}");
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn feature_maps_are_references_and_preserve_the_stale_flag() {
    let map = json!({"area":"ui", "path":".orch/features/ui.md", "sha256":"a".repeat(64),
        "updated_by_card":"C00004", "stale":true});
    let mut link = with_queries(json!({"feature_maps":[map]}));
    assert_eq!(json!(link.feature_maps("R1").unwrap()), json!([map]));
    assert_eq!(
        link.client_mut().sent,
        [("feature_maps".into(), json!({"repo_id":"R1"}))]
    );
    for (field, bad) in [
        ("updated_by_card", "R1"),
        ("sha256", "short"),
        ("sha256", &"z".repeat(64)),
        ("path", ".orch/features/other.md"),
        ("area", "../other"),
    ] {
        let mut changed = map.clone();
        changed[field] = json!(bad);
        let mut link = with_queries(json!({"feature_maps":[changed]}));
        assert_eq!(link.feature_maps("R1"), Err(LinkError::Protocol), "{field}");
    }
    let mut newer = map.clone();
    newer["stale"] = json!(false);
    let mut link = with_queries(json!({"feature_maps":[map,newer]}));
    assert_eq!(link.feature_maps("R1"), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
}

// Areas follow the same unresolved-path rule as diff paths: names are kept exactly.
#[test]
fn feature_map_areas_use_the_shared_relative_path_rule() {
    let map = |area: &str| {
        json!({"area":area, "path":format!(".orch/features/{area}.md"), "sha256":"b".repeat(64),
            "updated_by_card":null, "stale":false})
    };
    let kept = map("화면 지도/ 목록");
    let mut link = with_queries(json!({"feature_maps":[kept]}));
    assert_eq!(json!(link.feature_maps("R1").unwrap()), json!([kept]));
    for area in ["", "a//b", "./ui", "ui/..", "/ui", "u\ni"] {
        let mut link = with_queries(json!({"feature_maps":[map(area)]}));
        assert_eq!(
            link.feature_maps("R1"),
            Err(LinkError::Protocol),
            "{area:?}"
        );
        assert!(link.snapshot().is_none());
    }
}
