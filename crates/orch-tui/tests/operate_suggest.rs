//! What the line of a new goal can be completed to (DESIGN.md §26.8, U28, U29): the faint end of
//! the engine's suggestion, the keys that write it out, and the keys it leaves alone.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::Locale;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

const HOLD: &str = "C00013 보류 해제";
const RESUME: &str = "C00015 재개";

fn home(change: impl FnOnce(&mut Value)) -> Rig {
    let mut data = scenario("autocomplete_ghost");
    data["queries"]["folder"] = scenario("s0_plain_folder")["queries"]["folder"].clone();
    data["queries"]["folder"]["kind"] = json!("git");
    change(&mut data);
    let mut r = Rig::home_at(&data, 0.0, OPERATE);
    r.key('/');
    r.settle();
    r
}

fn types(r: &mut Rig, text: &str) {
    for c in text.chars() {
        r.key(c);
        r.draw();
    }
}

fn asked(r: &Rig) -> usize {
    let lookups = r.wire.lookups.lock().unwrap();
    lookups
        .iter()
        .filter(|name| *name == "autocomplete")
        .count()
}

/// The row of the input line: the one with the cursor.
fn line(r: &mut Rig) -> String {
    let shown = r.draw();
    let at = r.screen.cursor().expect("an open line");
    let row = shown.lines().nth(at.y.into()).unwrap();
    row.trim_matches([' ', '│']).to_owned()
}

#[test]
fn tab_writes_out_the_faint_end_and_sends_nothing() {
    let mut r = home(|_| {});
    // Nobody asks about an empty line, where Tab is the quick start.
    assert_eq!(asked(&r), 0);
    types(&mut r, "C");
    r.until_shown(HOLD);
    let shown = r.draw();
    for text in [HOLD, RESUME, ko(T::SuggestPick), "보류 항목", "할 일"] {
        assert!(shown.contains(text), "{text}\n{shown}");
    }
    assert_eq!(line(&mut r), HOLD);
    let before = r.screen.cursor().unwrap();
    r.press(KeyCode::Tab);
    assert_eq!(line(&mut r), HOLD);
    assert!(r.screen.cursor().unwrap().x > before.x);
    // What is written out has no end left, and Tab has nothing more to add.
    r.settle();
    assert!(!r.draw().contains(ko(T::SuggestFill)));
    r.press(KeyCode::Tab);
    assert_eq!(line(&mut r), HOLD);
    assert!(r.none_sent());
    // The line reads it as any other sentence: a hold opens on its row.
    r.enter();
    assert_eq!(r.screen.open_goal(), Some("G3"));
    assert!(r.none_sent());
}

#[test]
fn the_arrows_choose_and_right_writes_out_the_chosen_one() {
    let mut r = home(|_| {});
    types(&mut r, "C");
    r.until_shown(HOLD);
    for (key, want) in [
        (KeyCode::Down, RESUME),
        (KeyCode::Down, HOLD),
        (KeyCode::Up, RESUME),
    ] {
        r.press(key);
        assert_eq!(line(&mut r), want);
    }
    r.press(KeyCode::Right);
    r.settle();
    r.enter();
    let shown = r.draw();
    assert!(shown.contains(ko(T::AskResume)), "{shown}");
    assert!(shown.contains("C00015"), "{shown}");
}

#[test]
fn a_suggestion_belongs_to_the_text_it_was_made_for() {
    let mut r = home(|_| {});
    types(&mut r, "C");
    r.until_shown(HOLD);
    types(&mut r, "x");
    assert_eq!(line(&mut r), "Cx");
    r.settle();
    assert_eq!(line(&mut r), "Cx");
    r.press(KeyCode::Tab);
    assert_eq!(line(&mut r), "Cx");
    r.press(KeyCode::Backspace);
    r.until_shown(HOLD);
    // In the middle of the text Right only moves on.
    r.press(KeyCode::Left);
    assert_eq!(line(&mut r), "C");
    r.press(KeyCode::Right);
    r.until_shown(HOLD);
    let before = asked(&r);
    r.settle();
    r.settle();
    assert_eq!(asked(&r), before, "it is asked once for a text");
}

/// An engine that is slow, or too old to know the question, costs the person nothing.
#[test]
fn without_an_answer_the_line_takes_the_sentence_all_the_same() {
    for old in [true, false] {
        let mut r = home(|data| {
            if old {
                data["queries"]
                    .as_object_mut()
                    .unwrap()
                    .remove("autocomplete");
            }
        });
        if !old {
            *r.wire.slow.lock().unwrap() = Some("autocomplete");
        }
        types(&mut r, "C page");
        r.until("the question", |r| asked(r) > 0);
        r.settle();
        assert_eq!(line(&mut r), "C page");
        assert_eq!(r.screen.notice(), None);
        assert!(r.screen.connected());
    }
}

#[test]
fn a_new_connection_is_asked_again() {
    let mut r = home(|_| {});
    types(&mut r, "C");
    r.until_shown(HOLD);
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    r.wire.down.store(false, SeqCst);
    r.until("the engine", |r| r.screen.connected());
    r.until_shown(HOLD);
    r.press(KeyCode::Tab);
    assert_eq!(line(&mut r), HOLD);
}

/// The page that opens by itself has the same line, and its Tab is the quick start until a
/// suggestion shows (U29).
#[test]
fn the_first_page_offers_them_in_the_place_of_the_quick_starts() {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    data["snapshot"]["modes"]["locale"] = json!("en");
    data["queries"]["autocomplete"] = json!([
        {"text": "stop everything", "source": "wordtable",
            "label": {"key": "autocomplete.wordtable", "args": {}, "text_args": {}}}
    ]);
    for size in [(48, 15), (80, 24)] {
        let mut r = Rig::start(&data, 0.0, OPERATE);
        r.size = size;
        r.settle();
        types(&mut r, "sto");
        r.until_shown("stop everything");
        r.until_shown(T::SuggestFill.text(Locale::En));
        r.press(KeyCode::Tab);
        assert_eq!(line(&mut r), "stop everything");
        r.settle();
        r.enter();
        assert!(r.draw().contains(T::AskStopAll.text(Locale::En)));
    }
}

/// A lone letter that can still be a key shows no suggestion, so no key writes one out.
#[test]
fn a_suggestion_that_is_not_shown_is_not_written_out() {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    data["snapshot"]["modes"]["locale"] = json!("en");
    data["queries"]["autocomplete"] = json!([
        {"text": "stop everything", "source": "wordtable",
            "label": {"key": "autocomplete.wordtable", "args": {}, "text_args": {}}}
    ]);
    let fill = T::SuggestFill.text(Locale::En);
    let mut wrote = Vec::new();
    for key in [KeyCode::Tab, KeyCode::Right] {
        let mut r = Rig::start(&data, 0.0, OPERATE);
        types(&mut r, "st");
        r.until_shown(fill);
        r.press(KeyCode::Backspace);
        r.until_shown(fill);
        r.press(KeyCode::Backspace);
        types(&mut r, "s");
        assert_eq!(line(&mut r), "s");
        assert!(!r.draw().contains(fill));
        let before = r.screen.cursor().unwrap();
        r.press(key);
        r.draw();
        if r.screen.cursor().unwrap() != before {
            wrote.push(key);
            continue;
        }
        // It is a letter of the text from here on, and what completes it shows.
        r.until_shown(fill);
        r.press(key);
        assert!(!r.draw().contains(fill));
        assert_eq!(line(&mut r), "stop everything");
        assert!(r.none_sent());
    }
    assert_eq!(wrote, []);
}

/// Only the line of a new goal reads commands, so an answer to a worker gets none.
#[test]
fn feedback_is_not_completed() {
    let mut r = home(|_| {});
    r.press(KeyCode::Esc);
    r.key('g');
    r.settle();
    r.key('f');
    types(&mut r, "C");
    r.settle();
    assert_eq!(line(&mut r), "C");
    assert_eq!(asked(&r), 0);
}
