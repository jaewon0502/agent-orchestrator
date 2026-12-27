//! Live Peek and the raw log: which card opens, what stays still while the person reads, and
//! that nothing in them is an action (DESIGN.md §26.3).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_tui::{i18n::ScreenText as T, interaction::terminal::CopyRoute};
use ratatui::{Terminal, backend::TestBackend, style::Color};
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, time::Duration};

/// The home with the working card selected.
fn on_card(data: &Value, card: &str) -> Rig {
    let mut r = Rig::home(data);
    r.press(KeyCode::Tab);
    let shown = r.draw();
    assert!(shown.contains('▸'), "{shown}");
    let marked = format!("{card}▸");
    for _ in 0..12 {
        if r.draw().contains(&marked) {
            return r;
        }
        r.press(KeyCode::Down);
    }
    panic!("the card is not selected:\n{}", r.draw());
}

/// From now on the attempt has these entries too.
fn goes_on(r: &mut Rig, more: std::ops::Range<i64>) {
    let mut peek = scenario("peek_testing")["queries"]["peek"].clone();
    let entries = peek["entries"].as_array_mut().unwrap();
    let row = entries[0].clone();
    for index in more.clone() {
        let mut row = row.clone();
        row["index"] = json!(index);
        row["summary"]["text"] = json!(format!("step-{index}"));
        entries.push(row);
    }
    peek["next_index"] = json!(more.end);
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("peek".into(), peek);
}

fn log_page(r: &Rig, page: i64, pages: i64, lines: usize) {
    let line = |n| {
        json!({"text": format!("line-{page}-{n}"), "origin": "worker", "tainted": true,
            "truncated": false})
    };
    let lines: Vec<Value> = (0..lines).map(line).collect();
    let page = json!({"attempt_id": "A31", "page": page, "pages": pages, "lines": lines});
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("raw_log".into(), page);
}

/// Let the person's clock go on until the text is there: the next reading is due in a second.
fn until(r: &mut Rig, text: &str) {
    let end = std::time::Instant::now() + LIMIT;
    while !r.draw().contains(text) {
        assert!(
            std::time::Instant::now() < end,
            "no {text:?}:\n{}",
            r.draw()
        );
        r.now += Duration::from_millis(100);
        // Not much faster than the clock, or every reading would be too old to go on from.
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The words before the first place of a text.
fn start(text: T) -> &'static str {
    ko(text).split('{').next().unwrap()
}

#[test]
fn enter_on_a_card_shows_its_work_and_r_its_log() {
    let mut r = on_card(&scenario("peek_testing"), "C00012");
    r.enter();
    r.until_shown("npx vitest run");
    let shown = r.draw();
    // The CLI, the model and how sure it is stand above the timeline.
    for text in [
        "C00012",
        "A31",
        "claude 2.1.0",
        "model-b",
        ko(T::ModelReported),
    ] {
        assert!(shown.contains(text), "no {text}:\n{shown}");
    }
    r.key('r');
    r.until_shown("AssertionError: expected 28 to be 30");
    assert!(r.draw().contains("3/3"));
    r.press(KeyCode::Esc);
    r.until_shown("npx vitest run");
    r.press(KeyCode::Esc);
    // The same card is still the selected one.
    assert!(r.draw().contains("C00012▸"));
    assert!(r.none_sent());
}

#[test]
fn the_selection_stays_on_its_card_when_the_table_changes() {
    let mut r = on_card(&scenario("peek_testing"), "C00012");
    let mut state = r.mock.lock().unwrap().state().clone();
    let last = state.cards.len() - 1;
    state.cards.swap(0, last);
    r.screen.home_mut().refresh(Some(&state));
    assert!(r.draw().contains("C00012▸"));
    state.cards.retain(|c| c.card_id != "C00012");
    r.screen.home_mut().refresh(Some(&state));
    // No card takes its place, so Enter opens none.
    assert!(!r.draw().contains('▸'));
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::RowGone));
}

#[test]
fn a_page_that_is_read_stands_still_while_the_attempt_goes_on() {
    let mut r = on_card(&scenario("peek_testing"), "C00012");
    r.size = (100, 16);
    r.enter();
    r.until_shown("npx vitest run");
    // At the bottom the newest entry comes into view by itself.
    goes_on(&mut r, 11..30);
    until(&mut r, "step-29");
    r.press(KeyCode::Up);
    let before = r.draw();
    assert!(!before.contains("step-29"), "{before}");
    goes_on(&mut r, 11..220);
    until(&mut r, start(T::PeekFresh));
    let shown = r.draw();
    let first = |shown: &str| shown.lines().nth(3).unwrap().to_owned();
    assert_eq!(first(&shown), first(&before), "{shown}");
    assert!(shown.contains("190"), "{shown}");
    r.press(KeyCode::End);
    r.until_shown("step-219");
    assert!(!r.draw().contains(start(T::PeekFresh)));
}

#[test]
fn the_newest_log_page_follows_and_an_older_one_stays() {
    let mut r = on_card(&scenario("peek_testing"), "C00012");
    r.size = (100, 16);
    log_page(&r, 2, 3, 20);
    r.enter();
    r.until_shown("npx vitest run");
    r.key('r');
    r.until_shown("line-2-19");
    log_page(&r, 2, 3, 30);
    until(&mut r, "line-2-29");
    // An older page is asked for by its number and does not jump back.
    log_page(&r, 1, 3, 5);
    r.press(KeyCode::Left);
    until(&mut r, "line-1-4");
    for _ in 0..4 {
        r.settle();
    }
    let shown = r.draw();
    assert!(
        shown.contains("line-1-4") && shown.contains("2/3"),
        "{shown}"
    );
}

#[test]
fn an_older_log_page_that_failed_is_read_again() {
    let mut r = on_card(&scenario("peek_testing"), "C00012");
    r.size = (100, 16);
    log_page(&r, 2, 3, 20);
    r.enter();
    r.until_shown("npx vitest run");
    r.key('r');
    r.until_shown("line-2-19");
    log_page(&r, 1, 3, 5);
    *r.wire.slow.lock().unwrap() = Some("raw_log");
    r.press(KeyCode::Left);
    until(&mut r, start(T::LogFailed));
    *r.wire.slow.lock().unwrap() = None;
    until(&mut r, "line-1-4");
    assert!(!r.draw().contains(start(T::LogFailed)), "{}", r.draw());
}

/// Another attempt takes the place of the watched one after five seconds.
fn replaced() -> Value {
    let mut data = scenario("peek_testing");
    let cards = data["snapshot"]["cards"].as_array().unwrap();
    let card = cards.iter().find(|c| c["card_id"] == "C00012");
    let mut card = card.unwrap().clone();
    card["attempt_id"] = json!("A32");
    data["script"] = json!([{"after_s": 5, "event": {"kind": "card_upsert", "card": card}}]);
    data
}

/// The page says that the attempt ended, also some seconds later, and promises no new reading.
fn says_that_it_ended(r: &mut Rig) {
    until(r, ko(T::PeekEnded));
    for _ in 0..4 {
        r.settle();
        let shown = r.draw();
        assert!(shown.contains(ko(T::PeekEnded)), "{shown}");
        for wrong in [T::PeekFailed, T::LogFailed, T::LogNone, T::Loading] {
            assert!(!shown.contains(ko(wrong)), "{}\n{shown}", ko(wrong));
        }
    }
}

#[test]
fn an_attempt_that_ends_leaves_its_last_record() {
    let mut r = on_card(&replaced(), "C00012");
    r.enter();
    r.until_shown("npx vitest run");
    r.advance(5.0);
    until(&mut r, ko(T::PeekEnded));
    assert!(r.draw().contains("npx vitest run"));
}

/// The link refuses every reading of an attempt that no card has, so none comes later either.
#[test]
fn the_log_of_an_attempt_that_ended_promises_no_new_reading() {
    let mut r = on_card(&replaced(), "C00012");
    r.enter();
    r.until_shown("npx vitest run");
    r.advance(5.0);
    until(&mut r, ko(T::PeekEnded));
    r.wire.lookups.lock().unwrap().clear();
    r.key('r');
    r.until_shown(start(T::LogTitle));
    says_that_it_ended(&mut r);
    let asked = r.wire.lookups.lock().unwrap().clone();
    assert!(!asked.iter().any(|name| name == "raw_log"), "{asked:?}");
    r.press(KeyCode::Esc);
    r.until_shown("npx vitest run");
}

#[test]
fn a_log_page_that_was_read_stays_after_its_attempt_ended() {
    let mut r = on_card(&replaced(), "C00012");
    log_page(&r, 2, 3, 20);
    r.enter();
    r.until_shown("npx vitest run");
    r.key('r');
    r.until_shown("line-2-19");
    r.advance(5.0);
    for _ in 0..3 {
        r.settle();
    }
    assert!(r.draw().contains("line-2-19"), "{}", r.draw());
    // Nobody read the page before it, and nobody can any more.
    log_page(&r, 1, 3, 5);
    r.press(KeyCode::Left);
    says_that_it_ended(&mut r);
    r.press(KeyCode::Right);
    r.until_shown("line-2-19");
}

/// From now on no reading of the attempt works: an answer about another one is none.
fn unreadable(r: &Rig) {
    let mut peek = scenario("peek_testing")["queries"]["peek"].clone();
    peek["attempt_id"] = json!("A99");
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("peek".into(), peek);
}

#[test]
fn the_page_that_was_read_is_found_again_when_the_last_reading_failed() {
    let mut r = on_card(&replaced(), "C00012");
    log_page(&r, 2, 3, 20);
    r.enter();
    r.until_shown("npx vitest run");
    r.key('r');
    r.until_shown("line-2-19");
    unreadable(&r);
    // The link connects again after such an answer. The attempt ends before it can, so that the
    // screen comes back to the end of it, and no other reading takes the connection away.
    r.until("a reading that failed", |r| !r.screen.connected());
    r.wire.down.store(true, SeqCst);
    r.until("the engine to be away", |r| !r.screen.connected());
    let shown = r.draw();
    assert!(!shown.contains(ko(T::KeysLog)), "{shown}");
    r.advance(5.0);
    r.wire.down.store(false, SeqCst);
    r.until("a connection", |r| r.screen.connected());
    r.settle();
    assert!(r.draw().contains(ko(T::KeysLog)), "{}", r.draw());
    r.press(KeyCode::Left);
    says_that_it_ended(&mut r);
    assert!(r.draw().contains("2/3"), "{}", r.draw());
    r.press(KeyCode::Right);
    r.until_shown("line-2-19");
}

#[test]
fn a_reading_that_failed_before_the_attempt_ended_is_not_promised_again() {
    let mut r = on_card(&replaced(), "C00012");
    r.enter();
    r.until_shown("npx vitest run");
    unreadable(&r);
    // While the card has the attempt, it is read again as the page says.
    until(&mut r, ko(T::PeekFailed));
    r.advance(5.0);
    says_that_it_ended(&mut r);
    assert!(r.draw().contains("npx vitest run"), "{}", r.draw());
    r.key('r');
    r.until_shown(start(T::LogTitle));
    says_that_it_ended(&mut r);
}

#[test]
fn a_card_without_an_attempt_says_so() {
    let mut data = scenario("peek_testing");
    for card in data["snapshot"]["cards"].as_array_mut().unwrap() {
        if card["card_id"] == "C00012" {
            card["attempt_id"] = Value::Null;
            card["activity"] = Value::Null;
        }
    }
    data["script"] = json!([]);
    let mut r = on_card(&data, "C00012");
    assert!(!r.draw().contains(ko(T::CardPeek)), "{}", r.draw());
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::PeekNone));
}

#[test]
fn the_two_options_of_a_card_are_told_apart_and_tab_shows_the_other() {
    let mut data = scenario("peek_testing");
    for card in data["snapshot"]["cards"].as_array_mut().unwrap() {
        if card["card_id"] == "C00012" {
            card["attempt_mode"] = json!("arena");
            card["arena_peer"] = json!("A33");
        }
    }
    data["script"] = json!([]);
    let mut r = on_card(&data, "C00012");
    r.enter();
    r.until_shown("npx vitest run");
    let option = |name| ko(T::PeekArena).replace("{option}", name);
    assert!(r.draw().contains(&option("A")));
    let mut peek = data["queries"]["peek"].clone();
    peek["attempt_id"] = json!("A33");
    peek["entries"][0]["summary"]["text"] = json!("the other option");
    r.wire.answers.lock().unwrap().insert("peek".into(), peek);
    r.press(KeyCode::Tab);
    r.until_shown("the other option");
    let shown = r.draw();
    assert!(
        shown.contains(&option("B")) && shown.contains("A33"),
        "{shown}"
    );
    r.press(KeyCode::Esc);
    assert!(r.draw().contains("C00012▸"), "Esc leads back to the home");
}

#[test]
fn a_card_of_the_goal_page_opens_too_and_esc_leads_back_to_it() {
    let mut r = Rig::load("peek_testing", 0.0);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    for _ in 0..12 {
        if r.draw().contains("▸ C00012") {
            break;
        }
        r.press(KeyCode::Down);
    }
    r.enter();
    r.until_shown("npx vitest run");
    assert_eq!(r.screen.open_goal(), None);
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), Some("G3"));
    assert!(r.draw().contains("▸ C00012"));
    assert!(r.none_sent());
}

/// Nobody chose the first card, so Enter belongs to the decision that comes.
#[test]
fn a_decision_that_arrives_takes_the_place_of_the_first_card() {
    let mut r = Rig::load("hold_three_strikes", 0.0);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    assert!(r.draw().contains("▸ C00014"));
    r.advance(13.0);
    r.until_shown("보류 원인 보기");
    r.settle();
    assert_eq!(r.screen.notice(), None);
    r.enter();
    r.until_shown(ko(T::Dependents));
    assert!(r.none_sent());
}

/// The reading of that second can already be there when the person turns the page.
#[test]
fn a_page_that_was_turned_stays_when_a_reading_comes_in_with_the_key() {
    let mut r = on_card(&scenario("peek_testing"), "C00012");
    log_page(&r, 2, 3, 20);
    r.enter();
    r.until_shown("npx vitest run");
    r.key('r');
    r.until_shown("line-2-19");
    for _ in 0..3 {
        // The next reading is asked for, and its answer waits for the next drawing.
        r.now += Duration::from_millis(1100);
        r.draw();
        std::thread::sleep(Duration::from_millis(60));
        log_page(&r, 1, 3, 5);
        r.press(KeyCode::Left);
        until(&mut r, "line-1-4");
        for _ in 0..3 {
            r.settle();
        }
        let shown = r.draw();
        assert!(
            shown.contains("line-1-4") && shown.contains("2/3"),
            "{shown}"
        );
        log_page(&r, 2, 3, 20);
        r.press(KeyCode::Right);
        until(&mut r, "line-2-19");
    }
}

#[test]
fn enter_on_a_card_without_an_attempt_leads_to_what_holds_it() {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    let mut r = Rig::home(&data);
    r.press(KeyCode::Tab);
    let shown = r.draw();
    let opens = format!("Enter {}", ko(T::RowOpen));
    // Cards in trouble come first, and nobody works on this one.
    assert!(shown.contains("C00014▸"), "{shown}");
    assert!(
        shown.contains(&opens) && !shown.contains(ko(T::CardPeek)),
        "{shown}"
    );
    r.settle();
    r.enter();
    assert_eq!(r.screen.open_goal(), Some("G3"));
    r.settle();
    r.enter();
    assert!(r.draw().contains("C00014"));
    assert!(r.none_sent());

    // A card that only waits has nothing to open, and no key says so.
    let mut r = Rig::home(&data);
    r.press(KeyCode::Tab);
    for _ in 0..12 {
        if r.draw().contains("C00018▸") {
            break;
        }
        r.press(KeyCode::Down);
    }
    let shown = r.draw();
    assert!(shown.contains("C00018▸"), "{shown}");
    assert!(
        !shown.contains(ko(T::CardPeek)) && !shown.contains(&opens),
        "{shown}"
    );
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::PeekNone));
}

/// In a wide window the work stands beside the home, so the cards stay in view (§26.3).
#[test]
fn a_wide_window_shows_the_work_beside_the_home() {
    let mut r = on_card(&scenario("peek_testing"), "C00012");
    r.size = (120, 40);
    r.settle();
    r.enter();
    r.until_shown("npx vitest run");
    let shown = r.draw();
    let marked = shown.lines().find(|l| l.contains("C00012▸")).unwrap();
    assert!(marked.contains('│'), "{shown}");
    let title = ko_with(T::PeekTitle, &[("card", "C00012"), ("attempt", "A31")]);
    assert!(shown.contains(&title), "{shown}");
    // The keys belong to the work now, so the home names none of its own.
    let enter = format!("Enter {}", ko(T::CardPeek));
    for text in [&*enter, ko(T::SeeKey), ko(T::HomeSelect), ko(T::HomeFind)] {
        assert!(!shown.contains(text), "{text}\n{shown}");
    }
    let foot = shown.lines().last().unwrap();
    assert!(foot.contains(ko(T::StopKey)) && foot.contains(ko(T::KeysPeek)));
    r.press(KeyCode::Down);
    assert!(r.draw().contains("C00012▸"), "{}", r.draw());

    // The log of the attempt takes the same place.
    log_page(&r, 2, 3, 5);
    r.key('r');
    r.until_shown("line-2-4");
    assert!(r.draw().contains("C00012▸"), "{}", r.draw());
    r.press(KeyCode::Esc);
    r.press(KeyCode::Esc);
    let shown = r.draw();
    assert!(shown.contains(&enter) && !shown.contains(&title), "{shown}");

    // One column less, and the work takes the whole window.
    r.size = (119, 40);
    r.settle();
    r.enter();
    r.until_shown("npx vitest run");
    assert!(!r.draw().contains("C00012▸"), "{}", r.draw());
}

#[test]
fn a_warning_of_a_limit_and_a_compaction_are_named_in_words() {
    let mut data = scenario("peek_testing");
    let entries = data["queries"]["peek"]["entries"].as_array_mut().unwrap();
    for (row, (kind, name, text)) in entries.iter_mut().zip([
        (
            "rate_limit",
            "seven_day",
            "seven_day: allowed_warning (85%)",
        ),
        ("compaction", "auto", "compaction (auto, 120000 tokens)"),
    ]) {
        (row["kind"], row["name"]) = (json!(kind), json!(name));
        row["summary"]["text"] = json!(text);
    }
    let mut r = on_card(&data, "C00012");
    r.enter();
    let limit = format!("{} {}", ko(T::PeekLimit), ko(T::WindowWeek));
    r.until_shown(&limit);
    let shown = r.draw();
    assert!(shown.contains(ko(T::DoCompact)), "{shown}");
    assert!(!shown.contains("rate_limit"), "{shown}");
}

/// The text of the match that the person is at: it alone is dark on gold.
fn at_match(r: &Rig) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(r.size.0, r.size.1)).unwrap();
    let done = terminal.draw(|f| f.render_widget(&r.screen, f.area()));
    let buffer = done.unwrap().buffer;
    let row = |y| {
        let cells = (0..r.size.0).map(|x| &buffer[(x, y)]);
        let marked = cells.filter(|c| c.bg == Color::from_u32(0xffd75f));
        marked.map(|c| c.symbol()).collect::<String>()
    };
    // The first row has the badge of the access.
    let rows = (1..r.size.1).map(row);
    rows.filter(|row| !row.is_empty()).collect()
}

fn find(r: &mut Rig, text: &str) {
    r.settle();
    r.key('/');
    text.chars().for_each(|c| r.key(c));
    r.enter();
    r.draw();
}

fn found(at: &str, all: &str) -> String {
    ko_with(T::FindAt, &[("at", at), ("all", all)])
}

#[test]
fn a_search_goes_through_the_loaded_page_of_the_log_and_holds_it_there() {
    let mut r = on_card(&scenario("peek_testing"), "C00012");
    r.size = (100, 16);
    log_page(&r, 2, 3, 60);
    r.enter();
    r.until_shown("npx vitest run");
    r.key('r');
    r.until_shown("line-2-59");
    // 5 and 50 to 59.
    find(&mut r, "LINE-2-5");
    let shown = r.draw();
    for text in ["line-2-5 ", &*found("1", "11"), ko(T::FindPart)] {
        assert!(shown.contains(text), "no {text}:\n{shown}");
    }
    assert_eq!(at_match(&r), ["line-2-5"]);
    r.key('N');
    let shown = r.draw();
    assert!(
        shown.contains("line-2-59") && shown.contains(&found("11", "11")),
        "{shown}"
    );
    // The page has reached its end and grows, but the person looks at what was found.
    log_page(&r, 2, 3, 90);
    until(&mut r, start(T::PeekFresh));
    assert_eq!(at_match(&r), ["line-2-5"]);
    assert!(r.draw().contains("line-2-59"), "{}", r.draw());
    // The same search goes on in the page before.
    log_page(&r, 1, 3, 60);
    r.press(KeyCode::Left);
    until(&mut r, "line-1-59");
    assert!(r.draw().contains(&found("0", "0")), "{}", r.draw());
    r.press(KeyCode::Esc);
    let shown = r.draw();
    assert!(
        shown.contains("line-1-59") && !shown.contains(&found("0", "0")),
        "{shown}"
    );
    assert!(r.none_sent());
}

#[test]
fn a_search_finds_what_the_attempt_did_and_c_copies_its_id() {
    let mut r = on_card(&scenario("peek_testing"), "C00012");
    r.size = (100, 16);
    let copied = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = std::sync::Arc::clone(&copied);
    r.screen.set_copier(move |text| {
        sink.lock().unwrap().push(text.to_owned());
        CopyRoute::Osc52
    });
    r.enter();
    r.until_shown("npx vitest run");
    r.settle();
    r.key('ㅊ');
    find(&mut r, "places");
    let shown = r.draw();
    // All that the attempt did is on the page.
    assert!(
        shown.contains(&found("1", "6")) && !shown.contains(ko(T::FindPart)),
        "{shown}"
    );
    assert_eq!(at_match(&r), ["places"]);
    r.key('n');
    assert!(r.draw().contains(&found("2", "6")), "{}", r.draw());
    r.press(KeyCode::Esc);
    r.key('r');
    r.until_shown("AssertionError");
    r.settle();
    r.key('c');
    assert_eq!(*copied.lock().unwrap(), ["A31", "A31"]);
}
