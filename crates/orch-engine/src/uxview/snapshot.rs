//! The engine's health, the counters, the goal rows and the card rows (DESIGN.md §27.3), read
//! from schema 1 to 3 with read-only queries.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use orch_contract::{
    BriefingScope, CONTRACT_VERSION, CardRow, CardState, CommanderState, CommanderView, Counters,
    DisplayText, EngineHealth, EngineState, GoalPhase, GoalRow, HoldBrief, HoldKind, LandingTarget,
    LeaseState, MessageRef, OrchestrationView, PlaybookKind, Snapshot, StopState, TextOrigin,
    VerifyShare,
};
use orch_store::read::{self, AttemptRow, CardFilter, LineageRow, StopRow};
use orch_store::{Connection, StoreError, notices, work};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::todo::{self, HoldRow, Inputs};
use super::{EngineFacts, TodoVersions, day_start, shown};
use crate::control::PAUSE_KV_KEY;
use crate::human::wire::MAX_MESSAGE_BYTES;
use crate::model::{GoalState, parse_kind};

/// §27.1: a snapshot holds every unfinished card and the most recently merged ones.
pub const RECENT_MERGED: usize = 20;

/// Worst-case byte overhead of `wire::ok_line` around `result` (`{"id":"<64B>","ok":true,"result":,"v":1}\n`).
const WIRE_ENVELOPE_MAX: usize = 100;
const MAX_SNAPSHOT_BYTES: usize = MAX_MESSAGE_BYTES - WIRE_ENVELOPE_MAX;
/// Worst-case JSON digit width of an `i64` (`-9223372036854775808`), reserved for `Snapshot.seq`
/// and each `TodoItem.version` so bumping `seq` or stamping versions never invalidates the wire
/// budget or causes a feed snapshot to diverge from a freshly built snapshot.
const MAX_I64_DIGITS: usize = 20;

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
/// if the snapshot cannot fit inside [`MAX_MESSAGE_BYTES`] even with every `DisplayText` empty.
pub fn snapshot(
    conn: &Connection,
    facts: &EngineFacts,
    now: f64,
    versions: &mut TodoVersions,
) -> Result<Snapshot, SnapshotError> {
    let stops = read::active_stops(conn)?;
    let paused_since = paused_since(conn, facts)?;
    let all = read::list_cards(conn, CardFilter::default())?;
    let cards: Vec<Card<'_>> = all.iter().filter_map(Card::of).collect();
    let goals = read::list_goals(conn, None, None)?;
    let running: HashMap<String, AttemptRow> = read::list_running_attempts(conn)?
        .into_iter()
        .map(|a| (a.card_id.clone(), a))
        .collect();
    let snap_briefings = super::briefing::load_snapshot_briefings(conn)?;
    // Every goal this program can read: §27.1 bounds only the cards, and no event removes a goal
    // (§27.6), so a goal a snapshot has stays in every later one.
    let goal_rows: Vec<GoalRow> = goals
        .iter()
        .filter_map(|g| {
            Some(goal_row(
                g,
                GoalState::parse(&g.state)?,
                &cards,
                facts,
                snap_briefings.latest_goal_briefings.get(&g.id).cloned(),
            ))
        })
        .collect();
    let listed: BTreeSet<&str> = goal_rows.iter().map(|g| g.goal_id.as_str()).collect();
    // Filter to readable goals before taking the RECENT_MERGED window so an unreadable goal's
    // merged card never displaces a visible one, then derive every count and row from those.
    let listed_cards: Vec<&Card<'_>> = cards
        .iter()
        .filter(|c| listed.contains(c.row.goal_id.as_str()))
        .collect();
    let merged = recent_merged(&listed_cards);
    let shown: Vec<&Card<'_>> = listed_cards
        .into_iter()
        .filter(|c| !c.done() || merged.contains(c.row.id.as_str()))
        .collect();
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
    let holds = holds(conn, &shown, &lineages)?;
    let card_rows: Vec<CardRow> = shown
        .iter()
        .map(|c| {
            let lineage = lineages
                .get(c.row.lineage_id.as_str())
                .and_then(Option::as_ref);
            card_row(c, running.get(&c.row.id), lineage, now)
        })
        .collect();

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
    let pending_skills = crate::skills::pending_summary(conn)?;
    let todo = todo::board(&Inputs {
        stops: &stops,
        paused_since,
        holds,
        notices: &notices,
        cards: &shown_ids,
        pending_apply: facts.pending_apply.as_ref(),
        unread_briefings: unread_goal_briefings,
        pending_skills,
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
    let mut snap = Snapshot {
        contract_version: CONTRACT_VERSION.to_owned(),
        run_id: facts.run_id.clone(),
        seq: facts.seq,
        at: now,
        modes: facts.modes.clone(),
        engine: engine(facts, &stops, paused_since.is_some()),
        orchestration: orchestration(facts),
        counters,
        limits: crate::quota::derive_limit_rows(conn, &facts.quota_accounts, now)?,
        places: Vec::new(),
        goals: goal_rows,
        cards: card_rows,
        todo,
        phase0: Vec::new(),
        recovery: None,
        banners: super::briefing::unread_banners(&snap_briefings.unread),
        unread_briefings: super::briefing::unread_count(&snap_briefings.unread),
    };
    fit_wire_limit(&mut snap)?;
    todo::stamp_board(&mut snap.todo, versions);
    Ok(snap)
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

    fn done(&self) -> bool {
        matches!(self.state, CardState::Merged | CardState::Cancelled)
    }
}

/// A contract enum from the text the store keeps.
fn text_enum<T: DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_value(Value::String(text.to_owned())).ok()
}

/// The ids of the [`RECENT_MERGED`] cards merged last.
fn recent_merged<'a>(cards: &[&Card<'a>]) -> BTreeSet<&'a str> {
    let mut merged: Vec<&Card<'a>> = cards
        .iter()
        .copied()
        .filter(|c| c.state == CardState::Merged)
        .collect();
    // Later updates first; insertion order breaks ties, the later card first.
    merged.reverse();
    merged.sort_by(|a, b| b.row.updated_at.total_cmp(&a.row.updated_at));
    merged
        .into_iter()
        .take(RECENT_MERGED)
        .map(|c| c.row.id.as_str())
        .collect()
}

/// Whether the queue is paused and since when. A value from before the pause kept its time
/// (v4 stored `true`) reads as paused since the manager started.
fn paused_since(conn: &Connection, facts: &EngineFacts) -> Result<Option<f64>, StoreError> {
    if !crate::control::paused(conn)? {
        return Ok(None);
    }
    let since = read::kv_get(conn, PAUSE_KV_KEY)?
        .as_ref()
        .and_then(|v| v.get("since"))
        .and_then(Value::as_f64);
    Ok(Some(since.or(facts.started_at).unwrap_or(0.0)))
}

/// §27.3 `EngineHealth`: a full stop or a queue pause the person set reads as paused for the
/// person, a lost foreground lease as paused for it (Mock rules D2).
fn engine(facts: &EngineFacts, stops: &[StopRow], paused: bool) -> EngineHealth {
    let human = paused || stops.iter().any(|s| s.scope == "all");
    let reason = if human {
        Some("human")
    } else if facts.lease == LeaseState::Lost {
        Some("lease_lost")
    } else {
        None
    };
    let state = match (facts.state, reason) {
        (EngineState::Running, Some(_)) => EngineState::Paused,
        (state, _) => state,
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
            .collect(),
        paused_reason: (state == EngineState::Paused)
            .then_some(reason)
            .flatten()
            .map(str::to_owned),
    }
}

/// Before routes and the ledger are read (α15): no commander, roles or workers, and no
/// measured verify share.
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

/// Schema 3 goal states as the v5 phases they stand for: a goal waiting for a card file is
/// planning.
fn phase(state: GoalState) -> GoalPhase {
    match state {
        GoalState::NeedsCards => GoalPhase::Planning,
        GoalState::Active => GoalPhase::Running,
        GoalState::Done => GoalPhase::Done,
        GoalState::Cancelled => GoalPhase::Cancelled,
    }
}

fn goal_row(
    g: &read::GoalRow,
    state: GoalState,
    cards: &[Card<'_>],
    facts: &EngineFacts,
    briefing_id: Option<String>,
) -> GoalRow {
    let mine = cards.iter().filter(|c| c.row.goal_id == g.id);
    let total = mine.clone().count();
    let merged = mine.filter(|c| c.state == CardState::Merged).count();
    GoalRow {
        goal_id: g.id.clone(),
        repo_id: g.repo_id.clone(),
        title: shown(
            g.prompt.lines().next().unwrap_or_default(),
            TextOrigin::Human,
        ),
        phase: phase(state),
        approval_mode: facts.modes.approval_default,
        metric_scoring: None,
        landing_target: LandingTarget::Branch,
        form: None,
        playbook: PlaybookKind::Feature,
        verify_share: VerifyShare {
            target: facts.verify_share_target,
            actual: None,
        },
        milestones: Vec::new(),
        cards_total: i64::try_from(total).unwrap_or(i64::MAX),
        cards_merged: i64::try_from(merged).unwrap_or(i64::MAX),
        started_at: g.created_at,
        updated_at: g.updated_at,
        interrupted: false,
        preview_ready: false,
        briefing_id,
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
/// it), and one per card held as blocked.
fn holds<'a>(
    conn: &Connection,
    cards: &[&Card<'a>],
    lineages: &HashMap<&str, Option<LineageRow>>,
) -> Result<Vec<HoldRow<'a>>, StoreError> {
    let mut struck: BTreeMap<&str, Vec<&'a read::CardRow>> = BTreeMap::new();
    let mut rows = Vec::new();
    for c in cards.iter().filter(|c| c.state == CardState::Held) {
        let lineage = lineages
            .get(c.row.lineage_id.as_str())
            .and_then(Option::as_ref);
        match hold_kind(c.row, lineage) {
            HoldKind::Strikes => struck.entry(&c.row.lineage_id).or_default().push(c.row),
            HoldKind::Blocked => rows.push(HoldRow {
                card: c.row,
                blocked: true,
                strikes: 0,
            }),
            _ => {}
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
        rows.push(HoldRow {
            card,
            blocked: false,
            strikes,
        });
    }
    Ok(rows)
}

/// §27.3 `CardRow`. Only a running card shows its attempt; the model, milestone and activity
/// come with schema 4 (α13, α15).
fn card_row(
    c: &Card<'_>,
    attempt: Option<&AttemptRow>,
    lineage: Option<&LineageRow>,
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
    CardRow {
        card_id: row.id.clone(),
        goal_id: row.goal_id.clone(),
        lineage_id: row.lineage_id.clone(),
        lineage_name: shown(&row.slug, TextOrigin::Model),
        title: shown(title, TextOrigin::Model),
        kind: parse_kind(&row.kind).expect("Card::of checked the kind"),
        playbook: PlaybookKind::Feature,
        milestone: None,
        state: c.state,
        activity: None,
        attempt_id: attempt.map(|a| a.id.clone()),
        attempt_mode: None,
        arena_peer: None,
        one_way: Vec::new(),
        route: attempt.map(|a| a.offering_id.clone()),
        model: None,
        place: attempt.map(|a| a.host_id.clone()),
        elapsed_s: attempt.map(|a| elapsed(now, a.started_at)),
        hold,
    }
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

/// Trim long `DisplayText` values evenly (at UTF-8 char boundaries, marking `truncated = true`)
/// so the snapshot fits inside [`MAX_MESSAGE_BYTES`] together with the `wire::ok_line` envelope
/// while keeping every goal id (§27.1). Reserves worst-case `i64` widths for `seq` and every
/// `TodoItem.version` so later sequence growth and version stamping never exceed the wire limit
/// or change truncation decisions.
fn fit_wire_limit(snap: &mut Snapshot) -> Result<(), SnapshotError> {
    let base = effective_len(snap)?;
    if base <= MAX_SNAPSHOT_BYTES {
        return Ok(());
    }
    let excess = base - MAX_SNAPSHOT_BYTES;
    let mut texts = collect_display_texts(snap);
    let max_len = texts.iter().map(|d| d.text.len()).max().unwrap_or(0);
    if max_len == 0 {
        return Err(SnapshotError::TooLarge {
            bytes: base,
            limit: MAX_SNAPSHOT_BYTES,
        });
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
            limit: MAX_SNAPSHOT_BYTES,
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
    if final_len > MAX_SNAPSHOT_BYTES {
        return Err(SnapshotError::TooLarge {
            bytes: final_len,
            limit: MAX_SNAPSHOT_BYTES,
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
mod tests {
    use super::*;
    use crate::human::wire;

    #[test]
    fn wire_envelope_reserve_matches_max_id_ok_line() {
        let max_id = "a".repeat(64);
        let line = wire::ok_line(&max_id, Value::Null).expect("fits");
        assert_eq!(line.len() - "null".len(), WIRE_ENVELOPE_MAX);
    }
}
