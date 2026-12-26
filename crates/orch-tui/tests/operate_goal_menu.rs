//! The menu of a goal that runs: its approval mode, its log and giving it up (DESIGN.md §24.3,
//! §27.5).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{
    ActionKind, ActionParams as P, ApprovalMode, GoalPhase, Locale, MessageKey as K, ids::Kind,
};
use orch_tui::i18n::{Part, ScreenText as T, label};
use rig::*;
use serde_json::json;

/// The page of the running goal G1.
fn page(language: &str) -> Rig {
    let mut data = scenario("home_card_stages");
    data["snapshot"]["modes"]["locale"] = json!(language);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.draw_goal();
    r.settle();
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r
}

fn asked(r: &mut Rig, key: char) {
    r.key(key);
    r.until_shown(ko(T::KeysDialog));
    r.settle();
}

/// Without spaces, frames and line ends, so that no break of a line splits what is looked for.
fn squash(text: &str) -> String {
    let kept = |c: &char| !c.is_whitespace() && *c != '│';
    text.chars().filter(kept).collect()
}

#[test]
fn the_mode_of_a_running_goal_changes_after_the_engine_asked() {
    let mut r = page("ko");
    assert!(r.draw().contains(ko(T::ModeReview)));
    // The same key while a Korean layout is on.
    r.key('ㅎ');
    r.settle();
    assert!(r.draw().contains(ko(T::MenuAuto)), "{}", r.draw());
    asked(&mut r, '1');
    let sent = r.sent().remove(0);
    let (goal_id, mode) = ("G1".to_owned(), ApprovalMode::Auto);
    assert_eq!(sent.params, P::GoalSetApprovalMode { goal_id, mode });
    let target = sent.target.unwrap();
    assert_eq!((target.kind, target.id.as_str()), (Kind::Goal, "G1"));
    // What Auto does by itself is in the engine's question, and nothing has changed yet.
    assert!(squash(&r.draw()).contains("묻지않고진행합니다"));
    assert!(r.draw().contains(ko(T::ModeReview)));
    r.enter();
    r.idle();
    let kinds = [ActionKind::GoalSetApprovalMode, ActionKind::Confirm];
    assert_eq!(r.kinds(), kinds);
    // The menu now offers the way back.
    r.until_shown(ko(T::MenuReview));
}

#[test]
fn a_running_goal_is_given_up_only_after_a_yes() {
    let mut r = page("ko");
    r.key('g');
    r.settle();
    asked(&mut r, '3');
    let goal_id = "G1".to_owned();
    assert_eq!(r.sent()[0].params, P::GoalCancel { goal_id });
    assert!(squash(&r.draw()).contains("이미병합한변경은남습니다"));
    r.press(KeyCode::Esc);
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::GoalCancel]);
    assert_eq!(r.phase(), GoalPhase::Running);

    // The engine's answer is one of a goal whose M1 is done.
    let mut r = Rig::load("home_card_stages", 90.0);
    r.draw_goal();
    r.settle();
    r.key('g');
    r.settle();
    asked(&mut r, '3');
    r.enter();
    r.until("the end of the goal", |r| r.phase() == GoalPhase::Cancelled);
    r.until("the home", |r| r.screen.open_goal().is_none());
    assert_eq!(r.kinds(), [ActionKind::GoalCancel, ActionKind::Confirm]);
}

#[test]
fn a_menu_key_does_nothing_on_the_list_and_esc_leads_back_to_it() {
    let mut r = page("ko");
    for key in ['1', '2', '3'] {
        r.key(key);
        r.settle();
    }
    assert!(r.none_sent());
    r.key('g');
    r.settle();
    r.press(KeyCode::Esc);
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::CardsNow)) && !shown.contains(ko(T::MenuTitle)));
}

#[test]
fn p_and_e_work_on_the_menu_as_on_the_page() {
    let mut data = scenario("home_card_stages");
    data["responses"] = json!([{"match": {"action": "pause"},
        "response": {"request_id": "", "status": "done"}}]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.draw_goal();
    r.settle();
    r.key('g');
    r.settle();
    r.key('ㅔ');
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::Pause]);
    r.key('e');
    r.until_shown(ko(T::EventsNewest));
}

#[test]
fn a_key_of_the_menu_says_why_without_the_right_to_act() {
    let data = scenario("home_card_stages");
    let mut r = Rig::start(&data, 0.0, READ_ONLY);
    r.draw_goal();
    r.settle();
    r.key('g');
    r.settle();
    r.key('3');
    assert_eq!(r.screen.notice(), Some(T::NoRights));
    assert!(r.none_sent());
}

#[test]
fn the_menu_and_the_bottom_row_fit_the_small_windows() {
    for (language, locale) in [("ko", Locale::Ko), ("en", Locale::En)] {
        let cancel = orch_contract::PlainMessageRef {
            key: K::ActionGoalCancelLabel,
            args: Default::default(),
        };
        assert!(label(locale, &cancel).is_some());
        for size in [(120, 40), (80, 24), (48, 15)] {
            let mut r = page(language);
            r.size = size;
            r.settle();
            let shown = squash(&r.draw());
            for text in [T::StopKey, T::KeysRunning] {
                assert!(shown.contains(&squash(text.text(locale))), "{}", r.draw());
            }
            r.key('g');
            r.settle();
            let shown = squash(&r.draw());
            for text in [T::MenuAuto, T::MenuTitle, T::KeysPick] {
                assert!(shown.contains(&squash(text.text(locale))), "{}", r.draw());
            }
            // Every choice is in sight before its key is pressed.
            for part in label(locale, &cancel).unwrap() {
                let Part::Literal(name) = part else {
                    panic!("a name with values")
                };
                assert!(
                    shown.contains(&squash(name)),
                    "{language} {size:?}\n{}",
                    r.draw()
                );
            }
        }
        let mut r = page(language);
        r.size = (120, 40);
        r.settle();
        let shown = r.draw();
        let last = shown.trim_end().lines().last().unwrap();
        assert!(last.contains(T::StopKey.text(locale)), "two rows:\n{shown}");
    }
}
