//! `m` on screen 1: who approves the steps of this goal (DESIGN.md §24.3, §25.2).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams, ApprovalMode, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

const AUTO: &str = "auto";
const REVIEW: &str = "review_important";
/// The words of `confirm.goal_set_auto` for G1.
const ASKED: [(&str, &str); 2] = [
    (
        "ko",
        "목표 G1를 Auto로 바꿀까요? 설계안 확정, 공개 저장소의 패키지 설치, 되돌리기 어려운 변경의 \
         병합, 끝난 결과의 반영을 묻지 않고 진행합니다.",
    ),
    (
        "en",
        "Switch goal G1 to Auto? It will confirm the design, install packages from public \
         registries, merge hard-to-undo changes and apply the finished result without asking.",
    ),
];

fn question(to: &str) -> Value {
    if to == AUTO {
        json!({"key": "confirm.goal_set_auto", "args": {"goal_id": "G1"}, "text_args": {}})
    } else {
        json!({"key": "action.goal_set_approval_mode.label", "args": {}, "text_args": {}})
    }
}

/// v1 of a design in the mode `from`. The engine asks before it changes the mode, and then makes
/// v2 of the design, which says the other one.
fn design(from: &str) -> Value {
    let mut data = scenario("s1_stale_confirm");
    let to = if from == AUTO { REVIEW } else { AUTO };
    let mut next = data["script"][1]["event"].clone();
    let script = data["script"].as_array_mut().unwrap();
    script.truncate(1);
    for (event, mode) in [(&mut script[0]["event"], from), (&mut next, to)] {
        event["session"]["approval_mode"] = mode.into();
        event["session"]["blueprint"]["approval_mode"] = mode.into();
    }
    data["snapshot"]["goals"][0]["approval_mode"] = from.into();
    data["responses"] = json!([
        {
            "match": {"action": "goal_set_approval_mode", "params": {"goal_id": "G1", "mode": to}},
            "response": {"request_id": "", "status": "needs_confirm", "challenge": {
                "challenge_id": "ch-mode", "op": "goal_set_approval_mode",
                "op_label": question(to), "human_only": false, "expires_at": 1765400900.0
            }}
        },
        {
            "match": {"action": "confirm", "params": {"challenge_id": "ch-mode"}},
            "response": {"request_id": "", "status": "done"},
            "events": [next]
        }
    ]);
    data
}

fn start(data: &Value) -> Rig {
    Rig::start(data, 7.0, OPERATE)
}

fn asked(r: &mut Rig) {
    r.key('m');
    r.until_shown(ko(T::KeysDialog));
    r.settle();
}

/// Without spaces, frames and line ends, so that no break of a line splits what is looked for.
fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && *c != '│')
        .collect()
}

#[test]
fn m_asks_for_the_other_mode_and_only_enter_changes_it() {
    for (from, to, before, after) in [
        (REVIEW, ApprovalMode::Auto, T::ModeReview, T::ModeAuto),
        (
            AUTO,
            ApprovalMode::ReviewImportant,
            T::ModeAuto,
            T::ModeReview,
        ),
    ] {
        let mut r = start(&design(from));
        asked(&mut r);
        let sent = r.sent().remove(0);
        let goal_id = "G1".to_owned();
        assert_eq!(
            sent.params,
            ActionParams::GoalSetApprovalMode { goal_id, mode: to }
        );
        // The question is about the version on the page, and no row of the to-do list has it.
        assert_eq!(sent.expect.blueprint.as_ref().unwrap().version, 1);
        assert_eq!((sent.item_id, sent.expect.item_version), (None, None));
        // Nothing has changed yet, and the page does not say so.
        assert!(r.draw().contains(ko(before)), "{}", r.draw());
        assert_eq!(r.kinds(), [ActionKind::GoalSetApprovalMode]);

        r.enter();
        r.until_shown(" v2");
        assert!(r.draw().contains(ko(after)), "{}", r.draw());
        let kinds = [ActionKind::GoalSetApprovalMode, ActionKind::Confirm];
        assert_eq!(r.kinds(), kinds);
    }
}

#[test]
fn esc_leaves_the_mode_as_it_is() {
    let mut r = start(&design(REVIEW));
    asked(&mut r);
    r.press(KeyCode::Esc);
    r.question_gone();
    r.settle();
    let shown = r.draw();
    assert!(!shown.contains(ko(T::KeysDialog)), "{shown}");
    assert!(shown.contains(" v1") && shown.contains(ko(T::ModeReview)));
    assert_eq!(r.kinds(), [ActionKind::GoalSetApprovalMode]);
}

#[test]
fn a_refused_or_outdated_change_leaves_the_mode_and_says_so() {
    for (response, notice) in [
        (json!({"request_id": "", "status": "stale"}), T::Stale),
        (
            json!({"request_id": "", "status": "rejected", "error": {
                "code": "conflict", "message": {"key": "error.conflict"}
            }}),
            T::Rejected,
        ),
    ] {
        let mut data = design(REVIEW);
        data["responses"][0]["response"] = response;
        let mut r = start(&data);
        r.key('m');
        r.idle();
        assert_eq!(r.screen.notice(), Some(notice));
        assert!(r.draw().contains(ko(T::ModeReview)));
        assert_eq!(r.kinds(), [ActionKind::GoalSetApprovalMode]);
    }
}

/// The question was about a design that is not there any more.
#[test]
fn a_new_version_takes_the_question_back() {
    let mut data = design(REVIEW);
    let mut newer = data["responses"][1]["events"][0].clone();
    newer["session"]["approval_mode"] = REVIEW.into();
    newer["session"]["blueprint"]["approval_mode"] = REVIEW.into();
    let script = data["script"].as_array_mut().unwrap();
    script.push(json!({"after_s": 20, "event": newer}));
    let mut r = start(&data);
    asked(&mut r);
    r.advance(20.0);
    r.until_shown(" v2");
    r.settle();
    assert!(!r.draw().contains(ko(T::KeysDialog)), "{}", r.draw());
    assert_eq!(r.kinds(), [ActionKind::GoalSetApprovalMode]);
}

/// While Auto counts, the first key only stops it, as for every other key of the page.
#[test]
fn m_stops_a_countdown_first() {
    let mut r = Rig::load("s1_auto_hold", 7.0);
    assert!(r.draw().contains(ko(T::AutoConfirm)));
    r.key('m');
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::BlueprintHold]);
    assert!(!r.draw().contains(ko(T::AutoConfirm)), "{}", r.draw());
    r.key('m');
    r.until("the request", |r| r.sent().len() == 2);
    assert!(matches!(
        r.sent()[1].params,
        ActionParams::GoalSetApprovalMode {
            mode: ApprovalMode::ReviewImportant,
            ..
        }
    ));
}

/// The question comes back on the page of its own goal, never over another one.
#[test]
fn a_late_question_is_shown_with_its_own_goal() {
    let mut data = design(REVIEW);
    data["snapshot"]["phase0"][0] = data["script"][0]["event"]["session"].clone();
    data["script"] = json!([]);
    for list in ["goals", "phase0"] {
        let all = data["snapshot"][list].as_array_mut().unwrap();
        let other = all[0].to_string().replace("\"G1\"", "\"G2\"");
        all.push(serde_json::from_str(&other).unwrap());
    }
    let mut r = Rig::start(&data, 0.0, OPERATE);
    if r.screen.open_goal().is_none() {
        r.key('g');
        r.settle();
    }
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r.wire.hold_answer.store(true, SeqCst);
    r.key('m');
    r.until("the wait", |r| r.wire.waiting.load(SeqCst));
    r.press(KeyCode::Tab);
    r.settle();
    assert_eq!(r.screen.open_goal(), Some("G2"));
    r.wire.hold_answer.store(false, SeqCst);
    r.until_shown(ko(T::KeysDialog));
    assert_eq!(r.screen.open_goal(), Some("G1"));
    assert!(squash(&r.draw()).contains(&squash(ASKED[0].1)));
}

#[test]
fn m_sends_nothing_where_the_mode_cannot_be_chosen() {
    let mut making = design(REVIEW);
    making["script"] = json!([]);
    let mut approved = design(REVIEW);
    approved["script"][0]["event"]["session"]["blueprint"]["confirmed"] =
        json!({"at": 1765400006.0, "by": "human"});
    let failed = scenario("s1_design_failed");
    for (name, data, seconds, level, notice) in [
        ("being made", making, 7.0, OPERATE, None),
        ("approved", approved, 7.0, OPERATE, None),
        ("failed", failed, 60.0, OPERATE, Some(T::DesignFailed)),
        (
            "read only",
            design(REVIEW),
            7.0,
            READ_ONLY,
            Some(T::NoRights),
        ),
    ] {
        let mut r = Rig::start(&data, seconds, level);
        if r.screen.open_goal().is_none() {
            r.key('g');
            r.settle();
        }
        r.key('m');
        r.idle();
        assert!(r.none_sent(), "{name}");
        assert_eq!(r.screen.notice(), notice, "{name}");
    }
}

/// The question names everything that Auto does by itself, so all of it has to be read.
#[test]
fn the_whole_question_and_its_keys_fit_in_a_small_window() {
    for (locale, question) in ASKED {
        let mut data = design(REVIEW);
        data["snapshot"]["modes"]["locale"] = locale.into();
        let mut r = start(&data);
        r.size = (48, 15);
        r.settle();
        r.key('m');
        r.until("the question", |r| r.sent().len() == 1);
        r.idle();
        let l = if locale == "ko" {
            Locale::Ko
        } else {
            Locale::En
        };
        let shown = squash(&r.draw());
        for text in [question, T::KeysDialog.text(l)] {
            assert!(
                shown.contains(&squash(text)),
                "{locale} {text}\n{}",
                r.draw()
            );
        }
        r.enter();
        r.until("the answer", |r| r.kinds().contains(&ActionKind::Confirm));
    }
}

#[test]
fn the_page_names_the_key() {
    for (locale, key) in [("ko", "m 모드"), ("en", "m mode")] {
        let mut data = design(REVIEW);
        data["snapshot"]["modes"]["locale"] = locale.into();
        let mut r = start(&data);
        r.size.0 = 120;
        assert!(r.draw().contains(key), "{}", r.draw());
    }
}
