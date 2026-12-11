//! Contract-only link tests with Team A's official scenario engine and injected faults.
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionStatus, EngineState, Expect,
    QuotaKnowledge, Snapshot, TargetRef, TodoKind, UxEvent, UxEventBody, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError, Sync};
use serde_json::{Value, json};

fn resume(s: &Snapshot) -> ActionRequest {
    let row = &s.todo.decide_now[0];
    ActionRequest {
        request_id: "req-1".into(),
        action: ActionKind::Resume,
        item_id: Some(row.item_id.clone()),
        target: row.target.clone(),
        params: ActionParams::Resume {
            scope: "all".into(),
            target: None,
        },
        expect: Expect {
            snapshot_seq: Some(s.seq),
            item_version: Some(row.version),
            blueprint: None,
            merge_id: None,
        },
    }
}

fn connected() -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(MockEngine::load("confirm_modal_human_only").unwrap());
    assert_eq!(link.connect(), Ok(Sync::Snapshot));
    link
}

#[test]
fn scenario_events_advance_from_the_last_sequence_only() {
    let mut link = EngineLink::new(MockEngine::load("home_quota_levels").unwrap());
    link.connect().unwrap();
    let levels = |link: &EngineLink<MockEngine>| {
        link.snapshot()
            .unwrap()
            .limits
            .iter()
            .map(|r| r.knowledge)
            .collect::<Vec<_>>()
    };
    use QuotaKnowledge::*;
    assert_eq!(levels(&link), [Exact, LowerBound, Unknown]);
    link.client_mut().advance(1501.0).unwrap();
    assert!(matches!(link.poll(), Ok(Sync::Events(n)) if n > 0));
    assert_eq!(levels(&link), [LowerBound, LowerBound, Unknown]);
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
    let actual = link.client_mut().state().clone();
    assert_eq!(link.snapshot(), Some(&actual));
}

#[test]
fn offline_scenario_clears_all_screen_data() {
    let mut link = connected();
    let request = resume(link.snapshot().unwrap());
    link.act(&request).unwrap();
    *link.client_mut() = MockEngine::load("engine_offline").unwrap();
    assert_eq!(link.poll(), Err(LinkError::Offline));
    assert!(link.snapshot().is_none() && link.challenge().is_none());
    assert!(!link.writable());
    assert_eq!(link.connect(), Err(LinkError::Offline));
    assert_eq!(link.act(&request), Err(LinkError::Offline));
}

#[test]
fn explicit_confirmation_is_required_and_one_shot() {
    let mut link = connected();
    let mut request = resume(link.snapshot().unwrap());
    request.expect.item_version = Some(999);
    assert_eq!(link.act(&request), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
    let request = resume(link.snapshot().unwrap());
    assert_eq!(
        link.act(&request).unwrap().status,
        ActionStatus::NeedsConfirm
    );
    assert!(link.challenge().unwrap().human_only);
    assert_eq!(link.act(&request), Err(LinkError::InvalidAction));
    assert_eq!(link.client_mut().requests().len(), 1);
    assert_eq!(link.snapshot().unwrap().engine.state, EngineState::Paused);
    let now = link.client_mut().now();
    let displayed = link.challenge().unwrap().challenge_id.clone();
    assert_eq!(
        link.confirm("previous-dialog", "req-2".into(), now),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(
        link.confirm(&displayed, String::new(), now),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(link.client_mut().requests().len(), 1);
    assert_eq!(
        link.confirm(&displayed, "req-2".into(), now)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    link.poll().unwrap();
    assert_eq!(link.snapshot().unwrap().engine.state, EngineState::Running);
    assert!(link.snapshot().unwrap().todo.decide_now.is_empty());
    assert_eq!(
        link.confirm(&displayed, "req-3".into(), now),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(link.client_mut().requests().len(), 2);
}

#[test]
fn cancelled_expired_and_reconnected_confirmations_are_not_sent() {
    for reason in ["cancel", "expired", "reconnect"] {
        let mut link = connected();
        let request = resume(link.snapshot().unwrap());
        link.act(&request).unwrap();
        let expires = link.challenge().unwrap().expires_at;
        let displayed = link.challenge().unwrap().challenge_id.clone();
        let mut expected = LinkError::NoConfirmation;
        match reason {
            "cancel" => link.cancel(),
            "expired" => expected = LinkError::Expired,
            _ => {
                link.connect().unwrap();
            }
        }
        assert_eq!(
            link.confirm(&displayed, "req-2".into(), expires),
            Err(expected)
        );
        assert!(link.challenge().is_none());
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

struct Faults {
    mock: MockEngine,
    fault: &'static str,
    snapshots: usize,
}

impl EngineClient for Faults {
    fn hello(&mut self) -> Result<String, ClientError> {
        if self.fault == "major" {
            return Ok("999.0".into());
        }
        self.mock.hello()
    }

    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.snapshots += 1;
        let mut s = self.mock.snapshot()?;
        if self.fault == "bad snapshot" {
            s.contract_version = "??".into();
        }
        Ok(s)
    }

    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        if matches!(self.fault, "new version" | "removed" | "heartbeat") {
            let s = self.mock.state();
            let mut item = s.todo.decide_now[0].clone();
            item.version += 1;
            let body = match self.fault {
                "new version" => UxEventBody::TodoUpsert { item },
                "removed" => UxEventBody::TodoRemoved {
                    item_id: item.item_id,
                },
                _ => UxEventBody::Heartbeat {},
            };
            return Ok(vec![UxEvent {
                seq: seq + 1,
                at: s.at,
                run_id: s.run_id.clone(),
                body,
            }]);
        }
        if self.fault == "gap" {
            let s = self.mock.state();
            return Ok([seq + 2, seq + 1]
                .map(|seq| UxEvent {
                    seq,
                    at: s.at,
                    run_id: s.run_id.clone(),
                    body: UxEventBody::Heartbeat {},
                })
                .into());
        }
        self.mock.events(seq)
    }

    fn act(&mut self, req: &ActionRequest) -> Result<ActionResponse, ClientError> {
        let mut response = self.mock.act(req)?;
        match self.fault {
            "stale" => {
                response.status = ActionStatus::Stale;
                response.challenge = None;
            }
            "wrong id" => response.request_id = "unrelated".into(),
            "wrong operation" => response.challenge.as_mut().unwrap().op = ActionKind::Stop,
            "downgrade" => response.challenge.as_mut().unwrap().human_only = false,
            "skipped confirmation" => {
                response.status = ActionStatus::Done;
                response.challenge = None;
            }
            _ => {}
        }
        Ok(response)
    }

    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        if name == "peek" {
            return Ok(json!({"card": args["card"]}));
        }
        self.mock.query(name, args)
    }
}

fn with_fault(fault: &'static str) -> EngineLink<Faults> {
    let mut link = EngineLink::new(Faults {
        fault,
        snapshots: 0,
        mock: MockEngine::load("confirm_modal_human_only").unwrap(),
    });
    link.connect().unwrap();
    link
}

#[test]
fn incompatible_versions_allow_queries_but_never_write() {
    for fault in ["major", "bad snapshot"] {
        let mut link = with_fault(fault);
        assert!(!link.writable());
        let request = resume(link.snapshot().unwrap());
        assert_eq!(link.act(&request), Err(LinkError::ReadOnly));
        assert_eq!(
            link.query("peek", &json!({"card":1})),
            Ok(json!({"card":1}))
        );
        assert_eq!(
            link.query("not-a-query", &Value::Null),
            Err(LinkError::UnknownQuery)
        );
        assert!(link.client_mut().mock.requests().is_empty());
    }
}

#[test]
fn a_gap_replaces_the_snapshot_without_using_the_remainder_of_the_batch() {
    let mut link = with_fault("gap");
    let seq = link.snapshot().unwrap().seq;
    assert_eq!(link.poll(), Ok(Sync::Snapshot));
    assert_eq!(link.snapshot().unwrap().seq, seq);
    assert_eq!(link.client_mut().snapshots, 2);
}

#[test]
fn stale_actions_are_resynced_not_retried_and_mismatched_replies_fail_closed() {
    for fault in [
        "stale",
        "wrong id",
        "wrong operation",
        "downgrade",
        "skipped confirmation",
    ] {
        let mut link = with_fault(fault);
        let response = link.act(&resume(link.snapshot().unwrap()));
        if fault == "stale" {
            assert_eq!(response.unwrap().status, ActionStatus::Stale);
            assert_eq!(link.client_mut().snapshots, 2);
        } else {
            assert_eq!(response, Err(LinkError::Protocol));
            assert!(!link.writable());
        }
        assert!(link.challenge().is_none());
        assert_eq!(link.client_mut().mock.requests().len(), 1);
    }
}

#[test]
fn mandatory_expectations_cannot_be_bypassed_by_omitting_the_todo_row() {
    let mut link = connected();
    for params in [
        ActionParams::BlueprintConfirm {},
        ActionParams::OneWayApprove {
            card_id: "C00001".into(),
        },
        ActionParams::HoldAcceptReplan {
            card_id: "C00001".into(),
        },
        ActionParams::Se4Decide {
            item_id: "se4_approval:1".into(),
            decision: "approve".into(),
        },
        ActionParams::UndoLastMerge {
            goal_id: Some("G1".into()),
            repo_id: None,
        },
    ] {
        let mut req = resume(link.snapshot().unwrap());
        req.action = params.action();
        req.params = params;
        req.item_id = None;
        req.expect.item_version = None;
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_row_action_cannot_drop_its_identity_and_confirmation_policy() {
    let mut link = connected();
    let mut req = resume(link.snapshot().unwrap());
    req.item_id = None;
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    req.expect.item_version = None;
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn confirmation_follows_the_item_version_not_the_heartbeat_counter() {
    for fault in ["new version", "removed", "heartbeat"] {
        let mut link = with_fault(fault);
        link.act(&resume(link.snapshot().unwrap())).unwrap();
        let id = link.challenge().unwrap().challenge_id.clone();
        let now = link.client_mut().mock.now();
        assert_eq!(link.poll(), Ok(Sync::Events(1)));
        if fault == "heartbeat" {
            assert_eq!(link.challenge().unwrap().challenge_id, id);
        } else {
            assert!(link.challenge().is_none());
            assert_eq!(
                link.confirm(&id, "req-2".into(), now),
                Err(LinkError::NoConfirmation)
            );
        }
        assert_eq!(link.client_mut().mock.requests().len(), 1);
    }
}

#[test]
fn a_valid_item_version_never_authorizes_another_card_or_approval() {
    for (kind, valid, other) in [
        (
            TodoKind::OneWayReview,
            ActionParams::OneWayApprove {
                card_id: "C00001".into(),
            },
            ActionParams::OneWayApprove {
                card_id: "C00002".into(),
            },
        ),
        (
            TodoKind::Se4Approval,
            ActionParams::Se4Decide {
                item_id: "se4_approval:1".into(),
                decision: "approve".into(),
            },
            ActionParams::Se4Decide {
                item_id: "se4_approval:2".into(),
                decision: "approve".into(),
            },
        ),
    ] {
        let mut s = connected().snapshot().unwrap().clone();
        let item = &mut s.todo.decide_now[0];
        item.kind = kind;
        item.item_id = format!("{}:1", kind.as_str());
        item.target = Some(TargetRef::new(Kind::Card, "C00001").unwrap());
        item.actions[0].action = Some(valid.action());
        let mut req = resume(&s);
        req.action = valid.action();
        req.params = other;
        let data = json!({"about": "row identity", "snapshot": s});
        let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
        link.connect().unwrap();
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
        req.params = valid;
        // The test scenario has no scripted answer. Only the valid request reaches it.
        assert_eq!(link.act(&req).unwrap().status, ActionStatus::Rejected);
        assert_eq!(link.client_mut().requests(), &[req]);
    }
}
