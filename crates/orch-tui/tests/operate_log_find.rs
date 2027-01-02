//! `/` in the log of events, Live Peek and the raw log, and the text that a person takes from
//! them (DESIGN.md §26.3, §26.9): what is found, what stays still, and what Ctrl+C may copy.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind as K,
};
use orch_contract::ActionKind;
use orch_tui::{i18n::ScreenText as T, interaction::terminal::CopyRoute};
use ratatui::{
    Terminal,
    backend::TestBackend,
    style::{Color, Modifier},
    text::Span,
};
use rig::*;
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc, time::Duration};
use unicode_normalization::UnicodeNormalization;

const START: f64 = 1_765_400_000.0;

fn words(r: &mut Rig, text: &str) {
    for c in text.chars() {
        r.key(c);
    }
}

/// Open the search, write this and be done with writing.
fn look_for(r: &mut Rig, text: &str) {
    r.key('/');
    words(r, text);
    r.now += Duration::from_secs(1);
    r.enter();
    r.draw();
}

fn answer(r: &Rig, name: &str, value: Value) {
    r.wire.answers.lock().unwrap().insert(name.into(), value);
}

fn event(n: i64, text: &str) -> Value {
    json!({"n": n, "at": START + n as f64, "kind": "place.note", "level": "info",
        "targets": [{"kind": "A", "id": "A12"}],
        "text": {"text": text, "origin": "engine", "tainted": false, "truncated": false}})
}

fn page(rows: &[(i64, &str)], before: Option<i64>) -> Value {
    let rows: Vec<Value> = rows.iter().map(|(n, text)| event(*n, text)).collect();
    json!({"rows": rows, "before": before})
}

/// The log of events with these rows, its last one selected.
fn events(rows: &[(i64, &str)], before: Option<i64>) -> Rig {
    let mut r = Rig::home(&scenario("home_card_stages"));
    // Wide enough for all the keys on one line.
    r.size = (160, 50);
    answer(&r, "events", page(rows, before));
    r.key('e');
    r.until_shown(rows.last().unwrap().1);
    r.settle();
    r
}

fn log_page(r: &Rig, page: i64, pages: i64, lines: &[String]) {
    let line = |text: &String| json!({"text": text, "origin": "worker", "tainted": true, "truncated": false});
    let lines: Vec<Value> = lines.iter().map(line).collect();
    let page = json!({"attempt_id": "A31", "page": page, "pages": pages, "lines": lines});
    answer(r, "raw_log", page);
}

fn numbered(lines: std::ops::Range<usize>) -> Vec<String> {
    lines.map(|n| format!("line-{n} end")).collect()
}

/// The attempt of the scenario with these steps after its own.
fn steps(more: std::ops::Range<i64>) -> Value {
    let mut peek = scenario("peek_testing")["queries"]["peek"].clone();
    let entries = peek["entries"].as_array_mut().unwrap();
    for index in more.clone() {
        let mut row = entries[0].clone();
        row["index"] = json!(index);
        row["summary"]["text"] = json!(format!("step-{index} end"));
        entries.push(row);
    }
    peek["next_index"] = json!(more.end);
    peek
}

/// Live Peek of the card of the scenario.
fn peek(more: std::ops::Range<i64>) -> Rig {
    let mut r = Rig::home(&scenario("peek_testing"));
    answer(&r, "peek", steps(more.clone()));
    r.press(KeyCode::Tab);
    while !r.draw().contains("C00012▸") {
        r.press(KeyCode::Down);
    }
    r.size = (100, 20);
    r.enter();
    until(&mut r, &format!("step-{} end", more.end - 1));
    r.settle();
    r
}

/// The newest page of its raw log.
fn log(lines: &[String]) -> Rig {
    let mut r = peek(11..13);
    log_page(&r, 2, 3, lines);
    r.key('r');
    until(&mut r, lines.last().unwrap());
    r.settle();
    r
}

/// The next reading is due in a second of the person's clock.
fn until(r: &mut Rig, text: &str) {
    let end = std::time::Instant::now() + LIMIT;
    while !r.draw().contains(text) {
        let shown = r.draw();
        assert!(std::time::Instant::now() < end, "no {text:?}:\n{shown}");
        r.now += Duration::from_millis(100);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Let this lookup be read a few more times.
fn reads(r: &mut Rig, name: &str) {
    let count = |r: &Rig| {
        let lookups = r.wire.lookups.lock().unwrap();
        lookups.iter().filter(|l| *l == name).count()
    };
    let from = count(r);
    let end = std::time::Instant::now() + LIMIT;
    while count(r) < from + 3 {
        assert!(std::time::Instant::now() < end, "{name} is not read");
        r.now += Duration::from_millis(100);
        std::thread::sleep(Duration::from_millis(20));
        r.draw();
    }
    r.settle();
}

/// The text of the place the person is at, and the line of the window it stands on.
fn marked(r: &mut Rig) -> (String, String) {
    let shown = r.draw();
    let mut terminal = Terminal::new(TestBackend::new(r.size.0, r.size.1)).unwrap();
    let drawn = terminal
        .draw(|f| f.render_widget(&r.screen, f.area()))
        .unwrap();
    let (mut text, mut rows) = (String::new(), Vec::new());
    for y in 0..r.size.1 {
        let mut x = 0;
        while x < r.size.0 {
            let cell = &drawn.buffer[(x, y)];
            // A badge has the same colors, in bold.
            if cell.bg == Color::from_u32(0xffd75f) && !cell.modifier.contains(Modifier::BOLD) {
                text.push_str(cell.symbol());
                rows.push(y);
            }
            x += Span::raw(cell.symbol()).width().max(1) as u16;
        }
    }
    let row = rows.first().and_then(|y| shown.lines().nth((*y).into()));
    (text, row.unwrap_or_default().trim().to_owned())
}

#[track_caller]
fn at(r: &mut Rig, word: &str, line: &str, tally: &str) {
    let (text, row) = marked(r);
    let shown = r.draw();
    assert_eq!(text, word, "{shown}");
    assert!(row.contains(line), "{row:?} is not {line:?}:\n{shown}");
    assert!(shown.contains(tally), "no {tally}:\n{shown}");
}

fn picked(r: &mut Rig) -> String {
    let shown = r.draw();
    let line = shown.lines().find(|l| l.contains('▸'));
    line.unwrap_or_else(|| panic!("no row:\n{shown}")).into()
}

fn searches(r: &mut Rig) -> bool {
    let shown = r.draw();
    shown.contains(&format!("{}: ", ko(T::FindWord)))
}

const ROWS: [(i64, &str); 5] = [
    (11, "alpha one"),
    (12, "beta"),
    (13, "Alpha two alpha"),
    (14, "gamma"),
    (15, "delta"),
];

#[test]
fn the_events_are_searched_while_the_person_writes() {
    let mut r = events(&ROWS, Some(11));
    assert!(r.draw().contains(ko(T::KeysEvents)));
    r.key('/');
    let shown = r.draw();
    assert!(shown.contains(ko(T::FocusText)), "{shown}");
    assert!(r.screen.cursor().is_some(), "{shown}");
    words(&mut r, "al");
    // The nearest place above the last row, which was the selected one.
    at(&mut r, "al", "Alpha two alpha", "3/3");
    assert!(picked(&mut r).contains("Alpha two"));
    words(&mut r, "pha o");
    at(&mut r, "alpha o", "alpha one", "1/1");
    for _ in 0..2 {
        r.press(KeyCode::Backspace);
    }
    // Each letter looks from where the search began.
    at(&mut r, "alpha", "Alpha two alpha", "3/3");
    let shown = r.draw();
    assert!(shown.contains(ko(T::FindOlder)), "{shown}");
    words(&mut r, "zz");
    let shown = r.draw();
    assert!(shown.contains(ko(T::FindNone)), "{shown}");
    assert_eq!(marked(&mut r).0, "");
    assert!(r.none_sent());
}

#[test]
fn n_and_its_korean_letter_go_on_and_come_round() {
    let mut r = events(&ROWS, None);
    look_for(&mut r, "alpha");
    let shown = r.draw();
    assert!(shown.contains(ko(T::KeysFound)), "{shown}");
    assert!(shown.contains(ko(T::FindAll)), "{shown}");
    at(&mut r, "alpha", "Alpha two alpha", "3/3");
    r.key('n');
    at(&mut r, "alpha", "alpha one", "1/3");
    r.key('ㅜ');
    at(&mut r, "Alpha", "Alpha two alpha", "2/3");
    r.key('N');
    at(&mut r, "alpha", "alpha one", "1/3");
    r.key('N');
    at(&mut r, "alpha", "Alpha two alpha", "3/3");
    // The arrows leave the place, and the search goes on from the row they chose.
    r.press(KeyCode::Up);
    assert!(picked(&mut r).contains("beta"));
    r.key('n');
    at(&mut r, "Alpha", "Alpha two alpha", "2/3");
    // A Korean keyboard has no letter of its own for N, so the arrows do it while one writes.
    r.key('/');
    words(&mut r, "alpha");
    at(&mut r, "alpha", "Alpha two alpha", "3/3");
    r.press(KeyCode::Up);
    at(&mut r, "Alpha", "Alpha two alpha", "2/3");
    r.press(KeyCode::Down);
    at(&mut r, "alpha", "Alpha two alpha", "3/3");
}

#[test]
fn esc_ends_the_search_and_then_the_page() {
    let mut r = events(&ROWS, None);
    for done in [false, true] {
        r.key('/');
        words(&mut r, "beta");
        if done {
            r.now += Duration::from_secs(1);
            r.enter();
        }
        assert!(searches(&mut r));
        r.press(KeyCode::Esc);
        assert!(!searches(&mut r));
        assert!(picked(&mut r).contains("beta"), "the page stays there");
        assert!(r.draw().contains(ko(T::KeysEvents)));
    }
    r.press(KeyCode::Esc);
    assert!(!r.draw().contains(ko(T::EventsTitle)));
    // Nothing to look for is no search either.
    r.key('e');
    r.until_shown("delta");
    r.key('/');
    r.now += Duration::from_secs(1);
    r.enter();
    assert!(!searches(&mut r));
    r.key('n');
    assert!(picked(&mut r).contains("delta"));
}

#[test]
fn no_letter_of_the_text_is_a_key_but_the_emergency_stop_is() {
    let mut r = events(&ROWS, None);
    r.wire.lookups.lock().unwrap().clear();
    r.key('/');
    words(&mut r, "qrneg /?1 ㅂㄱ");
    let shown = r.draw();
    assert!(shown.contains("qrneg /?1 ㅂㄱ"), "{shown}");
    assert!(shown.contains(ko(T::EventsTitle)), "{shown}");
    assert_ne!(r.screen.notice(), Some(T::AliasHint));
    let typed = r.screen.handle(Event::Paste("붙인\n글".into()), r.now);
    assert!(!typed && r.draw().contains("ㅂㄱ붙인 글"), "{}", r.draw());
    r.event(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::ALT));
    assert!(r.draw().contains("글!") && r.none_sent(), "{}", r.draw());
    let lookups = r.wire.lookups.lock().unwrap().clone();
    assert!(lookups.iter().all(|l| l == "events"), "{lookups:?}");
    r.key('!');
    r.until("the stop", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::Stop]);
}

#[test]
fn korean_is_found_however_it_was_joined_and_stays_as_it_was_written() {
    let apart: String = "저장소를 읽음".nfd().collect();
    let rows = [(11, apart.as_str()), (12, "저장소 둘"), (13, "ＷＩＤＥ 끝")];
    let mut r = events(&rows, None);
    look_for(&mut r, "저장소");
    at(&mut r, "저장소", "둘", "2/2");
    r.key('n');
    let (text, _) = marked(&mut r);
    assert_eq!(text, "저장소".nfd().collect::<String>());
    look_for(&mut r, &"저장소".nfd().collect::<String>());
    assert!(r.draw().contains("2/2") || r.draw().contains("1/2"));
    look_for(&mut r, "ｗｉｄｅ");
    at(&mut r, "ＷＩＤＥ", "끝", "1/1");
}

#[test]
fn a_found_row_keeps_the_selection_when_new_ones_come() {
    let mut r = events(&ROWS, None);
    look_for(&mut r, "delta");
    at(&mut r, "delta", "delta", "1/1");
    let mut rows = ROWS.to_vec();
    rows.push((16, "epsilon"));
    answer(&r, "events", page(&rows, None));
    until(&mut r, "epsilon");
    reads(&mut r, "events");
    assert!(picked(&mut r).contains("delta"));
    // End is the way to follow the newest row again.
    r.press(KeyCode::End);
    r.settle();
    assert!(picked(&mut r).contains("epsilon"));
    rows.push((17, "zeta"));
    answer(&r, "events", page(&rows, None));
    until(&mut r, "zeta");
    assert!(picked(&mut r).contains("zeta"));
}

#[test]
fn another_page_keeps_the_text_and_forgets_the_place() {
    let mut r = events(&ROWS, Some(11));
    look_for(&mut r, "alpha");
    at(&mut r, "alpha", "Alpha two alpha", "3/3");
    answer(&r, "events", page(&[(3, "alpha old"), (4, "omega")], None));
    r.press(KeyCode::Left);
    r.until_shown("omega");
    r.settle();
    let shown = r.draw();
    assert_eq!(marked(&mut r).0, "", "{shown}");
    let all = ko_with(T::FindCount, &[("all", "1")]);
    assert!(
        shown.contains(&all) && shown.contains(ko(T::FindNewer)),
        "{shown}"
    );
    r.key('n');
    at(&mut r, "alpha", "alpha old", "1/1");
}

#[test]
fn what_was_found_in_the_work_of_a_card_stays_in_view() {
    let mut r = peek(11..40);
    look_for(&mut r, "STEP-20 ");
    at(&mut r, "step-20 ", "step-20 end", "1/1");
    let before = marked(&mut r);
    let first = r.draw().lines().nth(4).unwrap().to_owned();
    answer(&r, "peek", steps(11..230));
    reads(&mut r, "peek");
    assert_eq!(marked(&mut r), before);
    assert_eq!(r.draw().lines().nth(4).unwrap(), first);
    r.press(KeyCode::End);
    until(&mut r, "step-229 end");
    answer(&r, "peek", steps(11..240));
    until(&mut r, "step-239 end");
    assert!(r.none_sent());
}

#[test]
fn a_place_on_the_last_lines_does_not_follow_the_new_ones() {
    let mut r = log(&numbered(0..30));
    look_for(&mut r, "line-29");
    at(&mut r, "line-29", "line-29 end", "1/1");
    log_page(&r, 2, 3, &numbered(0..60));
    until(&mut r, ko(T::PeekFresh).split('{').next().unwrap());
    at(&mut r, "line-29", "line-29 end", "1/1");
    assert!(!r.draw().contains("line-59"));
    r.press(KeyCode::End);
    until(&mut r, "line-59 end");
    log_page(&r, 2, 3, &numbered(0..70));
    until(&mut r, "line-69 end");
}

#[test]
fn without_a_place_the_log_goes_on_as_before() {
    let mut r = log(&numbered(0..30));
    // The first letter is in every line, and leads away from the last one.
    r.key('/');
    words(&mut r, "n");
    r.press(KeyCode::Up);
    words(&mut r, "owhere");
    assert!(r.draw().contains("line-29 end"), "{}", r.draw());
    log_page(&r, 2, 3, &numbered(0..60));
    until(&mut r, "line-59 end");
}

#[test]
fn a_place_far_inside_a_long_line_is_brought_into_view() {
    let mut lines = numbered(0..10);
    lines[4] = format!("{}바늘 {}", "가나 ".repeat(150), "x ".repeat(200));
    lines[6] = format!("{}바늘{}", "y".repeat(900), "z".repeat(300));
    let mut r = log(&lines);
    r.size = (60, 18);
    r.settle();
    look_for(&mut r, "바늘");
    at(&mut r, "바늘", "y", "2/2");
    r.key('n');
    at(&mut r, "바늘", "가나", "1/2");
    // Another width breaks the line elsewhere.
    for size in [(48, 15), (100, 20), (52, 16), (140, 40)] {
        r.size = size;
        r.draw();
        at(&mut r, "바늘", "바늘", "1/2");
    }
}

#[test]
fn a_page_of_the_log_keeps_the_text_but_not_the_place() {
    let mut r = log(&numbered(0..30));
    look_for(&mut r, "line-3 ");
    at(&mut r, "line-3 ", "line-3 end", "1/1");
    assert!(r.draw().contains(ko(T::FindOlder)));
    log_page(&r, 1, 3, &numbered(0..30));
    r.press(KeyCode::Left);
    until(&mut r, "2/3");
    until(&mut r, "line-29 end");
    assert_eq!(marked(&mut r).0, "", "the same line of another page");
    assert!(r.draw().contains(ko(T::FindBoth)), "{}", r.draw());
    r.key('n');
    at(&mut r, "line-3 ", "line-3 end", "1/1");
}

#[test]
fn a_lost_connection_leaves_the_place_or_forgets_it() {
    let mut r = log(&numbered(0..30));
    look_for(&mut r, "end");
    for _ in 0..3 {
        r.key('N');
    }
    at(&mut r, "end", "line-26 end", "27/30");
    r.lose();
    assert_eq!(marked(&mut r).0, "");
    r.reconnect();
    until(&mut r, "line-26 end");
    reads(&mut r, "raw_log");
    at(&mut r, "end", "line-26 end", "27/30");
    // The line that stands there now is another one.
    r.lose();
    let mut lines = numbered(0..30);
    lines[26] = "other-26 end".into();
    log_page(&r, 2, 3, &lines);
    r.reconnect();
    until(&mut r, "other-26 end");
    assert_eq!(marked(&mut r).0, "", "{}", r.draw());
    let all = ko_with(T::FindCount, &[("all", "30")]);
    assert!(r.draw().contains(&all), "{}", r.draw());
    // The old place is gone, so the search goes on from the top of the window.
    assert!(r.draw().lines().nth(3).unwrap().contains("line-18 end"));
    r.key('n');
    at(&mut r, "end", "line-18 end", "19/30");
}

#[test]
fn a_found_event_is_the_same_one_after_the_connection_came_back() {
    let mut r = events(&ROWS, None);
    look_for(&mut r, "gamma");
    r.lose();
    answer(
        &r,
        "events",
        page(&[(14, "gamma"), (15, "delta"), (16, "gamma")], None),
    );
    r.reconnect();
    until(&mut r, "1/2");
    r.settle();
    at(&mut r, "gamma", "gamma", "1/2");
    assert!(r.draw().contains(ko(T::KeysFound)));
}

#[test]
fn the_wheel_reads_on_while_the_person_writes() {
    let mut r = log(&numbered(0..60));
    r.key('/');
    words(&mut r, "line-50");
    at(&mut r, "line-50", "line-50 end", "1/1");
    for _ in 0..30 {
        point(&mut r, K::ScrollUp, 5, 8);
        r.draw();
    }
    let shown = r.draw();
    assert!(!shown.contains("line-50 end"), "{shown}");
    assert!(shown.contains("1/1"), "the wheel is no arrow:\n{shown}");
}

#[test]
fn only_what_was_recorded_is_searched() {
    let mut r = peek(11..13);
    // The source, the age and the texts of the screen are not part of the record.
    look_for(&mut r, "[");
    assert!(r.draw().contains(ko(T::FindNone)), "{}", r.draw());
    let ago = ko(T::TimeAgo).replace("{time}", "");
    look_for(&mut r, ago.trim());
    assert!(r.draw().contains(ko(T::FindNone)), "{}", r.draw());
    look_for(&mut r, "grep");
    at(&mut r, "Grep", "fetchPlaces", "1/1");
    // The log opens over it without a search, and the search is still there below.
    log_page(&r, 2, 3, &numbered(0..5));
    r.key('r');
    until(&mut r, "line-4 end");
    assert!(!searches(&mut r));
    r.press(KeyCode::Esc);
    assert!(searches(&mut r));
}

#[test]
fn the_steps_before_the_ones_that_were_read_are_told() {
    let mut r = peek(11..230);
    r.key('/');
    let shown = r.draw();
    assert!(shown.contains(ko(T::FindRecent)), "{shown}");
}

#[test]
fn the_log_of_the_command_search_opens_from_the_search_too() {
    let mut r = peek(11..13);
    log_page(&r, 2, 3, &numbered(0..5));
    r.key('/');
    words(&mut r, "step");
    r.event(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    words(&mut r, "원본");
    assert!(r.draw().contains(ko(T::CmdLog)), "{}", r.draw());
    r.now += Duration::from_secs(1);
    r.enter();
    until(&mut r, "line-4 end");
    r.press(KeyCode::Esc);
    assert!(r.draw().contains("step") && searches(&mut r));
}

fn point(r: &mut Rig, kind: K, x: u16, y: u16) {
    let event = MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!r.screen.handle(Event::Mouse(event), r.now));
}

fn double_click(r: &mut Rig) {
    for kind in [
        K::Down(MouseButton::Left),
        K::Up(MouseButton::Left),
        K::Down(MouseButton::Left),
        K::Up(MouseButton::Left),
    ] {
        point(r, kind, 5, 6);
        r.draw();
    }
}

type Copied = Rc<RefCell<Vec<String>>>;

fn clipboard(r: &mut Rig) -> Copied {
    let copied = Copied::default();
    let seen = Rc::clone(&copied);
    r.screen.set_copier(move |text| {
        seen.borrow_mut().push(text.to_owned());
        CopyRoute::Osc52
    });
    copied
}

fn copy(r: &mut Rig) {
    let c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(!r.event(c));
}

#[test]
fn the_copied_log_is_the_plain_text_without_the_search() {
    let apart: String = "한글".nfd().collect();
    let lines = vec![
        "\u{1b}[31mred\u{1b}[0m\u{7} 바늘".replace('\u{1b}', "\u{9b}"),
        format!("\ttab {apart} 바늘"),
        String::new(),
        format!("{}끝", "긴 줄 ".repeat(60)),
    ];
    let mut r = log(&numbered(0..2));
    log_page(&r, 2, 3, &lines);
    until(&mut r, "끝");
    let copied = clipboard(&mut r);
    double_click(&mut r);
    copy(&mut r);
    assert_eq!(r.screen.notice(), Some(T::Copied));
    r.press(KeyCode::Esc);
    look_for(&mut r, "바늘");
    double_click(&mut r);
    copy(&mut r);
    let copied = copied.borrow();
    assert_eq!(copied[0], copied[1]);
    let text = &copied[1];
    assert!(
        text.chars().all(|c| c == '\n' || !c.is_control()),
        "{text:?}"
    );
    let got: Vec<&str> = text.split('\n').collect();
    assert_eq!(got.len(), 4, "{text:?}");
    // The lines are the ones on the screen, letter by letter.
    let shown = r.draw();
    let shown: Vec<&str> = shown.lines().skip(3).map(|l| &l[1..]).collect();
    assert!(
        got[0].contains("red") && got[1].contains(&apart),
        "{text:?}"
    );
    for n in 0..3 {
        assert_eq!(got[n], shown[n].trim_end(), "{text:?}");
    }
    assert_eq!(got[3], lines[3]);
}

#[test]
fn a_selection_waits_for_ctrl_c_while_time_and_work_go_on() {
    let mut r = peek(11..13);
    let copied = clipboard(&mut r);
    double_click(&mut r);
    r.advance(7.0);
    r.take_news();
    answer(&r, "peek", steps(11..16));
    until(&mut r, "step-15 end");
    copy(&mut r);
    assert_eq!(r.screen.notice(), Some(T::Copied));
    let text = copied.borrow().concat();
    assert!(text.contains("step-12 end"), "{text}");
    assert!(text.contains("step-15 end"), "all that is marked: {text}");

    let mut r = events(&ROWS, None);
    let copied = clipboard(&mut r);
    double_click(&mut r);
    r.advance(2.0);
    r.take_news();
    let mut rows = ROWS.to_vec();
    rows.push((16, "epsilon"));
    answer(&r, "events", page(&rows, None));
    until(&mut r, "epsilon");
    copy(&mut r);
    assert_eq!(r.screen.notice(), Some(T::Copied), "{}", r.draw());
    assert!(copied.borrow().concat().contains("alpha one"));
}

#[test]
fn what_left_the_screen_is_not_copied() {
    // The lines of both pages are the same, so only the page tells them apart.
    let mut r = log(&numbered(0..5));
    let copied = clipboard(&mut r);
    double_click(&mut r);
    log_page(&r, 1, 3, &numbered(0..5));
    r.press(KeyCode::Left);
    copy(&mut r);
    until(&mut r, "2/3");
    until(&mut r, "line-4 end");
    copy(&mut r);
    assert!(copied.borrow().is_empty(), "a page that was turned");

    // Ctrl+C asks twice before it leaves, and only once in a while.
    r.now += Duration::from_secs(10);
    r.settle();
    double_click(&mut r);
    r.lose();
    copy(&mut r);
    assert!(copied.borrow().is_empty(), "a lost connection");
    r.now += Duration::from_secs(10);
    r.reconnect();
    until(&mut r, "line-4 end");
    r.now += Duration::from_secs(10);
    r.settle();
    copy(&mut r);
    assert!(copied.borrow().is_empty(), "the page after the loss");

    r.now += Duration::from_secs(10);
    r.settle();
    double_click(&mut r);
    r.size = (30, 8);
    r.draw();
    copy(&mut r);
    assert!(copied.borrow().is_empty(), "a window too small for it");
}

#[test]
fn no_key_copies_a_line_or_an_attempt() {
    let mut r = events(&ROWS, None);
    let copied = clipboard(&mut r);
    look_for(&mut r, "gamma");
    for c in "cyㅊCY".chars() {
        r.key(c);
        r.draw();
    }
    assert!(copied.borrow().is_empty() && r.none_sent());
}

#[test]
fn the_log_of_an_ended_attempt_is_searched_page_by_page() {
    let mut r = events(&ROWS, None);
    let ended = |page: i64, last: &str| {
        let line = |text: &str| json!({"text": text, "origin": "worker", "tainted": true, "truncated": false});
        json!({"attempt_id": "A12", "page": page, "pages": 2,
            "lines": [line("needle here"), line(last)]})
    };
    answer(&r, "raw_log", ended(0, "first page"));
    r.enter();
    r.until_shown("1/2");
    answer(&r, "raw_log", ended(1, "second page"));
    r.until_shown("second page");
    r.settle();
    look_for(&mut r, "needle");
    at(&mut r, "needle", "needle here", "1/1");
    assert!(r.draw().contains(ko(T::FindOlder)));
    answer(&r, "raw_log", ended(0, "first page"));
    r.press(KeyCode::Left);
    r.until_shown("first page");
    assert_eq!(marked(&mut r).0, "");
    assert!(r.draw().contains(ko(T::FindNewer)), "{}", r.draw());
    r.key('n');
    at(&mut r, "needle", "needle here", "1/1");
    assert!(r.none_sent());
}

#[test]
fn the_smallest_window_shows_the_text_the_place_and_the_count() {
    for locale in ["ko", "en"] {
        let mut data = scenario("home_card_stages");
        data["snapshot"]["modes"]["locale"] = json!(locale);
        let mut r = Rig::home(&data);
        r.size = (48, 15);
        answer(&r, "events", page(&ROWS, Some(11)));
        r.key('e');
        r.until_shown("delta");
        r.settle();
        r.key('/');
        words(&mut r, "gamma");
        at(&mut r, "gamma", "gamma", "1/1");
        let long = "가나다라마바사 ".repeat(20);
        words(&mut r, &long);
        let shown = r.draw();
        // The end of a long text stays in view with the cursor behind it.
        assert!(
            shown.contains("바사") && r.screen.cursor().is_some(),
            "{shown}"
        );
        r.now += Duration::from_secs(1);
        r.enter();
        r.key('/');
        words(&mut r, "gamma");
        r.now += Duration::from_secs(1);
        r.enter();
        at(&mut r, "gamma", "gamma", "1/1");
    }
}
