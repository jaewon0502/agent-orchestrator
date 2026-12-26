//! The facts of a held card that screen 4 shows (DESIGN.md §27.3 `hold_reason`, §27.10
//! `failed_tests_left_out`): why it is held in the stored words, and that a list of failed tests
//! is not all of them.
#[path = "support/operate.rs"]
mod support;

use serde_json::{Value, json};
use support::*;

const SIZES: [u16; 3] = [100, 60, 48];
const HELD: &str = "C00014";

/// The page without its line breaks, which depend on the width.
fn flat(shown: &str) -> String {
    shown.split_whitespace().collect()
}

fn list(data: &Value, width: u16) -> String {
    let mut r = Rig::start(data, 0.0, OPERATE);
    r.size = (width, 80);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r.draw()
}

fn diagnosis(data: &Value, width: u16) -> String {
    let mut r = Rig::start(data, 0.0, OPERATE);
    r.size = (width, 200);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r.enter();
    r.idle();
    r.draw()
}

fn card(data: &mut Value) -> &mut Value {
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    cards.iter_mut().find(|c| c["card_id"] == HELD).unwrap()
}

fn worker(text: &str) -> String {
    flat(&format!("[작업자] {text}"))
}

#[test]
fn a_held_card_says_the_stored_reason_as_the_words_of_a_worker() {
    let mut data = scenario("home_card_facts");
    let said = card(&mut data)["hold_reason"]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    for width in SIZES {
        let shown = flat(&list(&data, width));
        assert_eq!(shown.matches(&worker(&said)).count(), 1, "{width}: {shown}");
    }
    // The longest one is whole, and a cut one says so.
    let long = "가".repeat(299) + "끝";
    card(&mut data)["hold_reason"]["text"] = json!(long);
    card(&mut data)["hold_reason"]["truncated"] = json!(true);
    for width in SIZES {
        let shown = flat(&list(&data, width));
        assert!(shown.contains(&(worker(&long) + "…")), "{width}: {shown}");
    }
}

#[test]
fn a_reason_is_shown_only_while_the_card_is_held() {
    let mut data = scenario("home_card_facts");
    card(&mut data)["hold_reason"]["text"] = json!("old words");
    card(&mut data)["state"] = json!("ready");
    card(&mut data)["hold"] = Value::Null;
    assert!(!list(&data, 100).contains("old words"));
}

#[test]
fn a_list_of_failed_tests_counts_the_ones_it_leaves_out() {
    let mut data = scenario("home_card_facts");
    let more = |shown: &str, n: i64| flat(shown).matches(&format!("·…+{n}")).count();
    for width in SIZES {
        let shown = diagnosis(&data, width);
        assert_eq!(more(&shown, 3), 1, "{width}: {shown}");
    }
    // Nothing is left out: nothing is said.
    for none in [json!(0), json!(-2), Value::Null] {
        let queries = data["queries"].as_object_mut().unwrap();
        let attempts = queries["diagnosis"]["attempts"].as_array_mut().unwrap();
        attempts[2]["failed_tests_left_out"] = none;
        let shown = diagnosis(&data, 100);
        assert!(shown.contains("case-19"), "{shown}");
        assert!(!flat(&shown).contains("·…+"), "{shown}");
    }
}
