//! The rows of the home: decisions first, then what is good to know, under one numbering, and
//! what their keys do (DESIGN.md §26.4, §26.11).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{Event, KeyCode, KeyEvent};
use orch_contract::ActionParams as P;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

fn spec(key: &str, action: Value) -> Value {
    json!({"action": action, "query": null, "copy": null, "key": key,
        "label": {"key": "action.resume.label", "args": {}}, "human_only": false,
        "needs_confirm": false, "destructive": false, "params": []})
}

#[test]
fn both_groups_share_one_numbering_with_the_newest_word_first() {
    let mut r = Rig::home(&scenario("home_running"));
    let shown = r.draw();
    assert!(shown.contains("1/5 · 결정 3 · 참고 2"), "{shown}");
    // 4 is the briefing, which is newer than the CLI of 5.
    for (key, kind) in [('4', "B7"), ('5', "claude")] {
        r.key(key);
        let shown = r.draw();
        assert!(shown.contains(&format!("{key}/5")), "{shown}");
        assert!(shown.contains("참고·정리"), "{kind}\n{shown}");
    }
    // They ask for nothing, so the head still counts the decisions alone.
    let head = r.draw().replace(' ', "");
    assert!(head.contains("결정3건이기다리고"), "{head}");
}

#[test]
fn enter_opens_the_page_of_the_goal_at_the_selected_row() {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    for (key, card, other) in [('1', "C00019", "C00014"), ('2', "C00014", "C00019")] {
        let mut r = Rig::home(&data);
        r.key(key);
        r.settle();
        r.enter();
        assert_eq!(r.screen.open_goal(), Some("G3"));
        r.settle();
        r.enter();
        // The page opens the diagnosis of that card, not of the first row.
        let shown = r.draw();
        assert!(shown.contains(card) && !shown.contains(other), "{shown}");
        assert!(r.none_sent());
    }
}

#[test]
fn a_row_without_a_goal_runs_its_own_action() {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    data["responses"] = json!([{"match": {"action": "resume"},
        "response": {"request_id": "", "status": "done"}}]);
    let mut row = data["snapshot"]["todo"]["decide_now"][0].clone();
    row["item_id"] = json!("resume_pause:all");
    row["kind"] = json!("resume_pause");
    row["level"] = json!("high");
    row["target"] = Value::Null;
    row["created_at"] = json!(1.0);
    row["title"] = json!({"key": "todo.resume_pause.title", "args": {}, "text_args": {}});
    row["actions"] = json!([spec("enter", json!("resume"))]);
    data["snapshot"]["todo"]["decide_now"] = json!([row]);
    let mut r = Rig::home(&data);
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].item_id.as_deref(), Some("resume_pause:all"));
    assert!(matches!(&sent[0].params, P::Resume { scope, target: None } if scope == "all"));
    assert_eq!(r.screen.open_goal(), None);
}

#[test]
fn a_row_that_changed_since_it_was_drawn_runs_nothing() {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    let mut r = Rig::home(&data);
    data["snapshot"]["todo"]["decide_now"][2]["version"] = json!(7);
    let newer = orch_mock::MockEngine::from_json(&data.to_string()).unwrap();
    r.screen.home_mut().refresh(Some(newer.state()));
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Changed));
    assert_eq!(r.screen.open_goal(), None);
    assert!(r.none_sent());
}

#[test]
fn a_row_key_is_dead_without_the_right_to_act_but_the_page_opens() {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    let mut r = Rig::start(&data, 0.0, READ_ONLY);
    r.refresh();
    r.settle();
    for c in ['x', 'c', 'r'] {
        r.key(c);
    }
    assert!(r.none_sent() && r.screen.notice().is_none());
    let enter = Event::Key(KeyEvent::from(KeyCode::Enter));
    assert!(!r.screen.handle(enter, r.now));
    assert_eq!(r.screen.open_goal(), Some("G3"));
}

/// The feed of the home can bring news between the drawing and the key. A key that was meant for
/// one row must not run what another row offers.
#[test]
fn a_key_meant_for_a_row_that_moved_runs_nothing() {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    data["responses"] = json!([{"match": {"action": "resume"},
        "response": {"request_id": "", "status": "done"}}]);
    let mut row = data["snapshot"]["todo"]["decide_now"][0].clone();
    row["item_id"] = json!("resume_pause:all");
    row["kind"] = json!("resume_pause");
    row["target"] = Value::Null;
    row["created_at"] = json!(1.0);
    row["title"] = json!({"key": "todo.resume_pause.title", "args": {}, "text_args": {}});
    row["actions"] = json!([spec("enter", json!("resume"))]);
    let held = data["snapshot"]["todo"]["decide_now"][0].clone();
    data["snapshot"]["todo"]["decide_now"] = json!([row, held]);
    for gone in [false, true] {
        let mut r = Rig::home(&data);
        r.key('2');
        r.settle();
        let mut newer = data.clone();
        let rows = newer["snapshot"]["todo"]["decide_now"]
            .as_array_mut()
            .unwrap();
        if gone {
            rows.pop();
        } else {
            rows[1]["version"] = json!(7);
        }
        let newer = orch_mock::MockEngine::from_json(&newer.to_string()).unwrap();
        r.screen.home_mut().refresh(Some(newer.state()));
        // A row that only changed stays the selected one.
        let place = if gone { "1/3" } else { "2/4" };
        assert!(r.draw().contains(place), "{}", r.draw());
        r.enter();
        assert_eq!(r.screen.notice(), Some(T::Changed));
        assert!(r.none_sent() && r.screen.open_goal().is_none());
        if gone {
            // Once the new row could be read, the key is meant for it.
            r.settle();
            r.enter();
            r.idle();
            assert_eq!(r.sent().len(), 1);
        }
    }
}

/// A key works only where the screen names it, whatever the width.
#[test]
fn a_narrow_window_names_the_keys_of_the_row_or_refuses_them() {
    let mut data = scenario("s4_proof_failed");
    data["responses"] = json!([{"match": {"action": "proof_rerun"},
        "response": {"request_id": "", "status": "done"}}]);
    let keys = [('d', "구동 증거 보기"), ('r', "구동 증거 다시 수집")];
    for (size, named) in [((48, 15), 1), ((60, 20), 1), ((76, 24), 2), ((100, 30), 2)] {
        let mut seen = 0;
        for (key, label) in keys {
            let mut r = Rig::home_at(&data, 60.0, OPERATE);
            r.size = size;
            r.settle();
            let shown = r.draw();
            r.key(key);
            if !shown.contains(&format!("{key} {label}")) {
                assert_eq!(r.screen.notice(), Some(T::Widen), "{size:?} {key}\n{shown}");
                assert!(r.none_sent() && r.screen.open_goal().is_none());
                continue;
            }
            seen += 1;
            if key == 'd' {
                assert_eq!(r.screen.open_goal(), Some("G1"));
            } else {
                r.idle();
                assert_eq!(r.sent().len(), 1, "{size:?}\n{shown}");
            }
        }
        assert_eq!(seen, named, "{size:?}");
    }
}

#[test]
fn a_selected_note_is_not_called_a_decision() {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    let mut r = Rig::home(&data);
    r.size = (148, 45);
    r.settle();
    assert!(r.draw().contains(ko(T::CueReason)), "{}", r.draw());
    r.key('4');
    assert!(r.draw().contains(ko(T::CueNote)), "{}", r.draw());
    // Nothing waits for an answer once the decisions are gone, and the notes stay.
    data["snapshot"]["todo"]["decide_now"] = json!([]);
    let mut r = Rig::home(&data);
    r.size = (148, 45);
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::HomeNoDecision)), "{shown}");
    assert!(shown.contains(ko(T::CueNote)), "{shown}");
    assert!(!shown.contains(ko(T::CueReason)), "{shown}");
}

/// The hint says what Enter does before anything else when it starts something.
#[test]
fn a_note_that_enter_acts_on_is_not_only_read() {
    let mut data = scenario("home_notices");
    data["script"] = json!([]);
    let rows = data["snapshot"]["todo"]["fyi"].as_array_mut().unwrap();
    let off = rows
        .iter()
        .position(|r| r["kind"] == "offering_off")
        .unwrap();
    let mut note = rows[off].clone();
    note["item_id"] = json!("offering_off:other");
    note["actions"] = json!([]);
    let off = rows[off].clone();
    let starts = |shown: &str| shown.contains(ko(T::CueStarts).split('{').next().unwrap());
    for (row, acts) in [(off, true), (note, false)] {
        data["snapshot"]["todo"] = json!({"decide_now": [], "fyi": [row]});
        let mut r = Rig::home(&data);
        r.size = (148, 45);
        r.settle();
        let shown = r.draw();
        assert_eq!(
            (starts(&shown), shown.contains(ko(T::CueNote))),
            (acts, !acts),
            "{shown}"
        );
        r.enter();
        r.idle();
        // The engine asks for a yes to the action, and the note only opens.
        let sent = r.sent();
        assert_eq!(sent.len(), usize::from(acts));
        assert!(
            sent.iter()
                .all(|a| matches!(a.params, P::OfferingEnable { .. }))
        );
    }
}
