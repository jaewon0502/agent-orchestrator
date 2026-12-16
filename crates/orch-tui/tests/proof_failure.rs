//! A proof decision needs both the displayed failure and its live milestone signal (§27.5).
use orch_contract::{
    ActionParams, ActionRequest, ActionStatus, BlueprintRef, Expect, Milestone, TodoItem, Urgency,
    UxEventBody,
};
use orch_mock::{MockEngine, Scenario, ScriptStep, scenario_dir};
use orch_tui::link::{
    EngineLink, LinkError,
    ProofDecision::{FixCard, Rerun},
    ProofTarget,
};

fn failure(mock: MockEngine) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(mock);
    link.connect().unwrap();
    link.client_mut().advance(20.).unwrap();
    link.poll().unwrap();
    link
}

fn official() -> EngineLink<MockEngine> {
    failure(MockEngine::load("s4_proof_failed").unwrap())
}

fn rerun(item: &TodoItem, id: &str) -> ActionRequest {
    let params = ActionParams::ProofRerun {
        bundle_id: id.into(),
    };
    ActionRequest {
        request_id: "raw".into(),
        action: params.action(),
        item_id: Some(item.item_id.clone()),
        target: item.target.clone(),
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: Some(item.version),
            blueprint: None,
            merge_id: None,
        },
    }
}

#[test]
fn rerun_and_fix_use_successive_bundles_and_consume_each_decision_once() {
    let mut link = official();
    let first = link.snapshot().unwrap().todo.decide_now[0].clone();
    assert_eq!(first.version, 1);
    assert_eq!(link.failed_proof_id(&first), Some("b1"));
    let reply = link
        .decide_proof("retry".into(), &first, "b1", Rerun)
        .unwrap();
    assert_eq!(reply.status, ActionStatus::Accepted);
    // The accepted action has not reached the local event stream yet.
    assert_eq!(
        link.act(&rerun(&first, "b1")),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(
        link.decide_proof("duplicate".into(), &first, "b1", FixCard),
        Err(LinkError::InvalidAction)
    );
    link.poll().unwrap();
    let next = link.snapshot().unwrap().todo.decide_now[0].clone();
    assert_eq!(next.item_id, first.item_id);
    assert_eq!(next.version, 2);
    assert_eq!(link.failed_proof_id(&first), None);
    assert_eq!(link.failed_proof_id(&next), Some("b2"));
    for (displayed, id) in [(&first, "b2"), (&next, "b1")] {
        assert_eq!(
            link.decide_proof("stale".into(), displayed, id, FixCard),
            Err(LinkError::InvalidAction)
        );
        assert_eq!(
            link.act(&rerun(displayed, id)),
            Err(LinkError::InvalidAction)
        );
    }
    let reply = link
        .decide_proof("fix".into(), &next, "b2", FixCard)
        .unwrap();
    assert_eq!(reply.status, ActionStatus::Accepted);
    link.poll().unwrap();
    assert!(link.snapshot().unwrap().todo.decide_now.is_empty());
    assert_eq!(link.failed_proof_id(&next), None);
    assert_eq!(
        link.decide_proof("removed".into(), &next, "b2", FixCard),
        Err(LinkError::InvalidAction)
    );
    let [retry, fix] = link.client_mut().requests() else {
        panic!("expected exactly one rerun and one fix")
    };
    assert_eq!(retry.params, rerun(&first, "b1").params);
    assert_eq!(
        fix.params,
        ActionParams::ProofFixCard {
            bundle_id: "b2".into()
        }
    );
    for (request, row) in [(retry, &first), (fix, &next)] {
        assert_eq!(request.item_id.as_ref(), Some(&row.item_id));
        assert_eq!(request.target, row.target);
        assert_eq!(request.expect.item_version, Some(row.version));
    }
}

#[test]
fn raw_proof_actions_require_a_current_row_version_and_bundle() {
    let mut link = official();
    let row = &link.snapshot().unwrap().todo.decide_now[0];
    let valid = rerun(row, "b1");
    let mut unbound = valid.clone();
    unbound.item_id = None;
    let mut unversioned = valid.clone();
    unversioned.expect.item_version = None;
    for bad in [unbound, unversioned, rerun(row, "b2")] {
        assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(link.act(&valid).unwrap().status, ActionStatus::Accepted);
}

#[test]
fn unrelated_expectations_do_not_consume_the_live_proof_signal() {
    let mut link = official();
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    for params in [
        ActionParams::ProofRerun {
            bundle_id: "b1".into(),
        },
        ActionParams::ProofFixCard {
            bundle_id: "b1".into(),
        },
    ] {
        let mut request = rerun(&row, "b1");
        request.action = params.action();
        request.params = params;
        request.expect.merge_id = Some("M1".into());
        assert_eq!(link.act(&request), Err(LinkError::InvalidAction));
        request.expect.merge_id = None;
        request.expect.blueprint = Some(BlueprintRef {
            goal_id: row.target.as_ref().unwrap().id.clone(),
            version: 1,
            hash: "unrelated".into(),
        });
        assert_eq!(link.act(&request), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(link.failed_proof_id(&row), Some("b1"));
    assert_eq!(
        link.act(&rerun(&row, "b1")).unwrap().status,
        ActionStatus::Accepted
    );
}

#[test]
fn reconnect_and_historical_queries_cannot_restore_a_lost_signal() {
    let mut link = official();
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    assert_eq!(link.failed_proof_id(&row), Some("b1"));
    link.connect().unwrap();
    assert_eq!(link.snapshot().unwrap().todo.decide_now[0], row);
    link.proof(ProofTarget::Bundle("b1")).unwrap();
    assert_eq!(link.failed_proof_id(&row), None);
    assert_eq!(
        link.decide_proof("replay".into(), &row, "b1", Rerun),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(link.act(&rerun(&row, "b1")), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}

fn scenario() -> Scenario {
    let path = scenario_dir().join("s4_proof_failed.json");
    serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap()
}

#[test]
fn an_unrelated_ready_event_cannot_authorize_a_refreshed_failure() {
    let mut data = scenario();
    let mut events = data.responses[0].events.clone();
    let UxEventBody::ProofReady { milestone, .. } = &mut events[0] else {
        panic!()
    };
    *milestone = Milestone::M2;
    // Another milestone finished. A row refresh is not evidence that this bundle failed.
    data.script
        .extend(events.into_iter().map(|event| ScriptStep {
            after_s: 21.,
            event,
        }));
    let mut link = failure(MockEngine::new(data).unwrap());
    link.client_mut().advance(1.).unwrap();
    link.poll().unwrap();
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    assert_eq!(row.version, 2);
    assert_eq!(link.failed_proof_id(&row), None);
    for bundle in ["b1", "b2"] {
        assert_eq!(
            link.act(&rerun(&row, bundle)),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn an_unrelated_ready_event_keeps_a_bound_failure_usable() {
    for issue in ["other milestone", "malformed bundle"] {
        let mut data = scenario();
        let mut ready = data.responses[0].events[0].clone();
        let UxEventBody::ProofReady {
            milestone,
            bundle_id,
            ..
        } = &mut ready
        else {
            panic!()
        };
        match issue {
            "other milestone" => *milestone = Milestone::M2,
            _ => *bundle_id = String::new(),
        }
        // The M1 row stays as it is: no row refresh follows the signal.
        data.script.push(ScriptStep {
            after_s: 21.,
            event: ready,
        });
        let mut link = failure(MockEngine::new(data).unwrap());
        let row = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(link.failed_proof_id(&row), Some("b1"));
        link.client_mut().advance(1.).unwrap();
        link.poll().unwrap();
        assert_eq!(link.snapshot().unwrap().todo.decide_now[0], row, "{issue}");
        assert_eq!(link.failed_proof_id(&row), Some("b1"), "{issue}");
        assert_eq!(
            link.act(&rerun(&row, "b2")),
            Err(LinkError::InvalidAction),
            "{issue}"
        );
        let reply = link
            .decide_proof("retry".into(), &row, "b1", Rerun)
            .unwrap();
        assert_eq!(reply.status, ActionStatus::Accepted, "{issue}");
        assert_eq!(link.client_mut().requests().len(), 1, "{issue}");
    }
}

#[test]
fn a_rerun_needs_one_new_signal_for_the_same_milestone() {
    for issue in [
        "missing",
        "ambiguous",
        "wrong milestone",
        "different row",
        "replayed",
    ] {
        let mut data = scenario();
        let events = &mut data.responses[0].events;
        let mut ready = events.remove(0);
        let UxEventBody::ProofReady {
            milestone,
            bundle_id,
            ..
        } = &mut ready
        else {
            panic!()
        };
        match issue {
            "missing" => (),
            "ambiguous" => {
                events.insert(0, ready.clone());
                events.insert(0, ready);
            }
            "wrong milestone" => {
                *milestone = Milestone::M2;
                events.insert(0, ready);
            }
            "different row" => {
                let UxEventBody::TodoUpsert { item } = &mut events[0] else {
                    panic!()
                };
                item.item_id.push_str("-other");
                events.insert(0, ready);
            }
            _ => {
                *bundle_id = "b1".into();
                events.insert(0, ready);
            }
        }
        let mut link = failure(MockEngine::new(data).unwrap());
        let old = link.snapshot().unwrap().todo.decide_now[0].clone();
        link.decide_proof("rerun".into(), &old, "b1", Rerun)
            .unwrap();
        link.poll().unwrap();
        let rows = &link.snapshot().unwrap().todo.decide_now;
        assert!(rows.iter().any(|item| item.version == 2));
        assert!(
            rows.iter().all(|item| link.failed_proof_id(item).is_none()),
            "{issue}"
        );
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

#[test]
fn neither_an_informational_row_nor_a_card_candidate_can_authorize_a_rerun() {
    for fyi in [true, false] {
        let mut scenario = scenario();
        for step in &mut scenario.script {
            match &mut step.event {
                UxEventBody::TodoUpsert { item } if fyi => item.urgency = Urgency::Fyi,
                UxEventBody::ProofReady { card_id, .. } if !fyi => *card_id = Some("C00011".into()),
                _ => {}
            }
        }
        let mut link = failure(MockEngine::new(scenario).unwrap());
        let board = &link.snapshot().unwrap().todo;
        let row = if fyi {
            &board.fyi[0]
        } else {
            &board.decide_now[0]
        }
        .clone();
        assert_eq!(
            link.decide_proof("bad".into(), &row, "b1", Rerun),
            Err(LinkError::InvalidAction)
        );
        assert_eq!(link.act(&rerun(&row, "b1")), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    }
}
