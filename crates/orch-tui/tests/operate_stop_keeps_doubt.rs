//! A stop that did not go out says nothing about the action before it, whose result nobody knows
//! (DESIGN.md §27.12). A new state still ends that doubt, and so does a stop that went out.
#[path = "support/operate.rs"]
mod rig;

use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::json;
use std::sync::atomic::Ordering::SeqCst;

fn presses(r: &mut Rig, key: char, fate: u8, word: T) {
    r.settle();
    r.wire.fate.store(fate, SeqCst);
    r.key(key);
    r.until("the end of the wait", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(word), "{key}");
}

/// Several more polls of the feed, in which nothing may be sent.
fn go_on(r: &mut Rig) {
    let polls = r.wire.polls.load(SeqCst);
    r.until("more polls", |r| r.wire.polls.load(SeqCst) > polls + 3);
}

fn stops_without_an_engine(r: &mut Rig) {
    r.lose();
    r.key('!');
    assert_eq!(r.screen.notice(), Some(T::StopUnsent));
}

fn comes_back(r: &mut Rig) {
    r.reconnect();
    go_on(r);
    assert_eq!(r.screen.notice(), Some(T::StopUnsent));
    assert!(r.none_sent());
}

#[test]
fn a_stop_that_did_not_go_out_does_not_hide_that_the_answer_is_unknown() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    presses(&mut r, '1', DROP, T::NoAnswer);
    stops_without_an_engine(&mut r);
    comes_back(&mut r);
    presses(&mut r, '1', UNSENT, T::NoAnswer);
    go_on(&mut r);
    assert!(r.none_sent());
}

#[test]
fn the_same_with_an_engine_that_is_there() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    presses(&mut r, '1', DROP, T::NoAnswer);
    r.wire.fate.store(UNSENT, SeqCst);
    r.key('!');
    r.until("the word on the stop", |r| {
        r.screen.notice() == Some(T::StopUnsent)
    });
    go_on(&mut r);
    presses(&mut r, '1', UNSENT, T::NoAnswer);
    assert!(r.none_sent());
}

#[test]
fn without_such_an_answer_the_next_one_is_only_unsent() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    stops_without_an_engine(&mut r);
    comes_back(&mut r);
    presses(&mut r, '1', UNSENT, T::Late);
}

/// The person still has to hear that the stop did not go out.
#[test]
fn a_new_state_ends_the_doubt_and_leaves_the_word_on_the_stop() {
    let mut data = scenario("s1_web");
    let script = data["script"].as_array_mut().unwrap();
    let mut newer = script[0].clone();
    newer["after_s"] = json!(60);
    newer["event"]["session"]["blueprint"]["version"] = json!(2);
    newer["event"]["session"]["blueprint"]["hash"] = json!("sha256:g1-v2");
    *script = vec![script[0].clone(), newer];
    let mut r = Rig::start(&data, 7.0, OPERATE);
    presses(&mut r, 'c', DROP, T::NoAnswer);
    stops_without_an_engine(&mut r);
    r.advance(60.0);
    comes_back(&mut r);
    presses(&mut r, 'c', UNSENT, T::Late);
}

#[test]
fn a_stop_that_may_have_gone_out_ends_the_doubt_as_before() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    presses(&mut r, '1', DROP, T::NoAnswer);
    r.wire.fate.store(DROP, SeqCst);
    r.key('!');
    r.until("the word on the stop", |r| {
        r.screen.notice() == Some(T::StopUnknown)
    });
    r.lose();
    r.reconnect();
    go_on(&mut r);
    assert_eq!(r.screen.notice(), Some(T::StopUnknown));
    presses(&mut r, '1', UNSENT, T::Late);

    let mut r = Rig::load("s0_three_questions", 5.0);
    presses(&mut r, '1', DROP, T::NoAnswer);
    r.wire.fate.store(ACCEPT, SeqCst);
    r.key('!');
    r.until("the stop", |r| r.screen.notice() == Some(T::StopDone));
    r.lose();
    r.reconnect();
    go_on(&mut r);
    assert_eq!(r.screen.notice(), Some(T::StopDone));
    presses(&mut r, '1', UNSENT, T::Late);
    assert!(r.none_sent());
}
