//! What the home says while orch waits without a question for the person (DESIGN.md §25.5, §26.4).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::Locale;
use rig::*;
use serde_json::{Value, json};

fn running(locale: Locale) -> Value {
    let mut data = scenario("home_card_stages");
    data["script"] = json!([]);
    data["snapshot"]["modes"]["locale"] = json!(locale);
    data
}

fn home(data: &Value, width: u16) -> Rig {
    let mut r = Rig::home(data);
    r.size = (width, 40);
    r.settle();
    r
}

/// The row of the failed proof is gone by then, so the goal says what came of the answer.
#[test]
fn a_repair_that_is_being_planned_is_said_on_its_goal() {
    let says = [
        (Locale::Ko, "구동 증거 실패 · 고칠 방법을 계획하는 중"),
        (Locale::En, "Run evidence failed · Planning the fix"),
    ];
    for (locale, text) in says {
        for width in [80, 100, 160] {
            let mut data = running(locale);
            let stage = json!({"key": "stage.repair_planning", "args": {}, "text_args": {}});
            data["snapshot"]["goals"][0]["stage"] = stage;
            let mut r = home(&data, width);
            // As for every step of a goal, a narrow home has no room for it beside the title.
            if width >= 160 {
                let shown = r.draw();
                assert!(shown.contains(text), "{width}\n{shown}");
            }
            let page = r.draw_goal();
            assert!(page.contains(text), "{width}\n{page}");
        }
    }
}

/// It has no question to answer: the row is there to be read, and Enter asks the engine nothing.
#[test]
fn a_running_goal_that_waits_for_an_account_has_a_row_without_an_action() {
    let key = "todo.phase0_waiting.no_route.title";
    let says = [
        (Locale::Ko, "쓸 수 있는 AI가 없어 기다리는 중"),
        (Locale::En, "Waiting for an available AI"),
    ];
    for (locale, text) in says {
        for width in [80, 100, 160] {
            let mut data = running(locale);
            let mut row = scenario("s4_proof_failed")["script"][1]["event"]["item"].take();
            row["item_id"] = json!("phase0_waiting:G1");
            row["kind"] = json!("phase0_waiting");
            row["target"] = json!({"kind": "G", "id": "G1"});
            row["title"] = json!({"key": key, "args": {}, "text_args": {}});
            row["actions"] = json!([]);
            row["proof"] = json!(null);
            data["snapshot"]["todo"]["decide_now"] = json!([row]);
            let mut r = home(&data, width);
            let shown = r.draw();
            assert!(shown.contains(text), "{width}\n{shown}");
            r.enter();
            r.settle();
            assert!(r.none_sent(), "{width}\n{}", r.draw());
        }
    }
}
