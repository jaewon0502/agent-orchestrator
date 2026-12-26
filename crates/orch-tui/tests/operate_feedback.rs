//! Taking feedback is not applying it (DESIGN.md §25.5). The engine stores the text and answers
//! `done` with a receipt; only a later `receipt` event says what became of it.
#[path = "support/operate.rs"]
mod rig;

use orch_contract::{ActionKind, Locale, MessageRef};
use orch_tui::i18n::{self, Part, ScreenText as T};
use rig::{OPERATE, Rig, ko, scenario};
use serde_json::{Value, json};

/// The engine has the feedback and nothing became of it yet: `done`, and no event after the one
/// that says `received`.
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

fn send(data: &Value, id: &str) -> Rig {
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
    r.until_shown(id);
    assert_eq!(r.kinds(), [ActionKind::FeedbackSubmit]);
    r
}

#[test]
fn stored_feedback_is_never_called_applied() {
    let data = stored_only();
    let mut r = send(&data, "F12");
    r.settle();
    assert_eq!(r.screen.notice(), Some(T::FeedbackReceived));
    let shown = r.draw();
    assert!(shown.contains(&received(Locale::Ko)), "{shown}");
    assert!(!shown.contains(ko(T::Done)), "{shown}");
}

#[test]
fn the_notice_stays_true_whatever_becomes_of_it() {
    for (name, id, end) in [
        ("feedback_applied", "F12", "receipt.applied"),
        ("feedback_archived", "F13", "receipt.archived"),
    ] {
        let mut data = scenario(name);
        let events = data["responses"][0]["events"].to_string();
        assert!(events.contains(end), "{name}");
        for status in ["accepted", "done"] {
            data["responses"][0]["response"]["status"] = json!(status);
            let mut r = send(&data, id);
            assert_eq!(r.screen.notice(), Some(T::FeedbackReceived), "{status}");
            let shown = r.draw();
            assert!(shown.contains(ko(T::FeedbackReceived)), "{shown}");
            assert!(!shown.contains(&received(Locale::Ko)), "{shown}");
        }
    }
}

/// The notice stands beside the banner of the result, and the engine also keeps feedback for the
/// next goal when cards wait. Neither says more than the engine told the screen.
#[test]
fn the_result_is_not_denied_and_gets_no_reason_that_nobody_gave() {
    for (code, denies, reason) in [
        ("ko", "아직", "대기 카드가 없어"),
        ("en", " yet", "no waiting cards"),
    ] {
        for (name, id) in [("feedback_applied", "F12"), ("feedback_archived", "F13")] {
            let mut data = scenario(name);
            data["snapshot"]["modes"]["locale"] = json!(code);
            let mut r = send(&data, id);
            let shown = r.draw();
            assert_eq!(r.screen.notice(), Some(T::FeedbackReceived));
            assert!(!shown.contains(denies), "{name}\n{shown}");
            assert!(!shown.contains(reason), "{name}\n{shown}");
        }
    }
}

/// What is cut or wrapped in a small window is not the part that says no card changed.
#[test]
fn a_narrow_window_still_says_that_no_card_changed() {
    for (locale, unchanged) in [("ko", "카드는 바뀌지 않"), ("en", "changes no card")] {
        let mut data = stored_only();
        data["snapshot"]["modes"]["locale"] = json!(locale);
        let mut r = Rig::start(&data, 0.0, OPERATE);
        r.size = (48, 40);
        r.key('g');
        r.settle();
        r.key('f');
        r.settle();
        let asked = r.draw();
        assert!(asked.contains(unchanged), "{asked}");
        r.key('x');
        r.settle();
        r.enter();
        r.idle();
        // A wrapped line breaks between words, or inside a Korean one.
        let shown: String = r.draw().split_whitespace().collect();
        let locale = if locale == "ko" {
            Locale::Ko
        } else {
            Locale::En
        };
        for text in [T::FeedbackReceived.text(locale), &received(locale)] {
            let text: String = text.split_whitespace().collect();
            assert!(shown.contains(&text), "{text}: {shown}");
        }
    }
}

/// b3's own wording: neither the prompt nor the receipt promises work that has not been done.
#[test]
fn the_words_for_taken_feedback_promise_nothing() {
    for (locale, unchanged, promises) in [
        (Locale::Ko, "않", ["계산 중", "카드에만", "반영되면"]),
        (Locale::En, "no", ["Finding", "changes only", "If "]),
    ] {
        let words = [
            &received(locale),
            T::AskFeedback.text(locale),
            T::FeedbackReceived.text(locale),
        ];
        for word in words {
            assert!(word.to_lowercase().contains(unchanged), "{word}");
            assert!(!promises.iter().any(|p| word.contains(p)), "{word}");
        }
    }
}
