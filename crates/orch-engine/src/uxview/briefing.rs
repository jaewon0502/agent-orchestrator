//! Briefing projection and validation from schema 4 (`briefings` table, DESIGN.md §25.6,
//! §26.6, §27.10).
//!
//! Every briefing exposed on the wire (`Snapshot.unread_briefings`, `GoalRow.briefing_id`,
//! `todo.fyi` `briefing_unread:<id>`, `morning`/`away` banners, and `ux_query("briefing" |
//! "briefings")`) passes through [`decode_briefing`] so the snapshot, to-do board, banners,
//! and query cache stay consistent and never emit a record that violates the contract.

use std::collections::{BTreeMap, HashSet};

use orch_contract::ids::{Kind, parse_canonical_id, parse_id};
use orch_contract::{
    Banner, Briefing, BriefingScope, LessonCandidate, MessageKey, MessageRef, ProofBundle,
    TextOrigin,
};
use orch_store::{Connection, StoreError, v4};

/// Upper bound on briefings cached in memory and served by `ux_query("briefings")`.
pub const MAX_CACHED_BRIEFINGS: usize = 512;

/// Default page size when `ux_query("briefings")` omits `limit`.
pub const DEFAULT_BRIEFINGS_LIMIT: usize = 20;

/// One validated briefing row from `briefings`, preserving read state and timestamp for
/// snapshot projection.
#[derive(Clone, Debug, PartialEq)]
pub struct BriefingEntry {
    pub briefing: Briefing,
    pub unread: bool,
    pub created_at: f64,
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

/// Decode and validate a stored `briefings` row against both the contract invariants and
/// the row's indexed metadata columns (`id`, `scope`, `goal_id`).
#[must_use]
pub fn decode_briefing(row: &v4::BriefingRow) -> Option<Briefing> {
    parse_canonical_id(&row.id, Some(Kind::Briefing)).ok()?;
    let briefing: Briefing = serde_json::from_value(row.payload.clone()).ok()?;
    if briefing.briefing_id != row.id
        || briefing.scope.as_str() != row.scope
        || briefing.goal_id != row.goal_id
        || briefing.period_from != row.period_from
        || briefing.period_to != row.period_to
    {
        return None;
    }
    if !briefing.period_from.is_finite()
        || !briefing.period_to.is_finite()
        || briefing.period_from > briefing.period_to
    {
        return None;
    }
    if briefing
        .goal_id
        .as_deref()
        .is_some_and(|id| parse_canonical_id(id, Some(Kind::Goal)).is_err())
    {
        return None;
    }
    if briefing
        .undo_merge_id
        .as_deref()
        .is_some_and(|id| parse_canonical_id(id, Some(Kind::Merge)).is_err())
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

/// Load valid briefings newest-first (`created_at DESC, id DESC`) from a schema 4 database.
/// Returns an empty list on schema 1–3 databases so legacy readers keep working unchanged.
///
/// # Errors
/// A database failure or malformed JSON text in `briefings.payload_json`.
pub fn load_briefings(conn: &Connection) -> Result<Vec<BriefingEntry>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    let rows = v4::list_briefings(conn, MAX_CACHED_BRIEFINGS)?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let unread = row.read_at.is_none();
        let created_at = row.created_at;
        if let Some(briefing) = decode_briefing(&row) {
            entries.push(BriefingEntry {
                briefing,
                unread,
                created_at,
            });
        }
    }
    Ok(entries)
}

/// Number of unread briefings among `entries`.
#[must_use]
pub fn unread_count(entries: &[BriefingEntry]) -> i64 {
    i64::try_from(entries.iter().filter(|e| e.unread).count()).unwrap_or(i64::MAX)
}

/// Map each goal id to its latest `goal_done` briefing id (`entries` is newest-first).
#[must_use]
pub fn latest_goal_briefings(entries: &[BriefingEntry]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for entry in entries {
        if entry.briefing.scope == BriefingScope::GoalDone
            && let Some(goal_id) = &entry.briefing.goal_id
        {
            out.entry(goal_id.clone())
                .or_insert_with(|| entry.briefing.briefing_id.clone());
        }
    }
    out
}

/// Active `morning` / `away` banners for unread briefings, newest-first.
#[must_use]
pub fn unread_banners(entries: &[BriefingEntry]) -> Vec<Banner> {
    let mut banners = Vec::new();
    for entry in entries {
        if !entry.unread {
            continue;
        }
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
