//! The decisions about several cards or a whole route at once (DESIGN.md §27.4 `covers`,
//! `offering_off`).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::{ActionKind, ActionParams as P};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::Value;

#[test]
fn enter_tries_every_card_that_the_same_failure_holds_again() {
    let mut r = Rig::load("hold_same_cause", 0.0);
    let shown = r.draw();
    assert!(!shown.contains(ko(T::Unsupported)), "{shown}");
    r.enter();
    r.idle();
    let sent = &r.sent()[0];
    let cards = ["C00014", "C00015", "C00019"].map(str::to_owned).to_vec();
    assert_eq!(sent.params, P::HoldRetryGroup { card_ids: cards });
    assert_eq!(sent.item_id.as_deref(), Some("unhold:C00014"));
    assert_eq!(sent.expect.item_version, Some(1));
    // Nothing runs before the person's own Enter on the question.
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::HoldRetryGroup, ActionKind::Confirm]);
}

#[test]
fn a_route_that_went_off_by_itself_is_turned_on_again_from_its_row() {
    let mut data = scenario("home_notices");
    let todo = &mut data["snapshot"]["todo"];
    todo["decide_now"] = Value::Array(Vec::new());
    let rows = todo["fyi"].as_array_mut().unwrap();
    rows.retain(|row| row["kind"] == "offering_off");
    let id = rows[0]["route_off"]["offering_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut r = Rig::home_at(&data, 0.0, OPERATE);
    r.settle();
    r.enter();
    r.idle();
    let sent = &r.sent()[0];
    assert_eq!(sent.params, P::OfferingEnable { offering_id: id });
    assert_eq!((&sent.item_id, &sent.target), (&None, &None));
}
