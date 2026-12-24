//! Screen 1 uses only the revision on display and advances on engine events.
use orch_contract::{
    ActionParams as P, ActionRequest, ActionStatus, Blueprint, BlueprintRef, Expect, GoalPhase,
    PlaybookKind, Scalar, Snapshot, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError, Sync};
use serde_json::json;

type Link = EngineLink<MockEngine>;

fn connected(mock: MockEngine) -> Link {
    let mut link = Link::new(mock);
    assert_eq!(link.connect(), Ok(Sync::Snapshot));
    link
}

fn ready(name: &str) -> Link {
    let mut link = connected(MockEngine::load(name).unwrap());
    link.client_mut().play_to_end().unwrap();
    poll(&mut link);
    link
}

fn poll(link: &mut Link) {
    assert!(matches!(link.poll(), Ok(Sync::Events(n)) if n > 0));
    let expected = link.client_mut().state().clone();
    assert_eq!(link.snapshot(), Some(&expected));
}

fn bp(link: &Link) -> &Blueprint {
    link.snapshot().unwrap().phase0[0]
        .blueprint
        .as_ref()
        .unwrap()
}

fn displayed(link: &Link) -> BlueprintRef {
    let b = bp(link);
    BlueprintRef {
        goal_id: b.goal_id.clone(),
        version: b.version,
        hash: b.hash.clone(),
    }
}

fn request(params: P) -> ActionRequest {
    ActionRequest {
        request_id: params.action().as_str().into(),
        action: params.action(),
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

#[test]
fn enter_pins_the_displayed_revision_and_waits_for_preparation() {
    for name in ["s1_web", "s1_cli", "s1_ml"] {
        let mut link = ready(name);
        let revision = displayed(&link);
        let goal = TargetRef::new(Kind::Goal, &revision.goal_id).unwrap();
        let reply = link.confirm_blueprint("enter".into(), &revision).unwrap();
        assert_eq!(reply.status, ActionStatus::Accepted);
        let mut expected = request(P::BlueprintConfirm {});
        expected.request_id = "enter".into();
        expected.expect.blueprint = Some(revision.clone());
        expected.target = Some(goal);
        assert_eq!(link.client_mut().requests(), &[expected]);
        assert!(bp(&link).confirmed.is_none());
        poll(&mut link);
        assert_eq!(
            link.snapshot().unwrap().phase0[0].phase,
            GoalPhase::Preparing
        );
        assert_eq!(bp(&link).confirmed.as_ref().unwrap().by, "human");
        assert_eq!(
            link.confirm_blueprint("again".into(), &revision),
            Err(LinkError::InvalidAction)
        );
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

#[test]
fn stale_resync_never_submits_the_replacement_on_behalf_of_the_user() {
    let mut link = connected(MockEngine::load("s1_stale_confirm").unwrap());
    link.client_mut().advance(6.0).unwrap();
    poll(&mut link);
    let old = displayed(&link);
    // The server has advanced, but the terminal has not yet received its next poll.
    link.client_mut().play_to_end().unwrap();
    assert_eq!(
        link.confirm_blueprint("v1".into(), &old).unwrap().status,
        ActionStatus::Stale
    );
    let new = displayed(&link);
    assert_eq!((old.version, new.version), (1, 2));
    assert_ne!(old.hash, new.hash);
    assert_eq!(
        link.confirm_blueprint("stale-enter".into(), &old),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(link.client_mut().requests().len(), 1);
    assert_eq!(
        link.confirm_blueprint("v2".into(), &new).unwrap().status,
        ActionStatus::Accepted
    );
    poll(&mut link);
    assert_eq!(
        link.snapshot().unwrap().goals[0].phase,
        GoalPhase::Preparing
    );
    assert_eq!(link.client_mut().requests().len(), 2);
}

#[test]
fn violations_block_enter_but_not_revision() {
    let mut link = ready("s1_violations");
    let bad = displayed(&link);
    assert!(!bp(&link).violations.is_empty());
    assert_eq!(
        link.confirm_blueprint("bad".into(), &bad),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
    let revise = request(P::BlueprintRevise {
        text: "재현 테스트를 먼저 넣어 줘".into(),
    });
    assert_eq!(link.act(&revise).unwrap().status, ActionStatus::Accepted);
    poll(&mut link);
    assert!(bp(&link).violations.is_empty());
    assert!(bp(&link).version > bad.version);
}

#[test]
fn playbook_choice_is_independent_of_automatic_confirmation() {
    let mut link = ready("s1_playbook_auto");
    assert!(bp(&link).playbook_auto);
    let change = request(P::BlueprintSetPlaybook {
        playbook: PlaybookKind::Feature,
    });
    let previous = bp(&link).version;
    assert!(matches!(
        link.act(&change).unwrap().status,
        ActionStatus::Accepted | ActionStatus::Done
    ));
    assert_eq!(bp(&link).version, previous);
    poll(&mut link);
    assert!(bp(&link).version > previous);
    assert_eq!(bp(&link).playbook, PlaybookKind::Feature);
    assert!(!bp(&link).playbook_auto);
    assert!(bp(&link).confirmed.is_none());
}

#[test]
fn a_hold_stops_the_countdown_of_the_goal_it_names() {
    let hold = |goal: &str| {
        request(P::BlueprintHold {
            goal_id: goal.into(),
        })
    };
    let mut link = connected(MockEngine::load("s1_auto_hold").unwrap());
    // There is no design yet.
    assert_eq!(link.act(&hold("G1")), Err(LinkError::InvalidAction));
    link.client_mut().advance(6.0).unwrap();
    poll(&mut link);
    assert!(
        link.snapshot().unwrap().phase0[0]
            .countdown_deadline
            .is_some()
    );
    assert_eq!(link.act(&hold("G2")), Err(LinkError::InvalidAction));
    let mut other = hold("G1");
    other.target = Some(TargetRef::new(Kind::Goal, "G2").unwrap());
    assert_eq!(link.act(&other), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());

    let reply = link.act(&hold("G1")).unwrap();
    assert_eq!(reply.status, ActionStatus::Done);
    poll(&mut link);
    let session = &link.snapshot().unwrap().phase0[0];
    assert!(session.countdown_deadline.is_none());
    assert!(bp(&link).confirmed.is_none());
}

#[test]
fn countdown_uses_the_engine_clock_without_sending_an_action() {
    let mut link = connected(MockEngine::load("s1_auto_countdown").unwrap());
    assert_eq!(
        link.act(&request(P::BlueprintExport {})),
        Err(LinkError::InvalidAction)
    );
    link.client_mut().advance(6.0).unwrap();
    poll(&mut link);
    let deadline = link.client_mut().now() + 20.0;
    assert_eq!(
        link.snapshot().unwrap().phase0[0].countdown_deadline,
        Some(deadline)
    );
    link.client_mut().advance(19.0).unwrap();
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
    assert!(bp(&link).confirmed.is_none());
    link.client_mut().advance(1.0).unwrap();
    poll(&mut link);
    assert_eq!(bp(&link).confirmed.as_ref().unwrap().by, "countdown");
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn stale_or_unavailable_edits_and_mismatched_confirmations_stay_local() {
    let mut link = ready("s1_web");
    let current = displayed(&link);
    let mut other_goal = request(P::BlueprintConfirm {});
    other_goal.target = Some(TargetRef::new(Kind::Goal, "G2").unwrap());
    other_goal.expect.blueprint = Some(current.clone());
    for req in [
        other_goal,
        request(P::BlueprintConfirm {}),
        request(P::BlueprintRevise { text: "  ".into() }),
        request(P::BlueprintReplace {
            base_version: current.version + 1,
            toml: "key = 1".into(),
            markdown: String::new(),
        }),
        request(P::BlueprintSet {
            field: "landing.target".into(),
            value: Scalar::Str("main".into()),
        }),
        request(P::BlueprintSet {
            field: "guardrails.unknown.enabled".into(),
            value: Scalar::Bool(true),
        }),
    ] {
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    }
    for invalid in [
        BlueprintRef {
            version: current.version + 1,
            ..current.clone()
        },
        BlueprintRef {
            hash: "other".into(),
            ..current.clone()
        },
        BlueprintRef {
            goal_id: "G2".into(),
            ..current
        },
    ] {
        assert_eq!(
            link.confirm_blueprint("bad".into(), &invalid),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(link.client_mut().requests().is_empty());
}

fn with_challenge(snapshot: &Snapshot, req: &ActionRequest, event: serde_json::Value) -> Link {
    let op = req.action.as_str();
    let scenario = json!({
        "about":"Confirmation before a change", "snapshot":snapshot,
        "responses":[{"match":{"action":op}, "response":{
            "request_id":"", "status":"needs_confirm",
            "challenge":{"challenge_id":"ch", "op":op,
                "op_label":{"key":format!("action.{op}.label"),"args":{},"text_args":{}},
                "human_only":false,"expires_at":snapshot.at+120.0}
        }}],
        "script":[{"after_s":1.0,"event":event}]
    });
    let mut link = connected(MockEngine::from_json(&scenario.to_string()).unwrap());
    assert_eq!(link.act(req).unwrap().status, ActionStatus::NeedsConfirm);
    assert!(link.challenge().is_some());
    link.client_mut().play_to_end().unwrap();
    poll(&mut link);
    link
}

#[test]
fn cancel_cannot_skip_the_confirmation_dialog() {
    let initial = ready("s1_web");
    let data = json!({
        "about":"Skipped confirmation", "snapshot":initial.snapshot().unwrap(),
        "responses":[{"match":{"action":"blueprint_cancel"}, "response":{"request_id":"", "status":"done"}}]
    });
    let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
    assert_eq!(
        link.act(&request(P::BlueprintCancel {})),
        Err(LinkError::Protocol)
    );
}

#[test]
fn changing_the_revision_or_plan_cancels_its_challenge_without_an_item_id() {
    for (name, params) in [
        ("s1_web", P::BlueprintCancel {}),
        ("s3_arena", P::LaunchNow {}),
    ] {
        let initial = ready(name);
        let snapshot = initial.snapshot().unwrap();
        let mut next = snapshot.phase0[0].clone();
        if let Some(plan) = &mut next.plan {
            plan.cards.pop().unwrap();
        } else {
            next.blueprint.as_mut().unwrap().version += 1;
        }
        let mut link = with_challenge(
            snapshot,
            &request(params),
            json!({"kind":"phase0_update","session":next}),
        );
        assert_eq!(
            link.confirm("ch", "confirm".into(), snapshot.at + 2.0),
            Err(LinkError::NoConfirmation)
        );
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

#[test]
fn a_later_merge_only_cancels_undo_in_the_affected_scope() {
    let initial = ready("s1_web");
    let snapshot = initial.snapshot().unwrap();
    for (goal_id, repo_id, retained) in [
        (Some("G1"), None, false),
        (Some("G2"), None, true),
        (None, Some("R1"), false),
    ] {
        let mut req = request(P::UndoLastMerge {
            goal_id: goal_id.map(Into::into),
            repo_id: repo_id.map(Into::into),
        });
        req.expect.merge_id = Some("M00001".into());
        let event = json!({"kind":"merged","merge_id":"M00002","card_id":"C00001","goal_id":"G1","repo_id":"R1","short_sha":"1234567"});
        let link = with_challenge(snapshot, &req, event);
        assert_eq!(link.challenge().is_some(), retained);
    }
}

#[test]
fn undo_requests_cannot_mix_up_a_goal_and_a_single_merge() {
    let mut link = ready("s1_web");
    let mut one = request(P::UndoLastMerge {
        goal_id: Some("G1".into()),
        repo_id: None,
    });
    for id in ["G1", "M0", "M1 extra"] {
        one.expect.merge_id = Some(id.into());
        assert_eq!(link.act(&one), Err(LinkError::InvalidAction));
    }
    let mut all = request(P::UndoGoal {
        goal_id: "G1".into(),
    });
    all.target = Some(TargetRef::new(Kind::Goal, "G2").unwrap());
    assert_eq!(link.act(&all), Err(LinkError::InvalidAction));
    all.target = None;
    all.expect.merge_id = Some("M1".into());
    assert_eq!(link.act(&all), Err(LinkError::InvalidAction));
    assert_eq!(
        link.act(&request(P::UndoGoal {
            goal_id: "M1".into()
        })),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn changes_in_the_selected_goal_invalidate_its_pending_undo() {
    let initial = ready("s1_web");
    let mut snapshot = initial.snapshot().unwrap().clone();
    snapshot.phase0.clear();
    snapshot.goals[0].phase = GoalPhase::Briefing;
    let mut other = snapshot.goals[0].clone();
    other.goal_id = "G2".into();
    snapshot.goals.push(other);
    let req = request(P::UndoGoal {
        goal_id: "G1".into(),
    });
    for (goal, retained) in [("G1", false), ("G2", true)] {
        let event = json!({"kind":"undo","goal_id":goal,"merge_id":"M1","state":"done"});
        let link = with_challenge(&snapshot, &req, event);
        assert_eq!(link.challenge().is_some(), retained);
    }
}

#[test]
fn whole_goal_undo_requires_a_reviewable_goal_and_a_confirmation() {
    let req = request(P::UndoGoal {
        goal_id: "G3".into(),
    });
    let mut link = connected(MockEngine::load("s5_undo_goal").unwrap());
    let now = link.snapshot().unwrap().at;
    let challenge = link.act(&req).unwrap().challenge.unwrap();
    assert_eq!(
        link.confirm(&challenge.challenge_id, "confirmed".into(), now)
            .unwrap()
            .status,
        ActionStatus::Accepted
    );
    assert_eq!(
        link.confirm(&challenge.challenge_id, "again".into(), now),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(link.client_mut().requests().len(), 2);

    let mut snapshot = MockEngine::load("s5_undo_goal").unwrap().scenario_start();
    for phase in [
        GoalPhase::Running,
        GoalPhase::Done,
        GoalPhase::Cancelled,
        GoalPhase::Briefing,
    ] {
        snapshot.goals[0].phase = phase;
        let data = json!({"about":"No implicit goal undo", "snapshot":snapshot,
            "responses":[{"match":{"action":"undo_goal"},
            "response":{"status":"done","request_id":""}}]});
        let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
        if phase == GoalPhase::Briefing {
            assert_eq!(link.act(&req), Err(LinkError::Protocol));
        } else {
            assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
            assert!(link.client_mut().requests().is_empty());
        }
    }
}

/// The stop of the Auto countdown names its goal in the parameters (§27.5). An engine can answer
/// that it took the request or that it is done; the deadline tells what became of it.
#[test]
fn a_countdown_is_stopped_only_for_the_goal_it_names() {
    let auto = |status: ActionStatus| {
        let path = orch_mock::scenario_dir().join("s1_auto_hold.json");
        let text = std::fs::read_to_string(path).unwrap();
        let mut data: serde_json::Value = serde_json::from_str(&text).unwrap();
        for response in data["responses"].as_array_mut().unwrap() {
            if response["match"]["action"] == "blueprint_hold" {
                response["response"]["status"] = json!(status);
            }
        }
        for at in ["/snapshot/goals", "/snapshot/phase0", "/script"] {
            let rows = data.pointer_mut(at).unwrap().as_array_mut().unwrap();
            let other = json!(rows).to_string().replace("\"G1\"", "\"G2\"");
            rows.extend(serde_json::from_str::<Vec<_>>(&other).unwrap());
        }
        let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
        link.client_mut().advance(7.0).unwrap();
        poll(&mut link);
        let counting = &link.snapshot().unwrap().phase0;
        assert_eq!(counting.len(), 2);
        assert!(counting.iter().all(|p| p.countdown_deadline.is_some()));
        link
    };
    let hold = |goal: &str| {
        request(P::BlueprintHold {
            goal_id: goal.into(),
        })
    };
    let goal = |id: &str| Some(TargetRef::new(Kind::Goal, id).unwrap());
    let shown = displayed(&auto(ActionStatus::Done));
    let mut other_target = hold("G1");
    other_target.target = goal("G2");
    let mut other_revision = hold("G1");
    other_revision.expect.blueprint = Some(BlueprintRef {
        goal_id: "G2".into(),
        ..shown.clone()
    });
    let mut old_revision = hold("G1");
    old_revision.expect.blueprint = Some(BlueprintRef {
        version: 99,
        ..shown.clone()
    });
    for wrong in [
        hold("G3"),
        hold(""),
        other_target,
        other_revision,
        old_revision,
    ] {
        let mut link = auto(ActionStatus::Done);
        assert_eq!(link.act(&wrong), Err(LinkError::InvalidAction), "{wrong:?}");
        assert!(link.client_mut().requests().is_empty());
    }
    let mut review = ready("s1_web");
    assert_eq!(review.act(&hold("G1")), Err(LinkError::InvalidAction));
    let mut named = hold("G1");
    named.target = goal("G1");
    for status in [ActionStatus::Accepted, ActionStatus::Done] {
        for right in [&hold("G1"), &named] {
            let mut link = auto(status);
            let mut expected = link.snapshot().unwrap().phase0.clone();
            assert_eq!(link.act(right).unwrap().status, status);
            poll(&mut link);
            expected[0].countdown_deadline = None;
            assert_eq!(link.snapshot().unwrap().phase0, expected);
            // Only the stop is over: the person still approves this version.
            let reply = link.confirm_blueprint("enter".into(), &shown).unwrap();
            assert_eq!(reply.status, ActionStatus::Accepted);
        }
    }
}
