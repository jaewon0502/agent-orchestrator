//! Proof decisions use the displayed row, or a live milestone signal for old rows (§27.4).
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionStatus, BlueprintRef, Expect, Milestone,
    TodoItem, Urgency, UxEventBody,
};
use orch_mock::{MockEngine, Scenario, ScriptStep, scenario_dir};
use orch_tui::link::{
    EngineLink, LinkError,
    ProofDecision::{self, FixCard, Rerun},
    ProofTarget,
};
use serde_json::{Value, json};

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
    let mut link = failure(MockEngine::new(legacy_scenario()).unwrap());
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
    let mut link = failure(MockEngine::new(legacy_scenario()).unwrap());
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

fn legacy_scenario() -> Scenario {
    let mut data = scenario();
    data.snapshot.contract_version = "2.3".into();
    for event in data
        .script
        .iter_mut()
        .map(|s| &mut s.event)
        .chain(data.responses.iter_mut().flat_map(|r| &mut r.events))
    {
        if let UxEventBody::TodoUpsert { item } = event {
            item.proof = None;
        }
    }
    data
}

#[test]
fn a_fresh_snapshot_alone_can_rerun_then_fix_the_replacement_once() {
    let mut mock = MockEngine::load("s4_proof_failed").unwrap();
    mock.play_to_end().unwrap();
    let mut link = EngineLink::new(mock);
    for (bundle, decision) in [("b1", Rerun), ("b2", FixCard)] {
        link.connect().unwrap();
        let row = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(link.failed_proof_id(&row), Some(bundle));
        let response = link
            .decide_proof(bundle.into(), &row, bundle, decision)
            .unwrap();
        assert_eq!(response.status, ActionStatus::Accepted);
        assert_eq!(link.failed_proof_id(&row), None);
        assert_eq!(
            link.act(&rerun(&row, bundle)),
            Err(LinkError::InvalidAction)
        );
        assert_eq!(
            link.decide_proof("again".into(), &row, bundle, FixCard),
            Err(LinkError::InvalidAction)
        );
    }
    let [retry, fix] = link.client_mut().requests() else {
        panic!("one request per row")
    };
    assert_eq!(
        retry.params,
        ActionParams::ProofRerun {
            bundle_id: "b1".into()
        }
    );
    assert_eq!(
        fix.params,
        ActionParams::ProofFixCard {
            bundle_id: "b2".into()
        }
    );
    assert_eq!(
        (retry.expect.item_version, fix.expect.item_version),
        (Some(1), Some(2))
    );
}

#[test]
fn reconnect_before_the_engine_refreshes_a_consumed_row_does_not_rearm_it() {
    let mut data = scenario();
    data.responses[0].events.clear();
    let mut link = failure(MockEngine::new(data).unwrap());
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    assert_eq!(
        link.act(&rerun(&row, "b1")).unwrap().status,
        ActionStatus::Accepted
    );
    link.connect().unwrap();
    assert_eq!(link.snapshot().unwrap().todo.decide_now[0], row);
    assert_eq!(link.failed_proof_id(&row), None);
    assert_eq!(
        link.decide_proof("again".into(), &row, "b1", FixCard),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(link.client_mut().requests().len(), 1);

    // A new run can reuse the same item ID and version.
    let mut next = scenario();
    next.snapshot.run_id = "run-2".into();
    next.snapshot
        .engine
        .run_id
        .clone_from(&next.snapshot.run_id);
    *link.client_mut() = MockEngine::new(next).unwrap();
    link.client_mut().play_to_end().unwrap();
    link.connect().unwrap();
    assert_eq!(link.failed_proof_id(&row), Some("b1"));
}

#[test]
fn replaying_a_removed_row_cannot_repeat_a_completed_decision() {
    let mut data = scenario();
    data.responses[0].response.status = ActionStatus::Done;
    data.responses[0].events = vec![
        data.responses[1].events[0].clone(), // Remove the failure.
        data.script[1].event.clone(),        // Replay the original row.
    ];
    let mut link = failure(MockEngine::new(data).unwrap());
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    // The Mock has no fix response for b1. A rejected decision leaves the row usable.
    assert_eq!(
        link.decide_proof("fix".into(), &row, "b1", FixCard)
            .unwrap()
            .status,
        ActionStatus::Rejected
    );
    assert_eq!(
        link.act(&rerun(&row, "b1")).unwrap().status,
        ActionStatus::Done
    );
    link.poll().unwrap();
    assert_eq!(link.snapshot().unwrap().todo.decide_now[0], row);
    assert_eq!(link.act(&rerun(&row, "b1")), Err(LinkError::InvalidAction));
    assert_eq!(link.client_mut().requests().len(), 2);
}

#[test]
fn a_ref_needs_matching_versions_a_current_goal_and_a_decision_action() {
    for issue in ["old peer", "missing goal", "view only"] {
        let mut data = scenario();
        let UxEventBody::TodoUpsert { item } = &mut data.script[1].event else {
            panic!()
        };
        match issue {
            "old peer" => data.snapshot.contract_version = "2.3".into(),
            "missing goal" => item.target.as_mut().unwrap().id = "G2".into(),
            _ => item.actions.retain(|a| a.action.is_none()),
        }
        let mut link = failure(MockEngine::new(data).unwrap());
        let row = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(link.failed_proof_id(&row), None, "{issue}");
        assert_eq!(link.act(&rerun(&row, "b1")), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_reference_takes_precedence_over_signals_and_never_falls_back_if_invalid() {
    for id in ["another", "", "  ", "bad\n"] {
        let mut data = scenario();
        let UxEventBody::TodoUpsert { item } = &mut data.script[1].event else {
            panic!()
        };
        item.proof.as_mut().unwrap().bundle_id = id.into();
        let mut link = failure(MockEngine::new(data).unwrap());
        let row = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(link.failed_proof_id(&row), (id == "another").then_some(id));
        assert_eq!(link.act(&rerun(&row, "b1")), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_reconnected_decision_requires_the_exact_goal_item_version_and_bundle() {
    let mut link = official();
    link.connect().unwrap();
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    let valid = rerun(&row, "b1");
    let mut goal = valid.clone();
    goal.target.as_mut().unwrap().id = "G2".into();
    let mut item = valid.clone();
    item.item_id = Some("proof_failed:G2".into());
    let mut version = valid.clone();
    version.expect.item_version = Some(row.version + 1);
    for bad in [goal, item, version, rerun(&row, "b2")] {
        assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    }
    assert_eq!(
        link.decide_proof("wrong".into(), &row, "b2", FixCard),
        Err(LinkError::InvalidAction)
    );
    let mut stale = row.clone();
    stale.proof.as_mut().unwrap().milestone = Milestone::M2;
    assert_eq!(
        link.decide_proof("stale".into(), &stale, "b1", Rerun),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(link.act(&valid).unwrap().status, ActionStatus::Accepted);
}

#[test]
fn an_unrelated_ready_event_cannot_authorize_a_refreshed_failure() {
    let mut data = legacy_scenario();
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
        let mut data = legacy_scenario();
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
        let mut data = legacy_scenario();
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
        let mut scenario = if fyi { scenario() } else { legacy_scenario() };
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

#[test]
fn a_changed_proof_needs_a_new_version_even_after_reconnect() {
    for change_milestone in [false, true] {
        let mut data = scenario();
        let mut replacement = data.script[1].clone();
        let UxEventBody::TodoUpsert { item } = &mut replacement.event else {
            panic!()
        };
        let proof = item.proof.as_mut().unwrap();
        if change_milestone {
            proof.milestone = Milestone::M2;
        } else {
            proof.bundle_id = "b2".into();
        }
        let bundle = proof.bundle_id.clone();
        replacement.after_s = 21.;
        data.script.push(replacement.clone());
        let UxEventBody::TodoUpsert { item } = &mut replacement.event else {
            panic!()
        };
        item.version += 1;
        replacement.after_s = 22.;
        data.script.push(replacement);

        let mut link = failure(MockEngine::new(data).unwrap());
        let old = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(link.failed_proof_id(&old), Some("b1"));
        link.client_mut().advance(1.).unwrap();
        link.poll().unwrap();
        let current = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_ne!(old.proof, current.proof);
        assert_eq!(link.failed_proof_id(&current), None);
        link.connect().unwrap();
        assert_eq!(link.failed_proof_id(&current), None);
        for id in ["b1", "b2"] {
            assert_eq!(
                link.act(&rerun(&current, id)),
                Err(LinkError::InvalidAction)
            );
        }
        assert!(link.client_mut().requests().is_empty());

        link.client_mut().advance(1.).unwrap();
        link.poll().unwrap();
        let updated = &link.snapshot().unwrap().todo.decide_now[0];
        assert_eq!(updated.version, old.version + 1);
        assert_eq!(link.failed_proof_id(updated), Some(bundle.as_str()));
    }
}

#[test]
fn removing_a_row_or_missing_an_event_cannot_hide_a_proof_change() {
    for reconnect in [false, true] {
        let mut data = scenario();
        let mut restored = data.script[1].clone();
        restored.after_s = 21.;
        let remove = data.responses[1].events[0].clone();
        data.script.push(ScriptStep {
            after_s: 21.,
            event: remove.clone(),
        });
        data.script.push(restored.clone());
        let UxEventBody::TodoUpsert { item } = &mut restored.event else {
            panic!()
        };
        item.proof.as_mut().unwrap().bundle_id = "b2".into();
        data.script.push(ScriptStep {
            after_s: 22.,
            event: remove,
        });
        restored.after_s = 22.;
        data.script.push(restored.clone());
        let UxEventBody::TodoUpsert { item } = &mut restored.event else {
            panic!()
        };
        item.version += 1;
        restored.after_s = 23.;
        data.script.push(restored);

        let mut link = failure(MockEngine::new(data).unwrap());
        let original = link.snapshot().unwrap().todo.decide_now[0].clone();
        link.client_mut().advance(1.).unwrap();
        link.poll().unwrap();
        assert_eq!(link.failed_proof_id(&original), Some("b1"));

        link.client_mut().advance(1.).unwrap();
        if reconnect {
            link.connect().unwrap();
        } else {
            link.poll().unwrap();
        }
        let changed = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(changed.version, original.version);
        assert_ne!(changed.proof, original.proof);
        assert_eq!(link.failed_proof_id(&changed), None);
        assert_eq!(
            link.act(&rerun(&changed, "b2")),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());

        link.client_mut().advance(1.).unwrap();
        link.poll().unwrap();
        let fresh = &link.snapshot().unwrap().todo.decide_now[0];
        assert_eq!(link.failed_proof_id(fresh), Some("b2"));
    }
}

#[test]
fn replaying_an_older_row_cannot_replace_an_unhandled_newer_version() {
    let mut data = scenario();
    let UxEventBody::TodoUpsert { item } = &mut data.script[1].event else {
        panic!()
    };
    item.version = 2;
    let remove = data.responses[1].events[0].clone();
    let mut older = scenario().script[1].clone();
    older.after_s = 21.;
    data.script.push(ScriptStep {
        after_s: 21.,
        event: remove,
    });
    data.script.push(older);
    let mut restored = data.script[1].clone();
    restored.after_s = 22.;
    data.script.push(restored);

    let mut link = failure(MockEngine::new(data).unwrap());
    let original = link.snapshot().unwrap().todo.decide_now[0].clone();
    assert_eq!(link.failed_proof_id(&original), Some("b1"));
    link.client_mut().advance(1.).unwrap();
    link.poll().unwrap();
    for reconnect in [false, true] {
        if reconnect {
            link.connect().unwrap();
        }
        let stale = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(stale.version, 1);
        assert_eq!(link.failed_proof_id(&stale), None);
        assert_eq!(
            link.act(&rerun(&stale, "b1")),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());
    }
    link.client_mut().advance(1.).unwrap();
    link.poll().unwrap();
    assert_eq!(link.failed_proof_id(&original), Some("b1"));
}

#[test]
fn a_bundle_named_by_a_failure_must_describe_that_goal_milestone() {
    for template in [scenario(), legacy_scenario()] {
        for (field, value) in [
            ("goal_id", "G2"),
            ("milestone", "M2"),
            ("card_id", "C00009"),
        ] {
            let mut data = template.clone();
            data.queries.get_mut("proof").unwrap()[field] = value.into();
            let mut link = failure(MockEngine::new(data).unwrap());
            let row = link.snapshot().unwrap().todo.decide_now[0].clone();
            assert_eq!(link.failed_proof_id(&row), Some("b1"));
            assert_eq!(
                link.proof(ProofTarget::Bundle("b1")),
                Err(LinkError::Protocol),
                "{field}"
            );
            assert!(link.snapshot().is_none());
            assert!(link.client_mut().requests().is_empty());
        }
    }
}

#[test]
fn a_current_failure_does_not_restrict_unrelated_history() {
    let mut link = official();
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    let bundle = link.proof(ProofTarget::Bundle("b1")).unwrap();
    assert_eq!(bundle.milestone, Milestone::M1);
    assert_eq!(link.failed_proof_id(&row), Some("b1"));

    let mut data = scenario();
    let proof = data.queries.get_mut("proof").unwrap();
    proof["bundle_id"] = "older".into();
    proof["milestone"] = "M2".into();
    let mut link = failure(MockEngine::new(data).unwrap());
    let history = link.proof(ProofTarget::Bundle("older")).unwrap();
    assert_eq!(history.milestone, Milestone::M2);
    assert_eq!(link.failed_proof_id(&row), Some("b1"));
}

#[test]
fn only_a_bound_signal_constrains_a_legacy_bundle_query() {
    let mut link = failure(MockEngine::new(legacy_scenario()).unwrap());
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    assert!(row.proof.is_none());
    assert_eq!(
        link.proof(ProofTarget::Bundle("b1")).unwrap().milestone,
        Milestone::M1
    );
    assert_eq!(link.failed_proof_id(&row), Some("b1"));

    let mut data = legacy_scenario();
    data.queries.get_mut("proof").unwrap()["milestone"] = "M2".into();
    let mut link = failure(MockEngine::new(data).unwrap());
    assert_eq!(link.failed_proof_id(&row), Some("b1"));
    link.connect().unwrap();
    assert_eq!(link.failed_proof_id(&row), None);
    assert_eq!(
        link.proof(ProofTarget::Bundle("b1")).unwrap().milestone,
        Milestone::M2
    );
    assert_eq!(link.failed_proof_id(&row), None);
    assert!(link.client_mut().requests().is_empty());
}

fn with_decision_reply(decision: ProofDecision, mut reply: Value) -> EngineLink<MockEngine> {
    let mut data = scenario();
    let rule = &mut data.responses[0];
    rule.when.action = match decision {
        Rerun => ActionKind::ProofRerun,
        FixCard => ActionKind::ProofFixCard,
    };
    // Keep b1 on screen until a later engine event.
    rule.events.clear();
    let retry = rule.clone();
    reply["request_id"] = json!("");
    rule.response = serde_json::from_value(reply).unwrap();
    data.responses.push(retry);
    failure(MockEngine::new(data).unwrap())
}

fn assert_invalid_decision_reply(decision: ProofDecision, reply: Value) {
    let mut link = with_decision_reply(decision, reply);
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    assert_eq!(
        link.decide_proof("try".into(), &row, "b1", decision),
        Err(LinkError::Protocol)
    );
    assert!(link.snapshot().is_none() && !link.writable());
    link.connect().unwrap();
    assert_eq!(link.failed_proof_id(&row), Some("b1"));
    assert_eq!(link.client_mut().requests().len(), 1);
    assert_eq!(
        link.decide_proof("manual".into(), &row, "b1", decision)
            .unwrap()
            .status,
        ActionStatus::Accepted
    );
    assert_eq!(link.client_mut().requests().len(), 2);
}

#[test]
fn a_success_with_an_error_cannot_consume_a_proof_decision() {
    for decision in [Rerun, FixCard] {
        for status in ["accepted", "done"] {
            assert_invalid_decision_reply(
                decision,
                json!({
                    "status":status, "error":{"code":"refused","message":{"key":"error.refused"}}
                }),
            );
        }
    }
}

#[test]
fn proof_decisions_reject_unrelated_results() {
    for decision in [Rerun, FixCard] {
        for status in ["accepted", "done", "rejected", "stale"] {
            assert_invalid_decision_reply(
                decision,
                json!({"status":status,"result":{"kind":"goal","goal_id":"G1"}}),
            );
        }
    }
    assert_invalid_decision_reply(
        Rerun,
        json!({
            "status":"done","result":{"kind":"violations","violations":[]}
        }),
    );
}

#[test]
fn a_plain_refusal_leaves_a_proof_decision_available_without_replaying_it() {
    for decision in [Rerun, FixCard] {
        let mut link = with_decision_reply(
            decision,
            json!({"status":"rejected","error":{"code":"refused","message":{"key":"error.refused"}}}),
        );
        let row = link.snapshot().unwrap().todo.decide_now[0].clone();
        let reply = link
            .decide_proof("first".into(), &row, "b1", decision)
            .unwrap();
        assert_eq!(reply.status, ActionStatus::Rejected);
        assert!(reply.result.is_none());
        link.poll().unwrap();
        assert!(link.writable() && link.challenge().is_none());
        assert_eq!(link.failed_proof_id(&row), Some("b1"));
        assert_eq!(link.client_mut().requests().len(), 1);
        // Only an explicit retry is sent, and the engine can still accept it.
        assert_eq!(
            link.decide_proof("retry".into(), &row, "b1", decision)
                .unwrap()
                .status,
            ActionStatus::Accepted
        );
        assert_eq!(link.client_mut().requests().len(), 2);
    }
}

#[test]
fn a_refused_fix_can_report_violations_without_consuming_the_decision() {
    let mut link = with_decision_reply(
        FixCard,
        json!({
            "status":"rejected","error":{"code":"refused","message":{"key":"error.refused"}},
            "result":{"kind":"violations","violations":[]}
        }),
    );
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    let reply = link
        .decide_proof("fix".into(), &row, "b1", FixCard)
        .unwrap();
    assert_eq!(reply.status, ActionStatus::Rejected);
    assert!(matches!(
        reply.result,
        Some(orch_contract::ActionResult::Violations { .. })
    ));
    assert!(link.writable());
    assert_eq!(link.failed_proof_id(&row), Some("b1"));
}

#[test]
fn a_valid_decision_stays_consumed_when_the_row_survives_reconnect() {
    for decision in [Rerun, FixCard] {
        for status in ["accepted", "done"] {
            let mut reply = json!({"status":status});
            if decision == FixCard && status == "done" {
                reply["result"] = json!({"kind":"violations","violations":[]});
            }
            let mut link = with_decision_reply(decision, reply);
            let row = link.snapshot().unwrap().todo.decide_now[0].clone();
            link.decide_proof("act".into(), &row, "b1", decision)
                .unwrap();
            link.connect().unwrap();
            assert_eq!(link.snapshot().unwrap().todo.decide_now[0], row);
            for again in [Rerun, FixCard] {
                assert_eq!(
                    link.decide_proof("again".into(), &row, "b1", again),
                    Err(LinkError::InvalidAction)
                );
            }
            assert_eq!(link.client_mut().requests().len(), 1);
        }
    }
}

#[test]
fn only_the_latest_bundle_can_be_used_after_a_bad_or_stale_reply() {
    for malformed in [true, false] {
        let mut data = scenario();
        let response = &mut data.responses[0].response;
        response.status = ActionStatus::Stale;
        if malformed {
            response.result = Some(orch_contract::ActionResult::Goal {
                goal_id: "G1".into(),
            });
        }
        let mut link = failure(MockEngine::new(data).unwrap());
        let old = link.snapshot().unwrap().todo.decide_now[0].clone();
        let reply = link.act(&rerun(&old, "b1"));
        if malformed {
            assert_eq!(reply, Err(LinkError::Protocol));
            assert!(link.snapshot().is_none());
            link.connect().unwrap();
        } else {
            assert_eq!(reply.unwrap().status, ActionStatus::Stale);
        }
        let current = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(current.version, 2);
        assert_eq!(link.failed_proof_id(&current), Some("b2"));
        for row in [&old, &current] {
            assert_eq!(
                link.decide_proof("old".into(), row, "b1", FixCard),
                Err(LinkError::InvalidAction)
            );
        }
        assert_eq!(link.client_mut().requests().len(), 1);
        assert_eq!(
            link.decide_proof("new".into(), &current, "b2", FixCard)
                .unwrap()
                .status,
            ActionStatus::Accepted
        );
        assert_eq!(link.client_mut().requests().len(), 2);
    }
}

#[test]
fn a_malformed_stale_reply_is_rejected_before_a_refresh_can_mask_it() {
    let mut data = scenario();
    let mut engine = data.snapshot.engine.clone();
    engine.state = orch_contract::EngineState::Offline;
    let rule = &mut data.responses[0];
    rule.response.status = ActionStatus::Stale;
    rule.response.result = Some(orch_contract::ActionResult::Goal {
        goal_id: "G1".into(),
    });
    rule.events = vec![UxEventBody::EngineHealth { engine }];
    let mut link = failure(MockEngine::new(data).unwrap());
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    assert_eq!(link.act(&rerun(&row, "b1")), Err(LinkError::Protocol));
    assert_eq!(link.connect(), Err(LinkError::Offline));
    assert_eq!(link.client_mut().requests().len(), 1);
}
