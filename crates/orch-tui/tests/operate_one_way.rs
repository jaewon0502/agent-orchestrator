//! Changes that are hard to undo on the screens (DESIGN.md §25.2, §25.5, §25.6 U57): what the
//! design and the plan say of them, the row before the merge with its three keys, the hold and
//! its release, and who let a change in.
#[path = "support/operate.rs"]
mod rig;

use orch_contract::{ActionKind, ActionParams as P};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const ASKED: f64 = 26.0;

/// The page of the goal with its first row selected.
fn asked() -> Rig {
    let mut r = Rig::start(&scenario("s4_one_way_review"), ASKED, OPERATE);
    r.size = (110, 80);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.until_shown(ko(T::DecideNow));
    r.settle();
    r
}

#[test]
fn the_row_says_why_where_and_how_to_undo_and_enter_lets_the_change_in() {
    let mut r = asked();
    let shown = r.draw();
    for part in [
        "migrations/0004_add_due_date.sql",
        "데이터베이스 구조가 바뀌면",
        "필요하면 백업에서 복원",
        "그 열에 쌓인 마감일을 잃습니다",
        "병합 허락",
        "병합 보류",
    ] {
        assert!(shown.contains(part), "no {part}:\n{shown}");
    }
    assert!(!shown.contains(ko(T::Unsupported)), "{shown}");
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(r.kinds(), [ActionKind::OneWayApprove]);
    assert_eq!(
        sent[0].params,
        P::OneWayApprove {
            card_id: "C00016".into()
        }
    );
    assert_eq!(sent[0].item_id.as_deref(), Some("one_way_review:C00016"));
    assert_eq!(sent[0].expect.item_version, Some(1));
}

#[test]
fn d_shows_the_change_of_that_card_alone() {
    let mut r = asked();
    r.key('d');
    r.until_shown(ko(T::DiffTitle));
    r.until_shown("ALTER TABLE orders");
    assert!(r.none_sent());
}

/// The page with the second change put aside and the row of its hold selected.
fn put_aside() -> Rig {
    let mut r = asked();
    r.press(crossterm::event::KeyCode::Down);
    r.settle();
    r.key('x');
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::OneWayHold]);
    r.until_shown(ko(T::HeldOneWay));
    // The hold is below the change that still waits.
    while !r
        .draw()
        .lines()
        .any(|l| l.contains('▸') && l.contains("C00017"))
    {
        r.press(crossterm::event::KeyCode::Down);
        r.settle();
    }
    r
}

#[test]
fn d_on_the_hold_offers_another_way_than_merging_it() {
    let mut r = put_aside();
    r.key('d');
    r.until_shown("카드 건너뛰기");
    let page = r.draw();
    assert!(page.contains("@router.get(\"/orders\")"), "{page}");
    r.settle();
    r.key('1');
    r.until_shown(ko(T::AskHint));
    "keep the old path".chars().for_each(|c| r.key(c));
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(
        r.kinds(),
        [ActionKind::OneWayHold, ActionKind::HoldRetryHint]
    );
}

#[test]
fn x_holds_the_change_and_its_release_asks_first() {
    let mut r = put_aside();
    r.enter();
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    assert!(!r.draw().contains(ko(T::HumanOnly)));
    r.enter();
    r.idle();
    let kinds = [
        ActionKind::OneWayHold,
        ActionKind::OneWayApprove,
        ActionKind::Confirm,
    ];
    assert_eq!(r.kinds(), kinds);
}

/// The value with `one_way` of every plan and design as `flags`; `None` for no such key.
fn with_flags(value: &mut Value, flags: Option<&Value>) {
    match value {
        Value::Object(map) => {
            if map.contains_key("review_rounds") || map.contains_key("skeleton") {
                map.remove("one_way");
                if let Some(flags) = flags {
                    map.insert("one_way".into(), flags.clone());
                }
            }
            map.values_mut().for_each(|v| with_flags(v, flags));
        }
        Value::Array(items) => items.iter_mut().for_each(|v| with_flags(v, flags)),
        _ => {}
    }
}

#[test]
fn a_design_and_a_plan_name_them_and_say_nothing_when_the_engine_did_not_look() {
    let title = ko(T::OneWayChanges);
    let flags = scenario("s4_one_way_review")["script"][0]["event"]["item"]["one_way"].clone();
    for (name, seconds) in [("s1_web", 60.0), ("s3_plan_facts", 60.0)] {
        for (flags, named) in [
            (Some(&flags), true),
            (Some(&json!([])), false),
            (None, false),
        ] {
            let mut data = scenario(name);
            with_flags(&mut data, flags);
            let mut r = Rig::start(&data, seconds, OPERATE);
            r.size = (110, 120);
            r.settle();
            let page = r.draw();
            assert_eq!(page.contains(title), named, "{name}:\n{page}");
            let path = page.contains("migrations/0004_add_due_date.sql");
            assert_eq!(path, named, "{name}:\n{page}");
        }
    }
}

#[test]
fn the_briefing_says_who_let_a_change_in_only_when_it_is_known() {
    let said = ko(T::OneWayApproved).split('{').next().unwrap().trim();
    for known in [true, false] {
        let mut data = scenario("s5_requirements");
        let text = data.to_string();
        let old = r#""approval":{"at":1765399400.0,"by":"human"}"#;
        assert!(text.contains(old));
        if !known {
            let without = text.replace(&format!("{old},"), "");
            data = serde_json::from_str(&without.replace(&format!(",{old}"), "")).unwrap();
        }
        let mut r = Rig::start(&data, 35.0, OPERATE);
        r.size = (110, 120);
        if r.screen.open_goal().is_none() {
            r.key('g');
        }
        r.until_shown(ko(T::Results));
        r.settle();
        let page = r.draw();
        assert!(page.contains(ko(T::OneWayChanges)));
        assert_eq!(page.contains(said), known, "{page}");
    }
}

#[test]
fn a_change_put_aside_still_says_what_it_is_and_how_many_files_are_not_named() {
    let mut data = scenario("s4_one_way_review");
    let item = &mut data["script"][0]["event"]["item"];
    item["one_way"][0]["paths_left_out"] = json!(7);
    let flags = item["one_way"].clone();
    item["kind"] = json!("unhold");
    item["item_id"] = json!("unhold:C00016");
    item["title"] = json!({
        "key": "todo.unhold.one_way.title",
        "args": {"card": "C00016", "lineage_id": "L16"},
        "text_args": {"lineage": {
            "text": "due", "origin": "model", "tainted": true, "truncated": false
        }}
    });
    assert!(flags[0]["why"].is_object());
    let mut r = Rig::start(&data, ASKED, OPERATE);
    r.size = (110, 80);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.until_shown(ko(T::DecideNow));
    r.settle();
    let shown = r.draw();
    for part in [
        "migrations/0004_add_due_date.sql",
        " · … +7",
        "데이터베이스 구조가 바뀌면",
        "필요하면 백업에서 복원",
    ] {
        assert!(shown.contains(part), "no {part}:\n{shown}");
    }
}

#[test]
fn a_briefing_says_how_many_such_changes_it_does_not_name() {
    let mut data = scenario("s5_requirements");
    fn mark(value: &mut Value) {
        match value {
            Value::Object(map) => {
                if map.contains_key("briefing_id") && map.contains_key("one_way") {
                    map.insert("one_way_left_out".into(), json!(4));
                }
                map.values_mut().for_each(mark);
            }
            Value::Array(items) => items.iter_mut().for_each(mark),
            _ => {}
        }
    }
    mark(&mut data);
    let mut r = Rig::start(&data, 35.0, OPERATE);
    r.size = (110, 120);
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.until_shown(ko(T::Results));
    r.until_shown("  … +4");
}
