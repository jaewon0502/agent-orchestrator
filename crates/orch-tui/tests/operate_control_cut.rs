//! Changes to the control files that did not arrive in full: nobody can have read them, so nothing
//! here applies them, and the page names the command that shows all of them (DESIGN.md §16.7,
//! §27.4).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::ActionKind;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const COMMAND: &str = "orch policy apply";

/// The row of `control_apply_review`, with the end of its text cut off or not.
fn changes(cut: bool) -> Value {
    let mut data = scenario("control_apply_review");
    data["snapshot"]["todo"]["decide_now"][0]["detail"]["truncated"] = json!(cut);
    data
}

fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && *c != '│')
        .collect()
}

/// Press Enter again and again, each time with the screen there long enough to be read.
fn insist(r: &mut Rig) {
    for _ in 0..4 {
        r.settle();
        r.enter();
        r.idle();
    }
}

#[test]
fn changes_that_are_cut_are_not_applied_by_any_key() {
    for size in [(48, 15), (100, 50), (120, 45)] {
        let mut r = Rig::home(&changes(true));
        r.size = size;
        // No key of the home sends it.
        for key in ['y', 'n', 'a', 'x', '1'] {
            r.key(key);
            r.idle();
            assert!(r.none_sent(), "{key}");
        }
        r.press(KeyCode::Esc);
        r.settle();
        r.enter();
        r.until_shown(ko(T::ControlFiles));
        insist(&mut r);
        assert!(r.none_sent(), "{size:?}: {:?}", r.kinds());
        let shown = r.draw();
        assert!(squash(&shown).contains(&squash(COMMAND)), "{shown}");
        assert!(!shown.contains(ko(T::KeysControl)), "{shown}");
        assert!(!shown.contains(ko(T::ControlWhy)), "{shown}");
    }
}

/// What did arrive can be read, with a mark where it was cut.
#[test]
fn the_page_shows_what_arrived_and_says_that_it_is_cut() {
    let mut r = Rig::home(&changes(true));
    r.enter();
    r.until_shown(ko(T::ControlFiles));
    let shown = r.draw();
    assert!(shown.contains("human_reserve_pct: 20 -> 30…"), "{shown}");
    assert!(
        squash(&shown).contains(&squash(ko(T::ControlCut))),
        "{shown}"
    );
    assert!(shown.contains(ko(T::KeysFullText)), "{shown}");
    // Enter says why nothing happens, also where the top of a long text is out of view.
    r.settle();
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::ControlCut));
}

/// The files changed again while the person confirmed, and the new changes are cut.
#[test]
fn a_new_plan_that_is_cut_is_not_applied_after_the_first_one() {
    let mut data = changes(false);
    let item = &mut data["responses"][1]["events"][0]["item"];
    assert_eq!(item["version"], 2);
    item["detail"]["truncated"] = json!(true);
    let mut r = Rig::home(&data);
    r.enter();
    r.until_shown(ko(T::ControlFiles));
    r.settle();
    r.enter();
    r.until_shown(ko(T::HumanOnly));
    r.idle();
    r.enter();
    r.until("the refusal", |r| r.sent().len() == 2);
    r.until_shown("allow_api_fallback: false -> true…");
    insist(&mut r);
    assert_eq!(r.kinds(), [ActionKind::ControlApply, ActionKind::Confirm]);
}

/// The files change again while the person is asked about the changes that were read.
#[test]
fn the_question_goes_when_a_plan_that_is_cut_takes_the_place_of_the_one_it_is_about() {
    let mut data = changes(false);
    let mut item = data["responses"][1]["events"][0]["item"].clone();
    item["detail"]["truncated"] = json!(true);
    data["script"] = json!([{"after_s": 10, "event": {"kind": "todo_upsert", "item": item}}]);
    let mut r = Rig::home(&data);
    r.enter();
    r.until_shown(ko(T::ControlFiles));
    r.settle();
    r.enter();
    r.until_shown(ko(T::HumanOnly));
    r.idle();
    r.advance(10.0);
    r.until_shown("allow_api_fallback: false -> true…");
    r.enter();
    insist(&mut r);
    assert_eq!(r.kinds(), [ActionKind::ControlApply]);
    assert!(!r.draw().contains(ko(T::HumanOnly)));
}

/// An older engine gives no hash: the command for the whole text has no plan to apply either.
#[test]
fn a_cut_text_without_a_plan_names_no_command() {
    let mut data = scenario("control_apply_old_engine");
    data["snapshot"]["todo"]["decide_now"][0]["detail"]["truncated"] = json!(true);
    let mut r = Rig::home(&data);
    r.enter();
    r.until_shown(ko(T::ControlNoPlan));
    insist(&mut r);
    assert!(r.none_sent());
    assert_ne!(r.screen.notice(), Some(T::ControlCut));
    let shown = r.draw();
    assert!(shown.contains(ko(T::ControlNoPlan)), "{shown}");
    assert!(!squash(&shown).contains(&squash(COMMAND)), "{shown}");
}

#[test]
fn changes_that_arrived_in_full_are_applied_as_before() {
    let mut r = Rig::home(&changes(false));
    r.enter();
    r.until_shown(ko(T::ControlFiles));
    let shown = r.draw();
    assert!(shown.contains(ko(T::ControlWhy)), "{shown}");
    assert!(shown.contains(ko(T::KeysControl)), "{shown}");
    assert!(!squash(&shown).contains(&squash(COMMAND)), "{shown}");
    r.settle();
    r.enter();
    r.until_shown(ko(T::HumanOnly));
    r.idle();
    r.enter();
    r.until("the confirmation", |r| r.sent().len() == 2);
    assert_eq!(r.kinds(), [ActionKind::ControlApply, ActionKind::Confirm]);
}
