//! Orchestration status view (`ux_query("orchestration")`, DESIGN.md §27.3).
//!
//! Derives live per-role running attempt counts, running worker counts by model,
//! and actual verification token share from the store without mutating state.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use orch_contract::{
    ActivityVerb, CardState, CommanderState, CommanderView, MessageKey, ModelCount, ModelInfo,
    OrchestrationView, RoleRouteView, RouteSkip, VerifyShare,
};
use orch_store::read::{self, AttemptRow, StopRow};
use orch_store::routes::Unavailable;
use orch_store::{Connection, StoreError, v4, work};

use super::diagnosis::{OfferingMeta, load_offerings_map, model_info_for_attempt};
use super::settings::message;
use super::snapshot::SnapshotError;
use super::{DEFAULT_VERIFY_SHARE_TARGET, EngineFacts, verify_share_actual};
use crate::manager::applied;
use crate::manager::chosen::{self, Chosen, Subject};
use crate::manager::logins::waits_for_login;
use crate::policy::control::ControlConfig;
use crate::router::{Offering, lacks_cross_verifier};

/// The routes the store knows and the attempts that run on them, read once for the card rows
/// and the orchestration view of one snapshot.
pub(super) struct Routes {
    pub(super) offerings: HashMap<String, OfferingMeta>,
    pub running: Vec<(AttemptRow, ModelInfo)>,
}

impl Routes {
    pub(super) fn load(conn: &Connection) -> Result<Self, StoreError> {
        let offerings = load_offerings_map(conn)?;
        let has_v4 = orch_store::user_version(conn)? >= 4;
        let mut running = Vec::new();
        for attempt in read::list_running_attempts(conn)? {
            let reported: Option<String> = if has_v4 {
                conn.query_row(
                    "SELECT reported_model FROM attempts WHERE id = ?1",
                    [&attempt.id],
                    |r| r.get(0),
                )?
            } else {
                None
            };
            let model = model_info_for_attempt(
                &attempt.offering_id,
                offerings.get(&attempt.offering_id),
                reported,
                attempt.served_model.clone(),
                &[],
            );
            running.push((attempt, model));
        }
        Ok(Self { offerings, running })
    }

    /// The model `offering` gives `role`: as its newest running attempt there knows it, else
    /// as it last served it to anyone since the routes were applied (`served`).
    pub(super) fn model(
        &self,
        role: &str,
        offering: &str,
        served: &HashMap<String, String>,
    ) -> ModelInfo {
        self.running
            .iter()
            .rev()
            .find(|(a, _)| a.role == role && a.offering_id == offering)
            .map_or_else(
                || {
                    model_info_for_attempt(
                        offering,
                        self.offerings.get(offering),
                        None,
                        served.get(offering).cloned(),
                        &[],
                    )
                },
                |(_, model)| model.clone(),
            )
    }

    fn vendor(&self, offering: &str) -> Option<String> {
        Some(self.offerings.get(offering)?.model_vendor.clone())
    }

    /// Why `offering` takes no work now, as the manager chooses routes
    /// (`manager::engine::offering_available`). A full stop is the engine's state, not a
    /// route's.
    fn skipped(&self, offering: &str, stops: &[StopRow], off: &Unavailable) -> Option<MessageKey> {
        let meta = self.offerings.get(offering)?;
        let stopped = stops.iter().any(|s| {
            let target = s.target.as_deref();
            (s.scope == "offering" && target == Some(offering))
                || (s.scope == "vendor" && target == Some(&meta.model_vendor))
        });
        if stopped {
            return Some(MessageKey::RouteSkipTurnedOff);
        }
        if let Some(reason) = &meta.disabled {
            return Some(if waits_for_login(reason) {
                MessageKey::RouteSkipLoginNeeded
            } else {
                MessageKey::RouteSkipTurnedOff
            });
        }
        // Bought credits carry the account on.
        if off.used_up(&meta.limit_owner, &meta.model) && !off.credits.contains(&meta.limit_owner) {
            return Some(MessageKey::RouteSkipLimitExhausted);
        }
        off.rests(&meta.harness, &meta.route, &meta.limit_owner)
            .map(|_| MessageKey::RouteSkipInfraRest)
    }
}

/// Every role of the settings with the routes it takes, in their order, for `goal` with the
/// models `chosen` for it (§25.2 `w`). `alone`: no other model could judge its work.
pub(crate) fn of_goal(
    conn: &Connection,
    config: &ControlConfig,
    goal: &str,
    chosen: &Chosen,
    alone: bool,
    now: f64,
) -> Result<Vec<RoleRouteView>, StoreError> {
    let off = |o: &Offering| {
        let mut on = chosen.models().into_iter().flat_map(|m| &m.enabled_vendors);
        (chosen.models().is_some() && !on.any(|v| *v == o.model_vendor))
            .then_some(MessageKey::RouteSkipTurnedOff)
    };
    let mut views = Vec::new();
    for (role, items) in &config.routes {
        let taken = chosen.routes(config, role);
        let left_out = items.iter().filter(|o| !taken.contains(o));
        let left_out = left_out.filter_map(|o| Some((o.clone(), Some(off(o)?))));
        let judges = match chosen.models() {
            Some(_) => chosen::judges_of(conn, config, chosen, goal, role)?,
            None => None,
        };
        let unjudged = |o: &Offering| {
            let judges = judges.as_ref();
            alone && *role == "verify" || judges.is_some_and(|j| lacks_cross_verifier(o, j))
        };
        let why = |o: &Offering| unjudged(o).then_some(MessageKey::DisabledSingleJudge);
        let routes = taken.iter().map(|o| (o.clone(), why(o))).chain(left_out);
        views.push(role_of(conn, role, items, routes.collect(), now)?);
    }
    Ok(views)
}

/// The routes a person can pick for the card `card_id`, and why each of the others cannot be
/// (§25.4 `Space`). `None` when no attempt of it can come.
pub(crate) fn of_card(
    conn: &Connection,
    config: &ControlConfig,
    card_id: &str,
    now: f64,
) -> Result<Option<(Subject, RoleRouteView)>, StoreError> {
    let Some(card) = chosen::subject(conn, card_id)?.filter(|card| card.open) else {
        return Ok(None);
    };
    let retry = work::get_card_retry(conn, card_id)?.unwrap_or_default();
    let routes = chosen::options(conn, config, &card)?.into_iter();
    let routes = routes.map(|(o, judged)| {
        let why = if retry.blocked_vendors.contains(&o.model_vendor) {
            Some(MessageKey::RouteOffContentRefused)
        } else {
            (!judged).then_some(MessageKey::DisabledSingleJudge)
        };
        (o, why)
    });
    let items = config.role(card.role);
    let view = role_of(conn, card.role, items, routes.collect(), now)?;
    Ok(Some((card, view)))
}

/// `routes` of `role` as a view: the ones that can take work now, and the others with why not.
fn role_of(
    conn: &Connection,
    role: &str,
    items: &[Offering],
    routes: Vec<(Offering, Option<MessageKey>)>,
    now: f64,
) -> Result<RoleRouteView, StoreError> {
    let known = Routes::load(conn)?;
    let (stops, off) = (read::active_stops(conn)?, applied::unavailable(conn, now)?);
    let served = last_served(conn)?;
    let mut view = RoleRouteView {
        role: role.to_owned(),
        order: items.iter().map(|o| o.id.clone()).collect(),
        active: Vec::new(),
        models: Vec::new(),
        skipped: Vec::new(),
        running_attempts: 0,
    };
    for (o, why) in routes {
        match known.skipped(&o.id, &stops, &off).or(why) {
            Some(key) => view.skipped.push(RouteSkip {
                vendor: known.vendor(&o.id),
                offering_id: o.id,
                reason: message(key, &[]),
            }),
            None => {
                view.models.push(known.model(role, &o.id, &served));
                view.active.push(o.id);
            }
        }
    }
    Ok(view)
}

/// What a card with models that a person chose waits for.
pub(super) struct Pick {
    /// The route they picked for its next step.
    pub route: Option<String>,
    /// Why it gets nowhere now: `Judging` for the one who would judge, else the route itself.
    pub why: Option<(ActivityVerb, MessageKey)>,
}

/// [`Pick`] of each card that waits.
pub(super) fn picks(
    conn: &Connection,
    routes: &Routes,
    now: f64,
) -> Result<HashMap<String, Pick>, StoreError> {
    let (stops, off) = (read::active_stops(conn)?, applied::unavailable(conn, now)?);
    let mut picks = HashMap::new();
    for card in chosen::waiting(conn)? {
        let Some(needs) = chosen::needs(conn, &card)? else {
            continue;
        };
        let retry = work::get_card_retry(conn, &card.id)?.unwrap_or_default();
        let (route, why) = match needs.picked {
            None => (None, None),
            Some((id, None)) => (Some(id), Some(MessageKey::RouteOffModelGone)),
            Some((id, Some(o))) => {
                let why = match routes.skipped(&id, &stops, &off) {
                    None if card.state != CardState::Judging
                        && retry.blocked_vendors.contains(&o.model_vendor) =>
                    {
                        Some(MessageKey::RouteOffContentRefused)
                    }
                    None if chosen::kept_back(conn, &card, o, now)? => {
                        Some(MessageKey::RouteSkipOwnShareReserved)
                    }
                    why => why,
                };
                (Some(id), why)
            }
        };
        let judges = needs.judges.iter();
        let judges: Option<Vec<_>> = judges
            .map(|o| routes.skipped(&o.id, &stops, &off))
            .collect();
        let judge = judges.and_then(|why| why.first().copied());
        let verb = if card.state == CardState::Judging {
            ActivityVerb::Judging
        } else {
            ActivityVerb::WaitingLimit
        };
        let why = why.map(|why| (verb, why));
        let why = why.or(judge.map(|why| (ActivityVerb::Judging, why)));
        picks.insert(card.id, Pick { route, why });
    }
    Ok(picks)
}

/// The model each offering last served, to a worker or a judge, since it was last applied or
/// changed: an older name may be of a model the route no longer asks for.
fn last_served(conn: &Connection) -> Result<HashMap<String, String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT o.id, u.served FROM ( \
             SELECT offering_id AS id, served_model AS served, started_at AS at FROM attempts \
             UNION ALL \
             SELECT verifier_offering, served_model, created_at FROM verdicts \
         ) u JOIN offerings o ON o.id = u.id \
         WHERE u.served <> '' AND u.at >= o.updated_at ORDER BY u.at",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Build an [`OrchestrationView`] from the live store, the engine facts with the applied
/// routes, and the running attempts.
///
/// # Errors
/// Returns [`SnapshotError::Store`] if the store cannot be queried.
pub(super) fn build_orchestration_view(
    conn: &Connection,
    facts: &EngineFacts,
    routes: &Routes,
    now: f64,
) -> Result<OrchestrationView, SnapshotError> {
    let mut running_by_role: BTreeMap<&str, i64> = BTreeMap::new();
    let mut running_by_model: BTreeMap<(&str, &str), i64> = BTreeMap::new();

    for (attempt, model) in &routes.running {
        *running_by_role.entry(&attempt.role).or_insert(0) += 1;
        let label = model
            .served
            .first()
            .or(model.reported.as_ref())
            .or(model.requested.as_ref())
            .unwrap_or(&attempt.offering_id);
        *running_by_model.entry((&model.vendor, label)).or_insert(0) += 1;
    }

    let stops = read::active_stops(conn)?;
    let off = applied::unavailable(conn, now)?;
    let served = last_served(conn)?;
    let mut seen_roles = BTreeSet::new();
    let mut roles: Vec<RoleRouteView> = Vec::with_capacity(facts.roles.len());
    for configured in &facts.roles {
        let mut role = configured.clone();
        seen_roles.insert(configured.role.as_str());
        role.running_attempts = running_by_role
            .get(role.role.as_str())
            .copied()
            .unwrap_or(0);
        role.active.clear();
        for id in &role.order {
            match routes.skipped(id, &stops, &off) {
                Some(key) => role.skipped.push(RouteSkip {
                    vendor: routes.vendor(id),
                    offering_id: id.clone(),
                    reason: message(key, &[]),
                }),
                None => {
                    role.active.push(id.clone());
                    role.models.push(routes.model(&role.role, id, &served));
                }
            }
        }
        roles.push(role);
    }

    for (role, count) in running_by_role {
        if !seen_roles.contains(role) {
            roles.push(RoleRouteView {
                role: role.to_owned(),
                order: Vec::new(),
                active: Vec::new(),
                models: Vec::new(),
                skipped: Vec::new(),
                running_attempts: count,
            });
        }
    }

    let workers_by_model = running_by_model
        .into_iter()
        .map(|((vendor, label), running)| ModelCount {
            label: label.to_owned(),
            vendor: vendor.to_owned(),
            running,
        })
        .collect();

    let target = if facts.verify_share_target.is_finite() {
        facts.verify_share_target.clamp(0.0, 1.0)
    } else {
        DEFAULT_VERIFY_SHARE_TARGET
    };
    let actual = compute_verify_share_actual(conn)?;

    Ok(OrchestrationView {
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
        roles,
        workers_by_model,
        verify_share: VerifyShare { target, actual },
    })
}

fn compute_verify_share_actual(conn: &Connection) -> Result<Option<f64>, SnapshotError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    let goals = read::list_goals(conn, None, None)?;
    // Every goal's sums by role in one pass over the ledger, as one query per goal sums them.
    // Cards are read for their ids only: that query decoded nothing else of them.
    let goal_ids: HashSet<&str> = goals.iter().map(|g| g.id.as_str()).collect();
    let cards = read::list_card_goal_ids(conn)?;
    let card_goals: HashMap<&str, &str> = cards
        .iter()
        .filter(|(_, goal_id)| goal_ids.contains(goal_id.as_str()))
        .map(|(id, goal_id)| (id.as_str(), goal_id.as_str()))
        .collect();
    let by_goal = v4::ledger_tokens_by_group_and_role(
        conn,
        |card| card_goals.get(card).copied(),
        |goal| goal_ids.get(goal).copied(),
    )?;
    Ok(verify_share_actual(
        by_goal
            .values()
            .flatten()
            .map(|(role, tokens)| (role.as_deref(), *tokens)),
    ))
}

#[cfg(test)]
mod tests {
    use orch_contract::ModelConfidence;

    use super::*;
    use crate::hold_actions::LOGIN_REASON;

    fn build(conn: &Connection, facts: &EngineFacts) -> Result<OrchestrationView, SnapshotError> {
        build_orchestration_view(conn, facts, &Routes::load(conn)?, 30.0)
    }

    fn role(role: &str, order: &[&str]) -> RoleRouteView {
        let order: Vec<String> = order.iter().map(|id| (*id).to_owned()).collect();
        RoleRouteView {
            role: role.to_owned(),
            active: order.clone(),
            order,
            models: Vec::new(),
            skipped: Vec::new(),
            running_attempts: 0,
        }
    }

    fn open_memory() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        conn
    }

    fn seed_attempt(
        conn: &mut Connection,
        card_id: &str,
        attempt_id: &str,
        role: &str,
        offering_id: &str,
        served_model: Option<&str>,
    ) {
        conn.execute(
            "INSERT OR IGNORE INTO repos (id, source_path, canonical_path, default_branch, \
             created_at) VALUES ('R1', '/tmp/src', '/tmp/can', 'main', 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO goals (id, repo_id, prompt, state, allowed_effects, \
             created_at, updated_at) VALUES ('G1', 'R1', 'goal', 'active', '[]', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO lineages (id, repo_id, owns_paths, test_ids, created_at, \
             updated_at) VALUES ('L1', 'R1', '[]', '[]', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             created_at, updated_at) VALUES (?, 'G1', 'R1', 'L1', ?, 'code', '{}', 'running', \
             1.0, 1.0)",
            (card_id, card_id),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at, outcome, served_model) \
             VALUES (?, ?, 'L1', ?, ?, 'local', 'abc', 'def', 10.0, NULL, ?)",
            (attempt_id, card_id, role, offering_id, served_model),
        )
        .unwrap();
    }

    #[test]
    fn builds_live_roles_models_and_verify_share() {
        let mut conn = open_memory();
        seed_attempt(
            &mut conn,
            "C1",
            "A1",
            "build_fast",
            "claude:fast",
            Some("claude-sonnet-4-6"),
        );
        seed_attempt(
            &mut conn,
            "C2",
            "A2",
            "verify",
            "codex:verify",
            Some("gpt-5.4"),
        );
        for role in ["build", "test", "chore"] {
            conn.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
                 role_tag) VALUES (20.0, 'A1', 'claude:fast', 6, 4, ?1)",
                [role],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (21.0, 'A2', 'codex:verify', 50, 20, 'sweep')",
            [],
        )
        .unwrap();
        // Excluded role tags must NOT enter numerator or denominator.
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (22.0, 'A1', 'claude:fast', 500, 0, 'other_misc')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (23.0, 'A1', 'claude:fast', 300, 0, NULL)",
            [],
        )
        .unwrap();

        let mut facts = EngineFacts::new("run-1", 30.0);
        facts.roles = vec![role("build_fast", &["claude:fast"])];
        let view = build(&conn, &facts).unwrap();
        assert_eq!(view.roles.len(), 2);
        assert_eq!(view.roles[0].role, "build_fast");
        assert_eq!(view.roles[0].running_attempts, 1);
        assert_eq!(view.roles[1].role, "verify");
        assert_eq!(view.roles[1].running_attempts, 1);
        assert_eq!(view.workers_by_model.len(), 2);
        assert_eq!(view.workers_by_model[0].vendor, "anthropic");
        assert_eq!(view.workers_by_model[0].label, "claude-sonnet-4-6");
        assert_eq!(view.workers_by_model[1].vendor, "openai");
        assert_eq!(view.workers_by_model[1].label, "gpt-5.4");
        assert!((view.verify_share.actual.unwrap() - 0.7).abs() < 1e-9);
    }

    #[test]
    fn verify_share_is_none_when_only_excluded_tags_exist() {
        let mut conn = open_memory();
        seed_attempt(
            &mut conn,
            "C1",
            "A1",
            "build_fast",
            "claude:fast",
            Some("claude-sonnet-4-6"),
        );
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (20.0, 'A1', 'claude:fast', 900, 100, 'misc_tag')",
            [],
        )
        .unwrap();
        let facts = EngineFacts::new("run-2", 30.0);
        let view = build(&conn, &facts).unwrap();
        assert_eq!(view.verify_share.actual, None);
    }

    #[test]
    fn verify_share_sums_each_goal_before_dropping_non_positive_sums() {
        let mut conn = open_memory();
        seed_attempt(&mut conn, "C1", "A1", "verify", "codex:verify", None);
        seed_attempt(&mut conn, "C2", "A2", "verify", "codex:verify", None);
        conn.execute(
            "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
             updated_at) VALUES ('G2', 'R1', 'goal', 'done', '[]', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             created_at, updated_at) VALUES ('C3', 'G2', 'R1', 'L1', 'C3', 'code', '{}', \
             'merged', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at) \
             VALUES ('A3', 'C3', 'L1', 'build_fast', 'claude:fast', 'local', 'abc', 'def', 10.0)",
            [],
        )
        .unwrap();
        // A card whose goal row is gone, as a database written without foreign keys can
        // hold, counts nowhere.
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             created_at, updated_at) VALUES ('C4', 'G404', 'R1', 'L1', 'C4', 'code', '{}', \
             'merged', 1.0, 1.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at) \
             VALUES ('A4', 'C4', 'L1', 'verify', 'codex:verify', 'local', 'abc', 'def', 10.0)",
            [],
        )
        .unwrap();
        for (attempt, tokens, role) in [
            ("A1", 200, "verify"),
            ("A2", -150, "verify"),
            ("A3", 100, "build"),
            ("A3", -400, "verify"),
            ("A4", 1000, "verify"),
        ] {
            conn.execute(
                "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
                 role_tag) VALUES (20.0, ?1, 'o', ?2, 0, ?3)",
                (attempt, tokens, role),
            )
            .unwrap();
        }
        // G1's verify rows sum to 50 across its two cards, G2's to below zero, which counts
        // nothing: 50 of 150, where summing card by card would give 200 of 300.
        let view = build(&conn, &EngineFacts::new("run-3", 30.0)).unwrap();
        assert!((view.verify_share.actual.unwrap() - 50.0 / 150.0).abs() < 1e-12);
        // The planning of a goal names no attempt.
        conn.execute(
            "INSERT INTO ledger (ts, goal_id, offering_id, tokens_in, tokens_out, role_tag) \
             VALUES (20.0, 'G1', 'o', 100, 0, 'plan')",
            [],
        )
        .unwrap();
        let view = build(&conn, &EngineFacts::new("run-3", 30.0)).unwrap();
        assert!((view.verify_share.actual.unwrap() - 50.0 / 250.0).abs() < 1e-12);
    }

    #[test]
    fn verify_share_reads_no_more_of_a_card_than_its_ids_and_fails_as_each_goal_read() {
        let mut conn = open_memory();
        seed_attempt(&mut conn, "C1", "A1", "verify", "codex:verify", None);
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (20.0, 'A1', 'o', 30, 0, 'verify')",
            [],
        )
        .unwrap();
        // The per-goal query decoded nothing of a card but its ids.
        conn.execute(
            "UPDATE cards SET updated_at = 'x', kind = x'00', state = x'00' WHERE id = 'C1'",
            [],
        )
        .unwrap();
        let facts = EngineFacts::new("run-4", 30.0);
        let view = build(&conn, &facts).unwrap();
        assert_eq!(view.verify_share.actual, Some(1.0));
        // A ledger row of a goal's card fails it with that goal's query's own error.
        conn.execute(
            "INSERT INTO ledger (ts, attempt_id, offering_id, tokens_in, tokens_out, \
             role_tag) VALUES (21.0, 'A1', 'o', 1.5, 0, 'verify')",
            [],
        )
        .unwrap();
        let per_goal = SnapshotError::from(v4::ledger_tokens_by_role(&conn, "G1").unwrap_err());
        let err = build(&conn, &facts).unwrap_err();
        assert_eq!(format!("{err:?}"), format!("{per_goal:?}"));
    }

    /// One offering of the applied bundle, `model` made by `vendor`, which owns its limit.
    fn offering(conn: &Connection, id: &str, vendor: &str, model: &str, updated_at: f64) {
        conn.execute(
            "INSERT INTO offerings (id, harness, route, model_alias, model, effort, \
             model_vendor, limit_owner, updated_at) \
             VALUES (?1, 'cli', 'plan', 'strong', ?3, 'high', ?2, ?2 || ':sub', ?4)",
            (id, vendor, model, updated_at),
        )
        .unwrap();
    }

    #[test]
    fn a_role_shows_the_models_it_can_pick_and_why_the_others_are_skipped() {
        let mut conn = open_memory();
        for (id, vendor) in [
            ("one", "vendor-a"),
            ("two", "vendor-b"),
            ("off", "vendor-a"),
            ("login", "vendor-a"),
            ("spent", "vendor-c"),
            ("stopped", "vendor-a"),
            ("shut", "vendor-d"),
        ] {
            offering(&conn, id, vendor, &format!("model-{id}"), 5.0);
        }
        conn.execute_batch(&format!(
            "UPDATE offerings SET disabled = 1, disabled_reason = 'drift' WHERE id = 'off'; \
             UPDATE offerings SET disabled = 1, disabled_reason = '{LOGIN_REASON}' \
             WHERE id = 'login'; \
             INSERT INTO limit_state VALUES ('vendor-c:sub', '', 90.0, 1.0); \
             INSERT INTO stops (scope, target, created_at) VALUES \
             ('all', NULL, 1.0), ('offering', 'stopped', 1.0), ('vendor', 'vendor-d', 1.0);"
        ))
        .unwrap();
        seed_attempt(&mut conn, "C1", "A1", "build", "one", None);
        conn.execute(
            "UPDATE attempts SET reported_model = 'model-one-2026' WHERE id = 'A1'",
            [],
        )
        .unwrap();
        let mut facts = EngineFacts::new("run-5", 30.0);
        facts.roles = vec![role(
            "build",
            &["off", "login", "one", "spent", "stopped", "shut", "two"],
        )];
        let view = build(&conn, &facts).unwrap();
        let build_role = &view.roles[0];
        assert_eq!(build_role.active, ["one", "two"]);
        let models: Vec<_> = build_role
            .models
            .iter()
            .map(|m| (m.requested.as_deref(), m.reported.as_deref(), m.confidence))
            .collect();
        assert_eq!(
            models,
            [
                (
                    Some("model-one"),
                    Some("model-one-2026"),
                    ModelConfidence::CliReported
                ),
                (Some("model-two"), None, ModelConfidence::Requested),
            ]
        );
        // A company with no route left is in no model above.
        let shut = build_role.skipped.iter().find(|s| s.offering_id == "shut");
        assert_eq!(shut.and_then(|s| s.vendor.as_deref()), Some("vendor-d"));
        let skipped: Vec<_> = build_role
            .skipped
            .iter()
            .map(|s| (s.offering_id.as_str(), s.reason.key))
            .collect();
        assert_eq!(
            skipped,
            [
                ("off", MessageKey::RouteSkipTurnedOff),
                ("login", MessageKey::RouteSkipLoginNeeded),
                ("spent", MessageKey::RouteSkipLimitExhausted),
                ("stopped", MessageKey::RouteSkipTurnedOff),
                ("shut", MessageKey::RouteSkipTurnedOff),
            ]
        );
        assert_eq!(view.workers_by_model[0].vendor, "vendor-a");
        assert_eq!(view.workers_by_model[0].label, "model-one-2026");
        // The limit is over: the route can be picked again with nothing written.
        let later = build_orchestration_view(&conn, &facts, &Routes::load(&conn).unwrap(), 90.0);
        assert_eq!(later.unwrap().roles[0].active, ["one", "spent", "two"]);
        // Bought credits carry the account on past its limit.
        let routes = Routes::load(&conn).unwrap();
        let mut off = Unavailable::default();
        off.exhausted.insert("vendor-c:sub".into());
        let spent = Some(MessageKey::RouteSkipLimitExhausted);
        assert_eq!(routes.skipped("spent", &[], &off), spent);
        off.credits.insert("vendor-c:sub".into());
        assert_eq!(routes.skipped("spent", &[], &off), None);
        // Infra failures on three cards in a row rest a route for a while (§5).
        orch_store::write(&mut conn, |tx| {
            for card in ["C1", "C2", "C3"] {
                orch_store::routes::infra_failed(tx, "two", card, 30.0)?;
            }
            Ok(())
        })
        .unwrap();
        let resting = |now| {
            let off = applied::unavailable(&conn, now).unwrap();
            routes.skipped("two", &[], &off)
        };
        assert_eq!(resting(31.0), Some(MessageKey::RouteSkipInfraRest));
        assert_eq!(resting(30.0 + 3600.0), None);
    }

    #[test]
    fn an_idle_route_keeps_the_model_it_last_served_until_it_is_applied_again() {
        let mut conn = open_memory();
        offering(&conn, "judge", "vendor-a", "model-a", 5.0);
        seed_attempt(&mut conn, "C1", "A1", "build", "other", None);
        for (id, served, at) in [("V1", "model-old", 10.0), ("V2", "model-a-2026", 20.0)] {
            conn.execute(
                "INSERT INTO verdicts (id, card_id, attempt_id, head_sha, patch_id, \
                 diff_sha256, verifier_offering, served_model, diversity, rubric_version, \
                 verdict, findings, repro_tests, created_at) VALUES (?1, 'C1', 'A1', 'h', 'p', \
                 'd', 'judge', ?2, 'cross_vendor', 'r', 'pass', '[]', '[]', ?3)",
                (id, served, at),
            )
            .unwrap();
        }
        let mut facts = EngineFacts::new("run-6", 30.0);
        facts.roles = vec![role("verify", &["judge"])];
        let model = build(&conn, &facts).unwrap().roles[0].models[0].clone();
        assert_eq!(model.served, ["model-a-2026"]);
        assert_eq!(model.confidence, ModelConfidence::ServedConfirmed);
        assert!(!model.mismatch);
        conn.execute("UPDATE offerings SET updated_at = 25.0", [])
            .unwrap();
        let model = build(&conn, &facts).unwrap().roles[0].models[0].clone();
        assert_eq!(model.served, Vec::<String>::new());
        assert_eq!(model.confidence, ModelConfidence::Requested);
    }
}
