//! The engine's health, the counters, the goal rows and the card rows (DESIGN.md §27.3), read
//! from schema 1 to 3 with read-only queries.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use orch_contract::{
    CONTRACT_VERSION, CardRow, CardState, CommanderState, CommanderView, Counters, EngineHealth,
    EngineState, GoalPhase, GoalRow, HoldBrief, HoldKind, LandingTarget, LeaseState,
    OrchestrationView, PlaybookKind, Snapshot, StopState, TextOrigin, VerifyShare,
};
use orch_store::read::{self, AttemptRow, CardFilter, LineageRow, StopRow};
use orch_store::{Connection, StoreError, notices, work};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::todo::{self, HoldRow, Inputs};
use super::{EngineFacts, TodoVersions, day_start, shown};
use crate::control::PAUSE_KV_KEY;
use crate::model::{GoalState, parse_kind};

/// §27.1: a snapshot holds every unfinished card and the most recently merged ones.
pub const RECENT_MERGED: usize = 20;

/// Build the snapshot at `now`. `versions` keeps the to-do rows' versions between calls of
/// one manager run.
///
/// # Errors
/// A database failure, or a stored JSON value that does not parse.
pub fn snapshot(
    conn: &Connection,
    facts: &EngineFacts,
    now: f64,
    versions: &mut TodoVersions,
) -> Result<Snapshot, StoreError> {
    let stops = read::active_stops(conn)?;
    let paused_since = paused_since(conn, facts)?;
    let all = read::list_cards(conn, CardFilter::default())?;
    let cards: Vec<Card<'_>> = all.iter().filter_map(Card::of).collect();
    let goals = read::list_goals(conn, None, None)?;
    let running: HashMap<String, AttemptRow> = read::list_running_attempts(conn)?
        .into_iter()
        .map(|a| (a.card_id.clone(), a))
        .collect();
    // The cards shown (§27.1) whose goal this program can read, then every count and row
    // from those, so that no counter or to-do row names a card the snapshot lacks.
    let merged = recent_merged(&cards);
    let visible: Vec<&Card<'_>> = cards
        .iter()
        .filter(|c| !c.done() || merged.contains(c.row.id.as_str()))
        .collect();
    let open: BTreeSet<&str> = visible.iter().map(|c| c.row.goal_id.as_str()).collect();
    let goal_rows: Vec<GoalRow> = goals
        .iter()
        .filter_map(|g| {
            let state = GoalState::parse(&g.state)?;
            let live = matches!(state, GoalState::NeedsCards | GoalState::Active);
            (live || open.contains(g.id.as_str())).then(|| goal_row(g, state, &cards, facts))
        })
        .collect();
    let listed: BTreeSet<&str> = goal_rows.iter().map(|g| g.goal_id.as_str()).collect();
    let shown: Vec<&Card<'_>> = visible
        .into_iter()
        .filter(|c| listed.contains(c.row.goal_id.as_str()))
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
    let todo = todo::board(
        &Inputs {
            stops: &stops,
            paused_since,
            holds,
            notices: &notices,
            cards: &shown_ids,
        },
        versions,
    );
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
    Ok(Snapshot {
        contract_version: CONTRACT_VERSION.to_owned(),
        run_id: facts.run_id.clone(),
        seq: facts.seq,
        at: now,
        modes: facts.modes.clone(),
        engine: engine(facts, &stops, paused_since.is_some()),
        orchestration: orchestration(facts),
        counters,
        limits: Vec::new(),
        places: Vec::new(),
        goals: goal_rows,
        cards: card_rows,
        todo,
        phase0: Vec::new(),
        recovery: None,
        banners: Vec::new(),
        unread_briefings: 0,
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

    fn done(&self) -> bool {
        matches!(self.state, CardState::Merged | CardState::Cancelled)
    }
}

/// A contract enum from the text the store keeps.
fn text_enum<T: DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_value(Value::String(text.to_owned())).ok()
}

/// The ids of the [`RECENT_MERGED`] cards merged last.
fn recent_merged<'a>(cards: &[Card<'a>]) -> BTreeSet<&'a str> {
    let mut merged: Vec<&Card<'a>> = cards
        .iter()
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
        briefing_id: None,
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
    for (lineage_id, held) in struck {
        let last = work::open_strikes(conn, lineage_id)?
            .into_iter()
            .filter_map(|s| s.card_id)
            .next_back();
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
