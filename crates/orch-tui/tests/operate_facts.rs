//! What the home says about how this engine runs: the badges, the line of models, the page
//! behind `w`, and what a goal and a card add to it (DESIGN.md §26.1, §26.2, §26.12).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::Locale;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

fn still(name: &str) -> Value {
    let mut data = scenario(name);
    data["script"] = json!([]);
    data
}

#[test]
fn the_first_line_names_the_mode_the_judge_and_the_approval() {
    let diversities = [
        ("cross_vendor", T::JudgeCross),
        ("same_vendor_diff_model", T::JudgeSame),
        ("single_model", T::JudgeSingle),
        ("none", T::JudgeNone),
    ];
    for (value, text) in diversities {
        let mut data = still("home_running");
        data["snapshot"]["modes"]["judge_diversity"] = json!(value);
        let shown = Rig::home(&data).draw();
        let line = shown.lines().nth(1).unwrap();
        assert!(
            line.contains("포그라운드") && line.contains(ko(text)),
            "{shown}"
        );
        assert!(line.contains("중요한 것만 검토"), "{shown}");
    }
    let mut data = still("home_running");
    data["snapshot"]["modes"]["run_mode"] = json!("unattended");
    data["snapshot"]["modes"]["approval_default"] = json!("auto");
    let mut r = Rig::home(&data);
    r.size = (148, 45);
    let shown = r.draw();
    let line = shown.lines().nth(1).unwrap();
    assert!(line.contains("무인") && line.contains("Auto"), "{shown}");
    // The goal was started with another choice than the default of now.
    let goal = shown.lines().find(|l| l.contains("G3")).unwrap();
    assert!(goal.contains("중요한 것만 검토"), "{shown}");
}

#[test]
fn an_account_shows_how_well_its_usage_is_known() {
    let mut data = still("home_running");
    let now = data["snapshot"]["at"].as_f64().unwrap();
    // How much each account used, and how long ago that was seen.
    let row = |vendor: &str, seen: Option<(f64, f64)>| {
        let observations = seen.map(|(used, ago)| {
            json!({"account": vendor, "window": "weekly", "used_frac": used,
                "resets_at": now + 86400.0, "observed_at": now - ago, "source": "probe"})
        });
        json!({"account": vendor, "vendor": vendor, "unobserved_source": "probe",
            "concurrency_cap": 1, "observations": Vec::from_iter(observations)})
    };
    let week = ko(T::WindowWeek);
    let used = |text: T, name: &str, time: &str| {
        ko_with(
            text,
            &[
                ("name", name),
                ("window", week),
                ("n", "42"),
                ("time", time),
            ],
        )
    };
    for (accounts, texts) in [
        (
            json!([
                row("anthropic", Some((0.42, 180.0))),
                row("google", Some((0.42, 9000.0))),
            ]),
            [
                used(T::LimitExact, "Claude", "3분"),
                used(T::LimitAtLeast, "Gemini", "2시간 30분"),
            ],
        ),
        (
            json!([row("openai", None)]),
            [
                ko_with(T::LimitCareful, &[("name", "Codex"), ("n", "1")]),
                ko_with(T::ReserveUnknown, &[("n", "20")]),
            ],
        ),
    ] {
        data["quota"] = accounts;
        let mut r = Rig::home(&data);
        r.size = (180, 50);
        let shown = r.draw();
        let line = shown.lines().nth(1).unwrap();
        for text in texts {
            assert!(line.contains(&text), "{text}\n{shown}");
        }
    }
    let mut r = Rig::home(&data);
    // A narrow window gives up the accounts before the modes.
    r.size = (60, 30);
    let shown = r.draw();
    let line = shown.lines().nth(1).unwrap();
    assert!(
        line.contains(ko(T::JudgeCross)) && !line.contains("Codex"),
        "{shown}"
    );
}

#[test]
fn the_second_line_names_the_models_and_gives_up_the_rest_first() {
    let mut r = Rig::home(&still("home_single_judge"));
    r.size = (200, 50);
    let shown = r.draw();
    let line = shown.lines().nth(2).unwrap();
    for text in [
        ko(T::Makeup),
        ko(T::CommanderNotYet),
        "model-a×1",
        "model-a ✓",
        "58%/",
        ko(T::MakeupMore),
    ] {
        assert!(line.contains(text), "{text}\n{shown}");
    }
    r.size = (80, 40);
    let shown = r.draw();
    let line = shown.lines().nth(2).unwrap();
    assert!(
        line.contains("model-a×1") && !line.contains("58%/"),
        "{shown}"
    );

    let mut data = still("orch_mixed_models");
    let mut r = Rig::home(&data);
    r.size = (200, 50);
    let shown = r.draw();
    let line = shown.lines().nth(2).unwrap();
    for text in ["model-strong-a", "model-b×2 model-g×1", "model-strong-g"] {
        assert!(line.contains(text), "{text}\n{shown}");
    }
    // Only an answer that names its model proves it.
    assert!(!line.contains('✓'), "{shown}");

    for role in data["snapshot"]["orchestration"]["roles"]
        .as_array_mut()
        .unwrap()
    {
        role["models"][0]["confidence"] = json!("served_confirmed");
        role["models"][0]["served"] = json!(["model-x"]);
    }
    let mut r = Rig::home(&data);
    r.size = (200, 50);
    assert!(r.draw().lines().nth(2).unwrap().contains("model-x ✓"));
}

#[test]
fn an_engine_that_reports_no_routes_leaves_the_parts_out() {
    let mut data = still("home_running");
    data["snapshot"]["orchestration"]["roles"] = json!([]);
    data["snapshot"]["orchestration"]["workers_by_model"] = json!([]);
    let mut r = Rig::home(&data);
    let shown = r.draw();
    let line = shown.lines().nth(2).unwrap();
    // Work runs, so the line must not say that none does.
    assert!(
        line.contains(ko(T::Makeup)) && !line.contains(ko(T::MakeupIdle)),
        "{shown}"
    );
    r.key('w');
    assert!(r.draw().contains(ko(T::MakeupNoRoles)));
}

#[test]
fn w_shows_every_role_with_its_routes_and_what_it_passed_over() {
    let mut data = still("orch_mixed_models");
    let reason = json!({"key": "route.skip.login_needed", "args": {}, "text_args": {}});
    let build = &mut data["snapshot"]["orchestration"]["roles"][2];
    build["active"] = json!(["agy-build"]);
    build["models"] = json!([build["models"][1]]);
    build["models"][0]["mismatch"] = json!(true);
    build["skipped"] = json!([{"offering_id": "claude-build", "reason": reason}]);
    let mut r = Rig::home(&data);
    r.key('w');
    r.settle();
    let shown = r.draw();
    for text in [
        ko(T::MakeupWhat),
        ko(T::RolePlan),
        ko(T::RoleTest),
        ko(T::RoleVerify),
        "claude-build → agy-build",
        ko(T::ModelMismatch),
        ko(T::MakeupPick),
        ko(T::CommanderNotYet),
        "G3",
    ] {
        assert!(shown.contains(text), "{text}\n{shown}");
    }
    let skipped = shown
        .lines()
        .find(|l| l.contains(ko(T::MakeupSkipped)))
        .unwrap();
    assert!(skipped.contains("claude-build:"), "{shown}");
    r.press(KeyCode::Esc);
    assert!(!r.draw().contains(ko(T::MakeupWhat)) && r.none_sent());
}

#[test]
fn w_names_a_route_and_the_role_for_chores_in_words() {
    let data = still("orch_mixed_models").to_string();
    let data = data.replace("claude-build", "claude.claude_plan.default.high");
    let data = data.replace("agy-build", "agy.google_plan.default.high");
    let mut data: Value = serde_json::from_str(&data).unwrap();
    let reason = json!({"key": "route.skip.login_needed", "args": {}, "text_args": {}});
    let roles = data["snapshot"]["orchestration"]["roles"]
        .as_array_mut()
        .unwrap();
    let mut chore = roles[2].clone();
    chore["role"] = json!("chore");
    chore["skipped"] =
        json!([{"offering_id": "claude.anthropic_api.default.high", "reason": reason}]);
    roles.push(chore);
    let mut r = Rig::home(&data);
    r.size = (140, 80);
    r.key('w');
    r.settle();
    let shown = r.draw();
    let model = ko(T::RouteDefault);
    let build = format!("claude · {model} · high → agy · {model} · high");
    // Two of the routes for chores differ only in what pays for them.
    let chore = format!("claude · claude_plan · {model} · high → agy · {model} · high");
    let skipped = format!("claude · anthropic_api · {model} · high:");
    for text in [&*build, ko(T::FirstChore), &*chore, &*skipped] {
        assert!(shown.contains(text), "{text}\n{shown}");
    }
    assert!(!shown.contains(".high"), "{shown}");
}

#[test]
fn w_says_whether_more_workers_would_help_once_it_is_known() {
    let shown = |width: Value, stall: Value| {
        let mut data = still("orch_mixed_models");
        data["snapshot"]["orchestration"]["effective_width"] = width;
        data["snapshot"]["cards"][5]["stall"] = stall;
        let mut r = Rig::home(&data);
        r.key('w');
        r.settle();
        r.draw()
    };
    let limit = || json!({"class": "person", "reason": "worker_limit", "blocked_by": null});
    let line = |text: T, n: &str| ko_with(text, &[("now", "3"), ("n", n)]);
    // Only the number of workers the person set keeps a card from its start.
    let more = shown(json!(6.4), limit());
    assert!(more.contains(&line(T::MakeupWidthMore, "6")), "{more}");
    let full = shown(json!(3.9), limit());
    assert!(full.contains(&line(T::MakeupWidthFull, "3")), "{full}");
    // Nothing waits for a worker, so another one would do nothing.
    let room = shown(json!(6.4), json!(null));
    assert!(room.contains(&line(T::MakeupWidthRoom, "6")), "{room}");
    assert!(!room.contains("더 늘리면"), "{room}");
    let unknown = shown(json!(null), limit());
    assert!(!unknown.contains(ko(T::MakeupWidth)), "{unknown}");
}

/// The width is worked out from the time of the checks, the judging and the merge (§12).
#[test]
fn w_names_all_that_has_to_keep_up_with_the_workers() {
    for text in [T::MakeupWidthRoom, T::MakeupWidthMore, T::MakeupWidthFull] {
        for word in ["검사", "판정", "병합"] {
            assert!(ko(text).contains(word), "{word}: {}", ko(text));
        }
        let en = text.text(Locale::En);
        for word in ["checks", "judging", "merging"] {
            assert!(en.contains(word), "{word}: {en}");
        }
    }
}

/// Too many programs run and every account is used up: another worker could not start either.
#[test]
fn w_does_not_advise_more_workers_when_none_can_start() {
    let mut r = Rig::home(&still("home_notices"));
    r.key('w');
    r.settle();
    let shown = r.draw();
    let line = ko_with(T::MakeupWidthRoom, &[("now", "0"), ("n", "6")]);
    assert!(shown.contains(&line), "{shown}");
    assert!(!shown.contains("더 늘리면"), "{shown}");
}

#[test]
fn a_goal_shows_its_playbook_its_milestone_and_a_metric_that_is_not_isolated() {
    let mut r = Rig::home(&still("home_metric_isolation_weak"));
    r.size = (130, 50);
    let shown = r.draw();
    let goal = |id: &str| shown.lines().find(|l| l.contains(id)).unwrap();
    assert!(goal("G1").contains(ko(T::BadgeMetricOpen)), "{shown}");
    assert!(
        goal("G1").contains(ko(T::Hillclimb)) && goal("G1").contains("M1 1/3"),
        "{shown}"
    );
    // M1 is done, so the goal works on M2.
    assert!(
        goal("G3").contains(ko(T::Feature)) && goal("G3").contains("M2 0/2"),
        "{shown}"
    );
    assert_eq!(shown.matches(ko(T::BadgeMetricOpen)).count(), 1, "{shown}");
}

#[test]
fn a_card_shows_what_it_works_on_and_its_model_where_they_fit() {
    let mut data = still("home_running");
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    let card = cards.iter_mut().find(|c| c["state"] == "running").unwrap();
    let id = card["card_id"].as_str().unwrap().to_owned();
    card["activity"]["object"] = json!({"text": "src/\u{1b}[31mmap.ts", "origin": "worker",
        "tainted": true, "truncated": false});
    card["model"]["served"] = json!(["model-s"]);
    let mut r = Rig::home(&data);
    r.size = (170, 50);
    let shown = r.draw();
    let line = shown
        .lines()
        .find(|l| l.contains(&id) && l.contains("map.ts"))
        .unwrap();
    assert!(
        line.contains(" · model-s") && !line.contains('\u{1b}'),
        "{shown}"
    );
    r.size = (52, 30);
    let shown = r.draw();
    assert!(
        shown.contains(&id) && !shown.contains(" · model-s"),
        "{shown}"
    );
}

#[test]
fn the_chips_of_a_goal_leave_room_for_its_title() {
    let mut r = Rig::home(&still("brief_away"));
    r.size = (100, 34);
    let shown = r.draw();
    let line = shown.lines().find(|l| l.contains("리뷰 감정")).unwrap();
    assert!(line.contains(ko(T::Hillclimb)), "{shown}");
    // No part of a chip that does not fit.
    let part: String = ko(T::BadgeMetricOpen).chars().take(2).collect();
    assert!(!line.contains(&part), "{shown}");
}

#[test]
fn the_counts_of_a_milestone_and_of_its_goal_are_told_apart() {
    let mut r = Rig::home(&still("home_running"));
    r.size = (130, 50);
    let shown = r.draw();
    let values = [("step", "M1 1/9"), ("n", "1"), ("total", "12")];
    assert!(
        shown.contains(&ko_with(T::HomeProgress, &values)),
        "{shown}"
    );
}

#[test]
fn a_goal_keeps_the_first_words_of_its_title() {
    for language in ["ko", "en"] {
        let mut data = still("home_metric_isolation_weak");
        data["snapshot"]["modes"]["locale"] = json!(language);
        let mut r = Rig::home(&data);
        r.size = (80, 30);
        let shown = r.draw();
        for title in ["G1  리뷰 감정 분", "G2  대회 제", "G3  할 일 목록 "] {
            assert!(shown.contains(title), "{title}\n{shown}");
        }
        // What the goal waits for stays.
        let state = T::GoalLaunching.text(match language {
            "ko" => Locale::Ko,
            _ => Locale::En,
        });
        assert!(shown.contains(state), "{shown}");
    }
}
