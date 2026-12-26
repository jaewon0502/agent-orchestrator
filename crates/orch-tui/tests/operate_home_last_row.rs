//! The last row of the home goes away and the keys fall to the cards: Enter that was meant for
//! the row opens no card, and a card that the person chose opens at once (DESIGN.md §26.4).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind as K,
};
use orch_tui::{i18n::ScreenText as T, maedeup::Page};
use rig::*;
use serde_json::{Value, json};
use std::{
    sync::atomic::Ordering::SeqCst,
    thread,
    time::{Duration, Instant},
};

/// When the engine takes the row away.
const GOES: f64 = 10.0;
/// The held card that the row is about. No card of the home has this number.
const HELD: &str = "C00014";
const FIRST: &str = "C00012";
const SECOND: &str = "C00015";
const RESUME: &str = "resume_pause:all";

/// `home_running` with the row of a held card alone, which goes. Both cards have work to show,
/// so Enter on them opens a page.
fn data() -> Value {
    let mut data = scenario("home_running");
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    cards.retain(|card| card["card_id"] == FIRST || card["card_id"] == SECOND);
    assert_eq!(cards.len(), 2);
    let row = data["snapshot"]["todo"]["decide_now"][0].clone();
    assert_eq!(row["target"]["id"], HELD);
    let id = row["item_id"].clone();
    data["snapshot"]["todo"] = json!({"decide_now": [row], "fyi": []});
    data["script"] = json!([{"after_s": GOES, "event": {"kind": "todo_removed", "item_id": id}}]);
    data
}

/// The same with a row before it whose Enter sends a request.
fn data_with_resume() -> Value {
    let mut data = data();
    let held = data["snapshot"]["todo"]["decide_now"][0].clone();
    let mut row = held.clone();
    row["item_id"] = json!(RESUME);
    row["kind"] = json!("resume_pause");
    row["target"] = Value::Null;
    row["created_at"] = json!(1.0);
    row["title"] = json!({"key": "todo.resume_pause.title", "args": {}, "text_args": {}});
    row["actions"] = json!([{"action": "resume", "query": null, "copy": null, "key": "enter",
        "label": {"key": "action.resume.label", "args": {}}, "human_only": false,
        "needs_confirm": false, "destructive": false, "params": []}]);
    data["snapshot"]["todo"]["decide_now"] = json!([row, held]);
    data["responses"] = json!([{"match": {"action": "resume"},
        "response": {"request_id": "", "status": "done"}}]);
    data
}

fn millis(n: u64) -> Duration {
    Duration::from_millis(n)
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

/// One way for the person to move among the cards or back to the rows.
fn go(r: &mut Rig, way: &str) {
    match way {
        "tab" => r.press(KeyCode::Tab),
        "up" => r.press(KeyCode::Up),
        "down" => r.press(KeyCode::Down),
        "page down" => r.press(KeyCode::PageDown),
        "wheel up" => point(r, K::ScrollUp, 5, 5),
        "wheel" => point(r, K::ScrollDown, 5, 5),
        "click" => {
            let shown = r.draw();
            let y = shown.lines().position(|line| line.contains(SECOND));
            point(r, K::Down(MouseButton::Left), 5, y.unwrap() as u16);
        }
        _ => unreachable!("{way}"),
    }
}

/// The engine takes the row away, and the screen has it from the link. The link reads the engine
/// by itself, and an Enter that comes between its news and the next drawing is refused, as the
/// rows are not the drawn ones.
#[track_caller]
fn row_goes(r: &mut Rig) {
    r.advance(GOES);
    r.take_news();
}

/// Draw until the home shows what the engine did. The person's clock stands still.
#[track_caller]
fn drawn_without_the_row(r: &mut Rig) {
    let end = Instant::now() + LIMIT;
    loop {
        r.refresh();
        let shown = r.draw();
        if !shown.contains(HELD) {
            return;
        }
        assert!(Instant::now() < end, "the row stays:\n{shown}");
        thread::sleep(millis(2));
    }
}

/// The only row is the selected one.
#[track_caller]
fn on_the_last_row() -> Rig {
    let mut r = Rig::home(&data());
    let shown = r.draw();
    assert!(shown.contains(HELD) && shown.contains("1/1"), "{shown}");
    r
}

/// The home was just drawn without the row, after the person went these ways before that.
#[track_caller]
fn last_row_gone(before: &[&str]) -> Rig {
    let mut r = on_the_last_row();
    for way in before {
        go(&mut r, way);
    }
    r.advance(GOES);
    drawn_without_the_row(&mut r);
    r
}

/// The page with the work of this card is open.
fn opened(r: &mut Rig, card: &str) -> bool {
    r.draw().contains(&format!("작업 보기 {card}"))
}

#[test]
fn enter_meant_for_the_last_row_opens_no_card() {
    // Each wait has a home of its own: two Enters this close together count as one held key.
    for (wait, opens) in [(0, false), (749, false), (750, true)] {
        let mut r = last_row_gone(&[]);
        r.now += millis(wait);
        r.enter();
        assert_eq!(opened(&mut r, FIRST), opens, "{wait}\n{}", r.draw());
        let told = (!opens).then_some(T::Changed);
        assert_eq!(r.screen.notice(), told, "{wait}");
        assert!(r.none_sent() && r.screen.open_goal().is_none());
    }
    // The next Enter opens it.
    let mut r = last_row_gone(&[]);
    r.enter();
    r.now += millis(750);
    r.enter();
    assert!(opened(&mut r, FIRST), "{}", r.draw());
}

/// The person was on this card before the row went, so Enter was never meant for the row.
#[test]
fn a_card_chosen_before_the_last_row_went_opens_at_once() {
    for (way, card) in [("tab", FIRST), ("click", SECOND)] {
        let mut r = last_row_gone(&[way]);
        r.enter();
        assert!(opened(&mut r, card), "{way}\n{}", r.draw());
        assert!(r.none_sent());
    }
}

/// Whoever chooses a card on a home that is drawn without the row knows what Enter is for.
#[test]
fn a_card_chosen_after_the_last_row_went_opens_at_once() {
    let mut refused = Vec::new();
    for (way, card) in [
        ("tab", FIRST),
        ("down", SECOND),
        ("page down", SECOND),
        ("wheel", SECOND),
        ("click", SECOND),
    ] {
        let mut r = last_row_gone(&[]);
        go(&mut r, way);
        r.enter();
        if !opened(&mut r, card) {
            refused.push(way);
        }
        assert!(r.none_sent());
    }
    assert!(refused.is_empty(), "{refused:?}");
}

/// A move from before the home was drawn without the row chose no card.
#[test]
fn a_move_while_the_row_was_still_drawn_chooses_no_card() {
    for way in ["down", "wheel"] {
        let mut r = on_the_last_row();
        r.advance(GOES);
        r.refresh();
        go(&mut r, way);
        r.draw();
        r.enter();
        assert!(!opened(&mut r, FIRST) && !opened(&mut r, SECOND), "{way}");
        assert_eq!(r.screen.notice(), Some(T::Changed), "{way}");
        assert!(r.none_sent());
    }
}

/// No row went away here, so there is nothing that the first Enter could have been meant for.
#[test]
fn the_first_enter_of_a_home_without_rows_opens_its_card() {
    let mut data = data();
    data["snapshot"]["todo"]["decide_now"] = json!([]);
    data["script"] = json!([]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    // Past the welcome and the page of the goal, as in the rig, but without waiting.
    r.enter();
    if r.screen.open_goal().is_some() {
        r.press(KeyCode::Esc);
    }
    // Two Enters closer together than this count as one held key. The cards are new all the same.
    r.now += millis(750);
    r.refresh();
    let shown = r.draw();
    assert!(shown.contains(&format!("{FIRST}▸")), "{shown}");
    r.enter();
    assert!(opened(&mut r, FIRST), "{}", r.draw());
    assert!(r.none_sent());
}

/// The person was on the cards while another row took the place of the selected one. Back on the
/// rows, Enter is not meant for that row until it could be read. Moving among the cards says
/// nothing about it.
#[test]
fn a_row_that_changed_behind_the_cards_runs_nothing_at_once() {
    let data = data_with_resume();
    let mut cases = Vec::new();
    for drawn in [true, false] {
        for moves in [
            &[][..],
            &["down"],
            &["up"],
            &["page down"],
            &["down", "up"],
            &["wheel"],
            &["wheel up"],
        ] {
            cases.extend([0, 749].map(|wait| (drawn, moves, wait)));
        }
    }
    let wrong = side_by_side(cases, |(drawn, moves, wait)| {
        let mut r = Rig::home(&data);
        r.key('2');
        r.settle();
        let shown = r.draw();
        assert!(shown.contains("2/2"), "{shown}");
        go(&mut r, "tab");
        row_goes(&mut r);
        if drawn {
            drawn_without_the_row(&mut r);
            assert!(r.draw().contains('▸'), "the cards have the keys");
        } else {
            r.refresh();
        }
        for way in moves {
            go(&mut r, way);
        }
        go(&mut r, "tab");
        r.now += millis(wait);
        r.enter();
        r.until_still("the answer", |r| !r.screen.busy());
        if !r.none_sent() || r.screen.notice() != Some(T::Changed) {
            return vec![format!("drawn {drawn} {moves:?} {wait} {:?}", r.kinds())];
        }
        assert!(r.screen.open_goal().is_none());
        // Once the row could be read, Enter is meant for it.
        r.now += millis(750);
        r.enter();
        r.idle();
        let sent: Vec<_> = r.sent().into_iter().map(|q| q.item_id).collect();
        assert_eq!(sent, [Some(RESUME.into())], "{drawn} {moves:?} {wait}");
        Vec::new()
    });
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The row goes while the feed is lost. The home is empty for a while and then has the cards
/// alone, but the row was the last thing that the person read there.
#[test]
fn a_row_that_went_while_the_feed_was_lost_opens_no_card() {
    for (wait, opens) in [(0, false), (749, false), (750, true)] {
        let mut r = on_the_last_row();
        r.screen.home_mut().refresh(None);
        r.draw();
        r.advance(GOES);
        // Longer than the guard, so that only the return can start it.
        r.now += millis(5000);
        r.draw();
        // The feed can say more than once that it is lost.
        r.screen.home_mut().refresh(None);
        drawn_without_the_row(&mut r);
        r.now += millis(wait);
        r.enter();
        assert_eq!(opened(&mut r, FIRST), opens, "{wait}\n{}", r.draw());
        let told = (!opens).then_some(T::Changed);
        assert_eq!(r.screen.notice(), told, "{wait}");
        assert!(r.none_sent());
    }
}

/// A feed that comes back without any row, as before, has changed nothing.
#[test]
fn a_feed_that_comes_back_the_same_opens_the_card_at_once() {
    let mut r = last_row_gone(&[]);
    r.now += millis(5000);
    r.screen.home_mut().refresh(None);
    r.draw();
    r.now += millis(5000);
    drawn_without_the_row(&mut r);
    r.enter();
    assert!(opened(&mut r, FIRST), "{}", r.draw());
}

/// The row goes behind another page. Nobody can see that there, so the time to read counts from
/// the return to the home.
#[test]
fn a_row_that_went_behind_another_page_opens_no_card() {
    let mut wrong = Vec::new();
    // The settings, the events and the page of the goal.
    for page in ['o', 'e', 'g'] {
        for (wait, opens) in [(0, false), (749, false), (750, true)] {
            let mut r = on_the_last_row();
            r.key(page);
            r.settle();
            assert!(!r.draw().contains("1/1"), "{page}\n{}", r.draw());
            r.advance(GOES);
            r.refresh();
            // The row is gone for long, all behind the page.
            r.draw();
            r.now += millis(5000);
            r.draw();
            r.press(KeyCode::Esc);
            drawn_without_the_row(&mut r);
            r.now += millis(wait);
            r.enter();
            if opened(&mut r, FIRST) != opens || r.screen.notice() == Some(T::Changed) && opens {
                wrong.push((page, wait));
            }
            assert!(r.none_sent());
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// Nothing changed behind the page, so the first Enter after it is meant for what is there.
#[test]
fn a_page_that_nothing_changed_behind_delays_no_enter() {
    let mut r = last_row_gone(&[]);
    r.now += millis(5000);
    r.key('o');
    r.settle();
    r.press(KeyCode::Esc);
    r.draw();
    r.enter();
    assert!(opened(&mut r, FIRST), "{}", r.draw());
}

/// The screen starts on the page of a goal. The rows that the person then sees first have not
/// changed, so Enter is meant for them at once, with a row and with cards alone.
#[test]
fn the_first_enter_after_starting_on_a_goal_is_taken() {
    for rows in [true, false] {
        let mut data = data();
        data["script"] = json!([]);
        if !rows {
            data["snapshot"]["todo"]["decide_now"] = json!([]);
        }
        let mut r = Rig::start(&data, 0.0, OPERATE);
        // A goal that waits for an answer opens by itself. This one is opened before the feed has
        // given the home anything to show, which is the same for the home.
        r.key('g');
        assert!(r.screen.open_goal().is_some(), "{}", r.draw());
        // Past the welcome of the home, as the terminal loop starts.
        let enter = KeyCode::Enter.into();
        assert!(!r.screen.home_mut().key(enter));
        r.refresh();
        r.draw();
        r.now += millis(5000);
        r.draw();
        r.press(KeyCode::Esc);
        let shown = r.draw();
        assert!(r.screen.open_goal().is_none(), "{shown}");
        assert_eq!(shown.contains(ko(T::HomeNoDecision)), !rows, "{shown}");
        r.enter();
        assert_ne!(r.screen.notice(), Some(T::Changed), "rows {rows}");
        if rows {
            // This row can only be read here, so Enter opens it for reading.
            let now = r.draw();
            assert!(now.contains("C00014") && now != shown, "{now}");
            assert!(!now.contains(FIRST), "{now}");
        } else {
            assert!(opened(&mut r, FIRST), "{}", r.draw());
        }
        assert!(r.none_sent());
    }
}

/// What can be over the home, and what then has to be pressed to be back.
const COVERS: [&str; 12] = [
    "t",
    "?",
    "o",
    "e",
    "b",
    "w",
    "s",
    "g",
    "/",
    "q",
    "ctrl+p",
    "own settings",
];

/// Put this over the home and see that the rows are not on the screen.
#[track_caller]
fn cover(r: &mut Rig, with: &str) {
    match with {
        "ctrl+p" => {
            let key = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
            r.event(key);
        }
        // Without the engine `o` leads to the settings of this screen alone.
        "own settings" => {
            r.wire.down.store(true, SeqCst);
            r.until("the loss", |r| !r.screen.connected());
            r.screen.home_mut().refresh(None);
            r.key('o');
            assert_eq!(r.screen.home_mut().page(), Page::Settings);
            r.wire.down.store(false, SeqCst);
            r.until("a connection", |r| r.screen.connected());
        }
        key => r.key(key.chars().next().unwrap()),
    }
    r.settle();
    let shown = r.draw();
    let rows = ["1/1 ", "2/2 "].iter().any(|at| shown.contains(at));
    // The question of `q` can leave them in view.
    assert!(!rows || with == "q", "{with}\n{shown}");
}

/// The row that Enter was meant for goes behind each of these, and one whose Enter sends a
/// request takes its place. Nobody has read that one yet.
#[test]
fn a_row_that_changed_out_of_sight_runs_nothing_at_once() {
    let cases = COVERS
        .iter()
        .flat_map(|with| [0, 749, 750].map(|wait| (*with, wait)));
    let wrong = side_by_side(cases.collect(), |(with, wait)| {
        let mut r = Rig::home(&data_with_resume());
        r.key('2');
        r.settle();
        assert!(r.draw().contains("2/2"), "{}", r.draw());
        cover(&mut r, with);
        row_goes(&mut r);
        r.refresh();
        r.draw();
        r.now += millis(5000);
        r.draw();
        r.press(KeyCode::Esc);
        drawn_without_the_row(&mut r);
        assert!(r.draw().contains("1/1"), "{with}\n{}", r.draw());
        r.now += millis(wait);
        r.enter();
        r.until_still("the answer", |r| !r.screen.busy());
        let sent = r.sent().len();
        let told = r.screen.notice() == Some(T::Changed);
        if (sent, told) == (usize::from(wait == 750), wait != 750) {
            return Vec::new();
        }
        let notice = r.screen.notice();
        vec![format!("{with} +{wait}: sent {sent}, {notice:?}")]
    });
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Enter opens the row of the held card, at once or not.
#[track_caller]
fn takes_enter(r: &mut Rig) -> bool {
    let home = r.draw();
    assert!(home.contains(HELD), "{home}");
    r.enter();
    let shown = r.draw();
    let taken = r.screen.notice() != Some(T::Changed);
    assert_eq!(taken, shown.contains(ko(T::ReviewPage)), "{shown}");
    taken
}

/// The feed was lost for a moment while nobody saw the home. The row is the one that was read.
#[test]
fn a_loss_that_nobody_saw_delays_no_enter() {
    let mut wrong = Vec::new();
    for with in ["t", "?", "e", "g"] {
        for losses in [1, 2] {
            let mut r = on_the_last_row();
            cover(&mut r, with);
            for _ in 0..losses {
                r.screen.home_mut().refresh(None);
                r.draw();
            }
            r.refresh();
            r.draw();
            r.now += millis(5000);
            r.draw();
            r.press(KeyCode::Esc);
            if !takes_enter(&mut r) {
                wrong.push((with, losses));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The same loss does not make a row that changed before it one that was read.
#[test]
fn a_loss_that_nobody_saw_forgets_no_change() {
    for with in ["t", "e"] {
        let mut r = Rig::home(&data_with_resume());
        r.key('2');
        r.settle();
        cover(&mut r, with);
        r.advance(GOES);
        r.refresh();
        r.draw();
        r.screen.home_mut().refresh(None);
        r.draw();
        r.refresh();
        r.now += millis(5000);
        r.draw();
        r.press(KeyCode::Esc);
        drawn_without_the_row(&mut r);
        r.enter();
        r.idle();
        assert_eq!(r.screen.notice(), Some(T::Changed), "{with}");
        assert!(r.none_sent(), "{with}");
    }
}

/// From 120 columns on, the home stands beside the work of a card and its rows can be read there
/// (§26.3). One column less, and the work hides them.
#[test]
fn a_row_that_changed_beside_the_work_was_seen() {
    for (width, seen) in [(120, true), (119, false)] {
        let mut data = data_with_resume();
        data["script"][0]["event"]["item_id"] = json!(RESUME);
        let mut r = Rig::home(&data);
        r.size = (width, 40);
        r.settle();
        assert!(r.draw().contains("1/2"), "{}", r.draw());
        go(&mut r, "tab");
        r.enter();
        assert!(opened(&mut r, FIRST), "{}", r.draw());
        r.advance(GOES);
        r.refresh();
        let shown = r.draw();
        assert_eq!(shown.contains(HELD), seen, "{width}\n{shown}");
        r.now += millis(5000);
        r.draw();
        r.press(KeyCode::Esc);
        go(&mut r, "tab");
        assert!(r.draw().contains("1/1"), "{}", r.draw());
        assert_eq!(takes_enter(&mut r), seen, "{width}");
        assert!(r.none_sent());
    }
}
