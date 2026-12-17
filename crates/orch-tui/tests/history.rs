//! Read-only changes and past briefings use contract fields, including in older sessions.
#[path = "support/queries.rs"]
mod queries;

use orch_contract::{BriefingScope, TextOrigin};
use orch_mock::{MockEngine, Scenario, scenario_dir};
use orch_tui::link::{DiffTarget, LinkError};
use queries::record;
use serde_json::json;

fn scenario(name: &str) -> Scenario {
    let file = std::fs::File::open(scenario_dir().join(format!("{name}.json"))).unwrap();
    serde_json::from_reader(file).unwrap()
}

#[test]
fn goal_and_card_changes_send_only_the_typed_subject() {
    for (name, subject, args) in [
        (
            "m1_preview_web",
            DiffTarget::Goal("G1"),
            json!({"goal_id":"G1"}),
        ),
        (
            "s4_one_way_review",
            DiffTarget::Card("C00016"),
            json!({"card_id":"C00016"}),
        ),
    ] {
        let mut link = record(MockEngine::load(name).unwrap());
        let view = link.diff(subject, None).unwrap();
        assert!(!view.files.is_empty());
        assert!(
            view.files
                .iter()
                .all(|f| f.hunks.origin == TextOrigin::Worker && f.hunks.tainted)
        );
        assert_eq!(link.client_mut().sent, [("diff".into(), args)]);
    }
}

#[test]
fn a_single_file_request_keeps_its_exact_path_and_plain_text() {
    let mut data = scenario("s5_web");
    let diff = data.queries.get_mut("diff").unwrap();
    let path = "src/화면 파일.tsx";
    diff["files"].as_array_mut().unwrap().truncate(1);
    diff["files"][0]["path"] = json!(path);
    diff["files"][0]["hunks"]["text"] = json!("+ C00002\n- old");
    diff["files"][0]["truncated"] = json!(true);
    data.snapshot.contract_version = "99.0".into();
    let mut link = record(MockEngine::new(data).unwrap());
    assert!(!link.writable());
    let target = DiffTarget::Goal("G3");
    for invalid in ["", "/tmp/file", "a/../b", "a//b", "./b", "a\nb"] {
        assert_eq!(
            link.diff(target, Some(invalid)),
            Err(LinkError::InvalidAction)
        );
    }
    for invalid in [
        DiffTarget::Goal("C00002"),
        DiffTarget::Card("G3"),
        DiffTarget::Goal("G03"),
        DiffTarget::Card("C000016"),
    ] {
        assert_eq!(link.diff(invalid, None), Err(LinkError::InvalidAction));
    }
    let file = &link.diff(target, Some(path)).unwrap().files[0];
    assert!(file.truncated);
    assert_eq!(file.hunks.text, "+ C00002\n- old");
    assert_eq!(
        link.client_mut().sent,
        [("diff".into(), json!({"goal_id":"G3","path":path}))]
    );
}

#[test]
fn malformed_or_mismatched_file_results_invalidate_the_session() {
    for issue in [
        "other path",
        "duplicate",
        "added",
        "removed",
        "base",
        "head",
        "origin",
        "taint",
        "parent",
    ] {
        let mut data = scenario("s5_web");
        let diff = data.queries.get_mut("diff").unwrap();
        let files = &mut diff["files"];
        let mut path = None;
        match issue {
            "other path" => path = Some("other"),
            "duplicate" => files[1]["path"] = files[0]["path"].clone(),
            "added" => files[0]["added"] = json!(-1),
            "removed" => files[0]["removed"] = json!(-1),
            "base" => diff["base_short"] = json!(" "),
            "head" => diff["head_short"] = json!(""),
            "origin" => files[0]["hunks"]["origin"] = json!("engine"),
            "taint" => files[0]["hunks"]["tainted"] = json!(false),
            _ => files[0]["path"] = json!("../parent"),
        }
        let mut link = record(MockEngine::new(data).unwrap());
        assert_eq!(
            link.diff(DiffTarget::Goal("G3"), path),
            Err(LinkError::Protocol),
            "{issue}"
        );
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn missing_history_does_not_disconnect_or_trigger_an_action() {
    let mut link = record(MockEngine::load("settings_default").unwrap());
    assert_eq!(link.briefings(1), Err(LinkError::UnknownQuery));
    assert_eq!(
        link.diff(DiffTarget::Goal("G9"), None),
        Err(LinkError::UnknownQuery)
    );
    assert!(link.snapshot().is_some());
}

#[test]
fn browsing_recent_briefings_never_marks_them_as_read() {
    let mut link = record(MockEngine::load("brief_morning").unwrap());
    let before = link.snapshot().unwrap().clone();
    assert_eq!(link.briefings(0), Err(LinkError::InvalidAction));
    let list = link.briefings(3).unwrap();
    assert_eq!(
        list.iter()
            .map(|b| b.briefing_id.as_str())
            .collect::<Vec<_>>(),
        ["B9", "B7", "B8"]
    );
    assert_eq!(list[0].scope, BriefingScope::Morning);
    assert_eq!(link.snapshot(), Some(&before));
    assert_eq!(
        link.client_mut().sent,
        [("briefings".into(), json!({"limit":3}))]
    );
}

#[test]
fn report_order_is_independent_of_the_covered_periods() {
    let mut data = scenario("brief_morning");
    data.queries
        .get_mut("briefings")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .swap(0, 1);
    let mut link = record(MockEngine::new(data).unwrap());
    let history = link.briefings(3).unwrap();
    assert_eq!(history[0].briefing_id, "B7");
    assert_eq!(history[1].briefing_id, "B9");
}

#[test]
fn a_bad_history_reply_is_rejected_as_a_whole() {
    for issue in ["limit", "alias", "duplicate", "id", "goal", "period"] {
        let mut data = scenario("brief_morning");
        let list = data.queries.get_mut("briefings").unwrap();
        let mut limit = 3;
        match issue {
            "limit" => limit = 2,
            "alias" => list[2]["briefing_id"] = json!("B09"),
            "duplicate" => list[2]["briefing_id"] = json!("B9"),
            "id" => list[2]["briefing_id"] = json!("G9"),
            "goal" => list[1]["goal_id"] = json!("B9"),
            _ => list[2]["period_from"] = json!(9_999_999_999.0),
        }
        let mut link = record(MockEngine::new(data).unwrap());
        assert_eq!(link.briefings(limit), Err(LinkError::Protocol), "{issue}");
        assert!(link.snapshot().is_none());
    }
}
