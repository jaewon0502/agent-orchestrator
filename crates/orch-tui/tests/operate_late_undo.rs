//! Screen 5 after an undo that the engine accepted and settled only once its checks had ended
//! (DESIGN.md §11.2): the page says what came of it, for its own goal, and keeps saying what is
//! known of the landing.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{
    sync::atomic::Ordering::SeqCst,
    thread,
    time::{Duration, Instant},
};

/// The scripts end with the briefing before this time.
const FINISHED: f64 = 35.0;
/// The checks end this long after the start of the script.
const SETTLED: f64 = 60.0;
const CHECK: &str = "acceptance:places";

fn banner(goal: &str, kind: &str, message: Value, expires_at: Value) -> Value {
    json!({"kind": "banner", "banner": {
        "banner_id": format!("landing:{goal}"), "kind": kind,
        "message": message, "expires_at": expires_at,
    }})
}

fn failed_check(goal: &str) -> Value {
    let why = json!({"key": "prepare.detail.check_failed",
        "args": {"check_id": CHECK}, "text_args": {}});
    banner(goal, "undo", why, Value::Null)
}

fn later(data: &mut Value, events: impl IntoIterator<Item = Value>) {
    let script = data["script"].as_array_mut().unwrap();
    script.extend(
        events
            .into_iter()
            .map(|event| json!({"after_s": SETTLED, "event": event})),
    );
}

/// The landed goal, whose undo is accepted first and settled by `events`. Its briefing was
/// written before the landing, as the engine's is.
fn landed(events: impl IntoIterator<Item = Value>) -> Value {
    let mut data = scenario("s5_undo_goal");
    data["responses"][1]["events"] = json!([]);
    data["queries"]["briefing"]["landing"] = json!({"target": "branch", "state": "not_landed",
        "ref": null, "sha_short": null, "at": null});
    later(&mut data, events);
    data
}

/// The person chose this undo and said yes, and its checks run.
fn undoing(data: &Value, choice: char) -> Rig {
    let mut r = Rig::start(data, FINISHED, OPERATE);
    r.size = (100, 100);
    r.key('g');
    r.until_shown(ko(T::Results));
    r.settle();
    menu(&mut r);
    r.key(choice);
    r.until("the request", |r| r.sent().len() == 1);
    r.until("the question", |r| !r.screen.busy());
    r.settle();
    r.enter();
    r.until("the answer", |r| r.sent().len() == 2);
    r.until_shown(ko(T::Settling));
    r.settle();
    r
}

fn menu(r: &mut Rig) {
    r.key('4');
    r.until_shown(ko(T::PickUndo));
    r.settle();
}

fn settled(r: &mut Rig) -> String {
    r.advance(SETTLED);
    r.until("the end of the wait", |r| !r.screen.busy());
    r.settle();
    r.draw()
}

fn back(r: &mut Rig) -> String {
    r.press(KeyCode::Esc);
    r.until_shown(ko(T::Results));
    r.settle();
    r.draw()
}

#[test]
fn a_late_refusal_is_told_where_the_undo_was_chosen() {
    let mut r = undoing(&landed([failed_check("G3")]), '2');
    let waits = r.draw();
    assert!(!waits.contains(CHECK) && !waits.contains(ko(T::Rejected)));

    let shown = settled(&mut r);
    assert!(shown.contains(ko(T::PickUndo)), "{shown}");
    assert!(shown.contains(CHECK) && shown.contains(ko(T::Rejected)));
    assert!(!shown.contains(ko(T::HeldUndo)));
    assert_eq!(r.kinds(), [ActionKind::UndoGoal, ActionKind::Confirm]);

    // It took the place of the landing's banner, but the result is still in the repository.
    let shown = back(&mut r);
    assert!(shown.contains(CHECK) && shown.contains(ko(T::Rejected)));
    assert!(shown.contains(ko(T::Landed)), "{shown}");
    assert!(!shown.contains(ko(T::NotLanded)), "{shown}");
}

#[test]
fn a_refusal_that_the_engine_took_back_is_gone_and_the_landing_stays_known() {
    let told = failed_check("G3");
    let mut data = landed([told.clone()]);
    let mut over = told;
    // The script starts at the snapshot's time.
    over["banner"]["expires_at"] = data["snapshot"]["at"].clone();
    let script = data["script"].as_array_mut().unwrap();
    script.push(json!({"after_s": SETTLED + 60.0, "event": over}));
    let mut r = undoing(&data, '2');
    assert!(settled(&mut r).contains(CHECK));
    r.advance(SETTLED);
    let end = Instant::now() + LIMIT;
    while r.draw().contains(CHECK) {
        assert!(Instant::now() < end, "the refusal stayed");
        thread::sleep(Duration::from_millis(2));
    }
    r.settle();
    let shown = back(&mut r);
    assert!(!shown.contains(CHECK) && !shown.contains(ko(T::Rejected)));
    assert!(shown.contains(ko(T::Landed)) && !shown.contains(ko(T::NotLanded)));
}

/// Nothing landed yet, so no banner of this goal stands before the refusal.
#[test]
fn an_undo_before_the_landing_hears_only_of_its_own_goal() {
    let mut data = scenario("s5_undo");
    data["responses"][1]["events"] = json!([]);
    let mut other = failed_check("G4");
    other["banner"]["message"]["args"]["check_id"] = json!("other:check");
    later(&mut data, [other, failed_check("G3")]);
    let mut r = undoing(&data, '1');
    let shown = settled(&mut r);
    assert!(
        shown.contains(CHECK) && !shown.contains("other:check"),
        "{shown}"
    );
    let shown = back(&mut r);
    assert!(shown.contains(CHECK) && shown.contains(ko(T::NotLanded)));
    assert!(!shown.contains("other:check"));
}

#[test]
fn a_landing_banner_is_no_answer_to_an_undo() {
    let mut r = Rig::start(&landed([]), FINISHED, OPERATE);
    r.size = (100, 100);
    r.key('g');
    r.until_shown("orch/G3");
    r.settle();
    menu(&mut r);
    let done = "내 저장소의";
    let shown = r.draw();
    assert!(!shown.contains(done) && !shown.contains(ko(T::Rejected)));
    assert!(back(&mut r).contains(done));
}

#[test]
fn a_late_success_names_the_card_that_was_put_on_hold() {
    let mut data = scenario("s5_undo");
    let events = data["responses"][1]["events"].take();
    data["responses"][1]["events"] = json!([]);
    let mut events = events.as_array().unwrap().clone();
    let held = events.iter().find(|e| e["kind"] == "card_upsert").unwrap();
    // Neither is a merge of this goal that a person undid.
    let mut others = [held.clone(), held.clone()];
    others[0]["card"]["card_id"] = json!("C00090");
    others[0]["card"]["hold"]["hold_kind"] = json!("strikes");
    others[1]["card"]["card_id"] = json!("C00091");
    others[1]["card"]["goal_id"] = json!("G4");
    events.extend(others);
    later(&mut data, events);
    let mut r = undoing(&data, '1');
    let undone = format!("{} · C00029", ko(T::HeldUndo));
    assert!(!r.draw().contains(&undone));
    let shown = settled(&mut r);
    assert!(shown.contains(&undone), "{shown}");
    assert!(!shown.contains("C00090") && !shown.contains("C00091"));
    assert!(!shown.contains(ko(T::Rejected)));
    assert!(back(&mut r).contains(&undone));
}

/// Neither answer reached this screen while the connection was down.
#[test]
fn a_lost_connection_claims_no_outcome_and_the_refusal_is_told_after_it() {
    let mut r = undoing(&landed([failed_check("G3")]), '2');
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    r.advance(SETTLED);
    let shown = r.draw();
    assert!(!shown.contains(CHECK) && !shown.contains(ko(T::HeldUndo)));
    r.wire.down.store(false, SeqCst);
    r.until("the connection", |r| r.screen.connected());
    r.until_shown(CHECK);
    assert_eq!(r.sent().len(), 2);
}

#[test]
fn the_reason_and_both_choices_fit_small_windows() {
    for size in [(100, 50), (60, 20), (48, 15)] {
        for (locale, text) in [("ko", Locale::Ko), ("en", Locale::En)] {
            let mut data = landed([failed_check("G3")]);
            // An earlier undo went through, this one did not.
            let card = &mut data["snapshot"]["cards"][8];
            card["state"] = json!("held");
            card["hold"] = json!({"hold_kind": "human_undo", "strikes": 0, "since": 1.0});
            data["snapshot"]["modes"]["locale"] = json!(locale);
            let mut r = Rig::start(&data, FINISHED + SETTLED, OPERATE);
            r.size = size;
            r.key('g');
            r.until_shown(T::Proofs.text(text));
            r.settle();
            r.key('4');
            r.until_shown(T::PickUndo.text(text));
            r.settle();
            let shown = r.draw();
            let last = format!("1  {}", T::UndoLast.text(text));
            for part in [CHECK, "C00029", &last, "2  G3"] {
                assert!(shown.contains(part), "{size:?} {locale} {part}\n{shown}");
            }
        }
    }
}
