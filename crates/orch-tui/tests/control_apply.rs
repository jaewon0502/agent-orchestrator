//! An Enter on the displayed plan and an Enter on its confirmation are separate actions.
use orch_contract::{ActionKind, ActionParams, ActionResult, ActionStatus, TodoItem, TodoKind};
use orch_mock::{MockEngine, Scenario, scenario_dir};
use orch_tui::link::{EngineLink, LinkError, Sync};

type Link = EngineLink<MockEngine>;

fn connected(name: &str) -> Link {
    let mut link = Link::new(MockEngine::load(name).unwrap());
    assert_eq!(link.connect(), Ok(Sync::Snapshot));
    link
}

fn displayed(link: &Link) -> &TodoItem {
    let row = &link.snapshot().unwrap().todo.decide_now[0];
    assert_eq!(row.kind, TodoKind::ControlApply);
    assert!(row.detail.is_some());
    row
}

fn enter(link: &mut Link, id: &str, row: &TodoItem) -> String {
    let count = link.client_mut().requests().len();
    let reply = link.control_apply(id.into(), row).unwrap();
    assert_eq!(reply.request_id, id);
    assert_eq!(reply.status, ActionStatus::NeedsConfirm);
    let challenge = reply.challenge.unwrap();
    assert!(challenge.human_only);
    assert_eq!(challenge.op, ActionKind::ControlApply);
    assert_eq!(link.challenge(), Some(&challenge));
    let sent = link.client_mut().requests();
    assert_eq!(sent.len(), count + 1);
    let request = &sent[count];
    assert_eq!(request.request_id, id);
    assert_eq!(request.item_id.as_ref(), Some(&row.item_id));
    assert_eq!(request.expect.item_version, Some(row.version));
    assert!(request.target.is_none());
    assert_eq!(
        request.params,
        ActionParams::ControlApply {
            plan_hash: row.control_apply.as_ref().unwrap().plan_hash.clone(),
        }
    );
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
    assert_eq!(displayed(link), row);
    challenge.challenge_id
}

#[test]
fn a_conflict_requires_reviewing_and_confirming_the_replacement_plan() {
    let mut link = connected("control_apply_review");
    let first = displayed(&link).clone();
    let original = link.snapshot().unwrap().modes.clone();
    let now = link.client_mut().now();
    let old = enter(&mut link, "review-1", &first);
    let refused = link.confirm(&old, "confirm-1".into(), now).unwrap();
    assert_eq!(refused.request_id, "confirm-1");
    assert_eq!(link.client_mut().requests()[1].request_id, "confirm-1");
    assert_eq!(refused.status, ActionStatus::Rejected);
    assert_eq!(refused.error.unwrap().code, "conflict");
    assert!(link.challenge().is_none());
    assert_eq!(link.poll(), Ok(Sync::Events(1)));
    assert_eq!(link.snapshot().unwrap().modes, original);

    let updated = displayed(&link).clone();
    assert_eq!(updated.item_id, first.item_id);
    assert!(updated.version > first.version);
    assert_ne!(updated.detail, first.detail);
    assert_ne!(updated.control_apply, first.control_apply);
    assert_eq!(
        link.control_apply("stale".into(), &first),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(link.client_mut().requests().len(), 2);

    let current = enter(&mut link, "review-2", &updated);
    assert_ne!(current, old);
    assert_eq!(
        link.confirm(&old, "stale-confirm".into(), now),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(link.client_mut().requests().len(), 3);
    let reply = link.confirm(&current, "confirm-2".into(), now).unwrap();
    assert_eq!(reply.request_id, "confirm-2");
    assert_eq!(link.client_mut().requests()[3].request_id, "confirm-2");
    assert_eq!(reply.status, ActionStatus::Done);
    assert!(link.challenge().is_none());
    assert_eq!(link.poll(), Ok(Sync::Events(2)));
    let end = link.snapshot().unwrap();
    assert!(end.todo.decide_now.is_empty());
    assert_eq!(end.modes.human_reserve_pct, 30);
    assert_eq!(link.client_mut().requests().len(), 4);
    assert!(link.client_mut().unused_responses().is_empty());
}

#[test]
fn an_older_engine_can_show_the_changes_but_enter_sends_nothing() {
    let mut link = connected("control_apply_old_engine");
    let row = displayed(&link).clone();
    assert!(link.writable());
    assert!(row.control_apply.is_none());
    assert_eq!(
        link.control_apply("enter".into(), &row),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
    assert!(link.challenge().is_none());
    assert_eq!(displayed(&link), &row);
}

#[test]
fn even_a_well_formed_hash_cannot_authorize_a_different_row_or_contract() {
    let path = scenario_dir().join("control_apply_review.json");
    for change in [
        "old contract",
        "other kind",
        "no action",
        "no hash",
        "no detail",
        "duplicate",
        "other key",
        "choice",
        "no confirmation",
        "not human",
    ] {
        let mut data: Scenario =
            serde_json::from_reader(std::fs::File::open(&path).unwrap()).unwrap();
        let row = &mut data.snapshot.todo.decide_now[0];
        match change {
            "old contract" => data.snapshot.contract_version = "2.0".into(),
            "other kind" => row.kind = TodoKind::ProofFailed,
            "no action" => row.actions.clear(),
            "no hash" => row.control_apply = None,
            "no detail" => row.detail = None,
            "duplicate" => row.actions.push(row.actions[0].clone()),
            "other key" => row.actions[0].key = "x".into(),
            "choice" => {
                let hash = &row.control_apply.as_ref().unwrap().plan_hash;
                row.actions[0].params = serde_json::from_value(serde_json::json!([{
                    "name":"plan_hash","type":"choice","required":true,
                    "choices":[{"value":hash,"label":{"key":"action.control_apply.label"}}]
                }]))
                .unwrap();
            }
            "no confirmation" => row.actions[0].needs_confirm = false,
            "not human" => row.actions[0].human_only = false,
            _ => unreachable!(),
        }
        let mut link = Link::new(MockEngine::new(data).unwrap());
        link.connect().unwrap();
        let shown = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!(
            link.control_apply("enter".into(), &shown),
            Err(LinkError::InvalidAction),
            "{change}"
        );
        assert!(link.client_mut().requests().is_empty());
        assert!(link.challenge().is_none());
    }
}

fn reject_malformed_reply(index: usize, change: impl FnOnce(&mut Scenario)) {
    let path = scenario_dir().join("control_apply_review.json");
    let mut data: Scenario = serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
    change(&mut data);
    let mut link = Link::new(MockEngine::new(data).unwrap());
    link.connect().unwrap();
    let row = displayed(&link).clone();
    let result = if index == 0 {
        link.control_apply("apply".into(), &row)
    } else {
        let now = link.client_mut().now();
        let id = enter(&mut link, "apply", &row);
        link.confirm(&id, "confirm".into(), now)
    };
    assert_eq!(result, Err(LinkError::Protocol));
    assert!(link.challenge().is_none() && !link.writable());
}

#[test]
fn neither_step_of_control_apply_returns_a_goal() {
    for index in [0, 1] {
        reject_malformed_reply(index, |data| {
            let reply = &mut data.responses[index].response;
            reply.result = Some(ActionResult::Goal {
                goal_id: "G1".into(),
            });
            if index == 1 {
                reply.status = ActionStatus::Done;
                reply.error = None;
                data.responses[index].events.clear();
            }
        });
    }
}

#[test]
fn a_conflict_cannot_open_a_confirmation() {
    reject_malformed_reply(0, |data| {
        data.responses[0].response.error = data.responses[1].response.error.clone();
    });
}

#[test]
fn a_conflict_cannot_count_as_a_successful_confirmation() {
    for status in [ActionStatus::Done, ActionStatus::Accepted] {
        reject_malformed_reply(1, |data| {
            data.responses[1].response.status = status;
            data.responses[1].events.clear();
        });
    }
}
