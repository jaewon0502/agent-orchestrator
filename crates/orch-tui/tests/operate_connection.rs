//! What the operating screen says while it has no engine: not connected yet, lost, or ended by
//! a full stop. It names a stop only when the engine's last frame recorded one.
#[path = "support/operate.rs"]
mod rig;

use orch_tui::i18n::ScreenText as T;
use rig::*;
use std::sync::atomic::Ordering::SeqCst;

const AWAY: [T; 3] = [T::Connecting, T::Offline, T::StoppedAway];

/// The one text of `AWAY` that is on the screen.
#[track_caller]
fn away(r: &mut Rig) -> Option<T> {
    let shown = r.draw();
    let mut said = AWAY.into_iter().filter(|&t| shown.contains(ko(t)));
    let first = said.next();
    assert_eq!(said.next(), None, "{shown}");
    first
}

fn lose(r: &mut Rig) {
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
}

fn repair(r: &mut Rig) {
    r.wire.down.store(false, SeqCst);
    r.until("a connection", |r| r.screen.connected());
}

fn stops_all(r: &Rig) -> bool {
    let mock = r.mock.lock().unwrap();
    mock.state().engine.stops.iter().any(|s| s.scope == "all")
}

#[test]
fn a_key_before_the_first_connection_leaves_no_refusal_behind() {
    let mut r = Rig::opening(&scenario("s0_empty_folder"), 0.0, OPERATE, true);
    assert_eq!(away(&mut r), Some(T::Connecting));
    r.key('/');
    assert_eq!(r.screen.notice(), Some(T::Connecting));
    repair(&mut r);
    assert_eq!(r.screen.notice(), None);
    assert_eq!(away(&mut r), None);
    // The refused key was not kept either.
    r.settle();
    r.key('/');
    assert!(r.draw().contains(ko(T::NewGoal)));
    assert!(r.none_sent());
}

#[test]
fn a_lost_connection_is_not_a_first_one_and_its_refusal_goes_with_it() {
    let mut r = Rig::load("s0_empty_folder", 0.0);
    lose(&mut r);
    assert_eq!(away(&mut r), Some(T::Offline));
    r.key('/');
    assert_eq!(r.screen.notice(), Some(T::Offline));
    repair(&mut r);
    assert_eq!((r.screen.notice(), away(&mut r)), (None, None));
}

#[test]
fn a_reconnection_keeps_what_was_said_about_a_request() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.wire.fate.store(DROP, SeqCst);
    r.key('1');
    r.until("the end of the wait", |r| !r.screen.busy());
    lose(&mut r);
    repair(&mut r);
    assert_eq!(r.screen.notice(), Some(T::NoAnswer));

    // This one was carried out, so the state it comes back to is a new one.
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.wire.lose_answer.store(true, SeqCst);
    r.key('1');
    r.until("the loss", |r| !r.screen.connected());
    assert_eq!(r.screen.notice(), Some(T::Unknown));
    repair(&mut r);
    assert_eq!(r.screen.notice(), Some(T::NewState));
}

#[test]
fn an_engine_that_a_full_stop_ended_is_called_stopped() {
    let mut r = Rig::load("home_stopped", 0.0);
    // One stopped card is no full stop.
    assert!(!stops_all(&r));
    lose(&mut r);
    assert_eq!(away(&mut r), Some(T::Offline));
    repair(&mut r);

    r.key('!');
    r.until("the stop", |r| r.screen.notice() == Some(T::StopDone));
    assert!(stops_all(&r));
    r.until_shown(ko(T::Stopped));
    lose(&mut r);
    assert_eq!(away(&mut r), Some(T::StoppedAway));
    // It is a state, not a guess about the next connection.
    repair(&mut r);
    assert_eq!(away(&mut r), None);
}

#[test]
fn a_stop_that_the_screen_never_saw_recorded_is_not_claimed() {
    let mut r = Rig::load("home_stopped", 0.0);
    r.wire.hold_events.store(true, SeqCst);
    r.key('!');
    r.until("the stop", |r| r.screen.notice() == Some(T::StopDone));
    lose(&mut r);
    assert_eq!(away(&mut r), Some(T::Offline));
}
