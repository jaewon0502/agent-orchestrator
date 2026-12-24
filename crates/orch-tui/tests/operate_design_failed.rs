//! Screen 1 after a first design could not be made: what the person wrote stays, and the page
//! says where it is (DESIGN.md §25.2, §27.7).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::{ActionKind, ActionParams};
use orch_tui::{i18n::ScreenText as T, maedeup::operate::Job};
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

const MINE: &str = "mine = 1\n";

/// `s1_design_failed`, whose engine refuses what the person writes in the empty form. The
/// failure is there from the 30th second.
fn failed() -> Value {
    let mut data = scenario("s1_design_failed");
    let refused = scenario("s1_violations")["responses"][0]["response"].clone();
    data["responses"]
        .as_array_mut()
        .unwrap()
        .push(json!({"match": {"action": "blueprint_replace"}, "response": refused}));
    data
}

/// The session as the scenario leaves it.
fn session(data: &Value) -> Value {
    data["script"][0]["event"].clone()
}

/// The first design, which the scenario makes on request.
fn first_design(data: &Value) -> Value {
    data["responses"][1]["events"][0].clone()
}

/// The engine makes the design again: neither a design nor a failure.
fn making(data: &Value) -> Value {
    let mut event = session(data);
    event["session"]["failure"] = Value::Null;
    event
}

fn row(data: &Value) -> Value {
    data["script"][1]["event"].clone()
}

fn row_gone(data: &Value) -> Value {
    json!({"kind": "todo_removed", "item_id": row(data)["item"]["item_id"]})
}

fn later(data: &mut Value, second: u32, events: impl IntoIterator<Item = Value>) {
    let script = data["script"].as_array_mut().unwrap();
    script.extend(
        events
            .into_iter()
            .map(|event| json!({"after_s": second, "event": event})),
    );
}

fn start(data: &Value) -> Rig {
    Rig::start(data, 60.0, OPERATE)
}

/// The text of the design that the editor was given.
fn opened(r: &mut Rig) -> Vec<String> {
    r.key('v');
    r.idle();
    match r.screen.take_edit() {
        Some(Job::Files(files)) => files.into_iter().map(|(_, text)| text).collect(),
        _ => panic!("nothing to edit"),
    }
}

fn save(r: &mut Rig) {
    let files = vec![MINE.to_owned(), "# 설계안\n".to_owned()];
    r.screen.edited(Ok(Some(files)), r.now);
}

fn typed(r: &mut Rig, text: &str) {
    r.key('e');
    text.chars().for_each(|c| r.key(c));
    assert!(r.draw().contains(text));
}

#[test]
fn a_refused_form_says_that_the_text_is_still_here() {
    let mut r = start(&failed());
    assert!(!r.draw().contains(ko(T::HandKept)));
    opened(&mut r);
    save(&mut r);
    r.idle();
    let shown = r.draw();
    for text in [T::DesignFailed, T::Violations, T::HandKept] {
        assert!(shown.contains(ko(text)), "no {text:?}:\n{shown}");
    }
    assert_eq!(opened(&mut r)[0], MINE);
    let kinds = [ActionKind::BlueprintExport, ActionKind::BlueprintReplace];
    assert_eq!(r.kinds(), kinds);
}

#[test]
fn a_form_that_never_left_says_so_after_the_connection_returns() {
    let mut r = start(&failed());
    opened(&mut r);
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    save(&mut r);
    r.wire.down.store(false, SeqCst);
    r.until("the connection", |r| r.screen.connected());
    r.settle();
    assert!(r.draw().contains(ko(T::HandKept)), "{}", r.draw());
    assert_eq!(r.kinds(), [ActionKind::BlueprintExport]);
}

/// Another screen changes how much the person reviews. The design is as failed as before.
#[test]
fn a_typed_request_stays_while_the_design_is_still_failed() {
    let mut data = failed();
    data["responses"][1]["match"] = json!({"action": "blueprint_revise"});
    let mut other = session(&data);
    other["session"]["approval_mode"] = "auto".into();
    later(&mut data, 80, [other]);
    let mut r = start(&data);
    typed(&mut r, "json");
    r.advance(30.0);
    r.until_shown(ko(T::ModeAuto));
    r.settle();
    assert!(r.draw().contains("json"), "{:?}", r.screen.notice());
    r.enter();
    r.until("the request", |r| r.sent().len() == 1);
    let revise = ActionParams::BlueprintRevise {
        text: "json".into(),
    };
    assert_eq!(r.sent()[0].params, revise);
}

/// The design is made again already, so there is nothing to ask for any more.
#[test]
fn a_typed_request_goes_once_the_design_is_made_again() {
    let mut data = failed();
    let events = [making(&data), row_gone(&data)];
    later(&mut data, 80, events);
    let mut r = start(&data);
    typed(&mut r, "json");
    r.advance(30.0);
    r.until_shown(ko(T::MakingBlueprint));
    assert_eq!(r.screen.notice(), Some(T::DraftDropped));
    assert!(!r.draw().contains("json"));
    assert!(r.none_sent());
}

/// The design is made again while the person writes. Whatever comes of it, `v` has the text.
#[test]
fn a_form_saved_while_the_design_is_made_again_says_so_and_stays() {
    for fails in [false, true] {
        let mut data = failed();
        let events = [making(&data), row_gone(&data)];
        later(&mut data, 80, events);
        let outcome = if fails {
            vec![session(&data), row(&data)]
        } else {
            vec![first_design(&data)]
        };
        later(&mut data, 120, outcome);
        let mut r = start(&data);
        opened(&mut r);
        r.advance(30.0);
        r.until_shown(ko(T::MakingBlueprint));
        r.settle();
        save(&mut r);
        assert_eq!(r.screen.notice(), Some(T::DesignMaking));
        assert_eq!(r.kinds(), [ActionKind::BlueprintExport]);

        r.advance(40.0);
        r.until_shown(if fails { ko(T::DesignFailed) } else { " v1" });
        r.settle();
        assert!(r.draw().contains(ko(T::HandKept)), "{}", r.draw());
        if fails {
            // The form is the same one, so the text opens at once.
            assert_eq!(opened(&mut r)[0], MINE);
        }
    }
}

/// Another screen wrote the design and approved it: the goal did leave this stage.
#[test]
fn a_form_saved_after_the_design_stage_says_that_the_goal_left_it() {
    let mut data = failed();
    let mut approved = first_design(&data);
    approved["session"]["blueprint"]["confirmed"] = json!({"at": 1765400080.0, "by": "human"});
    let gone = row_gone(&data);
    let phase = json!({
        "kind": "goal_phase", "goal_id": "G1", "phase": "preparing", "prev": "blueprint"
    });
    later(&mut data, 80, [approved, gone, phase]);
    let mut r = start(&data);
    opened(&mut r);
    r.advance(30.0);
    r.until_shown(ko(T::MakingReady));
    r.settle();
    save(&mut r);
    assert_eq!(r.screen.notice(), Some(T::DesignLeft));
    assert_eq!(r.kinds(), [ActionKind::BlueprintExport]);
}
