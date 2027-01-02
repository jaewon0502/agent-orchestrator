//! The raw log is read further up when the connection is lost and comes back (DESIGN.md §26.3):
//! the line that was read stays, and no other log stands in its place.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::time::Duration;

const LINES: usize = 40;

/// The two ways to a raw log.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// `r` in the work of a card.
    Card,
    /// Enter on a row of the log of events.
    Event,
}
const WAYS: [Way; 2] = [Way::Card, Way::Event];

fn answer(r: &Rig, name: &str, value: Value) {
    r.wire.answers.lock().unwrap().insert(name.into(), value);
}

/// What the engine has of the log now: this page, and how many there are.
fn log(r: &Rig, name: &str, page: i64, pages: i64, lines: usize) {
    let line = |n| {
        json!({"text": format!("{name}-{page}-{n}."), "origin": "worker", "tainted": true,
            "truncated": false})
    };
    let lines: Vec<Value> = (0..lines).map(line).collect();
    let value = json!({"attempt_id": "A31", "page": page, "pages": pages, "lines": lines});
    answer(r, "raw_log", value);
    let mut peek = scenario("peek_testing")["queries"]["peek"].clone();
    peek["raw_pages"] = json!(pages);
    answer(r, "peek", peek);
}

fn until(r: &mut Rig, what: &str, done: impl Fn(&str) -> bool) {
    let end = std::time::Instant::now() + LIMIT;
    loop {
        let shown = r.draw();
        if done(&shown) {
            return;
        }
        assert!(std::time::Instant::now() < end, "no {what}:\n{shown}");
        r.now += Duration::from_millis(100);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn shows(r: &mut Rig, text: &str) {
    until(r, text, |shown| shown.contains(text));
}

fn count(r: &Rig, name: &str) -> usize {
    let lookups = r.wire.lookups.lock().unwrap();
    lookups.iter().filter(|l| *l == name).count()
}

/// Some seconds go by, with every reading that is due in them.
fn seconds_pass(r: &mut Rig) {
    for _ in 0..4 {
        r.settle();
        std::thread::sleep(Duration::from_millis(60));
    }
    r.draw();
}

/// The log lines in the window.
fn body(r: &mut Rig) -> Vec<String> {
    let shown = r.draw();
    let lines = shown.lines().map(str::trim);
    let is_log = |l: &&str| l.ends_with('.') && l.matches('-').count() == 2;
    lines.filter(is_log).map(str::to_owned).collect()
}

/// This page of three of the log, opened this way.
fn open(data: &Value, way: Way, page: i64) -> Rig {
    let mut r = Rig::home(data);
    r.size = (100, 18);
    match way {
        Way::Card => {
            log(&r, "line", 2, 3, LINES);
            r.press(KeyCode::Tab);
            while !r.draw().contains("C00012▸") {
                r.press(KeyCode::Down);
            }
            r.enter();
            shows(&mut r, "npx vitest run");
            r.key('r');
        }
        Way::Event => {
            let row = json!({"n": 1, "at": 1.0, "kind": "attempt_finished", "level": "info",
                "targets": [{"kind": "A", "id": "A31"}], "text": {"text": "exit 1",
                "origin": "engine", "tainted": false, "truncated": false}});
            answer(&r, "events", json!({"rows": [row], "before": null}));
            log(&r, "line", 0, 3, 1);
            r.key('e');
            shows(&mut r, "exit 1");
            r.settle();
            r.enter();
            shows(&mut r, "line-0-0.");
            log(&r, "line", 2, 3, LINES);
        }
    }
    shows(&mut r, "line-2-39.");
    for at in (page..2).rev() {
        log(&r, "line", at, 3, LINES);
        r.press(KeyCode::Left);
        shows(&mut r, &format!("line-{at}-39."));
        shows(&mut r, &format!("{}/3", at + 1));
    }
    r.settle();
    r
}

/// Read up, so that a line in the middle of the page is the first one in the window.
fn read_up(r: &mut Rig) -> Vec<String> {
    r.press(KeyCode::End);
    r.draw();
    for _ in 0..15 {
        r.press(KeyCode::Up);
        r.draw();
    }
    let lines = body(r);
    assert!(lines.len() > 5, "{}", r.draw());
    let first = &lines[0];
    assert!(!first.ends_with("-0.") && !lines.iter().any(|l| l.ends_with("-39.")));
    lines
}

fn still() -> Value {
    let mut data = scenario("peek_testing");
    data["script"] = json!([]);
    data
}

fn lose_and_return(r: &mut Rig) {
    r.lose();
    assert!(body(r).is_empty(), "nothing of a lost connection stays");
    r.reconnect();
    until(r, "log", |shown| shown.contains("line-"));
    seconds_pass(r);
}

#[test]
fn the_line_that_was_read_is_there_after_the_connection_came_back() {
    let mut wrong = Vec::new();
    for way in WAYS {
        for page in 0..3 {
            let mut r = open(&still(), way, page);
            let before = read_up(&mut r);
            for time in 1..3 {
                lose_and_return(&mut r);
                let after = body(&mut r);
                if after != before {
                    wrong.push(format!(
                        "{way:?} page {page} loss {time}: {} -> {:?}",
                        before[0],
                        after.first()
                    ));
                    break;
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn what_came_in_meanwhile_stands_below_the_line_that_was_read() {
    let mut wrong = Vec::new();
    for way in WAYS {
        for pages in [3, 4] {
            let mut r = open(&still(), way, 2);
            let before = read_up(&mut r);
            r.lose();
            log(&r, "line", 2, pages, LINES + 25);
            r.reconnect();
            until(&mut r, "log", |shown| shown.contains("line-"));
            seconds_pass(&mut r);
            let shown = r.draw();
            let after = body(&mut r);
            let told = match way {
                Way::Card => ko_with(T::PeekFresh, &[("n", "25")]),
                Way::Event => ko(T::MoreBelow).to_owned(),
            };
            if after != before || !shown.contains(&told) || !shown.contains(&format!("3/{pages}")) {
                wrong.push(format!(
                    "{way:?} {pages} pages, before {}:\n{shown}",
                    before[0]
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_newest_line_is_followed_again_after_the_connection_came_back() {
    let mut r = open(&still(), Way::Card, 2);
    r.press(KeyCode::End);
    r.settle();
    r.lose();
    log(&r, "line", 2, 3, LINES + 5);
    r.reconnect();
    shows(&mut r, "line-2-44.");
    log(&r, "line", 2, 3, LINES + 9);
    shows(&mut r, "line-2-48.");

    // Who read further up goes on from there, and End follows again.
    read_up(&mut r);
    lose_and_return(&mut r);
    assert!(!r.draw().contains("line-2-48."), "{}", r.draw());
    r.press(KeyCode::End);
    shows(&mut r, "line-2-48.");
    log(&r, "line", 2, 3, LINES + 12);
    shows(&mut r, "line-2-51.");

    // The log filled its page meanwhile, and the next one is the newest.
    r.lose();
    log(&r, "line", 3, 4, 4);
    r.reconnect();
    shows(&mut r, "line-3-3.");
    assert!(r.draw().contains("4/4"), "{}", r.draw());
}

#[test]
fn another_attempt_of_the_card_does_not_take_the_place_of_the_log() {
    let mut data = scenario("peek_testing");
    let cards = data["snapshot"]["cards"].as_array().unwrap();
    let mut card = cards
        .iter()
        .find(|c| c["card_id"] == "C00012")
        .unwrap()
        .clone();
    card["attempt_id"] = json!("A32");
    data["script"] = json!([{"after_s": 5, "event": {"kind": "card_upsert", "card": card}}]);
    for way in WAYS {
        let mut r = open(&data, way, 2);
        let before = read_up(&mut r);
        r.lose();
        r.advance(5.0);
        if way == Way::Card {
            // A question about the old attempt would get the log of the new one.
            log(&r, "other", 2, 3, LINES);
        }
        r.reconnect();
        until(&mut r, "log", |shown| shown.contains("line-"));
        seconds_pass(&mut r);
        let shown = r.draw();
        assert!(
            !shown.contains("other-") && shown.contains("A31"),
            "{shown}"
        );
        assert_eq!(body(&mut r), before, "{way:?}\n{shown}");
        if way == Way::Card {
            // The change did arrive: the work that the log belongs to has ended.
            r.press(KeyCode::Esc);
            shows(&mut r, ko(T::PeekEnded));
        }
    }
}

#[test]
fn a_shorter_log_shows_no_line_that_it_does_not_have() {
    // The engine has fewer pages now, and refuses the one that was read.
    for way in WAYS {
        let mut r = open(&still(), way, 2);
        read_up(&mut r);
        r.lose();
        log(&r, "short", 0, 1, 3);
        *r.wire.slow.lock().unwrap() = Some("raw_log");
        r.reconnect();
        seconds_pass(&mut r);
        *r.wire.slow.lock().unwrap() = None;
        seconds_pass(&mut r);
        // What was read stays under its own name. Nothing of the other log stands there.
        let shown = r.draw();
        let lines = body(&mut r);
        assert!(
            !lines.is_empty() && shown.contains("3/3"),
            "{way:?}\n{shown}"
        );
        assert!(lines.iter().all(|l| l.starts_with("line-2-")), "{shown}");
    }
    // The page is there, with fewer lines.
    for way in WAYS {
        let mut r = open(&still(), way, 2);
        read_up(&mut r);
        r.lose();
        log(&r, "line", 2, 3, 6);
        r.reconnect();
        until(&mut r, "log", |shown| shown.contains("line-"));
        seconds_pass(&mut r);
        let lines = body(&mut r);
        assert_eq!(lines.len(), 6, "{way:?}\n{}", r.draw());
    }
}

#[test]
fn a_new_engine_process_reads_the_same_log_at_the_same_line() {
    for way in WAYS {
        let mut r = open(&still(), way, 2);
        let before = read_up(&mut r);
        r.lose();
        let mut next = still();
        next["snapshot"]["run_id"] = json!("R-next-run");
        *r.mock.lock().unwrap() = orch_mock::MockEngine::from_json(&next.to_string()).unwrap();
        let asked = count(&r, "raw_log");
        r.reconnect();
        until(&mut r, "log", |shown| shown.contains("line-"));
        seconds_pass(&mut r);
        assert!(count(&r, "raw_log") > asked, "{way:?}: it is read again");
        assert_eq!(body(&mut r), before, "{way:?}\n{}", r.draw());
    }
}

#[test]
fn another_width_meanwhile_keeps_the_first_line() {
    for way in WAYS {
        let mut r = open(&still(), way, 1);
        let before = read_up(&mut r);
        r.lose();
        r.size = (60, 24);
        r.reconnect();
        until(&mut r, "log", |shown| shown.contains("line-"));
        seconds_pass(&mut r);
        let after = body(&mut r);
        assert_eq!(after[0], before[0], "{way:?} {after:?}");
    }
}

/// The steps of Live Peek grow in the same way.
#[test]
fn the_step_that_was_read_is_there_after_the_connection_came_back() {
    let mut r = open(&still(), Way::Card, 2);
    r.press(KeyCode::Esc);
    r.press(KeyCode::Esc);
    let mut peek = scenario("peek_testing")["queries"]["peek"].clone();
    let one = peek["entries"][0].clone();
    let step = |n: usize| {
        let mut entry = one.clone();
        entry["index"] = json!(n);
        entry["summary"]["text"] = json!(format!("step-0-{n}."));
        entry
    };
    peek["entries"] = (0..LINES).map(step).collect();
    peek["next_index"] = json!(LINES);
    answer(&r, "peek", peek);
    r.settle();
    r.enter();
    shows(&mut r, "step-0-39.");
    let first = |r: &mut Rig| {
        let shown = r.draw();
        let found = shown.lines().find(|l| l.contains("step-0-"));
        let name = found.and_then(|l| l.split_whitespace().find(|w| w.starts_with("step-")));
        name.unwrap_or_default().to_owned()
    };
    for _ in 0..8 {
        r.press(KeyCode::Up);
        r.draw();
    }
    let before = first(&mut r);
    assert!(!["", "step-0-0."].contains(&&*before), "{}", r.draw());
    r.lose();
    r.reconnect();
    shows(&mut r, "step-0-");
    seconds_pass(&mut r);
    assert_eq!(first(&mut r), before, "{}", r.draw());
}

/// The goal and the card below the log go on, with the connection or without it.
#[test]
fn a_change_of_the_page_below_does_not_move_the_log() {
    let mut data = scenario("peek_testing");
    let mut goal = data["snapshot"]["goals"][0].clone();
    goal["title"]["text"] = json!("another name");
    let cards = data["snapshot"]["cards"].as_array().unwrap();
    let mut card = cards
        .iter()
        .find(|c| c["card_id"] == "C00012")
        .unwrap()
        .clone();
    card["title"]["text"] = json!("another title");
    card["lineage_name"]["text"] = json!("another title");
    data["script"] = json!([
        {"after_s": 5, "event": {"kind": "goal_upsert", "goal": goal}},
        {"after_s": 5, "event": {"kind": "card_upsert", "card": card}},
    ]);
    for way in WAYS {
        for lost in [true, false] {
            let mut r = open(&data, way, 2);
            let before = read_up(&mut r);
            if lost {
                r.lose();
            }
            r.advance(5.0);
            if lost {
                r.reconnect();
            }
            until(&mut r, "log", |shown| shown.contains("line-"));
            seconds_pass(&mut r);
            assert_eq!(body(&mut r), before, "{way:?} {lost}\n{}", r.draw());
            r.press(KeyCode::Esc);
            r.press(KeyCode::Esc);
            r.refresh();
            shows(&mut r, "another title");
        }
    }
}

/// The place belongs to the log. The pages below it stand where they were left.
#[test]
fn the_page_below_is_at_its_top_after_the_log_was_closed() {
    for way in WAYS {
        let mut r = Rig::home(&still());
        r.size = (100, 18);
        if way == Way::Card {
            r.press(KeyCode::Tab);
            while !r.draw().contains("C00012▸") {
                r.press(KeyCode::Down);
            }
        }
        let rows = |r: &mut Rig| -> Vec<String> {
            let shown = r.draw();
            shown.lines().take(6).map(str::to_owned).collect()
        };
        let home = rows(&mut r);
        let mut r = open(&still(), way, 2);
        read_up(&mut r);
        lose_and_return(&mut r);
        r.press(KeyCode::Esc);
        let under = match way {
            Way::Card => "npx vitest run",
            Way::Event => "exit 1",
        };
        shows(&mut r, under);
        r.press(KeyCode::Esc);
        r.draw();
        assert_eq!(rows(&mut r), home, "{way:?}\n{}", r.draw());
    }
}
