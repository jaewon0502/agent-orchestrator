//! Yes and no to a package that a worker asked for (DESIGN.md §25.5, §26.4).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, ActionRequest, CardState, ids::Kind};
use orch_tui::{i18n::ScreenText as T, interaction::terminal::CopyRoute};
use rig::*;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// The page of G1 with the requests D7 (pandas) and D8 (numpy).
fn asked() -> Rig {
    let r = Rig::load("package_request_review", 10.0);
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r
}

fn is(sent: &ActionRequest, id: &str, answer: &str) {
    let params = P::PackageDecide {
        request_id: id.into(),
        decision: answer.into(),
    };
    assert_eq!(sent.params, params);
    // It is about the row as it was drawn.
    assert_eq!(sent.item_id, Some(format!("package_request:{id}")));
    assert_eq!(sent.expect.item_version, Some(1));
    let target = sent.target.as_ref().unwrap();
    assert_eq!(
        (target.kind, target.id.as_str()),
        (Kind::PackageRequest, id)
    );
}

fn state(r: &Rig, card: &str) -> CardState {
    let mock = r.mock.lock().unwrap();
    let mut cards = mock.state().cards.iter();
    cards.find(|c| c.card_id == card).unwrap().state
}

#[test]
fn a_package_is_approved_with_enter_and_refused_with_x() {
    let mut r = asked();
    let shown = r.draw();
    for text in [
        "PyPI",
        "enter  패키지 변경 승인",
        "패키지 변경 승인",
        "패키지 변경 거절",
        ko(T::YouDecide),
    ] {
        assert!(shown.contains(text), "no {text}:\n{shown}");
    }
    assert!(!shown.contains(ko(T::Unsupported)), "{shown}");
    r.enter();
    r.idle();
    assert_eq!(r.sent().len(), 1);
    is(&r.sent()[0], "D7", "approve");
    assert_eq!(state(&r, "C00013"), CardState::Ready);

    // Its row is gone and the next one took its place.
    r.settle();
    r.key('ㅌ');
    r.idle();
    assert_eq!(r.sent().len(), 2);
    is(&r.sent()[1], "D8", "reject");
    assert_eq!(state(&r, "C00015"), CardState::Ready);
    assert!(r.draw().contains(ko(T::NothingToDecide)));
}

#[test]
fn the_home_refuses_a_package_with_x_and_leads_to_the_goal_with_enter() {
    let data = scenario("package_request_review");
    let mut r = Rig::home_at(&data, 10.0, OPERATE);
    let shown = r.draw();
    assert!(shown.contains("x 패키지 변경 거절"), "{shown}");
    r.enter();
    assert_eq!(r.screen.open_goal(), Some("G1"));
    assert!(r.none_sent());

    let mut r = Rig::home_at(&data, 10.0, OPERATE);
    r.press(KeyCode::Down);
    r.settle();
    r.key('x');
    r.idle();
    assert_eq!(r.sent().len(), 1);
    is(&r.sent()[0], "D8", "reject");
}

#[test]
fn without_rights_nobody_answers_a_package_request() {
    let mut r = Rig::start(&scenario("package_request_review"), 10.0, READ_ONLY);
    r.enter();
    r.settle();
    r.key('x');
    assert_eq!(r.screen.notice(), Some(T::NoRights));
    assert!(r.none_sent());
}

/// The page of G1 with the system package D8 of `name`.
fn on_machine(data: &Value) -> Rig {
    let mut r = Rig::start(data, 13.0, OPERATE);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r
}

/// The answer to a no about D8.
fn refused(data: &Value) -> Value {
    let mut no = data["responses"][0].clone();
    no["match"]["params"]["decision"] = json!("reject");
    no
}

const LIBOMP: &str = "brew install --formula homebrew/core/libomp";

#[test]
fn a_package_of_the_machine_takes_y_or_n_and_shows_the_command_first() {
    let mut data = scenario("package_auto_logged");
    let no = refused(&data);
    data["responses"].as_array_mut().unwrap().push(no);
    // The same key on the Korean layout.
    for (key, answer) in [
        ('y', "approve"),
        ('ㅛ', "approve"),
        ('n', "reject"),
        ('ㅜ', "reject"),
    ] {
        let mut r = on_machine(&data);
        let shown = r.draw();
        for text in [
            "y를 누르면 실행할 명령: brew install --formula homebrew/core/libomp",
            "y  예, orch가 이 명령을 실행",
            "n  패키지 변경 거절",
        ] {
            assert!(shown.contains(text), "no {text}:\n{shown}");
        }
        // The keys of the other packages do nothing here.
        r.enter();
        r.settle();
        r.key('x');
        r.settle();
        assert!(r.none_sent(), "{shown}");
        r.key(key);
        r.idle();
        assert_eq!(r.sent().len(), 1);
        is(&r.sent()[0], "D8", answer);
    }
}

#[test]
fn a_yes_that_did_not_work_says_why_and_is_asked_again() {
    let mut r = on_machine(&scenario("package_auto_logged"));
    r.key('y');
    r.idle();
    r.settle();
    let shown = r.draw();
    for text in ["지난번에는 명령이 오류로 끝났어요.", "ghcr.io", LIBOMP] {
        assert!(shown.contains(text), "no {text}:\n{shown}");
    }
    r.settle();
    r.key('y');
    r.idle();
    assert_eq!(r.sent().len(), 2);
    assert_eq!(r.sent()[1].expect.item_version, Some(2));
    assert_eq!(state(&r, "C00015"), CardState::Ready);
}

#[test]
fn a_command_for_the_person_says_why_and_is_copied_as_shown() {
    let mut r = on_machine(&scenario("package_by_hand"));
    let copied = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&copied);
    r.screen.set_copier(move |text| {
        sink.lock().unwrap().push(text.to_owned());
        CopyRoute::Osc52
    });
    r.size = (160, 40);
    r.settle();
    let shown = r.draw();
    let line = "sudo apt-get install libomp-dev";
    for text in [
        "관리자 권한",
        "직접 실행할 명령",
        line,
        "y  예, 직접 마쳤음",
    ] {
        assert!(shown.contains(text), "no {text}:\n{shown}");
    }
    r.key('c');
    r.settle();
    assert_eq!(*copied.lock().unwrap(), [line]);
    assert!(r.none_sent());
    r.key('y');
    r.idle();
    is(&r.sent()[0], "D8", "approve");
    assert!(r.draw().contains("이 컴퓨터에 아직 없어요"));
}

/// The home has no room for all of a row, so `y` there opens the page and approves nothing.
#[test]
fn the_home_refuses_with_n_and_leads_to_the_command_with_y() {
    let data = scenario("package_auto_logged");
    let mut r = Rig::home_at(&data, 13.0, OPERATE);
    let shown = r.draw();
    assert!(shown.contains("n 패키지 변경 거절"), "{shown}");
    r.key('y');
    r.key('y');
    assert_eq!(r.screen.open_goal(), Some("G1"));
    assert!(r.none_sent());
    assert!(r.draw().contains(LIBOMP));

    let mut data = data;
    data["responses"] = json!([refused(&data)]);
    let mut r = Rig::home_at(&data, 13.0, OPERATE);
    r.key('n');
    r.idle();
    assert_eq!(r.sent().len(), 1);
    is(&r.sent()[0], "D8", "reject");
}

/// `y` lets a program onto the machine, so it counts only after all of the row was on the screen.
#[test]
fn a_long_reason_is_read_to_its_end_before_a_yes() {
    let mut data = scenario("package_auto_logged");
    for step in data["script"].as_array_mut().unwrap() {
        if let Some(reason) = step.pointer_mut("/event/item/package/reason/text") {
            *reason = json!("why ".repeat(200));
        }
    }
    let mut r = Rig::start(&data, 13.0, OPERATE);
    r.size = (60, 16);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r.settle();
    r.key('y');
    assert_eq!(r.screen.notice(), Some(T::RowUnread));
    assert!(r.none_sent());
    let mut seen = r.draw();
    for _ in 0..12 {
        if !r.none_sent() || r.screen.busy() {
            break;
        }
        r.settle();
        r.key('y');
        seen.push_str(&r.draw());
    }
    r.idle();
    is(&r.sent()[0], "D8", "approve");
    assert!(seen.contains("homebrew/core/libomp"), "{seen}");
}

/// Homebrew can come between the row and the answer. The engine then takes no yes, and the row
/// comes again with a command that nobody has read yet.
#[test]
fn a_yes_that_came_too_late_counts_only_after_the_new_command_was_read() {
    let mut data = scenario("package_by_hand");
    let orch = scenario("package_auto_logged");
    let script = orch["script"].as_array().unwrap();
    let mut rows = script.iter().map(|s| &s["event"]["item"]);
    let row = rows.find(|row| row["item_id"] == "package_request:D8");
    let mut row = row.unwrap().clone();
    row["version"] = json!(2);
    row["package"]["reason"]["text"] = json!("why ".repeat(200));
    let mut late = data["responses"][0].clone();
    late["response"]["status"] = json!("stale");
    late["events"] = json!([{"kind": "todo_upsert", "item": row}]);
    let mut again = late.clone();
    again["response"]["status"] = json!("accepted");
    again["events"] = json!([{"kind": "todo_removed", "item_id": "package_request:D8"}]);
    data["responses"] = json!([late, again]);

    let mut r = on_machine(&data);
    r.key('y');
    r.until_still("the answer", |r| !r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::Stale));
    r.until_shown(LIBOMP);
    r.key('y');
    assert_eq!(r.sent().len(), 1, "{}", r.draw());

    r.size = (60, 16);
    r.settle();
    r.settle();
    r.key('y');
    assert_eq!(r.screen.notice(), Some(T::RowUnread));
    assert_eq!(r.sent().len(), 1);
    for _ in 0..12 {
        if r.sent().len() > 1 || r.screen.busy() {
            break;
        }
        r.settle();
        r.key('y');
    }
    r.idle();
    assert_eq!(r.sent().len(), 2);
    assert_eq!(r.sent()[1].expect.item_version, Some(2));
}
