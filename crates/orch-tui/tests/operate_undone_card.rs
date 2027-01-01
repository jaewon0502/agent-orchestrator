//! A finished goal of which only a card's merge was undone: the goal stays finished, and the
//! person answers the hold of that card (DESIGN.md §25.6, §26.4). Both ways from the home lead to
//! the diagnosis of the chosen card, and an answer goes out once and for that card alone.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams, GoalPhase};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

/// The script of `s5_undo` and the undo after it have ended by now.
const UNDONE: f64 = 40.0;
/// The last merge and the one before it: the card, its lineage and its name.
const LAST: (&str, &str, &str) = ("C00029", "L29", "종단 데모");
const EARLIER: (&str, &str, &str) = ("C00028", "L28", "샘플 데이터");

type Card = (&'static str, &'static str, &'static str);

fn text(name: &str) -> Value {
    json!({"text": name, "origin": "model", "tainted": true, "truncated": false})
}

/// The engine's own events for an undone merge, about this card.
fn held(card: Card) -> [Value; 2] {
    let events = scenario("s5_undo")["responses"][1]["events"].clone();
    let find = |kind| {
        let mut all = events.as_array().unwrap().iter();
        all.find(|e| e["kind"] == kind).unwrap().clone()
    };
    let (mut row, mut item) = (find("card_upsert"), find("todo_upsert"));
    let (id, lineage, name) = card;
    row["card"]["card_id"] = json!(id);
    row["card"]["lineage_id"] = json!(lineage);
    row["card"]["lineage_name"] = text(name);
    row["card"]["title"] = text(name);
    let item_row = &mut item["item"];
    item_row["item_id"] = json!(format!("unhold:{id}"));
    item_row["target"]["id"] = json!(id);
    item_row["title"]["args"] = json!({"card": id, "lineage_id": lineage});
    item_row["title"]["text_args"]["lineage"] = text(name);
    [row, item]
}

fn moved(prev: &str, phase: &str) -> Value {
    json!({"kind": "goal_phase", "goal_id": "G3", "phase": phase, "prev": prev})
}

/// The goal in this phase after the merges of these cards were undone.
fn undone(phase: &str, cards: &[Card]) -> Value {
    let mut data = scenario("s5_undo");
    let script = data["script"].as_array_mut().unwrap();
    let events = cards.iter().flat_map(|&card| held(card));
    let phase = (phase != "briefing").then(|| moved("briefing", phase));
    for event in events.chain(phase) {
        script.push(json!({"after_s": 35, "event": event}));
    }
    data["queries"]["diagnosis"] = diagnosis(cards.first().copied().unwrap_or(LAST));
    data["responses"] = json!([]);
    data
}

fn diagnosis(card: Card) -> Value {
    let mut report = scenario("s5_undo")["queries"]["diagnosis"].clone();
    report["card_id"] = json!(card.0);
    report["lineage_id"] = json!(card.1);
    report["lineage_name"] = text(card.2);
    report
}

/// From now on the engine diagnoses this card. The screen refuses the diagnosis of another one.
fn diagnoses(r: &Rig, card: Card) {
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("diagnosis".into(), diagnosis(card));
}

fn home(data: &Value) -> Rig {
    let mut r = Rig::home_at(data, UNDONE, OPERATE);
    r.size = (120, 60);
    r.settle();
    r
}

/// The diagnosis of this card is there to be answered, and no other card is named.
#[track_caller]
fn shows_hold(r: &mut Rig, card: Card) {
    r.settle();
    let shown = r.draw();
    assert_eq!(r.screen.open_goal(), Some("G3"));
    assert!(shown.contains(ko(T::KeysHold)), "{shown}");
    assert!(shown.contains(card.0), "{shown}");
    for other in [LAST, EARLIER].iter().filter(|c| c.0 != card.0) {
        assert!(!shown.contains(other.0), "{shown}");
    }
    assert!(!shown.contains(ko(T::HoldFailed)), "{shown}");
    assert!(!shown.contains(ko(T::Loading)), "{shown}");
}

#[track_caller]
fn shows_briefing(r: &mut Rig) {
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::Results)), "{shown}");
    assert!(!shown.contains(ko(T::KeysHold)), "{shown}");
}

/// Select this card in the card table.
fn on_card(r: &mut Rig, card: Card) {
    r.press(KeyCode::Tab);
    for _ in 0..12 {
        if r.draw().contains(&format!("{}▸", card.0)) {
            return;
        }
        r.press(KeyCode::Down);
    }
    panic!("the card is not selected:\n{}", r.draw());
}

#[test]
fn a_decision_leads_to_the_diagnosis_of_the_undone_card() {
    for phase in ["done", "landed", "briefing"] {
        let mut r = home(&undone(phase, &[LAST]));
        r.enter();
        shows_hold(&mut r, LAST);
        assert!(r.none_sent());
    }
}

#[test]
fn a_card_leads_to_the_diagnosis_of_the_undone_card() {
    for card in [LAST, EARLIER] {
        let mut r = home(&undone("done", &[LAST, EARLIER]));
        diagnoses(&r, card);
        on_card(&mut r, card);
        r.enter();
        shows_hold(&mut r, card);
        assert!(r.none_sent());
    }
}

#[test]
fn each_decision_opens_its_own_card() {
    for (down, card) in [(0, LAST), (1, EARLIER)] {
        let mut r = home(&undone("done", &[LAST, EARLIER]));
        diagnoses(&r, card);
        for _ in 0..down {
            r.press(KeyCode::Down);
        }
        r.enter();
        shows_hold(&mut r, card);
        // The way back leads to where the person came from.
        r.press(KeyCode::Esc);
        assert_eq!(r.screen.open_goal(), None);
        assert!(r.none_sent());
    }
}

/// The engine asks about the action, as its menu says, and does this once that is confirmed.
fn asks_then(data: &mut Value, action: &str, events: &[Value]) {
    let label = json!({"key": format!("action.{action}.label"), "args": {}});
    let done = json!({"request_id": "", "status": "done"});
    data["responses"] = json!([
        {"match": {"action": action}, "response": {
            "request_id": "", "status": "needs_confirm", "challenge": {
                "challenge_id": "ch-1", "op": action, "op_label": label,
                "human_only": action == "hold_retry_hint", "expires_at": 1_999_999_999.0}}},
        {"match": {"action": "confirm"}, "response": done, "events": events},
    ]);
}

/// Answer the engine's question with yes. The connection that it came on is still there.
#[track_caller]
fn confirms(r: &mut Rig) {
    r.idle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::KeysDialog)), "{shown}");
    assert_eq!(r.sent().len(), 1);
    r.enter();
    r.idle();
    assert_eq!(r.wire.hellos.load(SeqCst), 1);
}

fn gone(card: Card) -> Value {
    json!({"kind": "todo_removed", "item_id": format!("unhold:{}", card.0)})
}

fn card_in(card: Card, state: &str) -> Value {
    let [mut row, _] = held(card);
    row["card"]["state"] = json!(state);
    row["card"]["hold"] = json!(null);
    row
}

#[track_caller]
fn sent_once(r: &Rig, kind: ActionKind, card: Card) {
    let sent = r.sent();
    assert_eq!(r.kinds(), [kind, ActionKind::Confirm]);
    let target = sent[0].target.as_ref().unwrap();
    assert_eq!(target.id, card.0);
    let item = format!("unhold:{}", card.0);
    assert_eq!(sent[0].item_id.as_deref(), Some(item.as_str()));
    assert_eq!(sent[0].expect.item_version, Some(1));
}

#[test]
fn a_skip_goes_out_once_and_leaves_the_goal_finished() {
    let mut data = undone("done", &[LAST, EARLIER]);
    let after = [card_in(LAST, "cancelled"), gone(LAST)];
    asks_then(&mut data, "hold_skip_card", &after);
    let mut r = home(&data);
    r.enter();
    shows_hold(&mut r, LAST);
    r.key('3');
    confirms(&mut r);
    sent_once(&r, ActionKind::HoldSkipCard, LAST);
    let params = &r.sent()[0].params;
    assert!(matches!(params, ActionParams::HoldSkipCard { card_id } if card_id == LAST.0));
    assert_eq!(r.phase(), GoalPhase::Done);
    // The other card is still held. No key meant for the first falls to it or to an undo.
    shows_briefing(&mut r);
    r.key('3');
    r.key('1');
    r.idle();
    sent_once(&r, ActionKind::HoldSkipCard, LAST);
}

#[test]
fn a_hint_goes_out_once_and_the_goal_runs_again() {
    let mut data = undone("done", &[LAST, EARLIER]);
    let after = [card_in(LAST, "ready"), gone(LAST), moved("done", "running")];
    asks_then(&mut data, "hold_retry_hint", &after);
    let mut r = home(&data);
    r.enter();
    shows_hold(&mut r, LAST);
    r.key('1');
    r.settle();
    for c in "again".chars() {
        r.key(c);
    }
    r.settle();
    r.enter();
    confirms(&mut r);
    sent_once(&r, ActionKind::HoldRetryHint, LAST);
    let params = &r.sent()[0].params;
    assert!(
        matches!(params, ActionParams::HoldRetryHint { card_id, hint }
        if card_id == LAST.0 && hint == "again")
    );
    assert_eq!(r.phase(), GoalPhase::Running);
    // The list of the running goal, and not the diagnosis of the other card.
    r.settle();
    let shown = r.draw();
    assert!(!shown.contains(ko(T::KeysHold)), "{shown}");
    r.key('3');
    r.key('1');
    r.idle();
    sent_once(&r, ActionKind::HoldRetryHint, LAST);
}

/// Send these events to the screen behind the person's back.
fn news(r: &mut Rig, data: &Value, more: &[Value]) {
    // The same engine, further on in a longer script.
    let mut data = data.clone();
    let script = data["script"].as_array_mut().unwrap();
    for event in more {
        script.push(json!({"after_s": UNDONE + 5.0, "event": event}));
    }
    let mut mock = orch_mock::MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(UNDONE + 6.0).unwrap();
    *r.mock.lock().unwrap() = mock;
    r.take_news();
}

fn newer(card: Card) -> Value {
    let [_, mut item] = held(card);
    item["item"]["version"] = json!(2);
    item
}

#[test]
fn a_hold_that_changed_blocks_the_keys_of_the_old_diagnosis() {
    let data = undone("done", &[LAST, EARLIER]);
    let mut r = home(&data);
    r.enter();
    shows_hold(&mut r, LAST);
    news(&mut r, &data, &[newer(LAST)]);
    r.key('3');
    assert!(r.none_sent());

    // What is there once it was read again is about the new version.
    r.settle();
    shows_hold(&mut r, LAST);
    r.key('3');
    r.idle();
    assert_eq!(r.sent()[0].expect.item_version, Some(2));
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn a_hold_that_went_opens_no_other_card() {
    let data = undone("done", &[LAST, EARLIER]);
    let went = [card_in(LAST, "cancelled"), gone(LAST)];
    // The diagnosis is open.
    let mut r = home(&data);
    r.enter();
    shows_hold(&mut r, LAST);
    news(&mut r, &data, &went);
    r.key('3');
    shows_briefing(&mut r);
    assert!(r.none_sent());
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), None);

    // The home still shows the row as it was.
    for more in [went.to_vec(), vec![newer(LAST)]] {
        let mut r = home(&data);
        news(&mut r, &data, &more);
        r.enter();
        assert_eq!(r.screen.open_goal(), None);
        assert_eq!(r.screen.notice(), Some(T::Changed));
        assert!(r.none_sent());
    }
}

#[test]
fn without_the_right_to_operate_nothing_can_be_answered() {
    // Such a connection may not query, so neither a diagnosis nor a briefing can be read.
    for level in [READ_ONLY, STOP_ONLY] {
        let mut r = Rig::home_at(&undone("done", &[LAST]), UNDONE, level);
        r.size = (120, 60);
        r.settle();
        r.enter();
        r.until_shown(ko(T::HoldFailed));
        assert!(r.draw().contains(LAST.0));
        r.settle();
        for c in ['1', '3'] {
            r.key(c);
            r.settle();
        }
        assert!(r.none_sent());
        r.press(KeyCode::Esc);
        assert_eq!(r.screen.open_goal(), None);
    }
    // The right ends while the diagnosis is open.
    let mut r = home(&undone("done", &[LAST]));
    r.enter();
    shows_hold(&mut r, LAST);
    r.wire.level.store(READ_ONLY, SeqCst);
    r.until_shown(ko(T::ReadOnly));
    r.settle();
    r.key('3');
    assert_eq!(r.screen.notice(), Some(T::NoRights));
    assert!(r.none_sent());
}

#[test]
fn a_lost_connection_comes_back_to_the_same_diagnosis() {
    let mut r = home(&undone("done", &[LAST, EARLIER]));
    r.enter();
    shows_hold(&mut r, LAST);
    r.lose();
    r.key('3');
    r.reconnect();
    shows_hold(&mut r, LAST);
    assert!(r.none_sent());
}

#[test]
fn an_unknown_answer_is_not_sent_again() {
    let mut r = home(&undone("done", &[LAST]));
    r.enter();
    shows_hold(&mut r, LAST);
    r.wire.lose_answer.store(true, SeqCst);
    r.key('3');
    r.until("the loss", |r| !r.screen.connected());
    r.reconnect();
    r.settle();
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn a_hold_that_changed_ends_the_doubt_about_a_lost_answer() {
    // A running goal says so too, and its list comes before the diagnosis.
    for (phase, enters) in [("done", 1), ("running", 2)] {
        let data = undone(phase, &[LAST, EARLIER]);
        let mut r = home(&data);
        for _ in 0..enters {
            r.enter();
            r.settle();
        }
        shows_hold(&mut r, LAST);
        r.wire.fate.store(DROP, SeqCst);
        r.key('3');
        r.until("the end of the wait", |r| !r.screen.busy());
        assert_eq!(r.screen.notice(), Some(T::NoAnswer));
        // The lost answer may be why the row is another one now.
        news(&mut r, &data, &[newer(LAST)]);
        assert_eq!(r.screen.notice(), Some(T::NewState), "{phase}");
        assert!(r.none_sent());
    }
}

/// As on the page of a running goal: what is new about a held card is read before a key acts.
#[test]
fn a_hold_that_changed_behind_the_briefing_stops_one_key() {
    let data = undone("done", &[LAST]);
    let mut r = home(&data);
    r.key('g');
    shows_briefing(&mut r);
    news(&mut r, &data, &[newer(LAST)]);
    r.key('x');
    assert!(r.none_sent());
    // The briefing is read again, and the key can come before or after that answer.
    let told = r.screen.notice();
    assert!(matches!(told, Some(T::Loading | T::Changed)), "{told:?}");
    shows_briefing(&mut r);
    r.key('x');
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::BriefingMarkRead]);
}

#[test]
fn the_home_counts_the_undone_card_as_a_decision_here() {
    // Only the row of the undone card is there to decide.
    let none = ko_with(T::HomeOnlyView, &[("n", "1")]);
    for phase in ["done", "running"] {
        let shown = home(&undone(phase, &[LAST])).draw();
        assert!(!shown.contains(&none), "{shown}");
    }
}

#[test]
fn a_finished_goal_keeps_its_briefing_and_its_undo() {
    // Without an undone card nothing changed.
    let mut r = home(&undone("done", &[]));
    r.key('g');
    shows_briefing(&mut r);
    // With one the briefing is still there, and its keys are its own.
    let mut r = home(&undone("briefing", &[LAST]));
    r.key('u');
    r.settle();
    assert!(r.draw().contains(ko(T::PickUndo)));
    r.press(KeyCode::Esc);
    shows_briefing(&mut r);
    r.key('2');
    r.settle();
    assert!(r.draw().contains(ko(T::PickLanding)));
    assert!(r.none_sent());
}

#[test]
fn a_goal_that_runs_again_opens_its_list_as_before() {
    for (down, card) in [(0, LAST), (1, EARLIER)] {
        let mut r = home(&undone("running", &[LAST, EARLIER]));
        diagnoses(&r, card);
        for _ in 0..down {
            r.press(KeyCode::Down);
        }
        r.enter();
        r.settle();
        assert!(r.draw().contains(ko(T::KeysRunning)));
        r.enter();
        shows_hold(&mut r, card);
        r.press(KeyCode::Esc);
        r.settle();
        assert!(r.draw().contains(ko(T::KeysRunning)));
        assert!(r.none_sent());
    }
}

#[test]
fn a_hold_for_another_reason_or_of_many_cards_opens_as_before() {
    let edits: [fn(&mut Value, &mut Value); 2] = [
        |card, _| card["card"]["hold"]["hold_kind"] = json!("blocked"),
        |_, item| item["item"]["covers"] = json!([LAST.0, EARLIER.0]),
    ];
    for edit in edits {
        let mut data = undone("done", &[]);
        let [mut card, mut item] = held(LAST);
        edit(&mut card, &mut item);
        let script = data["script"].as_array_mut().unwrap();
        script.push(json!({"after_s": 36, "event": card}));
        script.push(json!({"after_s": 36, "event": item}));
        let mut r = home(&data);
        r.enter();
        shows_briefing(&mut r);
        assert!(r.none_sent());
    }
}
