//! A paste of only a line break or blanks is a text too: the Enter after it approves nothing
//! (DESIGN.md §26.11).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{Event, KeyCode};
use orch_contract::ActionKind;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use std::time::Duration;

const BLANK: [&str; 6] = ["\n", "\r", "\r\n", " ", "\t", " \t\n"];
/// It holds only a color, and nothing of it is left as text.
const NOTHING: &str = "\x1b[31m";

/// The row of a change that is hard to undo.
fn row() -> Rig {
    let mut r = Rig::start(&scenario("s4_one_way_review"), 26.0, OPERATE);
    r.size = (110, 60);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r.settle();
    r
}

/// The question whether the hold of a change ends.
fn question() -> Rig {
    let mut r = row();
    r.press(KeyCode::Down);
    r.settle();
    r.key('x');
    r.idle();
    let chosen = |r: &mut Rig| {
        let shown = r.draw();
        let mut lines = shown.lines();
        lines.any(|l| l.contains('▸') && l.contains("C00017"))
    };
    for _ in 0..12 {
        if chosen(&mut r) {
            break;
        }
        r.press(KeyCode::Down);
        r.settle();
    }
    r.enter();
    r.until_shown(ko(T::KeysDialog));
    r.idle();
    r
}

/// Paste, press Enter `wait` later, and return how many requests that made.
fn sent_by_enter(r: &mut Rig, text: &str, wait: u64) -> usize {
    let before = r.sent().len();
    assert!(!r.screen.handle(Event::Paste(text.into()), r.now));
    let told = r.screen.notice() == Some(T::PasteDropped);
    r.now += Duration::from_millis(wait);
    r.draw();
    r.enter();
    r.idle();
    let sent = r.sent().len() - before;
    assert!(told || sent > 0, "{text:?} was dropped without a word");
    sent
}

#[test]
fn the_enter_after_a_blank_paste_approves_nothing() {
    let pages: [(fn() -> Rig, ActionKind); 2] = [
        (row, ActionKind::OneWayApprove),
        (question, ActionKind::Confirm),
    ];
    let mut approved = Vec::new();
    for (page, approval) in pages {
        for text in BLANK {
            for wait in [100, 5_000] {
                let mut r = page();
                let before = r.sent().len();
                if sent_by_enter(&mut r, text, wait) > 0 {
                    approved.push(format!("{:?} after {text:?}", r.kinds().last()));
                    continue;
                }
                // The next one is the person's own.
                r.enter();
                r.idle();
                assert_eq!(r.sent().len(), before + 1, "{text:?}");
                assert_eq!(r.kinds().last(), Some(&approval), "{text:?}");
            }
        }
    }
    assert!(approved.is_empty(), "{approved:#?}");
}

#[test]
fn a_paste_without_any_text_keeps_no_enter() {
    for (page, approval) in [
        (row as fn() -> Rig, ActionKind::OneWayApprove),
        (question, ActionKind::Confirm),
    ] {
        let mut r = page();
        assert_eq!(sent_by_enter(&mut r, NOTHING, 100), 1);
        assert_eq!(r.kinds().last(), Some(&approval));
    }
}
