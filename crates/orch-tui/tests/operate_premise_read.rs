//! A new plan takes the place of a held card only once the person had all of the row on the
//! screen, the warning that it asks for less included (DESIGN.md §25.5, §26.4).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::ActionKind;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::json;

#[test]
fn a_new_plan_is_accepted_only_after_all_of_its_row_was_shown() {
    for locale in ["ko", "en"] {
        for size in [(48, 15), (80, 24), (110, 60)] {
            let mut data = scenario("s4_premise_amendment_weaken");
            data["snapshot"]["modes"]["locale"] = json!(locale);
            let mut r = Rig::start(&data, 901.0, OPERATE);
            r.size = size;
            if r.screen.open_goal().is_none() {
                r.key('g');
            }
            r.settle();
            r.settle();
            let mut seen = String::new();
            for _ in 0..12 {
                if !r.none_sent() {
                    break;
                }
                seen += &r.draw();
                r.enter();
                r.settle();
            }
            // The screen is busy before the engine has the request.
            r.idle();
            assert_eq!(r.kinds(), [ActionKind::HoldAcceptReplan], "{seen}");
            let l = if locale == "ko" {
                orch_contract::Locale::Ko
            } else {
                orch_contract::Locale::En
            };
            let bare = |s: &str| -> String {
                s.chars()
                    .filter(|c| !c.is_whitespace() && *c != '│')
                    .collect()
            };
            for part in [T::Weakens, T::Replan] {
                assert!(
                    bare(&seen).contains(&bare(part.text(l))),
                    "{size:?} {part:?} not shown before it was sent:\n{seen}"
                );
            }
        }
    }
}
