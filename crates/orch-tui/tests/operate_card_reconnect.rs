//! The selected card of the home over a lost connection: it stays where it is still there, and no
//! other card takes its place where it is not (DESIGN.md §26.11).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use orch_contract::ActionParams as P;
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, time::Duration};

const FIRST: &str = "C00012";
const SECOND: &str = "C00015";
const WAITS: [u64; 4] = [0, 749, 750, 5000];
const SIZES: [(u16, u16); 3] = [(48, 45), (100, 45), (120, 45)];

/// `home_running` with these cards in this order, with or without a row above them.
fn data(rows: bool, cards: &[&str]) -> Value {
    let mut data = scenario("home_running");
    let all = data["snapshot"]["cards"].as_array().unwrap().clone();
    let card = |id: &&str| all.iter().find(|c| c["card_id"] == **id).unwrap().clone();
    data["snapshot"]["cards"] = cards.iter().map(card).collect();
    let row = data["snapshot"]["todo"]["decide_now"][0].clone();
    let kept = if rows { json!([row]) } else { json!([]) };
    data["snapshot"]["todo"] = json!({"decide_now": kept, "fyi": []});
    data["script"] = json!([]);
    data
}

/// The same cards by number, in another goal.
fn of_another_goal(rows: bool) -> Value {
    let text = data(rows, &[FIRST, SECOND]).to_string();
    serde_json::from_str(&text.replace("\"G3\"", "\"G9\"")).unwrap()
}

/// How the home met the loss.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Loss {
    /// It was on the screen, empty.
    Seen,
    /// Another page hid it.
    Hidden,
    /// It was over before the next drawing.
    Short,
    /// The connection went twice, and the feed said so more than once.
    Twice,
}
const LOSSES: [Loss; 4] = [Loss::Seen, Loss::Hidden, Loss::Short, Loss::Twice];

fn wait(r: &mut Rig, millis: u64) {
    r.now += Duration::from_millis(millis);
}

fn lose(r: &mut Rig) {
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
}

fn back(r: &mut Rig) {
    r.wire.down.store(false, SeqCst);
    r.until("a connection", |r| r.screen.connected());
}

fn replace(r: &Rig, now: &Value) {
    *r.mock.lock().unwrap() = MockEngine::from_json(&now.to_string()).unwrap();
}

/// Lose the connection and come back to `now`. The person's clock stands still after that.
fn reconnect(r: &mut Rig, loss: Loss, now: &Value) {
    if loss == Loss::Hidden {
        r.key('t');
        r.draw();
    }
    lose(r);
    if loss != Loss::Short {
        r.screen.home_mut().refresh(None);
        r.draw();
        wait(r, 5000);
        r.draw();
    }
    if loss == Loss::Twice {
        back(r);
        r.refresh();
        r.draw();
        lose(r);
        for _ in 0..2 {
            r.screen.home_mut().refresh(None);
            r.draw();
        }
    }
    replace(r, now);
    back(r);
    r.refresh();
    r.draw();
    if loss == Loss::Hidden {
        r.press(KeyCode::Esc);
        r.draw();
    }
}

/// The home with this card selected by the person.
#[track_caller]
fn on_card(rows: bool, card: &str, size: (u16, u16)) -> Rig {
    on_card_of(&data(rows, &[FIRST, SECOND]), rows, card, size)
}

#[track_caller]
fn on_card_of(data: &Value, rows: bool, card: &str, size: (u16, u16)) -> Rig {
    let mut r = Rig::home(data);
    r.size = size;
    r.settle();
    if rows {
        r.press(KeyCode::Tab);
    }
    r.press(KeyCode::Down);
    if card == FIRST {
        r.press(KeyCode::Up);
    }
    r.settle();
    wait(&mut r, 5000);
    let shown = r.draw();
    assert_eq!(picked(&shown), Some(card), "{shown}");
    r
}

fn picked(shown: &str) -> Option<&'static str> {
    let is = |id: &&str| shown.contains(&format!("{id}▸"));
    [FIRST, SECOND].into_iter().find(is)
}

/// The line that is selected on the page of what can be stopped.
fn target(r: &mut Rig) -> Option<String> {
    let shown = r.draw();
    assert!(shown.contains(ko(T::StopEverything)), "{shown}");
    let line = shown.lines().find(|l| l.contains('▸'))?;
    Some(line.to_owned())
}

fn opened(r: &mut Rig) -> Option<&'static str> {
    let shown = r.draw();
    let is = |id: &&str| shown.contains(&format!("작업 보기 {id}"));
    [FIRST, SECOND].into_iter().find(is)
}

/// The cards that a request was sent to stop, and `all` for everything.
fn stopped(r: &Rig) -> Vec<String> {
    let of = |q: orch_contract::ActionRequest| match q.params {
        P::Stop { scope, target } => target.unwrap_or(scope),
        other => panic!("{other:?}"),
    };
    r.sent().into_iter().map(of).collect()
}

#[test]
fn the_selected_card_stays_in_any_order() {
    let mut wrong = Vec::new();
    for (rows, size) in [true, false]
        .into_iter()
        .zip([SIZES; 2])
        .flat_map(|(rows, sizes)| sizes.map(|size| (rows, size)))
    {
        for loss in LOSSES {
            for card in [FIRST, SECOND] {
                for order in [[FIRST, SECOND], [SECOND, FIRST]] {
                    let case = format!("{rows} {size:?} {loss:?} {card} {order:?}");
                    let mut r = on_card(rows, card, size);
                    reconnect(&mut r, loss, &data(rows, &order));
                    let shown = r.draw();
                    let at = order.map(|id| shown.find(id));
                    assert!(at[0] < at[1], "{case}\n{shown}");
                    if picked(&shown) != Some(card) {
                        wrong.push(format!("{case}: selected {:?}", picked(&shown)));
                        continue;
                    }
                    r.enter();
                    assert_eq!(opened(&mut r), Some(card), "{case}");
                    assert!(r.none_sent(), "{case}");
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} {wrong:#?}", wrong.len());
}

/// `s` takes the card along, and Enter needs the time to read it.
#[test]
fn s_stops_the_selected_card_and_no_other() {
    let mut wrong = Vec::new();
    for rows in [true, false] {
        for loss in LOSSES {
            for before in WAITS {
                for (after, sends) in [(0, false), (749, false), (750, true)] {
                    let mut r = on_card(rows, SECOND, (100, 45));
                    reconnect(&mut r, loss, &data(rows, &[FIRST, SECOND]));
                    wait(&mut r, before);
                    r.key('s');
                    let line = target(&mut r).unwrap_or_default();
                    wait(&mut r, after);
                    r.enter();
                    r.idle();
                    let want: &[&str] = if sends { &[SECOND] } else { &[] };
                    if !line.contains(SECOND) || stopped(&r) != want {
                        let sent = stopped(&r);
                        wrong.push(format!(
                            "{rows} {loss:?} +{before} +{after}: {line} {sent:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} {wrong:#?}", wrong.len());
}

/// Nothing is selected on the page of what can be stopped, and Enter stops nothing until the
/// person selects a line.
#[track_caller]
fn stops_nothing(r: &mut Rig, told: T) {
    for wait_for in [0, 750, 5000] {
        assert_eq!(target(r), None, "{}", r.draw());
        assert_eq!(r.screen.notice(), Some(told), "{}", r.draw());
        wait(r, wait_for);
        r.enter();
        r.idle();
        assert!(r.none_sent(), "+{wait_for}: {:?}", r.sent());
        if wait_for > 0 {
            assert_eq!(r.screen.notice(), Some(T::RowGone));
        }
        if told != T::RowGone {
            break;
        }
    }
    r.press(KeyCode::Down);
    // The arrows start at a card, and not at the line that stops everything.
    let line = target(r).unwrap();
    assert!(line.contains(FIRST), "{line}");
}

/// The card is gone, or its number belongs to another goal now. Nothing is selected until the
/// person selects something.
#[test]
fn a_card_that_is_gone_leaves_nothing_selected() {
    for rows in [true, false] {
        for size in SIZES {
            for loss in LOSSES {
                for now in [data(rows, &[FIRST]), of_another_goal(rows)] {
                    let waits = match (size.0, loss) {
                        (100, Loss::Seen | Loss::Short) => &WAITS[..],
                        (100, _) | (_, Loss::Seen) => &[0],
                        _ => continue,
                    };
                    for &before in waits {
                        let goal = &now["snapshot"]["cards"][0]["goal_id"];
                        let case = format!("{rows} {size:?} {loss:?} {goal} +{before}");
                        let mut r = on_card(rows, SECOND, size);
                        reconnect(&mut r, loss, &now);
                        wait(&mut r, before);
                        assert_eq!(picked(&r.draw()), None, "{case}");
                        if before % 2 == 0 {
                            r.enter();
                            assert_eq!(r.screen.notice(), Some(T::RowGone), "{case}");
                            assert_eq!(opened(&mut r), None, "{case}");
                            // Another press, and not the same one held down.
                            wait(&mut r, 750);
                        }
                        r.key('s');
                        stops_nothing(&mut r, T::RowGone);
                        r.press(KeyCode::Esc);
                        // The arrows select a card, and the keys work again.
                        r.press(KeyCode::Down);
                        assert_eq!(picked(&r.draw()), Some(FIRST), "{case}");
                        r.key('s');
                        assert!(target(&mut r).unwrap().contains(FIRST), "{case}");
                        assert!(r.none_sent());
                    }
                }
            }
        }
    }
}

/// The card merged, so that it cannot be stopped any more, or it left the table: while the home
/// was shown, or over a loss.
#[test]
fn s_never_stands_on_everything_for_a_card() {
    for rows in [true, false] {
        for lost in [false, true] {
            for (by_menu, gone) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut now = data(rows, &[FIRST, SECOND]);
                let card = &mut now["snapshot"]["cards"][1];
                card["state"] = json!("merged");
                let mut event = json!({"kind": "card_upsert", "card": card});
                if gone {
                    now = data(rows, &[FIRST]);
                    event = json!({"kind": "card_removed", "card_id": SECOND});
                }
                let mut before = data(rows, &[FIRST, SECOND]);
                before["script"] = json!([{"after_s": 100.0, "event": event}]);
                let mut r = on_card_of(&before, rows, SECOND, (100, 45));
                if lost {
                    reconnect(&mut r, Loss::Seen, &now);
                } else {
                    let polls = r.wire.polls.load(SeqCst);
                    r.advance(100.0);
                    r.until("the news", |r| r.wire.polls.load(SeqCst) > polls + 3);
                    r.refresh();
                    r.settle();
                }
                if by_menu {
                    stop_by_menu(&mut r);
                } else {
                    r.key('s');
                }
                stops_nothing(&mut r, T::RowGone);
            }
        }
    }
}

/// The page of what can be stopped, by the menu of all commands.
#[track_caller]
fn stop_by_menu(r: &mut Rig) {
    r.event(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    for _ in 0..30 {
        let shown = r.draw();
        let on = |l: &str| l.contains('▸') && l.contains(ko(T::CmdStop));
        if shown.lines().any(on) {
            r.enter();
            wait(r, 750);
            return;
        }
        r.press(KeyCode::Down);
    }
    panic!("no such command:\n{}", r.draw());
}

#[test]
fn the_menu_of_commands_leads_to_the_same_card() {
    for loss in LOSSES {
        let mut r = on_card(true, SECOND, (100, 45));
        reconnect(&mut r, loss, &data(true, &[FIRST, SECOND]));
        stop_by_menu(&mut r);
        assert!(target(&mut r).unwrap().contains(SECOND), "{loss:?}");
        wait(&mut r, 750);
        r.enter();
        r.idle();
        assert_eq!(stopped(&r), [SECOND], "{loss:?}");
    }
}

/// The engine started again, with or without a loss that the home was drawn in.
#[test]
fn the_selected_card_stays_over_a_restart() {
    for rows in [true, false] {
        for loss in LOSSES {
            for (cards, stays) in [(&[FIRST, SECOND][..], true), (&[FIRST], false)] {
                let mut now = data(rows, cards);
                assert_eq!(now["snapshot"]["run_id"], "run-1");
                now["snapshot"]["run_id"] = json!("run-2");
                let mut r = on_card(rows, SECOND, (100, 45));
                reconnect(&mut r, loss, &now);
                let shown = r.draw();
                assert_eq!(picked(&shown), stays.then_some(SECOND), "{loss:?}\n{shown}");
                r.key('s');
                if stays {
                    assert!(target(&mut r).unwrap().contains(SECOND));
                } else {
                    stops_nothing(&mut r, T::RowGone);
                }
            }
        }
    }
}

/// Nothing can be selected on the empty home, so no key there moves the person elsewhere.
#[test]
fn keys_during_the_loss_change_no_focus() {
    use KeyCode::{Down, PageDown, PageUp, Tab, Up};
    for on_cards in [true, false] {
        for key in [Tab, Up, Down, PageUp, PageDown] {
            let now = data(true, &[FIRST, SECOND]);
            let mut r = if on_cards {
                on_card(true, SECOND, (100, 45))
            } else {
                let mut r = Rig::home(&now);
                r.settle();
                r
            };
            lose(&mut r);
            r.screen.home_mut().refresh(None);
            r.draw();
            r.press(key);
            back(&mut r);
            r.refresh();
            let shown = r.draw();
            let to_rows = shown.contains(ko(T::HomeToRows));
            assert_eq!(to_rows, on_cards, "{on_cards} {key:?}\n{shown}");
            assert_eq!(
                picked(&shown),
                on_cards.then_some(SECOND),
                "{key:?}\n{shown}"
            );
        }
    }
}

/// The work of the card was open all the time, over the home or beside it.
#[test]
fn the_card_under_its_open_work_stays_selected() {
    for width in [119, 120] {
        let mut r = on_card(true, SECOND, (width, 45));
        r.enter();
        assert_eq!(opened(&mut r), Some(SECOND));
        lose(&mut r);
        r.screen.home_mut().refresh(None);
        r.draw();
        back(&mut r);
        r.refresh();
        let shown = r.draw();
        let beside = (width == 120).then_some(SECOND);
        assert_eq!(picked(&shown), beside, "{width}\n{shown}");
        r.press(KeyCode::Esc);
        assert_eq!(picked(&r.draw()), Some(SECOND), "{width}");
    }
}

/// The table is longer than the window. The selected card is still in view, and the arrows go on
/// from it.
#[test]
fn a_card_far_down_stays_in_view() {
    let mut data = data(true, &[FIRST, SECOND]);
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    let more = cards[1].clone();
    for n in 100..130 {
        let mut card = more.clone();
        card["card_id"] = json!(format!("C00{n}"));
        cards.push(card);
    }
    let mut r = Rig::home(&data);
    r.size = (100, 30);
    r.settle();
    r.press(KeyCode::Tab);
    for _ in 0..21 {
        r.press(KeyCode::Down);
        r.draw();
    }
    assert!(r.draw().contains("C00119▸"), "{}", r.draw());
    reconnect(&mut r, Loss::Seen, &data);
    assert!(r.draw().contains("C00119▸"), "{}", r.draw());
    r.press(KeyCode::Down);
    assert!(r.draw().contains("C00120▸"), "{}", r.draw());
}

/// The last row went with the loss, so the keys fell to a card that the person never chose.
#[test]
fn a_card_that_the_keys_fell_to_is_not_taken_at_once() {
    let mut wrong = Vec::new();
    for loss in [Loss::Seen, Loss::Hidden, Loss::Twice] {
        for (before, takes) in [(0, false), (749, false), (750, true)] {
            for key in ['s', '\n'] {
                let mut r = Rig::home(&data(true, &[FIRST, SECOND]));
                r.settle();
                wait(&mut r, 5000);
                reconnect(&mut r, loss, &data(false, &[FIRST, SECOND]));
                wait(&mut r, before);
                if key == 's' {
                    r.key('s');
                    if takes {
                        assert!(target(&mut r).unwrap().contains(FIRST), "{loss:?}");
                    } else {
                        stops_nothing(&mut r, T::Changed);
                    }
                    continue;
                }
                r.enter();
                let page = opened(&mut r).is_some();
                let told = r.screen.notice() == Some(T::Changed);
                if (page, told) != (takes, !takes) {
                    wrong.push(format!("{loss:?} +{before}: page {page} told {told}"));
                }
                assert!(r.none_sent());
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The page of what can be stopped was open all the time.
#[test]
fn an_open_stop_page_selects_no_other_row() {
    let mut wrong = Vec::new();
    let gone = [data(false, &[FIRST]), of_another_goal(false)];
    let kept = [data(false, &[FIRST, SECOND]), data(false, &[SECOND, FIRST])];
    for size in SIZES {
        for times in [1, 2] {
            for (now, stays) in gone
                .iter()
                .map(|d| (d, false))
                .chain(kept.iter().map(|d| (d, true)))
            {
                for before in WAITS {
                    let mut r = on_card(false, SECOND, size);
                    r.key('s');
                    r.settle();
                    assert!(target(&mut r).unwrap().contains(SECOND));
                    for _ in 0..times {
                        lose(&mut r);
                        r.screen.home_mut().refresh(None);
                        r.draw();
                        wait(&mut r, 5000);
                        replace(&r, now);
                        back(&mut r);
                        r.refresh();
                        r.draw();
                    }
                    wait(&mut r, before);
                    let line = target(&mut r);
                    r.enter();
                    r.idle();
                    let goal = &now["snapshot"]["cards"][0]["goal_id"];
                    let case = format!("{size:?} x{times} {goal} stays {stays} +{before}");
                    let sent = stopped(&r);
                    let right = if stays {
                        let want: &[&str] = if before < 750 { &[] } else { &[SECOND] };
                        line.as_ref().is_some_and(|l| l.contains(SECOND)) && sent == want
                    } else {
                        line.is_none() && sent.is_empty() && r.screen.notice() == Some(T::RowGone)
                    };
                    if !right {
                        wrong.push(format!("{case}: {line:?} {sent:?} {:?}", r.screen.notice()));
                    } else if !stays {
                        // Another reading of the engine selects nothing either.
                        r.advance(1.0);
                        r.settle();
                        assert_eq!(target(&mut r), None, "{case}");
                        r.press(KeyCode::Down);
                        assert!(target(&mut r).is_some(), "{case}");
                        assert!(r.none_sent());
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(12)]
    );
}

/// A request whose answer was lost is not sent again by itself.
#[test]
fn a_stop_is_sent_once_over_a_loss() {
    let mut r = on_card(false, SECOND, (100, 45));
    r.key('s');
    r.settle();
    r.wire.lose_answer.store(true, SeqCst);
    r.enter();
    r.until("the loss", |r| !r.screen.connected());
    r.screen.home_mut().refresh(None);
    r.draw();
    back(&mut r);
    r.refresh();
    r.settle();
    wait(&mut r, 5000);
    r.draw();
    assert_eq!(stopped(&r), [SECOND]);
}

/// Without a loss everything is as it was: the first card at the start, the selection in any
/// order, what Enter does for a card that went, and where `s` starts without a card.
#[test]
fn without_a_loss_nothing_is_different() {
    for rows in [true, false] {
        let mut r = Rig::home(&data(rows, &[FIRST, SECOND]));
        r.settle();
        if rows {
            r.press(KeyCode::Tab);
        }
        assert_eq!(picked(&r.draw()), Some(FIRST), "{}", r.draw());

        let read = |r: &mut Rig, now: &Value| {
            let snapshot = MockEngine::from_json(&now.to_string()).unwrap();
            r.screen.home_mut().refresh(Some(snapshot.state()));
        };
        let mut r = on_card(rows, FIRST, (100, 45));
        read(&mut r, &data(rows, &[SECOND, FIRST]));
        assert_eq!(picked(&r.draw()), Some(FIRST));
        r.enter();
        assert_eq!(opened(&mut r), Some(FIRST));

        let mut r = on_card(rows, SECOND, (100, 45));
        read(&mut r, &data(rows, &[FIRST]));
        assert_eq!(picked(&r.draw()), None);
        r.enter();
        assert_eq!(r.screen.notice(), Some(T::RowGone));
        assert!(r.none_sent());

        // Nobody was on the cards, so `s` starts at everything as before.
        if rows {
            let mut r = Rig::home(&data(rows, &[FIRST, SECOND]));
            r.settle();
            r.key('s');
            assert!(target(&mut r).unwrap().contains(ko(T::StopEverything)));
        }
    }
}
