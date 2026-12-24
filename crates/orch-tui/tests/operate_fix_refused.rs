//! A person's own fix that the engine refuses after its checks (DESIGN.md §11.2, §27.5
//! `hold_workspace_done`). The answer was `accepted`, so the hold itself says that the fix was not
//! taken and why, also on the page where the person handed it in.
#[path = "support/operate.rs"]
mod support;

use crossterm::event::KeyCode;
use orch_contract::{Locale, MessageKey, PlainMessageRef};
use orch_tui::i18n::{self, Part, ScreenText as T};
use serde_json::{Value, json};
use support::*;

fn flat(shown: &str) -> String {
    shown.split_whitespace().collect()
}

fn words(key: MessageKey) -> String {
    let message = PlainMessageRef {
        key,
        args: Default::default(),
    };
    let parts = i18n::label(Locale::Ko, &message).unwrap();
    let text = parts.iter().map(|part| match part {
        Part::Literal(text) => (*text).to_owned(),
        _ => panic!("a value"),
    });
    text.collect()
}

fn told(n: u32, why: &str) -> String {
    flat(&format!(
        "{} #{n} · {}{why}",
        ko(T::OwnFix),
        ko(T::Rejected)
    ))
}

fn with(detail: Value) -> Value {
    let mut data = scenario("home_card_facts");
    data["snapshot"]["todo"]["decide_now"][0]["detail"] = detail;
    data
}

fn engine(text: &str) -> Value {
    json!({"text": text, "origin": "engine", "tainted": false, "truncated": false})
}

/// The list with the row picked, and the page of the hold.
fn pages(data: &Value, width: u16) -> [String; 2] {
    let mut r = Rig::start(data, 0.0, OPERATE);
    r.size = (width, 200);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    let list = r.draw();
    r.enter();
    r.idle();
    let page = r.draw();
    assert!(page.contains(ko(T::Tries)), "{page}");
    r.press(KeyCode::Esc);
    assert!(r.none_sent());
    [flat(&list), flat(&page)]
}

#[test]
fn a_fix_that_was_not_taken_says_so_and_why_on_both_pages() {
    let failed = " · 검사에 실패했어요: smoke".to_owned();
    let because = |key| format!(" · {}", words(key));
    for (code, why) in [
        ("check_failed:smoke", failed),
        ("changed", because(MessageKey::ErrorConflict)),
        ("stopped", because(MessageKey::ChecksStopped)),
        ("full_stop", because(MessageKey::ChecksFullStop)),
        ("git_error", because(MessageKey::PrepareDetailGitError)),
        ("internal", because(MessageKey::ErrorInternal)),
        ("no_changes", " · 바뀐 파일 0개".to_owned()),
        // A later engine's reason: that it was refused is known, why is not.
        ("something_new", String::new()),
    ] {
        let data = with(engine(&format!("manual_fix#2:{code}")));
        for width in [100, 60, 48] {
            let [list, page] = pages(&data, width);
            let told = told(2, &why);
            assert_eq!(list.matches(&told).count(), 1, "{code} {width}: {list}");
            assert_eq!(page.matches(&told).count(), 1, "{code} {width}: {page}");
            assert!(!page.contains("manual_fix"), "{page}");
            assert!(!page.contains("something_new"), "{page}");
        }
    }
}

/// The action has the same name before and after: a line that says what came of it must not read
/// like the choice to hand the folder in again.
#[test]
fn the_news_of_a_fix_does_not_read_like_the_choice() {
    let choice = flat(&words(MessageKey::ActionHoldWorkspaceDoneLabel));
    let count = |detail| pages(&with(detail), 100).map(|shown| shown.matches(&choice).count());
    let before = count(Value::Null);
    assert_eq!(before, [0, 1]);
    assert_eq!(count(engine("manual_fix#1:check_failed:smoke")), before);
}

#[test]
fn only_the_engines_own_whole_code_is_a_refusal() {
    let code = "manual_fix#1:check_failed:smoke";
    let mut worker = engine(code);
    worker["origin"] = json!("worker");
    worker["tainted"] = json!(true);
    let mut cut = engine(code);
    cut["truncated"] = json!(true);
    let odd = [
        "manual_fix#:changed",
        "manual_fix#x:changed",
        "manual_fix#1",
    ];
    let odd = odd.map(engine);
    for detail in [worker, cut, Value::Null].into_iter().chain(odd) {
        for shown in pages(&with(detail.clone()), 100) {
            assert!(!shown.contains(ko(T::Rejected)), "{detail}: {shown}");
        }
    }
}
