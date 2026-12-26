//! What a screen that shows no folders says of a suite that was left out and of a design in
//! folders (DESIGN.md §25.3, §27.1).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{Locale, hide_folders};
use rig::*;
use serde_json::{Value, json};

fn still(name: &str, locale: Locale) -> Value {
    let mut data = scenario(name);
    data["script"] = json!([]);
    data["snapshot"]["modes"]["locale"] = json!(locale);
    data
}

fn page(data: &Value, width: u16) -> String {
    let mut r = Rig::home(data);
    r.size = (width, 60);
    r.settle();
    r.draw_goal();
    r.settle();
    r.draw()
}

fn words(shown: &str) -> String {
    shown.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn the_preparation_says_why_a_suite_was_left_out() {
    let lines = [
        (
            "prepare.detail.suite_left_out",
            "path",
            "worker",
            [
                "[작업자] worker의 테스트를 불러오지 못해 이번 검사에서 뺐어요.",
                "The tests of [Worker] worker could not be loaded",
            ],
        ),
        (
            "prepare.detail.suite_no_tool",
            "tool",
            "go",
            [
                "go 도구가 없어 이번 검사에서 뺐어요.",
                "go is not installed",
            ],
        ),
        (
            "prepare.detail.suite_no_lockfile",
            "file",
            "api/uv.lock",
            [
                "잠금 파일([작업자] api/uv.lock)이 없어 이번 검사에서 뺐어요.",
                "The lockfile [Worker] api/uv.lock is missing",
            ],
        ),
    ];
    for (key, name, value, says) in lines {
        for (locale, text) in [Locale::Ko, Locale::En].into_iter().zip(says) {
            let mut data = still("s2_suites_after_reconnect", locale);
            let mut detail = json!({"key": key, "args": {}, "text_args": {}});
            if name == "tool" {
                detail["args"][name] = json!(value);
            } else {
                detail["text_args"][name] =
                    json!({"text": value, "origin": "worker", "tainted": true, "truncated": false});
            }
            data["snapshot"]["phase0"][0]["prepare"]["skipped_detail"] = detail;
            for width in [80, 160] {
                let shown = page(&data, width);
                assert!(words(&shown).contains(text), "{width}\n{shown}");
            }
        }
    }
}

/// `trim_for_older` puts the suites into the items, the only place an older screen draws.
#[test]
fn an_older_screen_reads_the_suites_left_out_in_the_briefing() {
    for (locale, text) in [
        (Locale::Ko, "[작업자] worker · go · 검사 못 돌림"),
        (Locale::En, "[Worker] worker · go · Did not run"),
    ] {
        let mut data = still("s5_requirements", locale);
        let briefing = &mut data["queries"]["briefing"];
        assert!(orch_contract::trim_for_older("briefing", briefing));
        for width in [80, 160] {
            let shown = page(&data, width);
            assert!(words(&shown).contains(text), "{width}\n{shown}");
        }
    }
}

/// The engine withholds the design, so there is nothing on the page that could be confirmed.
#[test]
fn a_design_in_folders_cannot_be_confirmed_on_a_screen_that_shows_none() {
    for (locale, text) in [
        (Locale::Ko, "지원하지 않는 프로토콜 버전입니다."),
        (Locale::En, "This protocol version is unsupported."),
    ] {
        let mut data = still("s1_web", locale);
        let session = scenario("s1_web")["script"][0]["event"]["session"].take();
        data["snapshot"]["phase0"][0] = session;
        let mut row = scenario("s4_proof_failed")["script"][1]["event"]["item"].take();
        row["item_id"] = json!("phase0_waiting:G1");
        row["kind"] = json!("phase0_waiting");
        row["title"] = json!({"key": "todo.phase0_waiting.title", "args": {}, "text_args": {}});
        row["actions"] = json!([]);
        row["proof"] = json!(null);
        data["snapshot"]["todo"]["decide_now"] = json!([row]);
        assert!(hide_folders("snapshot", &mut data["snapshot"]));
        for width in [80, 160] {
            let mut r = Rig::home(&data);
            r.size = (width, 40);
            r.settle();
            let shown = r.draw();
            assert!(shown.contains(text), "{width}\n{shown}");
            r.draw_goal();
            for code in [KeyCode::Enter, KeyCode::Char('e'), KeyCode::Char('k')] {
                r.press(code);
                r.settle();
            }
            assert!(r.none_sent(), "{width}\n{}", r.draw());
        }
    }
}
