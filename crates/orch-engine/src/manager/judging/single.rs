//! Who can judge the work of one model (§8.4), and the person's word that one model may write
//! and judge a goal when no other one is left (§23.1, §34 question 2).

use std::collections::BTreeSet;

use orch_contract::RunMode;
use orch_store::read::StopRow;
use orch_store::routes::Unavailable;
use orch_store::{Connection, StoreError, v4};

use crate::manager::engine::{offering_available, stopped};
use crate::manager::logins::waits_for_login;
use crate::router::{Diversity, Offering, least_diversity};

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
    let gone = switched_off(conn)?;
    let mut left = verifiers
        .iter()
        .filter(|v| {
            !gone.contains(&v.id)
                && !stopped(stops, "offering", &v.id)
                && !stopped(stops, "vendor", &v.model_vendor)
        })
        .peekable();
    if builds.is_empty() || left.peek().is_none() || left.any(other) {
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
