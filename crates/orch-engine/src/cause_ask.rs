//! What a person last asked about a held card (`hold_ask_ai`) and what came of it (DESIGN.md
//! §25.5, §27.14, §32.1): one `kv` row per card. The manager that finds an open question asks it
//! (`manager::planning::cause`), and only the screens read the answer.

use orch_contract::{CauseAsk, CauseAskState};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, read};
use serde_json::json;

const PREFIX: &str = "cause_ask:";

/// The last question about `card_id`.
pub(crate) fn load(conn: &Connection, card_id: &str) -> Result<Option<CauseAsk>, StoreError> {
    Ok(read::kv_get(conn, &format!("{PREFIX}{card_id}"))?
        .and_then(|ask| serde_json::from_value(ask).ok()))
}

pub(crate) fn save(
    conn: &mut Connection,
    card_id: &str,
    ask: &CauseAsk,
    now: f64,
) -> Result<(), StoreError> {
    orch_store::write(conn, |tx| {
        kv_set(tx, &format!("{PREFIX}{card_id}"), &json!(ask), now)
    })
}

/// Ask about `card_id`. A question that still waits for its answer is not asked twice.
pub(crate) fn ask(conn: &mut Connection, card_id: &str, now: f64) -> Result<(), StoreError> {
    if load(conn, card_id)?.is_some_and(|last| last.state == CauseAskState::Asked) {
        return Ok(());
    }
    let ask = CauseAsk {
        state: CauseAskState::Asked,
        asked_at: now,
        explain: None,
        failed: None,
    };
    save(conn, card_id, &ask, now)
}

/// The cards somebody asked about.
pub(crate) fn cards(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut stmt =
        conn.prepare("SELECT key FROM kv WHERE key GLOB ?1 || '*' ORDER BY updated_at, key")?;
    let ids = stmt.query_map([PREFIX], |r| {
        let key: String = r.get(0)?;
        Ok(key.trim_start_matches(PREFIX).to_owned())
    })?;
    Ok(ids.collect::<Result<_, _>>()?)
}

/// The hold the question was about is over: the next one gets its own.
pub(crate) fn forget(conn: &mut Connection, card_id: &str) -> Result<(), StoreError> {
    orch_store::write(conn, |tx| {
        tx.execute(
            "DELETE FROM kv WHERE key = ?1",
            [format!("{PREFIX}{card_id}")],
        )?;
        Ok(())
    })
}
