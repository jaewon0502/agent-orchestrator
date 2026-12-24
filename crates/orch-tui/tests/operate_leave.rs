//! Leaving the screen while work is under way (DESIGN.md §26.7).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use orch_contract::{ActionParams as P, Locale};
use orch_tui::{i18n::ScreenText as T, link::ExitChoice};
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, time::Duration};

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn q() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)
}

fn busy() -> Value {
    let mut data = scenario("exit_foreground_busy");
    data["script"] = json!([]);
    // The events of its full stop take back a pause that came before it.
    for answer in data["responses"].as_array_mut().unwrap() {
        answer["events"] = json!([]);
    }
    data
}

fn asked(r: &mut Rig) -> bool {
    r.draw().contains(ko(T::ExitTitle))
}

#[test]
fn q_asks_and_esc_goes_back_without_a_request() {
    let mut r = Rig::home(&busy());
    assert!(!r.event(q()));
    let shown = r.draw();
    for text in [T::ExitTitle, T::ExitBackground, T::ExitStop, T::KeysExit] {
        assert!(shown.contains(ko(text)), "{shown}");
    }
    // Other keys choose nothing.
    for code in [KeyCode::Enter, KeyCode::Char('4'), KeyCode::Char('p')] {
        r.press(code);
    }
    r.press(KeyCode::Esc);
    assert!(!asked(&mut r) && r.screen.left().is_none());
    assert!(r.none_sent());
}

#[test]
fn each_choice_is_sent_once_and_closes_the_screen_when_the_engine_took_it() {
    for (key, choice, word) in [
        ('1', ExitChoice::Background, "background"),
        ('2', ExitChoice::Pause, "pause"),
        ('3', ExitChoice::StopAll, "stop_all"),
    ] {
        let mut r = Rig::home(&busy());
        assert!(!r.event(q()));
        r.settle();
        r.key(key);
        // A second press does not send a second choice.
        r.key('3');
        r.until("an exit", |r| r.screen.left().is_some());
        assert_eq!(r.screen.left(), Some(choice));
        let sent = r.sent();
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0].params, P::ExitChoice { choice } if choice == word));
    }
}

#[test]
fn a_choice_with_an_unknown_result_keeps_the_question_open() {
    let mut r = Rig::home(&busy());
    assert!(!r.event(q()));
    r.settle();
    r.wire.fate.store(DROP, SeqCst);
    r.key('1');
    r.until_shown(ko(T::ExitTitle));
    r.until("an answer", |r| r.screen.notice().is_some());
    assert_eq!(r.screen.left(), None);
    assert!(r.sent().is_empty());
}

#[test]
fn nothing_under_way_or_an_engine_of_its_own_leaves_at_once() {
    let mut idle = busy();
    for goal in idle["snapshot"]["goals"].as_array_mut().unwrap() {
        goal["phase"] = json!("done");
    }
    let mut resident = busy();
    resident["snapshot"]["modes"]["run_mode"] = json!("unattended");
    resident["snapshot"]["orchestration"]["run_mode"] = json!("unattended");
    let mut stopped = busy();
    stopped["snapshot"]["engine"]["paused_reason"] = json!("human");
    stopped["snapshot"]["counters"]["running"] = json!(0);
    for data in [idle, resident, stopped] {
        assert!(Rig::home(&data).event(q()));
        assert!(Rig::home(&data).event(ctrl('q')));
    }
    // Whoever may only read leaves the question to the terminal that holds the lease.
    assert!(Rig::home_at(&busy(), 0.0, READ_ONLY).event(q()));
}

#[test]
fn ctrl_c_needs_a_second_press_within_two_seconds() {
    let mut r = Rig::home(&busy());
    assert!(!r.event(ctrl('c')));
    assert_eq!(r.screen.notice(), Some(T::ExitHint));
    assert!(!asked(&mut r));
    // Too late: it counts as a first press again.
    r.now += Duration::from_millis(2100);
    r.draw();
    assert_eq!(r.screen.notice(), None);
    assert!(!r.event(ctrl('c')) && !asked(&mut r));
    // Another key in between starts over.
    r.press(KeyCode::Down);
    assert!(!r.event(ctrl('c')) && !asked(&mut r));
    r.now += Duration::from_millis(1900);
    assert!(!r.event(ctrl('c')) && asked(&mut r));
    // The third press closes the question. None of them stopped anything.
    assert!(!r.event(ctrl('c')) && !asked(&mut r));
    assert!(r.none_sent());
}

#[test]
fn ctrl_c_empties_the_input_before_it_closes_it() {
    let mut r = Rig::home(&busy());
    r.key('/');
    for c in "지도 앱".chars() {
        r.key(c);
    }
    assert!(r.draw().contains("지도 앱"));
    assert!(!r.event(ctrl('c')));
    let shown = r.draw();
    assert!(
        !shown.contains("지도 앱") && shown.contains(ko(T::AskGoal)),
        "{shown}"
    );
    assert!(!r.event(ctrl('c')));
    assert!(!r.draw().contains(ko(T::AskGoal)));
    // Only now is there nothing left to close.
    assert!(!r.event(ctrl('c')));
    assert_eq!(r.screen.notice(), Some(T::ExitHint));
}

#[test]
fn ctrl_q_asks_like_q_on_every_page() {
    let mut r = Rig::home(&busy());
    r.key('b');
    assert!(!r.event(ctrl('q')) && asked(&mut r));
    r.press(KeyCode::Esc);
    assert!(!r.event(q()) && asked(&mut r));
    r.key('!');
    // A full stop answers the question.
    assert!(!asked(&mut r));
}

/// Every choice can be read and made in the smallest window, in both languages.
#[test]
fn the_question_fits_the_smallest_window() {
    for (language, locale) in [("ko", Locale::Ko), ("en", Locale::En)] {
        for page in [false, true] {
            let mut data = busy();
            data["snapshot"]["modes"]["locale"] = json!(language);
            let mut r = Rig::home(&data);
            if page {
                r.key('g');
                assert!(r.screen.open_goal().is_some());
            }
            r.size = (48, 15);
            r.settle();
            assert!(!r.event(q()));
            r.settle();
            let shown = r.draw();
            // Its frame is whole, also where it covers half of a wide letter.
            let mut asked = String::new();
            let rows = shown.lines().skip_while(|l| !l.contains('┌')).skip(1);
            for row in rows.take_while(|l| !l.contains('└')) {
                let parts: Vec<_> = row.split('│').collect();
                assert_eq!(parts.len(), 3, "{row}\n{shown}");
                asked.push_str(parts[1].trim());
            }
            let bare = |text: &str| text.replace(' ', "");
            for text in [
                T::ExitTitle,
                T::ExitBackground,
                T::ExitPause,
                T::ExitStop,
                T::KeysExit,
            ] {
                let text = text.text(locale);
                assert!(bare(&asked).contains(&bare(text)), "{text}\n{shown}");
            }
            r.key('2');
            r.until("an exit", |r| r.screen.left().is_some());
            assert_eq!(r.screen.left(), Some(ExitChoice::Pause));
        }
    }
}
