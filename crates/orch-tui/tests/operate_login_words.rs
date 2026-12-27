//! The home row of an installation without a route (DESIGN.md §6.3, §23.1). The row has one line
//! for what to do, which a terminal cuts, so what every person has to do comes first in it.
#[path = "support/operate.rs"]
mod rig;

use orch_contract::Locale;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

/// The home with that row alone.
fn data(locale: &str) -> Value {
    let mut data = scenario("home_running");
    let mut row = data["snapshot"]["todo"]["decide_now"][0].clone();
    row["item_id"] = json!("credential_missing:all");
    row["kind"] = json!("credential_missing");
    row["target"] = Value::Null;
    row["title"] = json!({"key": "todo.credential_missing.title", "args": {}, "text_args": {}});
    row["actions"] = json!([]);
    data["snapshot"]["todo"] = json!({"decide_now": [row], "fyi": []});
    data["snapshot"]["modes"]["locale"] = json!(locale);
    data
}

#[test]
fn what_to_do_about_a_missing_route_is_not_cut_off() {
    for (code, locale, first) in [
        ("ko", Locale::Ko, "로그인한 뒤 orch를 다시 여세요."),
        ("en", Locale::En, "Log in, then open orch again."),
    ] {
        let text = T::NoRouteLogin.text(locale);
        for command in ["claude auth login", "orch login agy", "orch login codex"] {
            assert!(text.contains(command), "{text}");
        }
        let mut r = Rig::home(&data(code));
        for size in [(48, 30), (60, 30), (80, 24), (100, 30), (120, 40)] {
            r.size = size;
            let shown = r.draw();
            assert!(shown.contains(first), "{code} {size:?}\n{shown}");
        }
    }
}
