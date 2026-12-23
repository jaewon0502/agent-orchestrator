//! The selected proof and the selected file of screen 5 while the engine's answer changes under
//! them: a key goes to what the person selected or to nothing (DESIGN.md §25.6).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::ActionParams;
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{
    thread,
    time::{Duration, Instant},
};

/// The script of `s5_undo` ends with the briefing before this time.
const FINISHED: f64 = 35.0;

/// The finished goal, of which another card merges later. The screen then asks again.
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

/// Put these screenshots, in this order, into the briefing.
fn shots(data: &Value, ids: &[&str]) -> Value {
    let shot = &scenario("s5_proof_web")["queries"]["briefing"]["proof"]["artifacts"][0];
    assert_eq!(shot["kind"], "screenshot");
    let all = ids.iter().map(|id| {
        let mut one = shot.clone();
        one["artifact_id"] = json!(id);
        one["proof_id"] = json!(format!("proof_{id}"));
        one["file"] = json!(format!("proofs/G3/{id}.png"));
        one["title"]["text_args"]["step"]["text"] = json!(format!("shot {id}"));
        one
    });
    let mut data = data.clone();
    data["queries"]["briefing"]["proof"]["artifacts"] = all.collect();
    data
}

/// The finished goal's page. No program is started for a screenshot.
fn opened(data: &Value) -> Rig {
    let mut r = Rig::start(data, FINISHED, OPERATE);
    r.size = (110, 80);
    r.screen.set_state_dir("/work/orch-state".into());
    r.screen.set_viewer(|_| true);
    r.key('g');
    r.until_shown(ko(T::Results));
    r.settle();
    r
}

/// The other card merges, and from now on the engine answers queries from `data`.
fn answer_next(r: &Rig, data: &Value) {
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(FINISHED + 10.0).unwrap();
    *r.mock.lock().unwrap() = mock;
}

/// Draw until the page has changed, without the person's clock moving on.
fn until_page(r: &mut Rig, done: impl Fn(&str) -> bool) {
    let end = Instant::now() + LIMIT;
    loop {
        let shown = r.draw();
        if done(&shown) {
            return;
        }
        assert!(Instant::now() < end, "the page did not change:\n{shown}");
        thread::sleep(Duration::from_millis(2));
    }
}

fn selected(r: &mut Rig) -> String {
    let shown = r.draw();
    let line = shown.lines().find(|line| line.contains('▸'));
    let line = line.unwrap_or_else(|| panic!("nothing is selected:\n{shown}"));
    line.to_owned()
}

#[test]
fn the_selection_follows_its_screenshot_into_a_new_answer() {
    let data = merges_later();
    let mut r = opened(&shots(&data, &["pa-1", "pa-2", "pa-3"]));
    r.press(KeyCode::Down);
    assert!(selected(&mut r).contains("shot pa-2"));

    // One comes in above it, and the one below it goes.
    answer_next(&r, &shots(&data, &["pa-9", "pa-1", "pa-2"]));
    r.until_shown("shot pa-9");
    assert!(selected(&mut r).contains("shot pa-2"));
    r.settle();
    r.key('o');
    r.until("the request", |r| !r.sent().is_empty());
    let sent = r.sent();
    let ActionParams::ProofOpen { artifact_id } = &sent[0].params else {
        panic!("{sent:?}");
    };
    assert_eq!(artifact_id, "pa-2");
}

#[test]
fn a_key_for_a_screenshot_that_is_gone_opens_no_other() {
    let data = merges_later();
    let mut r = opened(&shots(&data, &["pa-1", "pa-2", "pa-3"]));
    r.press(KeyCode::Down);
    answer_next(&r, &shots(&data, &["pa-1", "pa-3"]));
    until_page(&mut r, |shown| !shown.contains("shot pa-2"));
    assert_eq!(r.screen.notice(), Some(T::RowGone));
    r.key('o');
    assert!(r.none_sent());
}

#[test]
fn the_selection_follows_its_file_and_a_lost_file_shows_no_other() {
    let mut data = merges_later();
    data["queries"]["diff"] = scenario("s5_web")["queries"]["diff"].clone();
    let files = &mut data["queries"]["diff"]["files"];
    let path = |at: usize| files[at]["path"].as_str().unwrap().to_owned();
    let (above, chosen) = (path(0), path(1));
    let mut r = opened(&data);
    r.key('1');
    r.until_shown(&chosen);
    r.settle();
    r.press(KeyCode::Down);
    assert!(selected(&mut r).contains(&chosen));

    data["queries"]["diff"]["files"]
        .as_array_mut()
        .unwrap()
        .reverse();
    answer_next(&r, &data);
    until_page(&mut r, |shown| shown.find(&chosen) < shown.find(&above));
    assert!(selected(&mut r).contains(&chosen));

    // The answer about this one file still lists others, so it is not about it.
    r.settle();
    r.enter();
    r.until_shown(ko(T::DiffFailed));
    assert!(!r.draw().contains(&above));
    assert!(r.none_sent());
}
