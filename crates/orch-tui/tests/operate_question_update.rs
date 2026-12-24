//! A number answers a question only with an answer that was on the screen since the engine last
//! changed what the number means (DESIGN.md §25.1). Without such a change nothing is different.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, AnswerChoice};
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{
    sync::atomic::Ordering::SeqCst,
    thread,
    time::{Duration, Instant},
};

const SIZES: [(u16, u16); 2] = [(48, 15), (60, 20)];
const CHANGES: [&str; 6] = [
    "options",
    "order",
    "prompt",
    "removed",
    "replaced",
    "selection",
];

/// A question whose text and answers can be told apart on the screen.
fn question(like: &Value, id: &str, words: usize, options: [&str; 3]) -> Value {
    let mut q = like.clone();
    q["question_id"] = json!(id);
    q["prompt"]["text"] = json!(format!("{id} {}", "질문 ".repeat(words)));
    for (option, text) in q["options"].as_array_mut().unwrap().iter_mut().zip(options) {
        option["text"]["text"] = json!(text);
    }
    q
}

/// Words enough to fill the page on both sizes.
const LONG: usize = 170;

/// The questions before and after an update that comes at five seconds.
fn data(change: &str) -> Value {
    data_of(change, LONG)
}

fn data_of(change: &str, long: usize) -> Value {
    let mut data = scenario("s0_three_questions");
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(5.0).unwrap();
    data["snapshot"] = serde_json::to_value(mock.state()).unwrap();
    let like = data["snapshot"]["phase0"][0]["questions"][0].clone();
    let q = |id: &str, words, options| question(&like, id, words, options);
    let (old, new) = (["가-1", "가-2", "가-3"], ["나-1", "나-2", "나-3"]);
    let other = q("q2", 1, ["다-1", "다-2", "다-3"]);
    let (before, after) = match change {
        "options" => (
            vec![q("q1", long, old), other.clone()],
            vec![q("q1", long, new), other],
        ),
        "order" => (
            vec![q("q1", long, old), other.clone()],
            vec![q("q1", long, ["가-2", "가-1", "가-3"]), other],
        ),
        "prompt" => (
            vec![q("q1", 1, old), other.clone()],
            vec![q("q1", long, old), other],
        ),
        "removed" => (
            vec![other.clone(), q("q1", long, new)],
            vec![q("q1", long, new)],
        ),
        "replaced" => (
            vec![q("q1", 1, old), other.clone()],
            vec![q("q9", long, new), other],
        ),
        // The person is at the second question. The update moves the selection to the first.
        _ => (
            vec![q("q1", long, new), other.clone(), q("q3", 1, old)],
            vec![q("q1", long, new), other],
        ),
    };
    data["snapshot"]["phase0"][0]["questions"] = json!(before);
    let mut session = data["snapshot"]["phase0"][0].clone();
    session["questions"] = json!(after);
    data["script"] =
        json!([{"after_s": 5.0, "event": {"kind": "phase0_update", "session": session}}]);
    data["responses"] = json!([]);
    data
}

/// The text that `2` stands for after the update.
fn second(change: &str) -> &'static str {
    match change {
        "order" => "가-1",
        "prompt" => "가-2",
        _ => "나-2",
    }
}

fn start(change: &str, size: (u16, u16)) -> Rig {
    let mut r = Rig::start(&data(change), 0.0, OPERATE);
    r.size = size;
    r.settle();
    if change == "selection" {
        r.press(KeyCode::Down);
    }
    r.settle();
    r
}

/// Let the update reach the subscription. Nothing is drawn yet.
fn update(r: &mut Rig) {
    r.advance(6.0);
    let polls = r.wire.polls.load(SeqCst);
    let end = Instant::now() + LIMIT;
    while r.wire.polls.load(SeqCst) <= polls + 2 {
        assert!(Instant::now() < end, "no poll");
        thread::sleep(Duration::from_millis(1));
    }
}

fn answers(r: &Rig) -> Vec<(String, AnswerChoice)> {
    let one = |params: &P| match params {
        P::Phase0Answer {
            question_id,
            choice,
            ..
        } => (question_id.clone(), *choice),
        other => panic!("{other:?}"),
    };
    r.sent().iter().map(|a| one(&a.params)).collect()
}

fn answered(r: &mut Rig, id: &str, choice: AnswerChoice) {
    r.until("the answer", |r| !r.sent().is_empty());
    assert_eq!(answers(r), [(id.to_owned(), choice)]);
}

/// The key only shows its answer. Once that was there to read, it is sent.
fn shown_first(r: &mut Rig, key: char, text: &str, case: &str) {
    assert!(!r.draw().contains(text), "{case}: it is in view already");
    r.key(key);
    assert!(r.none_sent(), "{case}: {:?}", answers(r));
    assert_eq!(r.screen.notice(), Some(T::RowHidden), "{case}");
    let shown = r.draw();
    assert!(shown.contains(text), "{case}:\n{shown}");
    // Then the number could be meant for the next question.
    assert!(!shown.contains("2/2"), "{case}:\n{shown}");
    r.key(key);
    assert!(r.none_sent(), "{case}: too soon to have read it");
    r.settle();
    r.key(key);
}

#[test]
fn a_number_that_means_something_new_is_shown_before_it_answers() {
    for change in CHANGES {
        for size in SIZES {
            let case = format!("{change} {size:?}");
            let mut r = start(change, size);
            update(&mut r);
            r.settle();
            shown_first(&mut r, '2', second(change), &case);
            let id = if change == "replaced" { "q9" } else { "q1" };
            answered(&mut r, id, AnswerChoice::Opt2);
        }
    }
}

#[test]
fn each_number_shows_its_own_answer() {
    for size in SIZES {
        for (key, text, choice) in [
            ('1', "나-1", AnswerChoice::Opt1),
            ('3', "나-3", AnswerChoice::Opt3),
        ] {
            let mut r = start("options", size);
            update(&mut r);
            r.settle();
            shown_first(&mut r, key, text, &format!("{key} {size:?}"));
            answered(&mut r, "q1", choice);
        }
    }
}

/// The rules that were there before stop a key at the moment of the update.
#[test]
fn a_key_that_crosses_with_the_update_answers_nothing() {
    for size in SIZES {
        for drawn in [false, true] {
            let mut r = start("options", size);
            update(&mut r);
            if drawn {
                r.draw();
            }
            r.key('2');
            assert!(r.none_sent(), "{size:?} {drawn}");
            // Once the update is drawn, the answer that was asked for is named as out of view.
            let why = if drawn { T::RowHidden } else { T::Changed };
            assert_eq!(r.screen.notice(), Some(why), "{size:?} {drawn}");
        }
    }
}

/// The person read on to the new answer, so its number needs no second press.
#[test]
fn an_answer_that_was_read_after_the_update_is_sent_at_once() {
    let mut read = 0;
    for words in (100..260).step_by(12) {
        let mut r = Rig::start(&data_of("options", words), 0.0, OPERATE);
        r.size = (60, 20);
        r.settle();
        update(&mut r);
        r.settle();
        r.press(KeyCode::PageDown);
        r.settle();
        let shown = r.draw();
        // Below its last answer the question is not all that the page shows.
        if !shown.contains("나-2") || shown.contains("○ s") {
            continue;
        }
        read += 1;
        r.key('2');
        answered(&mut r, "q1", AnswerChoice::Opt2);
    }
    assert!(read > 0);
}

/// It came while the connection was away, or while the person was on the home.
#[test]
fn an_update_that_the_person_did_not_see_come_counts_too() {
    for lost in [false, true] {
        let mut r = start("options", (48, 15));
        if lost {
            r.wire.down.store(true, SeqCst);
            r.until("the loss", |r| !r.screen.connected());
            r.advance(6.0);
            r.wire.down.store(false, SeqCst);
            r.until("the connection", |r| r.screen.connected());
        } else {
            r.key('g');
            r.settle();
            update(&mut r);
            r.settle();
            r.key('g');
        }
        r.settle();
        shown_first(&mut r, '2', "나-2", &format!("lost {lost}"));
        answered(&mut r, "q1", AnswerChoice::Opt2);
    }
}

/// Without a change of the questions a long one is answered as before, also when something else
/// about the goal changed or an answer was recorded.
#[test]
fn a_question_that_did_not_change_is_answered_at_once() {
    for change in ["none", "answer", "folder"] {
        let mut data = data("options");
        let mut session = data["snapshot"]["phase0"][0].clone();
        match change {
            "answer" => {
                session["questions"][0]["answer"] = json!({"choice": "1", "free_text": null});
            }
            "folder" => session["folder"]["dirty_files"] = json!(7),
            _ => {}
        }
        data["script"][0]["event"]["session"] = session;
        let mut r = Rig::start(&data, 0.0, OPERATE);
        r.size = (48, 15);
        r.settle();
        if change != "none" {
            update(&mut r);
            r.settle();
        }
        assert!(!r.draw().contains("가-2"), "{change}");
        r.key('2');
        answered(&mut r, "q1", AnswerChoice::Opt2);
    }
}
