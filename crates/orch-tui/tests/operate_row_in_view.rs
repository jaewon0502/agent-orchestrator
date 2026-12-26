//! A key acts on the selected row only while the person can see which row that is (DESIGN.md
//! §25.5): after paging or in a smaller window, no request goes out for a row out of view.
#[path = "support/operate.rs"]
mod support;

use crossterm::event::KeyCode;
use orch_contract::ActionKind;
use orch_tui::i18n::ScreenText as T;
use serde_json::{Value, json};
use support::*;

const SIZES: [(u16, u16); 4] = [(100, 50), (100, 24), (60, 18), (48, 15)];

/// The row to resume the `n`th card.
fn item(n: usize) -> String {
    format!("resume_scope:C{:05}", 100 + n)
}

/// A goal with `count` stopped cards. Resuming one asks no question.
fn stopped(count: usize) -> Value {
    let mut data = scenario("home_stopped");
    let snapshot = &mut data["snapshot"];
    let cards = snapshot["cards"].as_array().unwrap();
    let card = cards.iter().find(|c| c["card_id"] == "C00024").unwrap();
    let (card, row) = (
        card.to_string(),
        snapshot["todo"]["decide_now"][0].to_string(),
    );
    let ids: Vec<String> = (0..count).map(|n| format!("C{:05}", 100 + n)).collect();
    let each = |text: &str| -> Vec<Value> {
        let named = ids.iter().map(|id| text.replace("C00024", id));
        named.map(|t| serde_json::from_str(&t).unwrap()).collect()
    };
    snapshot["todo"]["decide_now"] = json!(each(&row));
    snapshot["engine"]["stops"][0]["targets"] = json!(ids);
    let mut added = each(&card);
    for card in &mut added {
        card["state"] = json!("stopped");
    }
    snapshot["cards"].as_array_mut().unwrap().extend(added);
    data["responses"] = json!([]);
    data["script"] = json!([]);
    data
}

fn list(data: &Value, size: (u16, u16), row: usize) -> Rig {
    let mut r = Rig::start(data, 0.0, OPERATE);
    r.size = size;
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    for _ in 0..row {
        r.press(KeyCode::Down);
    }
    r.settle();
    r
}

fn marked(r: &mut Rig) -> bool {
    r.draw().contains('▸')
}

/// Press Enter. It sends for the row in view, or brings the row back and sends nothing.
fn enter_once(r: &mut Rig, row: &str, case: &str) -> bool {
    let shown = marked(r);
    r.enter();
    if shown {
        r.idle();
    } else {
        assert!(r.none_sent(), "sent for a row out of view: {case}");
        assert_eq!(r.screen.notice(), Some(T::RowHidden), "{case}");
        r.settle();
        assert!(marked(r), "the row did not come back: {case}");
        r.enter();
        r.idle();
    }
    let sent = r.sent();
    assert_eq!(sent.len(), 1, "{case}");
    assert_eq!(sent[0].item_id.as_deref(), Some(row), "{case}");
    shown
}

#[test]
fn a_row_out_of_view_is_shown_before_a_key_acts_on_it() {
    use KeyCode::{End, PageDown, PageUp};
    let data = stopped(12);
    let mut hidden = 0;
    for size in SIZES {
        for keys in [&[][..], &[PageDown], &[End], &[PageDown, PageDown, PageUp]] {
            for later in [None, Some((48, 15)), Some((120, 20))] {
                let case = format!("{size:?} {keys:?} then {later:?}");
                let mut r = list(&data, size, 5);
                for &key in keys {
                    r.press(key);
                    r.settle();
                }
                if let Some(size) = later {
                    r.size = size;
                    r.settle();
                }
                let shown = enter_once(&mut r, &item(5), &case);
                assert!(shown || !keys.is_empty(), "{case}");
                hidden += usize::from(!shown);
            }
        }
    }
    assert!(hidden > 0, "no case moved the row out of view");
}

/// The first drawing in the smaller window already counts, and a second Enter that comes too soon
/// after the notice is not the answer to it.
#[test]
fn a_smaller_window_stops_the_very_next_key() {
    let mut r = list(&stopped(12), (100, 24), 5);
    r.press(KeyCode::PageDown);
    r.settle();
    assert!(marked(&mut r));
    r.size = (48, 15);
    assert!(!marked(&mut r));
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::RowHidden));
    assert!(marked(&mut r));
    r.enter();
    assert!(r.none_sent());
    r.settle();
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].item_id, Some(item(5)));
}

/// An arrow brings the selection into view by itself, so the next key needs no second press.
#[test]
fn a_row_that_an_arrow_selected_takes_the_next_key() {
    for size in SIZES {
        for (key, row) in [(KeyCode::Down, 6), (KeyCode::Up, 4)] {
            let mut r = list(&stopped(12), size, 5);
            r.press(KeyCode::End);
            r.settle();
            r.press(key);
            assert!(marked(&mut r), "{size:?}");
            r.enter();
            r.idle();
            let sent = r.sent();
            assert_eq!(sent.len(), 1, "{size:?}");
            assert_eq!(sent[0].item_id, Some(item(row)), "{size:?}");
        }
    }
}

/// `p` and `f` mean the same whichever row is selected, so they need no row in view.
#[test]
fn a_key_of_the_page_needs_no_row_in_view() {
    let mut r = list(&stopped(12), (48, 15), 5);
    r.press(KeyCode::End);
    r.settle();
    assert!(!marked(&mut r));
    r.key('f');
    assert!(r.draw().contains(ko(T::AskFeedback)));
    r.press(KeyCode::Esc);
    r.press(KeyCode::End);
    r.settle();
    assert!(!marked(&mut r));
    r.key('p');
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::Pause]);
}

/// A key that means nothing here says nothing.
#[test]
fn an_unused_key_does_not_move_the_page() {
    let mut r = list(&stopped(12), (48, 15), 5);
    r.press(KeyCode::End);
    r.settle();
    let before = r.draw();
    r.key('x');
    assert_eq!(r.draw(), before);
}

/// A long row can be read on past its name. While it alone fills the page a key can mean nothing
/// else; once other lines are in view as well, the row comes back first.
#[test]
fn a_row_longer_than_the_page_takes_a_key_while_nothing_else_is_in_view() {
    let mut data = stopped(1);
    let detail = &mut data["snapshot"]["todo"]["decide_now"][0]["detail"];
    let text = "one line of the reason\n".repeat(30);
    *detail = json!({"text": text, "origin": "model", "tainted": true, "truncated": false});
    for (pages, alone) in [(1, true), (2, false)] {
        let mut r = list(&data, (100, 24), 0);
        for _ in 0..pages {
            r.press(KeyCode::PageDown);
        }
        r.settle();
        assert!(!marked(&mut r));
        if alone {
            r.enter();
            r.idle();
            assert_eq!(r.sent().len(), 1);
            assert_eq!(r.sent()[0].item_id, Some(item(0)));
        } else {
            assert!(!enter_once(&mut r, &item(0), "the end of a long row"));
        }
    }
}

/// Reading on to the log of a diagnosis hides its answers. Enter is about the selected one; a
/// number names its own answer, whichever is selected.
#[test]
fn enter_runs_no_answer_that_is_out_of_view() {
    for size in [(100, 24), (60, 18), (48, 15)] {
        for (key, kind) in [
            (KeyCode::Enter, ActionKind::HoldRetryRoute),
            (KeyCode::Char('3'), ActionKind::HoldSkipCard),
        ] {
            let mut r = Rig::load("hold_three_strikes", 40.0);
            r.enter();
            r.until_shown(ko(T::Tries));
            r.size = size;
            r.press(KeyCode::Down);
            r.press(KeyCode::End);
            r.settle();
            assert!(!marked(&mut r), "{size:?}");
            r.press(key);
            if key == KeyCode::Enter {
                assert!(r.none_sent(), "{size:?}");
                assert_eq!(r.screen.notice(), Some(T::RowHidden));
                r.settle();
                assert!(marked(&mut r), "{size:?}");
                r.enter();
            }
            r.idle();
            assert_eq!(r.kinds(), [kind], "{size:?}");
        }
    }
}
