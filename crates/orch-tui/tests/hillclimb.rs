use orch_contract::{ActionParams, ActionStatus, CardState, Milestone, Snapshot};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, HillclimbChoice, LinkError};
use serde_json::{Value, json};

fn connected(engine: MockEngine) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(engine);
    link.connect().unwrap();
    link
}

fn exhausted() -> EngineLink<MockEngine> {
    let mut link = connected(MockEngine::load("s4_hillclimb_decision").unwrap());
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();
    link
}

fn variant(snapshot: &Snapshot) -> Value {
    json!({"about": "Hillclimb choice validation", "snapshot": snapshot})
}

#[test]
fn finishing_the_official_scenario_moves_the_goal_to_m3_once() {
    let mut link = exhausted();
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    let reply = link
        .decide_hillclimb("finish".into(), &row, HillclimbChoice::Finish)
        .unwrap();
    assert_eq!(reply.status, ActionStatus::Accepted);
    let req = &link.client_mut().requests()[0];
    assert_eq!(req.item_id.as_ref(), Some(&row.item_id));
    assert_eq!(req.expect.item_version, Some(row.version));
    assert_eq!(req.target, row.target);
    assert_eq!(
        req.params,
        ActionParams::HillclimbDecide {
            goal_id: "G1".into(),
            choice: "finish".into()
        }
    );
    link.poll().unwrap();
    let state = link.snapshot().unwrap();
    assert!(state.cards.iter().any(|c| c.goal_id == "G1"
        && c.milestone == Some(Milestone::M3)
        && c.state == CardState::Ready));
    assert!(
        !state
            .todo
            .decide_now
            .iter()
            .any(|i| i.item_id == row.item_id)
    );
    assert_eq!(
        link.decide_hillclimb("again".into(), &row, HillclimbChoice::Finish),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(link.client_mut().requests().len(), 1);
}

#[test]
fn raw_actions_require_the_displayed_goal_choice_and_version() {
    let mut link = exhausted();
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    link.decide_hillclimb("finish".into(), &row, HillclimbChoice::Finish)
        .unwrap();
    let good = link.client_mut().requests()[0].clone();
    let mut link = exhausted();
    for (id, choice) in [("G2", "finish"), ("G1", "other")] {
        let mut bad = good.clone();
        bad.params = ActionParams::HillclimbDecide {
            goal_id: id.into(),
            choice: choice.into(),
        };
        assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    }
    let mut bad = good.clone();
    bad.expect.item_version = None;
    assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    bad.item_id = None;
    bad.target = None;
    assert_eq!(link.act(&bad), Err(LinkError::InvalidAction));
    let mut old = row;
    old.version += 1;
    assert_eq!(
        link.decide_hillclimb("old".into(), &old, HillclimbChoice::More),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn an_offered_choice_outside_the_contract_cannot_authorize_a_raw_action() {
    let mut source = exhausted();
    let mut data = variant(source.snapshot().unwrap());
    let row = source.snapshot().unwrap().todo.decide_now[0].clone();
    source
        .decide_hillclimb("finish".into(), &row, HillclimbChoice::Finish)
        .unwrap();
    let mut request = source.client_mut().requests()[0].clone();
    request.params = ActionParams::HillclimbDecide {
        goal_id: "G1".into(),
        choice: "other".into(),
    };
    data["snapshot"]["todo"]["decide_now"][0]["actions"][0]["params"][0]["choices"][0]["value"] =
        json!("other");
    let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
    assert_eq!(link.act(&request), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn inactive_goals_and_ambiguous_or_missing_choices_stay_local() {
    let baseline = variant(exhausted().snapshot().unwrap());
    let row = &baseline["snapshot"]["todo"]["decide_now"][0];
    let action = &row["actions"][0];
    let picker = &action["params"][0];
    let choices = &picker["choices"];
    let mut ambiguous = action.clone();
    ambiguous["params"][0]["choices"] = json!([choices[0], choices[0]]);
    let goal = &baseline["snapshot"]["goals"][0];
    for (path, value) in [
        ("/goals", json!([goal, goal])),
        ("/goals/0/phase", json!("done")),
        ("/goals/0/playbook", json!("feature")),
        ("/todo", json!({"decide_now":[], "fyi":[row]})),
        ("/todo/decide_now/0/kind", json!("arena_result")),
        ("/todo/decide_now/0/actions", json!([action, action])),
        ("/todo/decide_now/0/actions", json!([action, ambiguous])),
        ("/todo/decide_now/0/actions/0/params", json!([])),
        ("/todo/decide_now/0/actions/0/params/0/type", json!("text")),
        (
            "/todo/decide_now/0/actions/0/params",
            json!([picker, picker]),
        ),
        (
            "/todo/decide_now/0/actions/0/params/0/choices",
            json!([choices[1]]),
        ),
        (
            "/todo/decide_now/0/actions/0/params/0/choices",
            json!([choices[0], choices[0]]),
        ),
    ] {
        let mut data = baseline.clone();
        *data["snapshot"].pointer_mut(path).unwrap() = value;
        let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
        let board = &link.snapshot().unwrap().todo;
        let row = board
            .decide_now
            .first()
            .or_else(|| board.fyi.first())
            .unwrap()
            .clone();
        assert_eq!(
            link.decide_hillclimb("more".into(), &row, HillclimbChoice::More),
            Err(LinkError::InvalidAction),
            "{path}"
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn the_selected_choice_keeps_its_own_confirmation_policy() {
    let mut data = variant(exhausted().snapshot().unwrap());
    let actions = &mut data["snapshot"]["todo"]["decide_now"][0]["actions"];
    let mut more = actions[0].clone();
    let mut finish = more.clone();
    more["params"][0]["choices"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    finish["params"][0]["choices"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    more["human_only"] = json!(true);
    more["needs_confirm"] = json!(true);
    *actions = json!([finish, more]);
    data["responses"] = json!([{"match":{"action":"hillclimb_decide","params":{"choice":"more"}},
        "response":{"request_id":"","status":"needs_confirm","challenge":{"challenge_id":"extra","op":"hillclimb_decide",
            "human_only":true,"op_label":{"key":"action.hillclimb_decide.label"},"expires_at":data["snapshot"]["at"].as_f64().unwrap() + 60.0}}}]);
    let goal_id = data["snapshot"]["goals"][0]["goal_id"].clone();
    data["script"] = json!([{"after_s":1,"event":{"kind":"goal_phase","goal_id":goal_id,
        "prev":"running","phase":"done"}}]);
    let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
    let row = link.snapshot().unwrap().todo.decide_now[0].clone();
    let response = link
        .decide_hillclimb("more".into(), &row, HillclimbChoice::More)
        .unwrap();
    assert_eq!(response.status, ActionStatus::NeedsConfirm);
    assert!(link.challenge().unwrap().human_only);
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();
    assert!(link.challenge().is_none());
    data["responses"][0]["response"]["challenge"]["human_only"] = json!(false);
    let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
    assert_eq!(
        link.decide_hillclimb("more".into(), &row, HillclimbChoice::More),
        Err(LinkError::Protocol)
    );
    assert!(link.challenge().is_none());
}
