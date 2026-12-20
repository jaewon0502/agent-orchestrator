//! A login command is only inspected as data. These tests never hand it to a terminal.
use orch_contract::{
    ActionParams as P, ActionRequest, ActionResult, ActionStatus, ApprovalMode, BlueprintRef,
    Expect, Locale, PromoteStep, RunMode, Snapshot, TargetRef, UxEventBody, ids::Kind,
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
    for invalid in ["", " ", "claude\n", "cla\u{7}ude"] {
        assert_eq!(
            onboard.act(&request(login(invalid))),
            Err(LinkError::InvalidAction)
        );
    }
    let mut targeted = request(login("claude"));
    targeted.target = Some(TargetRef::new(Kind::Repo, "R1").unwrap());
    let mut revised = request(login("claude"));
    revised.expect.blueprint = Some(BlueprintRef {
        goal_id: "G1".into(),
        version: 1,
        hash: "unexpected".into(),
    });
    for invalid in [targeted, revised] {
        assert_eq!(onboard.act(&invalid), Err(LinkError::InvalidAction));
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

fn login_reply(harness: &str, argv: &[&str]) -> Value {
    json!({"status":"done","result":{"kind":"suspend_command","argv":argv,
        "hint":{"key":"onboard.suspend.login","args":{"harness":harness}}}})
}

#[test]
fn a_custom_harness_keeps_direct_and_wrapped_login_commands_exactly() {
    let req = request(P::CredConnect {
        harness: "custom-cli".into(),
    });
    let commands: [&[&str]; 3] = [
        &["custom-cli", "login"],
        &["env", "CLI_MODE=", "custom-cli", "--label", "two words", ""],
        &["orch", "helper", "login", "custom-cli"],
    ];
    for command in commands {
        let mut link = responding(&req, login_reply("custom-cli", command));
        let reply = link.act(&req).unwrap();
        assert!(
            matches!(reply.result, Some(ActionResult::SuspendCommand { argv, .. }) if argv == command)
        );
        assert!(link.writable());
        assert_eq!(link.client_mut().requests(), std::slice::from_ref(&req));
    }
    // A refusal or a stale reply carries no command to run.
    for status in ["rejected", "stale"] {
        let mut link = responding(&req, json!({ "status": status }));
        assert!(link.act(&req).unwrap().result.is_none());
        assert!(link.writable());
    }
}

#[test]
fn login_rows_keep_their_ambiguity_and_multiplicity_rules() {
    let file =
        std::fs::File::open(orch_mock::scenario_dir().join("home_single_judge.json")).unwrap();
    let mut snapshot = serde_json::from_reader::<_, Scenario>(file)
        .unwrap()
        .snapshot;
    snapshot.todo.decide_now[0].target = None;
    let connect = |snapshot: &Snapshot| {
        let data = json!({"about":"Ambiguous login rows", "snapshot":snapshot,
            "responses":[{"match":{"action":"cred_connect"},"response":{"status":"rejected","request_id":""}}]});
        connected(MockEngine::from_json(&data.to_string()).unwrap())
    };
    let direct = |harness: &str| {
        request(P::CredConnect {
            harness: harness.into(),
        })
    };
    let bound = |snapshot: &Snapshot, harness: &str| {
        let row = &snapshot.todo.decide_now[0];
        let mut r = direct(harness);
        r.item_id = Some(row.item_id.clone());
        r.expect.item_version = Some(row.version);
        r
    };
    let row_spec = |s: &Snapshot| {
        s.todo.decide_now[0]
            .actions
            .iter()
            .position(|a| a.params.iter().any(|p| p.name == "harness"))
            .unwrap()
    };

    // Login has no modal. Sending this row could never complete the direct login flow.
    for human_only in [false, true] {
        let mut inconsistent = snapshot.clone();
        let i = row_spec(&inconsistent);
        let spec = &mut inconsistent.todo.decide_now[0].actions[i];
        spec.needs_confirm = !human_only;
        spec.human_only = human_only;
        let mut link = connect(&inconsistent);
        assert_eq!(
            link.act(&bound(&inconsistent, "agy")),
            Err(LinkError::InvalidAction)
        );
        assert!(link.client_mut().requests().is_empty());
        assert!(link.writable());
    }

    // A choice listed twice does not identify one button.
    let mut duplicated = snapshot.clone();
    let i = row_spec(&duplicated);
    let choices = &mut duplicated.todo.decide_now[0].actions[i].params[0].choices;
    let agy = choices.iter().find(|c| c.value == "agy").unwrap().clone();
    choices.push(agy);
    let mut link = connect(&duplicated);
    assert_eq!(
        link.act(&bound(&duplicated, "agy")),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());

    // A second action spec is ambiguous even when each spec has just one picker.
    let mut two_specs = snapshot.clone();
    let i = row_spec(&two_specs);
    let actions = &mut two_specs.todo.decide_now[0].actions;
    actions.push(actions[i].clone());
    let mut link = connect(&two_specs);
    assert_eq!(
        link.act(&bound(&two_specs, "agy")),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());

    // An unbounded selector can cover any CLI. It cannot be bypassed by a direct login.
    let mut two_pickers = snapshot.clone();
    let i = row_spec(&two_pickers);
    let params = &mut two_pickers.todo.decide_now[0].actions[i].params;
    let second = params[0].clone();
    params.push(second);
    let mut no_choices = snapshot.clone();
    let i = row_spec(&no_choices);
    no_choices.todo.decide_now[0].actions[i].params[0]
        .choices
        .clear();
    let mut text = snapshot.clone();
    let i = row_spec(&text);
    text.todo.decide_now[0].actions[i].params[0].r#type = "text".into();
    for ambiguous in [two_pickers, no_choices, text] {
        let mut link = connect(&ambiguous);
        for req in [direct("custom-cli"), bound(&ambiguous, "agy")] {
            assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
        }
        assert!(link.client_mut().requests().is_empty());
    }

    // A custom CLI that the row does offer is bound to the row and its version.
    let mut custom = snapshot.clone();
    let i = row_spec(&custom);
    custom.todo.decide_now[0].actions[i].params[0].choices[0].value = "custom-cli".into();
    let mut stale = bound(&custom, "custom-cli");
    stale.expect.item_version = Some(custom.todo.decide_now[0].version + 1);
    let mut link = connect(&custom);
    for req in [direct("custom-cli"), stale] {
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(
        link.act(&bound(&custom, "custom-cli")).unwrap().status,
        ActionStatus::Rejected
    );
}

#[test]
fn malformed_or_unrelated_login_replies_do_not_reach_the_screen() {
    let req = request(P::CredConnect {
        harness: "agy".into(),
    });
    for issue in [
        "missing argv",
        "empty program",
        "blank program",
        "control in program",
        "control in argument",
        "wrong hint key",
        "hint for another harness",
        "missing hint argument",
        "extra hint argument",
        "hint text argument",
        "missing result",
        "unrelated result",
        "conflicting error",
        "accepted",
        "rejected with a command",
        "stale with a command",
    ] {
        let mut reply = login_reply("agy", &["env", "agy"]);
        match issue {
            "missing argv" => reply["result"]["argv"] = json!([]),
            "empty program" => reply["result"]["argv"] = json!(["", "agy"]),
            "blank program" => reply["result"]["argv"] = json!(["  ", "agy"]),
            "control in program" => reply["result"]["argv"] = json!(["env\n", "agy"]),
            "control in argument" => reply["result"]["argv"] = json!(["env", "agy\u{1b}[2J"]),
            "wrong hint key" => {
                reply["result"]["hint"]["key"] = json!("onboard.promote_step.daemon")
            }
            "hint for another harness" => {
                reply["result"]["hint"]["args"]["harness"] = json!("claude")
            }
            "missing hint argument" => reply["result"]["hint"]["args"] = json!({}),
            "extra hint argument" => reply["result"]["hint"]["args"]["extra"] = json!("x"),
            "hint text argument" => {
                reply["result"]["hint"]["text_args"] =
                    json!({"note":{"text":"x","origin":"engine","tainted":false}})
            }
            "missing result" => reply["result"] = Value::Null,
            "unrelated result" => reply["result"] = json!({"kind":"goal","goal_id":"G1"}),
            "conflicting error" => {
                reply["error"] = json!({"code":"refused","message":{"key":"error.refused"}})
            }
            "accepted" => reply["status"] = json!("accepted"),
            "rejected with a command" => reply["status"] = json!("rejected"),
            _ => reply["status"] = json!("stale"),
        }
        let mut link = responding(&req, reply);
        assert_eq!(link.act(&req), Err(LinkError::Protocol), "{issue}");
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn promotion_requires_a_separate_human_confirmation_but_no_fixed_label() {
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

    // The label only names the change in the modal. Another one opens the same
    // human-only dialog, and only the separate confirmation returns the guide.
    let file = std::fs::File::open(orch_mock::scenario_dir().join("promote_linux.json")).unwrap();
    let mut data: Value = serde_json::from_reader(file).unwrap();
    let mut relabelled = 0;
    for entry in data["responses"].as_array_mut().unwrap() {
        if let Some(key) = entry.pointer_mut("/response/challenge/op_label/key")
            && *key == "onboard.promote_step.daemon"
        {
            *key = json!("action.settings_promote.label");
            relabelled += 1;
        }
    }
    assert_eq!(relabelled, 1);
    let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
    let now = link.snapshot().unwrap().at;
    let challenge = link.act(&req).unwrap().challenge.unwrap();
    assert_eq!(
        challenge.op_label.key.as_str(),
        "action.settings_promote.label"
    );
    assert!(challenge.human_only);
    assert_eq!(link.client_mut().requests().len(), 1);
    let reply = link
        .confirm(&challenge.challenge_id, "ack".into(), now)
        .unwrap();
    assert!(matches!(
        reply.result,
        Some(ActionResult::PromoteGuide { .. })
    ));
}

fn confirmation_link(
    req: &ActionRequest,
    prompt_error: Value,
    mut reply: Value,
) -> EngineLink<MockEngine> {
    let mut snapshot = MockEngine::load("s5_web").unwrap().scenario_start();
    snapshot.limits.clear();
    reply["request_id"] = json!("");
    let data = json!({"about":"Bound confirmations", "snapshot":snapshot,"responses":[
        {"match":{"action":req.action},"response":{
            "request_id":"","status":"needs_confirm","error":prompt_error,"challenge":{
                "challenge_id":"apply","op":req.action,"expires_at":snapshot.at+60.0,
                "human_only":req.action.always_human_only(),
                "op_label":{"key":format!("action.{}.label",req.action.as_str())}
            }
        }},
        {"match":{"action":"confirm","params":{"challenge_id":"apply"}},"response":reply}
    ]});
    connected(MockEngine::from_json(&data.to_string()).unwrap())
}

fn confirmed_changes() -> [P; 4] {
    [
        P::GoalSetApprovalMode {
            goal_id: "G3".into(),
            mode: ApprovalMode::Auto,
        },
        P::OfferingEnable {
            offering_id: "claude-a".into(),
        },
        P::OfferingDisable {
            offering_id: "claude-a".into(),
        },
        P::SettingsPromote {
            step: PromoteStep::Daemon,
        },
    ]
}

#[test]
fn an_error_cannot_open_a_confirmation_prompt() {
    for params in confirmed_changes() {
        let req = request(params);
        let error = json!({"code":"refused","message":{"key":"error.refused"}});
        let mut link = confirmation_link(&req, error, json!({"status":"rejected"}));
        assert_eq!(link.act(&req), Err(LinkError::Protocol), "{:?}", req.action);
        assert!(link.snapshot().is_none() && link.challenge().is_none());
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

#[test]
fn confirmed_changes_allow_errors_only_on_refusal_or_stale_state() {
    for params in confirmed_changes() {
        let req = request(params);
        for status in ["rejected", "stale", "accepted", "done"] {
            let reply = json!({"status":status,"error":{"code":"refused","message":{"key":"error.refused"}}});
            let mut link = confirmation_link(&req, Value::Null, reply);
            let now = link.snapshot().unwrap().at;
            assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
            let result = link.confirm("apply", "ack".into(), now);
            match status {
                "rejected" => assert_eq!(result.unwrap().status, ActionStatus::Rejected),
                "stale" => assert_eq!(result.unwrap().status, ActionStatus::Stale),
                _ => {
                    assert_eq!(
                        result,
                        Err(LinkError::Protocol),
                        "{:?} {status}",
                        req.action
                    );
                    assert!(link.snapshot().is_none());
                }
            }
            assert!(link.challenge().is_none());
            assert_eq!(link.client_mut().requests().len(), 2);
        }
    }
}

#[test]
fn confirmation_results_are_bound_to_the_original_action() {
    let confirm = |params: P, status: &str, result: Value| {
        let req = request(params);
        let mut link =
            confirmation_link(&req, Value::Null, json!({"status":status,"result":result}));
        let now = link.snapshot().unwrap().at;
        assert_eq!(link.act(&req).unwrap().status, ActionStatus::NeedsConfirm);
        let reply = link.confirm("apply", "ack".into(), now);
        assert!(link.challenge().is_none());
        assert_eq!(link.snapshot().is_none(), reply.is_err());
        reply
    };
    let promote = P::SettingsPromote {
        step: PromoteStep::Daemon,
    };
    for result in [
        Value::Null,
        login_reply("agy", &["fixture"])["result"].clone(),
    ] {
        assert_eq!(
            confirm(promote.clone(), "done", result),
            Err(LinkError::Protocol)
        );
    }
    assert_eq!(
        confirm(promote, "rejected", Value::Null).unwrap().status,
        ActionStatus::Rejected
    );
    for params in confirmed_changes() {
        assert_eq!(
            confirm(
                params.clone(),
                "done",
                json!({"kind":"goal","goal_id":"G1"})
            ),
            Err(LinkError::Protocol)
        );
        assert_eq!(
            confirm(params.clone(), "accepted", Value::Null)
                .unwrap()
                .status,
            ActionStatus::Accepted
        );
        // A completed promotion returns the guide covered above.
        if !matches!(params, P::SettingsPromote { .. }) {
            assert_eq!(
                confirm(params, "done", Value::Null).unwrap().status,
                ActionStatus::Done
            );
        }
    }
}

#[test]
fn promotion_rejects_a_weak_mismatched_or_skipped_confirmation() {
    let req = request(P::SettingsPromote {
        step: PromoteStep::Daemon,
    });
    let challenge = |op: &str, human: bool| {
        json!({"status":"needs_confirm","challenge":{"challenge_id":"next","op":op,
            "human_only":human,"op_label":{"key":"action.settings_promote.label"}}})
    };
    let mut early_guide = challenge("settings_promote", true);
    early_guide["result"] = json!({"kind":"promote_guide","steps":[]});
    for (issue, reply) in [
        ("ordinary modal", challenge("settings_promote", false)),
        ("another op", challenge("settings_pin", true)),
        ("no challenge", json!({"status":"needs_confirm"})),
        ("skipped", json!({"status":"done"})),
        ("guide before confirming", early_guide),
    ] {
        let mut link = responding(&req, reply);
        assert_eq!(link.act(&req), Err(LinkError::Protocol), "{issue}");
        assert!(link.challenge().is_none() && link.snapshot().is_none());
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
fn promotion_and_offering_changes_reject_targets_revisions_and_matching_rows() {
    let file =
        std::fs::File::open(orch_mock::scenario_dir().join("home_single_judge.json")).unwrap();
    let source = serde_json::from_reader::<_, Scenario>(file)
        .unwrap()
        .snapshot;
    for params in [
        P::SettingsPromote {
            step: PromoteStep::Daemon,
        },
        P::OfferingEnable {
            offering_id: "claude-a".into(),
        },
        P::OfferingDisable {
            offering_id: "claude-a".into(),
        },
    ] {
        let req = request(params);
        let mut link = responding(&req, json!({"status":"rejected"}));
        let mut targeted = req.clone();
        targeted.target = Some(TargetRef::new(Kind::Repo, "R1").unwrap());
        let mut revised = req.clone();
        revised.expect.blueprint = Some(BlueprintRef {
            goal_id: "G1".into(),
            version: 1,
            hash: "stale".into(),
        });
        for invalid in [targeted, revised] {
            assert_eq!(link.act(&invalid), Err(LinkError::InvalidAction));
        }
        assert!(link.client_mut().requests().is_empty());
        assert_eq!(link.act(&req).unwrap().status, ActionStatus::Rejected);

        // The action, row, target and version all match. Only the scope is forbidden.
        let mut snapshot = source.clone();
        let row = &mut snapshot.todo.decide_now[0];
        row.target = None;
        row.actions[0].action = Some(req.action);
        row.actions[0].params.clear();
        let mut bound = req;
        bound.item_id = Some(row.item_id.clone());
        bound.expect.item_version = Some(row.version);
        let data = json!({"about":"Unexpected settings row","snapshot":snapshot});
        let mut link = connected(MockEngine::from_json(&data.to_string()).unwrap());
        assert_eq!(link.act(&bound), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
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
        let mut link = responding(
            &req,
            json!({"status":"needs_confirm","challenge":challenge,
                   "result":{"kind":"goal","goal_id":"G1"}}),
        );
        assert_eq!(link.act(&req), Err(LinkError::Protocol));
        assert!(link.challenge().is_none() && link.snapshot().is_none());
    }
}
