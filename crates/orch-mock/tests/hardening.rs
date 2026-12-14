//! The Mock refuses a broken caller or a broken scenario instead of playing it partly or
//! wrongly. Each section is one rule of the crate docs.

use orch_client::{ClientError, EngineClient};
use orch_contract::{ActionKind, ActionParams, ActionRequest, Expect};
use orch_mock::{MockEngine, ScenarioError, scenario_dir};
use serde_json::{Value, json};

fn text(name: &str) -> String {
    std::fs::read_to_string(scenario_dir().join(format!("{name}.json"))).unwrap()
}

fn data(name: &str) -> Value {
    serde_json::from_str(&text(name)).unwrap()
}

fn request(id: &str, action: ActionKind, params: ActionParams) -> ActionRequest {
    ActionRequest {
        request_id: id.into(),
        action,
        item_id: None,
        target: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

fn mark_read(id: &str) -> ActionRequest {
    request(
        id,
        ActionKind::BriefingMarkRead,
        ActionParams::BriefingMarkRead {
            briefing_id: "B1".into(),
        },
    )
}

// ---------------------------------------------------------------- load(name)

#[test]
fn load_takes_a_scenario_name_and_never_a_path() {
    assert!(MockEngine::load("home_running").is_ok());
    let absolute = scenario_dir().join("home_running");
    let absolute = absolute.to_str().unwrap();
    for name in [
        "../scenarios/home_running",
        "./home_running",
        absolute,
        "a/b",
        r"a\b",
        "..",
        "home_running.json",
        "",
        "home running",
        "home_running\0",
    ] {
        let err = MockEngine::load(name).err();
        assert!(
            matches!(&err, Some(ScenarioError::Read(m)) if m.contains("not a scenario name")),
            "{name:?}: {err:?}"
        );
    }
}

#[test]
fn every_scenario_file_has_a_name_load_takes() {
    for name in orch_mock::scenario_names().unwrap() {
        if let Err(ScenarioError::Read(e)) = MockEngine::load(&name) {
            panic!("{name}: {e}");
        }
    }
}

// ---------------------------------------------------------------- seq

#[test]
fn a_seq_that_would_overflow_is_a_script_error_not_a_panic() {
    // At load: the script's first event would need seq i64::MAX + 1.
    let mut s = data("home_running");
    s["snapshot"]["seq"] = json!(i64::MAX);
    s["script"] = json!([{"after_s": 0.0, "event": {"kind": "heartbeat"}}]);
    let err = MockEngine::from_json(&s.to_string()).err();
    assert!(
        matches!(&err, Some(ScenarioError::Script(m)) if m.contains("seq")),
        "{err:?}"
    );

    // In check_responses and in act: a response's event would need it.
    s["script"] = json!([]);
    s["responses"] = json!([{
        "match": {"action": "briefing_mark_read"},
        "response": {"request_id": "", "status": "done"},
        "events": [{"kind": "heartbeat"}]
    }]);
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    let err = mock.check_responses().err();
    assert!(
        matches!(&err, Some(ScenarioError::Script(m)) if m.contains("seq")),
        "{err:?}"
    );
    let reply = mock.act(&mark_read("r"));
    assert!(
        matches!(&reply, Err(ClientError::Protocol(m)) if m.contains("seq")),
        "{reply:?}"
    );
    assert_eq!(mock.state().seq, i64::MAX);
}

#[test]
fn a_start_snapshot_with_a_negative_seq_does_not_load() {
    let mut s = data("home_running");
    s["snapshot"]["seq"] = json!(-1);
    let err = MockEngine::from_json(&s.to_string()).err();
    assert!(
        matches!(&err, Some(ScenarioError::Script(m)) if m.contains("seq")),
        "{err:?}"
    );
}
