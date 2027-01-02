//! Typing on a Mac: the editing keys of its terminals in every input, `!` in a sentence, and the
//! command search over an empty input (DESIGN.md §26.8, §26.10, §26.11).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use orch_contract::{ActionKind, ActionParams as P};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, time::Duration};
use unicode_segmentation::UnicodeSegmentation;

const CTRL: KeyModifiers = KeyModifiers::CONTROL;
const ALT: KeyModifiers = KeyModifiers::ALT;

fn chord(r: &mut Rig, code: KeyCode, with: KeyModifiers) {
    assert!(!r.event(KeyEvent::new(code, with)));
}

fn ctrl(r: &mut Rig, c: char) {
    chord(r, KeyCode::Char(c), CTRL);
}

fn words(r: &mut Rig, text: &str) {
    for c in text.chars() {
        r.key(c);
        r.draw();
    }
}

fn paste(r: &mut Rig, text: &str) {
    assert!(!r.screen.handle(Event::Paste(text.into()), r.now));
    r.draw();
}

fn folder() -> Value {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    data["queries"]["settings"] = scenario("settings_default")["queries"]["settings"].clone();
    let stopped = json!({"match": {"action": "stop"},
        "response": {"request_id": "", "status": "done"}});
    data["responses"].as_array_mut().unwrap().push(stopped);
    data
}

/// The input that `/` opens.
fn line() -> Rig {
    let mut r = Rig::home(&folder());
    r.key('/');
    r.until_shown("~/work/demo");
    r.settle();
    assert!(r.screen.cursor().is_some());
    r
}

/// The input that opens by itself.
fn own_line() -> Rig {
    let mut r = Rig::start(&folder(), 0.0, OPERATE);
    r.until_shown("~/work/demo");
    r.settle();
    assert!(r.screen.cursor().is_some());
    r
}

/// The answer to a question of the engine, which takes one line.
fn answer() -> Rig {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.key('4');
    r.draw();
    assert!(r.screen.cursor().is_some());
    r
}

fn searching() -> Rig {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    let mut r = Rig::home(&data);
    ctrl(&mut r, 'p');
    r.draw();
    r
}

/// The text before and after the caret, on the caret's row.
fn around(r: &mut Rig) -> (String, String) {
    let shown = r.draw();
    let at = r.screen.cursor().expect("an input");
    let row = shown.lines().nth(at.y.into()).unwrap();
    let (mut before, mut after, mut x) = (String::new(), String::new(), 0);
    for g in row.graphemes(true) {
        if x < at.x { &mut before } else { &mut after }.push_str(g);
        x += ratatui::text::Span::raw(g).width() as u16;
    }
    let before = before.rsplit(['│', '>']).next().unwrap().trim_start();
    let after = after.split('│').next().unwrap().trim_end();
    // An empty line shows an example of a goal.
    let after = if after == ko(T::CanvasExample) {
        ""
    } else {
        after
    };
    (before.into(), after.into())
}

#[track_caller]
fn stands(r: &mut Rig, before: &str, after: &str) {
    let (left, right) = around(r);
    assert_eq!((&*left, &*right), (before, after), "{}", r.draw());
}

fn goal(r: &Rig) -> Option<String> {
    r.sent().iter().find_map(|sent| match &sent.params {
        P::Phase0Start { text, .. } => Some(text.clone()),
        _ => None,
    })
}

#[test]
fn the_editing_keys_of_a_terminal_work_in_every_input() {
    for open in [line, own_line, answer, searching] {
        let mut r = open();
        words(&mut r, "one 지도를 three");
        ctrl(&mut r, 'a');
        stands(&mut r, "", "one 지도를 three");
        ctrl(&mut r, 'e');
        stands(&mut r, "one 지도를 three", "");
        assert_eq!(r.screen.take_paste(), None);
        ctrl(&mut r, 'w');
        stands(&mut r, "one 지도를 ", "");
        ctrl(&mut r, 'z');
        stands(&mut r, "one 지도를 three", "");
        // Option and an arrow, as the terminals of a Mac send it.
        for (code, with) in [
            (KeyCode::Left, ALT),
            (KeyCode::Char('b'), ALT),
            (KeyCode::Left, KeyModifiers::SUPER),
        ] {
            ctrl(&mut r, 'e');
            chord(&mut r, code, with);
            chord(&mut r, code, with);
            stands(&mut r, "one ", "지도를 three");
        }
        for (code, with) in [
            (KeyCode::Right, ALT),
            (KeyCode::Char('f'), ALT),
            (KeyCode::Right, KeyModifiers::SUPER),
        ] {
            ctrl(&mut r, 'a');
            chord(&mut r, code, with);
            chord(&mut r, code, with);
            stands(&mut r, "one 지도를", " three");
        }
        chord(&mut r, KeyCode::Backspace, ALT);
        stands(&mut r, "one ", " three");
        ctrl(&mut r, 'u');
        stands(&mut r, "", " three");
        ctrl(&mut r, 'z');
        ctrl(&mut r, 'z');
        stands(&mut r, "one 지도를", " three");
        assert!(r.none_sent());
    }
}

/// In the search `Ctrl+K` chooses, as it does in the other lists.
#[test]
fn ctrl_k_takes_the_rest_of_the_line() {
    for open in [line, own_line, answer] {
        let mut r = open();
        words(&mut r, "one 지도를 three");
        ctrl(&mut r, 'a');
        chord(&mut r, KeyCode::Right, ALT);
        ctrl(&mut r, 'k');
        stands(&mut r, "one", "");
        ctrl(&mut r, 'z');
        stands(&mut r, "one", " 지도를 three");
    }
}

#[test]
fn undo_gives_back_a_paste_a_cleared_line_and_an_edited_paste() {
    let mut r = line();
    words(&mut r, "지도 ");
    paste(&mut r, "첫 줄\n둘째 줄");
    ctrl(&mut r, 'z');
    stands(&mut r, "지도 ", "");
    paste(&mut r, "첫 줄\n둘째 줄");
    r.press(KeyCode::Backspace);
    ctrl(&mut r, 'z');
    let shown = r.draw();
    assert!(
        shown.contains(ko(T::ChipKeys)) && !shown.contains("둘째"),
        "{shown}"
    );
    // The caret is behind the label again, so the same key takes the whole paste again.
    r.press(KeyCode::Backspace);
    stands(&mut r, "지도 ", "");
    words(&mut r, "앱");
    ctrl(&mut r, 'c');
    stands(&mut r, "", "");
    ctrl(&mut r, 'z');
    stands(&mut r, "지도 앱", "");
    // There is nothing to give back in the end, and that is no error.
    for _ in 0..40 {
        ctrl(&mut r, 'z');
    }
    stands(&mut r, "", "");
    assert!(r.none_sent());
}

/// What was masked for the engine does not come back.
#[test]
fn undo_never_shows_a_masked_secret_again() {
    let mut r = line();
    let secret = format!("ghp_{}", "mock".repeat(5));
    words(&mut r, &secret);
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Masked));
    for _ in 0..5 {
        ctrl(&mut r, 'z');
        assert!(!r.draw().contains("ghp_"), "{}", r.draw());
    }
}

/// A paste is one word and one place in its line, as it is drawn.
#[test]
fn a_paste_counts_as_one_word() {
    let mut r = line();
    words(&mut r, "앞 ");
    paste(&mut r, "첫 줄\n둘째 줄");
    words(&mut r, " 뒤");
    chord(&mut r, KeyCode::Left, ALT);
    chord(&mut r, KeyCode::Left, ALT);
    stands(&mut r, "앞 ", &{
        let size = format!("{}B", "첫 줄\n둘째 줄".len());
        format!(
            "{} 뒤",
            ko_with(T::Chip, &[("lines", "2"), ("size", &size)])
        )
    });
    chord(&mut r, KeyCode::Right, ALT);
    ctrl(&mut r, 'w');
    stands(&mut r, "앞 ", " 뒤");
    ctrl(&mut r, 'z');
    // With a paste on the line this key still opens it, and the line still has its two ends.
    ctrl(&mut r, 'e');
    assert_eq!(r.screen.take_paste().as_deref(), Some("첫 줄\n둘째 줄"));
    r.screen.paste_edited(Ok(None), r.now);
    ctrl(&mut r, 'a');
    assert_eq!(around(&mut r).0, "");
    r.press(KeyCode::End);
    assert_eq!(around(&mut r).1, "");
    r.press(KeyCode::Home);
    assert_eq!(around(&mut r).0, "");
    ctrl(&mut r, 'k');
    stands(&mut r, "", "");
}

/// A syllable that comes as its parts is one letter, also the one that is not finished.
#[test]
fn a_syllable_in_parts_is_never_split() {
    let parts = "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}";
    let mut r = line();
    words(&mut r, "새 ");
    words(&mut r, parts);
    r.press(KeyCode::Backspace);
    stands(&mut r, "새 \u{1112}\u{1161}\u{11ab}", "");
    chord(&mut r, KeyCode::Backspace, ALT);
    stands(&mut r, "새 ", "");
    words(&mut r, "👩🏽\u{200d}💻");
    words(&mut r, "ㅎ");
    chord(&mut r, KeyCode::Backspace, ALT);
    r.press(KeyCode::Backspace);
    stands(&mut r, "새 ", "");

    let mut r = searching();
    words(&mut r, "\u{1106}\u{1165}\u{11b7}\u{110e}\u{116e}");
    assert!(r.draw().contains(ko(T::CmdStop)));
}

/// The input method hands over the last syllable together with the Enter.
#[test]
fn the_syllable_before_a_quick_enter_is_sent_too() {
    for open in [line, own_line] {
        let mut r = open();
        for c in "지도 만들기".chars() {
            r.key(c);
        }
        r.enter();
        r.until("the goal", |r| !r.sent().is_empty());
        assert_eq!(goal(&r).as_deref(), Some("지도 만들기"));
    }
}

#[test]
fn a_mark_in_a_sentence_is_a_letter() {
    for open in [line, own_line, answer] {
        let mut r = open();
        words(&mut r, "빨리!");
        stands(&mut r, "빨리!", "");
        // Held down it goes on like every letter.
        let mut held = KeyEvent::new(KeyCode::Char('!'), KeyModifiers::SHIFT);
        held.kind = KeyEventKind::Repeat;
        assert!(!r.event(held));
        stands(&mut r, "빨리!!", "");
        // At the beginning of the text too: there is text.
        ctrl(&mut r, 'a');
        r.key('!');
        stands(&mut r, "!", "빨리!!");
        assert!(r.none_sent() && r.screen.notice() != Some(T::StopSent));
    }
}

#[track_caller]
fn stops(mut r: Rig) {
    r.key('!');
    assert_eq!(r.screen.notice(), Some(T::StopSent), "{}", r.draw());
    r.until("the stop", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::Stop]);
}

#[test]
fn a_mark_stops_everything_where_no_sentence_is() {
    for open in [line, own_line, answer, searching] {
        stops(open());
        let mut r = open();
        words(&mut r, "지도");
        ctrl(&mut r, 'u');
        r.draw();
        stops(r);
    }
    // The search is a window over the page.
    let mut r = searching();
    words(&mut r, "목표");
    stops(r);
    // Blanks are no sentence.
    let mut r = line();
    words(&mut r, "  ");
    stops(r);
    let mut r = line();
    paste(&mut r, "\n \n");
    stops(r);
    // A question over the sentence.
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.press(KeyCode::Esc);
    r.settle();
    r.press(KeyCode::Esc);
    assert!(r.draw().contains(ko(T::AskDiscard)));
    stops(r);
}

#[test]
fn a_mark_stops_everything_while_the_sentence_cannot_be_seen() {
    let mut r = line();
    words(&mut r, "지도");
    r.size = (47, 14);
    r.draw();
    stops(r);
    // The window became small, and nothing is drawn yet.
    let mut r = line();
    words(&mut r, "지도");
    assert!(!r.screen.handle(Event::Resize(40, 10), r.now));
    stops(r);

    let mut r = line();
    words(&mut r, "지도");
    r.lose();
    r.key('!');
    assert_eq!(r.screen.notice(), Some(T::StopUnsent));
    r.reconnect();
    r.settle();
    assert!(!r.draw().contains("지도!"));

    // The text on its way takes no more letters.
    let mut r = line();
    words(&mut r, "지도");
    r.wire.hold_answer.store(true, SeqCst);
    r.enter();
    r.draw();
    assert!(r.screen.busy());
    r.key('!');
    assert_eq!(r.screen.notice(), Some(T::StopSent));
    r.wire.hold_answer.store(false, SeqCst);
    r.until("the stop", |r| r.kinds().contains(&ActionKind::Stop));
}

/// The bottom row says what `!` does now.
#[test]
fn the_foot_tells_what_the_mark_does() {
    for open in [line, own_line, answer] {
        let mut r = open();
        let shown = r.draw();
        assert!(shown.contains(ko(T::StopKey)), "{shown}");
        words(&mut r, "지도");
        let shown = r.draw();
        assert!(!shown.contains(ko(T::StopKey)), "{shown}");
    }
}

#[test]
fn a_pasted_mark_is_text_and_what_follows_goes_on_from_it() {
    for open in [line, own_line, answer] {
        let mut r = open();
        paste(&mut r, "멈춰!\x1b[31m 빨강\x1b[m\x07!");
        stands(&mut r, "멈춰! 빨강!", "");
        r.key('!');
        r.key('q');
        stands(&mut r, "멈춰! 빨강!!q", "");
        assert!(r.none_sent());
    }
    // The Enter right behind a paste of many lines sends all of it, once.
    let mut r = line();
    paste(&mut r, "첫 줄!\r\n둘째 줄");
    assert!(r.none_sent());
    r.enter();
    r.enter();
    r.until("the goal", |r| !r.sent().is_empty());
    assert_eq!(goal(&r).as_deref(), Some("첫 줄!\n둘째 줄"));
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn a_paste_that_is_too_long_leaves_the_line_as_it_was() {
    let mut r = line();
    words(&mut r, "지도");
    paste(&mut r, &"가".repeat(100_000));
    assert_eq!(r.screen.notice(), Some(T::TooLong));
    stands(&mut r, "지도", "");
    ctrl(&mut r, 'z');
    stands(&mut r, "", "");
}

#[test]
fn the_search_moves_with_the_keys_of_a_list() {
    let chosen = |r: &mut Rig| {
        let shown = r.draw();
        let row = shown.lines().position(|l| l.contains('▸'));
        row.unwrap_or_else(|| panic!("{shown}"))
    };
    let mut r = searching();
    let first = chosen(&mut r);
    for (down, up) in [('n', 'p'), ('j', 'k')] {
        ctrl(&mut r, down);
        ctrl(&mut r, down);
        assert_eq!(chosen(&mut r), first + 2);
        ctrl(&mut r, up);
        assert_eq!(chosen(&mut r), first + 1);
        r.press(KeyCode::Up);
        assert_eq!(chosen(&mut r), first);
    }
    // A caret that only moves leaves the choice alone.
    words(&mut r, "s");
    ctrl(&mut r, 'n');
    let second = chosen(&mut r);
    ctrl(&mut r, 'a');
    assert_eq!(chosen(&mut r), second);
}

#[test]
fn the_search_opens_over_every_empty_line_and_esc_returns_to_it() {
    for open in [line, own_line, answer] {
        let mut r = open();
        let before = r.draw();
        ctrl(&mut r, 'p');
        words(&mut r, "목표");
        assert!(r.draw().contains(ko(T::KeysPalette)));
        r.press(KeyCode::Esc);
        assert_eq!(r.draw(), before);
        words(&mut r, "지도!");
        stands(&mut r, "지도!", "");
        // A sentence is not given up for it.
        ctrl(&mut r, 'p');
        assert_eq!(r.screen.notice(), Some(T::PaletteBusy));
        assert!(r.none_sent());
    }
    // A command leaves the line, except the one that changes only the mouse.
    for open in [line, own_line, answer] {
        let mut r = open();
        ctrl(&mut r, 'p');
        words(&mut r, "마우스");
        r.enter();
        r.now += Duration::from_secs(1);
        words(&mut r, "가");
        stands(&mut r, "가", "");
        ctrl(&mut r, 'u');
        ctrl(&mut r, 'p');
        words(&mut r, "실행 구");
        r.enter();
        let shown = r.draw();
        assert!(shown.contains(ko(T::MakeupWhat)), "{shown}");
        assert!(r.screen.cursor().is_none() && r.none_sent());
    }
}

/// Only a text that is on its way keeps the search closed, not every request.
#[test]
fn the_search_opens_while_a_request_without_a_text_is_out() {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    let mut r = Rig::home(&data);
    r.wire.hold_answer.store(true, SeqCst);
    r.key('p');
    r.draw();
    assert!(r.screen.busy());
    ctrl(&mut r, 'p');
    assert!(r.draw().contains(ko(T::KeysPalette)));
    r.wire.hold_answer.store(false, SeqCst);
}

#[test]
fn a_search_longer_than_its_window_follows_the_caret() {
    let mut r = searching();
    r.size = (60, 20);
    words(&mut r, &"가나다라".repeat(12));
    words(&mut r, "끝");
    let (before, after) = around(&mut r);
    assert!(before.ends_with("다라끝") && after.is_empty(), "{before}");
    ctrl(&mut r, 'a');
    let (before, after) = around(&mut r);
    assert!(
        before.is_empty() && after.starts_with("가나다라"),
        "{after}"
    );
}
