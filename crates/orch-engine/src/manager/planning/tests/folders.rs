//! Designs with a check or a package in a folder (DESIGN.md §27.1, §27.8): who may agree to one,
//! and that this engine, which runs every check at the top, starts none.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

use orch_contract::{CONTRACT_VERSION, Check as Checks, SCREENS_SHOW_FOLDERS, TOP_FOLDER};
use serde_json::Value;

use super::*;
use crate::human::server::ServerOptions;

const OLDER: &str = "2.0";

/// What the screens that do not show folders say in `ux_hello`.
fn without_folders() -> Vec<Option<&'static str>> {
    let current = (!SCREENS_SHOW_FOLDERS).then_some(Some(CONTRACT_VERSION));
    [Some(OLDER), None].into_iter().chain(current).collect()
}

fn check(bp: &mut Blueprint) -> &mut orch_contract::JUnitCheck {
    let mut checks = bp.contracts.verification.checks.iter_mut();
    checks
        .find_map(|c| match c {
            Checks::JUnitCheck(c) => Some(c),
            _ => None,
        })
        .unwrap()
}

impl Room {
    /// The next version of the design, which nobody confirmed, runs its full test in `folder`.
    fn moves_to(&mut self, folder: &str) -> Test {
        let mut bp = self.goal().blueprint.ok_or("no design")?;
        bp.version += 1;
        bp.hash.clear();
        bp.confirmed = None;
        check(&mut bp).cwd = folder.into();
        save_blueprint(&mut self.db, &bp).map_err(|e| format!("{e:?}"))?;
        Ok(())
    }

    /// Every stored design runs its full test in `web`, as an engine that runs folders would
    /// have left it.
    fn stored_in_a_folder(&self) -> Test {
        self.db.execute(
            "UPDATE blueprints SET contracts_json =
                 json_set(contracts_json, '$.verification.checks[1].cwd', 'web')",
            [],
        )?;
        Ok(())
    }

    fn asks(&self, params: ActionParams) -> Value {
        let confirms = matches!(params, ActionParams::BlueprintConfirm {});
        let req = ActionRequest {
            request_id: format!("r-{}", params.action().as_str()),
            action: params.action(),
            item_id: None,
            target: TargetRef::new(Kind::Goal, &self.goal).ok(),
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: self.on_screen().filter(|_| confirms),
                merge_id: None,
            },
        };
        json!({"v": 1, "id": "a", "op": "ux_act", "args": req})
    }

    fn query(&self, name: &str) -> Value {
        let mut args = json!({"name": name});
        if name == "blueprint" {
            args["goal_id"] = self.goal.as_str().into();
        }
        json!({"v": 1, "id": "q", "op": "ux_query", "args": args})
    }
}

/// What a screen that says hello with `version`, or says none, is answered to `line`.
fn answered(room: &Room, script: &Script, version: Option<&str>, line: &Value) -> Test<Value> {
    let verdict = || PeerVerdict {
        level: PeerLevel::Operate,
        reasons: Vec::new(),
        agent: None,
    };
    let anyone = ServerOptions::new(Arc::new(move |_| PeerContext::new(None, verdict())));
    let mut measure = || None;
    let mut resident = open(room, &mut measure, script);
    resident.serve_humans(anyone)?;
    let hello = version
        .map(|v| json!({"v": 1, "id": "h", "op": "ux_hello", "args": {"contract_version": v}}));
    let mut peer = UnixStream::connect(room.paths.human_socket())?;
    peer.set_read_timeout(Some(Duration::from_secs(60)))?;
    let lines: Vec<String> = hello.iter().chain([line]).map(Value::to_string).collect();
    let asked = std::thread::spawn(move || -> std::io::Result<String> {
        let mut answers = BufReader::new(peer.try_clone()?);
        let mut answer = String::new();
        for line in lines {
            writeln!(peer, "{line}")?;
            answer.clear();
            answers.read_line(&mut answer)?;
        }
        Ok(answer)
    });
    // A plan that starts is worked on in the next step, and the Python of the room runs no test.
    // On a busy machine that step comes before the screen has read its answer.
    let mut failed = None;
    while failed.is_none() && !asked.is_finished() {
        failed = resident.step(&mut Nothing::default()).err();
    }
    let answer = asked.join().map_err(|_| "the screen failed")?;
    if let (Err(_), Some(e)) = (&answer, failed) {
        return Err(e.into());
    }
    Ok(serde_json::from_str(&answer?)?)
}

fn refused(answer: &Value) {
    let error = &answer["result"]["error"];
    assert_eq!(answer["result"]["status"], "rejected", "{answer}");
    assert_eq!(error["code"], "bad_version");
    assert_eq!(error["message"]["key"], "error.bad_version");
}

/// A goal in `launching` whose plan is of the design confirmed as version 1.
fn planned(script: &Script) -> Test<Room> {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    run_until_settled(&room, script);
    room.confirm();
    run_until_settled(&room, script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    Ok(room)
}

#[test]
fn a_design_in_folders_is_confirmed_only_by_a_screen_that_shows_the_folders() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    room.moves_to("web")?;
    let enter = room.asks(ActionParams::BlueprintConfirm {});
    // It names the very version and hash, and is refused all the same.
    for version in without_folders() {
        let answer = answered(&room, &script, version, &enter)?;
        refused(&answer);
        assert_eq!(room.phase(), GoalPhase::Blueprint);
        assert!(room.goal().blueprint.is_some_and(|b| b.confirmed.is_none()));
        let answer = answered(&room, &script, version, &room.query("blueprint"))?;
        // On `bad_version` the client would end its whole session.
        assert_eq!(answer["error"]["code"], "not_found", "{answer}");
        let answer = answered(&room, &script, version, &room.query("snapshot"))?;
        let session = &answer["result"]["phase0"][0];
        assert_eq!(session["goal_id"], room.goal.as_str());
        assert_eq!(session["blueprint"], Value::Null);
        let row = &answer["result"]["todo"]["decide_now"][0];
        assert_eq!(row["target"]["id"], room.goal.as_str());
        assert_eq!(row["title"]["key"], "error.bad_version");
    }
    if SCREENS_SHOW_FOLDERS {
        let current = Some(CONTRACT_VERSION);
        let answer = answered(&room, &script, current, &room.query("blueprint"))?;
        let checks = &answer["result"]["contracts"]["verification"]["checks"];
        assert_eq!(checks[1]["cwd"], "web", "{answer}");
        let answer = answered(&room, &script, current, &enter)?;
        assert_eq!(answer["result"]["status"], "done", "{answer}");
    } else {
        room.confirm();
    }

    // This engine would run the check at the top, so it prepares nothing.
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::PrepFailed);
    assert_eq!(read::kv_get(&room.db, "repo:R1:full_test")?, None);
    Ok(())
}

#[test]
fn an_older_screen_confirms_and_starts_a_design_at_the_top_as_before() -> Test {
    let room = Room::new(ApprovalMode::ReviewImportant)?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    run_until_settled(&room, &script);
    let stored = serde_json::to_value(room.goal().blueprint)?;
    let answer = answered(&room, &script, Some(OLDER), &room.query("blueprint"))?;
    for part in ["verification", "environment"] {
        assert_eq!(
            answer["result"]["contracts"][part],
            stored["contracts"][part]
        );
    }
    let enter = room.asks(ActionParams::BlueprintConfirm {});
    let answer = answered(&room, &script, Some(OLDER), &enter)?;
    assert_eq!(answer["result"]["status"], "done", "{answer}");
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    let start = room.asks(ActionParams::LaunchNow {});
    let answer = answered(&room, &script, Some(OLDER), &start)?;
    assert_eq!(answer["result"]["status"], "done", "{answer}");
    assert_eq!(room.phase(), GoalPhase::Running);
    Ok(())
}

#[test]
fn the_plan_of_a_design_in_folders_is_not_started_by_a_screen_without_them() -> Test {
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    let room = planned(&script)?;
    room.stored_in_a_folder()?;
    for params in [ActionParams::LaunchNow {}, ActionParams::LaunchSeedOnly {}] {
        let start = room.asks(params);
        for version in without_folders() {
            refused(&answered(&room, &script, version, &start)?);
            assert_eq!(room.phase(), GoalPhase::Launching);
        }
    }
    if SCREENS_SHOW_FOLDERS {
        let start = room.asks(ActionParams::LaunchNow {});
        let answer = answered(&room, &script, Some(CONTRACT_VERSION), &start)?;
        assert_eq!(answer["result"]["status"], "done", "{answer}");
    }
    Ok(())
}

#[test]
fn a_later_design_at_the_top_does_not_let_the_plan_of_one_in_folders_start() -> Test {
    for params in [ActionParams::LaunchSeedOnly {}, ActionParams::LaunchNow {}] {
        let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
        let mut room = planned(&script)?;
        room.stored_in_a_folder()?;
        room.moves_to(TOP_FOLDER)?;
        let start = room.asks(params);
        for version in without_folders() {
            refused(&answered(&room, &script, version, &start)?);
            assert_eq!(room.phase(), GoalPhase::Launching);
        }
    }
    Ok(())
}

#[test]
fn a_later_design_in_folders_does_not_stop_the_plan_of_one_at_the_top() -> Test {
    for (params, started) in [
        (ActionParams::LaunchSeedOnly {}, GoalPhase::SeedOnly),
        (ActionParams::LaunchNow {}, GoalPhase::Running),
    ] {
        let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
        let mut room = planned(&script)?;
        room.moves_to("web")?;
        let start = room.asks(params);
        let answer = answered(&room, &script, Some(OLDER), &start)?;
        assert_eq!(answer["result"]["status"], "done", "{answer}");
        assert_eq!(room.phase(), started);
    }
    Ok(())
}

#[test]
fn a_confirmation_goes_by_the_design_on_the_screen_and_not_by_an_earlier_one() -> Test {
    for (confirmed, open) in [("web", TOP_FOLDER), (TOP_FOLDER, "web")] {
        let mut room = Room::new(ApprovalMode::ReviewImportant)?;
        let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
        run_until_settled(&room, &script);
        room.moves_to(confirmed)?;
        room.confirm();
        room.moves_to(open)?;
        let goal = room.goal.clone();
        orch_store::write(&mut room.db, |tx| {
            v4::set_goal_phase(tx, &goal, "blueprint", 11.0).map(|_| ())
        })?;
        let enter = room.asks(ActionParams::BlueprintConfirm {});
        let answer = answered(&room, &script, Some(OLDER), &enter)?;
        if open == TOP_FOLDER {
            assert_eq!(answer["result"]["status"], "done", "{answer}");
        } else {
            refused(&answer);
            assert_eq!(room.phase(), GoalPhase::Blueprint);
        }
    }
    Ok(())
}
