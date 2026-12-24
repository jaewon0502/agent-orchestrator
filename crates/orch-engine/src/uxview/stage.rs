//! The step a card is in while no worker is on it (DESIGN.md §26.2): what the manager does with
//! it now, or does next.

use orch_contract::{ActivityVerb, CardRow, CardState, MessageKey, MessageRef, Scalar};
use orch_store::read::{self, CardFilter};
use orch_store::{Connection, StoreError};

use super::settings::message;
use crate::manager::codec::card_from_row;
use crate::manager::rules::test_card_ids;

/// The verb and the stage of a card that is checked, judged or merged, or that waits for its
/// environment. None in every other state.
pub(super) fn step(
    conn: &Connection,
    card: &CardRow,
) -> Result<Option<(ActivityVerb, MessageRef)>, StoreError> {
    let (verb, key) = match card.state {
        CardState::Checking => (ActivityVerb::Checking, MessageKey::StageChecking),
        CardState::RedCheck => return red_check(conn, card).map(Some),
        CardState::Judging => (ActivityVerb::Judging, MessageKey::StageJudging),
        CardState::Queued => (ActivityVerb::Merging, MessageKey::StageQueued),
        CardState::Merging => (ActivityVerb::Merging, MessageKey::StageMerging),
        CardState::WaitingEnv => (ActivityVerb::WaitingEnv, MessageKey::StageWaitingEnv),
        _ => return Ok(None),
    };
    Ok(Some((verb, message(key, &[]))))
}

/// A card that passed its gates and waits for a person's word (§25.5).
pub(super) fn asked() -> (ActivityVerb, MessageRef) {
    let stage = message(MessageKey::OneWayWaiting, &[]);
    (ActivityVerb::Idle, stage)
}

/// How many new tests must fail without the work they are for (§30 X34).
fn red_check(conn: &Connection, card: &CardRow) -> Result<(ActivityVerb, MessageRef), StoreError> {
    let rows = read::list_cards(
        conn,
        CardFilter {
            goal_id: Some(&card.goal_id),
            ..CardFilter::default()
        },
    )?;
    let cards: Vec<_> = rows.iter().filter_map(|r| card_from_row(r).ok()).collect();
    let tests = cards
        .iter()
        .find(|c| c.id == card.card_id)
        .map_or(0, |c| test_card_ids(c, &cards).len());
    let stage = match i64::try_from(tests) {
        Ok(n) if n > 0 => message(MessageKey::StageRedCheck, &[("tests", Scalar::Int(n))]),
        _ => message(MessageKey::StageChecking, &[]),
    };
    Ok((ActivityVerb::Checking, stage))
}
