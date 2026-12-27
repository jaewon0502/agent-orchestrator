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
    ActionKind, ActionSpec, Banner, BriefItem, BriefItemKind, BriefStats, Briefing, BriefingScope,
    CheckCounts, ChoiceOption, CommandSpec, LandingState, LandingStateKind, LandingTarget,
    LessonCandidate, MessageKey, MessageRef, Milestone, ParamSpec, PlainMessageRef, ProofBundle,
    Scalar, TargetRef, TextOrigin, TodoKind, VerifyShare,
};
use orch_store::{Connection, StoreError, read, v4};

use super::verify_share_actual;
use crate::gitops::Canonical;
use crate::manager::setup::CHECK_RESULT_MAX_AGE_S;
use crate::manager::undo::has_merged_revert;
use crate::phase0::proof::{ProofSelector, load_bundle};

mod facts;

/// Upper bound on briefings kept in the in-memory `ux_query("briefings")` list cache.
pub const MAX_CACHED_BRIEFINGS: usize = 512;

/// Default page size when `ux_query("briefings")` omits `limit`.
pub const DEFAULT_BRIEFINGS_LIMIT: usize = 20;

/// Default verification share target when no `[quality] verify_share_target` override is active
/// (DESIGN.md §26.12).
pub const DEFAULT_VERIFY_SHARE_TARGET: f64 = 0.7;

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
    let mut latest_goal_briefings: BTreeMap<String, String> = BTreeMap::new();
    for raw in v4::list_raw_goal_done_briefings(conn)? {
        // A valid row's payload names the goal its row does, so once a goal has its latest
        // valid briefing, its older rows cannot change the map: they are not decoded.
        if raw
            .goal_id
            .as_ref()
            .is_some_and(|goal_id| latest_goal_briefings.contains_key(goal_id))
        {
            continue;
        }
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

/// The banner of every unread briefing, newest-first.
#[must_use]
pub fn unread_banners(unread: &[UnreadBriefingEntry]) -> Vec<Banner> {
    let mut banners = Vec::new();
    for entry in unread {
        let (id, kind, key) = match entry.briefing.scope {
            BriefingScope::Morning => ("morning", "morning", MessageKey::BriefBannerMorning),
            BriefingScope::Away => ("away", "away", MessageKey::BriefBannerAway),
            BriefingScope::GoalDone => (
                "briefing",
                "briefing_ready",
                MessageKey::BriefBannerGoalDone,
            ),
            _ => continue,
        };
        let goal = entry.briefing.goal_id.iter();
        banners.push(Banner {
            banner_id: format!("{id}:{}", entry.briefing.briefing_id),
            kind: kind.to_owned(),
            message: MessageRef {
                key,
                args: goal
                    .map(|goal| ("goal_id".to_owned(), Scalar::Str(goal.clone())))
                    .collect(),
                text_args: BTreeMap::new(),
            },
            expires_at: None,
        });
    }
    banners
}

/// Validate and persist a [`Briefing`] into schema 4 `briefings` (`v4::insert_briefing`).
///
/// # Errors
/// Returns [`StoreError::Invalid`] on schema < 4, non-finite `now`, or contract-invalid fields,
/// or propagates SQLite errors.
pub fn save_briefing(
    conn: &mut Connection,
    briefing: &Briefing,
    now: f64,
) -> Result<(), StoreError> {
    if !now.is_finite() {
        return Err(StoreError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid("briefings require schema version 4"));
    }
    parse_canonical_id(&briefing.briefing_id, Some(Kind::Briefing))
        .map_err(|_| StoreError::Invalid("invalid briefing_id"))?;
    if validate_briefing_fields(
        briefing.clone(),
        &briefing.briefing_id,
        briefing.scope.as_str(),
        briefing.goal_id.as_deref(),
        briefing.period_from,
        briefing.period_to,
    )
    .is_none()
    {
        return Err(StoreError::Invalid("briefing failed contract validation"));
    }
    let payload = serde_json::to_value(briefing)
        .map_err(|_| StoreError::Invalid("failed to serialize briefing"))?;
    let row = v4::BriefingRow {
        id: briefing.briefing_id.clone(),
        scope: briefing.scope.as_str().to_owned(),
        goal_id: briefing.goal_id.clone(),
        period_from: briefing.period_from,
        period_to: briefing.period_to,
        payload,
        read_at: None,
        created_at: now,
    };
    orch_store::write(conn, |tx| v4::insert_briefing(tx, &row))
}

/// Generate and persist a Screen 5 `goal_done` [`Briefing`] for `goal_id`, capturing merged/held
/// counts, check passes, latest landed merge for undo, latest goal-level proof bundle, landing
/// state, verify share, and standard Screen 5 actions (`landing_apply`, `goal_followup`,
/// `undo_last_merge`, `undo_goal`). Moves the goal phase from `"running"` to `"briefing"`.
/// Without `git` the size of the change is not counted.
///
/// # Errors
/// Returns [`StoreError::Invalid`] on invalid `goal_id`, non-finite timestamps, or schema < 4,
/// or propagates SQLite errors.
pub fn generate_goal_done_briefing(
    conn: &mut Connection,
    git: Option<&Canonical>,
    goal_id: &str,
    verify_share_target: f64,
    now: f64,
) -> Result<Option<Briefing>, StoreError> {
    goal_done(conn, git, goal_id, verify_share_target, now, false)
}

/// [`generate_goal_done_briefing`] for a goal whose briefing keeps failing: a fact it only adds
/// and that cannot be read is left out. Without the list of hard-to-undo changes Auto does not
/// land the goal, as nobody would hear of them.
///
/// # Errors
/// As [`generate_goal_done_briefing`], for what no briefing goes without.
pub(crate) fn generate_plain_briefing(
    conn: &mut Connection,
    git: Option<&Canonical>,
    goal_id: &str,
    verify_share_target: f64,
    now: f64,
) -> Result<Option<Briefing>, StoreError> {
    goal_done(conn, git, goal_id, verify_share_target, now, true)
}

/// `fact`, or nothing where a `plain` briefing goes without it.
fn added<T: Default>(plain: bool, fact: Result<T, StoreError>) -> Result<T, StoreError> {
    match fact {
        Err(_) if plain => Ok(T::default()),
        fact => fact,
    }
}

fn goal_done(
    conn: &mut Connection,
    git: Option<&Canonical>,
    goal_id: &str,
    verify_share_target: f64,
    now: f64,
    plain: bool,
) -> Result<Option<Briefing>, StoreError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| StoreError::Invalid("invalid goal_id"))?;
    if !now.is_finite() || !verify_share_target.is_finite() {
        return Err(StoreError::Invalid("timestamps and targets must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid("briefings require schema version 4"));
    }
    let Some(goal) = read::get_goal(conn, goal_id)? else {
        return Ok(None);
    };
    let period_from = goal.created_at.min(now);
    let period_to = now;
    let cards = read::list_cards(
        conn,
        read::CardFilter {
            repo_id: Some(&goal.repo_id),
            goal_id: Some(goal_id),
            ..read::CardFilter::default()
        },
    )?;
    let cards_total = i64::try_from(cards.len()).unwrap_or(i64::MAX);
    let cards_done =
        i64::try_from(cards.iter().filter(|c| c.state == "merged").count()).unwrap_or(i64::MAX);
    let holds_new =
        i64::try_from(cards.iter().filter(|c| c.state == "held").count()).unwrap_or(i64::MAX);
    let (standing, undo_merge_id) = standing_merges(conn, goal_id)?;
    let merges = i64::try_from(standing).unwrap_or(i64::MAX);
    let ended = ended_checks(conn, Some(goal_id), 0.0, now)?;
    let kept = cards.iter().filter(|c| c.state != "cancelled").count();
    let kept = i64::try_from(kept).unwrap_or(i64::MAX);
    let check_counts = (!checks_forgotten(conn, goal_id, now)?).then(|| CheckCounts {
        passed: ended.passed,
        failed: ended.failed,
        flaky: ended.flaky,
        not_run: kept - ended.passed - ended.failed - ended.flaky,
    });
    // With every card skipped, proofs of what was there before say nothing about the result.
    let dropped = !cards.is_empty() && cards.iter().all(|c| c.state == "cancelled");
    let proof = load_bundle(conn, ProofSelector::Goal(goal_id, None))?
        .filter(|b| b.card_id.is_none() && !dropped);
    if proof.as_ref().is_some_and(bundle_has_required_failure) {
        return Ok(None);
    }
    let landing = derive_landing_state(conn, goal_id)?;
    let verify_share = compute_verify_share(conn, Some(goal_id), verify_share_target)?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let duration_s = (period_to - period_from).max(0.0).round() as u64;

    let actions = goal_done_actions(undo_merge_id.is_some(), standing > 0, &landing);
    let (models, limits) = added(
        plain,
        facts::work(conn, Some(goal_id), period_from, period_to),
    )?;
    let api_usd_est = added(
        plain,
        facts::paid(conn, Some(goal_id), period_from, period_to),
    )?;
    let outputs = added(plain, facts::outputs(conn, goal_id))?;
    let change = match git {
        Some(git) => added(plain, facts::change(conn, git, goal_id))?,
        None => None,
    };
    let trusted_base = added(plain, facts::trusted_base(conn, goal_id, change.as_ref()))?;
    let judge_notes = added(plain, facts::judge_notes(conn, goal_id))?;
    let amendments = added(plain, facts::amendments(conn, goal_id))?;
    let pairs = added(plain, facts::pairs(conn, goal_id))?;
    let one_way = facts::one_way(conn, Some(goal_id), period_from, period_to);
    let untold = one_way.is_err();
    let (one_way, one_way_left_out) = added(plain, one_way)?;

    let briefing = orch_store::write(conn, |tx| {
        let briefing_id = next_briefing_id(tx)?;
        let b = Briefing {
            briefing_id: briefing_id.clone(),
            scope: BriefingScope::GoalDone,
            goal_id: Some(goal_id.to_owned()),
            period_from,
            period_to,
            stats: BriefStats {
                cards_done,
                cards_total,
                checks_passed: ended.passed,
                merges,
                holds_new,
                duration_s,
                limits,
                api_usd_est,
                models,
                check_counts,
                change_size: change.map(|c| c.size),
                pairs,
            },
            outputs,
            landing: Some(landing),
            undo_merge_id,
            items: Vec::new(),
            actions,
            proof,
            trusted_base,
            amendments,
            one_way,
            one_way_left_out,
            suites_left_out: None,
            lessons: Vec::new(),
            idle_rules: Vec::new(),
            verify_share,
            requirements: None,
            judge_notes,
        };
        let payload = serde_json::to_value(&b)
            .map_err(|_| StoreError::Invalid("failed to serialize goal_done briefing"))?;
        v4::insert_briefing(
            tx,
            &v4::BriefingRow {
                id: briefing_id,
                scope: BriefingScope::GoalDone.as_str().to_owned(),
                goal_id: Some(goal_id.to_owned()),
                period_from,
                period_to,
                payload,
                read_at: None,
                created_at: now,
            },
        )?;
        if let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)?
            && meta.phase == "running"
        {
            v4::set_goal_phase(tx, goal_id, "briefing", now)?;
        }
        if untold {
            crate::manager::finish::leaves_landing(tx, goal_id)?;
        }
        Ok(b)
    })?;
    Ok(Some(briefing))
}

/// How many merges of the goal still stand (one that was undone since is no longer part of the
/// result), and the newest merge while it does: undoing the last merge never falls back to an
/// earlier one (U32).
fn standing_merges(
    conn: &Connection,
    goal_id: &str,
) -> Result<(usize, Option<String>), StoreError> {
    let landed = v4::list_landed_merges_for_undo(conn, goal_id)?;
    let mut standing = Vec::new();
    for merge_id in &landed {
        if !has_merged_revert(conn, merge_id)? {
            standing.push(merge_id);
        }
    }
    let newest = landed.first().filter(|m| standing.first() == Some(m));
    Ok((standing.len(), newest.cloned()))
}

/// Write the finish briefing of `goal_id` again after its landing changed: where the result is
/// now, and what can still be done with it.
pub(crate) fn refresh_landing(
    tx: &orch_store::Transaction<'_>,
    goal_id: &str,
) -> Result<(), StoreError> {
    let Some(id) = v4::latest_goal_briefing_id(tx, goal_id)? else {
        return Ok(());
    };
    let raw = v4::get_raw_briefing(tx, &id)?;
    let Some(mut briefing) = raw.as_ref().and_then(decode_raw_briefing) else {
        return Ok(());
    };
    let landing = derive_landing_state(tx, goal_id)?;
    let (standing, undo_merge_id) = standing_merges(tx, goal_id)?;
    briefing.actions = goal_done_actions(undo_merge_id.is_some(), standing > 0, &landing);
    briefing.undo_merge_id = undo_merge_id;
    briefing.landing = Some(landing);
    // A plain briefing is without them because they cannot be read.
    if let Ok(found) = facts::one_way(tx, Some(goal_id), briefing.period_from, briefing.period_to) {
        (briefing.one_way, briefing.one_way_left_out) = found;
    }
    let payload = serde_json::to_value(&briefing)
        .map_err(|_| StoreError::Invalid("failed to serialize goal_done briefing"))?;
    v4::set_briefing_payload(tx, &id, &payload)
}

/// Generate and persist the `away` [`Briefing`] of what happened since `since_at` (§26.6):
/// merges, holds, landings, M1 previews and what the M1 evidence found. Returns `Ok(None)` if
/// nothing noteworthy happened during `[since_at, now]`.
///
/// # Errors
/// Returns [`StoreError::Invalid`] on invalid timestamps or schema < 4, or propagates SQLite errors.
pub fn generate_away_briefing(
    conn: &mut Connection,
    since_at: f64,
    verify_share_target: f64,
    now: f64,
) -> Result<Option<Briefing>, StoreError> {
    generate_since(
        conn,
        BriefingScope::Away,
        since_at,
        verify_share_target,
        now,
    )
}

/// As [`generate_away_briefing`] after a longer time, with the goals left for today (§26.6).
///
/// # Errors
/// As [`generate_away_briefing`].
pub fn generate_morning_briefing(
    conn: &mut Connection,
    since_at: f64,
    verify_share_target: f64,
    now: f64,
) -> Result<Option<Briefing>, StoreError> {
    generate_since(
        conn,
        BriefingScope::Morning,
        since_at,
        verify_share_target,
        now,
    )
}

fn generate_since(
    conn: &mut Connection,
    scope: BriefingScope,
    since_at: f64,
    verify_share_target: f64,
    now: f64,
) -> Result<Option<Briefing>, StoreError> {
    if !since_at.is_finite()
        || !now.is_finite()
        || !verify_share_target.is_finite()
        || since_at > now
    {
        return Err(StoreError::Invalid("invalid away briefing window"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid("briefings require schema version 4"));
    }

    let cards = read::list_cards(conn, read::CardFilter::default())?;
    let cards_total = i64::try_from(cards.len()).unwrap_or(i64::MAX);
    let merges: i64 = conn.query_row(
        "SELECT COUNT(*) FROM merges \
         WHERE status = 'merged' AND revert_of IS NULL \
           AND COALESCE(merged_at, updated_at) >= ?1 AND COALESCE(merged_at, updated_at) <= ?2",
        (since_at, now),
        |r| r.get(0),
    )?;
    let cards_done = i64::try_from(
        cards
            .iter()
            .filter(|c| c.state == "merged" && c.updated_at >= since_at && c.updated_at <= now)
            .count(),
    )
    .unwrap_or(i64::MAX);
    let new_holds: Vec<&read::CardRow> = cards
        .iter()
        .filter(|c| c.state == "held" && c.updated_at >= since_at && c.updated_at <= now)
        .collect();
    let holds_new = i64::try_from(new_holds.len()).unwrap_or(i64::MAX);
    let checks_passed = ended_checks(conn, None, since_at, now)?.passed;

    let mut items = Vec::new();
    for card in &new_holds {
        let strikes: i64 = conn
            .query_row(
                "SELECT strikes FROM lineages WHERE id = ?1",
                [&card.lineage_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let mut args = BTreeMap::new();
        args.insert("strikes".to_owned(), Scalar::Int(strikes));
        if let Ok(target) = TargetRef::new(Kind::Card, &card.id) {
            items.push(BriefItem {
                kind: BriefItemKind::Todo(TodoKind::Unhold),
                target: Some(target),
                message: MessageRef {
                    key: MessageKey::BriefItemUnhold,
                    args,
                    text_args: BTreeMap::new(),
                },
            });
        }
    }

    items.extend(facts::landed(conn, since_at, now)?);
    let goals = read::list_goals(conn, None, Some(&["active"]))?;
    let mut featured_proof: Option<ProofBundle> = None;
    for goal in &goals {
        let m1 = load_bundle(conn, ProofSelector::Goal(&goal.id, Some(Milestone::M1)))?
            .filter(|m1| m1.created_at >= since_at && m1.created_at <= now);
        items.extend(m1.as_ref().and_then(facts::proof_found));
        if let Some(m1) = m1
            && m1.card_id.is_none()
            && !m1.artifacts.is_empty()
            && !bundle_has_required_failure(&m1)
            && let Ok(target) = TargetRef::new(Kind::Goal, &goal.id)
        {
            items.push(BriefItem {
                kind: BriefItemKind::Todo(TodoKind::M1Preview),
                target: Some(target),
                message: MessageRef {
                    key: MessageKey::BriefItemM1Preview,
                    args: BTreeMap::new(),
                    text_args: BTreeMap::new(),
                },
            });
            if featured_proof.is_none() {
                featured_proof = Some(m1);
            }
        }
    }

    if scope == BriefingScope::Morning {
        items.extend(facts::goals_left(&goals, &cards));
    }

    if merges == 0 && holds_new == 0 && items.is_empty() {
        return Ok(None);
    }

    let verify_share = compute_verify_share(conn, None, verify_share_target)?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let duration_s = (now - since_at).max(0.0).round() as u64;

    let (models, limits) = facts::work(conn, None, since_at, now)?;
    let api_usd_est = facts::paid(conn, None, since_at, now)?;
    let (one_way, one_way_left_out) = facts::one_way(conn, None, since_at, now)?;

    let briefing = orch_store::write(conn, |tx| {
        let briefing_id = next_briefing_id(tx)?;
        let b = Briefing {
            briefing_id: briefing_id.clone(),
            scope,
            goal_id: None,
            period_from: since_at,
            period_to: now,
            stats: BriefStats {
                cards_done,
                cards_total,
                checks_passed,
                merges,
                holds_new,
                duration_s,
                limits,
                api_usd_est,
                models,
                check_counts: None,
                change_size: None,
                pairs: None,
            },
            outputs: Vec::new(),
            landing: None,
            undo_merge_id: None,
            items,
            actions: Vec::new(),
            proof: featured_proof,
            trusted_base: None,
            amendments: Vec::new(),
            one_way,
            one_way_left_out,
            suites_left_out: None,
            lessons: Vec::new(),
            idle_rules: Vec::new(),
            verify_share,
            requirements: None,
            judge_notes: None,
        };
        let payload = serde_json::to_value(&b)
            .map_err(|_| StoreError::Invalid("failed to serialize the briefing"))?;
        v4::insert_briefing(
            tx,
            &v4::BriefingRow {
                id: briefing_id,
                scope: scope.as_str().to_owned(),
                goal_id: None,
                period_from: since_at,
                period_to: now,
                payload,
                read_at: None,
                created_at: now,
            },
        )?;
        Ok(b)
    })?;
    Ok(Some(briefing))
}

fn next_briefing_id(tx: &orch_store::Transaction<'_>) -> Result<String, StoreError> {
    let mut stmt = tx.prepare("SELECT id FROM briefings")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut max_num: u64 = 0;
    for row in rows {
        let id = row?;
        if let Ok((_, n)) = parse_id(&id, Some(Kind::Briefing)) {
            max_num = max_num.max(n);
        }
    }
    Ok(format!("B{}", max_num + 1))
}

/// How the last checks ended, a card once. One without a stored check is in none of them.
struct Ended {
    passed: i64,
    failed: i64,
    flaky: i64,
}

/// How the last check of each card, of `goal_id` or of every goal, from `since` to `now` ended.
/// Each try and each recheck before a merge stores a run of its own, and only the last one
/// counts (§27.10 `CheckCounts`). A cancelled card counts nowhere.
fn ended_checks(
    conn: &Connection,
    goal_id: Option<&str>,
    since: f64,
    now: f64,
) -> Result<Ended, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(outcome = 'pass'), 0), COALESCE(SUM(outcome = 'fail'), 0), \
             COALESCE(SUM(outcome = 'flaky'), 0) FROM ( \
             SELECT r.outcome, ROW_NUMBER() OVER ( \
                 PARTITION BY r.card_id ORDER BY r.checked_at DESC, r.id DESC) AS nth \
             FROM check_results r JOIN cards c ON c.id = r.card_id \
             WHERE (?1 IS NULL OR c.goal_id = ?1) AND c.state <> 'cancelled' \
               AND r.purpose IN ('attempt', 'recheck') \
               AND r.checked_at >= ?2 AND r.checked_at <= ?3) \
         WHERE nth = 1",
        (goal_id, since, now),
        |r| {
            Ok(Ended {
                passed: r.get(0)?,
                failed: r.get(1)?,
                flaky: r.get(2)?,
            })
        },
    )?)
}

/// Whether a kept card of `goal_id` has no stored check, but worked so long ago that one may
/// have been deleted since. Nobody can say then whether its checks ran.
fn checks_forgotten(conn: &Connection, goal_id: &str, now: f64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM cards c JOIN attempts a ON a.card_id = c.id \
             WHERE c.goal_id = ?1 AND c.state <> 'cancelled' AND a.ended_at < ?2 \
               AND NOT EXISTS (SELECT 1 FROM check_results r WHERE r.card_id = c.id \
                   AND r.purpose IN ('attempt', 'recheck')))",
        (goal_id, now - CHECK_RESULT_MAX_AGE_S),
        |r| r.get(0),
    )?)
}

fn derive_landing_state(conn: &Connection, goal_id: &str) -> Result<LandingState, StoreError> {
    let landings = v4::list_landings(conn, goal_id)?;
    let Some(last) = landings.last() else {
        return Ok(LandingState {
            target: LandingTarget::Branch,
            state: LandingStateKind::NotLanded,
            r#ref: None,
            sha_short: None,
            at: None,
        });
    };
    let target = match last.target.as_str() {
        "main" => LandingTarget::Main,
        "draft_pr" => LandingTarget::DraftPr,
        _ => LandingTarget::Branch,
    };
    let state = match last.state.as_str() {
        "landing" => LandingStateKind::Landing,
        "landed" => LandingStateKind::Landed,
        "failed" => LandingStateKind::Failed,
        "reverted" => LandingStateKind::Reverted,
        _ => LandingStateKind::NotLanded,
    };
    let sha_short = last
        .sha
        .as_deref()
        .map(|s| s.chars().take(7).collect::<String>())
        .filter(|s| !s.is_empty());
    Ok(LandingState {
        target,
        state,
        r#ref: (!last.branch.trim().is_empty()).then(|| last.branch.clone()),
        sha_short,
        at: last.updated_at.is_finite().then_some(last.updated_at),
    })
}

fn compute_verify_share(
    conn: &Connection,
    goal_id: Option<&str>,
    target: f64,
) -> Result<VerifyShare, StoreError> {
    let totals: Vec<(Option<String>, i64)> = match goal_id {
        Some(gid) => v4::ledger_tokens_by_role(conn, gid)?.into_iter().collect(),
        None => {
            let mut stmt = conn.prepare(
                "SELECT role_tag, COALESCE(SUM(tokens_in + tokens_out), 0) \
                 FROM ledger GROUP BY role_tag",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        }
    };
    let actual = verify_share_actual(totals.iter().map(|(role, n)| (role.as_deref(), *n)));
    Ok(VerifyShare { target, actual })
}

fn bundle_has_required_failure(bundle: &ProofBundle) -> bool {
    bundle
        .artifacts
        .iter()
        .any(|a| a.required && (a.status != "pass" || a.flaky))
}

fn plain_label(key: MessageKey) -> PlainMessageRef {
    PlainMessageRef {
        key,
        args: BTreeMap::new(),
    }
}

/// The command that moves the person's folder to the branch the result is on.
fn switch_to(branch: &str) -> ActionSpec {
    ActionSpec {
        action: None,
        query: None,
        copy: Some(CommandSpec {
            argv: ["git", "switch", branch].map(str::to_owned).to_vec(),
            cwd: ".".to_owned(),
            env: Vec::new(),
            timeout_s: 60,
            display: format!("git switch {branch}"),
        }),
        key: "c".to_owned(),
        label: plain_label(MessageKey::CopyGitSwitch),
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    }
}

fn goal_done_actions(
    can_undo_last: bool,
    can_undo_goal: bool,
    landing: &LandingState,
) -> Vec<ActionSpec> {
    let landed = landing.state == LandingStateKind::Landed;
    let mut actions = Vec::new();
    if landed
        && landing.target == LandingTarget::Branch
        && let Some(branch) = &landing.r#ref
    {
        actions.push(switch_to(branch));
    }
    if !landed {
        actions.push(ActionSpec {
            action: Some(ActionKind::LandingApply),
            query: None,
            copy: None,
            key: "2".to_owned(),
            label: plain_label(MessageKey::ActionLandingApplyLabel),
            human_only: false,
            needs_confirm: true,
            destructive: false,
            params: vec![ParamSpec {
                name: "target".to_owned(),
                r#type: "choice".to_owned(),
                required: true,
                max_len: None,
                choices: vec![
                    ChoiceOption {
                        value: "branch".to_owned(),
                        label: plain_label(MessageKey::ValueLandingBranch),
                    },
                    ChoiceOption {
                        value: "main".to_owned(),
                        label: plain_label(MessageKey::ValueLandingMain),
                    },
                ],
            }],
        });
    }
    actions.push(ActionSpec {
        action: Some(ActionKind::GoalFollowup),
        query: None,
        copy: None,
        key: "3".to_owned(),
        label: plain_label(MessageKey::ActionGoalFollowupLabel),
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    });
    if can_undo_last {
        actions.push(ActionSpec {
            action: Some(ActionKind::UndoLastMerge),
            query: None,
            copy: None,
            key: "4".to_owned(),
            label: plain_label(MessageKey::ActionUndoLastMergeLabel),
            human_only: false,
            needs_confirm: true,
            destructive: true,
            params: Vec::new(),
        });
    }
    if can_undo_goal {
        actions.push(ActionSpec {
            action: Some(ActionKind::UndoGoal),
            query: None,
            copy: None,
            key: "4".to_owned(),
            label: plain_label(MessageKey::ActionUndoGoalLabel),
            human_only: false,
            needs_confirm: true,
            destructive: true,
            params: Vec::new(),
        });
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_765_400_000.0;

    fn setup_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/src', '/tmp/can', 'main', ?1)",
                [NOW - 500.0],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G3",
                    repo_id: "R1",
                    prompt: "demo",
                    state: "active",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(NOW - 300.0),
                },
                NOW - 300.0,
            )?;
            v4::set_goal_phase(tx, "G3", "running", NOW - 300.0)?;
            orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 300.0)?;
            orch_store::work::insert_lineage(tx, "L2", "R1", &[], &[], NOW - 300.0)?;
            let spec = serde_json::json!({});
            orch_store::work::insert_cards(
                tx,
                &[
                    orch_store::work::NewCard {
                        id: "C00001",
                        goal_id: "G3",
                        repo_id: "R1",
                        lineage_id: "L1",
                        slug: "done-card",
                        kind: "build",
                        spec: &spec,
                        depends_on: &[],
                        state: "merged",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: None,
                        hold_kind: None,
                        created_at: Some(NOW - 200.0),
                    },
                    orch_store::work::NewCard {
                        id: "C00002",
                        goal_id: "G3",
                        repo_id: "R1",
                        lineage_id: "L2",
                        slug: "held-card",
                        kind: "build",
                        spec: &spec,
                        depends_on: &[],
                        state: "held",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: Some("three strikes"),
                        hold_kind: Some("strikes"),
                        created_at: Some(NOW - 100.0),
                    },
                ],
                NOW - 100.0,
            )?;
            tx.execute("UPDATE lineages SET strikes = 3 WHERE id = 'L2'", [])?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                 enqueued_at, updated_at, merged_at) \
                 VALUES ('M1', 'R1', 'C00001', 'merged', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', \
                 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', ?1, ?1, ?1)",
                [NOW - 50.0],
            )?;
            Ok(())
        })
        .unwrap();
        (dir, conn)
    }

    #[test]
    fn generates_and_persists_valid_goal_done_and_away_briefings() {
        let (_dir, mut conn) = setup_db();

        // 1. Goal-done briefing includes undo_merge_id, Screen 5 actions, and moves phase -> briefing.
        let done = generate_goal_done_briefing(&mut conn, None, "G3", 0.7, NOW)
            .unwrap()
            .expect("goal_done briefing");
        assert_eq!(done.briefing_id, "B1");
        assert_eq!(done.scope, BriefingScope::GoalDone);
        assert_eq!(done.goal_id.as_deref(), Some("G3"));
        assert_eq!(done.stats.cards_done, 1);
        assert_eq!(done.stats.cards_total, 2);
        assert_eq!(done.stats.merges, 1);
        assert_eq!(done.undo_merge_id.as_deref(), Some("M1"));
        assert_eq!(done.actions.len(), 4);
        assert_eq!(
            v4::get_goal_v4_meta(&conn, "G3").unwrap().unwrap().phase,
            "briefing"
        );

        // 2. Away briefing covers [NOW - 150, NOW] merges and new holds, emitting away banner.
        let away = generate_away_briefing(&mut conn, NOW - 150.0, 0.7, NOW + 1.0)
            .unwrap()
            .expect("away briefing");
        assert_eq!(away.briefing_id, "B2");
        assert_eq!(away.scope, BriefingScope::Away);
        assert!(away.goal_id.is_none());
        assert_eq!(away.stats.merges, 1);
        assert_eq!(away.stats.holds_new, 1);
        assert_eq!(away.items.len(), 1);
        assert_eq!(away.items[0].kind, BriefItemKind::Todo(TodoKind::Unhold));

        // 3. Both decode cleanly through load_snapshot_briefings and emit unread banner.
        let snap = load_snapshot_briefings(&conn).unwrap();
        assert_eq!(snap.unread.len(), 2);
        assert_eq!(
            snap.latest_goal_briefings.get("G3").map(String::as_str),
            Some("B1")
        );
        let banners = unread_banners(&snap.unread);
        let ids: Vec<_> = banners.iter().map(|b| b.banner_id.as_str()).collect();
        assert_eq!(ids, ["away:B2", "briefing:B1"]);
        assert_eq!(banners[1].message.key, MessageKey::BriefBannerGoalDone);
        assert_eq!(
            banners[1].message.args["goal_id"],
            Scalar::Str("G3".to_owned())
        );

        // 4. Empty away window produces None (no noisy empty briefings).
        assert!(
            generate_away_briefing(&mut conn, NOW + 10.0, 0.7, NOW + 20.0)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_card_counts_once_in_the_passed_checks_by_its_last_run() {
        let (_dir, mut conn) = setup_db();
        let check = |card: &str, purpose: &str, outcome: &str, at: f64| {
            conn.execute(
                "INSERT INTO check_results (repo_id, purpose, tree, config_key, outcome, card_id, \
                 checked_at) VALUES ('R1', ?2, ?1 || ?4, 'k', ?3, ?1, ?4)",
                (card, purpose, outcome, at),
            )
            .unwrap();
        };
        check("C00001", "attempt", "pass", NOW - 90.0);
        check("C00001", "attempt", "pass", NOW - 80.0);
        check("C00001", "recheck", "pass", NOW - 70.0);
        // Its last run failed.
        check("C00002", "attempt", "pass", NOW - 60.0);
        check("C00002", "attempt", "fail", NOW - 50.0);
        // The person skipped it after a pass.
        conn.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             created_at, updated_at) \
             SELECT 'C00003', goal_id, repo_id, lineage_id, 'skipped', kind, spec, 'cancelled', \
             created_at, updated_at FROM cards WHERE id = 'C00001'",
            [],
        )
        .unwrap();
        check("C00003", "attempt", "pass", NOW - 40.0);

        let done = generate_goal_done_briefing(&mut conn, None, "G3", 0.7, NOW).unwrap();
        assert_eq!(done.unwrap().stats.checks_passed, 1);
        let away = generate_away_briefing(&mut conn, NOW - 150.0, 0.7, NOW + 1.0).unwrap();
        assert_eq!(away.unwrap().stats.checks_passed, 1);
    }

    /// A person undid the card and an agent did it again: M1 is out, M3 is in.
    #[test]
    fn a_merge_that_was_undone_is_not_counted_or_offered_for_undo() {
        let (_dir, mut conn) = setup_db();
        let merged = |conn: &Connection, id: &str, revert_of: Option<&str>, at: f64| {
            conn.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, \
                 expected_old_sha, revert_of, enqueued_at, updated_at, merged_at) \
                 VALUES (?1, 'R1', 'C00001', 'merged', ?1, 'old', ?2, ?3, ?3, ?3)",
                (id, revert_of, at),
            )
            .unwrap();
        };
        merged(&conn, "M2", Some("M1"), NOW - 40.0);
        let undone = generate_goal_done_briefing(&mut conn, None, "G3", 0.7, NOW - 35.0)
            .unwrap()
            .unwrap();
        assert_eq!((undone.stats.merges, undone.undo_merge_id), (0, None));

        merged(&conn, "M3", None, NOW - 30.0);
        let again = generate_goal_done_briefing(&mut conn, None, "G3", 0.7, NOW)
            .unwrap()
            .unwrap();
        assert_eq!(again.stats.merges, 1);
        assert_eq!(again.undo_merge_id.as_deref(), Some("M3"));
    }

    /// The newest merge was undone: undo never falls back to an earlier one (U32), but the
    /// whole goal can still be undone.
    #[test]
    fn an_earlier_merge_is_not_offered_when_the_newest_was_undone() {
        let (_dir, mut conn) = setup_db();
        conn.execute_batch(
            "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, expected_old_sha, \
                 revert_of, enqueued_at, updated_at, merged_at) \
             VALUES ('M2', 'R1', 'C00002', 'merged', 'c2', 'o', NULL, 1, 1, 1765399960), \
                    ('M3', 'R1', 'C00002', 'merged', 'c3', 'o', 'M2', 1, 1, 1765399970);",
        )
        .unwrap();
        let done = generate_goal_done_briefing(&mut conn, None, "G3", 0.7, NOW)
            .unwrap()
            .unwrap();
        assert_eq!((done.stats.merges, done.undo_merge_id), (1, None));
        let offered: Vec<_> = done.actions.iter().filter_map(|a| a.action).collect();
        assert!(!offered.contains(&ActionKind::UndoLastMerge));
        assert!(offered.contains(&ActionKind::UndoGoal));
    }

    #[test]
    fn required_proof_failure_blocks_m1_preview_and_goal_done_while_optional_fail_passes() {
        let (_dir, mut conn) = setup_db();
        let msg_json = serde_json::to_string(&MessageRef {
            key: MessageKey::BriefItemM1Preview,
            args: BTreeMap::new(),
            text_args: BTreeMap::new(),
        })
        .unwrap();
        fn insert_bundle(
            conn: &mut Connection,
            id: &str,
            msg_json: &str,
            at: f64,
            req: i64,
            status: &str,
            flaky: i64,
        ) {
            orch_store::write(conn, |tx| {
                tx.execute(
                    "INSERT INTO proof_bundles (id, goal_id, card_id, milestone, sha, playbook, \
                     unexercised_json, created_at) \
                     VALUES (?1, 'G3', NULL, 'M1', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', \
                             'feature', '[]', ?2)",
                    (id, at),
                )?;
                tx.execute(
                    "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json, how_json, \
                     required, status, flaky, sha, created_at) \
                     VALUES (?1, 'p1', 'cli_transcript', ?2, ?2, \
                             ?3, ?4, ?5, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', ?6)",
                    (id, msg_json, req, status, flaky, at),
                )?;
                Ok(())
            })
            .unwrap();
        }

        // 1. Required artifact failed -> blocks M1Preview in away briefing AND blocks goal_done.
        insert_bundle(&mut conn, "PB1", &msg_json, NOW - 20.0, 1, "fail", 0);
        assert!(
            generate_goal_done_briefing(&mut conn, None, "G3", 0.7, NOW)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            v4::get_goal_v4_meta(&conn, "G3").unwrap().unwrap().phase,
            "running"
        );
        let kinds = |b: Option<Briefing>| -> Vec<BriefItemKind> {
            b.map_or_else(Vec::new, |b| b.items.into_iter().map(|i| i.kind).collect())
        };
        let away_fail = generate_away_briefing(&mut conn, NOW - 30.0, 0.7, NOW).unwrap();
        assert_eq!(
            kinds(away_fail),
            [BriefItemKind::Todo(TodoKind::ProofFailed)],
            "failed required M1 proof must not emit M1Preview"
        );

        // 2. Required artifact flaky -> also blocks M1Preview and goal_done.
        insert_bundle(&mut conn, "PB2", &msg_json, NOW - 10.0, 1, "pass", 1);
        assert!(
            generate_goal_done_briefing(&mut conn, None, "G3", 0.7, NOW + 1.0)
                .unwrap()
                .is_none()
        );
        let away_flaky = generate_away_briefing(&mut conn, NOW - 15.0, 0.7, NOW + 1.0).unwrap();
        assert_eq!(
            kinds(away_flaky),
            [BriefItemKind::Todo(TodoKind::ProofFailed)]
        );

        // 3. Passing required + failing optional -> allowed for both M1Preview and goal_done.
        insert_bundle(&mut conn, "PB3", &msg_json, NOW + 2.0, 1, "pass", 0);
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json, how_json, \
                 required, status, flaky, sha, created_at) \
                 VALUES ('PB3', 'p2', 'cli_transcript', ?1, ?1, \
                         0, 'fail', 0, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', ?2)",
                (&msg_json, NOW + 2.0),
            )?;
            Ok(())
        })
        .unwrap();
        let away_ok = generate_away_briefing(&mut conn, NOW + 1.5, 0.7, NOW + 3.0)
            .unwrap()
            .expect("optional failure allows M1Preview");
        assert!(
            away_ok
                .items
                .iter()
                .any(|it| it.kind == BriefItemKind::Todo(TodoKind::M1Preview))
        );
        let done_ok = generate_goal_done_briefing(&mut conn, None, "G3", 0.7, NOW + 4.0)
            .unwrap()
            .expect("optional failure allows goal_done");
        assert!(done_ok.proof.is_some());
        assert_eq!(
            v4::get_goal_v4_meta(&conn, "G3").unwrap().unwrap().phase,
            "briefing"
        );
    }

    #[test]
    fn verify_share_counts_only_verify_and_build_tags_per_spec() {
        let (_dir, mut conn) = setup_db();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
                 base_sha, start_tree, started_at, outcome) \
                 VALUES ('A1', 'C00001', 'L1', 'build', 'claude', 'local', 'a', 'b', ?1, 'succeeded')",
                [NOW - 80.0],
            )?;
            // Only excluded tags -> actual must be None.
            tx.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
                 VALUES (?1, 'A1', 'claude', 500, 0, 'other_misc')",
                [NOW - 70.0],
            )?;
            tx.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
                 VALUES (?1, 'A1', 'claude', 200, 0, NULL)",
                [NOW - 69.0],
            )?;
            Ok(())
        })
        .unwrap();

        let excluded_only = compute_verify_share(&conn, Some("G3"), 0.7).unwrap();
        assert_eq!(excluded_only.actual, None);

        // Add sweep=70 + build=30 -> 70 / (70 + 30) = 0.7 (excluded tags ignored from denominator).
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
                 VALUES (?1, 'A1', 'claude', 50, 20, 'sweep')",
                [NOW - 60.0],
            )?;
            tx.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
                 VALUES (?1, 'A1', 'claude', 20, 10, 'build')",
                [NOW - 59.0],
            )?;
            Ok(())
        })
        .unwrap();

        let goal_share = compute_verify_share(&conn, Some("G3"), 0.7).unwrap();
        assert!((goal_share.actual.unwrap() - 0.7).abs() < 1e-9);
        let global_share = compute_verify_share(&conn, None, 0.7).unwrap();
        assert!((global_share.actual.unwrap() - 0.7).abs() < 1e-9);

        // Planning has no attempt and counts for the goal it names: 70 / (70 + 30 + 40).
        conn.execute(
            "INSERT INTO ledger (ts, goal_id, offering_id, tokens_in, tokens_out, role_tag) \
             VALUES (?1, 'G3', 'claude', 30, 10, 'plan')",
            [NOW - 58.0],
        )
        .unwrap();
        for goal in [Some("G3"), None] {
            let share = compute_verify_share(&conn, goal, 0.7).unwrap();
            assert!((share.actual.unwrap() - 0.5).abs() < 1e-9, "{goal:?}");
        }
    }
}
