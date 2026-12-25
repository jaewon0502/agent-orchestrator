//! Historical reads and explicit acknowledgement share the same contract as screen 5.
use orch_contract::{
    ActionParams, ActionStatus, BriefingScope, GoalPhase, LandingTarget, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

fn scenario(scope: &str) -> Value {
    let snapshot = MockEngine::load("s0_plain_folder")
        .unwrap()
        .scenario_start();
    json!({
        "about": "Historical briefing without a current goal",
        "snapshot": snapshot,
        "queries": { "briefing": {
            "briefing_id":"B7", "scope":scope, "goal_id":(scope == "goal_done").then_some("G2"),
            "period_from":10.0, "period_to":50.0,
            "stats":{"cards_done":1,"cards_total":1,"checks_passed":3,"merges":1,
                "holds_new":0,"duration_s":40,"limits":[],"api_usd_est":null,"models":[]},
            "outputs":[], "landing":null, "undo_merge_id":null, "items":[], "actions":[],
            "proof":null, "trusted_base":null, "amendments":[], "one_way":[], "lessons":[],
            "idle_rules":[], "verify_share":{"target":0.7,"actual":null}
        }},
        "responses":[{
            "match":{"action":"briefing_mark_read","params":{"briefing_id":"B7"}},
            "response":{"request_id":"","status":"done"}
        }]
    })
}

fn connected(data: &Value) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

#[test]
fn opening_a_past_briefing_does_not_mark_it_read_or_change_the_snapshot() {
    for scope in [
        BriefingScope::Away,
        BriefingScope::Morning,
        BriefingScope::GoalDone,
    ] {
        let mut link = connected(&scenario(scope.as_str()));
        let before = link.snapshot().unwrap().clone();
        assert!(before.goals.is_empty());
        let displayed = link.briefing("B7").unwrap();
        assert_eq!(displayed.scope, scope);
        assert!(link.client_mut().requests().is_empty());
        let reply = link.mark_briefing_read("read".into(), &displayed).unwrap();
        assert_eq!(reply.status, ActionStatus::Done);
        let [req] = link.client_mut().requests() else {
            panic!("expected one acknowledgement")
        };
        assert_eq!(
            req.target,
            Some(TargetRef::new(Kind::Briefing, "B7").unwrap())
        );
        assert!(req.item_id.is_none() && req.expect.item_version.is_none());
        assert_eq!(link.snapshot(), Some(&before));
    }
}

#[test]
fn a_historical_completion_without_a_goal_still_allows_reading() {
    let mut data = scenario("goal_done");
    data["queries"]["briefing"]["goal_id"] = Value::Null;
    let mut link = connected(&data);
    let displayed = link.briefing("B7").unwrap();
    assert!(displayed.goal_id.is_none());
    assert_eq!(
        link.mark_briefing_read("read".into(), &displayed)
            .unwrap()
            .status,
        ActionStatus::Done
    );
}

#[test]
fn read_only_links_can_fetch_but_never_acknowledge() {
    let mut data = scenario("away");
    data["snapshot"]["contract_version"] = json!("999.0");
    let mut link = connected(&data);
    let displayed = link.briefing("B7").unwrap();
    assert_eq!(
        link.mark_briefing_read("read".into(), &displayed),
        Err(LinkError::ReadOnly)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn invalid_ids_stay_local_and_unknown_queries_do_not_disconnect() {
    let mut data = scenario("morning");
    data["queries"] = json!({});
    let mut link = connected(&data);
    for id in ["", "B0", "G7", "B7 extra", "B07"] {
        assert_eq!(link.briefing(id), Err(LinkError::InvalidAction));
    }
    assert_eq!(link.briefing("B7"), Err(LinkError::UnknownQuery));
    assert!(link.writable());
}

#[test]
fn malformed_or_mismatched_responses_disconnect_without_acknowledgement() {
    for (key, value) in [
        ("stats", Value::Null),
        ("scope", json!("unknown")),
        ("briefing_id", json!("B8")),
        ("goal_id", json!("B7")),
        ("undo_merge_id", json!("G2")),
    ] {
        let mut data = scenario("goal_done");
        data["queries"]["briefing"][key] = value;
        let mut link = connected(&data);
        assert_eq!(link.briefing("B7"), Err(LinkError::Protocol));
        assert!(link.snapshot().is_none() && link.client_mut().requests().is_empty());
    }
}

#[test]
fn single_briefings_allow_empty_but_not_reversed_periods() {
    let mut data = scenario("away");
    data["queries"]["briefing"]["period_from"] = json!(50.0);
    let mut link = connected(&data);
    let report = link.briefing("B7").unwrap();
    assert_eq!(report.period_from, report.period_to);
    assert!(link.client_mut().requests().is_empty());

    data["queries"]["briefing"]["period_from"] = json!(51.0);
    let mut link = connected(&data);
    assert_eq!(link.briefing("B7"), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none());
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn reversed_displayed_periods_cannot_acknowledge_or_start_landing() {
    let mut link = connected(&landing());
    let mut report = link.briefing("B7").unwrap();
    report.period_from = report.period_to + 1.0;
    assert_eq!(
        link.mark_briefing_read("read".into(), &report),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(
        link.request_landing("apply".into(), &report, LandingTarget::Main),
        Err(LinkError::InvalidAction)
    );
    assert!(link.writable());
    assert!(link.challenge().is_none());
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn acknowledgement_uses_the_matching_row_and_rejects_ambiguous_rows() {
    let mut data = scenario("morning");
    let row = |id: &str, briefing: &str| {
        json!({
            "item_id":id, "version":4, "kind":"briefing_unread", "urgency":"fyi", "level":"high",
            "target":{"kind":"B","id":briefing}, "detail":null,"created_at":50.0,
            "title":{"key":"todo.briefing_unread.title","args":{},"text_args":{}},
            "actions":[{"action":"briefing_mark_read","key":"enter","human_only":false,
                "needs_confirm":false,"destructive":false,"label":{"key":"action.briefing_mark_read.label","args":{}}}]
        })
    };
    let rows = &mut data["snapshot"]["todo"]["fyi"];
    *rows = json!([row("first", "B3"), row("second", "B7")]);
    let mut link = connected(&data);
    let displayed = link.briefing("B7").unwrap();
    assert_eq!(
        link.mark_briefing_read("read".into(), &displayed)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    let req = &link.client_mut().requests()[0];
    assert_eq!(req.item_id.as_deref(), Some("second"));
    assert_eq!(req.expect.item_version, Some(4));

    data["snapshot"]["todo"]["fyi"][0] = row("first", "B7");
    let mut link = connected(&data);
    assert_eq!(
        link.mark_briefing_read("read".into(), &displayed),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn acknowledgement_cannot_substitute_a_different_target() {
    let data = scenario("goal_done");
    let mut link = connected(&data);
    let mut displayed = link.briefing("B7").unwrap();
    link.mark_briefing_read("read".into(), &displayed).unwrap();
    let mut req = link.client_mut().requests()[0].clone();
    let mut link = connected(&data);
    displayed.goal_id = Some("B7".into());
    assert_eq!(
        link.mark_briefing_read("read".into(), &displayed),
        Err(LinkError::InvalidAction)
    );
    req.params = ActionParams::BriefingMarkRead {
        briefing_id: "B3".into(),
    };
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    req.target = Some(TargetRef::new(Kind::Goal, "G2").unwrap());
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}

fn landing() -> Value {
    let mut data = scenario("goal_done");
    let mut snapshot = MockEngine::load("s3_arena").unwrap().scenario_start();
    snapshot.phase0.clear();
    snapshot.goals[0].phase = GoalPhase::Briefing;
    snapshot.goals[0].briefing_id = Some("B7".into());
    let mut other = snapshot.goals[0].clone();
    other.goal_id = "G2".into();
    other.briefing_id = None;
    snapshot.goals.push(other);
    data["snapshot"] = json!(snapshot);
    data["queries"]["briefing"]["goal_id"] = json!("G1");
    let label = json!({"key":"action.landing_apply.label"});
    data["queries"]["briefing"]["actions"] = json!([{
        "action":"landing_apply", "key":"2", "label":label, "human_only":false,
        "needs_confirm":false, "destructive":false,
        "params":[{"name":"target","type":"choice","required":true,
            "choices":[{"value":"branch","label":label},{"value":"main","label":label}]}]
    }]);
    data["responses"] = json!([
        {"match":{"action":"landing_apply"},"response":{"request_id":"","status":"needs_confirm",
            "challenge":{"challenge_id":"ch","op":"landing_apply","op_label":label,
                "human_only":false,"expires_at":snapshot.at+120.0}}},
        {"match":{"action":"confirm","params":{"challenge_id":"ch"}},
            "response":{"request_id":"","status":"accepted"}}
    ]);
    data
}

#[test]
fn landing_requires_a_separate_confirmation_and_waits_for_engine_events() {
    let mut link = connected(&landing());
    let displayed = link.briefing("B7").unwrap();
    assert_eq!(
        link.request_landing("apply".into(), &displayed, LandingTarget::Main)
            .unwrap()
            .status,
        ActionStatus::NeedsConfirm
    );
    let req = link.client_mut().requests()[0].clone();
    assert_eq!(req.target, Some(TargetRef::new(Kind::Goal, "G1").unwrap()));
    assert_eq!(
        req.params,
        ActionParams::LandingApply {
            goal_id: "G1".into(),
            target: LandingTarget::Main,
            branch: None,
        }
    );
    let now = link.snapshot().unwrap().at;
    assert_eq!(
        link.confirm("other", "ok".into(), now),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(link.client_mut().requests().len(), 1);
    assert_eq!(
        link.confirm("ch", "ok".into(), now).unwrap().status,
        ActionStatus::Accepted
    );
    assert_eq!(link.snapshot().unwrap().goals[0].phase, GoalPhase::Briefing);
    assert_eq!(
        link.confirm("ch", "again".into(), now),
        Err(LinkError::NoConfirmation)
    );
    // A copied request without either a displayed menu or a live row is not an offer.
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    assert_eq!(link.client_mut().requests().len(), 2);
}

#[test]
fn landing_rejects_unavailable_options_and_stale_or_closed_briefings() {
    for (field, value) in [
        ("scope", json!("away")),
        ("goal_id", json!("G2")),
        ("goal_id", Value::Null),
        ("actions", json!([])),
        (
            "landing",
            json!({"state":"landed","target":"main","ref":null,"sha_short":null,"at":1.0}),
        ),
    ] {
        let mut data = landing();
        data["queries"]["briefing"][field] = value;
        let mut link = connected(&data);
        let b = link.briefing("B7").unwrap();
        assert_eq!(
            link.request_landing("bad".into(), &b, LandingTarget::Branch),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());
    }
    let mut link = connected(&landing());
    let b = link.briefing("B7").unwrap();
    assert_eq!(
        link.request_landing("bad".into(), &b, LandingTarget::DraftPr),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
    for phase in ["running", "landed", "cancelled"] {
        let mut data = landing();
        data["snapshot"]["goals"][0]["phase"] = json!(phase);
        let mut link = connected(&data);
        assert_eq!(
            link.request_landing("bad".into(), &b, LandingTarget::Branch),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_landing_reply_cannot_skip_or_downgrade_the_challenge() {
    for response in [
        json!({"request_id":"","status":"done"}),
        json!({"request_id":"","status":"accepted"}),
        landing()["responses"][0]["response"].clone(),
    ] {
        let mut data = landing();
        data["queries"]["briefing"]["actions"][0]["human_only"] = json!(true);
        data["responses"][0]["response"] = response;
        let mut link = connected(&data);
        let b = link.briefing("B7").unwrap();
        assert_eq!(
            link.request_landing("apply".into(), &b, LandingTarget::Branch),
            Err(LinkError::Protocol)
        );
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn only_changes_in_the_selected_goal_invalidate_landing() {
    for (event, keep) in [
        (json!({"kind":"heartbeat"}), true),
        (
            json!({"kind":"landing","goal_id":"G2","target":"branch","state":"landed","landing_seq":1}),
            true,
        ),
        (
            json!({"kind":"landing","goal_id":"G1","target":"branch","state":"landing","landing_seq":1}),
            false,
        ),
        (
            json!({"kind":"briefing_ready","goal_id":"G1","briefing_id":"B8","scope":"goal_done"}),
            false,
        ),
        (
            json!({"kind":"undo","goal_id":"G1","merge_id":"M1","state":"done"}),
            false,
        ),
        (
            json!({"kind":"goal_phase","goal_id":"G1","prev":"briefing","phase":"landed"}),
            false,
        ),
    ] {
        let mut data = landing();
        data["script"] = json!([{"after_s":1.0,"event":event}]);
        let mut link = connected(&data);
        let b = link.briefing("B7").unwrap();
        link.request_landing("apply".into(), &b, LandingTarget::Branch)
            .unwrap();
        link.client_mut().play_to_end().unwrap();
        assert_eq!(link.poll(), Ok(orch_tui::link::Sync::Events(1)));
        assert_eq!(link.challenge().is_some(), keep, "{event}");
        if !keep {
            assert_eq!(
                link.confirm("ch", "ok".into(), 1.0),
                Err(LinkError::NoConfirmation)
            );
            assert_eq!(link.client_mut().requests().len(), 1);
        }
    }
}

#[test]
fn pending_landing_binds_the_offered_row_version_and_target_choices() {
    let mut data = landing();
    let mut spec = data["queries"]["briefing"]["actions"][0].clone();
    spec["params"][0]["choices"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    data["snapshot"]["todo"]["fyi"] = json!([{
        "item_id":"landing_pending:G1", "version":5, "kind":"landing_pending", "urgency":"fyi", "level":"high",
        "target":{"kind":"G","id":"G1"}, "detail":null,"created_at":50.0,
        "title":{"key":"todo.landing_pending.title"},"actions":[spec]
    }]);
    let mut link = connected(&data);
    let b = link.briefing("B7").unwrap();
    assert_eq!(
        link.request_landing("bad".into(), &b, LandingTarget::Main),
        Err(LinkError::InvalidAction)
    );
    link.request_landing("apply".into(), &b, LandingTarget::Branch)
        .unwrap();
    let mut req = link.client_mut().requests()[0].clone();
    assert_eq!(req.item_id.as_deref(), Some("landing_pending:G1"));
    assert_eq!(req.expect.item_version, Some(5));
    link.cancel();
    req.expect.item_version = Some(4);
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    req.expect.item_version = None;
    req.item_id = None;
    req.target = None;
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    assert_eq!(link.client_mut().requests().len(), 1);
}

#[test]
fn no_target_picker_does_not_offer_an_unlisted_remote_or_main() {
    let mut data = landing();
    data["queries"]["briefing"]["actions"][0]["params"] = json!([]);
    let mut link = connected(&data);
    let b = link.briefing("B7").unwrap();
    for target in [LandingTarget::DraftPr, LandingTarget::Main] {
        assert_eq!(
            link.request_landing("bad".into(), &b, target),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(
        link.request_landing("apply".into(), &b, LandingTarget::Branch)
            .unwrap()
            .status,
        ActionStatus::NeedsConfirm
    );
}

#[test]
fn a_completion_briefing_cannot_substitute_proof_for_another_goal() {
    let mut data = scenario("goal_done");
    data["queries"]["briefing"]["proof"] = json!({
        "bundle_id":"bundle","goal_id":"G2","card_id":null,"milestone":"M3",
        "sha":"abc123","playbook":"feature","artifacts":[],
        "unexercised_transitions":[],"created_at":42.0
    });
    assert!(connected(&data).briefing("B7").is_ok());
    let mut candidate = data.clone();
    candidate["queries"]["briefing"]["proof"]["card_id"] = json!("C00009");
    assert_eq!(
        connected(&candidate).briefing("B7"),
        Err(LinkError::Protocol)
    );
    data["queries"]["briefing"]["proof"]["goal_id"] = json!("G3");
    let mut link = connected(&data);
    assert_eq!(link.briefing("B7"), Err(LinkError::Protocol));
    assert!(link.client_mut().requests().is_empty());
}
