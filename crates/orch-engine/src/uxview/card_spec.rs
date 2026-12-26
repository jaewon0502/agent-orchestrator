//! The query `card_spec` (DESIGN.md §27.10 `CardSpecView`): cards as the text a person edits.
//! `launch_replace_cards` and `hold_edit_card` take the text back with the hash it had.

use orch_contract::CardSpecView;
use orch_store::{Connection, StoreError, read, v4};
use serde_json::Value;

use crate::manager::codec::spec_to_value;
use crate::phase0::session;

/// The cards of the plan on screen 3, also of one that broke a rule. `None` when there is none.
pub(crate) fn plan(conn: &Connection, goal_id: &str) -> Result<Option<CardSpecView>, StoreError> {
    let goal = v4::get_goal_v4_meta(conn, goal_id)?;
    if !goal.is_some_and(|g| matches!(g.phase.as_str(), "planning" | "launching")) {
        return Ok(None);
    }
    let specs = session::load_plan_specs(conn, goal_id)?;
    Ok(specs.map(|specs| {
        let cards = Value::Array(specs.iter().map(spec_to_value).collect());
        view(goal_id, None, &cards)
    }))
}

/// One card as it is stored.
pub(crate) fn card(conn: &Connection, card_id: &str) -> Result<Option<CardSpecView>, StoreError> {
    let card = read::get_card(conn, card_id)?;
    Ok(card.map(|c| view(&c.goal_id, Some(c.id.clone()), &c.spec)))
}

fn view(goal_id: &str, card_id: Option<String>, cards: &Value) -> CardSpecView {
    let cards_json = format!("{cards:#}\n");
    CardSpecView {
        goal_id: goal_id.to_owned(),
        card_id,
        hash: crate::hex::sha256(&cards_json),
        cards_json,
    }
}
