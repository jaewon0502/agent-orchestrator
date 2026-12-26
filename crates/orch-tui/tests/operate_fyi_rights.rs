//! A note can be read where its key may not be used.
#[path = "support/operate.rs"]
mod rig;

use orch_contract::Locale;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::json;

#[test]
fn a_note_is_read_where_its_key_may_not_be_used() {
    for l in [Locale::Ko, Locale::En] {
        for level in [STOP_ONLY, READ_ONLY] {
            let mut data = scenario("home_notices");
            data["snapshot"]["modes"]["locale"] = json!(if l == Locale::Ko { "ko" } else { "en" });
            let mut r = Rig::home_at(&data, 0.0, level);
            r.size = (160, 50);
            // The route that went off by itself.
            r.key('4');
            r.settle();
            let shown = r.draw();
            let reads = format!("Enter {}", T::RowRead.text(l));
            assert!(shown.contains(&reads), "{shown}");
            // The hint above the rows says the same (§26.11).
            assert!(shown.contains(T::CueNote.text(l)), "{shown}");
            let starts = T::CueStarts.text(l).split('{').next().unwrap();
            assert!(!shown.contains(starts), "{shown}");
            r.enter();
            r.idle();
            assert_eq!(r.screen.notice(), None);
            let shown = r.draw();
            assert!(
                shown.contains(&format!("◆ {} 4/5", T::Fyi.text(l))),
                "{shown}"
            );
            assert!(r.none_sent());
        }
    }
}
