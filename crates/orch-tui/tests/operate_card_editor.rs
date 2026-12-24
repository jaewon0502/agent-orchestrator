//! What comes between asking for the cards of a hold and the editor, and what the person can go
//! back to afterwards (DESIGN.md §24.3, §25.5).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use orch_contract::ActionKind;
use orch_tui::{i18n::ScreenText as T, maedeup::operate::Job};
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, thread::sleep, time::Duration};

const CARD: &str = "C00012";
const TEXT: &str = "{\"title\": \"old\"}\n";
const MINE: &str = "{\"title\": \"mine\"}\n";

fn give(r: &Rig, text: &str, hash: &str) {
    let spec = json!({"goal_id": "G1", "card_id": CARD, "cards_json": text, "hash": hash});
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("card_spec".into(), spec);
}

fn hold(data: &Value) -> Rig {
    let mut r = Rig::start(data, 16.0, OPERATE);
    give(&r, TEXT, "h1");
    r.enter();
    r.until_shown(ko(T::Tries));
    r.settle();
    r
}

fn files(r: &mut Rig) -> Option<Vec<(String, String)>> {
    r.draw();
    match r.screen.take_edit()? {
        Job::Files(files) => Some(files),
        _ => panic!("no files"),
    }
}

fn opened(r: &mut Rig) -> Vec<(String, String)> {
    r.settle();
    r.key('v');
    for _ in 0..2000 {
        if let Some(files) = files(r) {
            return files;
        }
        sleep(Duration::from_millis(1));
    }
    panic!("nothing to edit: {:?}", r.screen.notice());
}

fn save(r: &mut Rig, texts: &[&str]) {
    let texts = texts.iter().map(|&text| text.to_owned()).collect();
    r.screen.edited(Ok(Some(texts)), r.now);
}

/// Press `v`, do something else before its answer comes, and see that no editor opens for it.
fn meanwhile(what: &str, act: impl FnOnce(&mut Rig)) -> Rig {
    let mut r = hold(&scenario("hold_blocked"));
    let wire = r.wire.clone();
    let slow = wire.slow.lock().unwrap();
    r.key('v');
    r.settle();
    assert_eq!(r.screen.notice(), Some(T::Loading));
    act(&mut r);
    drop(slow);
    for _ in 0..100 {
        assert!(files(&mut r).is_none(), "an editor over {what}");
        sleep(Duration::from_millis(2));
    }
    r
}

#[test]
fn a_late_card_opens_no_editor_over_a_line_that_is_written() {
    let mut r = meanwhile("the hint", |r| {
        r.key('1');
        "abc".chars().for_each(|c| r.key(c));
        assert!(r.draw().contains("abc"));
    });
    assert!(r.draw().contains("abc") && r.none_sent());
    // It does not come up once the line is closed either, but `v` works again.
    r.press(KeyCode::Esc);
    r.settle();
    assert!(files(&mut r).is_none());
    assert_eq!(opened(&mut r)[0].1, TEXT);
}

#[test]
fn a_late_card_opens_no_editor_over_a_question() {
    let mut r = meanwhile("the ways to leave", |r| {
        r.key('q');
        assert!(r.draw().contains(ko(T::ExitTitle)));
    });
    assert!(r.draw().contains(ko(T::ExitTitle)));

    let r = meanwhile("the list of commands", |r| {
        let find = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert!(!r.event(find));
    });
    assert!(r.none_sent());

    // The engine asks back about the other answer, and the editor does not come before that.
    let mut r = meanwhile("an answer to the hold", |r| {
        r.wire.hold_answer.store(true, SeqCst);
        r.key('3');
        assert!(r.screen.busy());
    });
    r.wire.hold_answer.store(false, SeqCst);
    r.until_shown(ko(T::KeysDialog));
    assert!(files(&mut r).is_none());
    assert_eq!(r.kinds(), [ActionKind::HoldSkipCard]);
}

#[test]
fn an_emptied_card_starts_again_from_the_engines_text() {
    let mut r = hold(&scenario("hold_blocked"));
    opened(&mut r);
    save(&mut r, &[MINE.trim_end().trim_end_matches('}')]);
    assert_eq!(r.screen.notice(), Some(T::CardsNotJson));
    // What is written stays, whatever its shape.
    assert!(opened(&mut r)[0].1.contains("mine"));
    save(&mut r, &[" \n"]);
    assert_eq!(r.screen.notice(), Some(T::Empty));
    assert!(!r.draw().contains(ko(T::CardsKept)));
    let files = opened(&mut r);
    assert_eq!(files, [(format!("{CARD}.json"), TEXT.to_owned())]);
    assert!(r.none_sent());
}

/// Emptying the new text drops nothing of what was written on the card before it changed.
#[test]
fn an_emptied_card_keeps_the_text_beside_it() {
    let mut r = hold(&scenario("hold_blocked"));
    opened(&mut r);
    save(&mut r, &["{"]);
    give(&r, "{\"title\": \"theirs\"}", "h2");
    assert_eq!(opened(&mut r).len(), 2);
    save(&mut r, &["", "{ mine"]);
    assert!(r.draw().contains(ko(T::CardsKept)));
    let files = opened(&mut r);
    assert!(files[0].1.contains("theirs"));
    assert_eq!(files[1].1, "{ mine");
    assert_eq!(files.len(), 2);
}

#[test]
fn r_says_that_a_hold_without_attempts_has_no_log() {
    let mut data = scenario("hold_blocked");
    data["queries"]["diagnosis"]["attempts"] = json!([]);
    let mut r = hold(&data);
    r.key('r');
    assert_eq!(r.screen.notice(), Some(T::LogNone));
    let lookups = r.wire.lookups.lock().unwrap().clone();
    assert!(!lookups.iter().any(|name| name == "raw_log"));
}
