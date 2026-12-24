//! A status report contains contract fields only. In particular, neither
//! branch serializes the snapshot, worker text or the local manager view.
use super::{endpoint_exists, human_socket, invalid, now};
use crate::{ClientError, local, socket};
use orch_contract::{
    ApprovalMode, CONTRACT_VERSION, CardState, Counters, EngineHealth, EngineState, GoalPhase,
    GoalStatus, JudgeDiversity, LeaseState, Locale, Modes, PlaybookKind, RunMode, Snapshot,
    StalledCard, StatusJson, StopState, TargetRef, TodoBrief, TodoKind, Urgency,
    ids::{self, Kind},
};
use orch_store::{Connection, read};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::Path,
};

/// One `orch status` result. A missing installation has no JSON document.
#[derive(Debug)]
pub struct StatusReport {
    pub status: Option<StatusJson>,
    online: bool,
}

impl StatusReport {
    /// DESIGN §22.4: 0 for a manager response, 3 for a local database,
    /// 4 when there is no database.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        if self.online {
            0
        } else if self.status.is_some() {
            3
        } else {
            4
        }
    }

    /// Return a compact single document, without a trailing newline.
    ///
    /// # Errors
    /// Invalid numeric or other non-serializable contract data.
    pub fn to_json(&self) -> Result<Option<String>, ClientError> {
        self.status
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| invalid())
    }
}

/// Read the manager once, or an existing private installation when no manager
/// is listening. Never create an installation, run migrations or take a lease.
///
/// # Errors
/// A refusal, invalid response or invalid local store stops the operation.
pub fn status(root: &Path) -> Result<StatusReport, ClientError> {
    if endpoint_exists(root)?
        && let Some(snapshot) = socket::status_snapshot(&human_socket(root))?
    {
        return Ok(StatusReport {
            status: Some(live(snapshot)),
            online: true,
        });
    }
    let status = match root.join("orch.db").symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(invalid()),
        Ok(_) => Some(local::read_transaction(root, |tx, _| offline(tx, now()?))?),
    };
    Ok(StatusReport {
        status,
        online: false,
    })
}

pub(super) fn live(state: Snapshot) -> StatusJson {
    // The snapshot bounds completed cards only. All held cards are present,
    // including holds outside a milestone. Totals come from the goal itself.
    let mut held = HashMap::new();
    let mut stalled = Vec::new();
    for card in state.cards {
        if card.state == CardState::Held {
            *held.entry(card.goal_id.clone()).or_insert(0) += 1;
        }
        if let Some(stall) = card.stall {
            stalled.push(StalledCard {
                goal_id: card.goal_id,
                card_id: card.card_id,
                stall,
                retry_at: card.retry_at,
            });
        }
    }
    let goals = state
        .goals
        .into_iter()
        .map(|g| GoalStatus {
            held: held.get(&g.goal_id).copied().unwrap_or_default(),
            goal_id: g.goal_id,
            phase: g.phase,
            playbook: g.playbook,
            cards_total: g.cards_total,
            cards_merged: g.cards_merged,
        })
        .collect();
    let todo = state
        .todo
        .decide_now
        .into_iter()
        .chain(state.todo.fyi)
        .map(|t| TodoBrief {
            item_id: t.item_id,
            kind: t.kind,
            urgency: t.urgency,
            target: t.target,
        })
        .collect();
    StatusJson {
        contract_version: state.contract_version,
        at: state.at,
        engine: state.engine,
        modes: state.modes,
        counters: state.counters,
        limits: state.limits,
        goals,
        todo,
        stalled: (!stalled.is_empty()).then_some(stalled),
    }
}

fn decision(kind: TodoKind, subject: &str, target: Option<TargetRef>) -> TodoBrief {
    TodoBrief {
        item_id: format!("{}:{subject}", kind.as_str()),
        kind,
        urgency: Urgency::DecideNow,
        target,
    }
}

fn checked<T, E>(result: Result<T, E>) -> Result<T, ClientError> {
    result.map_err(|_| invalid())
}

// V1-V3 persist the v4 goal states, counts and decisions, but no UX cursor,
// lease or live settings. Use the same initial modes as the foreground view.
pub(super) fn offline(conn: &Connection, at: f64) -> Result<StatusJson, ClientError> {
    let mut goals = Vec::new();
    let mut index = HashMap::new();
    for row in checked(read::list_goals(conn, None, None))? {
        checked(ids::parse_id(&row.id, Some(Kind::Goal)))?;
        let phase = match row.state.as_str() {
            "needs_cards" => GoalPhase::Planning,
            "active" => GoalPhase::Running,
            "done" => GoalPhase::Done,
            "cancelled" => GoalPhase::Cancelled,
            _ => return Err(invalid()),
        };
        index.insert(row.id.clone(), goals.len());
        goals.push(GoalStatus {
            goal_id: row.id,
            phase,
            playbook: PlaybookKind::Feature,
            cards_total: 0,
            cards_merged: 0,
            held: 0,
        });
    }

    let mut todo = Vec::new();
    let mut held_lineages = HashSet::new();
    let mut held = 0;
    let mut judging = 0;
    // Only identifiers and state are needed. Avoid decoding card specs and
    // event payloads for the lifetime of an installation on this short path.
    let mut cards = checked(conn.prepare(
        "SELECT c.id,c.goal_id,c.state,c.lineage_id,l.held
         FROM cards c LEFT JOIN lineages l ON c.lineage_id=l.id ORDER BY c.rowid",
    ))?;
    let mut rows = checked(cards.query([]))?;
    while let Some(row) = checked(rows.next())? {
        let goal: String = checked(row.get(1))?;
        let goal = &mut goals[*index.get(&goal).ok_or_else(invalid)?];
        let raw: String = checked(row.get(2))?;
        let state: CardState = checked(serde_json::from_value(raw.into()))?;
        goal.cards_total += 1;
        goal.cards_merged += i64::from(state == CardState::Merged);
        judging += i64::from(state == CardState::Judging);
        if state != CardState::Held {
            continue;
        }
        goal.held += 1;
        held += 1;
        let (kind, id) = if checked(row.get::<_, bool>(4))? {
            let lineage: String = checked(row.get(3))?;
            if !held_lineages.insert(lineage.clone()) {
                continue;
            }
            (Kind::Lineage, lineage)
        } else {
            (Kind::Card, checked(row.get::<_, String>(0))?)
        };
        let target = checked(TargetRef::new(kind, &id))?;
        todo.push(decision(TodoKind::Unhold, &id, Some(target)));
    }

    let mut stops = Vec::new();
    for stop in checked(read::active_stops(conn))? {
        let kind = match (stop.scope.as_str(), stop.target.as_deref()) {
            ("all", None) => TodoKind::ResumeAll,
            ("card", Some(id)) => {
                checked(ids::parse_id(id, Some(Kind::Card)))?;
                TodoKind::ResumeScope
            }
            ("offering" | "vendor", Some(id))
                if (1..=128).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b)) =>
            {
                TodoKind::ResumeScope
            }
            _ => return Err(invalid()),
        };
        todo.push(decision(kind, &stop.id.to_string(), None));
        stops.push(StopState {
            scope: stop.scope,
            targets: stop.target.into_iter().collect(),
            since: stop.created_at,
        });
    }
    if let Some((repo, since)) = local::repository_stop(conn)? {
        let target = checked(TargetRef::new(Kind::Repo, &repo))?;
        todo.push(decision(TodoKind::ResumeScope, &repo, Some(target)));
        stops.push(StopState {
            scope: "repo".into(),
            targets: vec![repo],
            since,
        });
    }
    let paused = local::paused(conn)?;
    let day_start: f64 = checked(conn.query_row(
        "SELECT CAST(strftime('%s',?,'unixepoch','localtime','start of day','utc') AS REAL)",
        [at],
        |r| r.get(0),
    ))?;
    let merged_today = checked(read::merged_since(conn, day_start))?;
    let (merge_queue, running, pause_event): (i64, i64, bool) = checked(conn.query_row(
        "SELECT count(*) FILTER (WHERE status IN ('queued','committing')),
                (SELECT count(*) FROM attempts WHERE ended_at IS NULL),
                EXISTS (SELECT 1 FROM (SELECT kind FROM events ORDER BY n DESC LIMIT 1000)
                          WHERE kind='paused')
         FROM merges",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ))?;
    if paused && pause_event {
        todo.push(decision(TodoKind::ResumePause, "all", None));
    }
    Ok(StatusJson {
        contract_version: CONTRACT_VERSION.into(),
        at,
        engine: EngineHealth {
            state: EngineState::Offline,
            run_id: String::new(),
            started_at: None,
            heartbeat_age_s: None,
            lease: LeaseState::NotUsed,
            stops,
            paused_reason: paused.then(|| "human".into()),
        },
        modes: Modes {
            run_mode: RunMode::Foreground,
            judge_diversity: JudgeDiversity::None,
            approval_default: ApprovalMode::ReviewImportant,
            // The settings are the manager's to read: this is what they start with (§32.2).
            locale: Locale::of_system(std::env::var("LANG").ok().as_deref()),
            onboarding_tier: 1,
            human_reserve_pct: 20,
        },
        counters: Counters {
            merged_today,
            running,
            judging,
            merge_queue,
            held,
            waiting_human: todo.len() as i64,
        },
        goals,
        limits: vec![],
        todo,
        // Why a card does not move depends on what runs now, which only a running engine knows.
        stalled: None,
    })
}
