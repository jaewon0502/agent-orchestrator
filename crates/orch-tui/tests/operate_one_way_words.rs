//! The name of each kind of hard-to-undo change, and the summary of a hold that says one thing
//! once (DESIGN.md §25.5, §25.6 U57).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{Locale, OneWayKind};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

fn name(kind: OneWayKind) -> T {
    match kind {
        OneWayKind::DbMigration => T::OneWayDb,
        OneWayKind::PublicApi => T::OneWayApi,
        OneWayKind::DependencyMajor => T::OneWayDependency,
        OneWayKind::DataFormat => T::OneWayFormat,
        OneWayKind::AuthPermission => T::OneWayAccess,
        OneWayKind::DestructiveData => T::OneWayDestroys,
        OneWayKind::License => T::OneWayLicense,
        OneWayKind::CiRelease => T::OneWayRelease,
        other => panic!("no name for {other:?}"),
    }
}

/// One change of every kind, all for the same reason, so that only the name tells them apart.
fn flags() -> Value {
    let flag = &scenario("s4_one_way_review")["script"][0]["event"]["item"]["one_way"][0];
    let of = |kind: &OneWayKind| {
        let mut flag = flag.clone();
        flag["kind"] = json!(kind);
        flag
    };
    OneWayKind::ALL.iter().map(of).collect()
}

/// Put them wherever the engine names such changes.
fn fill(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let has = |key: &str| map.contains_key(key);
            if has("review_rounds")
                || has("skeleton")
                || has("briefing_id") && has("one_way")
                || map.get("kind") == Some(&json!("one_way_review"))
            {
                map.insert("one_way".into(), flags());
            }
            map.values_mut().for_each(fill);
        }
        Value::Array(items) => items.iter_mut().for_each(fill),
        _ => {}
    }
}

fn page(scenario_name: &str, seconds: f64, locale: Locale) -> Rig {
    let mut data = scenario(scenario_name);
    fill(&mut data);
    data["snapshot"]["modes"]["locale"] = json!(locale);
    let mut r = Rig::start(&data, seconds, OPERATE);
    r.size = (110, 120);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r
}

#[test]
fn every_page_names_the_kind_before_the_reason() {
    for (scenario, seconds) in [
        ("s4_one_way_review", 26.0),
        ("s1_web", 60.0),
        ("s3_plan_facts", 60.0),
        ("s5_requirements", 35.0),
    ] {
        for (locale, why) in [
            (Locale::Ko, "데이터베이스 구조가"),
            (Locale::En, "A database migration can"),
        ] {
            let mut r = page(scenario, seconds, locale);
            r.until_shown(why);
            let shown = r.draw();
            for kind in OneWayKind::ALL {
                let line = format!("  {} · {why}", name(kind).text(locale));
                assert!(shown.contains(&line), "{scenario}: no {line:?}\n{shown}");
            }
        }
    }
}

#[test]
fn the_summary_of_a_pause_names_them_too() {
    let mut data = scenario("brief_away");
    fill(&mut data);
    let mut r = Rig::home_at(&data, 1.0, OPERATE);
    r.size = (110, 120);
    r.settle();
    r.key('b');
    r.until_shown(ko(T::SummaryAway));
    r.settle();
    r.enter();
    r.until_shown(ko(T::OneWayChanges));
    let shown = r.draw();
    for kind in OneWayKind::ALL {
        assert!(
            shown.contains(&format!("  {} · ", ko(name(kind)))),
            "{shown}"
        );
    }
}

/// Open the diagnosis of the change that a person put aside, with this summary.
fn diagnosis(summary: Option<Value>) -> String {
    let mut data = scenario("s4_one_way_review");
    if let Some(summary) = summary {
        data["queries"]["diagnosis"]["summary"] = summary;
    }
    let mut r = Rig::start(&data, 26.0, OPERATE);
    r.size = (110, 80);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r.press(KeyCode::Down);
    r.settle();
    r.key('x');
    r.idle();
    r.until_shown(ko(T::HeldOneWay));
    let picked = |r: &mut Rig| {
        let shown = r.draw();
        let mut lines = shown.lines();
        lines.any(|l| l.contains('▸') && l.contains("C00017"))
    };
    while !picked(&mut r) {
        r.press(KeyCode::Down);
        r.settle();
    }
    r.key('d');
    r.until_shown(ko(T::Tries));
    r.draw()
}

#[test]
fn a_summary_says_the_same_thing_once() {
    let waiting = "되돌리기 어려운 변경 · 병합 승인 대기 중";
    let shown = diagnosis(None);
    assert_eq!(shown.matches(waiting).count(), 1, "{shown}");
    assert!(shown.contains(&format!("1. {waiting}")), "{shown}");
    assert!(shown.contains("2. 바뀐 파일 1개"), "{shown}");
    assert!(!shown.contains("3. "), "{shown}");

    // All three can be the same, and one that comes back later stays.
    let given = &scenario("s4_one_way_review")["queries"]["diagnosis"]["summary"];
    let (hold, size) = (&given[0], &given[2]);
    let shown = diagnosis(Some(json!([hold, hold, hold])));
    assert_eq!(shown.matches(waiting).count(), 1, "{shown}");
    let shown = diagnosis(Some(json!([hold, size, hold])));
    for line in [
        format!("1. {waiting}"),
        "2. 바뀐 파일 1개".into(),
        format!("3. {waiting}"),
    ] {
        assert!(shown.contains(&line), "no {line}:\n{shown}");
    }
}
