//! Taking feedback is not applying it (DESIGN.md §25.5). The engine stores the text and answers
//! `done` with a receipt; only a later `receipt` event says what became of it.
#[path = "support/operate.rs"]
mod rig;

use orch_contract::{ActionKind, Locale, MessageRef};
use orch_tui::i18n::{self, Part, ScreenText as T};
use rig::{OPERATE, Rig, ko, scenario};
use serde_json::{Value, json};

/// What the engine does today: `done`, and no event after the one that says `received`.
fn stored_only() -> Value {
    let mut data = scenario("feedback_applied");
    let answer = &mut data["responses"][0];
    answer["response"]["status"] = json!("done");
    answer["events"].as_array_mut().unwrap().retain(|e| {
        e["state"] == "received" || e["banner"]["message"]["key"] == "receipt.received"
    });
    assert_eq!(answer["events"].as_array().unwrap().len(), 2);
    data
}

/// The words of the receipt that the engine sends.
fn received(locale: Locale) -> String {
    let message = &scenario("feedback_applied")["responses"][0]["response"]["receipt"]["message"];
    let message: MessageRef = serde_json::from_value(message.clone()).unwrap();
    let parts = i18n::message(locale, &message).unwrap();
    let text = |part: &Part| match part {
        Part::Literal(text) => (*text).to_owned(),
        Part::Value(value) => i18n::format_value(value).into_owned(),
        Part::Text(text) => text.text.clone(),
    };
    parts.iter().map(text).collect()
}

fn send(data: &Value) -> Rig {
    let mut r = Rig::start(data, 0.0, OPERATE);
    // This goal waits for nothing, so the screen starts on the home.
    r.key('g');
    r.settle();
    r.key('f');
    for c in "change the colour".chars() {
        r.key(c);
    }
    r.settle();
    r.enter();
    r.idle();
    r.until_shown("F12");
    assert_eq!(r.kinds(), [ActionKind::FeedbackSubmit]);
    r
}

#[test]
fn stored_feedback_is_never_called_applied() {
    let data = stored_only();
    let mut r = send(&data);
    r.settle();
    assert_eq!(r.screen.notice(), Some(T::FeedbackReceived));
    let shown = r.draw();
    assert!(shown.contains(&received(Locale::Ko)), "{shown}");
    assert!(!shown.contains(ko(T::Done)), "{shown}");
}

#[test]
fn the_notice_stays_true_once_the_engine_applies_it() {
    let mut data = scenario("feedback_applied");
    for status in ["accepted", "done"] {
        data["responses"][0]["response"]["status"] = json!(status);
        let mut r = send(&data);
        r.until_shown("C00016");
        assert_eq!(r.screen.notice(), Some(T::FeedbackReceived), "{status}");
        assert!(r.draw().contains(ko(T::FeedbackReceived)));
    }
}

/// b3's own wording: neither the prompt nor the receipt promises work that has not been done.
#[test]
fn the_words_for_taken_feedback_promise_nothing() {
    for (locale, not_yet, promises) in [
        (Locale::Ko, "아직", ["계산 중", "카드에만 반영"]),
        (Locale::En, "Not applied", ["Finding", "changes only"]),
    ] {
        let received = received(locale);
        assert!(received.contains(not_yet), "{received}");
        for word in [received.as_str(), T::AskFeedback.text(locale)] {
            assert!(!promises.iter().any(|p| word.contains(p)), "{word}");
        }
    }
}
