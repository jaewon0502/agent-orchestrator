//! An answer that does not come is not a lost connection. What was sent is never sent again, a
//! full stop goes out once or is reported as not sent, and nothing unknown is called a success.
#[path = "support/operate.rs"]
mod rig;

use orch_contract::ActionKind;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use std::sync::atomic::Ordering::SeqCst;

fn questions() -> Rig {
    Rig::load("s0_three_questions", 5.0)
}

fn fate(r: &Rig, fate: u8) {
    r.wire.fate.store(fate, SeqCst);
}

fn stops(r: &Rig) -> usize {
    let kinds = r.kinds();
    kinds.iter().filter(|k| **k == ActionKind::Stop).count()
}

fn writes(r: &Rig) -> usize {
    r.sent().len() - stops(r)
}

/// Several more polls of the feed, in which nothing may be sent again.
fn go_on(r: &mut Rig) {
    let polls = r.wire.polls.load(SeqCst);
    r.until("more polls", |r| r.wire.polls.load(SeqCst) > polls + 3);
}

fn lose(r: &mut Rig) {
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
}

/// The connection returns, to an engine in the state of `name` that calls itself `run`.
fn come_back(r: &mut Rig, name: &str, run: &str) {
    let text = scenario(name).to_string();
    assert!(text.contains("\"run-1\""));
    let text = text.replace("\"run-1\"", &format!("\"{run}\""));
    let mut engine = orch_mock::MockEngine::from_json(&text).unwrap();
    engine.advance(5.0).unwrap();
    *r.mock.lock().unwrap() = engine;
    r.wire.down.store(false, SeqCst);
    r.until("a connection", |r| r.screen.connected());
}

/// The answer to `1` is on its way, and the person presses `!`.
fn stop_while_waiting(r: &mut Rig) {
    r.wire.hold_answer.store(true, SeqCst);
    r.key('1');
    r.until("the request", |r| r.wire.waiting.load(SeqCst));
    r.key('!');
    assert_eq!(r.screen.notice(), Some(T::StopSent));
}

#[test]
fn a_late_answer_ends_the_request_and_not_the_connection() {
    for lost in [DROP, BUSY] {
        let mut r = questions();
        fate(&r, lost);
        r.key('1');
        r.until("the end of the wait", |r| !r.screen.busy());
        assert_eq!(r.screen.notice(), Some(T::NoAnswer));
        go_on(&mut r);
        // Nothing changed, so there is nothing to look at yet.
        assert_eq!(r.screen.notice(), Some(T::NoAnswer));
        assert!(r.screen.connected());
        assert_eq!(r.wire.hellos.load(SeqCst), 1);
        assert!(r.none_sent());
    }
}

#[test]
fn a_new_state_after_an_unknown_result_is_no_success() {
    let mut r = questions();
    fate(&r, LATE);
    r.key('1');
    r.until("the new state", |r| r.screen.notice() == Some(T::NewState));
    go_on(&mut r);
    assert_eq!(r.screen.notice(), Some(T::NewState));
    assert_eq!((writes(&r), r.wire.hellos.load(SeqCst)), (1, 1));
}

#[test]
fn a_stop_behind_a_late_answer_goes_out_once() {
    let mut r = questions();
    stop_while_waiting(&mut r);
    fate(&r, DROP);
    r.wire.hold_answer.store(false, SeqCst);
    r.until("the stop", |r| stops(r) == 1);
    r.until("its answer", |r| !r.screen.busy());
    go_on(&mut r);
    assert_eq!((stops(&r), writes(&r)), (1, 0));
    assert_eq!(r.wire.hellos.load(SeqCst), 1);
}

#[test]
fn a_stop_that_the_loss_kept_back_is_called_unsent() {
    let mut r = questions();
    stop_while_waiting(&mut r);
    r.wire.down.store(true, SeqCst);
    r.wire.hold_answer.store(false, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    r.wire.down.store(false, SeqCst);
    r.until("a connection", |r| r.screen.connected());
    go_on(&mut r);
    assert!(r.none_sent());
}

#[test]
fn an_unsent_stop_and_an_unanswered_one_are_told_apart() {
    // Behind a request that the loss ends: never sent.
    let mut r = questions();
    stop_while_waiting(&mut r);
    r.wire.down.store(true, SeqCst);
    r.wire.hold_answer.store(false, SeqCst);
    r.until_shown(ko(T::StopUnsent));
    // Without a connection: never sent.
    r.key('!');
    assert_eq!(r.screen.notice(), Some(T::StopUnsent));
    assert_eq!(stops(&r), 0);

    // Sent, carried out, and no answer: unknown, and not sent again.
    let mut r = questions();
    fate(&r, LATE);
    r.key('!');
    r.until("the word on the stop", |r| {
        r.screen.notice() == Some(T::StopUnknown)
    });
    go_on(&mut r);
    assert_eq!((stops(&r), r.screen.notice()), (1, Some(T::StopUnknown)));
    assert_eq!(r.wire.hellos.load(SeqCst), 1);
}

#[test]
fn a_late_answer_voids_the_writes_and_the_screen_before_it() {
    let r = questions();
    let watch = r.watch();
    let request = |id: &str| {
        let mock = r.mock.lock().unwrap();
        let session = &mock.state().phase0[0];
        let params = orch_contract::ActionParams::Phase0Answer {
            question_id: session.questions[0].question_id.clone(),
            choice: orch_contract::AnswerChoice::Opt1,
            free_text: None,
        };
        let goal = orch_contract::TargetRef::new(orch_contract::ids::Kind::Goal, &session.goal_id);
        let expect = orch_contract::Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        };
        orch_contract::ActionRequest::new(id, params, None, goal.ok(), expect)
    };
    r.wire.hold_answer.store(true, SeqCst);
    let drawn = watch.latest_frame().unwrap();
    let first = watch.act(request("a")).unwrap();
    let behind = watch.act(request("b")).unwrap();
    fate(&r, DROP);
    r.wire.hold_answer.store(false, SeqCst);
    use orch_tui::link::LinkError::{InvalidAction, NoAnswer, Offline};
    assert_eq!(first.recv_timeout(LIMIT).unwrap(), Err(NoAnswer));
    assert_eq!(behind.recv_timeout(LIMIT).unwrap(), Err(Offline));
    // Only what is drawn after it can be answered.
    assert!(!drawn.writable() && watch.latest_frame().unwrap().writable());
    let old = watch.act_from_frame(&drawn, request("c"));
    assert_eq!(old.err(), Some(InvalidAction));
    assert!(r.sent().is_empty());
}

#[test]
fn a_request_that_was_only_taken_is_not_called_done() {
    let mut r = questions();
    fate(&r, ACCEPT);
    r.key('1');
    r.until_shown(ko(T::Settling));
    let shown = r.draw();
    assert!(!shown.contains(ko(T::Done)), "{shown}");
    assert!(r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::Received));
}

#[test]
fn a_restarted_engine_ends_the_wait_with_an_unknown_result() {
    let mut r = questions();
    fate(&r, ACCEPT);
    r.key('1');
    r.until_shown(ko(T::Settling));
    // A lost connection alone does not end it.
    for (run, waits) in [("run-1", true), ("run-2", false)] {
        lose(&mut r);
        come_back(&mut r, "s0_three_questions", run);
        assert_eq!(r.screen.busy(), waits, "{run}");
    }
    assert_eq!(r.screen.notice(), Some(T::Unknown));
    assert!(r.none_sent());
}

#[test]
fn what_comes_by_itself_never_covers_the_word_on_a_stop() {
    // The wait ends as unknown, with a new state, or the goal of the page is gone.
    for (name, run) in [
        ("s0_three_questions", "run-2"),
        ("home_running", "run-2"),
        ("home_running", "run-1"),
    ] {
        let mut r = questions();
        fate(&r, ACCEPT);
        r.key('1');
        r.until_shown(ko(T::Settling));
        lose(&mut r);
        r.key('!');
        assert_eq!(r.screen.notice(), Some(T::StopUnsent));
        come_back(&mut r, name, run);
        go_on(&mut r);
        assert_eq!(r.screen.notice(), Some(T::StopUnsent), "{name} {run}");
        assert!(r.none_sent());
    }
}

#[test]
fn the_word_on_a_stop_gives_way_to_what_the_person_does_next() {
    let mut r = questions();
    lose(&mut r);
    r.key('!');
    come_back(&mut r, "s0_three_questions", "run-2");
    r.settle();
    assert_eq!(r.screen.notice(), Some(T::StopUnsent));
    r.key('1');
    r.until("the answer", |r| !r.screen.busy() && !r.sent().is_empty());
    assert_ne!(r.screen.notice(), Some(T::StopUnsent));
    assert_eq!((stops(&r), writes(&r)), (0, 1));
}

fn folder_lookups(r: &Rig) -> usize {
    let lookups = r.wire.lookups.lock().unwrap();
    lookups.iter().filter(|name| *name == "folder").count()
}

/// In a large repository the engine can take longer over the folder than the client waits.
#[test]
fn a_late_lookup_is_shown_as_failed_and_asked_again_only_by_the_person() {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = serde_json::json!("git");
    // The line of a new goal opens with the connection, and looks at the folder at once.
    let mut r = Rig::opening(&data, 0.0, OPERATE, true);
    *r.wire.slow.lock().unwrap() = Some("folder");
    r.wire.down.store(false, SeqCst);
    r.until("a connection", |r| r.screen.connected());
    r.key('/');
    r.key('x');
    r.until_shown(ko(T::LoadFailed));
    for _ in 0..3 {
        go_on(&mut r);
        r.settle();
    }
    assert!(r.screen.connected());
    assert_eq!((folder_lookups(&r), r.wire.hellos.load(SeqCst)), (1, 1));
    assert!(r.none_sent());

    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Loading));
    r.until("the second try", |r| folder_lookups(r) == 2);
    r.until("its end", |r| r.screen.notice().is_none());
    assert!(r.draw().contains(ko(T::LoadFailed)));
    r.settle();
    assert_eq!(folder_lookups(&r), 2);
    assert!(r.none_sent());

    *r.wire.slow.lock().unwrap() = None;
    r.enter();
    r.until_shown(ko(T::FolderGit));
    assert_eq!(r.screen.notice(), None);
    r.settle();
    r.enter();
    r.until("the goal", |r| writes(r) == 1);
}

/// The link looks at the folder once more before it starts a goal there.
#[test]
fn a_goal_that_a_late_lookup_kept_back_is_called_unsent() {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = serde_json::json!("git");
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.key('/');
    r.key('x');
    r.until_shown(ko(T::FolderGit));
    r.settle();
    *r.wire.slow.lock().unwrap() = Some("folder");
    r.enter();
    r.until("the answer", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::Late));
    assert!(r.none_sent() && r.screen.connected());
    assert!(r.screen.cursor().is_some());
}
