//! Who can judge the work of one model (§8.4), and the person's word that one model may write
//! and judge a goal when no other one is left (§23.1, §34 question 2).

use std::collections::BTreeSet;

use orch_contract::RunMode;
use orch_store::read::{self, StopRow};
use orch_store::routes::Unavailable;
use orch_store::{Connection, StoreError, v4};

use crate::manager::applied::Config;
use crate::manager::engine::{offering_available, stopped};
use crate::manager::logins::waits_for_login;
use crate::model::{Card, CardKind};
use crate::router::{Diversity, Offering, lacks_cross_verifier, least_diversity};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::manager) enum Judged {
    /// A judge of another model can take the work now.
    Other,
    /// The one model that is left can, because the person accepted that for the goal.
    Same,
    /// No judge can take it now: one waits for a limit or a login, or every one is off.
    Later,
    /// No other model is left, and the person has not accepted that.
    Ask,
}

impl Judged {
    /// Whether some judge can take the work now.
    pub(in crate::manager) fn possible(self) -> bool {
        matches!(self, Self::Other | Self::Same)
    }
}

/// Who judges work for `goal` by a model that goes by the names in `builds`.
pub(in crate::manager) fn judged(
    conn: &Connection,
    goal: &str,
    builds: &[(&str, &str)],
    verifiers: &[Offering],
    stops: &[StopRow],
    off: &Unavailable,
) -> Result<Judged, StoreError> {
    let other = |v: &Offering| {
        least_diversity(builds, (&v.model_vendor, &v.model))
            .is_some_and(|rank| rank != Diversity::SameModelFresh)
    };
    let usable = |v: &&Offering| offering_available(v, stops, off);
    if verifiers.iter().filter(usable).any(other) {
        return Ok(Judged::Other);
    }
    let left = left(conn, verifiers, stops)?;
    if builds.is_empty() || left.is_empty() || left.iter().any(other) {
        return Ok(Judged::Later);
    }
    if !accepted(conn, goal)? {
        return Ok(Judged::Ask);
    }
    Ok(if verifiers.iter().any(|v| usable(&v)) {
        Judged::Same
    } else {
        Judged::Later
    })
}

/// Those of `routes` that nobody took away. One that waits for a limit or a login is left.
pub(in crate::manager) fn left(
    conn: &Connection,
    routes: &[Offering],
    stops: &[StopRow],
) -> Result<Vec<Offering>, StoreError> {
    let gone = switched_off(conn)?;
    let on = |o: &&Offering| {
        !gone.contains(&o.id)
            && !stopped(stops, "offering", &o.id)
            && !stopped(stops, "vendor", &o.model_vendor)
    };
    Ok(routes.iter().filter(on).cloned().collect())
}

/// Take the workers off a test or chore card whose work no other model could judge by the models
/// chosen for its goal, while it has one whose work can be. Such a card starts without asking for
/// a judge, which a build does.
pub(in crate::manager) fn keep_judged(
    conn: &Connection,
    card: &Card,
    config: &mut Config,
) -> Result<(), StoreError> {
    if config.chosen.models().is_none()
        || !matches!(card.spec.kind, CardKind::Test | CardKind::Chore)
        || accepted(conn, &card.goal_id)?
    {
        return Ok(());
    }
    let stops = read::active_stops(conn)?;
    let judges = left(conn, &config.verifiers, &stops)?;
    let judged = |o: &Offering| !lacks_cross_verifier(o, &judges);
    if left(conn, &config.workers, &stops)?.iter().any(judged) {
        config.workers.retain(judged);
    }
    Ok(())
}

/// The routes that a person or a fault took away. A missing login has its own row and comes
/// back by itself, as a spent limit does.
fn switched_off(conn: &Connection) -> Result<BTreeSet<String>, StoreError> {
    let sql = "SELECT id, COALESCE(disabled_reason, '') FROM offerings WHERE disabled = 1";
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut gone = BTreeSet::new();
    for row in rows {
        let (id, reason) = row?;
        if !waits_for_login(&reason) {
            gone.insert(id);
        }
    }
    Ok(gone)
}

/// Whether the one model may judge this goal now: the person accepted it, and somebody is
/// there. An unattended run never lets a model judge its own work.
pub(in crate::manager) fn accepted(conn: &Connection, goal: &str) -> Result<bool, StoreError> {
    Ok(v4::single_judges(conn)?.contains_key(goal)
        && crate::manager::apply::applied_policy(conn)
            .is_none_or(|policy| policy.run.mode == RunMode::Foreground))
}
