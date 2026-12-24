//! Screen 5 while its briefing is replaced or lost under an open menu of the same goal: a digit
//! acts only on a choice that is on the screen and has been there to read (DESIGN.md §25.6).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::ActionKind;
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

/// The script of `s5_undo` ends with the briefing before this time.
const FINISHED: f64 = 35.0;

/// The finished goal, of which another card merges later. The screen then reads its briefing
/// again.
fn merges_later() -> Value {
    let mut data = scenario("s5_undo");
    let script = data["script"].as_array_mut().unwrap();
    let mut merged = script[0].clone();
    assert_eq!(merged["event"]["card"]["state"], "merged");
    merged["event"]["card"]["card_id"] = json!("C00030");
    merged["after_s"] = json!(FINISHED + 5.0);
    script.push(merged);
    data
}

/// The same engine from now on, with another answer to this query.
fn answer_next(r: &Rig, data: &Value, query: &str, answer: Value) {
    let mut data = data.clone();
    data["queries"][query] = answer;
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(FINISHED + 10.0).unwrap();
    *r.mock.lock().unwrap() = mock;
}

fn opened(data: &Value, key: char, menu: T) -> Rig {
    let mut r = Rig::start(data, FINISHED, OPERATE);
    r.size = (110, 80);
    r.key('g');
    r.until_shown(ko(T::Results));
    r.settle();
    r.key(key);
    r.until_shown(ko(menu));
    r.settle();
    r
}

#[test]
fn a_landing_choice_that_is_not_shown_is_not_sent() {
    let data = merges_later();
    let mut r = opened(&data, '2', T::PickLanding);
    assert!(r.draw().contains(ko(T::LandBranchWhat)));
    // The engine still offers the landing, but its briefing cannot be read any more.
    answer_next(&r, &data, "briefing", json!({"briefing_id": "B7"}));
    r.until_shown(ko(T::BriefFailed));
    r.settle();
    assert!(!r.draw().contains(ko(T::LandBranchWhat)));
    for digit in ['1', '2'] {
        r.key(digit);
        assert!(r.none_sent(), "{digit} landed what was not on the screen");
        r.settle();
    }

    // Once it can be read, the same key asks for the landing.
    let briefing = data["queries"]["briefing"].clone();
    answer_next(&r, &data, "briefing", briefing);
    r.key('r');
    r.until_shown(ko(T::LandBranchWhat));
    r.settle();
    r.key('1');
    r.until("the request", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::LandingApply]);
}

#[test]
fn r_reads_again_what_could_not_be_shown() {
    let diff = scenario("s5_web")["queries"]["diff"].clone();
    let path = diff["files"][0]["path"].as_str().unwrap().to_owned();
    // Nothing else changes, so only the key can ask again.
    let mut data = scenario("s5_undo");
    data["queries"]["diff"] = json!({"files": "none"});
    let mut r = opened(&data, '1', T::DiffFailed);
    answer_next(&r, &data, "diff", diff);
    r.key('r');
    r.until_shown(&path);

    let mut data = scenario("s5_proof_web");
    data["queries"]["proof_text"] = json!({"text": 1});
    let mut r = Rig::start(&data, FINISHED, OPERATE);
    r.size = (110, 80);
    r.key('g');
    r.until_shown(ko(T::Results));
    r.settle();
    // Below the screenshot is one that is text.
    r.press(crossterm::event::KeyCode::Down);
    r.key('o');
    r.until_shown(ko(T::TextFailed));
    data["queries"]["proof_text"] = json!({"text": "read at last", "origin": "worker",
        "tainted": true, "truncated": false});
    let text = data["queries"]["proof_text"].clone();
    answer_next(&r, &data, "proof_text", text);
    r.key('r');
    r.until_shown("read at last");
    assert!(r.none_sent());
}

/// The engine keeps the banner of a landing only while it runs, and writes the briefing before
/// the landing.
#[test]
fn a_landed_goal_is_not_called_unlanded_once_its_banner_is_gone() {
    let mut data = scenario("s5_undo_goal");
    assert_eq!(data["snapshot"]["goals"][0]["phase"], "landed");
    data["snapshot"]["banners"] = json!([]);
    let before = json!({"target": "branch", "state": "not_landed",
        "ref": null, "sha_short": null, "at": null});
    for landing in [before, Value::Null] {
        data["queries"]["briefing"]["landing"] = landing;
        let mut r = Rig::start(&data, 0.0, OPERATE);
        r.size = (110, 80);
        r.key('g');
        r.until_shown(ko(T::MyRepo));
        let shown = r.draw();
        assert!(shown.contains(ko(T::Landed)), "{shown}");
        assert!(!shown.contains(ko(T::NotLanded)), "{shown}");
    }
}
