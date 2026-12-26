//! The keys of the home itself: stop one thing, pause and go on, undo the last merge
//! (DESIGN.md §26.11, §11.2).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams as P, ids::Kind};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

fn answering(name: &str, actions: &[&str]) -> Value {
    let mut data = scenario(name);
    data["script"] = json!([]);
    let answers = actions.iter().map(|action| {
        json!({"match": {"action": action}, "response": {"request_id": "", "status": "done"}})
    });
    data["responses"] = answers.collect();
    data
}

/// Select the line with this text in the open list.
fn pick(r: &mut Rig, text: &str) {
    for _ in 0..40 {
        let shown = r.draw();
        if shown.lines().any(|l| l.contains('▸') && l.contains(text)) {
            r.settle();
            return;
        }
        r.press(KeyCode::Down);
    }
    panic!("no line {text}:\n{}", r.draw());
}

#[test]
fn the_stop_menu_stops_one_card_one_route_or_one_vendor() {
    let data = answering("home_running", &["stop"]);
    let cards = data["snapshot"]["cards"].as_array().unwrap();
    let card = cards.iter().find(|c| !c["attempt_id"].is_null()).unwrap();
    let [id, route] = ["card_id", "route"].map(|key| card[key].as_str().unwrap().to_owned());
    for (scope, target, text) in [
        (
            "card",
            id.as_str(),
            ko_with(T::StopCard, &[("card", id.as_str()), ("title", "")]),
        ),
        (
            "offering",
            &route,
            ko_with(T::StopRoute, &[("name", &route)]),
        ),
        (
            "vendor",
            "google",
            ko_with(T::StopVendor, &[("name", "Google")]),
        ),
    ] {
        let mut r = Rig::home(&data);
        r.key('s');
        r.settle();
        assert!(r.draw().contains(ko(T::StopMenuWhat)));
        // Nothing is chosen until Enter.
        pick(&mut r, text.trim_end());
        assert!(r.none_sent());
        r.enter();
        r.idle();
        let sent = r.sent();
        assert_eq!(sent.len(), 1, "{scope}");
        assert!(
            matches!(&sent[0].params, P::Stop { scope: s, target: Some(t) } if s == scope && t == target),
            "{:?}",
            sent[0].params
        );
        let about = sent[0].target.as_ref().map(|t| (t.kind, t.id.as_str()));
        assert_eq!(about, (scope == "card").then_some((Kind::Card, target)));
    }
}

#[test]
fn the_stop_menu_names_a_route_in_words_and_sends_its_id() {
    let id = "claude.claude_plan.default.high";
    let mut data = answering("home_running", &["stop"]);
    for card in data["snapshot"]["cards"].as_array_mut().unwrap() {
        if !card["route"].is_null() {
            card["route"] = json!(id);
        }
    }
    let name = format!("claude · {} · high", ko(T::RouteDefault));
    let mut r = Rig::home(&data);
    r.key('s');
    r.settle();
    pick(&mut r, &ko_with(T::StopRoute, &[("name", &name)]));
    r.enter();
    r.idle();
    assert!(matches!(&r.sent()[0].params, P::Stop { target: Some(t), .. } if t == id));
}

#[test]
fn a_card_that_is_off_the_screen_is_not_stopped() {
    let mut data = answering("home_running", &["stop"]);
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    let running = cards.iter().find(|c| !c["attempt_id"].is_null());
    let mut more = running.unwrap().clone();
    let id = more["card_id"].as_str().unwrap().to_owned();
    for n in 90..99 {
        more["card_id"] = json!(format!("C000{n}"));
        cards.push(more.clone());
    }
    let mut r = Rig::home(&data);
    r.size = (80, 15);
    r.key('s');
    pick(&mut r, &id);
    for _ in 0..3 {
        r.press(KeyCode::PageDown);
        r.settle();
    }
    assert!(!r.draw().contains('▸'), "{}", r.draw());
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::RowHidden));
    assert!(r.none_sent());
    pick(&mut r, &id);
    r.enter();
    r.idle();
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn the_stop_menu_starts_at_the_selected_card() {
    let data = answering("home_running", &["stop"]);
    let mut r = Rig::home(&data);
    r.press(KeyCode::Tab);
    r.press(KeyCode::Down);
    let shown = r.draw();
    let line = shown.lines().find(|l| l.contains('▸')).unwrap();
    let id = line.split('▸').next().unwrap();
    let id = id.split_whitespace().last().unwrap().to_owned();
    r.key('s');
    let shown = r.draw();
    let picked = shown.lines().find(|l| l.contains('▸')).unwrap();
    assert!(picked.contains(&id), "{id}\n{shown}");
}

#[test]
fn everything_in_the_stop_menu_is_the_full_stop() {
    let mut r = Rig::home(&answering("home_running", &["stop"]));
    r.key('s');
    r.settle();
    assert!(
        r.draw()
            .lines()
            .any(|l| l.contains('▸') && l.contains(ko(T::StopEverything)))
    );
    r.enter();
    r.until("a stop", |r| r.sent().len() == 1);
    assert!(matches!(&r.sent()[0].params, P::Stop { scope, target: None } if scope == "all"));
}

#[test]
fn p_pauses_new_work_and_lets_it_go_on() {
    let mut r = Rig::home(&answering("home_running", &["pause"]));
    r.key('p');
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::Pause]);
    assert!(matches!(&r.sent()[0].params, P::Pause { scope, target: None } if scope == "all"));

    let mut data = answering("home_running", &["resume"]);
    data["snapshot"]["engine"]["state"] = json!("paused");
    data["snapshot"]["engine"]["paused_reason"] = json!("human");
    let mut r = Rig::home(&data);
    r.key('p');
    r.idle();
    assert!(r.kinds().iter().all(|kind| *kind == ActionKind::Resume));
}

#[test]
fn u_opens_the_undo_page_of_the_last_finished_goal() {
    // The script of the scenario ends with the briefing before this time.
    let mut r = Rig::home_at(&scenario("s5_undo"), 35.0, OPERATE);
    r.key('u');
    r.settle();
    assert!(r.screen.open_goal().is_some(), "{}", r.draw());
    assert!(r.none_sent());

    // A goal that goes on may have merged last, and the screen is not told which merge that was.
    let mut data = answering("home_running", &[]);
    for (merged, told) in [(1, T::UndoRunning), (0, T::UndoNone)] {
        for goal in data["snapshot"]["goals"].as_array_mut().unwrap() {
            goal["briefing_id"] = Value::Null;
            goal["cards_merged"] = json!(merged);
        }
        let mut r = Rig::home(&data);
        r.key('u');
        assert_eq!(r.screen.notice(), Some(told));
        assert_eq!(r.screen.open_goal(), None);
    }
}

#[test]
fn the_letters_of_later_pages_no_longer_switch_parts_of_the_home() {
    let mut r = Rig::home(&answering("home_running", &[]));
    let before = r.screen.home_mut().preferences();
    for key in ['d', 'm', 'n'] {
        r.key(key);
    }
    assert_eq!(r.screen.home_mut().preferences(), before);
    assert!(r.none_sent());
}

/// The engine takes a goal back to running when all its merges are undone, and keeps its briefing.
#[test]
fn u_offers_no_undo_page_of_a_goal_that_runs_again() {
    let r = Rig::home_at(&scenario("s5_undo"), 35.0, OPERATE);
    let state = serde_json::to_value(r.mock.lock().unwrap().state()).unwrap();
    let mut data = scenario("s5_undo");
    data["script"] = json!([]);
    data["snapshot"] = state;
    assert!(!data["snapshot"]["goals"][0]["briefing_id"].is_null());
    data["snapshot"]["goals"][0]["phase"] = json!("running");
    for (merged, told) in [(3, T::UndoRunning), (0, T::UndoNone)] {
        data["snapshot"]["goals"][0]["cards_merged"] = json!(merged);
        let mut r = Rig::home(&data);
        r.key('u');
        assert_eq!(r.screen.notice(), Some(told));
        assert_eq!(r.screen.open_goal(), None);
    }
}

#[test]
fn the_home_names_its_keys_where_they_fit() {
    let data = answering("home_running", &[]);
    let mut r = Rig::home(&data);
    r.size = (120, 40);
    let shown = r.draw();
    for text in [
        T::HomeEvents,
        T::HomeSummaries,
        T::HomeStop,
        T::HomePause,
        T::HomeFind,
    ] {
        assert!(shown.contains(ko(text)), "{}\n{shown}", ko(text));
    }
    r.size = (80, 24);
    assert!(r.draw().contains(ko(T::HomeFind)), "{}", r.draw());
    // The page behind this key lists all of them.
    r.size = (48, 15);
    assert!(r.draw().contains("? "), "{}", r.draw());

    let mut paused = scenario("s6_auto_resume_lease");
    paused["script"] = json!([]);
    let row = &paused["snapshot"]["todo"]["decide_now"];
    assert!(row.as_array().is_some_and(|rows| !rows.is_empty()));
    let mut r = Rig::home(&paused);
    r.size = (120, 40);
    let shown = r.draw();
    assert!(!shown.contains(ko(T::HomePause)), "{shown}");

    // Who may only read is offered neither.
    let mut r = Rig::home_at(&data, 0.0, READ_ONLY);
    r.size = (120, 40);
    let shown = r.draw();
    assert!(shown.contains(ko(T::HomeFind)), "{shown}");
    assert!(
        !shown.contains(ko(T::HomeStop)) && !shown.contains(ko(T::HomePause)),
        "{shown}"
    );
}

#[test]
fn a_page_of_the_home_opens_with_the_korean_layout_too() {
    let mut r = Rig::home(&answering("home_running", &[]));
    let blockers = ko(T::BlockersPage);
    assert!(!r.draw().contains(blockers));
    r.key('ㅅ');
    r.settle();
    assert!(r.draw().contains(blockers));
}
