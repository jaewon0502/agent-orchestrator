//! The rows of what keeps work from its routes (§26.4), one for each cause however many cards
//! wait for it.

use std::collections::BTreeMap;

use orch_contract::ids::Kind;
use orch_contract::{
    ActionKind, ActionSpec, ChoiceOption, ConfirmNeed, Level, MessageKey, ParamSpec,
    PlainMessageRef, Scalar, TargetRef, TodoItem, TodoKind,
};
use orch_store::{Connection, StoreError, read};

use super::{action, item_id, message, row};
use crate::hold_actions::{DRIFT_REASON, leak_disabled};
use crate::manager::logins::waits_for_login;
use crate::manager::stall;
use crate::router::{Offering, lacks_cross_verifier, same_model};

/// A configured route that is off, and since when.
struct Off {
    id: String,
    harness: String,
    reason: String,
    since: f64,
    /// Off after a leak: neither a login nor a key of these rows turns it on.
    leaked: bool,
}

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
            leaked: false,
        })
    })?;
    let mut off = Vec::new();
    for route in rows {
        let mut route = route?;
        route.leaked = leak_disabled(conn, &route.id)?;
        off.push(route);
    }
    Ok(off)
}

pub(in crate::uxview) fn rows(conn: &Connection) -> Result<Vec<TodoItem>, StoreError> {
    let off = routes_off(conn)?;
    let mut logins: BTreeMap<&str, f64> = BTreeMap::new();
    let mut stopped: BTreeMap<&str, (f64, Vec<&str>)> = BTreeMap::new();
    for o in off.iter().filter(|o| !o.leaked) {
        if waits_for_login(&o.reason) {
            let since = logins.entry(&o.harness).or_insert(o.since);
            *since = since.min(o.since);
        } else if o.reason.starts_with(DRIFT_REASON) {
            let (since, routes) = stopped.entry(&o.harness).or_insert((o.since, Vec::new()));
            *since = since.min(o.since);
            routes.push(&o.id);
        }
    }
    let logins = logins
        .into_iter()
        .map(|(harness, since)| login_row(harness, since));
    let stopped = stopped
        .into_iter()
        .map(|(harness, (since, routes))| stopped_row(harness, since, &routes));
    let baselines = stall::unusable_baselines(conn)?;
    let baselines = baselines.iter().map(|(repo, since)| {
        row(
            item_id(TodoKind::BaselineBlocked, repo),
            TodoKind::BaselineBlocked,
            Level::High,
            TargetRef::new(Kind::Repo, repo).ok(),
            message(MessageKey::TodoBaselineBlockedTitle, &[], Vec::new()),
            *since,
            Vec::new(),
        )
    });
    Ok(logins
        .chain(stopped)
        .chain(judge_row(conn, &off)?)
        .chain(baselines)
        .collect())
}

/// Some build has no judge of another model left (§8.4 decision 3), because a person stopped
/// or switched it off or a fault did. A limit, a rest and a missing login pass by themselves
/// or have their own row.
fn judge_row(conn: &Connection, off: &[Off]) -> Result<Option<TodoItem>, StoreError> {
    let stops = read::active_stops(conn)?;
    if off.is_empty() && stops.is_empty() {
        return Ok(None);
    }
    let gone_since = |o: &Offering| {
        let off = off
            .iter()
            .find(|r| r.id == o.id && !waits_for_login(&r.reason))
            .map(|r| r.since);
        off.or_else(|| {
            let stop = stops.iter().find(|s| match s.scope.as_str() {
                "offering" => s.target.as_deref() == Some(&o.id),
                "vendor" => s.target.as_deref() == Some(&o.model_vendor),
                _ => false,
            });
            stop.map(|s| s.created_at)
        })
    };
    let Some((workers, judges)) = stall::build_routes(conn) else {
        return Ok(None);
    };
    let (gone, left): (Vec<_>, Vec<_>) = judges.into_iter().partition(|v| gone_since(v).is_some());
    let alone: Vec<_> = workers
        .iter()
        .filter(|w| gone_since(w).is_none() && lacks_cross_verifier(w, &left))
        .collect();
    let wanted: Vec<_> = gone
        .iter()
        .filter(|v| alone.iter().any(|w| !same_model(&w.model, &v.model)))
        .collect();
    let Some(since) = wanted.iter().filter_map(|v| gone_since(v)).reduce(f64::max) else {
        return Ok(None);
    };
    let routes: Vec<&str> = off
        .iter()
        .filter(|r| !r.leaked && wanted.iter().any(|v| v.id == r.id))
        .map(|r| r.id.as_str())
        .collect();
    let mut actions = Vec::new();
    if !routes.is_empty() {
        actions.push(turn_on(&routes));
    }
    Ok(Some(row(
        item_id(TodoKind::NoCrossVerifier, "all"),
        TodoKind::NoCrossVerifier,
        Level::Warn,
        None,
        message(MessageKey::TodoNoCrossVerifierTitle, &[], Vec::new()),
        since,
        actions,
    )))
}

/// Nothing runs on this CLI since it did something unexpected (§5). Another version of it
/// brings its routes back; the person can turn one on before that.
fn stopped_row(harness: &str, since: f64, routes: &[&str]) -> TodoItem {
    row(
        item_id(TodoKind::CliStopped, harness),
        TodoKind::CliStopped,
        Level::High,
        None,
        message(MessageKey::TodoCliStoppedTitle, &[], Vec::new()),
        since,
        vec![turn_on(routes)],
    )
}

/// `Enter` opens the CLI's own login (§6.3); a person who logged in elsewhere has it asked again.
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
        vec![connect(harness), recheck(harness)],
    )
}

/// Log in, or store a value again, at the person's own terminal (§26.13).
pub(super) fn connect(harness: &str) -> ActionSpec {
    let mut spec = action(
        ActionKind::CredConnect,
        MessageKey::ActionCredConnectLabel,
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

fn recheck(harness: &str) -> ActionSpec {
    let mut spec = action(
        ActionKind::CliRecheck,
        MessageKey::ActionCliRecheckLabel,
        ConfirmNeed::None,
    );
    spec.key = "r".to_owned();
    spec.params = vec![choice(
        "harness",
        &[harness],
        MessageKey::ValueConnect,
        "harness",
    )];
    spec
}

fn turn_on(routes: &[&str]) -> ActionSpec {
    let mut spec = action(
        ActionKind::OfferingEnable,
        MessageKey::ActionOfferingEnableLabel,
        ConfirmNeed::Enter,
    );
    spec.params = vec![choice(
        "offering_id",
        routes,
        MessageKey::ValueOffering,
        "offering_id",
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
