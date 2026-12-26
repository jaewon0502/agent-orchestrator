//! A key that comes while the page is looked up is refused. The person is told so even where the
//! answer comes before the next drawing, and nothing is sent later by itself (DESIGN.md §26.11).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::ActionKind;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::json;
use std::{
    sync::{Arc, MutexGuard, atomic::Ordering::SeqCst},
    thread::sleep,
    time::{Duration, Instant},
};

type Slow<'a> = MutexGuard<'a, Option<&'static str>>;

/// A folder without goals, whose home opens on the line of a new one. Its lookup waits for the
/// lock of `slow`, which the caller holds.
fn home(size: (u16, u16)) -> Rig {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    let mut r = Rig::opening(&data, 0.0, OPERATE, true);
    r.size = size;
    r
}

/// Write the sentence of a new goal, whose folder is still being looked up. The lookup holds the
/// Mock engine too, so nothing may ask it what was sent until the lookup is let go.
fn sentence(r: &mut Rig) {
    r.wire.down.store(false, SeqCst);
    r.until("a connection", |r| r.screen.connected());
    r.key('/');
    "abc".chars().for_each(|c| r.key(c));
    let shown = r.draw();
    assert!(
        shown.contains("abc") && shown.contains(ko(T::Loading)),
        "{shown}"
    );
    assert!(r.screen.looking());
    assert_eq!(r.screen.notice(), None);
}

/// Let the answer come all the way to the screen, which is not drawn meanwhile.
fn answer(r: &Rig, slow: Slow) {
    let polls = r.wire.polls.load(SeqCst);
    drop(slow);
    let end = Instant::now() + LIMIT;
    while r.wire.polls.load(SeqCst) < polls + 3 {
        assert!(Instant::now() < end, "no answer");
        sleep(Duration::from_millis(1));
    }
}

fn lookups(r: &Rig, name: &str) -> usize {
    let all = r.wire.lookups.lock().unwrap();
    all.iter().filter(|n| *n == name).count()
}

#[test]
fn a_refused_enter_is_told_whenever_the_answer_comes() {
    for size in [(48, 20), (100, 50)] {
        for drawn in [false, true] {
            let mut r = home(size);
            let wire = Arc::clone(&r.wire);
            let slow = wire.slow.lock().unwrap();
            sentence(&mut r);
            r.enter();
            assert_eq!(r.screen.notice(), Some(T::Loading));
            if drawn {
                r.draw();
                assert_eq!(r.screen.notice(), Some(T::Loading));
            }
            answer(&r, slow);
            // The first drawing after it says so, and the sentence is still there.
            let shown = r.draw();
            assert!(!r.screen.looking());
            assert_eq!(r.screen.notice(), Some(T::Changed), "{size:?} {drawn}");
            let told = ko(T::Changed).split(' ').next().unwrap();
            assert!(shown.contains(told) && shown.contains("abc"), "{shown}");
            // The refused key does nothing later, however long the person waits.
            for _ in 0..3 {
                r.settle();
            }
            assert_eq!(r.screen.notice(), Some(T::Changed));
            assert!(r.none_sent(), "{:?}", r.kinds());

            r.enter();
            r.until("the goal", |r| !r.sent().is_empty());
            assert_eq!(r.kinds(), [ActionKind::Phase0Start]);
        }
    }
}

#[test]
fn a_lookup_without_a_key_ends_without_a_word() {
    let mut r = home((100, 50));
    let wire = Arc::clone(&r.wire);
    let slow = wire.slow.lock().unwrap();
    sentence(&mut r);
    answer(&r, slow);
    let shown = r.draw();
    assert_eq!(r.screen.notice(), None);
    assert!(shown.contains(ko(T::FolderGit)), "{shown}");
}

/// The page itself says that the lookup failed, and the next Enter looks again. That Enter is not
/// a refused one, so what it asked for says enough when it is there.
#[test]
fn a_refused_enter_is_told_when_the_lookup_fails() {
    for drawn in [false, true] {
        let mut r = home((100, 50));
        let wire = Arc::clone(&r.wire);
        let mut slow = wire.slow.lock().unwrap();
        sentence(&mut r);
        *slow = Some("folder");
        r.enter();
        if drawn {
            r.draw();
        }
        answer(&r, slow);
        let shown = r.draw();
        assert_eq!(r.screen.notice(), Some(T::Changed));
        assert!(shown.contains(ko(T::LoadFailed)), "{shown}");
        r.settle();
        assert_eq!(lookups(&r, "folder"), 1);
        assert!(r.none_sent());

        *r.wire.slow.lock().unwrap() = None;
        r.enter();
        assert_eq!(r.screen.notice(), Some(T::Loading));
        r.until_shown(ko(T::FolderGit));
        assert_eq!(r.screen.notice(), None);
        assert_eq!(lookups(&r, "folder"), 2);
        assert!(r.none_sent());
    }
}

/// The page of a hold whose diagnosis is still being looked up.
fn hold(r: &mut Rig) {
    r.enter();
    r.draw();
    assert!(r.screen.looking() && r.screen.open_goal().is_some());
}

/// Every page with a lookup refuses keys the same way.
#[test]
fn a_refused_key_of_a_hold_is_told_too() {
    for (key, drawn) in [('1', false), ('1', true), ('\n', false), ('\n', true)] {
        let mut r = Rig::start(&scenario("hold_blocked"), 16.0, OPERATE);
        let wire = Arc::clone(&r.wire);
        let slow = wire.slow.lock().unwrap();
        hold(&mut r);
        r.now += Duration::from_secs(1);
        r.press(if key == '\n' {
            KeyCode::Enter
        } else {
            KeyCode::Char(key)
        });
        assert_eq!(r.screen.notice(), Some(T::Loading));
        if drawn {
            r.draw();
        }
        answer(&r, slow);
        let shown = r.draw();
        assert!(shown.contains(ko(T::Tries)), "{shown}");
        assert_eq!(r.screen.notice(), Some(T::Changed), "{key:?} {drawn}");
        r.settle();
        assert!(r.none_sent());
    }
}

/// The cards that `v` asked for come before the page is there again, for which the next key was
/// refused. Their answer takes away its own "loading" and not the word about that key.
#[test]
fn the_cards_of_an_editor_leave_the_word_there() {
    for key in ['1', 'v'] {
        let mut r = Rig::start(&scenario("hold_blocked"), 16.0, OPERATE);
        let spec = json!({"goal_id": "G1", "card_id": "C00012", "cards_json": "{}\n", "hash": "h"});
        let mut answers = r.wire.answers.lock().unwrap();
        answers.insert("card_spec".into(), spec);
        drop(answers);
        r.enter();
        r.until_shown(ko(T::Tries));
        r.settle();
        let wire = Arc::clone(&r.wire);
        let slow = wire.slow.lock().unwrap();
        r.key('v');
        assert_eq!(r.screen.notice(), Some(T::Loading));
        assert!(!r.screen.looking());
        // Back, and to the same hold again, which looks its diagnosis up once more.
        r.press(KeyCode::Esc);
        r.draw();
        assert_eq!(r.screen.notice(), None);
        r.now += Duration::from_secs(1);
        hold(&mut r);
        r.now += Duration::from_secs(1);
        r.key(key);
        assert_eq!(r.screen.notice(), Some(T::Loading));
        r.draw();
        answer(&r, slow);
        r.draw();
        assert!(!r.screen.looking());
        assert_eq!((lookups(&r, "card_spec"), lookups(&r, "diagnosis")), (1, 2));
        assert_eq!(r.screen.notice(), Some(T::Changed), "{key}");
        assert!(r.none_sent());
    }
}

/// The word is about the page that the key was for, and stays there.
#[test]
fn an_answer_after_the_person_left_says_nothing() {
    for drawn in [false, true] {
        // The home has no lookup of its own.
        let mut r = Rig::start(&scenario("hold_blocked"), 16.0, OPERATE);
        let wire = Arc::clone(&r.wire);
        let slow = wire.slow.lock().unwrap();
        hold(&mut r);
        r.key('1');
        assert_eq!(r.screen.notice(), Some(T::Loading));
        r.press(KeyCode::Esc);
        if drawn {
            r.draw();
        }
        answer(&r, slow);
        r.draw();
        assert_eq!(r.screen.notice(), None);
        assert!(r.none_sent());

        // The line of a new goal, closed by its Esc.
        let mut r = home((100, 50));
        let wire = Arc::clone(&r.wire);
        let slow = wire.slow.lock().unwrap();
        sentence(&mut r);
        r.enter();
        r.press(KeyCode::Esc);
        if drawn {
            r.draw();
        }
        answer(&r, slow);
        let shown = r.draw();
        assert!(!shown.contains("abc"), "{shown}");
        assert_eq!(r.screen.notice(), Some(T::Cancelled));
        assert!(r.none_sent());
    }
}

/// The briefing of a finished goal is read again, and its Esc leads straight to the home.
#[test]
fn the_word_does_not_follow_the_person_home() {
    for (leaves, drawn) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut data = scenario("s5_undo");
        let script = data["script"].as_array_mut().unwrap();
        let mut merged = script[0].clone();
        merged["event"]["card"]["card_id"] = json!("C00030");
        merged["after_s"] = json!(40.0);
        script.push(merged);
        let mut r = Rig::start(&data, 35.0, OPERATE);
        r.key('g');
        r.until_shown(ko(T::Results));
        r.settle();
        let wire = Arc::clone(&r.wire);
        r.advance(10.0);
        let slow = wire.slow.lock().unwrap();
        r.until_still("the reread", |r| r.screen.looking());
        r.now += Duration::from_secs(1);
        r.key('x');
        assert_eq!(r.screen.notice(), Some(T::Loading), "{}", r.draw());
        if drawn {
            r.draw();
        }
        if leaves {
            r.press(KeyCode::Esc);
            r.draw();
            assert_eq!(r.screen.notice(), None);
        }
        answer(&r, slow);
        r.draw();
        assert_eq!(r.screen.notice(), (!leaves).then_some(T::Changed));
        assert!(r.none_sent());
    }
}

/// A key held down comes as one press after another. It adds no word of its own, and does not
/// take away the one about the first press.
#[test]
fn a_second_enter_so_soon_leaves_the_word_there() {
    let mut r = home((100, 50));
    let wire = Arc::clone(&r.wire);
    let slow = wire.slow.lock().unwrap();
    sentence(&mut r);
    r.enter();
    answer(&r, slow);
    for _ in 0..5 {
        r.draw();
        r.now += Duration::from_millis(100);
        r.enter();
    }
    assert_eq!(r.screen.notice(), Some(T::Changed));
    assert!(r.none_sent());
}
