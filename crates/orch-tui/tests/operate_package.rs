//! Yes and no to a package that a worker asked for (DESIGN.md §25.5, §26.4).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, ActionRequest, CardState, ids::Kind};
use orch_tui::i18n::ScreenText as T;
use rig::*;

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

/// orch installs no system package, so a yes before the person did it says something untrue.
#[test]
fn a_system_package_is_to_be_installed_before_the_yes() {
    let data = scenario("package_request_review").to_string();
    let asked = "\"ecosystem\":\"pypi\"";
    assert!(data.contains(asked));
    for (from, says) in [("system", true), ("pypi", false)] {
        let data = data.replace(asked, &format!("\"ecosystem\":\"{from}\""));
        let mut r = Rig::start(&serde_json::from_str(&data).unwrap(), 10.0, OPERATE);
        r.size = (120, 50);
        let shown = r.draw();
        assert_eq!(shown.contains(ko(T::PackageBySelf)), says, "{shown}");
    }
}
