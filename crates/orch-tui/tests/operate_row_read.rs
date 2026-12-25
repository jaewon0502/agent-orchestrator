//! A change goes in only once the person had all of its row on the screen (DESIGN.md §25.5,
//! §26.4), the question names what it is about, and a dropped paste keeps its Enter.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{Event, KeyCode};
use orch_contract::{ActionKind, ActionParams as P};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, thread, time::Duration};

const SMALL: (u16, u16) = (48, 15);
const REVIEW: &str = "one_way_review:C00016";

fn flag(kind: &str, paths: &[String]) -> Value {
    let text =
        |end: &str| json!({"key": format!("one_way.{kind}.{end}"), "args": {}, "text_args": {}});
    json!({"kind": kind, "paths": paths, "why": text("why"), "undo": text("undo"), "judge_note": null})
}

fn review(data: &mut Value) -> &mut Value {
    let script = data["script"].as_array_mut().unwrap();
    let mut events = script.iter_mut().map(|s| &mut s["event"]);
    let asked = events.find(|e| e["item"]["item_id"] == REVIEW);
    &mut asked.unwrap()["item"]
}

/// The scenario with a second flag of twelve files before the first one.
fn long() -> Value {
    let mut data = scenario("s4_one_way_review");
    let paths: Vec<_> = (0..12)
        .map(|i| format!("src/api/v1/some/long/path/route_{i}.py"))
        .collect();
    let flags = review(&mut data)["one_way"].as_array_mut().unwrap();
    flags.insert(0, flag("public_api", &paths));
    data
}

fn page(data: &Value, size: (u16, u16)) -> Rig {
    let mut r = Rig::start(data, 26.0, OPERATE);
    r.size = size;
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r.settle();
    r
}

/// Press Enter until one request is sent, and nothing before that. Returns what was on the
/// screen at each press. The engine takes the request only once the presses are over: the
/// screen is busy before the request is there.
fn enter_until_sent(r: &mut Rig) -> Vec<String> {
    r.wire.hold_answer.store(true, SeqCst);
    let mut seen = Vec::new();
    loop {
        assert!(r.none_sent(), "sent without Enter: {:?}", r.kinds());
        assert!(seen.len() < 12, "never sent:\n{}", r.draw());
        seen.push(r.draw());
        r.enter();
        if r.screen.busy() {
            break;
        }
        assert_eq!(r.screen.notice(), Some(T::RowUnread), "{}", r.draw());
        r.settle();
    }
    assert_eq!(r.kinds(), [], "the engine has nothing yet");
    r.wire.hold_answer.store(false, SeqCst);
    r.idle();
    assert_eq!(r.sent().len(), 1, "{:?}", r.kinds());
    seen
}

/// The lines of the selected row, up to its last key.
fn row(shown: &str) -> Vec<&str> {
    let from = shown.lines().skip_while(|l| !l.contains('▸'));
    let mut row: Vec<_> = from.collect();
    let end = row.iter().position(|l| l.contains("d  "));
    row.truncate(end.expect("the last key") + 1);
    row
}

#[test]
fn enter_lets_a_change_in_only_after_all_of_its_row_was_shown() {
    for locale in ["ko", "en"] {
        for data in [scenario("s4_one_way_review"), long()] {
            for size in [SMALL, (80, 24), (110, 60)] {
                let mut data = data.clone();
                data["snapshot"]["modes"]["locale"] = json!(locale);
                let whole = page(&data, (200, 80)).draw();
                let tall = page(&data, (size.0, 200)).draw();
                let mut r = page(&data, size);
                let seen = enter_until_sent(&mut r).concat();
                assert_eq!(r.kinds(), [ActionKind::OneWayApprove]);
                for part in ["0004_add_due_date.sql", "d  "] {
                    assert!(
                        whole.contains(part) && seen.contains(part),
                        "{part}:\n{seen}"
                    );
                }
                for line in row(&tall) {
                    assert!(seen.contains(line), "{line}:\n{seen}");
                }
                if whole.contains("route_11.py") {
                    assert!(seen.contains("route_0.py") && seen.contains("route_11.py"));
                }
            }
        }
    }
}

#[test]
fn a_row_that_fits_takes_one_enter() {
    let mut r = page(&scenario("s4_one_way_review"), (80, 24));
    assert_eq!(enter_until_sent(&mut r).len(), 1);
}

#[test]
fn reading_on_by_hand_counts_and_x_and_d_need_no_reading() {
    let mut r = page(&long(), (50, 24));
    for key in [
        KeyCode::PageDown,
        KeyCode::PageDown,
        KeyCode::PageUp,
        KeyCode::PageUp,
    ] {
        r.press(key);
        r.settle();
    }
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::OneWayApprove]);
    let mut r = page(&long(), SMALL);
    r.key('x');
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::OneWayHold]);
    let mut r = page(&long(), SMALL);
    r.key('d');
    r.until_shown(ko(T::DiffTitle));
    assert!(r.none_sent());
}

#[test]
fn fast_presses_do_not_read_for_the_person() {
    let mut r = page(&long(), SMALL);
    let first = r.draw();
    r.enter();
    let second = r.draw();
    assert_ne!(first, second);
    for _ in 0..20 {
        r.now += Duration::from_millis(100);
        r.enter();
        r.draw();
    }
    assert!(r.none_sent());
}

#[test]
fn a_change_below_the_window_has_to_be_read_again() {
    let mut data = scenario("s4_one_way_review");
    let mut item = review(&mut data).clone();
    item["version"] = json!(2);
    let more = flag("destructive_data", &["scripts/drop_all.sql".into()]);
    item["one_way"].as_array_mut().unwrap().push(more);
    let event = json!({"after_s": 30.0, "event": {"kind": "todo_upsert", "item": item}});
    data["script"].as_array_mut().unwrap().push(event);
    let mut r = page(&data, SMALL);
    // The first version was read to its end.
    while !r.draw().contains("d  ") {
        r.enter();
        r.settle();
        assert!(r.none_sent());
    }
    r.advance(5.0);
    for _ in 0..60 {
        r.draw();
        thread::sleep(Duration::from_millis(5));
    }
    r.settle();
    let seen = enter_until_sent(&mut r).concat();
    assert!(seen.contains("drop_all.sql"), "{seen}");
    assert_eq!(r.sent()[0].expect.item_version, Some(2));
}

#[test]
fn another_width_folds_the_row_again_and_starts_over() {
    let mut r = page(&long(), (110, 60));
    r.size = SMALL;
    r.settle();
    r.settle();
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::RowUnread));
    assert!(r.none_sent());
}

#[test]
fn a_package_is_let_in_only_after_its_reason_was_shown() {
    let mut data = scenario("package_request_review");
    let words = "why ".repeat(120) + "LAST";
    for step in data["script"].as_array_mut().unwrap() {
        if let Some(reason) = step.pointer_mut("/event/item/package/reason/text") {
            *reason = json!(words);
        }
    }
    let mut r = Rig::start(&data, 10.0, OPERATE);
    r.size = SMALL;
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r.settle();
    let seen = enter_until_sent(&mut r);
    assert!(seen.concat().contains("LAST"), "{}", seen.join("\n=====\n"));
    assert!(matches!(r.sent()[0].params, P::PackageDecide { .. }));
}

#[test]
fn the_question_names_the_change_it_is_about() {
    for (locale, size) in [("ko", SMALL), ("en", SMALL), ("ko", (100, 40))] {
        let mut data = scenario("s4_one_way_review");
        data["snapshot"]["modes"]["locale"] = json!(locale);
        let mut r = page(&data, (110, 60));
        r.press(KeyCode::Down);
        r.settle();
        r.key('x');
        r.idle();
        let held = |r: &mut Rig| {
            r.draw()
                .lines()
                .any(|l| l.contains('▸') && l.contains("C00017"))
        };
        while !held(&mut r) {
            r.press(KeyCode::Down);
            r.settle();
        }
        r.size = size;
        r.settle();
        r.wire.hold_answer.store(true, SeqCst);
        // The row says why and how to undo, so a small window takes more than one.
        for _ in 0..12 {
            if r.screen.busy() {
                break;
            }
            r.enter();
            r.settle();
        }
        assert!(r.screen.busy(), "never sent:\n{}", r.draw());
        // Another row is selected when the question comes.
        r.press(KeyCode::Up);
        r.press(KeyCode::Up);
        r.settle();
        r.wire.hold_answer.store(false, SeqCst);
        r.until("question", |r| !r.screen.busy());
        let shown = r.draw();
        let boxed = shown.split('┌').nth(1).unwrap().split('└').next().unwrap();
        assert!(
            boxed.contains("C00017") && !boxed.contains("C00016"),
            "{shown}"
        );
        assert!(boxed.contains("Enter") && boxed.contains("Esc"), "{shown}");
        r.settle();
        r.enter();
        r.idle();
        assert_eq!(r.kinds().last(), Some(&ActionKind::Confirm));
    }
}

fn paste(r: &mut Rig, text: &str) {
    assert!(!r.screen.handle(Event::Paste(text.into()), r.now));
}

#[test]
fn a_paste_without_a_line_is_told_and_keeps_its_enter() {
    for text in ["keep it", "keep\nit\n"] {
        for wait in [100, 800, 5000] {
            let mut r = page(&scenario("s4_one_way_review"), (110, 60));
            paste(&mut r, text);
            assert_eq!(r.screen.notice(), Some(T::PasteDropped));
            r.now += Duration::from_millis(wait);
            r.draw();
            r.enter();
            assert!(r.none_sent(), "{text:?} {wait}");
            r.settle();
            // The next one is the person's own.
            r.enter();
            r.idle();
            assert_eq!(r.kinds(), [ActionKind::OneWayApprove]);
        }
    }
}

#[test]
fn a_paste_over_a_question_does_not_answer_it() {
    let mut r = page(&scenario("s4_one_way_review"), (110, 60));
    r.press(KeyCode::Down);
    r.settle();
    r.key('x');
    r.idle();
    while !r
        .draw()
        .lines()
        .any(|l| l.contains('▸') && l.contains("C00017"))
    {
        r.press(KeyCode::Down);
        r.settle();
    }
    r.enter();
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    paste(&mut r, "keep it");
    assert_eq!(r.screen.notice(), Some(T::PasteDropped));
    r.settle();
    let before = r.sent().len();
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::PasteDropped));
    r.settle();
    assert_eq!(r.sent().len(), before);
    r.enter();
    r.idle();
    assert_eq!(r.kinds().last(), Some(&ActionKind::Confirm));
}

#[test]
fn an_empty_paste_changes_nothing() {
    let mut r = page(&scenario("s4_one_way_review"), (110, 60));
    paste(&mut r, "\x1b[31m");
    assert_eq!(r.screen.notice(), None);
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::OneWayApprove]);
}

#[test]
fn a_change_that_cannot_be_described_is_not_let_in() {
    for size in [SMALL, (80, 24), (110, 60)] {
        let mut data = scenario("s4_one_way_review");
        review(&mut data)["one_way"] = json!([]);
        let mut r = page(&data, size);
        let shown: String = r.draw().split_whitespace().collect();
        let said: String = ko(T::OneWayUnread).split_whitespace().collect();
        if size != SMALL {
            assert!(shown.contains(&said), "{shown}");
        }
        for _ in 0..12 {
            r.enter();
            r.settle();
        }
        assert!(r.none_sent(), "{:?}", r.kinds());
        // It can still be put aside.
        r.key('x');
        r.idle();
        assert_eq!(r.kinds(), [ActionKind::OneWayHold]);
    }
}
