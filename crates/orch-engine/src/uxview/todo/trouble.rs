//! The rows of what keeps work from its routes (§26.4), one for each cause however many cards
//! wait for it.

use std::collections::BTreeMap;

use orch_contract::{
    ActionKind, ActionSpec, ChoiceOption, ConfirmNeed, Level, MessageKey, ParamSpec,
    PlainMessageRef, Scalar, TodoItem, TodoKind,
};
use orch_store::{Connection, StoreError};

use super::{action, item_id, message, row};
use crate::hold_actions::leak_disabled;
use crate::manager::logins::waits_for_login;

/// A configured route that is off, and since when.
struct Off {
    id: String,
    harness: String,
    reason: String,
    since: f64,
}

/// One that is off after a leak is left out: neither a login nor this row's keys turn it on.
fn routes_off(conn: &Connection) -> Result<Vec<Off>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, harness, COALESCE(disabled_reason, ''), updated_at FROM offerings \
         WHERE in_config = 1 AND disabled = 1 ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Off {
            id: r.get(0)?,
            harness: r.get(1)?,
            reason: r.get(2)?,
            since: r.get(3)?,
        })
    })?;
    let mut off = Vec::new();
    for route in rows {
        let route = route?;
        if !leak_disabled(conn, &route.id)? {
            off.push(route);
        }
    }
    Ok(off)
}

pub(in crate::uxview) fn rows(conn: &Connection) -> Result<Vec<TodoItem>, StoreError> {
    let off = routes_off(conn)?;
    let mut logins: BTreeMap<&str, f64> = BTreeMap::new();
    for o in off.iter().filter(|o| waits_for_login(&o.reason)) {
        let since = logins.entry(&o.harness).or_insert(o.since);
        *since = since.min(o.since);
    }
    Ok(logins
        .into_iter()
        .map(|(harness, since)| login_row(harness, since))
        .collect())
}

/// The person logs in with the CLI itself; the row's key asks it again (§6.3).
fn login_row(harness: &str, since: f64) -> TodoItem {
    let (kind, title) = if harness == "agy" {
        (TodoKind::AgyLogin, MessageKey::TodoAgyLoginTitle)
    } else {
        (
            TodoKind::CredentialMissing,
            MessageKey::TodoCredentialMissingTitle,
        )
    };
    row(
        item_id(kind, harness),
        kind,
        Level::High,
        None,
        message(title, &[], Vec::new()),
        since,
        vec![recheck(harness)],
    )
}

fn recheck(harness: &str) -> ActionSpec {
    let mut spec = action(
        ActionKind::CliRecheck,
        MessageKey::ActionCliRecheckLabel,
        ConfirmNeed::None,
    );
    spec.params = vec![choice(
        "harness",
        &[harness],
        MessageKey::ValueConnect,
        "harness",
    )];
    spec
}

/// The parameter `name`, one of `values`, each labelled by `label` with the value as `arg`.
fn choice(name: &str, values: &[&str], label: MessageKey, arg: &str) -> ParamSpec {
    ParamSpec {
        name: name.to_owned(),
        r#type: "choice".to_owned(),
        required: true,
        max_len: None,
        choices: values
            .iter()
            .map(|value| ChoiceOption {
                value: (*value).to_owned(),
                label: PlainMessageRef {
                    key: label,
                    args: BTreeMap::from([(arg.to_owned(), Scalar::Str((*value).to_owned()))]),
                },
            })
            .collect(),
    }
}
