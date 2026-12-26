//! How long the rest takes, what orch does for the goal itself, and why a card is checked as a
//! larger one (DESIGN.md §26.2, §26.13, §8.3).
#[path = "support/operate.rs"]
mod rig;

use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

fn left(minutes: &str) -> String {
    ko_with(T::TimeLeft, &[("m", minutes)])
}

/// The line that says this.
fn line(shown: &str, text: &str) -> String {
    let found = shown.lines().find(|l| l.contains(text));
    found
        .unwrap_or_else(|| panic!("no {text}:\n{shown}"))
        .into()
}

/// Take these fields out of every row of a goal or a card.
fn without(data: &mut Value, names: &[&str]) {
    match data {
        Value::Object(map) => {
            if map.contains_key("goal_id") {
                names.iter().for_each(|name| {
                    map.remove(*name);
                });
            }
            map.values_mut().for_each(|v| without(v, names));
        }
        Value::Array(list) => list.iter_mut().for_each(|v| without(v, names)),
        _ => {}
    }
}

#[test]
fn a_running_goal_and_its_cards_say_how_long_the_rest_takes() {
    let data = scenario("home_card_stages");
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.size = (200, 50);
    let shown = r.draw_goal();
    // 2400 to 6000 seconds for the goal, 60 to 240 for the card.
    assert!(shown.contains(&left("40~100")), "{shown}");
    assert!(line(&shown, "C00013").contains(&left("1~4")), "{shown}");
    // Nothing is claimed about a card without an estimate.
    let rest = left("");
    assert!(!line(&shown, "C00017").contains(rest.trim()), "{shown}");

    let mut data = data;
    without(&mut data, &["eta"]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.size = (200, 50);
    let shown = r.draw_goal();
    assert!(!shown.contains(rest.trim()), "{shown}");
}

#[test]
fn the_home_shows_what_is_left_where_it_has_room() {
    let data = scenario("home_card_stages");
    let mut r = Rig::home(&data);
    r.size = (160, 45);
    let shown = r.draw();
    assert!(line(&shown, "G1 ").contains(&left("40~100")), "{shown}");
    assert!(line(&shown, "C00013").contains(&left("1~4")), "{shown}");
    // The name of the goal is worth more than the estimate.
    r.size = (80, 24);
    let shown = r.draw();
    assert!(shown.contains("G1") && !shown.contains(&left("40~100")));
}

#[test]
fn the_proofs_of_a_milestone_show_on_the_goal() {
    let data = scenario("home_card_stages");
    let stage = "M1 구동 증거 수집 중 · 2/3";
    let mut at = 60.0;
    let mut r = loop {
        let mut r = Rig::home_at(&data, at, OPERATE);
        r.size = (160, 45);
        if r.draw().contains(stage) {
            break r;
        }
        at += 1.0;
        assert!(at < 90.0, "never shown:\n{}", r.draw());
    };
    assert!(line(&r.draw(), "G1 ").contains(stage));
    let shown = r.draw_goal();
    assert!(line(&shown, stage).contains(&left("30~90")), "{shown}");
}

#[test]
fn a_card_that_turned_out_larger_says_from_which_size_to_which_and_why() {
    let mut r = Rig::load("home_card_stages", 5.5);
    r.size = (200, 50);
    let shown = r.draw_goal();
    let sizes = [("from", ko(T::SizeSmall)), ("to", ko(T::SizeStandard))];
    let told = line(&shown, &ko_with(T::SizeRaised, &sizes));
    assert!(told.contains("바뀐 줄 214줄") && told.contains("공개 API 변경 1곳"));
    let lines: Vec<_> = shown.lines().collect();
    let at = lines.iter().position(|l| **l == told).unwrap();
    assert!(lines[at - 1].contains("C00013"), "{shown}");

    let mut data = scenario("home_card_stages");
    without(&mut data, &["size_raised"]);
    let mut r = Rig::start(&data, 5.5, OPERATE);
    r.size = (200, 50);
    let told = ko(T::SizeRaised).split('(').next().unwrap();
    assert!(!r.draw_goal().contains(told));
}

/// A plan being made since `passed` seconds, with this estimate of the whole step.
fn planning(passed: f64, eta: &Value) -> String {
    let mut data = scenario("s3_plan_facts");
    data["script"] = json!([]);
    let at = data["snapshot"]["at"].as_f64().unwrap();
    let run = &mut data["snapshot"]["phase0"][0]["running"];
    run["started_at"] = json!(at - passed);
    if eta.is_null() {
        run["eta"] = Value::Null;
    } else {
        for (key, value) in eta.as_object().unwrap() {
            run["eta"][key] = value.clone();
        }
    }
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.size = (140, 40);
    line(&r.draw_goal(), ko(T::MakingPlan))
}

#[test]
fn a_step_before_the_start_says_what_is_left_of_it() {
    // It takes 60 to 240 seconds.
    let told = planning(40.0, &json!({}));
    assert!(
        told.contains("0:4") && told.contains(&left("1~4")),
        "{told}"
    );
    let told = planning(130.0, &json!({}));
    assert!(
        told.contains("2:1") && told.contains(&left("1~2")),
        "{told}"
    );
    let told = planning(300.0, &json!({}));
    assert!(told.contains(ko(T::Overdue)), "{told}");
    // The engine's own reason stands in for that.
    let why = json!({"overrun_reason": {"key": "stage.queued", "args": {}, "text_args": {}}});
    let told = planning(300.0, &why);
    assert!(told.contains("병합 대기 중") && !told.contains(ko(T::Overdue)));
    // Without an estimate nothing is claimed.
    let told = planning(300.0, &Value::Null);
    assert!(told.contains(ko(T::LeftUnknown)), "{told}");
}

/// The estimate changes all the time. No key and no typed text depends on it.
#[test]
fn a_new_estimate_of_a_step_does_not_take_a_key_away() {
    let mut data = scenario("s1_design_failed");
    let session = data["snapshot"]["phase0"][0].clone();
    let mut next = session.clone();
    next["running"] = json!({"started_at": 1_765_400_000.0, "eta": null});
    data["script"] = json!([{"after_s": 60, "event": {"kind": "phase0_update", "session": next}}]);
    data["queries"] = json!({});
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.draw_goal();
    r.settle();
    let polls = |r: &Rig| r.wire.polls.load(std::sync::atomic::Ordering::SeqCst);
    r.advance(61.0);
    let before = polls(&r);
    r.now += std::time::Duration::from_secs(1);
    r.until("the news", |r| polls(r) > before + 2);
    // A page that had changed would not take the key yet.
    r.draw();
    r.key('c');
    assert_ne!(r.screen.notice(), Some(T::Changed));
}
