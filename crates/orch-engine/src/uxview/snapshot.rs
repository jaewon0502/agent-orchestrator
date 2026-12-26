//! The engine's health, the counters, the goal rows and the card rows (DESIGN.md §27.3), read
//! from schema 1 to 3 with read-only queries.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;

use orch_contract::ids::Kind;
use orch_contract::{
    ActivityLine, ActivityVerb, ArtifactForm, AttemptMode, BriefingScope, CONTRACT_VERSION,
    CardRow, CardState, CommanderState, CommanderView, ConfirmInfo, Counters, DisplayText,
    EngineHealth, EngineState, GoalPhase, GoalRow, HoldBrief, HoldKind, JudgeDiversity,
    LandingTarget, LeaseState, MessageRef, Milestone, MilestoneRow, OrchestrationView,
    Phase0Session, PlaybookKind, RecoveryBanner, RunMode, Scalar, Snapshot, StageRun, StopState,
    TextOrigin, VerifyShare,
};
use orch_store::read::{self, AttemptRow, LineageRow, StopRow};
use orch_store::{Connection, StoreError, notices, v4, work};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::orchestration::{Routes, build_orchestration_view, picks};
use super::settings::message;
use super::todo::{self, HoldRow, Inputs};
use super::{
    EngineFacts, TodoVersions, cut, day_start, diagnosis, shown, stage, verify_share_actual,
};
use crate::activity::MAX_OBJECT_BYTES;
use crate::control::PAUSE_KV_KEY;
use crate::estimate::{self, GoesOn};
use crate::hold_actions::{premise_report, shared_cause, workspace_refusal};
use crate::human::wire::MAX_MESSAGE_BYTES;
use crate::manager::chosen;
use crate::manager::codec::enum_text;
use crate::manager::stall::{self, Stall, Stalled};
use crate::manager::{draft_pr, oneway, previews};
use crate::model::{GoalState, kind_str, parse_kind};
use crate::pystr::py_prefix;
use crate::redact::redact;

/// §27.1: a snapshot holds every unfinished card and the most recently merged ones.
pub const RECENT_MERGED: usize = 20;

/// Worst-case byte overhead of `wire::ok_line` around `result` (`{"id":"<64B>","ok":true,"result":,"v":1}\n`).
const WIRE_ENVELOPE_MAX: usize = 100;
const MAX_SNAPSHOT_BYTES: usize = MAX_MESSAGE_BYTES - WIRE_ENVELOPE_MAX;
/// Worst-case JSON digit width of an `i64` (`-9223372036854775808`), reserved for `Snapshot.seq`
/// and each `TodoItem.version` so bumping `seq` or stamping versions never invalidates the wire
/// budget or causes a feed snapshot to diverge from a freshly built snapshot.
const MAX_I64_DIGITS: usize = 20;

/// The most JSON one [`ActivityLine`] of a worker takes: its object, every byte escaped, and
/// the rest of the line.
const LIVE_LINE_MAX: usize = 2 * MAX_OBJECT_BYTES + 200;
/// Room for the banners [`super::Feed::emit`] shows until they expire.
const LIVE_BANNERS_ROOM: usize = 8 * 1024;

/// Why a snapshot could not be built for the wire.
#[derive(Debug)]
pub enum SnapshotError {
    Store(StoreError),
    /// Even after trimming every `DisplayText` to empty, the snapshot cannot fit inside
    /// [`MAX_MESSAGE_BYTES`] together with the `wire::ok_line` envelope.
    TooLarge {
        bytes: usize,
        limit: usize,
    },
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => err.fmt(f),
            Self::TooLarge { bytes, limit } => {
                write!(
                    f,
                    "snapshot exceeds wire size limit even with empty display texts ({bytes} > {limit})"
                )
            }
        }
    }
}

impl std::error::Error for SnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::TooLarge { .. } => None,
        }
    }
}

impl From<StoreError> for SnapshotError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

/// Build the snapshot at `now`. `versions` keeps the to-do rows' versions between calls of
/// one manager run and is only updated once the final wire-ready snapshot fits within the
/// transport limit.
///
/// # Errors
/// A database failure, a stored JSON value that does not parse, or [`SnapshotError::TooLarge`]
/// if the snapshot cannot fit inside [`MAX_MESSAGE_BYTES`] even with every `DisplayText` empty
/// and without the finished goals nothing else is about.
pub fn snapshot(
    conn: &Connection,
    facts: &EngineFacts,
    now: f64,
    versions: &mut TodoVersions,
) -> Result<Snapshot, SnapshotError> {
    let snap = with_stalls(conn, facts, now, &HashMap::new())?;
    finished(conn, snap, MAX_SNAPSHOT_BYTES, versions)
}

/// `snap` in at most `limit` bytes, its to-do rows with their versions.
fn finished(
    conn: &Connection,
    mut snap: Snapshot,
    limit: usize,
    versions: &mut TodoVersions,
) -> Result<Snapshot, SnapshotError> {
    fit(&mut snap, limit)?;
    todo::stamp_board(conn, &mut snap.todo, versions)?;
    Ok(snap)
}

/// [`snapshot`] of any size and without versions, with the to-do rows of the cards that wait
/// for a person's word in `stalls`.
fn with_stalls(
    conn: &Connection,
    facts: &EngineFacts,
    now: f64,
    stalls: &HashMap<String, Stalled>,
) -> Result<Snapshot, SnapshotError> {
    let stops = read::active_stops(conn)?;
    let pause_info = pause_info(conn, facts)?;
    let repository = repository(conn)?;
    let engine_health = engine(facts, &stops, repository.as_ref(), pause_info);
    // Project RecoveryBanner and `goal.interrupted` when a foreground lease-loss pause has been
    // durably recorded in `kv` and is not overridden by a full stop or human pause.
    let lease_lost_recovery = pause_info.is_some_and(|p| p.lease_lost)
        && engine_health.state == EngineState::Paused
        && engine_health.paused_reason.as_deref() == Some("lease_lost");
    // A new manager goes on by itself with what the last one left (§26.6 U34); a stop or a
    // pause has its own rows.
    let resumed = engine_health.state == EngineState::Running;
    let has_v4 = orch_store::user_version(conn)? >= 4;
    // Every card's head, not its spec: counts and the merged window need no more, and only
    // the cards shown are read whole below.
    let heads = read::list_card_heads(conn)?;
    let cards: Vec<Head<'_>> = heads.iter().filter_map(Head::of).collect();
    let goals = read::list_goals(conn, None, None)?;
    let running: HashMap<String, AttemptRow> = read::list_running_attempts(conn)?
        .into_iter()
        .map(|a| (a.card_id.clone(), a))
        .collect();
    let snap_briefings = super::briefing::load_snapshot_briefings(conn)?;
    // Every goal this program can read: §27.1 bounds only the cards, and no event removes a goal
    // (§27.6), so a goal a snapshot has stays in every later one. Only [`fit`] leaves some out.
    let readable: Vec<(&read::GoalRow, GoalState)> = goals
        .iter()
        .filter_map(|g| Some((g, GoalState::parse(&g.state)?)))
        .collect();
    let mut counts: HashMap<&str, GoalCardCounts> = HashMap::new();
    for c in &cards {
        let n = counts.entry(c.head.goal_id.as_str()).or_default();
        n.total += 1;
        n.merged += usize::from(c.state == CardState::Merged);
    }
    // Schema 4 per-goal facts, one query each for all goals. Each decodes only the rows of
    // the goals listed, as the per-goal reads did, so a row they never read cannot fail it.
    let goal_v4 = if has_v4 {
        let readable_ids: HashSet<&str> = readable.iter().map(|(g, _)| g.id.as_str()).collect();
        let card_goals: HashMap<&str, &str> = heads
            .iter()
            .filter(|h| readable_ids.contains(h.goal_id.as_str()))
            .map(|h| (h.id.as_str(), h.goal_id.as_str()))
            .collect();
        GoalV4Facts {
            meta: v4::list_goal_v4_meta(conn, |g| readable_ids.contains(g))?,
            tokens: v4::ledger_tokens_by_group_and_role(
                conn,
                |card| card_goals.get(card).copied(),
                |goal| readable_ids.get(goal).copied(),
            )?,
            m1_proofs: v4::latest_goal_bundle_counts(conn, "M1", |g| readable_ids.contains(g))?,
        }
    } else {
        GoalV4Facts::default()
    };
    let metas: HashMap<&str, &v4::GoalV4Meta> = goal_v4
        .meta
        .iter()
        .map(|m| (m.goal_id.as_str(), m))
        .collect();
    let mut goal_rows = Vec::with_capacity(readable.len());
    for (g, state) in readable {
        goal_rows.push(goal_row(
            g,
            state,
            metas.get(g.id.as_str()).copied(),
            verify_share_actual(
                goal_v4
                    .tokens
                    .get(g.id.as_str())
                    .into_iter()
                    .flatten()
                    .map(|(role, tokens)| (role.as_deref(), *tokens)),
            ),
            goal_v4.m1_proofs.get(&g.id).is_some_and(passing),
            lease_lost_recovery || (resumed && facts.restarted_goals.contains(&g.id)),
            counts.get(g.id.as_str()).copied().unwrap_or_default(),
            facts,
            snap_briefings.latest_goal_briefings.get(&g.id).cloned(),
        ));
    }
    if has_v4 {
        // Its cards are done, but it runs until its completion briefing (§25.0): what holds that
        // back, such as a failed proof, is on the board of a running goal.
        let unbriefed = crate::phase0::gate::unbriefed_goals(conn, None)?;
        for goal in goal_rows
            .iter_mut()
            .filter(|g| unbriefed.contains(&g.goal_id))
        {
            goal.phase = GoalPhase::Running;
        }
        drop_undone_previews(conn, &mut goal_rows)?;
    }
    let mut accepted = v4::single_judges(conn)?;
    for goal in &mut goal_rows {
        goal.single_judge = accepted
            .remove(&goal.goal_id)
            .map(|(at, by)| ConfirmInfo { at, by });
    }
    let mut modes = facts.modes.clone();
    // The red badge of an accepted goal stays while it runs, as its limit to a branch does
    // (§27.5): another model may be set up and not be there, or come back later.
    if goal_rows
        .iter()
        .any(|g| g.phase == GoalPhase::Running && g.single_judge.is_some())
    {
        modes.judge_diversity = JudgeDiversity::SingleModel;
    }
    let goal_playbooks: HashMap<&str, PlaybookKind> = goal_rows
        .iter()
        .map(|g| (g.goal_id.as_str(), g.playbook))
        .collect();
    let listed: BTreeSet<&str> = goal_rows.iter().map(|g| g.goal_id.as_str()).collect();
    // Filter to readable goals before taking the RECENT_MERGED window so an unreadable goal's
    // merged card never displaces a visible one, then derive every count and row from those.
    let listed_cards: Vec<&Head<'_>> = cards
        .iter()
        .filter(|c| listed.contains(c.head.goal_id.as_str()))
        .collect();
    let merged = recent_merged(&listed_cards);
    let shown_ids: Vec<&str> = listed_cards
        .iter()
        .filter(|c| !done(c.state) || merged.contains(c.head.id.as_str()))
        .map(|c| c.head.id.as_str())
        .collect();
    let shown_rows = read::list_cards_by_id(conn, &shown_ids)?;
    let shown_cards: Vec<Card<'_>> = shown_rows.iter().filter_map(Card::of).collect();
    let shown: Vec<&Card<'_>> = shown_cards.iter().collect();
    let shown_ids: BTreeSet<&str> = shown.iter().map(|c| c.row.id.as_str()).collect();

    let mut lineages: HashMap<&str, Option<LineageRow>> = HashMap::new();
    for c in shown.iter().filter(|c| c.state == CardState::Held) {
        if !lineages.contains_key(c.row.lineage_id.as_str()) {
            lineages.insert(
                &c.row.lineage_id,
                read::get_lineage(conn, &c.row.lineage_id)?,
            );
        }
    }
    let holds = holds(conn, &shown, &lineages, has_v4)?;
    // Only a held card needs the log read.
    let held_since = if lineages.is_empty() {
        HashMap::new()
    } else {
        crate::events::held_since(conn)?
    };
    let mut card_rows = Vec::with_capacity(shown.len());
    for c in &shown {
        let lineage = lineages
            .get(c.row.lineage_id.as_str())
            .and_then(Option::as_ref);
        let attempt = running.get(&c.row.id);
        let goal_pb = goal_playbooks
            .get(c.row.goal_id.as_str())
            .copied()
            .unwrap_or(PlaybookKind::Feature);
        let v4_card = if has_v4 {
            load_card_v4_fields(conn, &c.row.id, attempt.map(|a| a.id.as_str()))?
        } else {
            CardV4Fields::default()
        };
        let mut card = card_row(c, attempt, lineage, goal_pb, v4_card, now);
        if let Some(hold) = &mut card.hold {
            hold.since = *held_since.get(&c.row.id).unwrap_or(&hold.since);
            card.cause_ask = crate::cause_ask::load(conn, &c.row.id)?.map(|ask| ask.state);
        }
        if has_v4 {
            let flags = oneway::of_card(conn, &c.row.id)?;
            card.one_way = flags.iter().map(|f| f.kind).collect();
        }
        card.size_raised = read::kv_get(conn, &format!("card:{}:size_raised", c.row.id))?
            .and_then(|raise| serde_json::from_value(raise).ok());
        card_rows.push(card);
    }

    let notices = notices::list(conn)?;
    let unread_goal_briefings: Vec<todo::UnreadBriefing<'_>> = snap_briefings
        .unread
        .iter()
        .filter_map(|entry| {
            if entry.briefing.scope != BriefingScope::GoalDone {
                return None;
            }
            let goal_id = entry.briefing.goal_id.as_deref()?;
            listed.contains(goal_id).then_some(todo::UnreadBriefing {
                briefing_id: &entry.briefing.briefing_id,
                goal_id,
                created_at: entry.created_at,
            })
        })
        .collect();
    let mut pending_landings: Vec<todo::PendingLanding<'_>> = Vec::new();
    let mut publishing = Vec::new();
    let landing_phase: Vec<&GoalRow> = goal_rows
        .iter()
        .filter(|g| matches!(g.phase, GoalPhase::Briefing | GoalPhase::SeedOnly))
        .collect();
    if has_v4 && !landing_phase.is_empty() {
        // The landings of these goals only, in one query.
        let wanted: HashSet<&str> = landing_phase.iter().map(|g| g.goal_id.as_str()).collect();
        let landings = v4::list_landings_of_goals(conn, |g| wanted.contains(g))?;
        for goal in landing_phase {
            let last_effective = landings.get(&goal.goal_id).and_then(|rows| {
                rows.iter()
                    .rev()
                    .find(|row| matches!(row.state.as_str(), "landed" | "reverted"))
            });
            let currently_landed = last_effective
                .is_some_and(|row| row.state == "landed" && row.undo_of_merge_id.is_none());
            let under_way = landings
                .get(&goal.goal_id)
                .and_then(|rows| rows.last())
                .is_some_and(|row| row.state == "landing");
            if !currently_landed && !under_way {
                pending_landings.push(todo::PendingLanding::of(conn, goal)?);
            }
            if let Some(asked) = draft_pr::asked(conn, &goal.goal_id)? {
                publishing.push((goal.goal_id.clone(), asked));
            }
        }
    }
    let pending_skills = crate::skills::pending_summary(conn)?;
    let human_paused_since = pause_info.filter(|p| !p.lease_lost).map(|p| p.since);
    let phase0 = if has_v4 {
        match crate::phase0::session::list_active_sessions(conn, |goal_id| {
            crate::phase0::blueprint::load_blueprint(conn, goal_id, None)
                .ok()
                .flatten()
        }) {
            Ok(sessions) => sessions
                .into_iter()
                .filter(|s| listed.contains(s.goal_id.as_str()))
                .map(|mut s| {
                    // A draft has no mode of its own yet: it shows the one its goal row shows.
                    if let Some(goal) = goal_rows.iter().find(|g| g.goal_id == s.goal_id) {
                        s.approval_mode = goal.approval_mode;
                    }
                    // The planner reads the whole goal from the session itself.
                    phase0_texts(&mut s).into_iter().for_each(cut);
                    s
                })
                .collect(),
            Err(crate::phase0::session::SessionError::Store(e)) => return Err(e.into()),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let phase0_rows = todo::phase0_rows(conn, &phase0, &goal_rows)?;
    let mut single_judge: BTreeMap<&str, f64> = BTreeMap::new();
    for card in &listed_cards {
        if let Some(stalled) = stalls.get(&card.head.id)
            && stalled.why == Stall::NoCrossVerifier
        {
            let since = single_judge
                .entry(&card.head.goal_id)
                .or_insert(stalled.since);
            *since = since.min(stalled.since);
        }
    }
    // Since when some work finds no route: a card, or the planning of a goal.
    let waiting = listed_cards
        .iter()
        .filter_map(|c| stalls.get(&c.head.id))
        .filter(|s| s.why == Stall::NoRoute)
        .map(|s| s.since);
    let planning = phase0_rows
        .iter()
        .filter(|r| r.no_route)
        .map(|r| r.created_at);
    let waits_since = waiting.chain(planning).reduce(f64::min);
    let todo = todo::board(&Inputs {
        stops: &stops,
        paused_since: human_paused_since,
        repository: repository.as_ref(),
        holds,
        notices: &notices,
        cards: &shown_ids,
        pending_apply: facts.pending_apply.as_ref(),
        no_route_since: facts.no_route.then_some(facts.started_at.unwrap_or(0.0)),
        unread_briefings: unread_goal_briefings,
        pending_landings,
        publishing,
        pending_skills,
        phase0: phase0_rows,
        failed_proofs: todo::failed_proofs(conn, &goal_rows)?,
        previews: todo::m1_previews(conn, &goal_rows)?,
        trouble: todo::trouble::rows(conn, waits_since, now)?,
        single_judge,
        packages: crate::manager::packages::shown(conn)?,
        one_way: oneway::waiting(conn)?,
    });
    let count = |states: &[CardState]| {
        i64::try_from(shown.iter().filter(|c| states.contains(&c.state)).count())
            .unwrap_or(i64::MAX)
    };
    let counters = Counters {
        merged_today: read::merged_since(conn, day_start(now))?,
        running: count(&[CardState::Running]),
        judging: count(&[CardState::Judging]),
        merge_queue: count(&[CardState::Queued, CardState::Merging]),
        held: count(&[CardState::Held]),
        waiting_human: i64::try_from(todo.decide_now.len()).unwrap_or(i64::MAX),
    };
    let recovery = if lease_lost_recovery || resumed {
        let interrupted_goals: Vec<String> = goal_rows
            .iter()
            .filter(|g| g.interrupted)
            .map(|g| g.goal_id.clone())
            .collect();
        if interrupted_goals.is_empty() {
            None
        } else {
            let interrupted_set: BTreeSet<&str> =
                interrupted_goals.iter().map(String::as_str).collect();
            let cards_left = i64::try_from(
                listed_cards
                    .iter()
                    .filter(|c| !done(c.state) && interrupted_set.contains(c.head.goal_id.as_str()))
                    .count(),
            )
            .unwrap_or(i64::MAX);
            Some(RecoveryBanner {
                goal_ids: interrupted_goals,
                cards_left,
                cause: if resumed { "restart" } else { "lease_lost" }.to_owned(),
            })
        }
    } else {
        None
    };
    let mut banners = super::briefing::unread_banners(&snap_briefings.unread);
    banners.extend(crate::feedback::waiting_banners(conn)?);
    banners.extend(crate::phase0::drive::unasked_banners(conn, &phase0)?);
    Ok(Snapshot {
        contract_version: CONTRACT_VERSION.to_owned(),
        run_id: facts.run_id.clone(),
        seq: facts.seq,
        at: now,
        modes,
        engine: engine_health,
        orchestration: orchestration(facts),
        counters,
        limits: crate::quota::derive_limit_rows(conn, &facts.quota_accounts, now)?,
        places: facts.places.clone(),
        goals: goal_rows,
        cards: card_rows,
        todo,
        phase0,
        recovery,
        banners,
        unread_briefings: super::briefing::unread_count(&snap_briefings.unread),
    })
}

/// A card row whose state and kind this program knows. A row a newer program wrote with a
/// value this one does not know is left out of the snapshot and its counts.
struct Card<'a> {
    row: &'a read::CardRow,
    state: CardState,
}

impl<'a> Card<'a> {
    fn of(row: &'a read::CardRow) -> Option<Self> {
        parse_kind(&row.kind)?;
        Some(Self {
            row,
            state: text_enum(&row.state)?,
        })
    }
}

/// A [`Card`] before its row is read: the head of a card whose state and kind this program
/// knows, by the same rule.
struct Head<'a> {
    head: &'a read::CardHead,
    state: CardState,
}

impl<'a> Head<'a> {
    fn of(head: &'a read::CardHead) -> Option<Self> {
        parse_kind(&head.kind)?;
        Some(Self {
            head,
            state: text_enum(&head.state)?,
        })
    }
}

fn done(state: CardState) -> bool {
    matches!(state, CardState::Merged | CardState::Cancelled)
}

/// How many cards a goal has, and how many of them are merged.
#[derive(Clone, Copy, Debug, Default)]
struct GoalCardCounts {
    total: usize,
    merged: usize,
}

/// The schema 4 facts of every goal, each read in one query.
#[derive(Default)]
struct GoalV4Facts<'a> {
    meta: Vec<v4::GoalV4Meta>,
    tokens: HashMap<&'a str, BTreeMap<Option<String>, i64>>,
    m1_proofs: HashMap<String, v4::BundleCounts>,
}

/// A contract enum from the text the store keeps.
pub(super) fn text_enum<T: DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_value(Value::String(text.to_owned())).ok()
}

/// The ids of the [`RECENT_MERGED`] cards merged last.
fn recent_merged<'a>(cards: &[&Head<'a>]) -> BTreeSet<&'a str> {
    let mut merged: Vec<&Head<'a>> = cards
        .iter()
        .copied()
        .filter(|c| c.state == CardState::Merged)
        .collect();
    // Later updates first; insertion order breaks ties, the later card first.
    merged.reverse();
    merged.sort_by(|a, b| b.head.updated_at.total_cmp(&a.head.updated_at));
    merged
        .into_iter()
        .take(RECENT_MERGED)
        .map(|c| c.head.id.as_str())
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct PauseInfo {
    since: f64,
    lease_lost: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct CardV4Fields {
    milestone: Option<Milestone>,
    playbook: Option<PlaybookKind>,
    attempt_mode: Option<AttemptMode>,
}

/// Whether the queue is paused, since when, and whether it was caused by foreground lease loss.
fn pause_info(conn: &Connection, facts: &EngineFacts) -> Result<Option<PauseInfo>, StoreError> {
    if crate::control::pause_reason(conn)?.is_none() {
        return Ok(None);
    }
    let val = read::kv_get(conn, PAUSE_KV_KEY)?;
    let since = val
        .as_ref()
        .and_then(|v| v.get("since"))
        .and_then(Value::as_f64);
    let reason = val
        .as_ref()
        .and_then(|v| v.get("reason"))
        .and_then(Value::as_str);
    Ok(Some(PauseInfo {
        since: since.or(facts.started_at).unwrap_or(0.0),
        lease_lost: reason == Some("lease_lost"),
    }))
}

/// The stop for a changed canonical repository, if it stands.
fn repository(conn: &Connection) -> Result<Option<todo::Repository>, StoreError> {
    Ok(crate::control::repository_stop(conn)?.map(|stop| {
        let changes = stop["changes"].as_array().into_iter().flatten();
        todo::Repository {
            id: stop["repo"].as_str().unwrap_or_default().to_owned(),
            since: stop["since"].as_f64().unwrap_or(0.0),
            changes: changes
                .filter_map(|c| c.as_str().map(str::to_owned))
                .collect(),
        }
    }))
}

/// §27.3 `EngineHealth`: a full stop or a human queue pause reads as `"human"`, while a
/// foreground lease loss (either in `kv` or `facts.lease == LeaseState::Lost`, which pauses
/// nothing in unattended mode) reads as
/// `"lease_lost"` (Mock rules D2, `recovery_lease_lost.json`). A stop for a changed repository
/// is no pause: it is one of the `stops`, with the scope `repo`.
fn engine(
    facts: &EngineFacts,
    stops: &[StopRow],
    repository: Option<&todo::Repository>,
    pause: Option<PauseInfo>,
) -> EngineHealth {
    let human = pause.is_some_and(|p| !p.lease_lost) || stops.iter().any(|s| s.scope == "all");
    let reason = if human {
        Some("human")
    } else if pause.is_some_and(|p| p.lease_lost)
        || (facts.lease == LeaseState::Lost && facts.modes.run_mode == RunMode::Foreground)
    {
        Some("lease_lost")
    } else {
        None
    };
    let state = match facts.state {
        EngineState::Running if reason.is_some() => EngineState::Paused,
        state => state,
    };
    EngineHealth {
        state,
        run_id: facts.run_id.clone(),
        started_at: facts.started_at,
        heartbeat_age_s: facts.heartbeat_age_s,
        lease: facts.lease,
        stops: stops
            .iter()
            .map(|s| StopState {
                scope: s.scope.clone(),
                targets: s.target.iter().cloned().collect(),
                since: s.created_at,
            })
            .chain(repository.map(|r| StopState {
                scope: "repo".to_owned(),
                targets: vec![r.id.clone()],
                since: r.since,
            }))
            .collect(),
        paused_reason: (state == EngineState::Paused)
            .then_some(reason)
            .flatten()
            .map(str::to_owned),
    }
}

/// A goal's latest goal-level M1 bundle has artifacts and every required one passed, not
/// flaky: its preview is ready.
fn passing(counts: &v4::BundleCounts) -> bool {
    counts.artifacts > 0 && counts.failed_required == 0
}

fn load_card_v4_fields(
    conn: &Connection,
    card_id: &str,
    running_attempt_id: Option<&str>,
) -> Result<CardV4Fields, StoreError> {
    // Cached statements: this runs once per card shown.
    let (milestone_raw, playbook_raw): (Option<String>, Option<String>) = conn
        .prepare_cached("SELECT milestone, playbook FROM cards WHERE id = ?1")
        .and_then(|mut stmt| stmt.query_row([card_id], |r| Ok((r.get(0)?, r.get(1)?))))
        .unwrap_or((None, None));
    let attempt_mode = match running_attempt_id {
        Some(aid) => conn
            .prepare_cached("SELECT mode FROM attempts WHERE id = ?1")
            .and_then(|mut stmt| stmt.query_row([aid], |r| r.get::<_, Option<String>>(0)))
            .ok()
            .flatten()
            .as_deref()
            .and_then(text_enum),
        None => None,
    };
    Ok(CardV4Fields {
        milestone: milestone_raw.as_deref().and_then(text_enum),
        playbook: playbook_raw.as_deref().and_then(text_enum),
        attempt_mode,
    })
}

/// Before routes and the ledger are read ([`explained`]): no commander, roles or workers, and
/// no measured verify share.
fn orchestration(facts: &EngineFacts) -> OrchestrationView {
    OrchestrationView {
        engine_version: facts.engine_version.clone(),
        run_mode: facts.modes.run_mode,
        commander: CommanderView {
            state: CommanderState::NotYet,
            generation: None,
            route: None,
            model: None,
            context_pct: None,
            last_turn_at: None,
            actions_pending: 0,
        },
        roles: Vec::new(),
        workers_by_model: Vec::new(),
        verify_share: VerifyShare {
            target: facts.verify_share_target,
            actual: None,
        },
    }
}

fn effective_phase(state: GoalState, meta_phase: Option<&str>) -> GoalPhase {
    let parsed = meta_phase.and_then(text_enum::<GoalPhase>);
    match state {
        GoalState::Cancelled => GoalPhase::Cancelled,
        GoalState::Done => match parsed {
            Some(
                p @ (GoalPhase::Briefing
                | GoalPhase::Landed
                | GoalPhase::Done
                | GoalPhase::SeedOnly),
            ) => p,
            _ => GoalPhase::Done,
        },
        GoalState::NeedsCards => match parsed {
            Some(GoalPhase::Intake) => GoalPhase::Intake,
            _ => GoalPhase::Planning,
        },
        GoalState::Active => parsed.unwrap_or(GoalPhase::Running),
    }
}

/// A goal can lose what its proofs showed: a person undoes a merge of M1. A finished goal then
/// has a card that is not merged.
fn drop_undone_previews(conn: &Connection, goals: &mut [GoalRow]) -> Result<(), StoreError> {
    for goal in goals.iter_mut().filter(|g| g.preview_ready) {
        if goal.phase == GoalPhase::Running || goal.cards_merged < goal.cards_total {
            goal.preview_ready = previews::stands(conn, &goal.goal_id)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn goal_row(
    g: &read::GoalRow,
    state: GoalState,
    meta: Option<&v4::GoalV4Meta>,
    actual_verify_share: Option<f64>,
    preview_ready: bool,
    left_under_way: bool,
    cards: GoalCardCounts,
    facts: &EngineFacts,
    briefing_id: Option<String>,
) -> GoalRow {
    let goal_phase = effective_phase(state, meta.map(|m| m.phase.as_str()));
    let approval_mode = meta
        .and_then(|m| m.approval_mode.as_deref())
        .and_then(text_enum)
        .unwrap_or(facts.modes.approval_default);
    let landing_target = meta
        .and_then(|m| m.landing_target.as_deref())
        .and_then(text_enum)
        .unwrap_or(LandingTarget::Branch);
    let form = meta
        .and_then(|m| m.form.as_deref())
        .and_then(text_enum::<ArtifactForm>);
    let playbook = meta
        .and_then(|m| m.playbook.as_deref())
        .and_then(text_enum)
        .unwrap_or(PlaybookKind::Feature);
    let interrupted = left_under_way
        && matches!(
            goal_phase,
            GoalPhase::Preparing | GoalPhase::Launching | GoalPhase::Running
        );
    GoalRow {
        goal_id: g.id.clone(),
        repo_id: g.repo_id.clone(),
        title: shown(
            g.prompt.lines().next().unwrap_or_default(),
            TextOrigin::Human,
        ),
        phase: goal_phase,
        approval_mode,
        metric_scoring: meta
            .and_then(|m| m.metric_scoring.as_deref())
            .and_then(text_enum),
        landing_target,
        form,
        playbook,
        verify_share: VerifyShare {
            target: facts.verify_share_target,
            actual: actual_verify_share,
        },
        milestones: Vec::new(),
        cards_total: i64::try_from(cards.total).unwrap_or(i64::MAX),
        cards_merged: i64::try_from(cards.merged).unwrap_or(i64::MAX),
        started_at: g.created_at,
        updated_at: g.updated_at,
        interrupted,
        preview_ready,
        briefing_id,
        eta: None,
        stage: None,
        single_judge: None,
        origin: None,
    }
}

/// The hold a held card has. A card held before schema 3 named its kind is a three-strike
/// hold when its lineage is held, a card problem otherwise.
fn hold_kind(card: &read::CardRow, lineage: Option<&LineageRow>) -> HoldKind {
    match card.hold_kind.as_deref().and_then(text_enum) {
        Some(kind) => kind,
        None if lineage.is_some_and(|l| l.held) => HoldKind::Strikes,
        None => HoldKind::CardProblem,
    }
}

/// The rows of the holds a person decides on: one per lineage held after three failures, on
/// the card whose failure was the third (the other cards waited behind it and were held with
/// it), one per card held as blocked or human-undone, and one for all cards that a tool or a
/// service holds in the same way (§27.4 `covers`).
fn holds<'a>(
    conn: &Connection,
    cards: &[&Card<'a>],
    lineages: &HashMap<&str, Option<LineageRow>>,
    has_v4: bool,
) -> Result<Vec<HoldRow<'a>>, StoreError> {
    let mut struck: BTreeMap<&str, Vec<&'a read::CardRow>> = BTreeMap::new();
    let mut rows = Vec::new();
    for c in cards.iter().filter(|c| c.state == CardState::Held) {
        let lineage = lineages
            .get(c.row.lineage_id.as_str())
            .and_then(Option::as_ref);
        match hold_kind(c.row, lineage) {
            HoldKind::Strikes => struck.entry(&c.row.lineage_id).or_default().push(c.row),
            HoldKind::OneWay => rows.push(HoldRow {
                card: c.row,
                covers: Vec::new(),
                blocked: false,
                one_way: Some(oneway::of_card(conn, &c.row.id)?),
                strikes: 0,
                premise_report: None,
                refused: workspace_refusal(conn, c.row)?,
            }),
            HoldKind::Blocked | HoldKind::HumanUndo => rows.push(HoldRow {
                card: c.row,
                covers: Vec::new(),
                blocked: true,
                one_way: None,
                strikes: 0,
                premise_report: None,
                refused: workspace_refusal(conn, c.row)?,
            }),
            _ => {}
        }
    }
    let mut alike: BTreeMap<&str, Vec<&'a read::CardRow>> = BTreeMap::new();
    for c in cards {
        if let Some(cause) = shared_cause(c.row) {
            alike.entry(cause).or_default().push(c.row);
        }
    }
    for held in alike
        .values()
        .flat_map(|c| c.chunks(orch_contract::TodoItem::COVERS_MAX))
    {
        if let [first, _, ..] = held {
            rows.push(HoldRow {
                card: first,
                covers: held.iter().map(|c| c.id.clone()).collect(),
                blocked: false,
                one_way: None,
                strikes: 0,
                premise_report: None,
                refused: None,
            });
        }
    }
    let has_strikes = !struck.is_empty() && conn.table_exists(None, "lineage_strikes")?;
    for (lineage_id, held) in struck {
        let last = if has_strikes {
            work::open_strikes(conn, lineage_id)?
                .into_iter()
                .filter_map(|s| s.card_id)
                .next_back()
        } else {
            None
        };
        let card = last
            .and_then(|id| held.iter().find(|c| c.id == id))
            .unwrap_or(&held[0]);
        let strikes = lineages
            .get(lineage_id)
            .and_then(Option::as_ref)
            .map_or(0, |l| l.strikes);
        let premise_report = if has_v4 {
            premise_report(conn, &card.id)?
        } else {
            None
        };
        rows.push(HoldRow {
            card,
            covers: Vec::new(),
            blocked: false,
            one_way: None,
            strikes,
            premise_report,
            refused: workspace_refusal(conn, card)?,
        });
    }
    Ok(rows)
}

/// [`snapshot`] as the screens get it: a running card carries the model at work, each other
/// unfinished one why it does not move ([`crate::manager::stall`]) as its activity, the code
/// as the object, and the orchestration view is filled. It leaves room for what the feed adds
/// to it before the next one: a line for each running card, and banners.
///
/// # Errors
/// As [`snapshot`].
pub fn explained(
    conn: &Connection,
    facts: &EngineFacts,
    now: f64,
    versions: &mut TodoVersions,
) -> Result<Snapshot, SnapshotError> {
    explained_since(conn, facts, now, versions, &mut GoesOn::new())
}

/// [`explained`], which keeps in `since` what goes on between the calls of one manager run.
pub(super) fn explained_since(
    conn: &Connection,
    facts: &EngineFacts,
    now: f64,
    versions: &mut TodoVersions,
    since: &mut GoesOn,
) -> Result<Snapshot, SnapshotError> {
    let stalls = stall::stalls(conn, now)?;
    let mut snap = with_stalls(conn, facts, now, &stalls)?;
    let routes = Routes::load(conn)?;
    snap.orchestration = build_orchestration_view(conn, facts, &routes, now)?;
    for card in snap.cards.iter_mut().filter(|c| c.attempt_id.is_some()) {
        card.model = routes
            .running
            .iter()
            .find(|(a, _)| Some(&a.id) == card.attempt_id.as_ref())
            .map(|(_, model)| model.clone());
    }
    let mut milestones = milestones(conn)?;
    let mut goal_stages = stage::goals(conn, &facts.underway)?;
    // No estimate of a wait for a person, for an account or for other work.
    let mut moving: BTreeSet<&str> = BTreeSet::new();
    for card in &snap.cards {
        let stalled = stalls.get(&card.card_id);
        if stalled.is_some_and(|stalled| stalled.why.goes_on(false)) {
            moving.extend([card.card_id.as_str(), card.goal_id.as_str()]);
        }
    }
    moving.extend(facts.underway.proofs.iter().map(|run| run.goal_id.as_str()));
    since.retain(|id, _| moving.contains(id.as_str()));
    for id in moving {
        since.entry(id.to_owned()).or_insert(now);
    }
    let mut left = estimate::goals_left(conn, since, now)?;
    for goal in &mut snap.goals {
        goal.milestones = milestones.remove(&goal.goal_id).unwrap_or_default();
        goal.stage = goal_stages.remove(&goal.goal_id);
        goal.eta = left.remove(&goal.goal_id);
    }
    for session in &mut snap.phase0 {
        if let Some(plan) = &mut session.plan {
            chosen::of_plan(conn, &session.goal_id, plan, now)?;
        }
        let run = facts
            .underway
            .steps
            .iter()
            .find(|run| run.goal_id == session.goal_id);
        if let Some(run) = run {
            session.running = Some(StageRun {
                started_at: run.started_at,
                eta: estimate::step(conn, run)?,
            });
        }
    }
    let picks = picks(conn, &routes, now)?;
    for card in &mut snap.cards {
        let Some(stalled) = stalls.get(&card.card_id) else {
            continue;
        };
        let pick = picks.get(&card.card_id);
        let route = pick.and_then(|p| p.route.as_ref());
        if let Some(route) = route.filter(|_| card.state != CardState::Judging) {
            let kind = kind_str(card.kind);
            card.model = Some(routes.model(kind, route, &HashMap::new()));
            card.route = Some(route.clone());
        }
        card.stall = stalled.why.reason();
        if let Stall::Retry { until } = stalled.why {
            card.retry_at = Some(until);
        }
        let works = matches!(
            card.state,
            CardState::Running
                | CardState::Checking
                | CardState::RedCheck
                | CardState::Judging
                | CardState::Queued
                | CardState::Merging
        );
        if let Some(&since) = since.get(&card.card_id).filter(|_| works) {
            card.eta = estimate::card_left(conn, &card.card_id, since, now)?;
        }
        let step = match (stage::premise(conn, card)?, &stalled.why) {
            (Some(step), _) => Some(step),
            (None, Stall::Next | Stall::WaitingEnv) => stage::step(conn, card, &facts.underway)?,
            (None, Stall::OneWayReview) => Some(stage::asked()),
            (None, Stall::NoRoute) => {
                let why = pick.and_then(|p| p.why);
                why.map(|(verb, why)| (verb, message(why, &[])))
            }
            _ => None,
        };
        let verb = match (&stalled.why, &step) {
            (_, Some((verb, _))) => *verb,
            // What a worker does before it reports anything.
            (Stall::Running, _) => ActivityVerb::Thinking,
            (Stall::NoRoute, _) => ActivityVerb::WaitingLimit,
            (Stall::Retry { .. }, _) => ActivityVerb::Retrying,
            _ => ActivityVerb::Idle,
        };
        // The last result stays until the next event (§26.2). A held card has its diagnosis.
        let again = matches!(
            card.state,
            CardState::Waiting | CardState::Ready | CardState::Running
        );
        let stage = match step {
            Some((_, stage)) => Some(stage),
            None if again => match stage::conflict(conn, &card.card_id)? {
                None => diagnosis::last_result(conn, &card.card_id, &routes.offerings)?,
                met => met,
            },
            None => None,
        };
        let object = match &stalled.why {
            Stall::Running | Stall::Next => None,
            why => Some(shown(&why.code(), TextOrigin::Engine)),
        };
        if stage.is_none() && object.is_none() {
            continue;
        }
        card.activity = Some(ActivityLine {
            at: stalled.since,
            verb,
            object,
            stage,
            idle_s: 0,
            tool_calls: 0,
        });
    }
    let running = snap.cards.iter().filter(|c| c.attempt_id.is_some()).count();
    let live = LIVE_BANNERS_ROOM + running * LIVE_LINE_MAX;
    let limit = MAX_SNAPSHOT_BYTES.saturating_sub(live);
    finished(conn, snap, limit, versions)
}

/// The progress of each milestone of every goal (§27.3 `MilestoneRow`), by goal. A milestone
/// counts the cards `cards_total` counts; those the manager works on count as running.
fn milestones(conn: &Connection) -> Result<HashMap<String, Vec<MilestoneRow>>, StoreError> {
    let mut goals: HashMap<String, Vec<MilestoneRow>> = HashMap::new();
    if orch_store::user_version(conn)? < 4 {
        return Ok(goals);
    }
    let mut stmt = conn.prepare(
        "SELECT goal_id, milestone, COUNT(*), SUM(state = 'merged'), \
             SUM(state IN ('running', 'checking', 'red_check', 'judging', 'queued', 'merging', \
                 'waiting_env')), \
             SUM(state = 'held') \
         FROM cards WHERE milestone IS NOT NULL GROUP BY goal_id, milestone ORDER BY milestone",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let Some(milestone) = text_enum(&row.get::<_, String>(1)?) else {
            continue;
        };
        goals.entry(row.get(0)?).or_default().push(MilestoneRow {
            milestone,
            total: row.get(2)?,
            merged: row.get(3)?,
            running: row.get(4)?,
            held: row.get(5)?,
        });
    }
    Ok(goals)
}

/// §27.3 `CardRow`. Only a running card shows its attempt; its model and the activity are
/// added by [`explained`].
fn card_row(
    c: &Card<'_>,
    attempt: Option<&AttemptRow>,
    lineage: Option<&LineageRow>,
    goal_playbook: PlaybookKind,
    v4_fields: CardV4Fields,
    now: f64,
) -> CardRow {
    let row = c.row;
    let title = row
        .spec
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&row.slug);
    let attempt = attempt.filter(|_| c.state == CardState::Running);
    let hold = (c.state == CardState::Held).then(|| HoldBrief {
        hold_kind: hold_kind(row, lineage),
        strikes: lineage.map_or(0, |l| l.strikes),
        since: row.updated_at,
    });
    // An undo leaves only the word of its kind, which `hold` says.
    let hold_reason = row.hold_reason.as_deref().filter(|why| {
        hold.as_ref()
            .is_some_and(|hold| *why != enum_text(&hold.hold_kind))
    });
    CardRow {
        card_id: row.id.clone(),
        goal_id: row.goal_id.clone(),
        lineage_id: row.lineage_id.clone(),
        lineage_name: shown(&row.slug, TextOrigin::Model),
        title: shown(title, TextOrigin::Model),
        kind: parse_kind(&row.kind).expect("Card::of checked the kind"),
        playbook: v4_fields.playbook.unwrap_or(goal_playbook),
        milestone: v4_fields.milestone,
        state: c.state,
        activity: None,
        attempt_id: attempt.map(|a| a.id.clone()),
        attempt_mode: attempt.and(v4_fields.attempt_mode),
        arena_peer: None,
        one_way: Vec::new(),
        route: attempt.map(|a| a.offering_id.clone()),
        model: None,
        place: attempt.map(|a| a.host_id.clone()),
        elapsed_s: attempt.map(|a| elapsed(now, a.started_at)),
        hold,
        hold_reason: hold_reason.map(held_for),
        retry_at: None,
        stall: None,
        eta: None,
        size_raised: None,
        cause_ask: None,
    }
}

/// `CardRow.hold_reason` of what the store has.
fn held_for(why: &str) -> DisplayText {
    let why = redact(why);
    let cut = py_prefix(&why, CardRow::HOLD_REASON_MAX_CHARS);
    let mut shown = DisplayText::new(cut, TextOrigin::Worker);
    shown.truncated = cut.len() < why.len();
    shown
}

/// Whole seconds from `since` to `now`, never below zero.
fn elapsed(now: f64, since: f64) -> u64 {
    let s = (now - since).max(0.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let s = if s.is_finite() { s as u64 } else { 0 };
    s
}

fn effective_len(snap: &Snapshot) -> Result<usize, SnapshotError> {
    let bytes = serde_json::to_vec(snap)
        .map_err(|_| SnapshotError::TooLarge {
            bytes: usize::MAX,
            limit: MAX_SNAPSHOT_BYTES,
        })?
        .len();
    let seq_slack = MAX_I64_DIGITS.saturating_sub(snap.seq.to_string().len());
    let version_slack: usize = snap
        .todo
        .decide_now
        .iter()
        .chain(&snap.todo.fyi)
        .map(|i| MAX_I64_DIGITS.saturating_sub(i.version.to_string().len()))
        .sum();
    Ok(bytes + seq_slack + version_slack)
}

/// Make `snap` fit in `limit` bytes. When emptied texts are not enough ([`fit_wire_limit`]),
/// finished goals are left out: the newest of them stay, as far as a fixed share of the wire
/// limit goes, and so do those a card or a to-do row is about. The share does not depend on
/// `limit` or on the rest of the snapshot, so that the same goals stay while cards come and go.
fn fit(snap: &mut Snapshot, limit: usize) -> Result<(), SnapshotError> {
    let whole = fit_wire_limit(snap, limit);
    if !matches!(whole, Err(SnapshotError::TooLarge { .. })) {
        return whole;
    }
    let mut about: HashSet<&str> = snap.cards.iter().map(|c| c.goal_id.as_str()).collect();
    for item in snap.todo.decide_now.iter().chain(&snap.todo.fyi) {
        if let Some(target) = item.target.as_ref().filter(|t| t.kind() == Kind::Goal) {
            about.insert(target.id());
        }
        if let Some(Scalar::Str(goal)) = item.title.args.get("goal_id") {
            about.insert(goal);
        }
    }
    let mut old: Vec<&GoalRow> = snap
        .goals
        .iter()
        .filter(|g| {
            let over = matches!(
                g.phase,
                GoalPhase::Landed | GoalPhase::Done | GoalPhase::Cancelled
            );
            over && !about.contains(g.goal_id.as_str())
        })
        .rev()
        .collect();
    old.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at));
    // Each with the bytes of the goals up to it.
    let mut bytes = 0;
    let old: HashMap<String, usize> = old
        .into_iter()
        .map(|g| {
            bytes += serde_json::to_vec(g).map_or(limit, |json| json.len() + 1);
            (g.goal_id.clone(), bytes)
        })
        .collect();
    let mut fitted = whole;
    let most = MAX_SNAPSHOT_BYTES / 2;
    for share in [most, most / 2, most / 4, 0] {
        snap.goals
            .retain(|g| old.get(&g.goal_id).is_none_or(|upto| *upto <= share));
        fitted = fit_wire_limit(snap, limit);
        if !matches!(fitted, Err(SnapshotError::TooLarge { .. })) {
            break;
        }
    }
    fitted
}

/// Trim long `DisplayText` values evenly (at UTF-8 char boundaries, marking `truncated = true`)
/// so the snapshot fits in `limit` bytes while keeping every goal id (§27.1). Reserves
/// worst-case `i64` widths for `seq` and every `TodoItem.version` so later sequence growth and
/// version stamping never exceed the wire limit or change truncation decisions.
fn fit_wire_limit(snap: &mut Snapshot, limit: usize) -> Result<(), SnapshotError> {
    let base = effective_len(snap)?;
    if base <= limit {
        return Ok(());
    }
    let excess = base - limit;
    let mut texts = collect_display_texts(snap);
    let max_len = texts.iter().map(|d| d.text.len()).max().unwrap_or(0);
    if max_len == 0 {
        return Err(SnapshotError::TooLarge { bytes: base, limit });
    }
    let orig_json_lens: Vec<usize> = texts.iter().map(|d| json_str_len(&d.text)).collect();
    let savings_at = |cap: usize| -> usize {
        texts
            .iter()
            .zip(&orig_json_lens)
            .map(|(d, &orig_len)| {
                if d.text.len() <= cap {
                    0
                } else {
                    let cut = floor_char_boundary(&d.text, cap);
                    let new_len = json_str_len(&d.text[..cut]);
                    // Flipping `truncated` from `false` (5 bytes) to `true` (4 bytes) saves 1 byte.
                    orig_len.saturating_sub(new_len) + usize::from(!d.truncated)
                }
            })
            .sum()
    };
    let max_savings = savings_at(0);
    if max_savings < excess {
        return Err(SnapshotError::TooLarge {
            bytes: base - max_savings,
            limit,
        });
    }
    let mut lo = 0usize;
    let mut hi = max_len;
    let mut best = 0usize;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if savings_at(mid) >= excess {
            best = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    for d in &mut texts {
        if d.text.len() > best {
            let cut = floor_char_boundary(&d.text, best);
            d.text.truncate(cut);
            d.truncated = true;
        }
    }
    let final_len = effective_len(snap)?;
    if final_len > limit {
        return Err(SnapshotError::TooLarge {
            bytes: final_len,
            limit,
        });
    }
    Ok(())
}

fn collect_display_texts(snap: &mut Snapshot) -> Vec<&mut DisplayText> {
    let mut out = Vec::new();
    for g in &mut snap.goals {
        out.push(&mut g.title);
    }
    for c in &mut snap.cards {
        out.push(&mut c.title);
        out.push(&mut c.lineage_name);
        out.extend(&mut c.hold_reason);
        if let Some(stage) = c.activity.as_mut().and_then(|line| line.stage.as_mut()) {
            collect_message_texts(stage, &mut out);
        }
    }
    for item in snap
        .todo
        .decide_now
        .iter_mut()
        .chain(snap.todo.fyi.iter_mut())
    {
        collect_message_texts(&mut item.title, &mut out);
        if let Some(detail) = &mut item.detail {
            out.push(detail);
        }
    }
    out.extend(snap.phase0.iter_mut().flat_map(phase0_texts));
    out
}

/// What people and the planner wrote for a goal on screens 0 to 3.
fn phase0_texts(s: &mut Phase0Session) -> Vec<&mut DisplayText> {
    let mut out = vec![&mut s.input_text];
    for q in &mut s.questions {
        out.push(&mut q.prompt);
        out.extend(q.options.iter_mut().map(|o| &mut o.text));
        out.extend(q.answer.as_mut().and_then(|a| a.free_text.as_mut()));
    }
    if let Some(bp) = &mut s.blueprint {
        out.push(&mut bp.summary.headline);
        for section in &mut bp.summary.sections {
            out.extend([&mut section.title, &mut section.body]);
        }
        let work = &mut bp.contracts.work;
        out.extend(work.zones.iter_mut().map(|z| &mut z.name));
        out.extend(work.milestones.iter_mut().map(|m| &mut m.goal));
        out.extend(&mut bp.form_label);
        out.extend(bp.skeleton.iter_mut().map(|s| &mut s.purpose));
        if let Some(arena) = &mut bp.arena {
            out.extend([
                &mut arena.question,
                &mut arena.options.0,
                &mut arena.options.1,
            ]);
            out.extend(&mut arena.criteria);
        }
        for asked in bp.requirements.iter_mut().flatten() {
            out.extend(&mut asked.when);
            out.push(&mut asked.expect);
        }
    }
    out.extend(s.prepare.iter_mut().flat_map(|p| &mut p.log_tail));
    let cards = s.plan.iter_mut().flat_map(|p| &mut p.cards);
    out.extend(cards.map(|c| &mut c.title));
    out
}

fn collect_message_texts<'a>(msg: &'a mut MessageRef, out: &mut Vec<&'a mut DisplayText>) {
    for text in msg.text_args.values_mut() {
        out.push(text);
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut i = max_bytes;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn json_str_len(s: &str) -> usize {
    serde_json::to_string(s).map_or(s.len() + 2, |encoded| encoded.len())
}

#[cfg(test)]
#[path = "snapshot_reference.rs"]
mod reference;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::human::wire;

    /// §7.1: nobody paused, and the row says why the queue stands, also once the repository
    /// is as it was again.
    #[test]
    fn a_stop_for_a_changed_repository_is_a_stop_of_its_own_that_says_what_changed() {
        let db = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(db.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let mut facts = EngineFacts::new("run-1", 1.0);
        facts.lease = LeaseState::Held;
        use orch_contract::MessageKey as K;
        for (changes, keys, detail) in [
            (
                vec![
                    "hooks: added pre-commit".to_owned(),
                    "hooks: added pre-push".to_owned(),
                    "main: moved".to_owned(),
                ],
                vec![K::RepoChangeHooks, K::RepoChangeMain],
                Some("hooks: added pre-commit; hooks: added pre-push; main: moved"),
            ),
            (
                vec!["unreadable: no HEAD".to_owned()],
                vec![],
                Some("unreadable: no HEAD"),
            ),
            (vec![], vec![], None),
        ] {
            orch_store::write(&mut conn, |tx| {
                crate::control::stop_for_repository(tx, "R1", &changes, None, 2.0)
                    .map_err(|_| StoreError::Invalid("pause"))
            })
            .unwrap();
            let snap = snapshot(&conn, &facts, 3.0, &mut TodoVersions::new()).unwrap();
            assert_eq!(snap.engine.state, EngineState::Running);
            assert_eq!(snap.engine.paused_reason, None);
            let stop = &snap.engine.stops[0];
            assert_eq!(
                (stop.scope.as_str(), &stop.targets[..]),
                ("repo", &["R1".to_owned()][..])
            );
            let row = &snap.todo.decide_now[0];
            assert_eq!(row.item_id, "resume_scope:R1");
            assert!(row.actions[0].human_only);
            let told = row.repo_changes.as_ref().expect("what changed");
            assert_eq!(told.iter().map(|m| m.key).collect::<Vec<_>>(), keys);
            assert_eq!(row.detail.as_ref().map(|d| d.text()), detail);
        }
    }

    /// What the trimmer does not know, it can neither cut nor count. The few words inside a
    /// message are the engine's own choice.
    #[test]
    fn the_trimmer_knows_every_text_of_a_goal_on_screens_0_to_3() {
        fn left(v: &Value, at: &str, out: &mut Vec<String>) {
            match v {
                Value::Object(fields) => {
                    let text = fields.get("text").and_then(Value::as_str);
                    if fields.contains_key("origin") && text.is_some_and(|t| !t.is_empty()) {
                        out.push(at.to_owned());
                    }
                    for (name, v) in fields.iter().filter(|(name, _)| *name != "text_args") {
                        left(v, &format!("{at}.{name}"), out);
                    }
                }
                Value::Array(items) => items.iter().for_each(|v| left(v, at, out)),
                _ => {}
            }
        }
        let scenario = |raw: &str| -> Phase0Session {
            let scenario: Value = serde_json::from_str(raw).unwrap();
            let mut items = scenario["script"].as_array().unwrap().iter();
            let session = items.find_map(|item| {
                let session = &item["event"]["session"];
                (!session["blueprint"].is_null()).then(|| session.clone())
            });
            serde_json::from_value(session.unwrap()).unwrap()
        };
        let words = |text: &str| DisplayText::new(text, TextOrigin::Model);
        let mut s = scenario(include_str!(
            "../../../orch-mock/scenarios/s1_requirements.json"
        ));
        let with_arena = scenario(include_str!("../../../orch-mock/scenarios/s3_arena.json"));
        let bp = s.blueprint.as_mut().unwrap();
        bp.arena = with_arena.blueprint.unwrap().arena;
        bp.form_label = Some(words("a form"));
        bp.skeleton.push(orch_contract::SkeletonEntry {
            path: "src/a.py".to_owned(),
            kind: orch_contract::SkeletonKind::File,
            purpose: words("a purpose"),
            layer: None,
        });
        assert!(bp.arena.is_some() && bp.requirements.is_some());

        for text in phase0_texts(&mut s) {
            text.text.clear();
        }
        let mut unknown = Vec::new();
        left(&serde_json::to_value(&s).unwrap(), "", &mut unknown);
        assert_eq!(unknown, Vec::<String>::new());
    }

    #[test]
    fn the_room_for_a_live_line_holds_the_longest_one() {
        let verb = ActivityVerb::ALL
            .into_iter()
            .max_by_key(|v| v.as_str().len());
        let object = DisplayText::new("\"".repeat(MAX_OBJECT_BYTES), TextOrigin::External);
        let line = ActivityLine {
            at: 1_765_400_000.123_456_7,
            verb: verb.unwrap(),
            object: Some(object),
            stage: None,
            idle_s: u64::MAX,
            tool_calls: i64::MIN,
        };
        let bytes = serde_json::to_vec(&line).unwrap().len();
        assert!(bytes <= LIVE_LINE_MAX, "{bytes}");
    }

    #[test]
    fn wire_envelope_reserve_matches_max_id_ok_line() {
        let max_id = "a".repeat(64);
        let line = wire::ok_line(&max_id, Value::Null).expect("fits");
        assert_eq!(line.len() - "null".len(), WIRE_ENVELOPE_MAX);
    }

    #[test]
    fn lease_lost_pause_projects_recovery_banner_interrupted_goals_and_v4_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let now = 1_765_400_000.0;

        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/src', '/tmp/can', 'main', ?1)",
                [now - 500.0],
            )?;
            v4::insert_goal_v4(
                tx,
                "G3",
                "R1",
                "demo goal",
                "active",
                "running",
                Some("M1"),
                &[],
                &v4::GoalV4Update {
                    approval_mode: Some("auto"),
                    metric_scoring: None,
                    landing_target: Some("main"),
                    form: Some("cli"),
                    model_override: None,
                    playbook: Some("prototype"),
                },
                now - 400.0,
            )?;
            work::insert_lineage(tx, "L1", "R1", &[], &[], now - 300.0)?;
            let spec = serde_json::json!({"title": "Card 1"});
            work::insert_cards(
                tx,
                &[work::NewCard {
                    id: "C00001",
                    goal_id: "G3",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: "c1",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "ready",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(now - 200.0),
                }],
                now - 200.0,
            )?;
            tx.execute("UPDATE cards SET milestone = 'M1' WHERE id = 'C00001'", [])?;
            tx.execute(
                "INSERT INTO attempts \
                 (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, \
                  started_at, ended_at, outcome) \
                 VALUES ('A1', 'C00001', 'L1', 'build', 'claude-sonnet', 'local', \
                         '1111111111111111111111111111111111111111', \
                         '2222222222222222222222222222222222222222', \
                         ?1, ?2, 'succeeded')",
                (now - 150.0, now - 80.0),
            )?;
            // Record verify vs build ledger tokens: 700 / (700 + 300) = 0.7.
            tx.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
                 VALUES (?1, 'A1', 'gemini-pro', 400, 300, 'verify')",
                [now - 100.0],
            )?;
            tx.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, role_tag) \
                 VALUES (?1, 'A1', 'claude-sonnet', 200, 100, 'build')",
                [now - 90.0],
            )?;
            // Persist lease_lost pause in kv.
            orch_store::write::kv_set(
                tx,
                PAUSE_KV_KEY,
                &serde_json::json!({"paused": true, "since": now - 10.0, "reason": "lease_lost"}),
                now - 10.0,
            )?;
            Ok(())
        })
        .unwrap();

        let mut facts = EngineFacts::new("run-rec", now - 50.0);
        facts.lease = LeaseState::Held;
        let mut versions = TodoVersions::new();
        let snap = snapshot(&conn, &facts, now, &mut versions).unwrap();

        assert_eq!(snap.engine.state, EngineState::Paused);
        assert_eq!(snap.engine.paused_reason.as_deref(), Some("lease_lost"));
        assert!(
            snap.todo
                .decide_now
                .iter()
                .all(|t| t.kind != orch_contract::TodoKind::ResumePause),
            "lease_lost pause must use RecoveryBanner instead of ResumePause todo row"
        );
        let rec = snap.recovery.expect("expected RecoveryBanner");
        assert_eq!(rec.cause, "lease_lost");
        assert_eq!(rec.goal_ids, vec!["G3"]);
        assert_eq!(rec.cards_left, 1);

        let g3 = &snap.goals[0];
        assert!(g3.interrupted);
        assert_eq!(g3.playbook, PlaybookKind::Prototype);
        assert_eq!(g3.approval_mode, orch_contract::ApprovalMode::Auto);
        assert_eq!(g3.landing_target, LandingTarget::Main);
        assert_eq!(g3.form, Some(ArtifactForm::Cli));
        assert!((g3.verify_share.actual.unwrap() - 0.7).abs() < 1e-9);

        let c1 = &snap.cards[0];
        assert_eq!(c1.milestone, Some(Milestone::M1));
        assert_eq!(c1.playbook, PlaybookKind::Prototype);

        // Full stop overrides lease_lost pause -> human reason, no RecoveryBanner.
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO stops (scope, target, created_at) VALUES ('all', NULL, ?1)",
                [now + 1.0],
            )?;
            Ok(())
        })
        .unwrap();
        let snap_stop = snapshot(&conn, &facts, now + 1.0, &mut versions).unwrap();
        assert_eq!(snap_stop.engine.paused_reason.as_deref(), Some("human"));
        assert!(snap_stop.recovery.is_none());
        assert!(!snap_stop.goals[0].interrupted);
    }

    #[test]
    fn preview_ready_checks_latest_non_empty_goal_m1_bundle_only() {
        let now = 1_765_400_500.0;
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/src', '/tmp/can', 'main', ?1)",
                [now - 500.0],
            )?;
            work::insert_goal(
                tx,
                &work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "cli goal",
                    state: "active",
                    milestone: Some("M1"),
                    allowed_effects: &[],
                    created_at: Some(now - 400.0),
                },
                now - 400.0,
            )?;
            tx.execute_batch(
                "INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at) \
                     VALUES ('L1', 'R1', '[]', '[]', 1, 1); \
                 INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                     milestone, created_at, updated_at) \
                     VALUES ('C1', 'G1', 'R1', 'L1', 'cli', 'code', '{}', 'merged', 'M1', 1, 1); \
                 INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at, \
                     merged_at) VALUES ('M1', 'R1', 'C1', 'merged', 1, 1, 1);",
            )?;
            // 1. Empty M1 bundle (no artifacts) must NOT mark preview_ready.
            tx.execute(
                "INSERT INTO proof_bundles (id, goal_id, card_id, milestone, sha, playbook, \
                 unexercised_json, created_at) \
                 VALUES ('PB0', 'G1', NULL, 'M1', '1111111111111111111111111111111111111111', \
                         'feature', '[]', ?1)",
                [now - 300.0],
            )?;
            Ok(())
        })
        .unwrap();

        let facts = EngineFacts::new("run-m1", now - 50.0);
        let mut versions = TodoVersions::new();
        let snap0 = snapshot(&conn, &facts, now, &mut versions).unwrap();
        assert!(!snap0.goals[0].preview_ready, "empty bundle is not ready");

        // 2. Newer bundle with passing required artifact -> preview_ready = true.
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO proof_bundles (id, goal_id, card_id, milestone, sha, playbook, \
                 unexercised_json, created_at) \
                 VALUES ('PB1', 'G1', NULL, 'M1', '2222222222222222222222222222222222222222', \
                         'feature', '[]', ?1)",
                [now - 200.0],
            )?;
            tx.execute(
                "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json, how_json, \
                 required, status, flaky, sha, created_at) \
                 VALUES ('PB1', 'p1', 'cli_transcript', '{}', '{}', 1, 'pass', 0, \
                         '2222222222222222222222222222222222222222', ?1)",
                [now - 200.0],
            )?;
            Ok(())
        })
        .unwrap();
        let snap1 = snapshot(&conn, &facts, now + 1.0, &mut versions).unwrap();
        assert!(snap1.goals[0].preview_ready);

        // 3. Even newer bundle with failing required artifact -> preview_ready drops to false.
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO proof_bundles (id, goal_id, card_id, milestone, sha, playbook, \
                 unexercised_json, created_at) \
                 VALUES ('PB2', 'G1', NULL, 'M1', '3333333333333333333333333333333333333333', \
                         'feature', '[]', ?1)",
                [now - 100.0],
            )?;
            tx.execute(
                "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json, how_json, \
                 required, status, flaky, sha, created_at) \
                 VALUES ('PB2', 'p1', 'cli_transcript', '{}', '{}', 1, 'fail', 0, \
                         '3333333333333333333333333333333333333333', ?1)",
                [now - 100.0],
            )?;
            Ok(())
        })
        .unwrap();
        let snap2 = snapshot(&conn, &facts, now + 2.0, &mut versions).unwrap();
        assert!(
            !snap2.goals[0].preview_ready,
            "newer failing bundle must override earlier pass"
        );

        // 4. Newer flaky required artifact also keeps preview_ready = false.
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO proof_bundles (id, goal_id, card_id, milestone, sha, playbook, \
                 unexercised_json, created_at) \
                 VALUES ('PB3', 'G1', NULL, 'M1', '4444444444444444444444444444444444444444', \
                         'feature', '[]', ?1)",
                [now - 50.0],
            )?;
            tx.execute(
                "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json, how_json, \
                 required, status, flaky, sha, created_at) \
                 VALUES ('PB3', 'p1', 'cli_transcript', '{}', '{}', 1, 'pass', 1, \
                         '4444444444444444444444444444444444444444', ?1)",
                [now - 50.0],
            )?;
            Ok(())
        })
        .unwrap();
        let snap3 = snapshot(&conn, &facts, now + 3.0, &mut versions).unwrap();
        assert!(
            !snap3.goals[0].preview_ready,
            "flaky required artifact must not mark preview_ready"
        );

        // 5. Latest bundle re-passes required (even with optional fail) -> preview_ready = true.
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO proof_bundles (id, goal_id, card_id, milestone, sha, playbook, \
                 unexercised_json, created_at) \
                 VALUES ('PB4', 'G1', NULL, 'M1', '5555555555555555555555555555555555555555', \
                         'feature', '[]', ?1)",
                [now - 10.0],
            )?;
            tx.execute(
                "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json, how_json, \
                 required, status, flaky, sha, created_at) \
                 VALUES ('PB4', 'p1', 'cli_transcript', '{}', '{}', 1, 'pass', 0, \
                         '5555555555555555555555555555555555555555', ?1)",
                [now - 10.0],
            )?;
            tx.execute(
                "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json, how_json, \
                 required, status, flaky, sha, created_at) \
                 VALUES ('PB4', 'p2', 'cli_transcript', '{}', '{}', 0, 'fail', 0, \
                         '5555555555555555555555555555555555555555', ?1)",
                [now - 10.0],
            )?;
            Ok(())
        })
        .unwrap();
        let snap4 = snapshot(&conn, &facts, now + 4.0, &mut versions).unwrap();
        assert!(snap4.goals[0].preview_ready);
    }
}
