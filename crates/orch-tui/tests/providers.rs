//! A login command is only inspected as data. These tests never hand it to a terminal.
use orch_contract::{
    ActionParams as P, ActionRequest, ActionResult, ActionStatus, Expect, Locale, PromoteStep,
    RunMode, UxEventBody,
};
use orch_mock::{MockEngine, Scenario, ScriptStep};
use orch_tui::link::{EngineLink, LinkError, Sync};
use serde_json::{Value, json};

fn connected(mock: MockEngine) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(mock);
    link.connect().unwrap();
    link
}

fn request(params: P) -> ActionRequest {
    ActionRequest {
        request_id: "open".into(),
        action: params.action(),
        params,
        item_id: None,
        target: None,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

fn responding(request: &ActionRequest, mut response: Value) -> EngineLink<MockEngine> {
    let snapshot = MockEngine::load("settings_default")
        .unwrap()
        .scenario_start();
    response["request_id"] = json!("");
    if let Some(challenge) = response.get_mut("challenge") {
        challenge["expires_at"] = json!(snapshot.at + 90.0);
    }
    let data = json!({
        "about":"Provider action result", "snapshot":snapshot,
        "responses":[{"match":{"action": request.action}, "response":response}]
    });
    connected(MockEngine::from_json(&data.to_string()).unwrap())
}

#[test]
fn a_login_row_for_other_harnesses_does_not_block_onboarding() {
    let file =
        std::fs::File::open(orch_mock::scenario_dir().join("home_single_judge.json")).unwrap();
    let mut snapshot = serde_json::from_reader::<_, Scenario>(file)
        .unwrap()
        .snapshot;
    snapshot.todo.decide_now[0].target = None;
    let data = json!({"about":"A separate unscoped login reminder", "snapshot":snapshot,
        "responses":[{"match":{"action":"cred_connect"},"response":{"status":"done","request_id":"",
        "result":{"kind":"suspend_command","argv":["claude"],
        "hint":{"key":"onboard.suspend.login","args":{"harness":"claude"}}}}}]});
    let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
    let login = |id: &str| request(P::CredConnect { harness: id.into() });
    assert_eq!(link.act(&login("agy")), Err(LinkError::InvalidAction));
    assert_eq!(
        link.act(&login("claude")).unwrap().status,
        ActionStatus::Done
    );
    assert_eq!(link.client_mut().requests().len(), 1);
}

#[test]
fn a_direct_login_and_a_row_choice_only_return_the_selected_command() {
    let mut onboard = connected(MockEngine::load("onboard_no_cli").unwrap());
    let login = |harness: &str| P::CredConnect {
        harness: harness.into(),
    };
    for invalid in ["", "gemini", "claude\n"] {
        assert_eq!(
            onboard.act(&request(login(invalid))),
            Err(LinkError::InvalidAction)
        );
    }
    assert!(onboard.client_mut().requests().is_empty());
    let reply = onboard.act(&request(login("claude"))).unwrap();
    assert!(
        matches!(reply.result, Some(ActionResult::SuspendCommand { argv, .. }) if argv == ["claude"])
    );

    let mut home = connected(MockEngine::load("home_single_judge").unwrap());
    let mut pick = request(login("claude"));
    let row = &home.snapshot().unwrap().todo.decide_now[0];
    pick.item_id = Some(row.item_id.clone());
    pick.expect.item_version = Some(row.version);
    pick.target = row.target.clone();
    assert_eq!(home.act(&pick), Err(LinkError::InvalidAction));
    assert!(home.client_mut().requests().is_empty());
    pick.params = login("agy");
    let reply = home.act(&pick).unwrap();
    assert!(
        matches!(reply.result, Some(ActionResult::SuspendCommand { argv, .. }) if argv == ["agy"])
    );
}

#[test]
fn mismatched_login_hints_and_invalid_commands_do_not_reach_the_screen() {
    let req = request(P::CredConnect {
        harness: "agy".into(),
    });
    let login = json!({"kind":"suspend_command","argv":["agy"],
        "hint":{"key":"onboard.suspend.login","args":{"harness":"agy"}}});
    for issue in [
        "wrong command",
        "missing argv",
        "wrong hint",
        "missing result",
        "rejected",
    ] {
        let mut reply = json!({"status":"done","result":login});
        match issue {
            "wrong command" => reply["result"]["argv"] = json!(["claude"]),
            "missing argv" => reply["result"]["argv"] = json!([]),
            "wrong hint" => reply["result"]["hint"]["args"]["harness"] = json!("claude"),
            "missing result" => reply["result"] = Value::Null,
            _ => reply["status"] = json!("rejected"),
        }
        let mut link = responding(&req, reply);
        assert_eq!(link.act(&req), Err(LinkError::Protocol), "{issue}");
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn promotion_requires_the_selected_step_and_a_separate_human_confirmation() {
    let req = request(P::SettingsPromote {
        step: PromoteStep::Daemon,
    });
    for name in ["promote_linux", "promote_macos"] {
        let mut link = connected(MockEngine::load(name).unwrap());
        let now = link.snapshot().unwrap().at;
        let challenge = link.act(&req).unwrap().challenge.unwrap();
        assert!(challenge.human_only);
        let reply = link
            .confirm(&challenge.challenge_id, "ack".into(), now)
            .unwrap();
        assert!(matches!(
            reply.result,
            Some(ActionResult::PromoteGuide { .. })
        ));
    }
    for (key, human) in [
        ("onboard.promote_step.finish", true),
        ("onboard.promote_step.daemon", false),
    ] {
        let reply = json!({"status":"needs_confirm","challenge":{"challenge_id":"next",
            "op":"settings_promote","human_only":human,"op_label":{"key":key}}});
        let mut link = responding(&req, reply);
        assert_eq!(link.act(&req), Err(LinkError::Protocol));
        assert!(link.challenge().is_none());
    }
}

#[test]
fn promotion_expires_on_a_mode_or_tier_change_but_not_a_locale_switch() {
    let file = std::fs::File::open(orch_mock::scenario_dir().join("promote_linux.json")).unwrap();
    let scenario: Scenario = serde_json::from_reader(file).unwrap();
    let mut unattended = scenario.snapshot.modes.clone();
    let mut promoted = unattended.clone();
    let mut translated = unattended.clone();
    unattended.run_mode = RunMode::Unattended;
    promoted.onboarding_tier += 1;
    translated.locale = Locale::En;

    for (modes, retained) in [(unattended, false), (promoted, false), (translated, true)] {
        let mut data = scenario.clone();
        data.script.push(ScriptStep {
            after_s: 1.0,
            event: UxEventBody::ModesChanged { modes },
        });
        let mut link = connected(MockEngine::new(data).unwrap());
        let req = request(P::SettingsPromote {
            step: PromoteStep::Daemon,
        });
        let id = link.act(&req).unwrap().challenge.unwrap().challenge_id;
        link.client_mut().advance(1.0).unwrap();
        assert_eq!(link.poll(), Ok(Sync::Events(1)));
        assert_eq!(link.challenge().is_some(), retained);
        if !retained {
            assert_eq!(
                link.confirm(&id, "ack".into(), scenario.snapshot.at + 1.0),
                Err(LinkError::NoConfirmation)
            );
            assert_eq!(link.client_mut().requests().len(), 1);
        }
    }
}

#[test]
fn offerings_are_unscoped_and_cannot_skip_the_modal() {
    for enable in [true, false] {
        let change = |id: &str| {
            let offering_id = id.to_owned();
            request(if enable {
                P::OfferingEnable { offering_id }
            } else {
                P::OfferingDisable { offering_id }
            })
        };
        let req = change("claude-a");
        let mut link = responding(&req, json!({"status":"done"}));
        assert_eq!(link.act(&change(" ")), Err(LinkError::InvalidAction));
        let mut stale = req.clone();
        stale.expect.merge_id = Some("M1".into());
        assert_eq!(link.act(&stale), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
        assert_eq!(link.act(&req), Err(LinkError::Protocol));

        let challenge = json!({"challenge_id":"change","op":req.action,"human_only":false,
            "op_label":{"key":format!("action.{}.label", req.action.as_str())}});
        let mut link = responding(
            &req,
            json!({"status":"needs_confirm","challenge":challenge}),
        );
        assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
    }
}
