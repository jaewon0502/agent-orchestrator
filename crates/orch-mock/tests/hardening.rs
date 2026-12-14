//! The Mock refuses a broken caller or a broken scenario instead of playing it partly or
//! wrongly. Each section is one rule of the crate docs.

use orch_client::{ClientError, EngineClient};
use orch_contract::{ActionKind, ActionParams, ActionRequest, Expect};
use orch_mock::{MockEngine, Scenario, ScenarioError, scenario_dir};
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

// ---------------------------------------------------------------- clock

#[test]
fn the_clock_stops_at_the_last_finite_time() {
    let mut mock = MockEngine::load("home_running").unwrap();
    mock.advance(f64::MAX).unwrap();
    let now = mock.now();
    assert!(now.is_finite());
    let err = mock.advance(f64::MAX).err();
    assert!(matches!(err, Some(ScenarioError::Script(_))), "{err:?}");
    assert_eq!(mock.now(), now, "a refused advance leaves the clock");
    let snapshot = mock.snapshot().unwrap();
    assert!(serde_json::to_string(&snapshot).is_ok());
}

#[test]
fn a_scenario_whose_times_are_not_finite_does_not_load() {
    let script_err = |s: Result<MockEngine, ScenarioError>| {
        let err = s.err();
        assert!(matches!(err, Some(ScenarioError::Script(_))), "{err:?}");
    };
    // A step due after the largest finite time.
    let mut s = data("home_running");
    s["snapshot"]["at"] = json!(1.0e308);
    s["script"] = json!([{"after_s": 1.0e308, "event": {"kind": "heartbeat"}}]);
    script_err(MockEngine::from_json(&s.to_string()));

    // Built in code, the numbers JSON cannot carry.
    let base: Scenario = serde_json::from_str(&text("home_running")).unwrap();
    for at in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut scenario = base.clone();
        scenario.snapshot.at = at;
        script_err(MockEngine::new(scenario));
    }
    let undo: Scenario = serde_json::from_str(&text("s5_undo_goal")).unwrap();
    let mut scenario = undo.clone();
    let opens = scenario
        .responses
        .iter_mut()
        .find_map(|r| r.response.challenge.as_mut())
        .unwrap();
    opens.expires_at = f64::NAN;
    script_err(MockEngine::new(scenario));
    assert!(MockEngine::new(undo).is_ok());
}
