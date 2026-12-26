//! The pages of the home rows that belong to no goal: control files that a person changed by hand
//! and personal skills, and the report of the doctor (DESIGN.md §24.4, §26.4, §27.10).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, SkillState};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::json;

#[test]
fn changed_control_files_are_applied_by_the_plan_that_was_read() {
    let mut r = Rig::home(&scenario("control_apply_review"));
    r.enter();
    r.until_shown(ko(T::ControlFiles));
    let shown = r.draw();
    assert!(shown.contains("human_reserve_pct: 20 -> 30"), "{shown}");
    r.enter();
    assert!(r.none_sent(), "it was not on the screen long enough");
    r.settle();
    r.enter();
    r.until_shown(ko(T::HumanOnly));
    let first = r.sent().remove(0);
    let P::ControlApply { plan_hash } = &first.params else {
        panic!("{first:?}");
    };
    assert!(plan_hash.starts_with("c2707477"));
    assert_eq!(first.item_id.as_deref(), Some("control_apply"));
    assert_eq!(first.expect.item_version, Some(1));
    r.idle();
    // The files change before the confirmation arrives: a new plan, which was not read yet.
    r.enter();
    r.until("the refusal", |r| r.sent().len() == 2);
    r.idle();
    r.until("the new plan", |r| {
        let state = r.mock.lock().unwrap().state().clone();
        state.todo.decide_now[0].version == 2
    });
    r.settle();
    r.settle();
    r.enter();
    r.until("the second try", |r| r.sent().len() == 3);
    let P::ControlApply { plan_hash } = &r.sent()[2].params else {
        panic!("{:?}", r.sent()[2]);
    };
    assert!(plan_hash.starts_with("7871e793"));
    assert_eq!(r.sent()[2].expect.item_version, Some(2));
    r.idle();
    r.enter();
    r.until_shown(ko(T::ControlGone));
}

#[test]
fn a_plan_without_its_hash_can_only_be_read() {
    let mut r = Rig::home(&scenario("control_apply_old_engine"));
    r.enter();
    r.until_shown(ko(T::ControlNoPlan));
    r.settle();
    r.enter();
    r.settle();
    assert!(r.none_sent());
    let shown = r.draw();
    assert!(!shown.contains(ko(T::KeysControl)));
    // There is nothing to read again here: the plan comes with the feed.
    assert!(shown.contains(ko(T::KeysFullText)), "{shown}");
}

#[test]
fn one_enter_confirms_the_new_and_the_changed_skills_as_they_were_shown() {
    let mut r = Rig::home(&scenario("skills_confirm_batch"));
    r.enter();
    r.until_shown(ko(T::SkillPending));
    assert_eq!(r.draw().matches("[x]").count(), 2, "{}", r.draw());
    r.settle();
    r.enter();
    r.until("the confirmation", |r| !r.sent().is_empty());
    let sent = r.sent().remove(0);
    assert!(matches!(
        &sent.params,
        P::SkillsConfirm { skill_ids, sha256s }
            if skill_ids == &["K2", "K3"] && sha256s[0].starts_with("f09cb94c")
    ));
    assert_eq!(sent.item_id.as_deref(), Some("skills_confirm:scan"));
}

#[test]
fn a_skill_that_changed_after_it_was_shown_is_not_confirmed_unread() {
    let data = scenario("skills_confirm_batch");
    let mut r = Rig::home(&data);
    r.enter();
    r.until_shown(ko(T::SkillPending));
    r.settle();
    let mut after = data["queries"]["skills"].clone();
    for skill in after.as_array_mut().unwrap() {
        if skill["skill_id"] == "K3" {
            skill["sha256"] = json!("a".repeat(64));
        }
    }
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("skills".into(), after);
    drop(answers);
    r.enter();
    r.until_shown(ko(T::Stale));
    assert!(r.sent().is_empty());
    r.idle();
    r.settle();
    r.enter();
    r.until("the confirmation", |r| !r.sent().is_empty());
    assert!(matches!(
        &r.sent()[0].params,
        P::SkillsConfirm { sha256s, .. } if sha256s[1] == "a".repeat(64)
    ));
}

#[test]
fn a_skill_that_the_person_leaves_out_is_not_confirmed() {
    let mut r = Rig::home(&scenario("skills_confirm_batch"));
    r.enter();
    r.until_shown(ko(T::SkillPending));
    r.press(KeyCode::Down);
    r.key(' ');
    r.press(KeyCode::Down);
    r.settle();
    assert_eq!(r.draw().matches("[x]").count(), 1);
    r.enter();
    r.until("the confirmation", |r| !r.sent().is_empty());
    assert!(matches!(
        &r.sent()[0].params,
        P::SkillsConfirm { skill_ids, .. } if skill_ids == &["K3"]
    ));
    r.idle();
    r.key(' ');
    r.settle();
    r.enter();
    assert!(r.draw().contains(ko(T::NoneChosen)));
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn a_skill_that_is_off_the_screen_is_not_changed() {
    let mut data = scenario("skills_confirm_batch");
    let skills = data["queries"]["skills"].as_array_mut().unwrap();
    for n in 10..30 {
        let mut more = skills[2].clone();
        more["skill_id"] = json!(format!("K{n}"));
        skills.push(more);
    }
    let mut r = Rig::home(&data);
    r.size = (80, 20);
    r.enter();
    r.until_shown(ko(T::SkillPending));
    r.press(KeyCode::Down);
    r.settle();
    for key in ['x', ' '] {
        r.press(KeyCode::PageDown);
        r.settle();
        assert!(!r.draw().contains('▸'), "{}", r.draw());
        r.key(key);
        assert_eq!(r.screen.notice(), Some(T::RowHidden));
        let shown = r.draw();
        assert!(shown.contains("▸ [x] verify"), "{shown}");
        assert!(r.none_sent());
    }
}

#[test]
fn a_skill_is_turned_off_by_its_own_name() {
    let data = scenario("skills_host_only");
    let mut r = Rig::home(&data);
    r.key('o');
    r.until_shown(ko(T::SettingsFailed));
    r.key('6');
    r.settle();
    r.enter();
    r.until_shown("vercel-preview");
    assert!(r.draw().contains("허용되지 않는 네트워크"), "{}", r.draw());
    r.press(KeyCode::Down);
    r.settle();
    let mut after = data["queries"]["skills"].clone();
    after[1]["state"] = json!(SkillState::Disabled);
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("skills".into(), after);
    drop(answers);
    assert!(!r.draw().contains(ko(T::SkillOff)));
    r.key('x');
    r.until("the change", |r| !r.sent().is_empty());
    let sent = r.sent().remove(0);
    assert!(matches!(
        &sent.params,
        P::SkillSetExcluded { skill_id, excluded: true } if skill_id == "K6"
    ));
    assert_eq!(sent.target.unwrap().id, "K6");
    // The page reads the skills again without a key.
    r.until_shown(&format!("vercel-preview · {}", ko(T::SkillOff)));
}

#[test]
fn the_report_of_the_doctor_says_what_is_wrong_and_how_to_put_it_right() {
    let data = scenario("doctor_report");
    let mut r = Rig::home(&data);
    r.size.1 = 60;
    r.key('o');
    r.until_shown(ko(T::Doctor));
    for _ in 0..20 {
        if r.draw()
            .lines()
            .any(|l| l.contains('▸') && l.contains(ko(T::Doctor)))
        {
            break;
        }
        r.press(KeyCode::Down);
    }
    r.settle();
    r.enter();
    r.until_shown(ko(T::DoctorClis));
    let shown = r.draw();
    let findings = data["queries"]["doctor"]["findings"].as_array().unwrap();
    assert_eq!(
        shown.matches("→").count(),
        findings.iter().filter(|f| !f["fix"].is_null()).count(),
        "{shown}"
    );
    for text in [
        ko(T::DoctorWhen).split('.').next().unwrap(),
        ko(T::LoginMissing),
        ko(T::DockerStopped),
        "≥",
        "claude",
    ] {
        assert!(shown.contains(text), "{text}\n{shown}");
    }
    assert!(r.none_sent());
    // Without a report it says how to get one.
    let mut data = data;
    data["queries"].as_object_mut().unwrap().remove("doctor");
    let mut r = Rig::home(&data);
    r.key('o');
    r.until_shown(ko(T::Doctor));
    for _ in 0..20 {
        if r.draw()
            .lines()
            .any(|l| l.contains('▸') && l.contains(ko(T::Doctor)))
        {
            break;
        }
        r.press(KeyCode::Down);
    }
    r.settle();
    r.enter();
    r.until_shown(ko(T::DoctorNone).split('.').next().unwrap());
}
