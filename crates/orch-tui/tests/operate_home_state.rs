//! What the operating home says about goals, limits and rows it has no key for, and how it
//! closes (DESIGN.md §26.7). The rows come from the snapshot, never from a guess.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use orch_contract::{Snapshot, TodoKind};
use orch_mock::MockEngine;
use orch_tui::{i18n::ScreenText as T, maedeup::Maedeup};
use ratatui::{Terminal, backend::TestBackend};
use rig::*;
use serde_json::{Value, json};

const ONLY_TO_LOOK_AT: &str = "볼 수만 있";

fn text(home: &Maedeup) -> String {
    let mut terminal = Terminal::new(TestBackend::new(140, 60)).unwrap();
    let frame = terminal.draw(|f| f.render_widget(home, f.area())).unwrap();
    // A wide character leaves an empty cell behind it.
    let cells = frame.buffer.content().iter().map(|c| c.symbol());
    cells
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("")
}

/// The read-only home of a snapshot, and its page of resources and limits.
fn pages(snapshot: &Value) -> (String, String) {
    let snapshot: Snapshot = serde_json::from_value(snapshot.clone()).unwrap();
    let mut home = Maedeup::from_snapshot(Some(&snapshot));
    let mut show = |key| {
        let _ = home.key(KeyEvent::new(key, KeyModifiers::NONE));
        text(&home)
    };
    (show(KeyCode::Enter), show(KeyCode::Char('t')))
}

#[test]
fn every_goal_shows_its_stage_and_what_holds_it() {
    let mut data = scenario("s5_web");
    let goal = data["snapshot"]["goals"][0].clone();
    let mut goals = Vec::new();
    for (i, (phase, _)) in STAGES.iter().enumerate() {
        let mut g = goal.clone();
        g["goal_id"] = json!(format!("G{}", 100 + i));
        g["phase"] = json!(phase);
        g["interrupted"] = json!(*phase == "running");
        goals.push(g);
    }
    data["snapshot"]["goals"] = json!(goals);
    data["snapshot"]["todo"] = json!({"decide_now": [], "fyi": []});
    data["snapshot"]["cards"] = json!([]);
    data["snapshot"]["phase0"] = json!([]);
    let (_, all) = pages(&data["snapshot"]);
    for (i, (phase, word)) in STAGES.iter().enumerate() {
        let at = all
            .find(&format!("G{}", 100 + i))
            .unwrap_or_else(|| panic!("{phase} is missing"));
        let row = &all[at..];
        let end = row[4..].find("G1").map_or(row.len(), |n| n + 4);
        assert!(row[..end].contains(word), "{phase}: {}", &row[..end]);
        assert_eq!(row[..end].contains("중단됨"), *phase == "running");
        assert!(!row[..end].contains("반영대기"));
    }
}

const STAGES: [(&str, &str); 13] = [
    ("intake", "준비"),
    ("questioning", "질문중"),
    ("blueprint", "설계안"),
    ("preparing", "환경준비"),
    ("prep_failed", "준비실패"),
    ("planning", "계획중"),
    ("launching", "시작전"),
    ("running", "실행중"),
    ("briefing", "완료브리핑"),
    ("landed", "반영됨"),
    ("done", "완료"),
    ("seed_only", "기반만완료"),
    ("cancelled", "취소됨"),
];

#[test]
fn a_goal_that_waits_to_land_says_so() {
    let mut mock = MockEngine::load("s5_landing_branch").unwrap();
    for _ in 0..200 {
        let snapshot = mock.state();
        let todo = &snapshot.todo;
        let mut rows = todo.decide_now.iter().chain(&todo.fyi);
        let waits = rows.any(|i| i.kind == TodoKind::LandingPending);
        let mut data = serde_json::to_value(snapshot).unwrap();
        // Another goal, which does not wait.
        let mut other = data["goals"][0].clone();
        other["goal_id"] = json!("G900");
        data["goals"].as_array_mut().unwrap().push(other);
        let (home, all) = pages(&data);
        assert_eq!(home.contains("반영대기"), waits);
        // The row of `todo` itself is on this page too, so look at the goal's line.
        assert_eq!(all.matches("·반영대기·카드").count(), usize::from(waits));
        if waits {
            return;
        }
        mock.advance(1.0).unwrap();
    }
    panic!("no landing row");
}

#[test]
fn a_limit_is_shown_as_it_was_reported_or_as_unknown() {
    let mut data = scenario("home_running");
    let at = data["snapshot"]["at"].as_f64().unwrap();
    let row = |account: &str, used: Value, knowledge: &str, resets: Value, seen: Value| {
        json!({"account": account, "vendor": "anthropic", "used_pct": used, "window": "5h",
            "resets_at": resets, "source": "passive", "knowledge": knowledge,
            "observed_at": seen, "concurrency_cap": null})
    };
    data["snapshot"]["limits"] = json!([
        row(
            "one",
            json!(62.4),
            "exact",
            json!(at + 7500.0),
            json!(at - 300.0)
        ),
        row(
            "two",
            json!(70.0),
            "lower_bound",
            json!(at - 1.0),
            json!(at - 90_000.0)
        ),
        row("three", Value::Null, "unknown", Value::Null, Value::Null),
    ]);
    let (_, all) = pages(&data["snapshot"]);
    for shown in [
        "Claude(one)5시간·사용62%·2시간5분뒤초기화·5분전확인",
        "Claude(two)5시간·사용70%이상·초기화시각지남·1일1시간전확인",
        "Claude(three)5시간·사용량모름·초기화시각모름·확인한적없음",
    ] {
        assert!(all.contains(shown), "{shown}\n{all}");
    }
    data["snapshot"]["limits"] = json!([]);
    assert!(
        pages(&data["snapshot"])
            .1
            .contains("엔진이알려준한도가없습니다")
    );
}

#[test]
fn a_row_without_a_key_is_not_called_a_decision() {
    let mut data = scenario("home_running");
    // Only rows that no page can answer: a package request and a hold that offer no action.
    let rows = data["snapshot"]["todo"]["decide_now"]
        .as_array_mut()
        .unwrap();
    rows.retain(|row| row["kind"] == "package_request" || row["target"]["id"] == "C00014");
    assert_eq!(rows.len(), 2);
    rows.iter_mut().for_each(|row| row["actions"] = json!([]));
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.enter();
    let snapshot = r.mock.lock().unwrap().state().clone();
    r.screen.home_mut().refresh(Some(&snapshot));
    let operating = r.draw();
    assert!(operating.contains(ONLY_TO_LOOK_AT), "{operating}");
    let head = operating.replace(' ', "");
    assert!(head.contains("볼수만있는항목2건"), "{operating}");
    assert!(!operating.contains("당신 차례") && !operating.contains("기다리고 있어요"));
    // The read-only home has no keys to judge by and stays as it was.
    let (reading, _) = pages(&data["snapshot"]);
    assert!(reading.contains("당신차례") && !reading.contains("볼수만있"));
}

#[test]
fn q_asks_once_while_work_waits_and_sends_nothing() {
    let quit = |r: &mut Rig| {
        let key = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        r.screen.handle(Event::Key(key), r.now)
    };
    let asks = |r: &mut Rig| !quit(r) && r.draw().contains(ko(T::ExitTitle)) && r.none_sent();
    let mut r = Rig::load("s0_three_questions", 5.0);
    assert!(r.screen.open_goal().is_some());
    assert!(asks(&mut r));

    let mut r = Rig::load("home_running", 0.0);
    r.press(KeyCode::Esc);
    assert!(asks(&mut r));

    // In an input line it is a letter.
    let mut r = Rig::load("s0_empty_folder", 0.0);
    r.key('/');
    assert!(!quit(&mut r) && r.draw().contains('q'));
}

#[test]
fn without_permission_no_goal_is_said_to_wait_for_an_answer() {
    let waits = [
        T::WaitQuestions,
        T::WaitBlueprint,
        T::WaitFailure,
        T::WaitLaunch,
        T::WaitDecision,
        T::WaitFinish,
    ];
    // The last one has no stage here: whether a page shows it depends on screen 4.
    for (name, seconds, why, stage) in [
        (
            "s0_three_questions",
            5.0,
            Some(T::WaitQuestions),
            Some(T::Questions),
        ),
        ("s1_web", 7.0, Some(T::WaitBlueprint), Some(T::Blueprint)),
        ("home_running", 0.0, None, None),
    ] {
        let mut opened = Vec::new();
        for level in [OPERATE, STOP_ONLY, READ_ONLY] {
            let mut r = Rig::start(&scenario(name), seconds, level);
            opened.push(r.screen.open_goal().map(str::to_owned));
            while r.screen.open_goal().is_some() {
                // On the questions Esc goes back to the sentence and `g` to the home.
                r.press(match why {
                    Some(T::WaitQuestions) => KeyCode::Char('g'),
                    _ => KeyCode::Esc,
                });
            }
            let home = r.draw();
            let line = &home[home.rfind(ko(T::StopKey)).unwrap()..];
            if level == OPERATE {
                assert!(why.is_none_or(|w| line.contains(ko(w))), "{name}: {line}");
            } else {
                for w in waits {
                    assert!(!line.contains(ko(w)), "{name}: {line}");
                }
                assert!(stage.is_none_or(|s| line.contains(ko(s))), "{name}: {line}");
            }
        }
        assert_eq!(opened[0], opened[1]);
        assert_eq!(opened[0], opened[2]);
        assert!(why.is_none() || opened[0].is_some());
    }
}

/// What the person can do about it comes before what orch does, so that a small home that cuts
/// the end of the line still names the key.
#[test]
fn a_wait_for_memory_names_the_setting_that_can_start_it_sooner() {
    for (locale, key) in [("ko", "(홈에서 o)"), ("en", "(home: o)")] {
        for width in [80, 100, 160] {
            let mut data = scenario("home_card_stages");
            data["script"] = json!([]);
            data["snapshot"]["modes"]["locale"] = json!(locale);
            data["snapshot"]["places"][0]["blocked_reason"] =
                json!({"key": "place.blocked.memory_growth", "args": {}, "text_args": {}});
            let mut r = Rig::home(&data);
            r.size = (width, 40);
            r.settle();
            let shown = r.draw();
            assert!(shown.contains(key), "{locale} {width}\n{shown}");
        }
    }
}
