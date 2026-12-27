//! What happened, behind `e`, and the log of an attempt that ended (DESIGN.md §26.3, §26.11).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use orch_contract::Locale;
use orch_tui::{i18n::ScreenText as T, interaction::terminal::CopyRoute};
use rig::*;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

fn row(n: i64, kind: &str, targets: &Value, text: &str) -> Value {
    json!({"n": n, "at": 1_765_400_000.0 + n as f64, "kind": kind, "level": "info",
        "targets": targets,
        "text": {"text": text, "origin": "engine", "tainted": false, "truncated": false}})
}

/// Two rows, the last one about an attempt that no card has any more.
fn log() -> Value {
    let card = json!([{"kind": "G", "id": "G1"}, {"kind": "C", "id": "C00013"}]);
    let ended = json!([{"kind": "C", "id": "C00013"}, {"kind": "A", "id": "A12"}]);
    json!({"rows": [row(7, "card_state", &card, "C00013: judging"),
        row(8, "attempt_finished", &ended, "exit 1")], "before": 7})
}

fn page_of_log(page: i64, line: &str) -> Value {
    json!({"attempt_id": "A12", "page": page, "pages": 2,
        "lines": [{"text": line, "origin": "worker", "tainted": true, "truncated": false}]})
}

fn answer(r: &Rig, name: &str, value: Value) {
    r.wire.answers.lock().unwrap().insert(name.into(), value);
}

/// A log of one page.
fn short_log(line: &str) -> Value {
    let mut log = page_of_log(0, line);
    log["pages"] = json!(1);
    log
}

fn picked(r: &mut Rig) -> String {
    let shown = r.draw();
    let line = shown.lines().find(|l| l.contains('▸'));
    line.unwrap_or_else(|| panic!("no row:\n{shown}")).into()
}

fn events(log: Value) -> Rig {
    let r = Rig::home(&scenario("home_card_stages"));
    answer(&r, "events", log);
    r
}

#[test]
fn e_shows_what_happened_with_the_newest_line_selected() {
    let mut r = events(log());
    r.key('ㄷ');
    r.until_shown(ko(T::EventAttemptFinished));
    let shown = r.draw();
    assert!(shown.contains(ko(T::EventsNewest)) && shown.contains("C00013: judging"));
    assert!(picked(&mut r).contains("exit 1"), "{shown}");

    // A new line is selected as long as the last one was.
    let mut more = log();
    let next = row(9, "place.blocked", &json!([]), "local: 6 GiB free");
    more["rows"].as_array_mut().unwrap().push(next);
    answer(&r, "events", more.clone());
    r.now += Duration::from_secs(3);
    r.until("the new line", |r| {
        r.wire
            .lookups
            .lock()
            .unwrap()
            .iter()
            .filter(|l| *l == "events")
            .count()
            > 1
    });
    r.until_shown("6 GiB");
    // A name this version does not know stays as it is.
    assert!(picked(&mut r).contains("place.blocked"));

    r.press(KeyCode::Up);
    let next = row(10, "merged", &json!([]), "3f2a1c9");
    more["rows"].as_array_mut().unwrap().push(next);
    answer(&r, "events", more);
    r.now += Duration::from_secs(3);
    r.until_shown("3f2a1c9");
    assert!(
        picked(&mut r).contains("exit 1"),
        "the person was reading it"
    );
    r.press(KeyCode::End);
    r.until_shown("3f2a1c9");
    assert!(picked(&mut r).contains("3f2a1c9"));
    assert!(r.none_sent());
}

#[test]
fn the_log_of_an_ended_attempt_opens_at_its_end() {
    let mut r = events(log());
    answer(&r, "raw_log", page_of_log(0, "first page"));
    r.key('e');
    r.until_shown("exit 1");
    r.settle();
    r.press(KeyCode::Up);
    r.settle();
    r.enter();
    r.settle();
    assert!(
        !r.wire
            .lookups
            .lock()
            .unwrap()
            .iter()
            .any(|l| l == "raw_log")
    );
    r.press(KeyCode::Down);
    r.settle();
    r.enter();
    r.until_shown("first page");
    // Two pages: the second one is asked for by itself.
    answer(&r, "raw_log", page_of_log(1, "the test failed"));
    r.until_shown("the test failed");
    let values = [("attempt", "A12"), ("page", "2"), ("pages", "2")];
    let title = ko_with(T::LogTitle, &values);
    assert!(r.draw().contains(&title), "{}", r.draw());
    answer(&r, "raw_log", page_of_log(0, "first page"));
    r.press(KeyCode::Left);
    r.until_shown("first page");
    // Esc leads back to the row it was opened from.
    r.press(KeyCode::Esc);
    r.until_shown("exit 1");
    assert!(picked(&mut r).contains("exit 1"));
}

/// Read the page before the last one of the open log, then go back.
fn read_on(r: &mut Rig, attempt: &Value) {
    let page = |r: &Rig, page: i64, line: &str| {
        let mut log = page_of_log(page, line);
        log["attempt_id"] = attempt.clone();
        answer(r, "raw_log", log);
    };
    page(r, 0, "first page");
    r.until_shown("first page");
    page(r, 1, "last page");
    r.until_shown("last page");
    page(r, 0, "first page");
    r.press(KeyCode::Left);
    r.until_shown("first page");
    r.press(KeyCode::Esc);
}

/// Reading on in a log changes nothing about the row that it was opened from.
#[test]
fn a_turned_page_of_a_log_leads_back_to_its_row() {
    let mut more = log();
    let rows = more["rows"].as_array_mut().unwrap();
    for n in 9..12 {
        rows.push(row(n, "merged", &json!([]), &format!("merge {n}")));
    }
    let mut r = events(more);
    answer(&r, "raw_log", page_of_log(0, "first page"));
    r.key('e');
    r.until_shown("merge 11");
    (0..3).for_each(|_| r.press(KeyCode::Up));
    r.settle();
    assert!(picked(&mut r).contains("exit 1"));
    r.enter();
    read_on(&mut r, &json!("A12"));
    r.until_shown("merge 11");
    assert!(picked(&mut r).contains("exit 1"), "{}", r.draw());

    // The answers of a held card are such rows too.
    let mut r = Rig::load("hold_blocked", 16.0);
    let attempts = &scenario("hold_blocked")["queries"]["diagnosis"]["attempts"];
    let attempt = &attempts.as_array().unwrap().last().unwrap()["attempt_id"];
    let mut first = page_of_log(0, "first page");
    first["attempt_id"] = attempt.clone();
    answer(&r, "raw_log", first);
    r.enter();
    r.until_shown(ko(T::Tries));
    r.settle();
    let before = picked(&mut r);
    (0..3).for_each(|_| r.press(KeyCode::Down));
    r.settle();
    let chosen = picked(&mut r);
    assert_ne!(chosen, before);
    r.key('r');
    read_on(&mut r, attempt);
    r.until_shown(ko(T::Tries));
    assert_eq!(picked(&mut r), chosen);
}

#[test]
fn left_reads_older_events_and_right_comes_back() {
    let mut r = events(log());
    r.key('e');
    r.until_shown("exit 1");
    let older = json!({"rows": [row(3, "goal_added", &json!([]), "G1")], "before": null});
    answer(&r, "events", older);
    r.press(KeyCode::Left);
    r.until_shown(ko(T::EventGoalAdded));
    assert!(r.draw().contains(ko(T::EventsOlder)));
    // There is nothing before it.
    r.press(KeyCode::Left);
    assert!(r.draw().contains(ko(T::EventGoalAdded)));
    answer(&r, "events", log());
    r.press(KeyCode::Right);
    r.until_shown(ko(T::EventsNewest));
}

#[test]
fn a_lookup_the_engine_does_not_know_says_so() {
    let mut data = scenario("home_card_stages");
    data["queries"] = json!({});
    let mut r = Rig::home(&data);
    r.key('e');
    r.until_shown(ko(T::EventsFailed));
}

#[test]
fn the_last_attempt_of_a_held_card_shows_its_log() {
    let mut r = Rig::load("hold_blocked", 16.0);
    let id = scenario("hold_blocked")["queries"]["diagnosis"]["attempts"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut log = page_of_log(0, "blocked: no key");
    (log["attempt_id"], log["pages"]) = (json!(id), json!(1));
    answer(&r, "raw_log", log);
    r.enter();
    r.until_shown(ko(T::Tries));
    r.settle();
    r.key('ㄱ');
    r.until_shown("blocked: no key");
    assert!(r.none_sent());
}

#[test]
fn e_on_a_goal_is_about_that_goal_and_the_palette_finds_it() {
    let mut r = Rig::load("home_card_stages", 0.0);
    r.draw_goal();
    r.settle();
    r.key('e');
    r.until_shown("merge.done");
    let title = format!("{} · G1", ko(T::EventsTitle));
    assert!(r.draw().contains(&title), "{}", r.draw());
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), Some("G1"));

    let mut r = Rig::home(&scenario("home_card_stages"));
    let find = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
    assert!(!r.event(find));
    "이벤트".chars().for_each(|c| r.key(c));
    assert!(r.draw().contains(ko(T::CmdEvents)), "{}", r.draw());
    r.enter();
    r.until_shown("merge.done");
}

#[test]
fn the_log_fits_the_small_windows_in_both_languages() {
    for (language, locale) in [("ko", Locale::Ko), ("en", Locale::En)] {
        for size in [(80, 24), (48, 15)] {
            let mut data = scenario("home_card_stages");
            data["snapshot"]["modes"]["locale"] = json!(language);
            let mut r = Rig::home(&data);
            r.size = size;
            r.key('e');
            r.until_shown("merge.done");
            let shown = r.draw();
            assert!(shown.contains(T::StopKey.text(locale)), "{shown}");
            assert!(shown.contains(T::EventsTitle.text(locale)), "{shown}");
            assert!(picked(&mut r).contains("merge.done"));
        }
    }
}

/// The log with every key of its own, before anything is pressed there.
fn open_log(log: Value) -> Rig {
    let mut r = events(log);
    r.key('e');
    r.until_shown(ko(T::EventsNewest));
    r.settle();
    r
}

fn find(r: &mut Rig, text: &str) {
    r.key('/');
    text.chars().for_each(|c| r.key(c));
    r.enter();
    r.settle();
}

fn found(at: &str, all: &str) -> String {
    ko_with(T::FindAt, &[("at", at), ("all", all)])
}

#[test]
fn f_shows_only_warnings_and_then_all_again() {
    let mut r = open_log(log());
    let level = |r: &Rig| r.wire.args.lock().unwrap()["events"]["level"].clone();
    assert_eq!(level(&r), Value::Null);
    let mut warn = row(4, "held", &json!([]), "no key");
    warn["level"] = json!("warn");
    answer(&r, "events", json!({"rows": [warn], "before": null}));
    r.key('ㄹ');
    r.until_shown("no key");
    assert_eq!(level(&r), json!("warn"));
    assert!(r.draw().contains(ko(T::EventsWarn)), "{}", r.draw());

    // The newest page of the same rows, not of all.
    answer(&r, "events", json!({"rows": [], "before": null}));
    r.press(KeyCode::End);
    r.until_shown(ko(T::EventsNoWarn));
    assert_eq!(level(&r), json!("warn"));

    answer(&r, "events", log());
    r.key('f');
    r.until_shown("exit 1");
    assert_eq!(level(&r), Value::Null);
    assert!(!r.draw().contains(ko(T::EventsWarn)), "{}", r.draw());
}

#[test]
fn the_title_says_which_page_it_is_and_from_when() {
    let now = scenario("home_card_stages")["snapshot"]["at"]
        .as_f64()
        .unwrap();
    let mut two = log();
    two["rows"][0]["at"] = json!(now - 7200.0);
    two["rows"][1]["at"] = json!(now - 900.0);
    let ago = |text, h, m| {
        ko_with(
            T::TimeAgo,
            &[("time", &ko_with(text, &[("h", h), ("m", m)]))],
        )
    };
    let place = |page| {
        let (first, last) = (ago(T::TimeHours, "2", "0"), ago(T::TimeMinutes, "0", "15"));
        let when = format!("{first} ~ {last}");
        ko_with(T::EventsPlace, &[("page", page), ("when", &when)])
    };
    let mut r = open_log(two);
    assert!(r.draw().contains(&place("1")), "{}", r.draw());
    r.press(KeyCode::Left);
    r.until_shown(&place("2"));

    // One time is told once.
    let mut one = log();
    for row in one["rows"].as_array_mut().unwrap() {
        row["at"] = json!(now - 900.0);
    }
    let when = ago(T::TimeMinutes, "0", "15");
    let once = ko_with(T::EventsPlace, &[("page", "1"), ("when", &when)]);
    let shown = open_log(one).draw();
    assert!(
        shown.contains(&once) && !shown.contains(&format!("{when} ~")),
        "{shown}"
    );
}

#[test]
fn slash_finds_a_text_in_the_loaded_rows_and_n_goes_on() {
    let mut four = log();
    let rows = four["rows"].as_array_mut().unwrap();
    rows.insert(0, row(5, "merged", &json!([]), "first Merge"));
    rows.push(row(9, "merged", &json!([]), "second merge"));
    let mut r = open_log(four);
    r.press(KeyCode::Up);
    assert!(picked(&mut r).contains("exit 1"));
    find(&mut r, "mERGE");
    assert!(picked(&mut r).contains("first Merge"), "{}", r.draw());
    let shown = r.draw();
    // Rows before this page were not read.
    for text in [&*found("1", "2"), ko(T::FindPart), ko(T::KeysFound)] {
        assert!(shown.contains(text), "no {text}:\n{shown}");
    }
    for (key, text, at) in [
        ('n', "second merge", "2"),
        ('ㅜ', "first Merge", "1"),
        ('N', "second merge", "2"),
        ('N', "first Merge", "1"),
    ] {
        r.key(key);
        assert!(picked(&mut r).contains(text), "{key}:\n{}", r.draw());
        assert!(r.draw().contains(&found(at, "2")), "{key}:\n{}", r.draw());
    }
    // Esc ends the search first and closes the page after that.
    r.press(KeyCode::Esc);
    let shown = r.draw();
    assert!(shown.contains(ko(T::EventsTitle)) && !shown.contains(&found("1", "2")));
    find(&mut r, "nowhere");
    assert!(r.draw().contains(&found("0", "0")), "{}", r.draw());
    r.press(KeyCode::Esc);
    r.press(KeyCode::Esc);
    assert!(!r.draw().contains(ko(T::EventsNewest)), "{}", r.draw());
}

#[test]
fn a_search_can_be_for_an_exclamation_mark_and_esc_closes_its_line_first() {
    let mut all = log();
    all["rows"][0]["text"]["text"] = json!("it said panic!");
    all["before"] = Value::Null;
    let mut r = open_log(all);
    find(&mut r, "panic!");
    assert!(picked(&mut r).contains("it said panic!"), "{}", r.draw());
    let shown = r.draw();
    assert!(
        shown.contains(&found("1", "1")) && !shown.contains(ko(T::FindPart)),
        "{shown}"
    );
    r.key('/');
    r.key('x');
    assert!(r.draw().contains(ko(T::KeysFind)), "{}", r.draw());
    r.press(KeyCode::Esc);
    assert!(r.draw().contains(&found("1", "1")), "{}", r.draw());
    assert!(r.none_sent());
}

#[test]
fn a_found_row_stays_selected_when_new_ones_come() {
    let mut r = open_log(log());
    find(&mut r, "exit");
    let mut more = log();
    let next = row(9, "merged", &json!([]), "3f2a1c9");
    more["rows"].as_array_mut().unwrap().push(next);
    answer(&r, "events", more);
    r.now += Duration::from_secs(3);
    r.until_shown("3f2a1c9");
    assert!(picked(&mut r).contains("exit 1"), "{}", r.draw());
}

#[test]
fn c_copies_the_selected_row_or_the_attempt_of_a_log() {
    let mut r = open_log(log());
    answer(&r, "raw_log", short_log("the test failed"));
    let copied = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&copied);
    r.screen.set_copier(move |text| {
        sink.lock().unwrap().push(text.to_owned());
        CopyRoute::Osc52
    });
    r.press(KeyCode::Up);
    r.key('c');
    assert_eq!(r.screen.notice(), Some(T::Copied));
    r.press(KeyCode::Down);
    r.settle();
    r.enter();
    r.until_shown("the test failed");
    r.settle();
    r.key('ㅊ');
    let row = format!("{}  C00013: judging", ko(T::EventCardState));
    assert_eq!(*copied.lock().unwrap(), [row, "A12".to_owned()]);
}

/// A key that a narrow window cannot name is one that nobody finds.
#[test]
fn every_key_of_the_logs_is_named_in_the_small_windows() {
    let bare = |text: &str| -> String { text.split_whitespace().collect() };
    for (language, locale) in [("ko", Locale::Ko), ("en", Locale::En)] {
        for size in [(80, 24), (48, 15)] {
            let mut data = scenario("home_card_stages");
            data["snapshot"]["modes"]["locale"] = json!(language);
            let mut r = Rig::home(&data);
            answer(&r, "events", log());
            answer(&r, "raw_log", short_log("the test failed"));
            r.size = size;
            r.key('e');
            r.until_shown("exit 1");
            r.settle();
            let named = |r: &mut Rig, keys: T| {
                let shown = r.draw();
                assert!(bare(&shown).contains(&bare(keys.text(locale))), "{shown}");
            };
            named(&mut r, T::KeysEvents);
            r.key('/');
            named(&mut r, T::KeysFind);
            "exit".chars().for_each(|c| r.key(c));
            r.enter();
            named(&mut r, T::KeysFound);
            r.press(KeyCode::Esc);
            r.settle();
            r.enter();
            r.until_shown("the test failed");
            named(&mut r, T::KeysLog);
        }
    }
}
