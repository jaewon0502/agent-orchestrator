//! Briefing projection and validation from schema 4 (`briefings` table, DESIGN.md §25.6,
//! §26.6, §27.10).
//!
//! Every briefing exposed on the wire (`Snapshot.unread_briefings`, `GoalRow.briefing_id`,
//! `todo.fyi` `briefing_unread:<id>`, `morning`/`away` banners, and `ux_query("briefing" |
//! "briefings")`) passes through [`decode_raw_briefing`] so row-level JSON or contract
//! corruption is isolated without masking SQLite errors, and snapshot totals / goal links
//! remain accurate even when more than [`MAX_CACHED_BRIEFINGS`] rows exist.

use std::collections::{BTreeMap, HashSet};

use orch_contract::ids::{Kind, parse_canonical_id, parse_id};
use orch_contract::{
    Banner, Briefing, BriefingScope, LessonCandidate, MessageKey, MessageRef, ProofBundle,
    TextOrigin,
};
use orch_store::{Connection, StoreError, v4};

/// Upper bound on briefings kept in the in-memory `ux_query("briefings")` list cache.
pub const MAX_CACHED_BRIEFINGS: usize = 512;

/// Default page size when `ux_query("briefings")` omits `limit`.
pub const DEFAULT_BRIEFINGS_LIMIT: usize = 20;

/// One validated unread briefing row, preserving creation time for `todo.fyi`.
#[derive(Clone, Debug, PartialEq)]
pub struct UnreadBriefingEntry {
    pub briefing: Briefing,
    pub created_at: f64,
}

/// Full briefing data needed to build one [`orch_contract::Snapshot`], independent of the
/// [`MAX_CACHED_BRIEFINGS`] list-cache cap.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SnapshotBriefings {
    pub unread: Vec<UnreadBriefingEntry>,
    pub latest_goal_briefings: BTreeMap<String, String>,
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.chars().any(char::is_control)
}

fn valid_lessons(items: &[LessonCandidate]) -> bool {
    let mut ids = HashSet::new();
    items.iter().all(|item| {
        let state_ok = matches!(item.state.as_str(), "suggested" | "accepted" | "dismissed");
        let source_ok = match item.source.as_str() {
            "setup" => item.occurrences == 0,
            "recurrence" => true,
            _ => false,
        };
        state_ok
            && item.occurrences >= 0
            && source_ok
            && parse_canonical_id(&item.lesson_id, Some(Kind::Lesson))
                .ok()
                .is_some_and(|(_, n)| ids.insert(n))
    })
}

fn valid_proof_bundle(bundle: &ProofBundle) -> bool {
    let mut seen = HashSet::new();
    valid_id(&bundle.bundle_id)
        && parse_id(&bundle.goal_id, Some(Kind::Goal)).is_ok()
        && bundle
            .card_id
            .as_ref()
            .is_none_or(|id| parse_id(id, Some(Kind::Card)).is_ok())
        && valid_id(&bundle.sha)
        && bundle.artifacts.iter().all(|a| {
            valid_id(&a.artifact_id)
                && seen.insert(&a.artifact_id)
                && a.sha == bundle.sha
                && matches!(a.status.as_str(), "pass" | "fail" | "skipped")
                && a.excerpt.as_ref().is_none_or(|excerpt| {
                    excerpt.origin == TextOrigin::Worker
                        && excerpt.tainted
                        && excerpt.text.len() <= 4096
                })
        })
}

fn validate_briefing_fields(
    briefing: Briefing,
    id: &str,
    scope: &str,
    goal_id: Option<&str>,
    period_from: f64,
    period_to: f64,
) -> Option<Briefing> {
    if briefing.briefing_id != id
        || briefing.scope.as_str() != scope
        || briefing.goal_id.as_deref() != goal_id
        || briefing.period_from != period_from
        || briefing.period_to != period_to
    {
        return None;
    }
    if !briefing.period_from.is_finite()
        || !briefing.period_to.is_finite()
        || briefing.period_from > briefing.period_to
    {
        return None;
    }
    // DESIGN.md schema: `away` and `morning` briefings have NULL `goal_id`.
    if matches!(briefing.scope, BriefingScope::Away | BriefingScope::Morning)
        && briefing.goal_id.is_some()
    {
        return None;
    }
    if briefing
        .goal_id
        .as_deref()
        .is_some_and(|gid| parse_canonical_id(gid, Some(Kind::Goal)).is_err())
    {
        return None;
    }
    if briefing
        .undo_merge_id
        .as_deref()
        .is_some_and(|mid| parse_canonical_id(mid, Some(Kind::Merge)).is_err())
    {
        return None;
    }
    if briefing.scope != BriefingScope::GoalDone && briefing.trusted_base.is_some() {
        return None;
    }
    if !valid_lessons(&briefing.lessons) {
        return None;
    }
    if let Some(bundle) = &briefing.proof
        && (!valid_proof_bundle(bundle)
            || bundle.card_id.is_some()
            || briefing
                .goal_id
                .as_deref()
                .is_some_and(|gid| gid != bundle.goal_id))
    {
        return None;
    }
    Some(briefing)
}

/// Decode and validate a raw `briefings` row, isolating malformed JSON syntax or contract
/// mismatches per row.
#[must_use]
pub fn decode_raw_briefing(row: &v4::RawBriefingRow) -> Option<Briefing> {
    parse_canonical_id(&row.id, Some(Kind::Briefing)).ok()?;
    let briefing: Briefing = serde_json::from_str(&row.payload_json).ok()?;
    validate_briefing_fields(
        briefing,
        &row.id,
        &row.scope,
        row.goal_id.as_deref(),
        row.period_from,
        row.period_to,
    )
}

/// Decode and validate a parsed [`v4::BriefingRow`].
#[must_use]
pub fn decode_briefing(row: &v4::BriefingRow) -> Option<Briefing> {
    parse_canonical_id(&row.id, Some(Kind::Briefing)).ok()?;
    let briefing: Briefing = serde_json::from_value(row.payload.clone()).ok()?;
    validate_briefing_fields(
        briefing,
        &row.id,
        &row.scope,
        row.goal_id.as_deref(),
        row.period_from,
        row.period_to,
    )
}

/// Load up to [`MAX_CACHED_BRIEFINGS`] valid recent briefings newest-first from schema 4,
/// skipping corrupt rows without failing the query, together with the highest published
/// `rowid` for bounded read-only point-lookup fallback.
///
/// # Errors
/// Propagates SQLite database errors.
pub fn load_recent_briefings(conn: &Connection) -> Result<(Vec<Briefing>, i64), StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok((Vec::new(), 0));
    }
    let max_rowid = v4::max_briefing_rowid(conn)?;
    let mut recent = Vec::new();
    v4::visit_raw_briefings(conn, |raw| {
        if let Some(briefing) = decode_raw_briefing(&raw) {
            recent.push(briefing);
        }
        recent.len() < MAX_CACHED_BRIEFINGS
    })?;
    Ok((recent, max_rowid))
}

/// Load all unread valid briefings and the latest valid `goal_done` briefing id per goal
/// from schema 4, independent of [`MAX_CACHED_BRIEFINGS`].
///
/// # Errors
/// Propagates SQLite database errors.
pub fn load_snapshot_briefings(conn: &Connection) -> Result<SnapshotBriefings, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(SnapshotBriefings::default());
    }
    let mut unread = Vec::new();
    for raw in v4::list_raw_unread_briefings(conn)? {
        let created_at = raw.created_at;
        if let Some(briefing) = decode_raw_briefing(&raw) {
            unread.push(UnreadBriefingEntry {
                briefing,
                created_at,
            });
        }
    }
    let mut latest_goal_briefings = BTreeMap::new();
    for raw in v4::list_raw_goal_done_briefings(conn)? {
        if let Some(briefing) = decode_raw_briefing(&raw)
            && let Some(goal_id) = briefing.goal_id
        {
            latest_goal_briefings
                .entry(goal_id)
                .or_insert(briefing.briefing_id);
        }
    }
    Ok(SnapshotBriefings {
        unread,
        latest_goal_briefings,
    })
}

/// Number of unread valid briefings.
#[must_use]
pub fn unread_count(unread: &[UnreadBriefingEntry]) -> i64 {
    i64::try_from(unread.len()).unwrap_or(i64::MAX)
}

/// Active `morning` / `away` banners for unread briefings, newest-first.
#[must_use]
pub fn unread_banners(unread: &[UnreadBriefingEntry]) -> Vec<Banner> {
    let mut banners = Vec::new();
    for entry in unread {
        let (kind, key) = match entry.briefing.scope {
            BriefingScope::Morning => ("morning", MessageKey::BriefBannerMorning),
            BriefingScope::Away => ("away", MessageKey::BriefBannerAway),
            _ => continue,
        };
        banners.push(Banner {
            banner_id: format!("{kind}:{}", entry.briefing.briefing_id),
            kind: kind.to_owned(),
            message: MessageRef {
                key,
                args: BTreeMap::new(),
                text_args: BTreeMap::new(),
            },
            expires_at: None,
        });
    }
    banners
}
