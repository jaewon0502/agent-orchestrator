//! Contract-only link tests with Team A's official scenario engine and injected faults.
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionStatus, EngineState, Expect,
    QuotaKnowledge, Snapshot, TargetRef, TodoItem, TodoKind, Urgency, UxEvent, UxEventBody,
    ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkAccess, LinkError, Sync};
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
fn a_stop_only_peer_cannot_confirm_an_earlier_resume() {
    let mut link = connected();
    let request = resume(link.snapshot().unwrap());
    let displayed = link.act(&request).unwrap().challenge.unwrap().challenge_id;
    let now = link.client_mut().now();
    let mut restricted = link.with_access(|_| LinkAccess::StopOnly);
    assert_eq!(
        restricted.confirm(&displayed, "restricted".into(), now),
        Err(LinkError::ReadOnly)
    );
    assert_eq!(restricted.client_mut().requests(), &[request]);
}

#[test]
fn only_a_global_emergency_stop_can_interrupt_a_confirmation() {
    let mut link = connected();
    let mut req = resume(link.snapshot().unwrap());
    link.act(&req).unwrap();
    let id = link.challenge().unwrap().challenge_id.clone();
    req.action = ActionKind::Stop;
    req.params = ActionParams::Stop {
        scope: "all".into(),
        target: None,
    };
    req.request_id = "stop-now".into();
    // Neither a row-bound stop nor a narrower scope can interrupt this dialog.
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    req.item_id = None;
    req.target = None;
    req.expect.item_version = None;
    req.expect.snapshot_seq = None;
    for (scope, target) in [("goal", Some("G1")), ("all", Some("G1")), ("all", None)] {
        let mut bad = req.clone();
        bad.params = ActionParams::Stop {
            scope: scope.into(),
            target: target.map(str::to_owned),
        };
        if target.is_none() {
            bad.request_id.clear();
        }
        assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
        assert_eq!(link.challenge().unwrap().challenge_id, id);
    }
    // The scenario has no stop response. Even a refusal retires the old resume challenge.
    assert_eq!(link.act(&req).unwrap().status, ActionStatus::Rejected);
    let now = link.client_mut().now();
    assert_eq!(
        link.confirm(&id, "stale".into(), now),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(link.client_mut().requests().len(), 2);
    assert_eq!(link.client_mut().requests()[1], req);
}

#[test]
fn a_foreground_stop_reports_the_engine_reply_and_leaves_monitoring_open() {
    let data = json!({"about":"Stop on the active subscription", "snapshot":connected().snapshot().unwrap(),
        "responses":[{"match":{"action":"stop","params":{"scope":"all"}},
            "response":{"request_id":"","status":"done"}}]});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    let watch = link.watch_foreground(|_| Ok(())).unwrap();
    for (id, status) in [
        ("first", ActionStatus::Done),
        ("second", ActionStatus::Rejected),
    ] {
        let reply = watch
            .stop_all(id.into())
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .unwrap();
        assert_eq!(reply.request_id, id);
        assert_eq!(reply.status, status);
    }
    assert!(watch.latest().is_ok());
}

#[test]
fn an_emergency_stop_never_opens_a_confirmation_or_writes_on_a_read_only_link() {
    let mut data: Value = serde_json::from_reader(
        std::fs::File::open(orch_mock::scenario_dir().join("confirm_modal_human_only.json"))
            .unwrap(),
    )
    .unwrap();
    data["responses"][0]["match"] = json!({"action":"stop"});
    data["responses"][0]["response"]["challenge"]["op"] = json!("stop");
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    assert_eq!(link.stop_all("offline".into()), Err(LinkError::Offline));
    link.connect().unwrap();
    assert_eq!(link.stop_all("stop".into()), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none() && link.challenge().is_none());
    let mut incompatible = with_fault("major");
    assert_eq!(
        incompatible.stop_all("readonly".into()),
        Err(LinkError::ReadOnly)
    );
    assert!(incompatible.client_mut().mock.requests().is_empty());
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
        if self.fault == "offline snapshot" {
            s.engine.state = EngineState::Offline;
        }
        Ok(s)
    }

    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        if matches!(self.fault, "offline" | "offline then running") {
            let s = self.mock.state();
            let health = |seq, state| {
                let mut engine = s.engine.clone();
                engine.state = state;
                UxEvent {
                    seq,
                    at: s.at,
                    run_id: s.run_id.clone(),
                    body: UxEventBody::EngineHealth { engine },
                }
            };
            let mut events = vec![health(seq + 1, EngineState::Offline)];
            if self.fault == "offline then running" {
                events.push(health(seq + 2, EngineState::Running));
            }
            return Ok(events);
        }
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
        if self.fault == "cut" {
            return Err(ClientError::Offline("connection dropped".into()));
        }
        self.mock.events(seq)
    }

    fn try_act(
        &mut self,
        req: &ActionRequest,
    ) -> Result<Result<ActionResponse, ClientError>, ClientError> {
        match self.fault {
            "unsent" => Err(ClientError::Offline("no greeting".into())),
            "unreadable greeting" => Err(ClientError::Protocol("test".into())),
            _ => Ok(self.act(req)),
        }
    }

    fn act(&mut self, req: &ActionRequest) -> Result<ActionResponse, ClientError> {
        if matches!(self.fault, "unsent" | "unreadable greeting") {
            return self.try_act(req)?;
        }
        let mut response = self.mock.act(req)?;
        // The engine handled the request, but its reply never reached the screen.
        let lost = match self.fault {
            "lost resume" => req.action == ActionKind::Resume,
            "lost confirm" => req.action == ActionKind::Confirm,
            _ => false,
        };
        if lost {
            return Err(ClientError::Offline("reply lost".into()));
        }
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
        if self.fault == "late lookup" {
            return Err(ClientError::Offline("timed out".into()));
        }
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
fn a_late_lookup_keeps_the_subscription_and_an_open_confirmation() {
    let mut link = with_fault("late lookup");
    let request = resume(link.snapshot().unwrap());
    link.act(&request).unwrap();
    assert_eq!(link.query("settings", &json!({})), Err(LinkError::Late));
    assert!(link.snapshot().is_some() && link.challenge().is_some());
    assert!(link.poll().is_ok());
    assert_eq!(link.client_mut().snapshots, 1);
}

#[test]
fn an_offline_snapshot_cannot_grant_input() {
    let mut link = EngineLink::new(Faults {
        fault: "offline snapshot",
        snapshots: 0,
        mock: MockEngine::load("confirm_modal_human_only").unwrap(),
    });
    let handshake = link.connect();
    assert!(!link.writable());
    assert_eq!(handshake, Err(LinkError::Offline));
    assert!(link.snapshot().is_none());
    assert!(link.client_mut().mock.requests().is_empty());
}

#[test]
fn an_offline_event_retires_the_dialog_even_if_the_batch_ends_online() {
    let change = request(
        "req-1",
        None,
        ActionParams::SettingsSetList {
            key: orch_contract::SettingKey::QuotaSaveOrder,
            values: vec!["google".into(), "anthropic".into()],
        },
    );
    for fault in ["offline", "offline then running"] {
        let mut link = EngineLink::new(Faults {
            fault,
            snapshots: 0,
            mock: MockEngine::load("settings_weaken_human_only").unwrap(),
        });
        link.connect().unwrap();
        link.act(&change).unwrap();
        let id = link.challenge().unwrap().challenge_id.clone();
        let now = link.client_mut().mock.now();

        let update = link.poll();
        assert!(link.challenge().is_none(), "{fault} kept the confirmation");
        assert!(!link.writable());
        assert_eq!(update, Err(LinkError::Offline), "{fault}");
        assert!(link.snapshot().is_none());
        assert_eq!(link.poll(), Err(LinkError::Offline));
        link.client_mut().fault = "none";
        assert_eq!(link.connect(), Ok(Sync::Snapshot));
        assert!(link.writable());
        assert_eq!(
            link.confirm(&id, "req-2".into(), now),
            Err(LinkError::NoConfirmation)
        );
        assert_eq!(link.client_mut().mock.requests().len(), 1);
    }
}

#[test]
fn incompatible_versions_allow_queries_but_never_write() {
    for fault in ["major", "bad snapshot"] {
        for mut link in [
            with_fault(fault),
            with_fault(fault).with_access(|_| LinkAccess::Operate { leased: false }),
        ] {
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
fn a_lost_reply_is_not_resent_and_restores_no_dialog() {
    // The reply is only late, or the subscription is gone as well.
    for cut in [false, true] {
        for (fault, sent) in [("lost resume", 1), ("lost confirm", 2)] {
            let mut link = with_fault(fault);
            let now = link.client_mut().mock.now();
            let request = resume(link.snapshot().unwrap());
            // The engine's challenge ID, whether or not the screen ever displayed it.
            let challenge = if fault == "lost resume" {
                assert_eq!(link.act(&request), Err(LinkError::NoAnswer));
                "ch-1".to_owned()
            } else {
                let reply = link.act(&request).unwrap();
                let id = reply.challenge.unwrap().challenge_id;
                assert_eq!(
                    link.confirm(&id, "enter".into(), now),
                    Err(LinkError::NoAnswer)
                );
                id
            };
            // The outcome is unknown: the dialog is gone at once and nothing is retried.
            assert!(link.challenge().is_none());
            assert_eq!(
                link.confirm(&challenge, "at once".into(), now),
                Err(LinkError::NoConfirmation)
            );
            assert_eq!(link.client_mut().mock.requests().len(), sent, "{fault}");
            // The next poll tells whether the session is gone too.
            if cut {
                link.client_mut().fault = "cut";
                assert_eq!(link.poll(), Err(LinkError::Offline));
                assert!(link.snapshot().is_none() && !link.writable());
                assert!(link.challenge().is_none());
                assert_eq!(link.connect(), Ok(Sync::Snapshot));
            } else {
                assert!(matches!(link.poll(), Ok(Sync::Events(_))));
            }
            // Either way the screen sees what the engine did instead of repeating the request.
            let engine = link.client_mut().mock.state().clone();
            assert_eq!(link.snapshot(), Some(&engine));
            let resumed = fault == "lost confirm";
            assert_eq!(engine.todo.decide_now.is_empty(), resumed);
            assert!(link.writable() && link.challenge().is_none());
            assert_eq!(
                link.confirm(&challenge, "again".into(), now),
                Err(LinkError::NoConfirmation)
            );
            assert_eq!(link.client_mut().mock.requests().len(), sent, "{fault}");
        }
    }
}

#[test]
fn an_action_that_was_not_handed_over_voids_the_consent_and_only_the_person_repeats_it() {
    let mut link = with_fault("");
    let now = link.client_mut().mock.now();
    let request = resume(link.snapshot().unwrap());
    link.client_mut().fault = "unsent";
    assert_eq!(link.act(&request), Err(LinkError::Late));
    assert_eq!(link.stop_all("stop".into()), Err(LinkError::Late));
    assert!(link.client_mut().mock.requests().is_empty());
    // The subscription is as before, so the same key works again.
    link.client_mut().fault = "";
    assert!(matches!(link.poll(), Ok(Sync::Events(_))) && link.writable());
    let id = link.act(&request).unwrap().challenge.unwrap().challenge_id;
    link.client_mut().fault = "unsent";
    assert_eq!(link.confirm(&id, "enter".into(), now), Err(LinkError::Late));
    link.client_mut().fault = "";
    assert!(link.challenge().is_none());
    assert_eq!(
        link.confirm(&id, "again".into(), now),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(link.client_mut().mock.requests().len(), 1);
    assert_eq!(link.client_mut().snapshots, 1);
}

#[test]
fn a_greeting_that_cannot_be_read_ends_the_session() {
    let mut link = with_fault("unreadable greeting");
    let request = resume(link.snapshot().unwrap());
    assert_eq!(link.act(&request), Err(LinkError::Protocol));
    assert!(link.snapshot().is_none() && !link.writable());
    assert!(link.client_mut().mock.requests().is_empty());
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

fn dismissable_fyi() -> (Snapshot, TodoItem) {
    let mut snapshot = connected().snapshot().unwrap().clone();
    let mut row = snapshot.todo.decide_now.pop().unwrap();
    row.kind = TodoKind::BriefingUnread;
    row.item_id = "briefing_unread:B1".into();
    row.urgency = Urgency::Fyi;
    row.actions[0].action = Some(ActionKind::TodoDismiss);
    row.actions[0].human_only = false;
    row.actions[0].needs_confirm = false;
    snapshot.todo.fyi = vec![row.clone()];
    (snapshot, row)
}

#[test]
fn dismiss_requires_the_exact_informational_row_even_for_raw_requests() {
    let (snapshot, row) = dismissable_fyi();
    let make = |s: &Snapshot| {
        let data = json!({"about":"Dismiss an FYI", "snapshot":s,
            "responses":[{"match":{"action":"todo_dismiss","item_id":row.item_id},
                "response":{"request_id":"","status":"done"}}]});
        let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
        link.connect().unwrap();
        link
    };
    let mut valid = make(&snapshot);
    assert_eq!(
        valid.dismiss_fyi("dismiss".into(), &row).unwrap().status,
        ActionStatus::Done
    );
    let req = valid.client_mut().requests()[0].clone();
    assert_eq!(req.expect.item_version, Some(row.version));
    assert_eq!(req.target, row.target);
    assert_eq!(
        req.params,
        ActionParams::TodoDismiss {
            item_id: row.item_id.clone()
        }
    );
    let mut link = make(&snapshot);
    let mut old = row.clone();
    old.version -= 1;
    assert_eq!(
        link.dismiss_fyi("stale".into(), &old),
        Err(LinkError::InvalidAction)
    );
    let mut other = req.clone();
    other.params = ActionParams::TodoDismiss {
        item_id: "briefing_unread:B2".into(),
    };
    assert_eq!(link.act(&other), Err(LinkError::InvalidAction));
    other.item_id = None;
    other.expect.item_version = None;
    other.target = Some(TargetRef::new(Kind::Card, "C00001").unwrap());
    assert_eq!(link.act(&other), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(link.act(&req).unwrap().status, ActionStatus::Done);
    for (in_decisions, urgency) in [
        (true, Urgency::DecideNow),
        (false, Urgency::DecideNow),
        (true, Urgency::Fyi),
    ] {
        let mut invalid = snapshot.clone();
        invalid.todo.fyi[0].urgency = urgency;
        if in_decisions {
            invalid.todo.decide_now = std::mem::take(&mut invalid.todo.fyi);
        }
        let mut link = make(&invalid);
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_refused_dismissal_keeps_the_notification_without_resending() {
    let (snapshot, row) = dismissable_fyi();
    // No scripted answer matches, so the Mock refuses like the engine's `refused(req)`.
    let data = json!({"about":"Refuse dismissal", "snapshot":snapshot, "responses":[]});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    let reply = link.dismiss_fyi("refused".into(), &row).unwrap();
    assert_eq!(reply.status, ActionStatus::Rejected);
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
    assert_eq!(
        link.snapshot().unwrap().todo.fyi,
        std::slice::from_ref(&row)
    );
    assert!(link.writable() && link.challenge().is_none());
    assert_eq!(link.client_mut().requests().len(), 1);
    // The row is not consumed locally: only an explicit second dismissal is sent.
    assert_eq!(
        link.dismiss_fyi("again".into(), &row).unwrap().status,
        ActionStatus::Rejected
    );
    assert_eq!(link.client_mut().requests().len(), 2);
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

fn request(id: &str, row: Option<&TodoItem>, params: ActionParams) -> ActionRequest {
    ActionRequest {
        request_id: id.into(),
        action: params.action(),
        item_id: row.map(|i| i.item_id.clone()),
        target: row.and_then(|i| i.target.clone()),
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: row.map(|i| i.version),
            blueprint: None,
            merge_id: None,
        },
    }
}

fn row(s: &Snapshot, id: &str) -> TodoItem {
    s.todo
        .decide_now
        .iter()
        .chain(&s.todo.fyi)
        .find(|i| i.item_id == id)
        .unwrap()
        .clone()
}

fn all(resume: bool) -> ActionParams {
    let (scope, target) = ("all".into(), None);
    if resume {
        ActionParams::Resume { scope, target }
    } else {
        ActionParams::Pause { scope, target }
    }
}

#[test]
fn only_lifting_a_full_stop_needs_the_human_only_modal() {
    let mut link = EngineLink::new(MockEngine::load("home_stopped").unwrap());
    link.connect().unwrap();
    assert_eq!(
        link.stop_all("stop".into()).unwrap().status,
        ActionStatus::Done
    );
    link.poll().unwrap();
    let stopped = row(link.snapshot().unwrap(), "resume_all:all");
    let reply = link.act(&request("resume-all", Some(&stopped), all(true)));
    assert_eq!(reply.unwrap().status, ActionStatus::NeedsConfirm);
    assert!(link.challenge().unwrap().human_only);
    let id = link.challenge().unwrap().challenge_id.clone();
    let now = link.client_mut().now();
    let reply = link.confirm(&id, "confirm".into(), now).unwrap();
    assert_eq!(reply.status, ActionStatus::Done);
    link.poll().unwrap();

    // An ordinary queue pause is lifted with a plain Enter, and the link stays writable.
    let reply = link.act(&request("pause", None, all(false)));
    assert_eq!(reply.unwrap().status, ActionStatus::Done);
    link.poll().unwrap();
    let paused = row(link.snapshot().unwrap(), "resume_pause:all");
    let reply = link.act(&request("resume-pause", Some(&paused), all(true)));
    assert_eq!(reply.unwrap().status, ActionStatus::Done);
    assert!(link.writable() && link.challenge().is_none());
    link.poll().unwrap();
    assert_eq!(link.snapshot().unwrap().engine.state, EngineState::Running);

    // The earlier card stop is lifted the same way.
    let card = row(link.snapshot().unwrap(), "resume_scope:C00024");
    let params = ActionParams::Resume {
        scope: "card".into(),
        target: Some("C00024".into()),
    };
    let reply = link.act(&request("resume-card", Some(&card), params));
    assert_eq!(reply.unwrap().status, ActionStatus::Done);
    assert!(link.writable());
    assert_eq!(link.client_mut().requests().len(), 6);
}

#[test]
fn a_scoped_resume_cannot_lift_a_different_stop() {
    let mut s = MockEngine::load("home_stopped").unwrap().state().clone();
    s.limits.clear();
    s.engine.stops[0].targets.push("C00025".into());
    let data = json!({"about":"two card stops", "snapshot":s});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    let card = row(link.snapshot().unwrap(), "resume_scope:C00024");
    for (scope, target) in [
        ("all", None),
        ("card", Some("C00025")),
        ("vendor", Some("C00024")),
        ("card", None),
    ] {
        let wrong = ActionParams::Resume {
            scope: scope.into(),
            target: target.map(str::to_owned),
        };
        assert_eq!(
            link.act(&request("wrong", Some(&card), wrong)),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_resume_needs_a_matching_scope_even_without_a_typed_target() {
    let mut s = MockEngine::load("home_stopped").unwrap().state().clone();
    s.limits.clear();
    let mut item = row(&s, "resume_scope:C00024");
    item.target = None;
    let scoped = ActionParams::Resume {
        scope: "card".into(),
        target: Some("C00024".into()),
    };
    for kind in [TodoKind::ResumeScope, TodoKind::ResumeAll] {
        item.kind = kind;
        s.todo.decide_now = vec![item.clone()];
        let data = json!({"about":"check scope and target separately","snapshot":s});
        let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
        link.connect().unwrap();
        let wrong = if kind == TodoKind::ResumeScope {
            all(true)
        } else {
            scoped.clone()
        };
        assert_eq!(
            link.act(&request("wrong", Some(&item), wrong)),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());
    }
    s.todo.decide_now.clear();
    let data = json!({"about":"no resume row","snapshot":s});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    let mut global = request("global", None, all(true));
    global.target = Some(TargetRef::new(Kind::Card, "C00024").unwrap());
    assert_eq!(link.act(&global), Err(LinkError::InvalidAction));
    let missing = ActionParams::Resume {
        scope: "card".into(),
        target: Some("C00025".into()),
    };
    assert_eq!(
        link.act(&request("missing", None, missing)),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn an_untyped_resume_row_must_identify_one_stopped_target() {
    for (scope, first, other) in [
        ("vendor", "anthropic", "google"),
        ("offering", "fast", "slow"),
    ] {
        for ambiguous in [false, true] {
            let mut s = MockEngine::load("home_stopped").unwrap().state().clone();
            s.limits.clear();
            let mut item = row(&s, "resume_scope:C00024");
            item.item_id = "opaque".into();
            item.target = None;
            s.todo.decide_now = vec![item.clone()];
            let stop = &mut s.engine.stops[0];
            stop.scope = scope.into();
            stop.targets = vec![first.into()];
            if ambiguous {
                stop.targets.push(other.into());
                let mut second = item.clone();
                second.item_id = "other".into();
                s.todo.decide_now.push(second);
            }
            let data = json!({"about":"untyped resume", "snapshot":s});
            let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
            link.connect().unwrap();
            let resume = |id: &str| {
                request(
                    "resume",
                    Some(&item),
                    ActionParams::Resume {
                        scope: scope.into(),
                        target: Some(id.into()),
                    },
                )
            };
            assert_eq!(link.act(&resume(other)), Err(LinkError::InvalidAction));
            if ambiguous {
                assert_eq!(link.act(&resume(first)), Err(LinkError::InvalidAction));
                assert!(link.client_mut().requests().is_empty());
            } else {
                assert_eq!(
                    link.act(&resume(first)).unwrap().status,
                    ActionStatus::Rejected
                );
                assert_eq!(link.client_mut().requests().len(), 1);
            }
        }
    }
}

#[test]
fn an_untyped_resume_row_cannot_choose_between_vendor_and_offering_stops() {
    let mut s = MockEngine::load("home_stopped").unwrap().state().clone();
    s.limits.clear();
    let mut item = row(&s, "resume_scope:C00024");
    item.item_id = "opaque".into();
    item.target = None;
    s.todo.decide_now = vec![item.clone()];
    let mut vendor = s.engine.stops[0].clone();
    vendor.scope = "vendor".into();
    vendor.targets = vec!["anthropic".into()];
    let mut offering = vendor.clone();
    offering.scope = "offering".into();
    offering.targets = vec!["fast".into()];
    s.engine.stops = vec![vendor, offering];
    let data = json!({"about":"ambiguous resume across scopes","snapshot":s});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    for (scope, id) in [("vendor", "anthropic"), ("offering", "fast")] {
        let params = ActionParams::Resume {
            scope: scope.into(),
            target: Some(id.into()),
        };
        assert_eq!(
            link.act(&request("resume", Some(&item), params)),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_stop_only_peer_can_stop_a_card_but_cannot_resume_or_pause() {
    let mut link = EngineLink::new(MockEngine::load("home_stopped").unwrap())
        .with_access(|_| LinkAccess::StopOnly);
    link.connect().unwrap();
    assert!(link.can_stop() && !link.writable());
    let card = row(link.snapshot().unwrap(), "resume_scope:C00024");
    let resume = ActionParams::Resume {
        scope: "card".into(),
        target: Some("C00024".into()),
    };
    assert_eq!(
        link.act(&request("resume", Some(&card), resume)),
        Err(LinkError::ReadOnly)
    );
    assert_eq!(
        link.act(&request("pause", None, all(false))),
        Err(LinkError::ReadOnly)
    );
    for (scope, target) in [
        ("goal", Some("G1")),
        ("card", None),
        ("card", Some("G1")),
        ("vendor", Some(" ")),
    ] {
        let stop = ActionParams::Stop {
            scope: scope.into(),
            target: target.map(str::to_owned),
        };
        assert_eq!(
            link.act(&request("invalid", None, stop)),
            Err(LinkError::InvalidAction)
        );
    }
    let stop = request(
        "stop",
        None,
        ActionParams::Stop {
            scope: "card".into(),
            target: Some("C00024".into()),
        },
    );
    link.act(&stop).unwrap();
    assert_eq!(link.client_mut().requests(), &[stop]);
}

fn reply(human_only: Option<bool>) -> Value {
    match human_only {
        None => json!({"request_id": "", "status": "done"}),
        Some(human_only) => json!({"request_id": "", "status": "needs_confirm",
            "challenge": {"challenge_id": "ch-x", "op": "resume",
                "op_label": {"key": "confirm.resume_all", "args": {}, "text_args": {}},
                "human_only": human_only, "expires_at": 1765400120.0}}),
    }
}

#[test]
fn a_full_stop_in_the_snapshot_keeps_the_human_only_modal_for_any_resume_row_or_reply() {
    let mut link = EngineLink::new(MockEngine::load("home_stopped").unwrap());
    link.connect().unwrap();
    link.stop_all("stop".into()).unwrap();
    link.poll().unwrap();
    let stopped = link.snapshot().unwrap().clone();
    assert!(stopped.engine.stops.iter().any(|s| s.scope == "all"));
    // Rows that understate the policy: the real one, one relabelled as an ordinary pause, or none.
    let mut relabelled = row(&stopped, "resume_all:all");
    relabelled.actions[0].human_only = false;
    relabelled.actions[0].needs_confirm = false;
    let mut pause_row = relabelled.clone();
    pause_row.kind = TodoKind::ResumePause;
    for shown in [None, Some(relabelled), Some(pause_row)] {
        let mut s = stopped.clone();
        // Without the scenario's `quota`, the Mock refuses derived limit rows in a snapshot.
        s.limits.clear();
        s.todo.decide_now.retain(|i| i.item_id != "resume_all:all");
        s.todo.decide_now.extend(shown.clone());
        for human_only in [None, Some(false), Some(true)] {
            let data = json!({"about": "full stop", "snapshot": s,
                "responses": [{"match": {"action": "resume"}, "response": reply(human_only)}]});
            let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
            link.connect().unwrap();
            let response = link.act(&request("resume", shown.as_ref(), all(true)));
            if human_only == Some(true) {
                assert_eq!(response.unwrap().status, ActionStatus::NeedsConfirm);
                assert!(link.challenge().unwrap().human_only);
            } else {
                // The engine skipped or weakened the confirmation: fail closed.
                assert_eq!(response, Err(LinkError::Protocol));
                assert!(!link.writable() && link.challenge().is_none());
            }
            assert_eq!(link.client_mut().requests().len(), 1);
        }
    }
}

fn resume_snapshot(scope: &str, id: &str) -> Snapshot {
    let mut s = MockEngine::load("home_stopped").unwrap().state().clone();
    s.limits.clear();
    let mut item = row(&s, "resume_scope:C00024");
    item.item_id = "opaque".into();
    item.target = None;
    s.todo.decide_now = vec![item];
    s.todo.fyi.clear();
    s.engine.stops[0].scope = scope.into();
    s.engine.stops[0].targets = vec![id.into()];
    s
}

fn resume_link(s: &Snapshot, events: &[UxEventBody]) -> EngineLink<MockEngine> {
    let script: Vec<_> = events
        .iter()
        .enumerate()
        .map(|(i, event)| json!({"after_s": i + 1, "event": event}))
        .collect();
    let data = json!({"about":"resume target changes","snapshot":s,"script":script});
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

fn advance_resume(link: &mut EngineLink<MockEngine>) {
    link.client_mut().advance(1.0).unwrap();
    assert_eq!(link.poll(), Ok(Sync::Events(1)));
}

fn check_provider(link: &mut EngineLink<MockEngine>, scope: &str, send: bool) {
    let item = row(link.snapshot().unwrap(), "opaque");
    let before = link.client_mut().requests().len();
    let params = ActionParams::Resume {
        scope: scope.into(),
        target: Some("remote".into()),
    };
    let result = link.act(&request("resume", Some(&item), params));
    if send {
        // Without a scripted reply the mock rejects a request it received.
        assert_eq!(result.unwrap().status, ActionStatus::Rejected);
    } else {
        assert_eq!(result, Err(LinkError::InvalidAction));
    }
    assert_eq!(
        link.client_mut().requests().len(),
        before + usize::from(send)
    );
}

#[test]
fn stopped_cards_need_their_own_typed_rows_before_a_provider_can_resume() {
    let mut s = resume_snapshot("vendor", "remote");
    let original = MockEngine::load("home_stopped").unwrap();
    let card = row(original.state(), "resume_scope:C00024");
    s.engine
        .stops
        .push(original.state().engine.stops[0].clone());
    let visible = s
        .cards
        .remove(s.cards.iter().position(|c| c.card_id == "C00024").unwrap());
    let mut link = resume_link(
        &s,
        &[
            UxEventBody::CardUpsert { card: visible },
            UxEventBody::TodoUpsert { item: card },
        ],
    );
    check_provider(&mut link, "vendor", false);
    advance_resume(&mut link);
    check_provider(&mut link, "vendor", false);
    advance_resume(&mut link);
    check_provider(&mut link, "vendor", true);
}

#[test]
fn shrinking_an_ambiguous_stop_list_cannot_reassign_a_lone_row() {
    for (scope, id) in [("vendor", "other"), ("card", "C00999")] {
        let mut s = resume_snapshot("offering", "remote");
        let engine = s.engine.clone();
        s.engine
            .stops
            .push(resume_snapshot(scope, id).engine.stops.remove(0));
        let mut link = resume_link(&s, &[UxEventBody::EngineHealth { engine }]);
        check_provider(&mut link, "offering", false);
        advance_resume(&mut link);
        check_provider(&mut link, "offering", false);
    }
}

#[test]
fn a_second_stop_does_not_permanently_invalidate_the_unchanged_row() {
    let s = resume_snapshot("vendor", "remote");
    let mut both = s.engine.clone();
    both.stops
        .push(resume_snapshot("offering", "other").engine.stops.remove(0));
    let mut other = s.todo.decide_now[0].clone();
    other.item_id = "also-opaque".into();
    let mut link = resume_link(
        &s,
        &[
            UxEventBody::EngineHealth { engine: both },
            UxEventBody::TodoUpsert {
                item: other.clone(),
            },
            UxEventBody::EngineHealth {
                engine: s.engine.clone(),
            },
            UxEventBody::TodoRemoved {
                item_id: other.item_id,
            },
        ],
    );
    for _ in 0..3 {
        advance_resume(&mut link);
        check_provider(&mut link, "vendor", false);
    }
    advance_resume(&mut link);
    check_provider(&mut link, "vendor", true);
}

#[test]
fn a_partial_health_update_cannot_retarget_an_old_resume_row() {
    for (old_scope, old_id, next_scope) in [
        ("card", "C00999", "vendor"),
        ("vendor", "previous", "vendor"),
        ("vendor", "remote", "offering"),
        ("offering", "old", "offering"),
        ("vendor", "remote", "vendor"),
    ] {
        let s = resume_snapshot(old_scope, old_id);
        let mut engine = resume_snapshot(next_scope, "remote").engine;
        if old_scope == next_scope && old_id == "remote" {
            // The same provider was stopped again.
            engine.stops[0].since += 1.0;
        }
        let mut item = s.todo.decide_now[0].clone();
        let same = UxEventBody::TodoUpsert { item: item.clone() };
        item.version += 1;
        item.created_at = engine.stops[0].since;
        let mut link = resume_link(
            &s,
            &[
                UxEventBody::EngineHealth { engine },
                UxEventBody::Heartbeat {},
                same,
                UxEventBody::TodoUpsert { item },
            ],
        );
        for _ in 0..3 {
            advance_resume(&mut link);
            check_provider(&mut link, next_scope, false);
        }
        advance_resume(&mut link);
        check_provider(&mut link, next_scope, true);
    }
}

#[test]
fn a_fresh_snapshot_or_replaced_row_can_establish_the_new_binding() {
    let s = resume_snapshot("card", "C00999");
    let item = s.todo.decide_now[0].clone();
    let events = [
        UxEventBody::EngineHealth {
            engine: resume_snapshot("vendor", "remote").engine,
        },
        UxEventBody::TodoRemoved {
            item_id: item.item_id.clone(),
        },
        UxEventBody::TodoUpsert { item },
    ];
    for reconnect in [true, false] {
        let mut link = resume_link(&s, &events);
        advance_resume(&mut link);
        check_provider(&mut link, "vendor", false);
        if reconnect {
            link.connect().unwrap();
        } else {
            advance_resume(&mut link);
            advance_resume(&mut link);
        }
        check_provider(&mut link, "vendor", true);
    }
}

#[test]
fn a_remaining_row_can_resume_after_the_other_row_is_removed() {
    let mut s = resume_snapshot("vendor", "remote");
    let single = s.engine.clone();
    let mut second = s.todo.decide_now[0].clone();
    second.item_id = "another".into();
    s.todo.decide_now.push(second.clone());
    s.engine.stops[0].targets.push("other".into());
    let mut link = resume_link(
        &s,
        &[
            UxEventBody::EngineHealth {
                engine: single.clone(),
            },
            UxEventBody::TodoRemoved {
                item_id: second.item_id,
            },
            UxEventBody::EngineHealth { engine: single },
        ],
    );
    advance_resume(&mut link);
    check_provider(&mut link, "vendor", false);
    advance_resume(&mut link);
    check_provider(&mut link, "vendor", true);
    advance_resume(&mut link);
    check_provider(&mut link, "vendor", true);
}

#[test]
fn even_an_identical_stop_cannot_reuse_a_row_after_a_gap() {
    let s = resume_snapshot("vendor", "remote");
    let mut cleared = s.engine.clone();
    cleared.stops.clear();
    let mut link = resume_link(
        &s,
        &[
            UxEventBody::EngineHealth { engine: cleared },
            UxEventBody::EngineHealth {
                engine: s.engine.clone(),
            },
        ],
    );
    advance_resume(&mut link);
    check_provider(&mut link, "vendor", false);
    advance_resume(&mut link);
    check_provider(&mut link, "vendor", false);
}
