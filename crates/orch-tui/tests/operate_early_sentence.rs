//! A sentence that the person began before the first page had its line (DESIGN.md §25.1, §26.8).
//! The line of a folder without a goal opens by itself once the engine answers, and never takes
//! the rest of a sentence whose beginning is gone.
#[path = "support/operate.rs"]
mod rig;

use orch_contract::ActionParams;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::json;
use std::{
    thread,
    time::{Duration, Instant},
};

/// The screen of a folder without a goal. It takes in the engine's answer with its first drawing.
fn opening() -> Rig {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    Rig::opening(&data, 0.0, OPERATE, false)
}

/// Type before that answer.
fn begins(r: &mut Rig, text: &str) {
    text.chars().for_each(|c| r.key(c));
}

/// The clock of the person stands still meanwhile.
fn connect(r: &mut Rig) {
    let end = Instant::now() + LIMIT;
    while !r.screen.connected() {
        assert!(Instant::now() < end, "no connection:\n{}", r.draw());
        r.draw();
        thread::sleep(Duration::from_millis(2));
    }
}

fn types(r: &mut Rig, text: &str) {
    for c in text.chars() {
        r.now += Duration::from_millis(150);
        r.key(c);
        r.draw();
    }
}

fn goals(r: &Rig) -> Vec<String> {
    let text = |params| match params {
        ActionParams::Phase0Start { text, .. } => text,
        other => panic!("{other:?}"),
    };
    r.sent().into_iter().map(|a| text(a.params)).collect()
}

#[test]
fn a_sentence_that_began_before_its_line_is_never_sent_without_its_beginning() {
    // Whole syllables, conjoining letters, and Latin letters among them the keys of the home.
    for (before, after) in [
        ("검", "색을 붙여 줘"),
        ("\u{1100}\u{1165}", "\u{11b7}색 q"),
        ("add ", "a quick search"),
    ] {
        let mut r = opening();
        begins(&mut r, before);
        let told = r.screen.notice();
        connect(&mut r);
        types(&mut r, after);
        r.now += Duration::from_millis(800);
        r.enter();
        r.idle();
        assert_eq!(goals(&r), [""; 0], "{before:?}");
        assert_eq!(told, Some(T::TypedAhead), "{before:?}");
        assert!(!r.screen.closed());

        // Then the line is there, and takes all of it.
        assert!(r.screen.cursor().is_some(), "{}", r.draw());
        let whole = format!("{before}{after}");
        types(&mut r, &whole);
        r.settle();
        r.enter();
        r.until("the goal", |r| !r.sent().is_empty());
        assert_eq!(goals(&r), [whole]);
    }
}

#[test]
fn a_person_who_stops_typing_gets_the_line_without_an_enter() {
    let mut r = opening();
    begins(&mut r, "검색");
    connect(&mut r);
    assert!(r.screen.cursor().is_none());
    r.now += Duration::from_millis(1_600);
    let shown = r.draw();
    assert!(r.screen.cursor().is_some(), "{shown}");
    assert!(shown.contains(ko(T::CanvasExample)), "{shown}");
}

#[test]
fn the_keys_of_the_home_work_before_the_engine_answers() {
    for (key, title) in [('o', T::Settings), ('ㅐ', T::Settings), ('?', T::KeysHelp)] {
        let mut r = opening();
        r.key(key);
        let squash = |s: &str| s.split_whitespace().collect::<String>();
        let shown = squash(&r.draw());
        assert!(shown.contains(&squash(ko(title))), "{key}\n{shown}");
        assert_ne!(r.screen.notice(), Some(T::TypedAhead));
    }
}
