//! The page of what can be stopped while the news change its lines: only the person selects a
//! line there, so Enter never stops what stands beside the selected one (DESIGN.md §26.11).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind as K,
};
use orch_contract::ActionParams as P;
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, time::Duration};

const WAITS: [u64; 4] = [0, 749, 750, 5000];
const CARDS: [&str; 3] = ["C00012", "C00015", "C00016"];

/// `home_running` with three running cards. Each has a route of its own, and the last two share
/// a vendor.
fn data() -> Value {
    let mut data = scenario("home_running");
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    cards.retain(|c| CARDS.contains(&c["card_id"].as_str().unwrap()));
    cards.sort_by_key(|c| c["card_id"].to_string());
    let row = data["snapshot"]["todo"]["decide_now"][0].clone();
    data["snapshot"]["todo"] = json!({"decide_now": [row], "fyi": []});
    data["script"] = json!([]);
    // The accounts have vendors of their own, which would keep the lines of the vendors.
    data["quota"] = json!([]);
    data["responses"] = json!([{
        "match": {"action": "stop"}, "response": {"request_id": "", "status": "done"},
    }]);
    data
}

/// The news that this card changed in one field.
fn change(card: &str, field: &str, value: Value) -> Value {
    let data = data();
    let mut cards = data["snapshot"]["cards"].as_array().unwrap().iter();
    let mut card = cards.find(|c| c["card_id"] == card).unwrap().clone();
    card[field] = value;
    json!({"kind": "card_upsert", "card": card})
}

fn removed(card: &str) -> Value {
    json!({"kind": "card_removed", "card_id": card})
}

fn stops(scope: &str, targets: &[&str]) -> Value {
    let mut engine = data()["snapshot"]["engine"].clone();
    engine["stops"] = json!([{"scope": scope, "targets": targets, "since": 1765399400.0}]);
    json!({"kind": "engine_health", "engine": engine})
}

fn after(data: &mut Value, news: &[Value]) {
    let news = news.iter().map(|e| json!({"after_s": 100.0, "event": e}));
    data["script"] = news.collect();
}

fn wait(r: &mut Rig, millis: u64) {
    r.now += Duration::from_millis(millis);
}

/// The lines of the page without the mark of the selected one, and that one.
fn lines(r: &mut Rig) -> (Vec<String>, Option<String>) {
    let shown = r.draw();
    let heads = [T::StopCard, T::StopRoute, T::StopVendor].map(|t| ko(t).split('{').next());
    let is = |l: &&str| {
        l.contains(ko(T::StopEverything)) || heads.iter().flatten().any(|h| l.contains(h))
    };
    let all: Vec<_> = shown.lines().filter(is).collect();
    let plain = all.iter().map(|l| l.replace('▸', " ").trim().to_owned());
    let picked = all.iter().find(|l| l.contains('▸'));
    (plain.collect(), picked.map(|l| (*l).to_owned()))
}

#[track_caller]
fn pick(r: &mut Rig, text: &str) {
    for _ in 0..12 {
        if lines(r).1.is_some_and(|l| l.contains(text)) {
            return;
        }
        r.press(KeyCode::Down);
    }
    panic!("no line {text}:\n{}", r.draw());
}

/// Let the scripted news come while the clock of the person stands still.
#[track_caller]
fn news(r: &mut Rig) {
    let before = lines(r).0;
    r.advance(100.0);
    r.take_news();
    assert_ne!(lines(r).0, before, "no news:\n{}", r.draw());
}

/// Wait for the answer. The full stop goes on a way of its own and never makes the screen busy.
#[track_caller]
fn answered(r: &mut Rig) {
    r.until("the stop", |r| r.screen.notice() != Some(T::StopSent));
    r.idle();
}

/// What was asked to stop, and `all` for everything.
fn stopped(r: &Rig) -> Vec<String> {
    let requests = r.sent().into_iter();
    let stops = requests.filter_map(|q| match q.params {
        P::Stop { scope, target } => Some(target.unwrap_or(scope)),
        _ => None,
    });
    stops.collect()
}

/// The selected line, the news that take it away, and what of it.
fn gone() -> Vec<(&'static str, &'static str, Vec<Value>)> {
    let none = Value::Null;
    vec![
        ("card removed", "C00015", vec![removed("C00015")]),
        (
            "card merged",
            "C00015",
            vec![change("C00015", "state", json!("merged"))],
        ),
        ("card stopped", "C00015", vec![stops("card", &["C00015"])]),
        (
            "route",
            "agy-build",
            vec![change("C00015", "route", none.clone())],
        ),
        (
            "vendor",
            "Anthropic",
            vec![change("C00012", "model", none.clone())],
        ),
        (
            "last line",
            "Google",
            vec![
                change("C00015", "model", none.clone()),
                change("C00016", "model", none),
            ],
        ),
        ("everything", ko(T::StopEverything), vec![stops("all", &[])]),
    ]
}

#[test]
fn a_line_that_is_gone_leaves_nothing_selected() {
    let mut cases = Vec::new();
    for size in [(48, 45), (120, 45)] {
        for (case, line, events) in gone() {
            for before in WAITS {
                cases.push((size, case, line, events.clone(), before));
            }
        }
    }
    let wrong = side_by_side(cases, |(size, case, line, events, before)| {
        let mut wrong = Vec::new();
        let mut data = data();
        after(&mut data, &events);
        let mut r = Rig::home(&data);
        r.size = size;
        r.key('s');
        pick(&mut r, line);
        r.settle();
        news(&mut r);
        wait(&mut r, before);
        let picked = lines(&mut r).1;
        let told = r.screen.notice();
        r.enter();
        answered(&mut r);
        let sent = stopped(&r);
        if picked.is_some() || told != Some(T::RowGone) || !sent.is_empty() {
            wrong.push(format!(
                "{size:?} {case} +{before}: selected {:?} told {told:?} sent {sent:?}",
                picked.map(|l| l.trim().to_owned())
            ));
            return wrong;
        }
        assert_eq!(r.screen.notice(), Some(T::RowGone));
        // The arrows go to the place where it stood, and Enter works again.
        r.press(KeyCode::Down);
        let first = lines(&mut r);
        assert!(first.1.is_some(), "{case}");
        r.settle();
        r.enter();
        r.until("a stop", |r| stopped(r).len() == 1);
        let want = match case {
            "route" => "agy-test",
            "vendor" => "google",
            "last line" => "anthropic",
            "everything" => "C00012",
            _ => "C00016",
        };
        assert_eq!(stopped(&r), [want], "{case}");
        wrong
    });
    assert!(wrong.is_empty(), "{} {wrong:#?}", wrong.len());
}

/// The selected line is still there, on another place or on the same one.
#[test]
fn a_line_that_stays_is_the_selected_one() {
    let none = Value::Null;
    let cases = [
        ("above", "C00016", "C00016", vec![removed("C00012")]),
        ("above", "agy-test", "agy-test", vec![removed("C00015")]),
        ("above", "Google", "google", vec![removed("C00012")]),
        ("below", "C00012", "C00012", vec![removed("C00016")]),
        (
            "moved",
            "C00015",
            "C00015",
            vec![change("C00012", "attempt_id", none)],
        ),
        (
            "everything",
            ko(T::StopEverything),
            "all",
            vec![removed("C00012")],
        ),
    ];
    let mut runs = Vec::new();
    for (case, line, id, events) in cases {
        for before in WAITS {
            runs.push((case, line, id, events.clone(), before));
        }
    }
    let wrong = side_by_side(runs, |(case, line, id, events, before)| {
        let mut data = data();
        after(&mut data, &events);
        let mut r = Rig::home(&data);
        r.key('s');
        pick(&mut r, line);
        r.settle();
        news(&mut r);
        wait(&mut r, before);
        assert!(lines(&mut r).1.unwrap().contains(line), "{case} {line}");
        assert_eq!(r.screen.notice(), None, "{case} {line}");
        r.enter();
        answered(&mut r);
        // The full stop never waits. Everything else has to stand there to be read first.
        let early = before < 750 && id != "all";
        let want: &[&str] = if early { &[] } else { &[id] };
        assert_eq!(stopped(&r), want, "{case} {line} +{before}");
        if early {
            assert_eq!(r.screen.notice(), Some(T::Changed), "{case} {line}");
        }
        Vec::new()
    });
    assert!(wrong.is_empty());
}

/// The usual way: Enter stops a line, and the line leaves for it.
#[test]
fn a_second_enter_does_not_stop_the_next_line() {
    let mut cases = Vec::new();
    for (line, id, scope) in [
        ("C00015", "C00015", "card"),
        ("agy-build", "agy-build", "offering"),
        ("Google", "google", "vendor"),
    ] {
        for with_answer in [true, false] {
            for before in WAITS {
                cases.push((line, id, scope, with_answer, before));
            }
        }
    }
    let wrong = side_by_side(cases, |(line, id, scope, with_answer, before)| {
        let mut data = data();
        if with_answer {
            data["responses"][0]["events"] = json!([stops(scope, &[id])]);
        } else {
            data["responses"][0]["response"]["status"] = json!("accepted");
            after(&mut data, &[stops(scope, &[id])]);
        }
        let mut r = Rig::home(&data);
        r.key('s');
        pick(&mut r, line);
        r.settle();
        let old = lines(&mut r).0;
        r.enter();
        r.until("the answer", |r| {
            !r.sent().is_empty() && !matches!(r.screen.notice(), None | Some(T::Loading))
        });
        if with_answer {
            r.take_news();
        } else {
            news(&mut r);
        }
        let case = format!("{line} with answer {with_answer} +{before}");
        assert_ne!(lines(&mut r).0, old, "{case}");
        // It says what became of the stop, and not that something went missing.
        let told = r.screen.notice();
        assert_ne!(told, Some(T::RowGone), "{case}");
        assert!(!with_answer || told == Some(T::Done), "{case} {told:?}");
        assert_eq!(lines(&mut r).1, None, "{case}");
        wait(&mut r, before);
        r.enter();
        answered(&mut r);
        assert_eq!(stopped(&r), [id], "{case}");
        // An Enter so soon can be the first one held down, and may say nothing.
        if before >= 750 {
            assert_eq!(r.screen.notice(), Some(T::RowGone), "{case}");
        }
        Vec::new()
    });
    assert!(wrong.is_empty());
}

/// The page of what can be stopped, by the menu of all commands.
#[track_caller]
fn stop_by_menu(r: &mut Rig) {
    r.event(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    for _ in 0..30 {
        let shown = r.draw();
        let on = |l: &str| l.contains('▸') && l.contains(ko(T::CmdStop));
        if shown.lines().any(on) {
            return r.enter();
        }
        r.press(KeyCode::Down);
    }
    panic!("no such command:\n{}", r.draw());
}

/// A goal with three questions beside the cards. The home was left with this card selected, for
/// the page of the goal.
#[track_caller]
fn on_questions(news: &[Value]) -> Rig {
    let mut data = scenario("s0_three_questions");
    let asked = data["script"].as_array().unwrap().iter();
    let asked = asked.map(|step| &step["event"]);
    let mut session = asked
        .filter(|e| e["kind"] == "phase0_update" && e["session"]["phase"] == "questioning")
        .map(|e| e["session"].clone());
    let session = session.next_back().unwrap();
    data["snapshot"]["phase0"] = json!([session]);
    data["snapshot"]["goals"][0]["phase"] = json!("questioning");
    data["snapshot"]["cards"] = self::data()["snapshot"]["cards"].clone();
    after(&mut data, news);
    let mut r = Rig::home(&data);
    if r.screen.open_goal().is_some() {
        r.key('g');
        r.settle();
    }
    for _ in 0..8 {
        if r.draw().contains("C00015▸") {
            break;
        }
        if !r.draw().contains("C00012▸") {
            r.press(KeyCode::Tab);
        } else {
            r.press(KeyCode::Down);
        }
    }
    assert!(r.draw().contains("C00015▸"), "{}", r.draw());
    r.key('g');
    r.settle();
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r
}

/// The answer to a question of the goal comes while the page of what can be stopped is open. It
/// leads to the next question of the goal, and to no other line of this page.
#[test]
fn a_late_answer_moves_no_line() {
    for there in [true, false] {
        let news: &[Value] = if there { &[] } else { &[removed("C00015")] };
        let mut r = on_questions(news);
        if !there {
            r.advance(100.0);
            r.take_news();
            r.refresh();
            r.settle();
        }
        r.wire.hold_answer.store(true, SeqCst);
        r.key('1');
        r.until("the request", |r| r.wire.waiting.load(SeqCst));
        stop_by_menu(&mut r);
        r.settle();
        let is = |r: &mut Rig| {
            let line = lines(r).1;
            assert_eq!(line.is_some(), there, "{line:?}");
            assert!(line.is_none_or(|l| l.contains("C00015")));
        };
        is(&mut r);
        r.wire.hold_answer.store(false, SeqCst);
        r.until("the answer", |r| !r.screen.busy());
        r.settle();
        is(&mut r);
        r.enter();
        answered(&mut r);
        let want: &[&str] = if there { &["C00015"] } else { &[] };
        assert_eq!(stopped(&r), want);
    }
}

/// The goal that was open before goes on, and a row of the home comes, under the open page.
#[test]
fn news_of_the_goal_below_move_no_line() {
    let phase = json!({
        "kind": "goal_phase", "goal_id": "G1", "phase": "blueprint", "prev": "questioning",
    });
    let item = data()["snapshot"]["todo"]["decide_now"][0].clone();
    let item = json!({"kind": "todo_upsert", "item": item});
    let mut cases = Vec::new();
    for events in [vec![item.clone()], vec![phase, item]] {
        for there in [true, false] {
            cases.push((events.clone(), there));
        }
    }
    let wrong = side_by_side(cases, |(mut events, there)| {
        let mut wrong = Vec::new();
        // The card above it leaves at the same time.
        let card = if there { "C00012" } else { "C00015" };
        events.push(removed(card));
        let mut r = on_questions(&events);
        stop_by_menu(&mut r);
        r.settle();
        assert!(lines(&mut r).1.unwrap().contains("C00015"));
        news(&mut r);
        r.settle();
        let line = lines(&mut r).1;
        r.enter();
        answered(&mut r);
        let sent = stopped(&r);
        let want: &[&str] = if there { &["C00015"] } else { &[] };
        let stands = line.as_ref().is_some_and(|l| l.contains("C00015"));
        if stands != there || line.is_some() != there || sent != want {
            let line = line.map(|l| l.trim().to_owned());
            wrong.push(format!(
                "{} news, there {there}: {line:?} sent {sent:?}",
                events.len()
            ));
        }
        wrong
    });
    assert!(wrong.is_empty(), "{wrong:#?}");
}

fn point(r: &mut Rig, kind: K, column: u16, row: u16) {
    let event = MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!r.screen.handle(Event::Mouse(event), r.now));
}

/// The home with the second card selected by the person, and then these cards and rows.
#[track_caller]
fn on_card_then(cards: &[&str]) -> Rig {
    let mut r = Rig::home(&data());
    r.press(KeyCode::Tab);
    r.press(KeyCode::Down);
    r.settle();
    assert!(r.draw().contains("C00015▸"), "{}", r.draw());
    let mut now = data();
    let all = now["snapshot"]["cards"].as_array_mut().unwrap();
    all.retain(|c| cards.contains(&c["card_id"].as_str().unwrap()));
    replace(&mut r, &now);
    r
}

fn replace(r: &mut Rig, now: &Value) {
    r.lose();
    *r.mock.lock().unwrap() = MockEngine::from_json(&now.to_string()).unwrap();
    r.reconnect();
    r.refresh();
    r.settle();
}

/// The first line that the person selects where nothing was selected has to stand there first,
/// whatever it stops. Nobody knows where the card of the home would stand, so it is the first
/// card, and the full stop only where no card is left.
#[test]
fn the_first_line_after_none_is_read_before_enter() {
    let mut cases = Vec::new();
    for (cards, line, id) in [
        (&["C00012", "C00016"][..], "C00012", "C00012"),
        (&[], ko(T::StopEverything), "all"),
    ] {
        for by in ["down", "up", "wheel", "wheel up"] {
            for before in [0, 749, 750] {
                cases.push((cards, line, id, by, before));
            }
        }
    }
    let wrong = side_by_side(cases, |(cards, line, id, by, before)| {
        let mut wrong = Vec::new();
        let mut r = on_card_then(cards);
        r.key('s');
        r.settle();
        assert_eq!(lines(&mut r).1, None);
        match by {
            "down" => r.press(KeyCode::Down),
            "up" => r.press(KeyCode::Up),
            "wheel" => point(&mut r, K::ScrollDown, 5, 5),
            _ => point(&mut r, K::ScrollUp, 5, 5),
        }
        let stands = lines(&mut r).1.unwrap();
        wait(&mut r, before);
        r.enter();
        let told = r.screen.notice();
        answered(&mut r);
        let sent = stopped(&r);
        let early = before < 750;
        let want: &[&str] = if early { &[] } else { &[id] };
        if !stands.contains(line) || sent != want || early && told != Some(T::Changed) {
            let stands = stands.trim();
            wrong.push(format!(
                "{by} +{before}: {stands} sent {sent:?} told {told:?}"
            ));
        }
        wrong
    });
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The engine takes each of these stops. Its news are the stops that are on, and this besides.
fn stopping(data: &mut Value, steps: &[(&str, Vec<Value>)]) {
    let mut on = Vec::new();
    let answers = steps.iter().map(|(id, more)| {
        on.push(*id);
        let mut events = vec![stops("card", &on)];
        events.extend(more.iter().cloned());
        json!({
            "match": {"action": "stop", "params": {"target": id}},
            "response": {"request_id": "", "status": "done"},
            "events": events,
        })
    });
    let mut answers: Vec<_> = answers.collect();
    answers.extend(data["responses"].as_array().unwrap().iter().cloned());
    data["responses"] = json!(answers);
}

/// Enter on the selected line, until the line is gone for it.
#[track_caller]
fn stop_here(r: &mut Rig) {
    let count = stopped(r).len();
    r.enter();
    r.until("a stop", |r| stopped(r).len() == count + 1);
    r.take_news();
    assert_eq!(lines(r).1, None, "the line stays:\n{}", r.draw());
    r.settle();
}

/// Who stops one card after another goes on from the place of the last one. Enter then stops the
/// line that stands selected, and everything only where nothing else is left.
#[test]
fn the_arrows_go_on_where_the_stopped_line_stood() {
    let bare = |mut data: Value| {
        for card in data["snapshot"]["cards"].as_array_mut().unwrap() {
            (card["route"], card["model"]) = (Value::Null, Value::Null);
        }
        data
    };
    let only = |mut data: Value| {
        let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
        cards.retain(|c| c["card_id"] == "C00015");
        data
    };
    let above = vec![removed("C00012")];
    let all = ko(T::StopEverything);
    let mut cases = Vec::new();
    for (case, data, card, more, line, id) in [
        ("middle", data(), "C00015", vec![], "C00016", "C00016"),
        (
            "last card",
            data(),
            "C00016",
            vec![],
            "agy-build",
            "agy-build",
        ),
        (
            "above went too",
            data(),
            "C00015",
            above,
            "agy-build",
            "agy-build",
        ),
        (
            "last line",
            bare(data()),
            "C00016",
            vec![],
            "C00015",
            "C00015",
        ),
        (
            "only card",
            only(data()),
            "C00015",
            vec![],
            "agy-build",
            "agy-build",
        ),
        (
            "nothing else",
            bare(only(data())),
            "C00015",
            vec![],
            all,
            "all",
        ),
    ] {
        for key in [KeyCode::Down, KeyCode::Up] {
            for before in [0, 749, 750] {
                cases.push((
                    case,
                    data.clone(),
                    card,
                    more.clone(),
                    line,
                    id,
                    key,
                    before,
                ));
            }
        }
    }
    let wrong = side_by_side(cases, |(case, data, card, more, line, id, key, before)| {
        let mut wrong = Vec::new();
        let mut data = data.clone();
        stopping(&mut data, &[(card, more.clone())]);
        let mut r = Rig::home(&data);
        r.key('s');
        pick(&mut r, card);
        r.settle();
        stop_here(&mut r);
        r.press(key);
        let stands = lines(&mut r).1.unwrap_or_default();
        wait(&mut r, before);
        r.enter();
        let told = r.screen.notice();
        answered(&mut r);
        let sent = stopped(&r);
        let early = before < 750;
        let want = if early { vec![card] } else { vec![card, id] };
        if !stands.contains(line) || sent != want || early && told != Some(T::Changed) {
            let stands = stands.trim();
            wrong.push(format!(
                "{case} {key:?} +{before}: {stands} sent {sent:?} told {told:?}"
            ));
        }
        wrong
    });
    assert!(wrong.is_empty(), "{} {wrong:#?}", wrong.len());
}

/// Everything was stopped, so its line is not there and the first card stands on top. The card
/// goes and the full stop is lifted, together or one after the other: the arrows start at a card
/// that is left, and not at the line of the full stop that came back.
#[test]
fn the_full_stop_that_comes_back_takes_no_place() {
    let lifted = || json!({"kind": "engine_health", "engine": data()["snapshot"]["engine"]});
    let step = |after: f64, event: Value| json!({"after_s": after, "event": event});
    let all = ko(T::StopEverything);
    // The selected card, and the card of the first arrow where one is left.
    let mut cases = Vec::new();
    for (cards, gone, first, id) in [
        (&CARDS[..], "C00012", "C00015", "C00015"),
        // The line that came back moves the place by one, still among the cards.
        (&CARDS[..], "C00015", "C00012", "C00012"),
        (&CARDS[..1], "C00012", all, "all"),
    ] {
        for order in ["together", "card first", "stop first"] {
            for by in ["down", "up", "wheel", "wheel up"] {
                let waits: &[u64] = match by {
                    "down" | "up" => &[0, 749, 750],
                    _ => &[750],
                };
                for &before in waits {
                    cases.push((cards, gone, first, id, order, by, before));
                }
            }
        }
    }
    let wrong = side_by_side(cases, |(cards, gone, first, id, order, by, before)| {
        let mut wrong = Vec::new();
        // It came back before the card went, so the place is the right one.
        let (first, id) = match (gone, order) {
            ("C00015", "stop first") => ("C00016", "C00016"),
            _ => (first, id),
        };
        let mut data = data();
        let own = data["snapshot"]["cards"].as_array_mut().unwrap();
        own.retain(|c| cards.contains(&c["card_id"].as_str().unwrap()));
        data["snapshot"]["engine"] = stops("all", &[])["engine"].clone();
        let (one, two) = match order {
            "together" => (100.0, 100.0),
            "card first" => (100.0, 200.0),
            _ => (200.0, 100.0),
        };
        let mut script = vec![step(one, removed(gone)), step(two, lifted())];
        script.sort_by_key(|e| e["after_s"].as_f64().unwrap() as i64);
        data["script"] = json!(script);
        let mut r = Rig::home(&data);
        r.key('s');
        let shown = r.draw();
        assert!(!shown.contains(all), "{shown}");
        pick(&mut r, gone);
        r.settle();
        for _ in 0..if order == "together" { 1 } else { 2 } {
            news(&mut r);
        }
        r.settle();
        assert_eq!(lines(&mut r).1, None);
        assert!(lines(&mut r).0.iter().any(|l| l.contains(all)));
        match by {
            "down" => r.press(KeyCode::Down),
            "up" => r.press(KeyCode::Up),
            "wheel" => point(&mut r, K::ScrollDown, 5, 5),
            _ => point(&mut r, K::ScrollUp, 5, 5),
        }
        let stands = lines(&mut r).1.unwrap_or_default();
        wait(&mut r, before);
        r.enter();
        answered(&mut r);
        let sent = stopped(&r);
        let want: &[&str] = if before < 750 { &[] } else { &[id] };
        if !stands.contains(first) || sent != want {
            wrong.push(format!(
                "{} cards, {gone} {order} {by} +{before}: {} sent {sent:?}",
                cards.len(),
                stands.trim()
            ));
        }
        wrong
    });
    assert!(wrong.is_empty(), "{} {wrong:#?}", wrong.len());
}

/// The person had selected the line of the full stop, and everything was stopped another way. Its
/// line comes back later, and nothing leads there but the person's own way up.
#[test]
fn the_full_stop_that_went_and_came_back_is_not_selected() {
    let mut data = data();
    let lifted = json!({"kind": "engine_health", "engine": data["snapshot"]["engine"]});
    data["script"] = json!([
        {"after_s": 100.0, "event": stops("all", &[])},
        {"after_s": 200.0, "event": lifted},
    ]);
    for back in [false, true] {
        let mut r = Rig::home(&data);
        r.key('s');
        pick(&mut r, ko(T::StopEverything));
        r.settle();
        news(&mut r);
        if back {
            r.settle();
            news(&mut r);
        }
        r.settle();
        assert_eq!(lines(&mut r).1, None);
        r.press(KeyCode::Down);
        let line = lines(&mut r).1.unwrap();
        assert!(line.contains("C00012"), "back {back}: {line}");
        r.settle();
        if back {
            r.press(KeyCode::Up);
            let line = lines(&mut r).1.unwrap();
            assert!(line.contains(ko(T::StopEverything)), "{line}");
        }
        r.enter();
        answered(&mut r);
        assert_eq!(stopped(&r), [if back { "all" } else { "C00012" }]);
    }
}

#[test]
fn cards_can_be_stopped_one_after_another() {
    let mut data = data();
    stopping(&mut data, &[("C00012", vec![]), ("C00015", vec![])]);
    let mut r = Rig::home(&data);
    r.key('s');
    pick(&mut r, "C00012");
    r.settle();
    stop_here(&mut r);
    for next in ["C00015", "C00016"] {
        r.press(KeyCode::Down);
        assert!(lines(&mut r).1.unwrap().contains(next));
        r.settle();
        if next == "C00015" {
            stop_here(&mut r);
        }
    }
    // From there the arrows go line by line, as always.
    r.press(KeyCode::Down);
    assert!(lines(&mut r).1.unwrap().contains("agy-build"));
    r.press(KeyCode::Up);
    r.settle();
    r.enter();
    answered(&mut r);
    assert_eq!(stopped(&r), CARDS);
}

/// Where a line was selected already, nothing waits longer than before.
#[test]
fn the_usual_keys_wait_no_longer() {
    let start = |keys: &[KeyCode]| {
        let mut r = Rig::home(&data());
        r.key('s');
        r.settle();
        for key in keys {
            r.press(*key);
            r.draw();
        }
        r.enter();
        answered(&mut r);
        stopped(&r)
    };
    assert_eq!(start(&[]), ["all"]);
    assert_eq!(start(&[KeyCode::Down]), ["C00012"]);
    assert_eq!(start(&[KeyCode::Down, KeyCode::Up]), ["all"]);
}

/// A click on this page selects nothing, so Enter after it stops nothing.
#[test]
fn a_click_selects_no_line_of_this_page() {
    let mut r = on_card_then(&["C00012"]);
    r.key('s');
    r.settle();
    let shown = r.draw();
    let at = |l: &str| l.contains(ko(T::StopEverything)) || l.contains("C00012");
    let rows = shown.lines().enumerate().filter(|(_, l)| at(l));
    let rows: Vec<_> = rows.map(|(y, _)| y as u16).collect();
    assert_eq!(rows.len(), 2);
    for row in rows {
        point(&mut r, K::Down(MouseButton::Left), 8, row);
        point(&mut r, K::Up(MouseButton::Left), 8, row);
        r.settle();
        assert_eq!(lines(&mut r).1, None);
        r.enter();
        answered(&mut r);
        assert!(stopped(&r).is_empty());
    }
}

/// The cards are all gone, and a row of the home is left. `s` does not stand on everything for
/// the person who was on a card, until the person selects the row.
#[test]
fn selecting_a_row_ends_what_was_meant_for_a_card() {
    let mut r = on_card_then(&[]);
    r.key('s');
    assert_eq!(lines(&mut r).1, None);
    assert_eq!(r.screen.notice(), Some(T::RowGone));
    let mut cases = Vec::new();
    for by in ["down", "up", "1", "wheel", "click", "tab"] {
        cases.push(by);
    }
    let wrong = side_by_side(cases, |by| {
        let mut r = on_card_then(&[]);
        match by {
            "down" => r.press(KeyCode::Down),
            "up" => r.press(KeyCode::Up),
            "1" => r.key('1'),
            "wheel" => point(&mut r, K::ScrollDown, 5, 5),
            "tab" => r.press(KeyCode::Tab),
            _ => {
                // Wherever the row of the home is: nothing else there can be selected.
                for row in 0..r.size.1 {
                    point(&mut r, K::Down(MouseButton::Left), 8, row);
                }
            }
        }
        r.settle();
        r.key('s');
        let line = lines(&mut r).1.unwrap_or_default();
        assert!(line.contains(ko(T::StopEverything)), "{by}: {line:?}");
        r.settle();
        r.enter();
        answered(&mut r);
        assert_eq!(stopped(&r), ["all"], "{by}");
        Vec::new()
    });
    assert!(wrong.is_empty());
}

/// `Tab` on a home without cards leads nowhere: the person stays on the rows.
#[test]
fn tab_without_cards_stays_on_the_rows() {
    let mut r = on_card_then(&[]);
    r.press(KeyCode::Down);
    r.press(KeyCode::Tab);
    r.key('s');
    let line = lines(&mut r).1.unwrap_or_default();
    assert!(line.contains(ko(T::StopEverything)), "{line:?}");
}

/// Every way for the person to select a card on a home without rows, and the card it selects.
const WAYS: [(&str, &str); 8] = [
    ("up", "C00012"),
    ("down", "C00015"),
    ("page up", "C00012"),
    ("page down", "C00016"),
    ("tab", "C00012"),
    ("click", "C00015"),
    ("wheel up", "C00012"),
    ("wheel down", "C00015"),
];

fn go(r: &mut Rig, way: &str) {
    match way {
        "up" => r.press(KeyCode::Up),
        "down" => r.press(KeyCode::Down),
        "page up" => r.press(KeyCode::PageUp),
        "page down" => r.press(KeyCode::PageDown),
        "tab" => r.press(KeyCode::Tab),
        "1" => r.key('1'),
        "wheel up" => point(r, K::ScrollUp, 5, 5),
        "wheel down" => point(r, K::ScrollDown, 5, 5),
        "click" => {
            let shown = r.draw();
            let y = shown.lines().position(|line| line.contains("C00015"));
            point(r, K::Down(MouseButton::Left), 5, y.unwrap() as u16);
        }
        "click anywhere" => {
            for row in 0..r.size.1 {
                point(r, K::Down(MouseButton::Left), 8, row);
            }
        }
        _ => unreachable!("{way}"),
    }
}

/// What becomes of the home after that: its cards go or are merged, a row comes, or both.
const TURNS: [&str; 4] = ["gone", "merged", "row", "row, gone"];

fn turned(turn: &str) -> Value {
    let mut now = data();
    if !turn.starts_with("row") {
        now["snapshot"]["todo"]["decide_now"] = json!([]);
    }
    let cards = now["snapshot"]["cards"].as_array_mut().unwrap();
    match turn {
        "merged" => cards.iter_mut().for_each(|c| c["state"] = json!("merged")),
        "row" => {}
        _ => cards.clear(),
    }
    now
}

/// A home with the three cards and no row, and then this turn of it, with the connection kept or
/// lost in between. The clock of the person stands still from the turn on.
#[track_caller]
fn chosen_then(way: Option<&str>, turn: &str, lost: bool, size: (u16, u16)) -> Rig {
    let mut data = data();
    let row = data["snapshot"]["todo"]["decide_now"][0].clone();
    data["snapshot"]["todo"]["decide_now"] = json!([]);
    let mut news = match turn {
        "gone" | "row, gone" => CARDS.map(removed).to_vec(),
        "merged" => CARDS.map(|c| change(c, "state", json!("merged"))).to_vec(),
        _ => Vec::new(),
    };
    if turn.starts_with("row") {
        news.push(json!({"kind": "todo_upsert", "item": row}));
    }
    after(&mut data, &news);
    let mut r = Rig::home(&data);
    r.size = size;
    // The home opens on the line of a new goal where nothing waits.
    if r.screen.cursor().is_some() {
        r.press(KeyCode::Esc);
    }
    r.settle();
    assert!(r.draw().contains("C00012▸"), "{}", r.draw());
    if let Some(way) = way {
        go(&mut r, way);
        r.settle();
    }
    if lost {
        r.lose();
        r.screen.home_mut().refresh(None);
        r.draw();
        *r.mock.lock().unwrap() = MockEngine::from_json(&turned(turn).to_string()).unwrap();
        r.reconnect();
    } else {
        r.advance(100.0);
        r.take_news();
    }
    r.refresh();
    r.draw();
    r
}

const PAUSES: [u64; 4] = [0, 749, 750, 1000];
const SIZES: [(u16, u16); 2] = [(48, 45), (120, 45)];

/// Whoever selected a card meant that card with `s`, whatever became of the home since. The stop
/// of everything is never what stands there in its place.
///
/// Every way meets every turn, with and without a loss. The pauses and the sizes are dealt out
/// over them: each turn meets every pause in every size, with and without a loss, and each way
/// meets every pause.
#[test]
fn a_chosen_card_is_never_exchanged_for_the_full_stop() {
    let mut cases = Vec::new();
    for (w, way) in WAYS.into_iter().enumerate() {
        for (t, turn) in TURNS.into_iter().enumerate() {
            for lost in [false, true] {
                let size = SIZES[(w / 4 + t + usize::from(lost)) % 2];
                cases.push((way, turn, lost, size, PAUSES[(w + t) % 4]));
            }
        }
    }
    let wrong = side_by_side(cases, |((way, card), turn, lost, size, pause)| {
        let mut r = chosen_then(Some(way), turn, lost, size);
        wait(&mut r, pause);
        r.key('s');
        let picked = lines(&mut r).1;
        let told = r.screen.notice();
        wait(&mut r, pause);
        r.enter();
        answered(&mut r);
        let sent = stopped(&r);
        let right = if turn == "row" {
            // Right after `s` the line can be too new for Enter.
            let none = pause < 750 && sent.is_empty();
            picked.as_ref().is_some_and(|l| l.contains(card)) && (none || sent == [card])
        } else {
            let said = [Some(T::RowGone), Some(T::Changed)].contains(&told);
            picked.is_none() && said && sent.is_empty()
        };
        let case = format!("{way}, {turn}, lost {lost}, {size:?} +{pause}");
        let what = format!("{case}: {picked:?} {told:?} {sent:?}");
        if right { Vec::new() } else { vec![what] }
    });
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
}

/// The first card is marked by itself. Without a choice of the person `s` is about everything.
#[test]
fn without_a_chosen_card_the_menu_starts_at_everything() {
    let mut cases = Vec::new();
    for turn in TURNS {
        for lost in [false, true] {
            for size in SIZES {
                cases.push((turn, lost, size));
            }
        }
    }
    let wrong = side_by_side(cases, |(turn, lost, size)| {
        let mut r = chosen_then(None, turn, lost, size);
        wait(&mut r, 1000);
        r.key('s');
        let line = lines(&mut r).1.unwrap_or_default();
        let at = format!("{turn}, lost {lost}, {size:?}: {line:?}");
        assert!(line.contains(ko(T::StopEverything)), "{at}");
        r.settle();
        r.enter();
        answered(&mut r);
        assert_eq!(stopped(&r), ["all"], "{at}");
        Vec::new()
    });
    assert!(wrong.is_empty());
}

/// The row that came is the person's choice from the moment it is selected by hand.
#[test]
fn a_row_chosen_after_the_card_ends_what_was_meant_for_it() {
    let mut cases = Vec::new();
    for by in [
        "down",
        "up",
        "wheel down",
        "wheel up",
        "1",
        "click anywhere",
    ] {
        for turn in ["row", "row, gone"] {
            cases.push((by, turn));
        }
    }
    let wrong = side_by_side(cases, |(by, turn)| {
        let mut r = chosen_then(Some("down"), turn, false, SIZES[1]);
        wait(&mut r, 750);
        if by == "click anywhere" && turn == "row" {
            // Only the row: the cards below it can be clicked too.
            let y = r.draw().lines().position(|line| line.contains("C00014"));
            point(&mut r, K::Down(MouseButton::Left), 8, y.unwrap() as u16);
        } else {
            go(&mut r, by);
        }
        r.settle();
        r.key('s');
        let line = lines(&mut r).1.unwrap_or_default();
        assert!(
            line.contains(ko(T::StopEverything)),
            "{by}, {turn}: {line:?}"
        );
        Vec::new()
    });
    assert!(wrong.is_empty());
}

/// A key that was on its way to the cards when the row came selects no row.
#[test]
fn a_move_meant_for_the_cards_selects_no_new_row() {
    let mut cases = Vec::new();
    for by in [
        "down",
        "up",
        "page down",
        "page up",
        "wheel down",
        "wheel up",
    ] {
        for turn in ["row", "row, gone"] {
            for pause in [0, 749] {
                cases.push((by, turn, pause));
            }
        }
    }
    let wrong = side_by_side(cases, |(by, turn, pause)| {
        let at = format!("{by}, {turn} +{pause}");
        let mut r = chosen_then(Some("down"), turn, false, SIZES[1]);
        wait(&mut r, pause);
        go(&mut r, by);
        assert_eq!(r.screen.notice(), Some(T::Changed), "{at}");
        r.settle();
        r.key('s');
        let line = lines(&mut r).1;
        if turn == "row" {
            assert!(line.is_some_and(|l| l.contains("C00015")), "{at}");
        } else {
            assert_eq!(line, None, "{at}");
        }
        Vec::new()
    });
    assert!(wrong.is_empty());
}

/// Nothing is there to select, so no key ends what was meant for the card.
#[test]
fn keys_on_an_empty_home_forget_no_card() {
    let mut cases = Vec::new();
    for (way, _) in WAYS {
        let by = if way == "click" {
            "click anywhere"
        } else {
            way
        };
        for lost in [false, true] {
            cases.push((by, lost));
        }
    }
    let wrong = side_by_side(cases, |(by, lost)| {
        let mut r = chosen_then(Some("down"), "gone", lost, SIZES[1]);
        wait(&mut r, 1000);
        go(&mut r, by);
        r.settle();
        r.key('s');
        assert_eq!(lines(&mut r).1, None, "{by}, lost {lost}");
        r.settle();
        r.enter();
        answered(&mut r);
        assert!(stopped(&r).is_empty(), "{by}, lost {lost}");
        Vec::new()
    });
    assert!(wrong.is_empty());
}

/// The home was drawn from the status file before the engine answered.
#[cfg(unix)]
mod status_file {
    use super::*;
    use orch_client::local::{Card, Status};
    use orch_contract::CardState;

    fn status(cards: &[&str], goal: &str) -> Status {
        let card = |id: &&str| Card {
            id: (*id).into(),
            harness: Some("claude".into()),
            goal: goal.into(),
            repo: "R1".into(),
            title: "Test".into(),
            kind: "build".into(),
            state: CardState::Ready,
            worker: None,
            hold: None,
            blocked: None,
        };
        Status {
            installation: (1, 2),
            p0: None,
            paused: false,
            stopped: false,
            stopped_vendors: 0,
            stopped_offerings: 0,
            last_denial: None,
            cards: cards.iter().map(card).collect(),
        }
    }

    /// The operating screen whose home has only read the status file so far. The engine has these
    /// cards, and no row above them.
    fn first_seen(status: &Status, cards: &[&str]) -> Rig {
        let mut data = data();
        data["snapshot"]["todo"] = json!({"decide_now": [], "fyi": []});
        let all = data["snapshot"]["cards"].as_array_mut().unwrap();
        all.retain(|c| cards.contains(&c["card_id"].as_str().unwrap()));
        let mut r = Rig::start(&data, 0.0, OPERATE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(!r.screen.home_mut().key(enter));
        if r.screen.open_goal().is_some() || r.screen.cursor().is_some() {
            r.press(KeyCode::Esc);
        }
        r.screen.home_mut().refresh_local(status);
        r.settle();
        r
    }

    #[test]
    fn its_first_card_is_still_selected_when_the_engine_answers() {
        // Without a goal in the file, the number alone says which card it is.
        for goal in ["G3", ""] {
            let status = status(&CARDS, goal);
            let mut r = first_seen(&status, &CARDS);
            assert!(r.draw().contains("C00012▸"), "{goal:?}\n{}", r.draw());
            r.refresh();
            r.settle();
            assert!(r.draw().contains("C00012▸"), "{goal:?}\n{}", r.draw());
            r.key('s');
            assert!(lines(&mut r).1.unwrap().contains("C00012"), "{goal:?}");
            r.press(KeyCode::Esc);
            r.settle();
            r.enter();
            assert!(r.draw().contains("작업 보기 C00012"), "{goal:?}");
            r.press(KeyCode::Esc);

            // The card that the person selected on the first home stays too, there and back.
            let mut r = first_seen(&status, &CARDS);
            r.press(KeyCode::Down);
            assert!(r.draw().contains("C00015▸"), "{goal:?}\n{}", r.draw());
            r.refresh();
            assert!(r.draw().contains("C00015▸"), "{goal:?}\n{}", r.draw());
            r.screen.home_mut().refresh_local(&status);
            assert!(r.draw().contains("C00015▸"), "{goal:?}\n{}", r.draw());
            r.refresh();
            assert!(r.draw().contains("C00015▸"), "{goal:?}\n{}", r.draw());
        }
    }

    #[test]
    fn a_card_that_only_the_file_had_leaves_nothing_selected() {
        // In the file the card belongs to another goal, or the engine has it no more.
        for (goal, cards) in [("G9", &CARDS[..]), ("G3", &CARDS[1..]), ("", &CARDS[1..])] {
            let mut r = first_seen(&status(&CARDS, goal), cards);
            assert!(r.draw().contains("C00012▸"));
            r.refresh();
            r.settle();
            let shown = r.draw();
            assert!(!shown.contains('▸'), "{goal:?}\n{shown}");
            r.enter();
            assert_eq!(r.screen.notice(), Some(T::RowGone), "{goal:?}");
            assert!(r.none_sent());
        }
    }

    #[test]
    fn an_empty_file_selects_the_first_card_of_the_engine() {
        let mut r = first_seen(&status(&[], ""), &CARDS);
        r.refresh();
        assert!(r.draw().contains("C00012▸"), "{}", r.draw());
    }
}
