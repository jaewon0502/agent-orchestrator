//! Which model works on a card or on a goal (DESIGN.md §25.2 `w`, §25.4 `Space`).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, ModelPreset, OrchestrationView};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const CARD: &str = "C00011";

/// The plan of `s3_models`, which waits for the person.
fn plan() -> Rig {
    let mut r = Rig::load("s3_models", 10.0);
    r.size = (110, 60);
    r.settle();
    r
}

/// The row that `▸` marks.
fn picked(r: &mut Rig) -> String {
    let shown = r.draw();
    let row = shown.lines().find(|l| l.contains('▸'));
    row.unwrap_or_else(|| panic!("no row:\n{shown}")).to_owned()
}

/// Go to the row with this text, from the first one down.
fn go(r: &mut Rig, text: &str) {
    for _ in 0..40 {
        r.press(KeyCode::Up);
    }
    for _ in 0..40 {
        if picked(r).contains(text) {
            return r.settle();
        }
        r.press(KeyCode::Down);
    }
    panic!("no row {text:?}:\n{}", r.draw());
}

/// What the engine answers to the page of a goal from now on: its roles, with these judges.
fn judged_by(r: &Rig, change: impl Fn(&mut Value)) {
    let mut view = scenario("s3_models")["snapshot"]["orchestration"].clone();
    let roles = view["roles"].as_array_mut().unwrap();
    change(roles.iter_mut().find(|r| r["role"] == "verify").unwrap());
    let _: OrchestrationView = serde_json::from_value(view.clone()).unwrap();
    r.wire
        .answers
        .lock()
        .unwrap()
        .insert("orchestration".into(), view);
}

#[test]
fn a_card_of_the_plan_shows_its_difficulty_and_with_space_its_model_which_can_be_changed() {
    let mut r = plan();
    r.key('s');
    r.settle();
    let shown = r.draw();
    assert!(
        shown.contains(&format!("· {}", ko(T::DifficultyEasy))),
        "{shown}"
    );
    assert!(shown.contains(&format!("· {}", ko(T::DifficultyHard))));
    // The model stands on the page behind Space alone.
    assert!(!shown.contains("claude-build"));
    r.key(' ');
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::PlanModelsAbout)), "{shown}");
    assert!(shown.contains("model-b") && shown.contains("claude-build"));

    go(&mut r, CARD);
    r.enter();
    r.until_shown("agy-build");
    r.settle();
    assert!(picked(&mut r).contains("● claude"), "{}", r.draw());
    // One that is used up says so and is not sent.
    go(&mut r, "claude-big");
    assert!(picked(&mut r).contains("사용 한도 소진"), "{}", r.draw());
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::ModelNotNow));
    assert!(r.none_sent());
    r.press(KeyCode::Up);
    r.settle();
    r.enter();
    r.idle();
    let sent = r.sent().remove(0);
    let (card_id, offering_id) = (CARD.to_owned(), "agy-build".to_owned());
    assert_eq!(
        sent.params,
        P::CardSetModel {
            card_id,
            offering_id
        }
    );
    r.until("the new model", |r| {
        let mock = r.mock.lock().unwrap();
        let plan = mock.state().phase0[0].plan.as_ref().unwrap();
        plan.cards[0].route.as_deref() == Some("agy-build")
    });
    r.settle();
    assert!(picked(&mut r).contains("● agy"), "{}", r.draw());
}

#[test]
fn the_models_of_a_goal_are_shown_before_they_are_sent() {
    let mut r = plan();
    judged_by(&r, |_| {});
    r.key('w');
    r.until_shown(ko(T::RoleBuild));
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::ModelsNow)), "{shown}");
    // The builder's company is not the one of the first judge.
    assert!(!shown.contains(ko(T::SameCompany)));
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::ModelsUnchanged));

    let asked = r.wire.lookups.lock().unwrap().len();
    judged_by(&r, |judges| {
        judges["active"].as_array_mut().unwrap().remove(0);
        judges["models"].as_array_mut().unwrap().remove(0);
    });
    go(&mut r, "[x] Google");
    r.key(' ');
    r.until_shown(ko(T::SameCompany));
    assert!(r.wire.lookups.lock().unwrap().len() > asked);
    assert!(r.draw().contains(ko(T::ModelsThen)));
    assert!(picked(&mut r).contains("[ ]"));
    go(&mut r, ko(T::PresetBest));
    r.key(' ');
    r.until_shown(ko(T::SameCompany));
    r.settle();
    assert!(r.none_sent());
    r.enter();
    r.idle();
    let P::GoalSetModels {
        goal_id,
        r#override,
    } = r.sent().remove(0).params
    else {
        panic!("another request")
    };
    assert_eq!(goal_id, "G1");
    assert_eq!(r#override.preset, ModelPreset::Best);
    assert_eq!(r#override.enabled_vendors, ["anthropic", "openai"]);
    assert!(!r#override.allow_api && !r#override.allow_free_tier);
}

#[test]
fn a_choice_without_another_judge_says_so_on_the_page_and_in_the_answer() {
    let mut r = plan();
    judged_by(&r, |judges| {
        let skip = |id: &Value| json!({"offering_id": id, "reason": {"key": "disabled.single_judge", "args": {}}});
        let ids = judges["order"].as_array().unwrap().iter().map(skip);
        judges["skipped"] = ids.collect();
        judges["active"] = json!([]);
        judges["models"] = json!([]);
    });
    r.key('w');
    r.until_shown(ko(T::RoleBuild));
    r.settle();
    go(&mut r, "[x] Google");
    r.key(' ');
    r.settle();
    go(&mut r, "claude-verify");
    r.key(' ');
    r.until_shown("판정 모델이 하나뿐이라");
    r.settle();
    assert!(picked(&mut r).contains("● 📌"), "{}", r.draw());
    r.enter();
    r.idle();
    assert_eq!(r.sent().len(), 1);
    assert_eq!(r.screen.notice(), Some(T::Rejected));
}

#[test]
fn a_running_goal_and_its_cards_take_other_models_from_the_goal_page() {
    let mut r = Rig::load("home_card_stages", 0.0);
    r.size = (110, 60);
    judged_by(&r, |_| {});
    r.draw_goal();
    r.settle();
    r.key('g');
    r.settle();
    assert!(r.draw().contains(ko(T::MenuModelsWhat)));
    r.key('4');
    r.until_shown(ko(T::GoalModelsAbout));
    r.press(KeyCode::Esc);
    r.settle();
    r.press(KeyCode::Esc);
    r.settle();
    go(&mut r, "C000");
    r.key('w');
    r.until_shown(ko(T::CardModelAbout));
    // The attempt that runs is not changed.
    assert!(r.draw().contains(ko(T::ModelNextTry)), "{}", r.draw());
}

/// A card that waits for the model a person picked names the model and why it waits.
#[test]
fn a_card_that_waits_for_its_picked_model_says_why() {
    let mut data = scenario("home_card_stages");
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    let card = &mut cards[0];
    let model = scenario("s3_models")["snapshot"]["orchestration"]["roles"][0]["models"][1].clone();
    card["state"] = "ready".into();
    card["attempt_id"] = Value::Null;
    card["route"] = "agy-build".into();
    card["model"] = model;
    card["stall"] = json!({"class": "environment", "reason": "no_route", "blocked_by": null});
    data["script"] = json!([]);
    // The judge can be what is missing, and so can something that no reason names.
    let picked = ("waiting_limit", "route.skip.login_needed", T::StallPicked);
    let judge = ("judging", "route.skip.login_needed", T::StallJudge);
    let other = ("waiting_limit", "stage.judge_error", T::StallNoRoute);
    for (verb, why, says) in [picked, judge, other] {
        data["snapshot"]["cards"][0]["activity"] = json!({
            "at": 1.0, "verb": verb, "object": null, "idle_s": 0, "tool_calls": 0,
            "stage": {"key": why, "args": {}},
        });
        let mut r = Rig::start(&data, 0.0, OPERATE);
        r.size = (140, 60);
        let shown = r.draw_goal();
        for text in [ko(says), "model-strong-g"] {
            assert!(shown.contains(text), "{text}:\n{shown}");
        }
        assert_eq!(shown.contains("로그인 필요"), why.starts_with("route."));
    }
}

/// `U14`: the pin that the settings have for a role does not hold for a goal without its company.
#[test]
fn a_pin_of_the_settings_whose_company_is_off_is_said_to_be_let_go() {
    let mut r = plan();
    judged_by(&r, |judges| {
        // As the engine has a pinned role: the other routes are not there.
        judges["active"] = json!(["claude-verify"]);
        judges["models"].as_array_mut().unwrap().remove(0);
    });
    r.key('w');
    r.until_shown(ko(T::RoleBuild));
    r.settle();
    assert!(!r.draw().contains(ko(T::SettingsPinLetGo)));
    judged_by(&r, |judges| {
        judges["active"] = json!(["agy-verify"]);
        judges["models"].as_array_mut().unwrap().remove(1);
        let off = json!({"key": "route.skip.turned_off", "args": {}});
        judges["skipped"] = json!([{"offering_id": "claude-verify", "reason": off}]);
    });
    go(&mut r, "[x] Anthropic");
    r.key(' ');
    r.until_shown(ko(T::SettingsPinLetGo));
    let shown = r.draw();
    let line = shown.lines().find(|l| l.contains(ko(T::SettingsPinLetGo)));
    assert!(line.unwrap().contains("claude-verify"), "{shown}");
    assert!(line.unwrap().contains(ko(T::RoleVerify)), "{shown}");
}

/// A route that cannot work now is not pinned, and its line says why.
#[test]
fn a_route_that_cannot_work_now_is_not_pinned_for_a_goal() {
    let mut data = scenario("s3_models");
    let roles = &mut data["snapshot"]["orchestration"]["roles"];
    let build = roles.as_array_mut().unwrap().iter_mut();
    let build = build.into_iter().find(|r| r["role"] == "build").unwrap();
    build["active"].as_array_mut().unwrap().remove(1);
    build["models"].as_array_mut().unwrap().remove(1);
    let off = json!({"key": "route.skip.turned_off", "args": {}});
    build["skipped"] = json!([{"offering_id": "agy-build", "reason": off}]);
    let mut r = Rig::start(&data, 10.0, OPERATE);
    r.size = (110, 60);
    r.settle();
    judged_by(&r, |_| {});
    r.key('w');
    r.until_shown(ko(T::RoleBuild));
    r.settle();
    go(&mut r, "agy-build");
    assert!(
        picked(&mut r).contains("실행 경로가 꺼져 있음"),
        "{}",
        r.draw()
    );
    r.key(' ');
    assert_eq!(r.screen.notice(), Some(T::ModelNotNow));
    assert!(r.draw().contains(ko(T::ModelsNow)));
}

/// Without the engine's answer the page cannot show what the choice comes to, so Enter waits.
#[test]
fn a_choice_whose_outcome_could_not_be_read_is_not_sent() {
    let mut r = plan();
    judged_by(&r, |_| {});
    r.key('w');
    r.settle();
    *r.wire.slow.lock().unwrap() = Some("orchestration");
    go(&mut r, ko(T::PresetBest));
    r.key(' ');
    r.until_shown(ko(T::ModelsFailed));
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::ModelsFailed));
    assert!(r.none_sent());

    *r.wire.slow.lock().unwrap() = None;
    r.key('r');
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn the_last_company_of_a_goal_stays_on() {
    let mut r = plan();
    judged_by(&r, |_| {});
    r.key('w');
    r.settle();
    let mut on: Vec<String> = Vec::new();
    for line in r.draw().lines() {
        if let Some((_, name)) = line.split_once("[x] ") {
            on.extend(name.split_whitespace().next().map(str::to_owned));
        }
    }
    assert!(on.len() > 1, "{}", r.draw());
    let last = on.pop().unwrap();
    for name in on {
        go(&mut r, &format!("[x] {name}"));
        r.key(' ');
        r.settle();
        assert!(picked(&mut r).contains("[ ]"), "{}", r.draw());
    }
    go(&mut r, &format!("[x] {last}"));
    r.key(' ');
    assert_eq!(r.screen.notice(), Some(T::ModelsLastCompany));
    assert!(picked(&mut r).contains("[x]"), "{}", r.draw());
}
