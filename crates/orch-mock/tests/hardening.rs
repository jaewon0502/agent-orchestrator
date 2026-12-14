//! The Mock refuses a broken caller or a broken scenario instead of playing it partly or
//! wrongly. Each section is one rule of the crate docs.

use orch_client::{ClientError, EngineClient};
use orch_contract::{ActionKind, ActionParams, ActionRequest, ActionStatus, Expect, MessageKey};
use orch_mock::{MockEngine, Scenario, ScenarioError, scenario_dir};
use serde_json::{Value, json};

fn text(name: &str) -> String {
    std::fs::read_to_string(scenario_dir().join(format!("{name}.json"))).unwrap()
}

fn data(name: &str) -> Value {
    serde_json::from_str(&text(name)).unwrap()
}

/// `scenario` as text with its `"__RAW__"` string replaced by `raw`, JSON that serde_json
/// would never write (such as an object that gives a key twice).
fn with_raw(scenario: &Value, raw: &str) -> String {
    let out = scenario.to_string().replacen(r#""__RAW__""#, raw, 1);
    assert!(out.contains(raw));
    out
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

fn undo_goal(id: &str) -> ActionRequest {
    request(
        id,
        ActionKind::UndoGoal,
        ActionParams::UndoGoal {
            goal_id: "G3".into(),
        },
    )
}

fn confirm(id: &str, challenge_id: &str) -> ActionRequest {
    request(
        id,
        ActionKind::Confirm,
        ActionParams::Confirm {
            challenge_id: challenge_id.into(),
        },
    )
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

// ---------------------------------------------------------------- confirm and act

#[test]
fn a_confirm_at_its_expires_at_is_late() {
    let open = || {
        let mut mock = MockEngine::load("s5_undo_goal").unwrap();
        mock.play_to_end().unwrap();
        let challenge = mock.act(&undo_goal("u")).unwrap().challenge.unwrap();
        (mock, challenge)
    };
    let (mut mock, challenge) = open();
    mock.advance(challenge.expires_at - mock.now()).unwrap();
    assert_eq!(mock.now(), challenge.expires_at);
    let unused = mock.unused_responses();
    let r = mock.act(&confirm("c", &challenge.challenge_id)).unwrap();
    assert_eq!(r.status, ActionStatus::Rejected, "{r:?}");
    let err = r.error.unwrap();
    assert_eq!(
        (err.code.as_str(), err.message.key),
        ("confirm_expired", MessageKey::ErrorConfirmExpired)
    );
    assert_eq!(mock.unused_responses(), unused);

    let (mut mock, challenge) = open();
    mock.advance(challenge.expires_at - mock.now() - 0.5)
        .unwrap();
    let r = mock.act(&confirm("c", &challenge.challenge_id)).unwrap();
    assert_eq!(r.status, ActionStatus::Accepted);
}

#[test]
fn a_confirm_the_scenario_has_no_answer_for_is_a_scenario_error() {
    let mut s = data("s5_undo_goal");
    s["responses"]
        .as_array_mut()
        .unwrap()
        .retain(|r| r["match"]["action"] != "confirm");
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    mock.play_to_end().unwrap();
    let challenge = mock.act(&undo_goal("u")).unwrap().challenge.unwrap();
    let state = mock.state().clone();
    let sent = mock.sent().len();
    let unused = mock.unused_responses();
    for id in ["c1", "c2"] {
        // The real engine would run the undo; a Mock that says `refused` would show a screen
        // the engine never gives. The challenge stays open, so the second try says the same.
        let reply = mock.act(&confirm(id, &challenge.challenge_id));
        assert!(
            matches!(&reply, Err(ClientError::Protocol(m)) if m.contains("no answer")),
            "{reply:?}"
        );
        assert_eq!(mock.state(), &state);
        assert_eq!(mock.sent().len(), sent);
        assert_eq!(mock.unused_responses(), unused);
    }
    assert_eq!(mock.requests().len(), 3, "every request is recorded");
}

fn two_undo_challenges(second_id: Option<&str>) -> MockEngine {
    let mut s = data("s5_undo_goal");
    let answers = s["responses"].as_array_mut().unwrap();
    // Keep the focus on confirmation by leaving the goal unchanged between requests.
    for answer in answers.iter_mut() {
        answer["events"] = json!([]);
    }
    answers.extend_from_within(..);
    let deadline = answers[0]["response"]["challenge"]["expires_at"]
        .as_f64()
        .unwrap();
    answers[2]["response"]["challenge"]["expires_at"] = json!(deadline + 100.0);
    answers[2]["events"] = json!([{"kind": "heartbeat"}]);
    if let Some(id) = second_id {
        answers[2]["response"]["challenge"]["challenge_id"] = json!(id);
        answers[3]["match"]["params"]["challenge_id"] = json!(id);
    }
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    mock.play_to_end().unwrap();
    mock
}

#[test]
fn a_reused_challenge_id_cannot_reopen_a_consumed_confirmation() {
    let mut mock = two_undo_challenges(None);
    let id = mock
        .act(&undo_goal("u1"))
        .unwrap()
        .challenge
        .unwrap()
        .challenge_id;
    assert_eq!(
        mock.act(&confirm("c1", &id)).unwrap().status,
        ActionStatus::Accepted
    );
    let state = mock.state().clone();
    let sent = mock.sent().len();
    let unused = mock.unused_responses();
    let reply = mock.act(&undo_goal("u2"));
    assert!(
        matches!(&reply, Err(ClientError::Protocol(m)) if m.contains(&id)),
        "{reply:?}"
    );
    assert_eq!(mock.requests().len(), 3);
    assert_eq!(mock.state(), &state);
    assert_eq!(mock.sent().len(), sent);
    assert_eq!(mock.unused_responses(), unused);
    let retry = mock.act(&confirm("c2", &id)).unwrap();
    assert_eq!(retry.error.unwrap().code, "confirm_expired");
    assert_eq!(mock.unused_responses(), unused);
}

#[test]
fn a_reused_challenge_id_cannot_extend_an_open_or_expired_confirmation() {
    let mut mock = two_undo_challenges(None);
    let first = mock.act(&undo_goal("u1")).unwrap().challenge.unwrap();
    assert!(matches!(
        mock.act(&undo_goal("u2")),
        Err(ClientError::Protocol(_))
    ));
    mock.advance(first.expires_at - mock.now()).unwrap();
    assert!(matches!(
        mock.act(&undo_goal("u3")),
        Err(ClientError::Protocol(_))
    ));
    let late = mock.act(&confirm("c", &first.challenge_id)).unwrap();
    assert_eq!(late.error.unwrap().code, "confirm_expired");
}

#[test]
fn a_fresh_challenge_id_can_confirm_the_same_action_again() {
    let mut mock = two_undo_challenges(Some("second"));
    let first = mock.act(&undo_goal("u1")).unwrap().challenge.unwrap();
    assert_eq!(
        mock.act(&confirm("c1", &first.challenge_id))
            .unwrap()
            .status,
        ActionStatus::Accepted
    );
    let next = mock.act(&undo_goal("u2")).unwrap().challenge.unwrap();
    assert_eq!(next.challenge_id, "second");
    assert_eq!(
        mock.act(&confirm("c2", &next.challenge_id)).unwrap().status,
        ActionStatus::Accepted
    );
    assert!(mock.unused_responses().is_empty());
}

#[test]
fn an_answer_the_reducer_refuses_changes_nothing() {
    let mut s = data("s5_undo_goal");
    let i = s["responses"]
        .as_array()
        .unwrap()
        .iter()
        .position(|r| r["match"]["action"] == "undo_goal")
        .unwrap();
    // The undo answer opens a challenge and then sends an event the reducer refuses.
    s["responses"][i]["events"] = json!([
        {"kind": "heartbeat"},
        {"kind": "card_removed", "card_id": "C99999"}
    ]);
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    mock.play_to_end().unwrap();
    let state = mock.state().clone();
    let sent = mock.sent().len();
    let unused = mock.unused_responses();
    let challenge_id = s["responses"][i]["response"]["challenge"]["challenge_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let reply = mock.act(&undo_goal("u"));
    assert!(matches!(&reply, Err(ClientError::Protocol(_))), "{reply:?}");
    assert_eq!(
        mock.state(),
        &state,
        "the heartbeat before the refused event"
    );
    assert_eq!(mock.sent().len(), sent);
    assert_eq!(mock.unused_responses(), unused, "the answer is not used up");
    // The challenge of the failed answer was never opened.
    let r = mock.act(&confirm("c", &challenge_id)).unwrap();
    assert_eq!(r.error.unwrap().code, "challenge_unknown");
}

// ---------------------------------------------------------------- repeated keys

#[test]
fn a_query_answer_that_gives_a_key_twice_does_not_load() {
    for answer in [
        r#"{"text":"old","text":"new","origin":"engine","tainted":false}"#,
        // Deeper inside the answer too.
        r#"{"rows":[{"id":1},{"id":2,"id":3}]}"#,
        r#"{"a":{"b":{"c":1,"c":1}}}"#,
    ] {
        let mut s = data("home_running");
        s["queries"] = json!("__RAW__");
        let s = with_raw(&s, &format!(r#"{{"proof_text":{answer}}}"#));
        let err = MockEngine::from_json(&s).err();
        assert!(
            matches!(&err, Some(ScenarioError::Parse(m)) if m.contains("duplicate key")),
            "{answer}: {err:?}"
        );
    }
}

#[test]
fn a_query_named_twice_does_not_load() {
    let a = r#"{"text":"A","origin":"engine","tainted":false}"#;
    let b = r#"{"text":"B","origin":"engine","tainted":false}"#;
    let mut s = data("home_running");
    s["queries"] = json!("__RAW__");
    let s = with_raw(&s, &format!(r#"{{"proof_text":{a},"proof_text":{b}}}"#));
    let err = MockEngine::from_json(&s).err();
    assert!(
        matches!(&err, Some(ScenarioError::Parse(m)) if m.contains("duplicate key")),
        "{err:?}"
    );
}

#[test]
fn a_match_param_given_twice_does_not_load() {
    let mut s = data("s5_web");
    let i = s["responses"]
        .as_array()
        .unwrap()
        .iter()
        .position(|r| r["match"]["action"] == "briefing_mark_read")
        .unwrap();
    s["responses"][i]["match"]["params"] = json!("__RAW__");
    let raw = with_raw(&s, r#"{"briefing_id":"NOPE","briefing_id":"B7"}"#);
    let err = MockEngine::from_json(&raw).err();
    assert!(
        matches!(&err, Some(ScenarioError::Parse(m)) if m.contains("duplicate key")),
        "{err:?}"
    );
}

#[test]
fn query_answers_and_match_params_read_as_before() {
    // The strict reading gives the same JSON as serde_json for a file with distinct keys.
    let answer = json!({
        "text": "글 ✓", "n": -3, "big": u64::MAX, "f": 0.1, "e": 1.5e300,
        "rows": [null, true, [], {}, {"x": [1, 2.5, "y"]}]
    });
    let mut s = data("s5_web");
    s["queries"] = json!({ "proof_text": answer });
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    assert_eq!(mock.query("proof_text", &Value::Null).unwrap(), answer);

    mock.play_to_end().unwrap();
    let mark = request(
        "r",
        ActionKind::BriefingMarkRead,
        ActionParams::BriefingMarkRead {
            briefing_id: "B7".into(),
        },
    );
    assert_eq!(mock.act(&mark).unwrap().status, ActionStatus::Done);

    // `params: null` is no constraint, as before.
    let mut s = data("home_running");
    s["responses"] = json!([{
        "match": {"action": "briefing_mark_read", "params": null},
        "response": {"request_id": "", "status": "done"}
    }]);
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    assert_eq!(
        mock.act(&mark_read("r")).unwrap().status,
        ActionStatus::Done
    );
    // A `params` that is not an object does not load.
    s["responses"][0]["match"]["params"] = json!([1]);
    let err = MockEngine::from_json(&s.to_string()).err();
    assert!(matches!(err, Some(ScenarioError::Parse(_))), "{err:?}");
}
