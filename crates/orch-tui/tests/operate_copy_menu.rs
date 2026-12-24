//! The copy menu of screen 5: a digit copies only a command that is on the screen and has been
//! there to read (DESIGN.md §25.6).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_mock::MockEngine;
use orch_tui::{i18n::ScreenText as T, interaction::terminal::CopyRoute};
use rig::*;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// The script of `s5_undo` ends with the briefing before this time.
const FINISHED: f64 = 35.0;

/// The finished goal, of which another card merges later. The screen then reads its briefing
/// again.
fn merges_later() -> Value {
    let mut data = scenario("s5_undo");
    let script = data["script"].as_array_mut().unwrap();
    let mut merged = script[0].clone();
    assert_eq!(merged["event"]["card"]["state"], "merged");
    merged["event"]["card"]["card_id"] = json!("C00030");
    merged["after_s"] = json!(FINISHED + 5.0);
    script.push(merged);
    data
}

/// The same engine from now on, with another answer to the query for the briefing.
fn answer_next(r: &Rig, data: &Value, briefing: Value) {
    let mut data = data.clone();
    data["queries"]["briefing"] = briefing;
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(FINISHED + 10.0).unwrap();
    *r.mock.lock().unwrap() = mock;
}

fn opened(data: &Value, key: char, menu: T) -> Rig {
    let mut r = Rig::start(data, FINISHED, OPERATE);
    r.size = (110, 80);
    r.key('g');
    r.until_shown(ko(T::Results));
    r.settle();
    r.key(key);
    r.until_shown(ko(menu));
    r.settle();
    r
}

fn keep_copies(r: &mut Rig) -> Arc<Mutex<Vec<String>>> {
    let copied = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&copied);
    r.screen.set_copier(move |text| {
        sink.lock().unwrap().push(text.to_owned());
        CopyRoute::Osc52
    });
    copied
}

#[test]
fn a_digit_does_not_copy_a_command_that_has_just_taken_its_place() {
    let data = merges_later();
    let mut r = opened(&data, '5', T::PickCopy);
    let copied = keep_copies(&mut r);
    let old = data["queries"]["briefing"]["outputs"][0]["run"]["display"].clone();
    assert!(r.draw().contains(&format!("1  {}", old.as_str().unwrap())));

    let mut next = data["queries"]["briefing"].clone();
    next["outputs"][0]["run"]["display"] = json!("rm -r build");
    answer_next(&r, &data, next);
    r.until_shown("1  rm -r build");
    r.key('1');
    assert!(copied.lock().unwrap().is_empty(), "copied {copied:?}");
    assert_eq!(r.screen.notice(), Some(T::Changed));

    // It has been there to read.
    r.settle();
    r.key('1');
    assert_eq!(*copied.lock().unwrap(), ["rm -r build"]);
    assert!(r.none_sent());
}

#[test]
fn a_window_too_small_for_the_menu_copies_nothing() {
    let mut r = opened(&scenario("s5_undo"), '5', T::PickCopy);
    let copied = keep_copies(&mut r);
    r.size = (48, 12);
    r.settle();
    assert!(!r.draw().contains(ko(T::PickCopy)));
    r.key('1');
    assert!(copied.lock().unwrap().is_empty(), "copied {copied:?}");

    // Drawn again, and read, it can be copied.
    r.size = (110, 80);
    r.settle();
    r.key('1');
    assert_eq!(copied.lock().unwrap().len(), 1);
    assert!(r.none_sent());
}

/// Enough commands that a small window cannot show them all.
fn commands(names: [&str; 9]) -> Value {
    let one = |name: &str| {
        let display =
            format!("{name} --with a list of options that takes two rows of sixty --and more");
        json!({"kind": "cli", "example_stdin": null, "expect": null,
            "run": {"argv": ["x"], "cwd": ".", "env": [], "timeout_s": 60, "display": display}})
    };
    names.map(one).into_iter().collect()
}

const OLD: [&str; 9] = ["a1", "a2", "a3", "a4", "a5", "a6", "a7", "a8", "a9"];
const NEW: [&str; 9] = ["b1", "b2", "b3", "b4", "b5", "b6", "b7", "b8", "b9"];
const SMALL: [(u16, u16); 2] = [(48, 15), (60, 20)];

fn long_menu(size: (u16, u16)) -> (Rig, Value, Arc<Mutex<Vec<String>>>) {
    let mut data = merges_later();
    data["queries"]["briefing"]["outputs"] = commands(OLD);
    let mut r = opened(&data, '5', T::PickCopy);
    let copied = keep_copies(&mut r);
    r.size = size;
    r.settle();
    (r, data, copied)
}

/// The commands whose whole text is on the screen, by their number.
fn in_view(shown: &str, names: [&str; 9]) -> Vec<usize> {
    let flat: String = shown.split_whitespace().collect();
    let whole = |n: &usize| {
        let name = names[n - 1];
        flat.contains(&format!(
            "{n}{name}--withalistofoptionsthattakestworowsofsixty--andmore"
        ))
    };
    (1..=9).filter(whole).collect()
}

/// A number whose command is out of view copies nothing: it shows the command, and copies it
/// once that could be read. One in view is copied at once.
#[test]
fn a_number_out_of_view_shows_its_command_before_it_copies() {
    for size in SMALL {
        for place in [None, Some(KeyCode::PageDown), Some(KeyCode::End)] {
            for n in 1..=9 {
                let (mut r, _, copied) = long_menu(size);
                place.into_iter().for_each(|key| r.press(key));
                r.settle();
                let digit = char::from_digit(n as u32, 10).unwrap();
                let seen = in_view(&r.draw(), OLD).contains(&n);
                r.key(digit);
                let at = format!("{size:?} {place:?} {n}");
                assert_eq!(copied.lock().unwrap().len(), usize::from(seen), "{at}");
                if !seen {
                    assert_eq!(r.screen.notice(), Some(T::RowHidden), "{at}");
                    // It has just come into view.
                    r.draw();
                    r.key(digit);
                    assert!(copied.lock().unwrap().is_empty(), "{at}");
                    r.settle();
                    let shown = r.draw();
                    assert!(in_view(&shown, OLD).contains(&n), "{at}\n{shown}");
                    r.key(digit);
                }
                let copied = copied.lock().unwrap();
                assert_eq!(copied.len(), 1, "{at}");
                assert!(copied[0].starts_with(OLD[n - 1]), "{at} {copied:?}");
                assert!(r.none_sent());
            }
        }
    }
}

/// The page goes back to its top when the list is read again. The person read the ninth command
/// at the end; the one that took its place is out of view, however long they wait.
#[test]
fn a_command_that_changed_out_of_view_is_not_copied_unseen() {
    for size in SMALL {
        for place in [KeyCode::End, KeyCode::PageUp] {
            let (mut r, data, copied) = long_menu(size);
            r.press(place);
            r.settle();
            let mut next = data["queries"]["briefing"].clone();
            next["outputs"] = commands(NEW);
            answer_next(&r, &data, next);
            r.until_shown("1  b1");
            r.settle();
            assert!(!r.draw().contains("b9"));
            r.key('9');
            assert!(copied.lock().unwrap().is_empty(), "{size:?} {copied:?}");
            r.settle();
            assert!(r.draw().contains("9  b9"));
            r.key('9');
            assert!(copied.lock().unwrap()[0].starts_with("b9"));
        }
    }
}

/// A smaller window hides what a larger one showed.
#[test]
fn a_command_that_a_smaller_window_hides_is_not_copied() {
    let (mut r, _, copied) = long_menu((100, 50));
    assert_eq!(in_view(&r.draw(), OLD).len(), 9);
    r.size = (48, 15);
    r.settle();
    r.key('9');
    assert!(copied.lock().unwrap().is_empty(), "{copied:?}");
    r.size = (100, 50);
    r.settle();
    r.key('9');
    assert_eq!(copied.lock().unwrap().len(), 1);
}

/// A command longer than the page can only be shown in parts. It is copied while it fills the
/// page, not while another one is next to a part of it.
#[test]
fn a_command_longer_than_the_page_can_still_be_copied() {
    let mut data = merges_later();
    data["queries"]["briefing"]["outputs"] = commands(OLD);
    let long = format!("a1 {}", "word ".repeat(120));
    let long = long.trim_end().to_owned();
    data["queries"]["briefing"]["outputs"][0]["run"]["display"] = json!(long);
    let mut r = opened(&data, '5', T::PickCopy);
    let copied = keep_copies(&mut r);
    r.size = (48, 15);
    r.settle();
    // Its first line is on the page, below the title of the menu.
    r.key('1');
    assert!(copied.lock().unwrap().is_empty());
    r.settle();
    r.key('1');
    assert_eq!(*copied.lock().unwrap(), [long]);
}

/// What the engine refused meanwhile is listed above the menu and moves its lines down.
#[test]
fn a_list_of_refusals_above_the_menu_does_not_shift_the_numbers() {
    let mut data = merges_later();
    data["queries"]["briefing"]["outputs"] = commands(OLD);
    let refused = scenario("s1_violations")["responses"][0]["response"].clone();
    data["responses"] = json!([{"match": {"action": "briefing_mark_read"}, "response": refused}]);
    let (mut seen, mut hidden) = (0, 0);
    for n in 1..=9 {
        let mut r = Rig::start(&data, FINISHED, OPERATE);
        r.size = (110, 80);
        r.key('g');
        r.until_shown(ko(T::Results));
        r.settle();
        // An answer is taken in with the next drawing, when the menu is already open.
        r.key('x');
        r.key('5');
        r.until("the refusal", |r| r.screen.notice() == Some(T::Rejected));
        let copied = keep_copies(&mut r);
        r.size = (60, 24);
        r.settle();
        let shown = r.draw();
        assert!(shown.contains(ko(T::Violations)), "{shown}");
        let whole = in_view(&shown, OLD).contains(&n);
        r.key(char::from_digit(n as u32, 10).unwrap());
        let count = copied.lock().unwrap().len();
        assert_eq!(count, usize::from(whole), "{n}\n{shown}");
        if whole { seen += 1 } else { hidden += 1 }
    }
    assert!(seen > 0 && hidden > 0, "{seen} {hidden}");
}

/// A larger window shows commands that were not there to read: the whole menu after a window
/// that was too small for it, or the entries that a smaller one had hidden.
#[test]
fn a_command_that_a_larger_window_shows_is_copied_only_once_it_could_be_read() {
    for (before, after, n) in [
        ((40, 10), (48, 15), 1),
        ((40, 10), (100, 50), 9),
        ((48, 15), (100, 50), 9),
        ((60, 20), (100, 50), 9),
    ] {
        let at = format!("{before:?} {after:?} {n}");
        let (mut r, _, copied) = long_menu(before);
        r.settle();
        assert!(!in_view(&r.draw(), OLD).contains(&n), "{at}");
        r.size = after;
        let shown = r.draw();
        assert!(in_view(&shown, OLD).contains(&n), "{at}\n{shown}");
        let digit = char::from_digit(n as u32, 10).unwrap();
        for wait in [0, 749] {
            r.now += Duration::from_millis(wait);
            r.key(digit);
            assert!(copied.lock().unwrap().is_empty(), "{at} {wait}: {copied:?}");
            assert_eq!(r.screen.notice(), Some(T::Changed), "{at} {wait}");
            let shown = r.draw();
            assert!(in_view(&shown, OLD).contains(&n), "{at}\n{shown}");
        }
        r.now += Duration::from_millis(1);
        r.key(digit);
        let copied = copied.lock().unwrap();
        assert_eq!(copied.len(), 1, "{at}");
        assert!(copied[0].starts_with(OLD[n - 1]), "{at} {copied:?}");
        assert!(r.none_sent());
    }
}
