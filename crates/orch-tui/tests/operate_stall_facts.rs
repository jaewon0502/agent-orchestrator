//! Why a card does not move, from `CardRow.stall` and `CardRow.retry_at` (DESIGN.md §27.3,
//! §27.4). A card that has the field is told by it; the text form in the activity counts only for
//! a card that has not. Neither word of the field reaches the screen.
#[path = "support/operate.rs"]
mod support;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use orch_contract::{Snapshot, StallCode};
use orch_tui::{i18n::ScreenText as T, maedeup::Maedeup};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::{Value, json};
use support::*;

const CARD: &str = "C00017";
const OTHER: &str = "C00018";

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

fn home(data: &Value) -> String {
    let snapshot: Snapshot = serde_json::from_value(data["snapshot"].clone()).unwrap();
    let mut screen = Maedeup::from_snapshot(Some(&snapshot));
    assert!(!screen.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    let mut terminal = Terminal::new(TestBackend::new(200, 60)).unwrap();
    let done = terminal
        .draw(|f| f.render_widget(&screen, f.area()))
        .unwrap();
    done.buffer.content().iter().map(|c| c.symbol()).collect()
}

fn with(state: &str, stall: Value) -> Value {
    let mut data = scenario("home_card_facts");
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    let card = cards.iter_mut().find(|c| c["card_id"] == CARD).unwrap();
    card["state"] = json!(state);
    card["stall"] = stall;
    data
}

fn stall(class: &str, reason: &str, on: Option<&str>) -> Value {
    json!({"class": class, "reason": reason, "blocked_by": on})
}

/// What the list says about `card`, up to the next card or the end.
fn said(data: &Value, card: &str, width: u16) -> String {
    let shown = list(data, width);
    let from = shown.find(ko(T::CardsNow)).expect("the card list");
    let shown = &shown[from..];
    let start = shown.find(&format!("  {card} ")).expect("the card");
    let rest = &shown[start + 2..];
    let end = rest.find("\n   C").or_else(|| rest.find("\n\n"));
    flat(&rest[..end.unwrap_or(rest.len())])
}

fn because(text: &str) -> String {
    flat(&format!("· {}: {text}", ko(T::Why)))
}

#[test]
fn the_cards_of_the_scenario_say_why_they_do_not_move() {
    let data = scenario("home_card_facts");
    for width in [100, 60, 48] {
        for (card, why) in [
            ("C00015", format!("{}: C00014 [", ko(T::StallDependency))),
            ("C00016", format!("{} 90", ko(T::StallRetry))),
            ("C00019", format!("{}: C00018 [", ko(T::StallDependency))),
            ("C00017", ko(T::StallWorkerLimit).to_owned()),
        ] {
            let said = said(&data, card, width);
            assert!(said.contains(&because(&why)), "{width} {card}: {said}");
            assert!(!said.contains(&flat(ko(T::NotGiven))), "{said}");
        }
    }
    let home = flat(&home(&data));
    for why in [T::StallWorkerLimit, T::StallRetry, T::StallDependency] {
        assert!(home.contains(&flat(ko(why))), "{home}");
    }
}

#[test]
fn the_persons_limit_and_a_full_machine_differ_on_a_narrow_screen() {
    let limit = with("ready", stall("person", "worker_limit", None));
    let full = with("ready", stall("environment", "admission", None));
    for width in [100, 60, 48] {
        let (limit, full) = (said(&limit, CARD, width), said(&full, CARD, width));
        assert!(limit.contains(&because(ko(T::StallWorkerLimit))), "{limit}");
        assert!(full.contains(&because(ko(T::StallAdmission))), "{full}");
    }
}

/// The list grows with the engine: a new reason of the contract without its own words here is
/// told by its class, never by its code and never as one that was not given.
#[test]
fn every_reason_of_the_contract_has_words() {
    for code in StallCode::KNOWN {
        let class = code.class().unwrap();
        let on = code.names_a_card().then_some(OTHER);
        let held = code.as_str().starts_with("held_") || *code == StallCode::DependencySkipped;
        let mut data = with(
            if held { "held" } else { "ready" },
            stall(class.as_str(), code.as_str(), on),
        );
        let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
        let card = cards.iter_mut().find(|c| c["card_id"] == CARD).unwrap();
        if held {
            let kind = code.as_str().strip_prefix("held_").unwrap_or("blocked");
            card["hold"] = json!({"hold_kind": kind, "strikes": 1, "since": 1765400000.0});
        }
        card["retry_at"] = json!(1765400090.0);
        let said = said(&data, CARD, 100);
        assert!(said.contains(&because("")), "{code:?}: {said}");
        assert!(!said.contains(&flat(ko(T::NotGiven))), "{code:?}: {said}");
        assert!(!said.contains(code.as_str()), "{code:?}: {said}");
        if on.is_some() {
            assert!(said.contains(&format!(":{OTHER}[")), "{code:?}: {said}");
        }
    }
}

#[test]
fn an_unknown_reason_is_told_by_its_class_and_an_unknown_class_not_at_all() {
    for (class, text) in [
        ("environment", T::StallEnvironment),
        ("implementation", T::StallImplementation),
        ("card", T::StallCard),
        ("order", T::StallOrder),
        ("person", T::StallPerson),
    ] {
        let said = said(&with("ready", stall(class, "undo_checks", None)), CARD, 100);
        assert!(said.contains(&because(ko(text))), "{class}: {said}");
        assert!(!said.contains("undo_checks"), "{said}");
    }
    let mut data = with("ready", stall("weather", "rain", None));
    for card in data["snapshot"]["cards"].as_array_mut().unwrap() {
        if card["card_id"] == CARD {
            card["activity"] = json!({"at": 1765400000.0, "verb": "idle", "stage": null,
                "object": {"text": "person:paused", "origin": "engine", "tainted": false,
                    "truncated": false}, "idle_s": 0, "tool_calls": 0});
        }
    }
    let shown = said(&data, CARD, 100);
    assert!(!shown.contains("weather") && !shown.contains("rain"));
    // The field stands above the text form, also when this version cannot read it.
    assert!(!shown.contains(&flat(ko(T::StallPaused))), "{shown}");
}

#[test]
fn a_fact_that_is_missing_is_not_made_up() {
    // The other card is not named, or is not in the snapshot.
    for on in [None, Some("C88888")] {
        let said = said(
            &with("waiting", stall("order", "dependency", on)),
            CARD,
            100,
        );
        let why = because(ko(T::StallDependency));
        assert!(said.contains(&format!("{why}·")), "{said}");
    }
    // No time: neither a count nor that the time has passed.
    let said = said(
        &with("ready", stall("environment", "retry_at", None)),
        CARD,
        100,
    );
    assert!(said.contains(&because(ko(T::StallEnvironment))), "{said}");
}
