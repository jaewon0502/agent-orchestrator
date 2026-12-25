//! A sentence that the person began before the first page had its line (DESIGN.md §25.1, §26.8).
//! The line of a folder without a goal opens by itself once the engine answers, and never takes
//! the rest of a sentence whose beginning is gone.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::Event;
use orch_contract::{ActionKind, ActionParams};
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

/// Let the page stand still. What the engine says of the folder comes a little later and changes
/// it, and an Enter at that moment sends nothing.
fn stands(r: &mut Rig) {
    r.until_shown("~/work/demo");
    r.settle();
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
        stands(&mut r);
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

fn pastes(r: &mut Rig, text: &str) {
    assert!(!r.screen.handle(Event::Paste(text.into()), r.now));
}

/// Write the whole sentence again and send it.
fn again(r: &mut Rig, whole: &str) {
    assert!(r.screen.cursor().is_some(), "{}", r.draw());
    types(r, whole);
    stands(r);
    r.enter();
    r.until("the goal", |r| !r.sent().is_empty());
    r.idle();
    assert_eq!(goals(r), [whole]);
}

#[test]
fn what_follows_a_paste_before_the_line_is_not_sent_without_it() {
    // The engine answers at once, or long after the paste.
    for waited in [0, 5_000] {
        let mut r = opening();
        pastes(&mut r, "검");
        let told = r.screen.notice();
        r.now += Duration::from_millis(waited);
        connect(&mut r);
        types(&mut r, "색을 붙여 줘");
        r.now += Duration::from_millis(800);
        r.enter();
        r.idle();
        assert_eq!(goals(&r), [""; 0], "{waited}");
        assert_eq!(told, Some(T::PasteDropped));
        assert_eq!(r.screen.notice(), Some(T::TypedAhead));
        again(&mut r, "검색을 붙여 줘");
    }
}

#[test]
fn a_whole_paste_before_the_line_is_told_and_its_enter_does_nothing() {
    for before in [true, false] {
        let mut r = opening();
        pastes(&mut r, "검색을 붙여 줘");
        if before {
            r.enter();
        }
        connect(&mut r);
        let told = if before {
            T::TypedAhead
        } else {
            T::PasteDropped
        };
        assert!(r.draw().contains(ko(told)), "{}", r.draw());
        if !before {
            r.now += Duration::from_millis(800);
            r.enter();
        }
        r.idle();
        assert_eq!(goals(&r), [""; 0]);
        again(&mut r, "검색을 붙여 줘");
    }
}

#[test]
fn what_follows_an_early_paste_approves_nothing() {
    for rest in ["", "색을 붙여 줘"] {
        let mut r = Rig::opening(&scenario("s4_one_way_review"), 26.0, OPERATE, false);
        r.size = (110, 60);
        pastes(&mut r, "검");
        connect(&mut r);
        types(&mut r, rest);
        r.now += Duration::from_millis(1_600);
        r.draw();
        if rest.is_empty() {
            r.now += Duration::from_secs(60);
        }
        r.enter();
        r.idle();
        assert!(r.none_sent(), "{rest:?}: {:?}", r.kinds());
        // One that is meant still does.
        r.enter();
        r.until("the approval", |r| !r.sent().is_empty());
        assert_eq!(r.kinds(), [ActionKind::OneWayApprove]);
    }
}

#[test]
fn a_letter_long_after_an_early_paste_leaves_the_enter_of_the_paste() {
    // The person reads what was pasted, goes on typing, and only then the engine answers.
    for (waited, after) in [(1_600, "색"), (60_000, "색"), (1_600, "색을 붙여 줘")] {
        let mut r = Rig::opening(&scenario("s4_one_way_review"), 26.0, OPERATE, false);
        r.size = (110, 60);
        pastes(&mut r, "검");
        r.now += Duration::from_millis(waited);
        begins(&mut r, after);
        assert_eq!(r.screen.notice(), Some(T::TypedAhead));
        connect(&mut r);
        r.now += Duration::from_millis(1_600);
        r.draw();
        r.enter();
        r.idle();
        assert!(r.none_sent(), "{waited} {after:?}: {:?}", r.kinds());
        // One that is meant still does.
        r.enter();
        r.until("the approval", |r| !r.sent().is_empty());
        r.idle();
        assert_eq!(r.kinds(), [ActionKind::OneWayApprove]);
    }
}

#[test]
fn an_early_letter_without_a_pasted_text_keeps_no_late_enter() {
    // A paste of nothing but a color code leaves no text either.
    for paste in ["", "\u{1b}[31m"] {
        let mut r = Rig::opening(&scenario("s4_one_way_review"), 26.0, OPERATE, false);
        r.size = (110, 60);
        pastes(&mut r, paste);
        r.now += Duration::from_millis(1_600);
        begins(&mut r, "색");
        connect(&mut r);
        r.now += Duration::from_millis(1_600);
        r.draw();
        r.enter();
        r.until("the approval", |r| !r.sent().is_empty());
        r.idle();
        assert_eq!(r.kinds(), [ActionKind::OneWayApprove], "{paste:?}");
    }

    // Who may only read sends nothing at all.
    let mut r = Rig::opening(&scenario("s4_one_way_review"), 26.0, READ_ONLY, false);
    r.size = (110, 60);
    pastes(&mut r, "검");
    r.now += Duration::from_millis(1_600);
    begins(&mut r, "색");
    connect(&mut r);
    r.now += Duration::from_millis(1_600);
    r.draw();
    r.enter();
    r.enter();
    r.idle();
    assert!(r.none_sent(), "{:?}", r.kinds());
}

#[test]
fn a_letter_long_after_an_early_paste_keeps_the_line_for_the_whole_sentence() {
    let mut r = opening();
    pastes(&mut r, "검");
    r.now += Duration::from_millis(1_600);
    begins(&mut r, "색");
    connect(&mut r);
    types(&mut r, "을 붙여 줘");
    r.now += Duration::from_millis(800);
    r.enter();
    r.idle();
    assert_eq!(goals(&r), [""; 0]);
    again(&mut r, "검색을 붙여 줘");
}

#[test]
fn an_early_paste_leaves_the_other_keys_alone() {
    let settings = |r: &mut Rig| r.draw().contains(ko(T::Settings));
    // After a pause the keys of the home are keys again, with or without an engine.
    let mut r = opening();
    pastes(&mut r, "검");
    r.now += Duration::from_millis(1_600);
    r.key('o');
    assert!(settings(&mut r));

    // Who may only read has no line that a sentence could be cut on.
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    let mut r = Rig::opening(&data, 0.0, READ_ONLY, false);
    pastes(&mut r, "검");
    connect(&mut r);
    r.key('o');
    assert!(settings(&mut r) && r.screen.cursor().is_none());

    let mut r = opening();
    pastes(&mut r, "검");
    connect(&mut r);
    r.key('!');
    r.until("the stop", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::Stop]);

    // Once the line is there it takes the paste.
    let mut r = opening();
    connect(&mut r);
    pastes(&mut r, "검색을 붙여 줘");
    stands(&mut r);
    r.enter();
    r.until("the goal", |r| !r.sent().is_empty());
    assert_eq!(goals(&r), ["검색을 붙여 줘"]);
}
