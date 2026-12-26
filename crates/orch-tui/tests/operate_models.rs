//! Which model works on a card or on a goal (DESIGN.md §25.2 `w`, §25.4 `Space`).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, Locale, ModelPreset, OrchestrationView};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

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
    // The page is there before the answer.
    r.settle();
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

/// The settings pin these roles from now on.
fn pin_in_settings(r: &Rig, pins: &Value) {
    let mut found = scenario("s3_models")["queries"]["settings"].clone();
    let rows = found["rows"].as_array_mut().unwrap();
    let row = rows.iter_mut().find(|row| row["key"] == "parser.pins");
    row.unwrap()["map"] = pins.clone();
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("settings".into(), found);
}

/// What the page of a goal says of the pins of the settings that stay.
fn kept(r: &mut Rig) -> Option<String> {
    let before = ko(T::SettingsPinsKept).split_once('{').unwrap().0;
    let shown = r.draw();
    let line = shown.lines().find(|line| line.contains(before))?;
    let from = line.find(before).unwrap();
    Some(line[from..].trim_end_matches([' ', '│']).to_owned())
}

/// `U14`: how many pins of the settings the goal still goes by. One whose company is off is not
/// one of them.
#[test]
fn the_pins_of_the_settings_that_stay_are_counted() {
    let of = |n: &str| Some(ko_with(T::SettingsPinsKept, &[("n", n)]));
    let mut r = plan();
    pin_in_settings(
        &r,
        &json!({"build": "agy-build", "verify": "claude-verify"}),
    );
    judged_by(&r, |judges| {
        judges["active"] = json!(["claude-verify"]);
        judges["models"].as_array_mut().unwrap().remove(0);
    });
    r.key('w');
    r.until_shown(ko(T::RoleBuild));
    r.settle();
    assert_eq!(kept(&mut r), of("2"), "{}", r.draw());

    let off = |judges: &mut Value| {
        judges["active"] = json!(["agy-verify"]);
        judges["models"].as_array_mut().unwrap().remove(1);
        let off = json!({"key": "route.skip.turned_off", "args": {}});
        judges["skipped"] = json!([{"offering_id": "claude-verify", "reason": off}]);
    };
    judged_by(&r, off);
    go(&mut r, "[x] Anthropic");
    r.key(' ');
    r.until_shown(ko(T::SettingsPinLetGo));
    assert_eq!(kept(&mut r), of("1"), "{}", r.draw());
    // Nothing is left to say of none.
    pin_in_settings(&r, &json!({"verify": "claude-verify"}));
    r.key('r');
    r.settle();
    assert!(r.draw().contains(ko(T::SettingsPinLetGo)));
    assert_eq!(kept(&mut r), None, "{}", r.draw());
}

/// The engine names a used-up limit before a company that is off. The pin is let go all the same.
#[test]
fn a_used_up_pin_whose_company_is_off_is_let_go_and_one_that_waits_stays() {
    let used_up = |judges: &mut Value| {
        let why = json!({"key": "route.skip.limit_exhausted", "args": {}});
        judges["skipped"] = json!([{"offering_id": "claude-verify", "reason": why}]);
    };
    let mut r = plan();
    judged_by(&r, |judges| {
        judges["active"] = json!([]);
        judges["models"] = json!([]);
        used_up(judges);
    });
    r.key('w');
    r.until_shown(ko(T::RoleBuild));
    r.settle();
    let one = ko_with(T::SettingsPinsKept, &[("n", "1")]);
    assert_eq!(kept(&mut r), Some(one), "{}", r.draw());
    assert!(!r.draw().contains(ko(T::SettingsPinLetGo)));

    judged_by(&r, |judges| {
        judges["active"] = json!(["agy-verify"]);
        judges["models"].as_array_mut().unwrap().remove(1);
        used_up(judges);
    });
    go(&mut r, "[x] Anthropic");
    r.key(' ');
    r.until_shown(ko(T::SettingsPinLetGo));
    assert_eq!(kept(&mut r), None, "{}", r.draw());
}

/// The pick of a goal goes before a pin of the settings (§25.4), which then does not hold for it.
#[test]
fn a_role_that_the_goal_pins_itself_is_not_counted() {
    let mut r = plan();
    judged_by(&r, |_| {});
    r.key('w');
    r.until_shown(ko(T::RoleBuild));
    r.settle();
    assert!(kept(&mut r).is_some(), "{}", r.draw());
    go(&mut r, "agy-verify");
    r.key(' ');
    r.settle();
    assert!(picked(&mut r).contains("● 📌"), "{}", r.draw());
    assert!(r.draw().contains(ko(T::ModelsThen)));
    assert_eq!(kept(&mut r), None, "{}", r.draw());
    assert!(!r.draw().contains(ko(T::SettingsPinLetGo)));
}

/// Settings that could not be read are not taken for settings without a pin.
#[test]
fn settings_that_could_not_be_read_are_said_so() {
    let mut r = plan();
    judged_by(&r, |_| {});
    *r.wire.slow.lock().unwrap() = Some("settings");
    r.key('w');
    r.until_shown(ko(T::ModelsFailed));
    assert_eq!(kept(&mut r), None);
    *r.wire.slow.lock().unwrap() = None;
    r.key('r');
    // The name of a role is also a word of the page without the answer.
    r.settle();
    assert!(kept(&mut r).is_some(), "{}", r.draw());
}

#[test]
fn the_kept_pins_are_whole_in_both_languages_and_at_every_width() {
    for (code, l) in [("ko", Locale::Ko), ("en", Locale::En)] {
        let mut data = scenario("s3_models");
        data["snapshot"]["modes"]["locale"] = code.into();
        for width in [48, 80, 100, 160] {
            let mut r = Rig::start(&data, 10.0, OPERATE);
            r.size = (width, 60);
            r.settle();
            judged_by(&r, |_| {});
            r.key('w');
            r.settle();
            let line = T::SettingsPinsKept.text(l).replace("{n}", "1");
            assert!(r.draw().contains(&line), "{code} {width}:\n{}", r.draw());
        }
    }
}

/// `s3_models` where no route of this company can work now. The engine does not say whose the
/// routes are that it passes over.
fn blocked(company: &str) -> Value {
    let mut data = scenario("s3_models");
    let roles = &mut data["snapshot"]["orchestration"]["roles"];
    for role in roles.as_array_mut().unwrap() {
        let of = |m: &Value| m["vendor"] == company;
        let models = role["models"].as_array().unwrap().clone();
        let ids = role["active"].as_array().unwrap().clone();
        let (gone, left): (Vec<_>, Vec<_>) = ids.into_iter().zip(models).partition(|(_, m)| of(m));
        let skip = |(id, _)| {
            let why = json!({"key": "route.skip.limit_exhausted", "args": {}});
            json!({"offering_id": id, "reason": why})
        };
        role["skipped"] = gone.into_iter().map(skip).collect();
        let (ids, models): (Vec<_>, Vec<_>) = left.into_iter().unzip();
        role["active"] = ids.into();
        role["models"] = models.into();
    }
    data
}

fn models_page(data: &Value) -> Rig {
    let mut r = Rig::start(data, 10.0, OPERATE);
    r.size = (110, 60);
    r.settle();
    judged_by(&r, |_| {});
    r.key('w');
    r.until_shown(ko(T::RoleBuild));
    r.settle();
    r
}

const NO_ROUTE: &str = "사용할 수 있는 실행 경로가 없습니다.";

/// The line of this company.
fn company(r: &mut Rig, name: &str) -> Option<String> {
    let shown = r.draw();
    let is = |l: &&str| {
        [" [x] ", " [ ] "]
            .iter()
            .any(|b| l.contains(&format!("{b}{name}")))
    };
    shown.lines().find(is).map(str::to_owned)
}

/// The person may want a goal to do without a company whose limit is used up.
#[test]
fn a_company_without_a_route_now_is_there_and_can_be_turned_off() {
    let mut r = models_page(&blocked("google"));
    let line = company(&mut r, "Google").unwrap_or_else(|| panic!("{}", r.draw()));
    assert!(line.contains("[x]") && line.contains(NO_ROUTE), "{line}");
    assert!(!company(&mut r, "Anthropic").unwrap().contains(NO_ROUTE));
    // The settings name no route of this one.
    assert_eq!(company(&mut r, "OpenAI"), None);

    go(&mut r, "[x] Google");
    r.key(' ');
    // The rows stay where they are while the new answer is on its way.
    assert!(picked(&mut r).contains("[ ] Google"), "{}", r.draw());
    r.settle();
    assert!(picked(&mut r).contains("[ ] Google"), "{}", r.draw());
    // The other one is the last that is on.
    go(&mut r, "[x] Anthropic");
    r.key(' ');
    assert_eq!(r.screen.notice(), Some(T::ModelsLastCompany));
    r.settle();
    r.enter();
    r.idle();
    let P::GoalSetModels { r#override, .. } = r.sent().remove(0).params else {
        panic!("another request")
    };
    assert_eq!(r#override.enabled_vendors, ["anthropic", "openai"]);
}

#[test]
fn every_company_is_there_when_none_has_a_route() {
    let mut data = blocked("google");
    let without = blocked("anthropic")["snapshot"]["orchestration"]["roles"].clone();
    let roles = data["snapshot"]["orchestration"]["roles"].as_array_mut();
    for (role, other) in roles.unwrap().iter_mut().zip(without.as_array().unwrap()) {
        let more = other["skipped"].as_array().unwrap().clone();
        role["skipped"].as_array_mut().unwrap().extend(more);
        role["active"] = json!([]);
        role["models"] = json!([]);
    }
    let mut r = models_page(&data);
    for name in ["Anthropic", "Google"] {
        let line = company(&mut r, name).unwrap_or_else(|| panic!("{}", r.draw()));
        assert!(line.contains(NO_ROUTE), "{line}");
    }
    go(&mut r, "[x] Anthropic");
    r.key(' ');
    r.settle();
    go(&mut r, "[x] Google");
    r.key(' ');
    assert_eq!(r.screen.notice(), Some(T::ModelsLastCompany));
}

/// `data` whose routes become those of `later` while a page is open, at 20 s.
fn then(mut data: Value, later: &Value) -> Value {
    let orchestration = &later["snapshot"]["orchestration"];
    let event = json!({"kind": "orchestration", "orchestration": orchestration});
    let script = data["script"].as_array_mut().unwrap();
    script.push(json!({"after_s": 20, "event": event}));
    data
}

/// The routes changed under the open page, so what the choice comes to is asked anew. Nothing is
/// sent before that answer is on the page.
#[test]
fn routes_that_change_under_the_page_are_asked_about_again_before_a_choice_is_sent() {
    let mut r = models_page(&then(scenario("s3_models"), &blocked("google")));
    go(&mut r, ko(T::PresetBest));
    r.key(' ');
    r.settle();
    assert!(!r.draw().contains(ko(T::SameCompany)), "{}", r.draw());
    judged_by(&r, |judges| {
        judges["active"].as_array_mut().unwrap().remove(0);
        judges["models"].as_array_mut().unwrap().remove(0);
    });
    *r.wire.slow.lock().unwrap() = Some("orchestration");
    r.advance(15.0);
    r.until_shown(NO_ROUTE);
    r.settle();
    r.enter();
    r.idle();
    assert!(r.none_sent(), "{}", r.draw());

    *r.wire.slow.lock().unwrap() = None;
    r.key('r');
    r.until_shown(ko(T::SameCompany));
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(r.sent().len(), 1);
}

/// How many attempts run says nothing about the choice, and changes often.
#[test]
fn an_attempt_that_starts_does_not_ask_about_the_models_again() {
    let mut later = scenario("s3_models");
    later["snapshot"]["orchestration"]["roles"][0]["running_attempts"] = 7.into();
    let mut r = models_page(&then(scenario("s3_models"), &later));
    let asked = r.wire.lookups.lock().unwrap().len();
    r.advance(15.0);
    let polls = r.wire.polls.load(SeqCst);
    r.until("the feed", |r| r.wire.polls.load(SeqCst) > polls + 1);
    r.settle();
    assert_eq!(r.wire.lookups.lock().unwrap().len(), asked);
}

/// A pin goes with its company, also when the route was blocked after it was pinned.
#[test]
fn a_blocked_company_that_is_turned_off_takes_its_pin_with_it() {
    let mut r = models_page(&then(scenario("s3_models"), &blocked("google")));
    go(&mut r, "agy-verify");
    r.key(' ');
    r.settle();
    go(&mut r, "claude-build");
    r.key(' ');
    r.settle();
    r.advance(15.0);
    r.until_shown(NO_ROUTE);
    r.settle();
    go(&mut r, "agy-verify");
    assert!(picked(&mut r).contains("● 📌"), "{}", r.draw());
    go(&mut r, "[x] Google");
    r.key(' ');
    r.settle();
    go(&mut r, "agy-verify");
    assert!(picked(&mut r).contains("○"), "{}", r.draw());
    // The pin of the other company stays.
    r.enter();
    r.idle();
    let P::GoalSetModels { r#override, .. } = r.sent().remove(0).params else {
        panic!("another request")
    };
    let pins: Vec<_> = r#override.role_pins.into_iter().collect();
    assert_eq!(pins, [("build".to_owned(), "claude-build".to_owned())]);
}

/// A test card whose tests are pinned has no work to come, as on the page of the goal.
#[test]
fn a_test_card_that_is_done_is_not_counted_as_left() {
    let mut data = scenario("home_card_stages");
    data["script"] = json!([]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.size = (160, 60);
    judged_by(&r, |_| {});
    r.draw_goal();
    r.settle();
    r.key('g');
    r.settle();
    r.key('4');
    r.until_shown(ko(T::GoalModelsAbout));
    let left = ko_with(T::ModelsAfter, &[("n", "3")]);
    assert!(r.draw().contains(&left), "{left}:\n{}", r.draw());
}

/// The page says nothing of a company where it cannot know.
#[test]
fn a_company_is_not_said_to_have_no_route_where_that_is_not_known() {
    // Every route can work, so a company that has none takes no part.
    let mut r = plan();
    let mut found = scenario("s3_models")["queries"]["settings"].clone();
    let rows = found["rows"].as_array_mut().unwrap();
    let row = rows.iter_mut().find(|r| r["key"] == "quota.save_order");
    let options = row.unwrap()["options"].as_array_mut().unwrap();
    let mut openai = options[0].clone();
    openai["value"] = "openai".into();
    openai["label"]["key"] = "value.vendor.openai".into();
    options.push(openai);
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("settings".into(), found);
    drop(answers);
    judged_by(&r, |_| {});
    r.key('w');
    r.until_shown(ko(T::RoleBuild));
    r.settle();
    assert_eq!(company(&mut r, "OpenAI"), None, "{}", r.draw());
    assert!(!r.draw().contains(NO_ROUTE));

    // A route that is neither ready nor passed over can be of any company.
    let mut data = blocked("google");
    data["snapshot"]["orchestration"]["roles"][0]["skipped"] = json!([]);
    let mut r = models_page(&data);
    let line = company(&mut r, "Google").unwrap_or_else(|| panic!("{}", r.draw()));
    assert!(!line.contains(NO_ROUTE), "{line}");

    // Settings that were never read name no company.
    let mut r = Rig::start(&blocked("google"), 10.0, OPERATE);
    r.size = (110, 60);
    r.settle();
    *r.wire.slow.lock().unwrap() = Some("settings");
    r.key('w');
    r.until_shown(ko(T::ModelsFailed));
    assert!(company(&mut r, "Anthropic").is_some());
    assert_eq!(company(&mut r, "Google"), None);
    assert!(!r.draw().contains(NO_ROUTE));
}

#[test]
fn a_company_without_a_route_is_whole_in_both_languages_and_at_every_width() {
    let bare = |text: &str| text.replace([' ', '\n', '│', '┃'], "");
    for (code, says) in [("ko", NO_ROUTE), ("en", "No run route is available.")] {
        for width in [48, 80, 100, 160] {
            let mut data = blocked("google");
            data["snapshot"]["modes"]["locale"] = code.into();
            let mut r = Rig::start(&data, 10.0, OPERATE);
            r.size = (width, 60);
            r.settle();
            judged_by(&r, |_| {});
            r.key('w');
            r.settle();
            let shown = bare(&r.draw());
            assert!(
                shown.contains(&bare(&format!("[x] Google · {says}"))),
                "{code} {width}:\n{}",
                r.draw()
            );
        }
    }
}

/// [`blocked`] by an engine that names the company of each route it passes over, with these
/// reasons in turn.
fn blocked_for(company: &str, reasons: &[&str]) -> Value {
    let mut data = blocked(company);
    let mut turn = reasons.iter().cycle();
    let roles = &mut data["snapshot"]["orchestration"]["roles"];
    for role in roles.as_array_mut().unwrap() {
        for skip in role["skipped"].as_array_mut().unwrap() {
            skip["vendor"] = company.into();
            skip["reason"]["key"] = (*turn.next().unwrap()).into();
        }
    }
    data
}

const LIMIT_AND_LOGIN: [&str; 2] = ["route.skip.limit_exhausted", "route.skip.login_needed"];

/// Asked for on #489: each reason of the company once, and only its own.
#[test]
fn a_company_without_a_route_says_each_of_its_reasons_once() {
    let mut data = blocked_for("google", &LIMIT_AND_LOGIN);
    let roles = data["snapshot"]["orchestration"]["roles"]
        .as_array()
        .unwrap();
    let passed = roles.iter().map(|r| r["skipped"].as_array().unwrap().len());
    assert!(passed.sum::<usize>() > 2, "a reason has to come twice");
    // A route of a company that has others which work, and one that the engine does not know.
    let skipped = &mut data["snapshot"]["orchestration"]["roles"][0]["skipped"];
    for (id, vendor) in [("claude-other", json!("anthropic")), ("lost", Value::Null)] {
        let why = json!({"key": "route.skip.adapter_off", "args": {}});
        let skip = json!({"offering_id": id, "reason": why, "vendor": vendor});
        skipped.as_array_mut().unwrap().push(skip);
    }
    let mut r = models_page(&data);
    let line = company(&mut r, "Google").unwrap_or_else(|| panic!("{}", r.draw()));
    let line = line.trim_end_matches([' ', '│']);
    assert!(
        line.ends_with("[x] Google · 사용 한도 소진 · 로그인 필요"),
        "{line}"
    );
    let line = company(&mut r, "Anthropic").unwrap();
    assert!(!line.contains('·'), "{line}");
    assert!(!r.draw().contains(NO_ROUTE), "{}", r.draw());
}

/// Its routes can run on the subscription of another company, so the settings need not name it.
#[test]
fn a_company_that_only_its_passed_over_routes_name_is_there() {
    let mut data = blocked_for("google", &LIMIT_AND_LOGIN[..1]);
    let roles = &mut data["snapshot"]["orchestration"]["roles"];
    for skip in roles[0]["skipped"].as_array_mut().unwrap() {
        skip["vendor"] = "openai".into();
    }
    let mut r = models_page(&data);
    let line = company(&mut r, "OpenAI").unwrap_or_else(|| panic!("{}", r.draw()));
    assert!(line.contains("[x] OpenAI · 사용 한도 소진"), "{line}");
}

/// A pin with a used-up limit whose role has no other route either: only the company tells that
/// it is let go.
#[test]
fn a_used_up_pin_is_let_go_with_its_company_when_no_other_route_works() {
    for (vendor, let_go) in [(json!("anthropic"), true), (Value::Null, false)] {
        let mut r = plan();
        judged_by(&r, |judges| {
            judges["active"] = json!([]);
            judges["models"] = json!([]);
            let used_up = json!({"key": "route.skip.limit_exhausted", "args": {}});
            judges["skipped"] = json!([
                {"offering_id": "agy-verify", "reason": used_up},
                {"offering_id": "claude-verify", "reason": used_up, "vendor": vendor}]);
        });
        r.key('w');
        r.until_shown(ko(T::RoleBuild));
        r.settle();
        assert!(!r.draw().contains(ko(T::SettingsPinLetGo)), "{}", r.draw());
        go(&mut r, "[x] Anthropic");
        r.key(' ');
        r.settle();
        assert!(picked(&mut r).contains("[ ] Anthropic"), "{}", r.draw());
        let shown = r.draw();
        assert_eq!(shown.contains(ko(T::SettingsPinLetGo)), let_go, "{shown}");
        assert_eq!(kept(&mut r), None, "{shown}");
    }
}

/// A pinned route can be off by itself or used up while its company stays on. The company that
/// the person turns off is another one, so the pin holds.
#[test]
fn a_pin_stays_when_only_another_company_is_turned_off() {
    for reason in ["route.skip.turned_off", "route.skip.limit_exhausted"] {
        let mut r = plan();
        judged_by(&r, |judges| {
            judges["active"] = json!([]);
            judges["models"] = json!([]);
            let own = json!({"key": reason, "args": {}});
            let off = json!({"key": "route.skip.turned_off", "args": {}});
            judges["skipped"] = json!([
                {"offering_id": "agy-verify", "reason": off, "vendor": "google"},
                {"offering_id": "claude-verify", "reason": own, "vendor": "anthropic"}]);
        });
        r.key('w');
        r.until_shown(ko(T::RoleBuild));
        r.settle();
        go(&mut r, "[x] Google");
        r.key(' ');
        r.settle();
        assert!(picked(&mut r).contains("[ ] Google"), "{}", r.draw());
        let shown = r.draw();
        assert!(
            !shown.contains(ko(T::SettingsPinLetGo)),
            "{reason}\n{shown}"
        );
        let one = ko_with(T::SettingsPinsKept, &[("n", "1")]);
        assert_eq!(kept(&mut r), Some(one), "{reason}\n{shown}");
    }
}

#[test]
fn the_reasons_of_a_company_are_whole_in_both_languages_and_at_every_width() {
    let bare = |text: &str| text.replace([' ', '\n', '│', '┃'], "");
    for (code, l) in [("ko", Locale::Ko), ("en", Locale::En)] {
        let says = match l {
            Locale::Ko => ["사용 한도 소진", "로그인 필요"],
            _ => ["Usage limit reached", "Sign-in required"],
        };
        for width in [48, 80, 100, 160] {
            let mut data = blocked_for("google", &LIMIT_AND_LOGIN);
            data["snapshot"]["modes"]["locale"] = code.into();
            let mut r = Rig::start(&data, 10.0, OPERATE);
            r.size = (width, 60);
            r.settle();
            judged_by(&r, |_| {});
            r.key('w');
            r.settle();
            let line = format!("[x] Google · {}", says.join(" · "));
            let shown = r.draw();
            assert!(
                bare(&shown).contains(&bare(&line)),
                "{code} {width}:\n{shown}"
            );
        }
    }
}
