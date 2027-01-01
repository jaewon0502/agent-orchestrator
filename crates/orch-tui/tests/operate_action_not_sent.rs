//! An action that could not be handed over is not one whose answer was lost (DESIGN.md §27.12):
//! the person hears that nothing was sent and may press again. The screen sends nothing by itself.
#[path = "support/operate.rs"]
mod rig;

use orch_contract::{ActionKind, Locale};
use orch_tui::{i18n::ScreenText as T, link::LinkError};
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

const LANGUAGES: [(&str, Locale); 2] = [("ko", Locale::Ko), ("en", Locale::En)];

fn fate(r: &Rig, fate: u8) {
    r.wire.fate.store(fate, SeqCst);
}

/// Several more polls of the feed, in which nothing may be sent.
fn go_on(r: &mut Rig) {
    let polls = r.wire.polls.load(SeqCst);
    r.until("more polls", |r| r.wire.polls.load(SeqCst) > polls + 3);
}

/// The words without the breaks that a narrow line puts between them.
fn squash(text: &str) -> String {
    text.split_whitespace().collect()
}

fn says(r: &mut Rig, text: T, locale: Locale) {
    let shown = r.draw();
    assert!(
        squash(&shown).contains(&squash(text.text(locale))),
        "{shown}"
    );
}

fn speaking(name: &str, language: &str) -> Value {
    let mut data = scenario(name);
    data["snapshot"]["modes"]["locale"] = json!(language);
    data
}

#[test]
fn an_action_that_did_not_go_out_is_called_unsent_and_can_be_pressed_again() {
    for (language, locale) in LANGUAGES {
        let mut r = Rig::start(&speaking("s0_three_questions", language), 5.0, OPERATE);
        fate(&r, UNSENT);
        r.key('1');
        r.until("the end of the wait", |r| !r.screen.busy());
        assert_eq!(r.screen.notice(), Some(T::Late));
        says(&mut r, T::Late, locale);
        go_on(&mut r);
        // The subscription is alive, and nobody pressed anything.
        assert!(r.screen.connected() && r.none_sent());
        assert_eq!(r.wire.hellos.load(SeqCst), 1);
        r.settle();
        r.key('1');
        r.until("the second try", |r| !r.screen.busy());
        go_on(&mut r);
        assert_eq!(r.kinds(), [ActionKind::Phase0Answer]);
        assert_ne!(r.screen.notice(), Some(T::Late));
    }
}

#[test]
fn an_action_whose_answer_was_lost_stays_unknown() {
    for (language, locale) in LANGUAGES {
        for lost in [DROP, BUSY] {
            let mut r = Rig::start(&speaking("s0_three_questions", language), 5.0, OPERATE);
            fate(&r, lost);
            r.key('1');
            r.until("the end of the wait", |r| !r.screen.busy());
            assert_eq!(r.screen.notice(), Some(T::NoAnswer));
            says(&mut r, T::NoAnswer, locale);
        }
    }
}

#[test]
fn an_exit_that_did_not_go_out_keeps_its_question_and_its_words() {
    for (language, locale) in LANGUAGES {
        for (key, lost) in [('1', UNSENT), ('2', UNSENT), ('3', UNSENT), ('1', DROP)] {
            let mut data = speaking("exit_foreground_busy", language);
            data["script"] = json!([]);
            let mut r = Rig::home(&data);
            r.key('q');
            r.settle();
            fate(&r, lost);
            r.key(key);
            r.until("an answer", |r| r.screen.notice().is_some());
            assert_eq!(r.screen.notice(), Some(T::ExitUnclear), "{key}");
            says(&mut r, T::ExitUnclear, locale);
            says(&mut r, T::ExitTitle, locale);
            assert!(r.screen.left().is_none() && r.none_sent());
        }
    }
}

#[test]
fn a_full_stop_that_did_not_go_out_is_called_unsent() {
    for (language, locale) in LANGUAGES {
        for (lost, text) in [(UNSENT, T::StopUnsent), (DROP, T::StopUnknown)] {
            let mut r = Rig::start(&speaking("s0_three_questions", language), 5.0, OPERATE);
            fate(&r, lost);
            r.key('!');
            r.until("the word on the stop", |r| {
                r.screen.notice() != Some(T::StopSent)
            });
            assert_eq!(r.screen.notice(), Some(text));
            says(&mut r, text, locale);
            go_on(&mut r);
            assert!(r.screen.connected() && r.none_sent());
        }
    }
}

/// A blueprint whose cancel the engine asks about, each time it is asked for. A new version of
/// the blueprint comes after a minute.
fn asks_before_a_cancel() -> Rig {
    let mut data = scenario("s1_web");
    let modal = scenario("s3_arena");
    let asks = |r: &&Value| r["response"]["status"] == "needs_confirm";
    let mut ask = modal["responses"].as_array().unwrap().iter().find(asks);
    let mut ask = ask.take().unwrap().clone();
    ask["match"] = json!({"action": "blueprint_cancel"});
    ask["response"]["challenge"]["op"] = json!("blueprint_cancel");
    ask["response"]["challenge"]["op_label"]["key"] = json!("action.blueprint_cancel.label");
    let mut again = ask.clone();
    again["response"]["challenge"]["challenge_id"] = json!("ch-2");
    data["responses"] = json!([ask, again]);
    let script = data["script"].as_array_mut().unwrap();
    let mut newer = script[0].clone();
    newer["after_s"] = json!(60);
    newer["event"]["session"]["blueprint"]["version"] = json!(2);
    newer["event"]["session"]["blueprint"]["hash"] = json!("sha256:g1-v2");
    *script = vec![script[0].clone(), newer];
    Rig::start(&data, 7.0, OPERATE)
}

#[test]
fn a_confirmation_that_did_not_go_out_closes_its_dialog() {
    let mut r = asks_before_a_cancel();
    r.key('c');
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    fate(&r, UNSENT);
    r.enter();
    r.until("the end of the wait", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::Late));
    go_on(&mut r);
    assert!(!r.draw().contains(ko(T::KeysDialog)));
    assert_eq!(r.kinds(), [ActionKind::BlueprintCancel]);
}

#[test]
fn the_text_of_a_goal_that_did_not_go_out_stays_and_goes_out_once() {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.key('/');
    for c in "mapapp".chars() {
        r.key(c);
    }
    r.until_shown(ko(T::FolderGit));
    r.settle();
    fate(&r, UNSENT);
    r.enter();
    r.until("the end of the wait", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::Late));
    assert!(r.none_sent() && r.draw().contains("mapapp"));
    r.settle();
    r.enter();
    r.until("the goal", |r| !r.none_sent());
    go_on(&mut r);
    assert_eq!(r.kinds(), [ActionKind::Phase0Start]);
}

#[test]
fn a_picture_that_was_not_asked_for_is_called_unsent() {
    let mut r = Rig::start(&scenario("s5_proof_web"), 35.0, OPERATE);
    r.screen.set_state_dir("/work/orch-state".into());
    r.screen.set_viewer(|_| panic!("nothing to show"));
    r.key('g');
    r.settle();
    fate(&r, UNSENT);
    r.key('o');
    r.until("the answer", |r| r.screen.notice().is_some());
    assert_eq!(r.screen.notice(), Some(T::Late));
    assert!(r.none_sent());
}

/// Opening a picture changes nothing, so that it did not go out is no news about the action before.
#[test]
fn an_unsent_picture_does_not_hide_that_the_action_before_is_unknown() {
    let mut data = scenario("s5_proof_web");
    let read = scenario("s5_web")["responses"][0].clone();
    assert_eq!(read["match"]["action"], "briefing_mark_read");
    data["responses"].as_array_mut().unwrap().push(read);
    let mut r = Rig::start(&data, 35.0, OPERATE);
    r.screen.set_state_dir("/work/orch-state".into());
    r.screen.set_viewer(|_| panic!("nothing to show"));
    r.key('g');
    r.settle();
    // The engine carries it out, but neither its answer nor the new state has come.
    r.wire.hold_events.store(true, SeqCst);
    fate(&r, LATE);
    r.key('x');
    r.until("the end of the wait", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::NoAnswer));
    for key in ['o', 'x', 'o'] {
        r.settle();
        fate(&r, UNSENT);
        r.key(key);
        r.until("the end of the wait", |r| !r.screen.busy());
        says(&mut r, T::NoAnswer, Locale::Ko);
    }
    assert_eq!(r.kinds(), [ActionKind::BriefingMarkRead]);
    r.wire.hold_events.store(false, SeqCst);
    r.until("the new state", |r| r.screen.notice() == Some(T::NewState));
}

/// A follow-up of a finished goal with its sentence written. The engine opens one draft for it and
/// gives the same one when it is asked again.
fn follow_up() -> Rig {
    let mut data = scenario("s5_web");
    let open = data["responses"][1].clone();
    assert_eq!(open["match"]["action"], "goal_followup");
    data["queries"]["folder"] = open["events"][1]["session"]["folder"].clone();
    let mut again = open.clone();
    again["events"] = json!([]);
    let mut filled = open["events"][1].clone();
    filled["session"]["input_text"]["text"] = json!("mapapp");
    let start = json!({"match": {"action": "phase0_start"}, "events": [filled], "response": {
        "request_id": "", "status": "accepted", "result": {"kind": "goal", "goal_id": "G4"}}});
    let responses = data["responses"].as_array_mut().unwrap();
    responses.extend([again, start]);
    let mut r = Rig::start(&data, 35.0, OPERATE);
    r.key('g');
    r.settle();
    r.key('3');
    r.until_shown("/work/demo");
    for c in "mapapp".chars() {
        r.key(c);
    }
    r.settle();
    r
}

/// Send the follow-up, and let `lost` become of its sentence. That goes out only when the screen takes in that the
/// draft is open, which it does only while it is drawn. Nothing draws it before the fate is set.
fn open_only(r: &mut Rig, lost: u8) {
    let asked = r.sent().len();
    r.enter();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while r.sent().len() == asked {
        assert!(std::time::Instant::now() < end, "no follow-up");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    fate(r, lost);
    r.until("the end of the wait", |r| !r.screen.busy());
    assert!(r.draw().contains("mapapp"));
}

/// The answer that the draft is open also settles the try before, and the sentence did not go out
/// in either of them: nothing is made twice.
#[test]
fn a_follow_up_whose_sentence_did_not_go_out_fills_the_one_draft() {
    for lost in [DROP, LATE] {
        let mut r = follow_up();
        fate(&r, lost);
        r.enter();
        r.until("the end of the wait", |r| !r.screen.busy());
        r.settle();
        open_only(&mut r, UNSENT);
        assert_eq!(r.screen.notice(), Some(T::Late));
        assert!(!r.kinds().contains(&ActionKind::Phase0Start));
        r.settle();
        let asked = r.sent().len();
        r.enter();
        r.until("the sentence", |r| r.sent().len() > asked);
        assert_eq!(r.kinds()[asked..], [ActionKind::Phase0Start]);
        let mock = r.mock.lock().unwrap();
        let drafts = mock.state().goals.iter().filter(|g| g.goal_id != "G3");
        assert_eq!(drafts.count(), 1);
    }
}

/// A finished goal with a screenshot. Something else in orch changes after a minute.
fn with_picture(opens: bool) -> Rig {
    let mut data = scenario("s5_proof_web");
    if !opens {
        data["responses"][0]["response"] = json!({"request_id": "", "status": "rejected",
            "error": {"code": "refused", "message": {"key": "error.refused"}}});
    }
    let read = scenario("s5_web")["responses"][0].clone();
    assert_eq!(read["match"]["action"], "briefing_mark_read");
    data["responses"].as_array_mut().unwrap().push(read);
    let script = data["script"].as_array_mut().unwrap();
    let mut other = script.iter().find(|e| e["event"]["kind"] == "counters");
    let mut other = other.take().unwrap().clone();
    other["after_s"] = json!(60);
    script.push(other);
    let mut r = Rig::start(&data, 35.0, OPERATE);
    r.screen.set_state_dir("/work/orch-state".into());
    r.screen.set_viewer(|_| true);
    r.key('g');
    r.settle();
    r
}

/// Mark the briefing as read, and let `lost` become of it.
fn mark_read(r: &mut Rig, lost: u8, word: T) {
    r.settle();
    fate(r, lost);
    r.key('x');
    r.until("the end of the wait", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(word));
}

fn see_picture(r: &mut Rig, opens: bool) -> T {
    r.settle();
    r.key('o');
    r.until("the picture", |r| !r.screen.busy());
    let told = if opens { T::PictureOpened } else { T::Rejected };
    assert_eq!(r.screen.notice(), Some(told));
    told
}

#[test]
fn a_picture_that_was_answered_says_nothing_about_the_action_before_it() {
    for opens in [true, false] {
        for news in [false, true] {
            let mut r = with_picture(opens);
            mark_read(&mut r, DROP, T::NoAnswer);
            let told = see_picture(&mut r, opens);
            if news {
                r.advance(60.0);
                r.take_news();
                assert_eq!(r.screen.notice(), Some(told));
            }
            mark_read(&mut r, UNSENT, T::NoAnswer);
        }
    }
}

#[test]
fn what_the_action_before_a_picture_changed_is_still_a_new_state() {
    for opens in [true, false] {
        let mut r = with_picture(opens);
        r.wire.hold_events.store(true, SeqCst);
        mark_read(&mut r, LATE, T::NoAnswer);
        see_picture(&mut r, opens);
        r.wire.hold_events.store(false, SeqCst);
        r.until("the new state", |r| r.screen.notice() == Some(T::NewState));
    }
}

#[test]
fn a_picture_without_such_an_action_before_it_leaves_no_doubt() {
    for opens in [true, false] {
        let mut r = with_picture(opens);
        let told = see_picture(&mut r, opens);
        r.advance(60.0);
        r.take_news();
        assert_eq!(r.screen.notice(), Some(told));
        mark_read(&mut r, UNSENT, T::Late);
    }
}

#[test]
fn news_while_a_picture_opens_does_not_end_the_doubt() {
    let mut r = with_picture(true);
    let shown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wait = std::sync::Arc::clone(&shown);
    r.screen.set_viewer(move |_| {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !wait.load(SeqCst) && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        true
    });
    mark_read(&mut r, DROP, T::NoAnswer);
    r.settle();
    r.key('o');
    r.until("the request", |r| !r.sent().is_empty());
    r.advance(60.0);
    r.take_news();
    assert!(r.screen.busy());
    shown.store(true, SeqCst);
    r.until("the picture", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::PictureOpened));
    mark_read(&mut r, UNSENT, T::NoAnswer);
}

#[test]
fn news_during_the_wait_for_a_picture_does_not_end_the_doubt() {
    let mut r = with_picture(true);
    fate(&r, DROP);
    r.key('x');
    r.until("the end of the wait", |r| !r.screen.busy());
    r.settle();
    r.wire.hold_answer.store(true, SeqCst);
    r.key('o');
    r.until("the request", |r| r.wire.waiting.load(SeqCst));
    r.advance(60.0);
    for _ in 0..50 {
        r.draw();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    fate(&r, UNSENT);
    r.wire.hold_answer.store(false, SeqCst);
    r.until("the end of the wait", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::NoAnswer));
}

/// The draft that the follow-up itself opened is no news about the sentence that came after it.
#[test]
fn a_follow_up_whose_sentence_got_no_answer_stays_unknown() {
    // Whether the screen knows the draft before the sentence goes out, or only later.
    for known in [true, false] {
        let mut r = follow_up();
        if known {
            fate(&r, LATE);
            r.enter();
            r.until("the end of the wait", |r| !r.screen.busy());
            r.until("the draft", |r| {
                r.mock.lock().unwrap().state().goals.len() > 1
            });
            go_on(&mut r);
            r.settle();
        } else {
            r.wire.hold_events.store(true, SeqCst);
        }
        open_only(&mut r, DROP);
        assert_eq!(r.screen.notice(), Some(T::NoAnswer), "{known}");
        r.wire.hold_events.store(false, SeqCst);
        go_on(&mut r);
        assert_eq!(r.screen.notice(), Some(T::NoAnswer), "{known}");
        r.settle();
        fate(&r, UNSENT);
        r.enter();
        r.until("the end of the wait", |r| !r.screen.busy());
        assert_eq!(r.screen.notice(), Some(T::NoAnswer), "{known}");
        assert!(!r.kinds().contains(&ActionKind::Phase0Start));
    }
}

/// Once the engine has written the sentence into that draft, there is something to look at.
#[test]
fn a_draft_that_was_filled_is_a_new_state() {
    let mut r = follow_up();
    r.wire.hold_events.store(true, SeqCst);
    open_only(&mut r, LATE);
    assert_eq!(r.screen.notice(), Some(T::NoAnswer));
    assert_eq!(
        r.kinds(),
        [ActionKind::GoalFollowup, ActionKind::Phase0Start]
    );
    r.wire.hold_events.store(false, SeqCst);
    r.until("the new state", |r| r.screen.notice() == Some(T::NewState));
}

/// What waited behind it was meant for a state that did not come.
#[test]
fn an_unsent_action_voids_the_writes_and_the_screen_before_it() {
    let r = Rig::load("s0_three_questions", 5.0);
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
    fate(&r, UNSENT);
    r.wire.hold_answer.store(false, SeqCst);
    assert_eq!(first.recv_timeout(LIMIT).unwrap(), Err(LinkError::Late));
    assert_eq!(behind.recv_timeout(LIMIT).unwrap(), Err(LinkError::Offline));
    // Only what is drawn after it can be answered.
    assert!(!drawn.writable() && watch.latest_frame().unwrap().writable());
    let old = watch.act_from_frame(&drawn, request("c"));
    assert_eq!(old.err(), Some(LinkError::InvalidAction));
    assert!(r.sent().is_empty());
}

/// The real client over a real socket, against a peer that goes away at a chosen moment.
#[cfg(unix)]
mod socket {
    use super::*;
    use orch_contract::{ActionParams, ActionRequest, CONTRACT_VERSION, Expect};
    use orch_mock::MockEngine;
    use orch_tui::link::ForegroundWatch;
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::{UnixListener, UnixStream},
        thread,
    };

    fn read(peer: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        peer.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn answer(peer: &mut BufReader<UnixStream>, request: &Value, result: Value) {
        let reply = json!({"v": 1, "id": request["id"], "ok": true, "result": result});
        writeln!(peer.get_mut(), "{reply}").unwrap();
    }

    fn greet(listener: &UnixListener) -> BufReader<UnixStream> {
        let mut peer = BufReader::new(listener.accept().unwrap().0);
        peer.get_ref().set_read_timeout(Some(LIMIT)).unwrap();
        let hello = read(&mut peer);
        let greeting = json!({"protocol": 1, "contract_version": CONTRACT_VERSION,
            "contract_match": true, "level": "operate", "reason": "test"});
        answer(&mut peer, &hello, greeting);
        peer
    }

    #[test]
    fn only_an_action_that_was_written_has_an_unknown_result() {
        for (greets, error) in [(false, LinkError::Late), (true, LinkError::NoAnswer)] {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let path = dir.path().join("human");
            let listener = UnixListener::bind(&path).unwrap();
            let state = MockEngine::load("settings_default")
                .unwrap()
                .scenario_start();
            let state = json!(state);
            let engine = thread::spawn(move || {
                let mut feed = greet(&listener);
                let query = read(&mut feed);
                answer(&mut feed, &query, state);
                let subscribe = read(&mut feed);
                answer(
                    &mut feed,
                    &subscribe,
                    json!({"subscribed": true, "lease": false}),
                );
                let mut acts = 0;
                if greets {
                    let mut peer = greet(&listener);
                    assert_eq!(read(&mut peer)["op"], "ux_act");
                    acts += 1;
                } else {
                    // It closes before a word of greeting, so no request can be written.
                    drop(listener.accept().unwrap());
                }
                (feed, listener, acts)
            });
            let watch = ForegroundWatch::connect_beside(&path).unwrap();
            let expect = Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            };
            let params = ActionParams::Pause {
                scope: "all".into(),
                target: None,
            };
            let request = ActionRequest::new("a", params, None, None, expect);
            let got = watch.act(request).unwrap().recv_timeout(LIMIT).unwrap();
            assert_eq!(got.err(), Some(error));
            let (feed, listener, acts) = engine.join().unwrap();
            assert_eq!(acts, usize::from(greets));
            // The feed is alive, and nothing came a second time.
            assert!(watch.latest_frame().unwrap().writable());
            listener.set_nonblocking(true).unwrap();
            assert!(listener.accept().is_err());
            drop(feed);
        }
    }
}

fn wait_with(r: &mut Rig, keys: &str) {
    r.wire.hold_answer.store(true, SeqCst);
    r.key('1');
    r.until("the request", |r| r.wire.waiting.load(SeqCst));
    for key in keys.chars() {
        r.settle();
        r.key(key);
    }
}

#[test]
fn keys_during_the_wait_send_nothing_and_get_no_word_of_their_own() {
    for (lost, word) in [(UNSENT, T::Late), (DROP, T::NoAnswer)] {
        for keys in ["1", "2", "121"] {
            let mut r = Rig::load("s0_three_questions", 5.0);
            wait_with(&mut r, keys);
            fate(&r, lost);
            r.wire.hold_answer.store(false, SeqCst);
            r.until("the end of the wait", |r| !r.screen.busy());
            go_on(&mut r);
            assert_eq!(r.screen.notice(), Some(word), "{keys}");
            assert!(r.none_sent(), "{keys}");
        }
    }
}

#[test]
fn an_answer_lost_with_the_connection_is_never_called_unsent() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.wire.lose_answer.store(true, SeqCst);
    r.key('1');
    r.until("the loss", |r| !r.screen.connected() && !r.screen.busy());
    let lost = r.screen.notice();
    r.reconnect();
    go_on(&mut r);
    assert!(matches!(lost, Some(T::Unknown | T::NoAnswer)), "{lost:?}");
    assert!(
        matches!(r.screen.notice(), Some(T::Unknown | T::NewState)),
        "{:?}",
        r.screen.notice()
    );
    assert_eq!(r.kinds(), [ActionKind::Phase0Answer]);
}

#[test]
fn an_unsent_action_stays_unsent_over_a_reconnect() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    for _ in 0..2 {
        fate(&r, UNSENT);
        r.key('1');
        r.until("the end of the wait", |r| !r.screen.busy());
        assert_eq!(r.screen.notice(), Some(T::Late));
        r.settle();
    }
    r.lose();
    r.reconnect();
    go_on(&mut r);
    assert_eq!(r.screen.notice(), Some(T::Late));
    assert!(r.none_sent());
    r.settle();
    r.key('1');
    r.until("the answer", |r| !r.none_sent() && !r.screen.busy());
    go_on(&mut r);
    assert_eq!(r.kinds(), [ActionKind::Phase0Answer]);
}

/// The first try may have been carried out: "nothing was sent, try again" is not true of both.
#[test]
fn an_unsent_repeat_does_not_hide_that_the_first_is_unknown() {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.key('/');
    for c in "mapapp".chars() {
        r.key(c);
    }
    r.until_shown(ko(T::FolderGit));
    r.settle();
    fate(&r, DROP);
    r.enter();
    r.until("the end of the wait", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::NoAnswer));
    assert!(r.draw().contains("mapapp"));
    r.settle();
    fate(&r, UNSENT);
    r.enter();
    r.until("the end of the wait", |r| !r.screen.busy());
    assert!(r.draw().contains("mapapp") && r.none_sent());
    assert_eq!(r.screen.notice(), Some(T::NoAnswer));
}

/// The question of the engine is an answer to the second action only.
#[test]
fn an_unsent_confirmation_does_not_hide_that_the_action_before_is_unknown() {
    // The action before is the same cancel, its confirmation, or another action.
    for before in ["cancel", "confirmation", "another"] {
        let mut r = asks_before_a_cancel();
        if before == "confirmation" {
            r.key('c');
            r.until_shown(ko(T::KeysDialog));
            r.settle();
        }
        fate(&r, DROP);
        if before == "cancel" {
            r.key('c');
        } else {
            r.enter();
        }
        r.until("the end of the wait", |r| !r.screen.busy());
        assert_eq!(r.screen.notice(), Some(T::NoAnswer), "{before}");
        go_on(&mut r);
        r.settle();
        r.key('c');
        r.until_shown(ko(T::KeysDialog));
        go_on(&mut r);
        r.settle();
        fate(&r, UNSENT);
        r.enter();
        r.until("the end of the wait", |r| !r.screen.busy());
        assert_eq!(r.screen.notice(), Some(T::NoAnswer), "{before}");
        go_on(&mut r);
        assert_eq!(r.screen.notice(), Some(T::NoAnswer), "{before}");
        assert!(!r.kinds().contains(&ActionKind::Confirm), "{before}");
        r.advance(60.0);
        r.until("the new state", |r| r.screen.notice() == Some(T::NewState));
    }
}

/// A new state takes the question away, and the doubt with it: the person sees that state.
#[test]
fn a_new_state_ends_the_question_and_the_doubt_that_it_carried() {
    let mut r = asks_before_a_cancel();
    fate(&r, DROP);
    r.key('c');
    r.until("the end of the wait", |r| !r.screen.busy());
    r.settle();
    r.key('c');
    r.until_shown(ko(T::KeysDialog));
    r.advance(60.0);
    r.question_gone();
    assert_ne!(r.screen.notice(), Some(T::Late));
    r.settle();
    r.key('c');
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    fate(&r, UNSENT);
    r.enter();
    r.until("the end of the wait", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::Late));
    assert!(!r.kinds().contains(&ActionKind::Confirm));
}

/// What the person cancelled is over, and so is the doubt that it carried.
#[test]
fn a_cancelled_confirmation_leaves_no_doubt_to_a_later_one() {
    let mut r = asks_before_a_cancel();
    fate(&r, DROP);
    r.key('c');
    r.until("the end of the wait", |r| !r.screen.busy());
    r.settle();
    r.key('c');
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    r.press(ratatui::crossterm::event::KeyCode::Esc);
    r.question_gone();
    assert_eq!(r.screen.notice(), Some(T::Cancelled));
    go_on(&mut r);
    r.settle();
    r.key('c');
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    fate(&r, UNSENT);
    r.enter();
    r.until("the end of the wait", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::Late));
}

/// Another choice than the first is no news about the first either.
#[test]
fn another_action_that_did_not_go_out_leaves_the_one_before_unknown() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    for (key, lost) in [('1', DROP), ('2', UNSENT), ('2', UNSENT)] {
        fate(&r, lost);
        r.key(key);
        r.until("the end of the wait", |r| !r.screen.busy());
        assert_eq!(r.screen.notice(), Some(T::NoAnswer), "{key}");
        r.settle();
    }
    go_on(&mut r);
    assert!(r.none_sent());
    // One that goes out has a result of its own.
    r.key('2');
    r.until("the answer", |r| !r.none_sent() && !r.screen.busy());
    go_on(&mut r);
    assert_ne!(r.screen.notice(), Some(T::NoAnswer));
    assert_eq!(r.kinds(), [ActionKind::Phase0Answer]);
}
