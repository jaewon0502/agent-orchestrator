//! A key answers the question that the person sees as the selected one. Scrolling can move it
//! out of view, and a smaller window can too (DESIGN.md §25.1).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams as P};
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::json;

const KEYS: [char; 5] = ['1', '2', '3', '4', 's'];

fn questions(size: (u16, u16)) -> Rig {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.size = size;
    r.settle();
    r
}

fn asked(r: &Rig) -> Vec<String> {
    let id = |params: &P| match params {
        P::Phase0Answer { question_id, .. } => question_id.clone(),
        other => panic!("{other:?}"),
    };
    r.sent().iter().map(|q| id(&q.params)).collect()
}

/// The key did nothing but bring the selected question back.
fn brought_back(r: &mut Rig, key: char, at: &str) {
    r.key(key);
    assert!(r.none_sent(), "{at} {key}: {:?}", r.kinds());
    assert_eq!(r.screen.notice(), Some(T::RowHidden), "{at} {key}");
    let shown = r.draw();
    assert!(shown.contains("▸ 1/3"), "{at} {key}:\n{shown}");
    assert!(!shown.contains(ko(T::AskAnswer)), "{at} {key}:\n{shown}");
}

#[test]
fn a_key_does_not_answer_a_question_that_was_scrolled_away() {
    for key in KEYS {
        let mut r = questions((60, 18));
        r.press(KeyCode::End);
        r.settle();
        let shown = r.draw();
        assert!(shown.contains("3/3") && !shown.contains('▸'), "{shown}");
        brought_back(&mut r, key, "end");
        // It has to be read first, and then the same key answers it.
        r.key(key);
        assert!(r.none_sent());
        r.settle();
        r.key(key);
        if key == '4' {
            assert!(r.draw().contains(ko(T::AskAnswer)));
            continue;
        }
        r.until("the answer", |r| !r.sent().is_empty());
        assert_eq!(asked(&r), ["q1"]);
    }
}

#[test]
fn a_smaller_window_can_hide_the_selected_question_too() {
    let mut r = questions((100, 24));
    r.press(KeyCode::End);
    r.settle();
    r.size = (48, 15);
    r.settle();
    assert!(!r.draw().contains('▸'));
    brought_back(&mut r, '1', "smaller");
}

/// The first question is longer than the page. Once the next one shows and the selected one's
/// name does not, a number could be meant for either; while it fills the page it cannot.
#[test]
fn the_end_of_a_long_question_is_not_the_selected_question() {
    let mut data = scenario("s0_three_questions");
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(5.0).unwrap();
    let state = serde_json::to_value(mock.state()).unwrap();
    data["script"] = json!([]);
    let (mut both, mut alone) = (0, 0);
    for words in (20..120).step_by(4) {
        data["snapshot"] = state.clone();
        let prompt = "질문 ".repeat(words);
        data["snapshot"]["phase0"][0]["questions"][0]["prompt"]["text"] = json!(prompt);
        let mut r = Rig::start(&data, 0.0, OPERATE);
        r.size = (48, 15);
        r.settle();
        r.press(KeyCode::PageDown);
        r.settle();
        let shown = r.draw();
        if shown.contains('▸') {
            continue;
        }
        if shown.contains("2/3") {
            both += 1;
            brought_back(&mut r, '1', &format!("{words} words"));
        } else if shown.contains("○ s") || !shown.contains('○') {
            continue;
        } else {
            alone += 1;
            r.key('1');
            r.until("the answer", |r| !r.sent().is_empty());
            assert_eq!(asked(&r), ["q1"]);
        }
    }
    assert!(both > 0 && alone > 0, "{both} {alone}");
}

/// These keys are about the whole page, so the scrolled place does not matter to them.
#[test]
fn a_key_about_the_whole_page_works_wherever_it_is_read() {
    let mut r = questions((60, 18));
    r.press(KeyCode::End);
    r.settle();
    r.enter();
    r.until("the request", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::Phase0QuestionsDone]);
    let mut r = Rig::load("s1_web", 7.0);
    r.size = (48, 15);
    r.press(KeyCode::End);
    r.settle();
    r.enter();
    r.until("the request", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [ActionKind::BlueprintConfirm]);
}

/// Moving the selection shows it again without a word.
#[test]
fn selecting_a_question_brings_it_into_view() {
    let mut r = questions((60, 18));
    r.press(KeyCode::End);
    r.settle();
    r.press(KeyCode::Down);
    r.settle();
    assert!(r.draw().contains("▸ 2/3"));
    r.key('1');
    r.until("the answer", |r| !r.sent().is_empty());
    assert_eq!(asked(&r), ["q2"]);
}
