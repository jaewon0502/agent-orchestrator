//! Phase 0 blueprint validation, canonical hashing, schema 4 persistence, CAS confirmation,
//! and playbook updates (DESIGN.md §25.2, §27.5, §27.7).

use std::collections::{BTreeMap, HashSet};

use orch_contract::ids::{Kind, parse_canonical_id};
use orch_contract::{
    ApprovalMode, ArenaSpec, ArtifactForm, Blueprint, BlueprintRef, Check, CommonContracts,
    ConfirmInfo, DisplayText, EstimateTier, EtaEstimate, FieldOrigin, FreeDesign, GuardrailKind,
    GuardrailSpec, LandingPlan, LandingTarget, LimitPreset, LimitSafety, MessageKey, MessageRef,
    Milestone, ModelInfo, OneWayFlag, PlaybookKind, ProofPath, Requirement, Scalar, SkeletonEntry,
    StateEdge, TextOrigin, Violation,
};
use orch_store::v4::{self, BlueprintRow};
use orch_store::{Connection, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::phase0::drive::COUNTDOWN_S;
use crate::{guardrails, hex, oneway, playbooks};

/// Errors raised when validating, storing, or mutating a Phase 0 blueprint.
#[derive(Debug)]
pub enum BlueprintError {
    Invalid(&'static str),
    Store(StoreError),
}

impl From<StoreError> for BlueprintError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

/// Outcome of confirming a blueprint with `expect.blueprint` CAS (`ActionParams::BlueprintConfirm`).
#[derive(Clone, Debug, PartialEq)]
pub enum ConfirmBlueprintOutcome {
    Confirmed(Box<Blueprint>),
    Stale,
    /// The model still makes the design asked for last, or gave up on it: this one is an older
    /// version or the engine's plain form (§25.2).
    Due,
    Violations(Vec<Violation>),
    NotFound,
}

/// Outcome of updating a blueprint (e.g., `ActionParams::BlueprintSetPlaybook`).
#[derive(Clone, Debug, PartialEq)]
pub enum UpdateBlueprintOutcome {
    Updated(Box<Blueprint>),
    Stale,
    NotFound,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct QualityPayload {
    playbook: PlaybookKind,
    playbook_reason: MessageRef,
    playbook_auto: bool,
    arena: Option<ArenaSpec>,
    guardrails: Vec<GuardrailSpec>,
    layers: Vec<String>,
    states: Vec<String>,
    transitions: Vec<StateEdge>,
    /// Not in the rows written before there were requirements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requirements: Option<Vec<Requirement>>,
}

fn plain_violation(field_path: impl Into<String>, code: &str, key: MessageKey) -> Violation {
    Violation {
        field_path: field_path.into(),
        code: code.to_owned(),
        message: MessageRef {
            key,
            args: BTreeMap::new(),
            text_args: BTreeMap::new(),
        },
        reason: None,
    }
}

/// A violation that has no message of its own: the screen shows its code.
fn coded_violation(field_path: String, code: &str) -> Violation {
    let mut v = plain_violation(field_path, code, MessageKey::ViolationIntake);
    let code = Scalar::Str(code.to_owned());
    v.message.args.insert("code".to_owned(), code);
    v
}

/// Validate engine-owned structural and playbook invariants for a [`Blueprint`]
/// (DESIGN.md §25.2, §27.7, `s1_violations.json`).
#[must_use]
pub fn validate_blueprint(bp: &Blueprint) -> Vec<Violation> {
    let mut violations = Vec::new();

    // 1. Work zones: valid unique `zone_id` and non-overlapping `owns_paths`.
    let zones = &bp.contracts.work.zones;
    let mut seen_zone_ids = HashSet::new();
    for (i, z) in zones.iter().enumerate() {
        let valid_id = crate::phase0::session::is_valid_zone_id(&z.zone_id);
        if !valid_id {
            violations.push(coded_violation(
                format!("contracts.work.zones[{i}].zone_id"),
                "invalid_zone_id",
            ));
        } else if !seen_zone_ids.insert(z.zone_id.as_str()) {
            violations.push(plain_violation(
                format!("contracts.work.zones[{i}].zone_id"),
                "duplicate_zone_id",
                MessageKey::ViolationZonesOverlap,
            ));
        }
    }
    let mut flagged_zones = HashSet::new();
    for i in 0..zones.len() {
        for j in (i + 1)..zones.len() {
            let overlaps = zones[i]
                .owns_paths
                .iter()
                .any(|p1| zones[j].owns_paths.iter().any(|p2| paths_overlap(p1, p2)));
            if overlaps && flagged_zones.insert(i) {
                violations.push(plain_violation(
                    format!("contracts.work.zones[{i}].owns_paths"),
                    "zones_overlap",
                    MessageKey::ViolationZonesOverlap,
                ));
            }
        }
    }

    // 2. Bugfix playbook requires at least one concrete reproduction check.
    if bp.playbook == PlaybookKind::Bugfix {
        let has_repro_check = bp
            .contracts
            .verification
            .checks
            .iter()
            .any(|c| !matches!(c, Check::GuardrailCheck(_)));
        if !has_repro_check {
            violations.push(plain_violation(
                "contracts.verification.checks",
                "bugfix_needs_repro",
                MessageKey::ViolationBugfixNeedsRepro,
            ));
        }
    }

    // 3. Hillclimb playbook requires at least one metric check.
    if bp.playbook == PlaybookKind::Hillclimb {
        let has_metric = bp
            .contracts
            .verification
            .checks
            .iter()
            .any(|c| matches!(c, Check::MetricCheck(_)));
        if !has_metric {
            violations.push(plain_violation(
                "contracts.verification.checks",
                "hillclimb_needs_metric",
                MessageKey::ViolationHillclimbNeedsMetric,
            ));
        }
    }

    // 4. Arena rules: only allowed on Prototype, exactly 2 distinct non-empty options, 3..=6 criteria.
    if let Some(arena) = &bp.arena {
        let allows_arena = playbooks::template(bp.playbook).is_some_and(|t| t.arena);
        if !allows_arena {
            violations.push(plain_violation(
                "arena",
                "arena_not_prototype",
                MessageKey::ViolationArenaNotPrototype,
            ));
        }
        let opt_a = arena.options.0.text().trim();
        let opt_b = arena.options.1.text().trim();
        if opt_a.is_empty() || opt_b.is_empty() || opt_a == opt_b {
            violations.push(plain_violation(
                "arena.options",
                "arena_options",
                MessageKey::ViolationArenaOptions,
            ));
        }
        if !(3..=6).contains(&arena.criteria.len())
            || arena.criteria.iter().any(|c| c.text().trim().is_empty())
        {
            violations.push(plain_violation(
                "arena.criteria",
                "arena_criteria",
                MessageKey::ViolationArenaCriteria,
            ));
        }
    }

    // 5. Milestone roles must match the active playbook template.
    if let Some(tmpl) = playbooks::template(bp.playbook) {
        for (i, m) in bp.contracts.work.milestones.iter().enumerate() {
            if tmpl.role(m.milestone) != Some(m.role) {
                violations.push(plain_violation(
                    format!("contracts.work.milestones[{i}].role"),
                    "milestone_role",
                    MessageKey::ViolationMilestoneRole,
                ));
            }
        }
    }

    // 6. The milestones the §27.8 table names are proved on their success path. Without one the
    //    goal would finish with nothing run. The engine's own plain design, shown when no draft
    //    could be read, has no proofs: a person changes it or goes on with it.
    if bp.origin != TextOrigin::Engine {
        let proved = |ids: &[String]| {
            let mut steps = bp.contracts.verification.proofs.iter();
            steps.any(|p| p.required && p.path == ProofPath::Success && ids.contains(&p.proof_id))
        };
        let needed: &[Milestone] = match bp.playbook {
            PlaybookKind::Feature => &[Milestone::M1, Milestone::M3],
            PlaybookKind::Prototype => &[Milestone::M1],
            _ => &[Milestone::M3],
        };
        for (i, m) in bp.contracts.work.milestones.iter().enumerate() {
            if needed.contains(&m.milestone) && !proved(&m.proofs) {
                let mut missing = plain_violation(
                    format!("contracts.work.milestones[{i}].proofs"),
                    "no_success_proof",
                    MessageKey::ViolationNoSuccessProof,
                );
                let which = Scalar::Str(m.milestone.as_str().to_owned());
                missing.message.args.insert("milestone".to_owned(), which);
                violations.push(missing);
            }
        }
    }

    // 7. Guardrail specs must reference registered rule IDs matching the chosen stack(s), tool, and kind.
    let selected_stacks = blueprint_stacks(bp);
    for (i, g) in bp.guardrails.iter().enumerate() {
        if !is_known_guardrail_rule(g, selected_stacks.as_ref()) {
            let mut args = BTreeMap::new();
            args.insert("rule_id".to_owned(), Scalar::Str(g.rule_id.clone()));
            violations.push(Violation {
                field_path: format!("guardrails[{i}].rule_id"),
                code: "guardrail_unknown_rule".to_owned(),
                message: MessageRef {
                    key: MessageKey::ViolationGuardrailUnknownRule,
                    args,
                    text_args: BTreeMap::new(),
                },
                reason: None,
            });
        }
    }

    // 8. State names must be unique, non-empty, and free of control characters; transitions must
    //    reference declared states.
    let mut declared_states = HashSet::new();
    for (i, s) in bp.states.iter().enumerate() {
        let valid_name = !s.trim().is_empty()
            && s.trim() == s
            && !s.chars().any(char::is_control)
            && declared_states.insert(s.as_str());
        if !valid_name {
            violations.push(plain_violation(
                format!("states[{i}]"),
                "state_name",
                MessageKey::ViolationStateName,
            ));
        }
    }
    for (i, edge) in bp.transitions.iter().enumerate() {
        if !declared_states.contains(edge.src.as_str())
            || !declared_states.contains(edge.dst.as_str())
        {
            violations.push(plain_violation(
                format!("transitions[{i}]"),
                "transition_unknown_state",
                MessageKey::ViolationTransitionUnknownState,
            ));
        }
    }

    violations
}

/// Compute a deterministic canonical `sha256:<hex>` hash over the 10 designated semantic fields
/// of `bp` per DESIGN.md §27.7 (`contracts`, `skeleton`, `approval_mode`, `form`, `playbook`,
/// `arena`, `guardrails`, `layers`, `states`, `transitions`) and, when there are any, its
/// `requirements`, excluding free-form `summary`, `playbook_reason`, `playbook_auto`,
/// `follows_goal`, `one_way`, metadata, and derived fields. `contracts.work.landing.remote_public`
/// counts once it is filled; while it is not, the hash is what it was before that field.
///
/// # Errors
/// Returns [`BlueprintError::Invalid`] if the blueprint cannot be serialized to JSON.
pub fn canonical_blueprint_hash(bp: &Blueprint) -> Result<String, BlueprintError> {
    #[derive(Serialize)]
    struct HashInput<'a> {
        contracts: &'a CommonContracts,
        skeleton: &'a [SkeletonEntry],
        approval_mode: ApprovalMode,
        form: ArtifactForm,
        playbook: PlaybookKind,
        arena: &'a Option<ArenaSpec>,
        guardrails: &'a [GuardrailSpec],
        layers: &'a [String],
        states: &'a [String],
        transitions: &'a [StateEdge],
        /// Left out when there are none: the hashes made before there were requirements stay.
        #[serde(skip_serializing_if = "Option::is_none")]
        requirements: Option<&'a [Requirement]>,
    }
    let bytes = serde_json::to_vec(&HashInput {
        contracts: &bp.contracts,
        skeleton: &bp.skeleton,
        approval_mode: bp.approval_mode,
        form: bp.form,
        playbook: bp.playbook,
        arena: &bp.arena,
        guardrails: &bp.guardrails,
        layers: &bp.layers,
        states: &bp.states,
        transitions: &bp.transitions,
        requirements: bp.requirements.as_deref().filter(|r| !r.is_empty()),
    })
    .map_err(|_| BlueprintError::Invalid("failed to serialize blueprint for hashing"))?;
    Ok(format!("sha256:{}", hex::sha256(&bytes)))
}

/// Validate a [`Blueprint`] against contract invariants checked by `orch-tui::link::planning`.
#[must_use]
pub fn valid_blueprint(bp: &Blueprint) -> bool {
    parse_canonical_id(&bp.goal_id, Some(Kind::Goal)).is_ok()
        && bp.version > 0
        && !bp.hash.trim().is_empty()
        && bp.created_at.is_finite()
        && (bp.confirmed.is_none() || bp.violations.is_empty())
}

/// Store a new [`Blueprint`] version into schema 4 `blueprints`, recomputing engine violations
/// and computing [`canonical_blueprint_hash`] when `bp.hash` is empty. The goal's own row says
/// which goal it continues (§32.1), so the returned blueprint has that `follows_goal`.
///
/// # Errors
/// Returns [`BlueprintError`] on invalid inputs, schema < 4, confirmed blueprint with violations,
/// a `follows_goal` that is not the goal's, or SQLite errors.
pub fn save_blueprint(conn: &mut Connection, bp: &Blueprint) -> Result<Blueprint, BlueprintError> {
    parse_canonical_id(&bp.goal_id, Some(Kind::Goal))
        .map_err(|_| BlueprintError::Invalid("invalid goal_id"))?;
    if bp.version < 1 {
        return Err(BlueprintError::Invalid("blueprint version must be >= 1"));
    }
    if !bp.created_at.is_finite() {
        return Err(BlueprintError::Invalid("created_at must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(BlueprintError::Invalid(
            "blueprints require schema version 4",
        ));
    }

    let mut stored = bp.clone();
    let follows = orch_store::read::follows_goal(conn, &bp.goal_id)?;
    if bp.follows_goal.is_some() && bp.follows_goal != follows {
        return Err(BlueprintError::Invalid(
            "follows_goal is not the goal's own",
        ));
    }
    stored.follows_goal = follows;
    stored.violations = validate_blueprint(&stored);
    if stored.confirmed.is_some() && !stored.violations.is_empty() {
        return Err(BlueprintError::Invalid(
            "cannot save a confirmed blueprint with active violations",
        ));
    }
    let computed_hash = canonical_blueprint_hash(&stored)?;
    if stored.hash.trim().is_empty() {
        stored.hash = computed_hash;
    } else if stored.hash != computed_hash {
        return Err(BlueprintError::Invalid(
            "blueprint hash does not match canonical content",
        ));
    }
    let row = blueprint_to_row(&stored)?;
    let now = bp.created_at;
    orch_store::write(conn, |tx| {
        v4::insert_blueprint(tx, &row)?;
        keep_target(tx, &stored)?;
        tx.execute(
            "UPDATE goals SET metric_scoring = ?2 WHERE id = ?1",
            (&stored.goal_id, scoring(&stored)),
        )?;
        hold_countdown(tx, &stored.goal_id, now)
    })?;
    stored.eta = derive_blueprint_eta(conn)?;
    stored.one_way = one_way(
        &stored.contracts,
        &stored.skeleton,
        stored.confirmed.as_ref(),
    );
    Ok(stored)
}

/// Where the metrics of the design are scored, which the badge of its goal shows (§26.1).
fn scoring(bp: &Blueprint) -> Option<&'static str> {
    let verification = &bp.contracts.verification;
    let mut checks = verification.checks.iter();
    checks
        .any(|c| matches!(c, Check::MetricCheck(_)))
        .then(|| verification.metric_scoring.as_str())
}

/// Load a [`Blueprint`] for `ux_query("blueprint", {goal_id, version?})`.
///
/// Returns `Ok(None)` on schema < 4, missing row, or invalid `version <= 0`.
///
/// # Errors
/// Returns [`BlueprintError::Invalid`] on malformed `goal_id`, or [`BlueprintError::Store`] on
/// SQLite errors.
pub fn load_blueprint(
    conn: &Connection,
    goal_id: &str,
    version: Option<i64>,
) -> Result<Option<Blueprint>, BlueprintError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| BlueprintError::Invalid("invalid goal_id"))?;
    if let Some(v) = version
        && v <= 0
    {
        return Err(BlueprintError::Invalid("blueprint version must be >= 1"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    let row = match version {
        Some(v) => v4::get_blueprint(conn, goal_id, v)?,
        None => v4::latest_blueprint(conn, goal_id)?,
    };
    let Some(row) = row else {
        return Ok(None);
    };
    let eta = derive_blueprint_eta(conn)?;
    let follows = orch_store::read::follows_goal(conn, goal_id)?;
    let Some(bp) = row_to_blueprint(&row, eta, follows) else {
        return Ok(None);
    };
    Ok(valid_blueprint(&bp).then_some(bp))
}

/// Confirm the latest blueprint version for `goal_id` after verifying `expect.blueprint` CAS, that
/// it is the design asked for last and zero engine violations, transitioning the goal phase to
/// `"preparing"`.
///
/// # Errors
/// Returns [`BlueprintError`] on invalid inputs, schema < 4, or SQLite errors.
pub fn confirm_blueprint(
    conn: &mut Connection,
    goal_id: &str,
    expect: &BlueprintRef,
    confirmed_by: &str,
    now: f64,
) -> Result<ConfirmBlueprintOutcome, BlueprintError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| BlueprintError::Invalid("invalid goal_id"))?;
    if expect.goal_id != goal_id {
        return Err(BlueprintError::Invalid("blueprint expect goal_id mismatch"));
    }
    if confirmed_by.trim().is_empty() || !now.is_finite() {
        return Err(BlueprintError::Invalid("invalid confirmation metadata"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(BlueprintError::Invalid(
            "blueprints require schema version 4",
        ));
    }
    let Some(mut latest) = load_blueprint(conn, goal_id, None)? else {
        return Ok(ConfirmBlueprintOutcome::NotFound);
    };
    if latest.version != expect.version || latest.hash != expect.hash {
        return Ok(ConfirmBlueprintOutcome::Stale);
    }
    if latest.confirmed.is_none() && super::drive::design_is_due(conn, goal_id)? {
        return Ok(ConfirmBlueprintOutcome::Due);
    }
    let violations = validate_blueprint(&latest);
    if !violations.is_empty() {
        return Ok(ConfirmBlueprintOutcome::Violations(violations));
    }
    if latest.confirmed.is_none() {
        orch_store::write(conn, |tx| {
            let _ = v4::confirm_blueprint(tx, goal_id, latest.version, confirmed_by, now)?;
            // Screen 1's countdown ends with the confirmation, whoever made it.
            if let Some(mut row) = v4::get_phase0_session(tx, goal_id)?
                && row.countdown_purpose.is_some()
            {
                row.countdown_purpose = None;
                row.countdown_deadline = None;
                row.updated_at = now;
                v4::upsert_phase0_session(tx, &row)?;
            }
            v4::set_goal_phase(tx, goal_id, "preparing", now)?;
            Ok(())
        })?;
        latest.confirmed = Some(ConfirmInfo {
            at: now,
            by: confirmed_by.to_owned(),
        });
        latest.one_way = one_way(
            &latest.contracts,
            &latest.skeleton,
            latest.confirmed.as_ref(),
        );
    }
    latest.violations.clear();
    Ok(ConfirmBlueprintOutcome::Confirmed(Box::new(latest)))
}

/// Change the active playbook on the latest unconfirmed blueprint (`ActionParams::BlueprintSetPlaybook`),
/// storing `version + 1` with aligned milestone roles, recomputed hash, and fresh violations.
///
/// # Errors
/// Returns [`BlueprintError`] on invalid inputs, schema < 4, or SQLite errors.
pub fn set_playbook(
    conn: &mut Connection,
    goal_id: &str,
    expect: &BlueprintRef,
    playbook: PlaybookKind,
    reason: MessageRef,
    now: f64,
) -> Result<UpdateBlueprintOutcome, BlueprintError> {
    let strength = crate::manager::apply::guardrails(conn, playbook);
    next_version(conn, goal_id, expect, now, |next| {
        next.playbook = playbook;
        next.playbook_reason = reason;
        next.playbook_auto = false;
        if let Some(tmpl) = playbooks::template(playbook) {
            if !tmpl.arena {
                next.arena = None;
            }
            for m in &mut next.contracts.work.milestones {
                if let Some(role) = tmpl.role(m.milestone) {
                    m.role = role;
                }
            }
            next.contracts.verification.red_on_base = tmpl
                .roles
                .iter()
                .map(|role| (*role, playbooks::polarity(*role)))
                .collect();
        }
        guardrails::refit(next, strength);
        Ok(())
    })
}

/// How much of a limit each preset leaves to the person, in percent, the most first.
pub(crate) const LIMIT_PRESETS: [(LimitPreset, i64); 3] = [
    (LimitPreset::Reserve20, 20),
    (LimitPreset::Reserve10, 10),
    (LimitPreset::Reserve0, 0),
];

/// Set one choice of screen 1 on the latest unconfirmed blueprint
/// (`ActionParams::BlueprintSet`): where the goal lands, among the places it may, how much
/// of the limits stays the person's, or whether one guardrail of a new project is on (§25.2).
///
/// # Errors
/// Returns [`BlueprintError`] on another field, a value the design does not offer, schema < 4,
/// or SQLite errors.
pub fn set_field(
    conn: &mut Connection,
    goal_id: &str,
    expect: &BlueprintRef,
    (field, value): (&str, &Scalar),
    now: f64,
) -> Result<UpdateBlueprintOutcome, BlueprintError> {
    let rule = field.strip_prefix("guardrails.");
    if let Some(rule) = rule.and_then(|f| f.strip_suffix(".enabled")) {
        let Scalar::Bool(on) = value else {
            return Err(BlueprintError::Invalid("a rule is on or off"));
        };
        return next_version(conn, goal_id, expect, now, |next| {
            if !guardrails::switch(next, rule, *on) {
                return Err(BlueprintError::Invalid("not a rule of a new project"));
            }
            next.field_origins
                .insert("guardrails".to_owned(), FieldOrigin::Human);
            Ok(())
        });
    }
    let Scalar::Str(value) = value else {
        return Err(BlueprintError::Invalid("the value is not a text"));
    };
    next_version(conn, goal_id, expect, now, |next| {
        let auto = next.approval_mode == ApprovalMode::Auto;
        let work = &mut next.contracts.work;
        match field {
            "landing.target" => {
                let offered = work.landing.available.iter().find(|t| t.as_str() == value);
                let target = *offered.ok_or(BlueprintError::Invalid("not a place to land"))?;
                work.landing.target = target;
                work.landing.auto_apply = lands_alone(auto, target);
            }
            "limits.preset" => {
                let preset = LIMIT_PRESETS.iter().find(|(p, _)| p.as_str() == value);
                let (preset, pct) = preset.ok_or(BlueprintError::Invalid("no such preset"))?;
                work.limits.preset = *preset;
                work.limits.human_reserve_pct = *pct;
            }
            _ => return Err(BlueprintError::Invalid("a field that cannot be set")),
        }
        next.field_origins
            .insert(format!("contracts.work.{field}"), FieldOrigin::Human);
        Ok(())
    })
}

/// Where a goal lands, every place it may, and the remote of its repository.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LandingChoice {
    pub target: LandingTarget,
    pub available: Vec<LandingTarget>,
    pub remote: Option<String>,
    pub remote_public: Option<bool>,
}

impl LandingChoice {
    pub(crate) fn of(plan: &LandingPlan) -> Self {
        Self {
            target: plan.target,
            available: plan.available.clone(),
            remote: plan.remote.clone(),
            remote_public: plan.remote_public,
        }
    }
}

/// Bring the landing of the latest unconfirmed design of `goal_id` in line with `choice` once
/// its remote, or whether a draft PR can go there, is another. A place that a person chose
/// stays while it can be reached.
pub(crate) fn offer_place(
    conn: &mut Connection,
    goal_id: &str,
    choice: &LandingChoice,
    now: f64,
) -> Result<bool, BlueprintError> {
    const TARGET: &str = "contracts.work.landing.target";
    let Some(bp) = load_blueprint(conn, goal_id, None)?.filter(|bp| bp.confirmed.is_none()) else {
        return Ok(false);
    };
    let about = |choice: &LandingChoice| {
        let draft_pr = choice.available.contains(&LandingTarget::DraftPr);
        (draft_pr, choice.remote.clone(), choice.remote_public)
    };
    if about(&LandingChoice::of(&bp.contracts.work.landing)) == about(choice) {
        return Ok(false);
    }
    let shown = BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
    };
    let outcome = next_version(conn, goal_id, &shown, now, |next| {
        let theirs = next.field_origins.get(TARGET) == Some(&FieldOrigin::Human);
        let auto = next.approval_mode == ApprovalMode::Auto;
        let landing = &mut next.contracts.work.landing;
        landing.available.clone_from(&choice.available);
        landing.remote.clone_from(&choice.remote);
        landing.remote_public = choice.remote_public;
        if !theirs || !choice.available.contains(&landing.target) {
            landing.target = choice.target;
            next.field_origins
                .insert(TARGET.to_owned(), FieldOrigin::AiAuto);
        }
        landing.auto_apply = lands_alone(auto, landing.target);
        Ok(())
    })?;
    Ok(matches!(outcome, UpdateBlueprintOutcome::Updated(_)))
}

/// Change who approves the steps of a goal (`ActionParams::GoalSetApprovalMode`, §24.3).
///
/// A design that waits for its confirmation says the mode, so it becomes a new version. A
/// countdown follows the mode: Auto counts from here on, and a design that a person confirms
/// has none. Gives `false` when `expect` is not the design of the goal.
///
/// # Errors
/// Returns [`BlueprintError`] on an unknown goal, schema < 4, or SQLite errors.
pub fn set_approval_mode(
    conn: &mut Connection,
    goal_id: &str,
    expect: Option<&BlueprintRef>,
    mode: ApprovalMode,
    now: f64,
) -> Result<bool, BlueprintError> {
    let meta = v4::get_goal_v4_meta(conn, goal_id)?.ok_or(BlueprintError::Invalid("no goal"))?;
    let latest = load_blueprint(conn, goal_id, None)?;
    let shown = latest.as_ref().map(|bp| BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
    });
    if expect.is_some_and(|e| shown.as_ref() != Some(e)) {
        return Ok(false);
    }
    if let (Some(shown), Some(bp)) = (&shown, &latest)
        && bp.confirmed.is_none()
        && bp.approval_mode != mode
    {
        next_version(conn, goal_id, shown, now, |next| {
            set_mode(next, mode);
            Ok(())
        })?;
    }
    orch_store::write(conn, |tx| {
        tx.execute(
            "UPDATE goals SET approval_mode = ?1, updated_at = ?2 WHERE id = ?3",
            (mode.as_str(), now, goal_id),
        )?;
        let Some(mut row) = v4::get_phase0_session(tx, goal_id)? else {
            return Ok(());
        };
        let may_count = |plan: &Value| plan["limit_safety"] != LimitSafety::MaySpillApi.as_str();
        match meta.phase.as_str() {
            // The manager starts the countdown of an Auto goal that has none.
            "blueprint" => {
                row.countdown_purpose = None;
                row.countdown_deadline = None;
            }
            "launching"
                if mode == ApprovalMode::Auto
                    && row.countdown_deadline.is_none()
                    && row.plan.as_ref().is_some_and(may_count) =>
            {
                row.countdown_purpose = Some("launch".to_owned());
                row.countdown_deadline = Some(now + COUNTDOWN_S);
            }
            _ => return Ok(()),
        }
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)
    })?;
    Ok(true)
}

/// Whether the goal lands without a person (§27.7 `auto_apply`): Auto, and not to a remote.
pub(crate) fn lands_alone(auto: bool, target: LandingTarget) -> bool {
    auto && matches!(target, LandingTarget::Branch | LandingTarget::Main)
}

/// Say in the design who approves the steps of its goal, and so whether it lands by itself.
fn set_mode(bp: &mut Blueprint, mode: ApprovalMode) {
    bp.approval_mode = mode;
    let landing = &mut bp.contracts.work.landing;
    landing.auto_apply = lands_alone(mode == ApprovalMode::Auto, landing.target);
}

/// Whether two versions are the same design, whoever approves the steps of the goal.
pub(crate) fn same_design(a: &Blueprint, b: &Blueprint) -> bool {
    let mut a = a.clone();
    if a.hash != b.hash {
        set_mode(&mut a, b.approval_mode);
        a.hash = canonical_blueprint_hash(&a).unwrap_or_default();
    }
    a.hash == b.hash && a.summary == b.summary
}

/// Give the goal its confirmed design again as the next version, open: a confirmed version
/// never changes, and only an open one can be confirmed. It says the mode the goal has now,
/// which a person may have changed since.
pub(super) fn reopen(
    tx: &orch_store::Transaction<'_>,
    goal_id: &str,
    now: f64,
) -> Result<(), BlueprintError> {
    let last = v4::latest_blueprint(tx, goal_id)?;
    let Some(mut row) = last.filter(|b| b.confirmed_at.is_some()) else {
        return Ok(());
    };
    row.version += 1;
    row.confirmed_at = None;
    row.confirmed_by = None;
    row.created_at = now;
    let mode = v4::get_goal_v4_meta(tx, goal_id)?.and_then(|m| m.approval_mode);
    let mode = ApprovalMode::ALL
        .into_iter()
        .find(|m| mode.as_deref() == Some(m.as_str()) && row.approval_mode != m.as_str());
    if let Some(mode) = mode
        && let Some(mut bp) = row_to_blueprint(
            &row,
            derive_blueprint_eta(tx)?,
            orch_store::read::follows_goal(tx, goal_id)?,
        )
    {
        set_mode(&mut bp, mode);
        bp.hash = canonical_blueprint_hash(&bp)?;
        row = blueprint_to_row(&bp)?;
    }
    Ok(v4::insert_blueprint(tx, &row)?)
}

/// Save `change` of the latest unconfirmed blueprint as `version + 1`, with its own hash and
/// fresh violations. The goal's row follows it.
fn next_version(
    conn: &mut Connection,
    goal_id: &str,
    expect: &BlueprintRef,
    now: f64,
    change: impl FnOnce(&mut Blueprint) -> Result<(), BlueprintError>,
) -> Result<UpdateBlueprintOutcome, BlueprintError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| BlueprintError::Invalid("invalid goal_id"))?;
    if expect.goal_id != goal_id {
        return Err(BlueprintError::Invalid("blueprint expect goal_id mismatch"));
    }
    if !now.is_finite() {
        return Err(BlueprintError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(BlueprintError::Invalid(
            "blueprints require schema version 4",
        ));
    }
    let Some(latest) = load_blueprint(conn, goal_id, None)? else {
        return Ok(UpdateBlueprintOutcome::NotFound);
    };
    if latest.confirmed.is_some() || latest.version != expect.version || latest.hash != expect.hash
    {
        return Ok(UpdateBlueprintOutcome::Stale);
    }
    let mut next = latest;
    next.version += 1;
    next.created_at = now;
    next.confirmed = None;
    change(&mut next)?;
    next.hash = canonical_blueprint_hash(&next)?;
    next.violations = validate_blueprint(&next);
    let row = blueprint_to_row(&next)?;
    orch_store::write(conn, |tx| {
        v4::insert_blueprint(tx, &row)?;
        tx.execute(
            "UPDATE goals SET playbook = ?1, approval_mode = ?2, updated_at = ?3 WHERE id = ?4",
            (
                next.playbook.as_str(),
                next.approval_mode.as_str(),
                now,
                goal_id,
            ),
        )?;
        keep_target(tx, &next)?;
        hold_countdown(tx, goal_id, now)
    })?;
    Ok(UpdateBlueprintOutcome::Updated(Box::new(next)))
}

/// The goal's own row says where it lands (§27.3 `GoalRow.landing_target`).
fn keep_target(tx: &orch_store::Transaction<'_>, bp: &Blueprint) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE goals SET landing_target = ?1 WHERE id = ?2",
        (bp.contracts.work.landing.target.as_str(), &bp.goal_id),
    )?;
    Ok(())
}

/// A person who changes the design is reading it: the automatic confirmation stops and waits
/// for theirs (§25.2).
fn hold_countdown(
    tx: &orch_store::Transaction<'_>,
    goal_id: &str,
    now: f64,
) -> Result<(), StoreError> {
    if let Some(mut row) = v4::get_phase0_session(tx, goal_id)?
        && row.countdown_deadline.take().is_some()
    {
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
    }
    Ok(())
}

fn blueprint_to_row(bp: &Blueprint) -> Result<BlueprintRow, BlueprintError> {
    let quality = QualityPayload {
        playbook: bp.playbook,
        playbook_reason: bp.playbook_reason.clone(),
        playbook_auto: bp.playbook_auto,
        arena: bp.arena.clone(),
        guardrails: bp.guardrails.clone(),
        layers: bp.layers.clone(),
        states: bp.states.clone(),
        transitions: bp.transitions.clone(),
        requirements: bp.requirements.clone(),
    };
    let skeleton: Vec<Value> = bp
        .skeleton
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|_| BlueprintError::Invalid("invalid skeleton"))?;
    let mut field_origins = BTreeMap::new();
    for (k, v) in &bp.field_origins {
        field_origins.insert(
            k.clone(),
            serde_json::to_value(v)
                .map_err(|_| BlueprintError::Invalid("invalid field_origins"))?,
        );
    }
    let violations: Vec<Value> = bp
        .violations
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|_| BlueprintError::Invalid("invalid violations"))?;
    let applied_skills: Vec<Value> = bp
        .applied_skills
        .iter()
        .map(|s| Value::String(s.clone()))
        .collect();
    let origin = serde_json::to_value(bp.origin)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or(BlueprintError::Invalid("invalid origin"))?;
    Ok(BlueprintRow {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
        form: bp.form.as_str().to_owned(),
        form_label: bp
            .form_label
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| BlueprintError::Invalid("invalid form_label"))?,
        approval_mode: bp.approval_mode.as_str().to_owned(),
        summary: serde_json::to_value(&bp.summary)
            .map_err(|_| BlueprintError::Invalid("invalid summary"))?,
        contracts: serde_json::to_value(&bp.contracts)
            .map_err(|_| BlueprintError::Invalid("invalid contracts"))?,
        skeleton,
        field_origins,
        quality: serde_json::to_value(&quality)
            .map_err(|_| BlueprintError::Invalid("invalid quality payload"))?,
        violations,
        applied_skills,
        origin,
        made_by: bp
            .made_by
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| BlueprintError::Invalid("invalid made_by"))?,
        confirmed_at: bp.confirmed.as_ref().map(|c| c.at),
        confirmed_by: bp.confirmed.as_ref().map(|c| c.by.clone()),
        created_at: bp.created_at,
    })
}

fn row_to_blueprint(
    row: &BlueprintRow,
    eta: EtaEstimate,
    follows_goal: Option<String>,
) -> Option<Blueprint> {
    let form: ArtifactForm = serde_json::from_value(Value::String(row.form.clone())).ok()?;
    let form_label: Option<DisplayText> = row
        .form_label
        .as_ref()
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .ok()?;
    let approval_mode: ApprovalMode =
        serde_json::from_value(Value::String(row.approval_mode.clone())).ok()?;
    let summary: FreeDesign = serde_json::from_value(row.summary.clone()).ok()?;
    let contracts: CommonContracts = serde_json::from_value(row.contracts.clone()).ok()?;
    let skeleton: Vec<SkeletonEntry> = row
        .skeleton
        .iter()
        .map(|v| serde_json::from_value(v.clone()))
        .collect::<Result<_, _>>()
        .ok()?;
    let mut field_origins = BTreeMap::new();
    for (k, v) in &row.field_origins {
        field_origins.insert(k.clone(), serde_json::from_value(v.clone()).ok()?);
    }
    let quality: QualityPayload = serde_json::from_value(row.quality.clone()).ok()?;
    let violations: Vec<Violation> = row
        .violations
        .iter()
        .map(|v| serde_json::from_value(v.clone()))
        .collect::<Result<_, _>>()
        .ok()?;
    let applied_skills: Vec<String> = row
        .applied_skills
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    let origin: TextOrigin = serde_json::from_value(Value::String(row.origin.clone())).ok()?;
    let made_by: Option<ModelInfo> = row
        .made_by
        .as_ref()
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .ok()?;
    let confirmed = match (row.confirmed_at, &row.confirmed_by) {
        (Some(at), Some(by)) if at.is_finite() && !by.trim().is_empty() => {
            Some(ConfirmInfo { at, by: by.clone() })
        }
        (None, None) => None,
        _ => return None,
    };
    let one_way = one_way(&contracts, &skeleton, confirmed.as_ref());
    Some(Blueprint {
        goal_id: row.goal_id.clone(),
        version: row.version,
        hash: row.hash.clone(),
        form,
        form_label,
        summary,
        contracts,
        skeleton,
        approval_mode,
        playbook: quality.playbook,
        playbook_reason: quality.playbook_reason,
        playbook_auto: quality.playbook_auto,
        arena: quality.arena,
        guardrails: quality.guardrails,
        layers: quality.layers,
        states: quality.states,
        transitions: quality.transitions,
        origin,
        made_by,
        created_at: row.created_at,
        confirmed,
        violations,
        field_origins,
        eta,
        applied_skills,
        requirements: quality.requirements,
        follows_goal,
        one_way,
    })
}

/// The hard-to-undo choices of a design. Whoever confirmed the design took them with it.
fn one_way(
    contracts: &CommonContracts,
    skeleton: &[SkeletonEntry],
    confirmed: Option<&ConfirmInfo>,
) -> Option<Vec<OneWayFlag>> {
    let mut flags = oneway::of_design(&contracts.work.zones, skeleton)?;
    for flag in &mut flags {
        flag.approval = confirmed.cloned();
    }
    Some(flags)
}

/// How long the whole goal will take, before its cards are known (§25.2).
fn derive_blueprint_eta(conn: &Connection) -> Result<EtaEstimate, BlueprintError> {
    let first = EtaEstimate {
        stage: "blueprint".to_owned(),
        elapsed_s: 0,
        min_s: None,
        max_s: None,
        tier: Some(EstimateTier::Medium),
        provisional: true,
        overrun_reason: None,
        from_history: false,
    };
    Ok(crate::estimate::goal(conn, first)?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum GuardrailStack {
    Python,
    TypeScript,
    Rust,
    Go,
}

/// Returns `None` when the blueprint leaves `toolchains` unspecified, or `Some(stacks)`
/// containing the registered guardrail stacks corresponding to the declared toolchains.
/// An explicit toolchain with no registered guardrail stack (e.g. `java`) yields `Some(empty)`
/// so mismatched rules such as `py.ruff.F401` are rejected instead of wildcard-allowed.
fn blueprint_stacks(bp: &Blueprint) -> Option<HashSet<GuardrailStack>> {
    if bp.contracts.environment.toolchains.is_empty() {
        return None;
    }
    let mut stacks = HashSet::new();
    for tc in &bp.contracts.environment.toolchains {
        match tc.lang.trim().to_ascii_lowercase().as_str() {
            "python" | "py" => {
                stacks.insert(GuardrailStack::Python);
            }
            "typescript" | "ts" | "javascript" | "js" | "node" | "nodejs" => {
                stacks.insert(GuardrailStack::TypeScript);
            }
            "rust" | "rs" => {
                stacks.insert(GuardrailStack::Rust);
            }
            "go" | "golang" => {
                stacks.insert(GuardrailStack::Go);
            }
            _ => {}
        }
    }
    Some(stacks)
}

fn registered_rule_stack(g: &GuardrailSpec) -> Option<GuardrailStack> {
    let rule = g.rule_id.trim();
    let tool = g.tool.trim();
    if rule.is_empty() || tool.is_empty() || rule != g.rule_id || tool != g.tool {
        return None;
    }
    match tool {
        "ruff" => {
            let valid = match g.kind {
                GuardrailKind::Lint => matches!(
                    rule,
                    "py.ruff.pyflakes"
                        | "py.ruff.bugbear"
                        | "py.ruff.forbid_debug"
                        | "py.ruff.lint"
                        | "py.ruff.F401"
                        | "py.ruff.F841"
                        | "py.ruff.B006"
                        | "py.ruff.E501"
                        | "py.ruff.I001"
                ),
                GuardrailKind::Unused => matches!(
                    rule,
                    "py.ruff.unused"
                        | "py.ruff.unused_imports"
                        | "py.ruff.unused_variables"
                        | "py.ruff.F401"
                        | "py.ruff.F841"
                ),
                _ => false,
            };
            valid.then_some(GuardrailStack::Python)
        }
        "mypy" => (g.kind == GuardrailKind::Typecheck
            && matches!(rule, "py.mypy.strict" | "py.mypy.typecheck"))
        .then_some(GuardrailStack::Python),
        "pyright" => (g.kind == GuardrailKind::Typecheck
            && matches!(rule, "py.pyright.strict" | "py.pyright.typecheck"))
        .then_some(GuardrailStack::Python),
        "import-linter" => (g.kind == GuardrailKind::ImportBoundary
            && matches!(
                rule,
                "py.import_linter.layers"
                    | "py.import_linter.boundary"
                    | "py.import-linter.layers"
                    | "py.import-linter.boundary"
            ))
        .then_some(GuardrailStack::Python),
        "tsc" => {
            let valid = match g.kind {
                GuardrailKind::Typecheck => matches!(
                    rule,
                    "ts.strict" | "ts.typecheck" | "ts.no_fallthrough_cases_in_switch"
                ),
                GuardrailKind::Unused => {
                    matches!(rule, "ts.no_unused_locals" | "ts.no_unused_parameters")
                }
                _ => false,
            };
            valid.then_some(GuardrailStack::TypeScript)
        }
        "eslint" => {
            let valid = match g.kind {
                GuardrailKind::Lint => matches!(
                    rule,
                    "ts.eslint.no_explicit_any"
                        | "ts.eslint.no_floating_promises"
                        | "ts.eslint.lint"
                        | "js.eslint.lint"
                ),
                GuardrailKind::ImportBoundary => matches!(
                    rule,
                    "ts.eslint.import_boundary" | "ts.eslint.layers" | "js.eslint.import_boundary"
                ),
                GuardrailKind::Unused => {
                    matches!(
                        rule,
                        "ts.eslint.no_unused_vars" | "js.eslint.no_unused_vars"
                    )
                }
                _ => false,
            };
            valid.then_some(GuardrailStack::TypeScript)
        }
        "knip" => (g.kind == GuardrailKind::Unused
            && matches!(rule, "ts.knip.unused" | "js.knip.unused"))
        .then_some(GuardrailStack::TypeScript),
        "clippy" => {
            let valid = match g.kind {
                GuardrailKind::Lint => matches!(
                    rule,
                    "rs.clippy.lint" | "rs.clippy.pedantic" | "rs.clippy.warnings"
                ),
                GuardrailKind::Unused => rule == "rs.clippy.unused",
                _ => false,
            };
            valid.then_some(GuardrailStack::Rust)
        }
        "rustc" | "cargo-check" => (g.kind == GuardrailKind::Typecheck
            && matches!(rule, "rs.typecheck" | "rs.rustc.typecheck"))
        .then_some(GuardrailStack::Rust),
        "go vet" | "vet" | "golangci-lint" => (g.kind == GuardrailKind::Lint
            && matches!(
                rule,
                "go.vet.lint" | "go.golangci.lint" | "go.staticcheck.lint"
            ))
        .then_some(GuardrailStack::Go),
        _ => None,
    }
}

fn is_known_guardrail_rule(
    g: &GuardrailSpec,
    selected_stacks: Option<&HashSet<GuardrailStack>>,
) -> bool {
    let Some(rule_stack) = registered_rule_stack(g) else {
        return false;
    };
    selected_stacks.is_none_or(|stacks| stacks.contains(&rule_stack))
}

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

fn normalize_zone_segments(raw: &str) -> Option<(Vec<String>, bool)> {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    let trailing_slash = s.ends_with('/');
    let segs: Vec<String> = s
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .map(str::to_owned)
        .collect();
    if segs.is_empty() {
        return None;
    }
    Some((segs, trailing_slash))
}

fn segment_globs_overlap(a: &str, b: &str) -> bool {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let (m, n) = (ac.len(), bc.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[m][n] = true;
    for i in (0..=m).rev() {
        for j in (0..=n).rev() {
            if i == m && j == n {
                continue;
            }
            let mut ok = false;
            if i < m && ac[i] == '*' {
                // '*' in `a` matches 0 chars or consumes 1 char from `b`.
                ok |= dp[i + 1][j];
                if j < n {
                    ok |= dp[i][j + 1];
                }
            }
            if j < n && bc[j] == '*' {
                // '*' in `b` matches 0 chars or consumes 1 char from `a`.
                ok |= dp[i][j + 1];
                if i < m {
                    ok |= dp[i + 1][j];
                }
            }
            if i < m
                && j < n
                && ac[i] != '*'
                && bc[j] != '*'
                && (ac[i] == '?' || bc[j] == '?' || ac[i] == bc[j])
            {
                ok |= dp[i + 1][j + 1];
            }
            dp[i][j] = ok;
        }
    }
    dp[0][0]
}

fn segment_slices_overlap(a: &[String], b: &[String]) -> bool {
    let (m, n) = (a.len(), b.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[m][n] = true;
    for i in (0..=m).rev() {
        for j in (0..=n).rev() {
            if i == m && j == n {
                continue;
            }
            let mut ok = false;
            if i < m && a[i] == "**" {
                ok |= dp[i + 1][j];
                if j < n {
                    ok |= dp[i][j + 1];
                }
            }
            if j < n && b[j] == "**" {
                ok |= dp[i][j + 1];
                if i < m {
                    ok |= dp[i + 1][j];
                }
            }
            if i < m && j < n && a[i] != "**" && b[j] != "**" && segment_globs_overlap(&a[i], &b[j])
            {
                ok |= dp[i + 1][j + 1];
            }
            dp[i][j] = ok;
        }
    }
    dp[0][0]
}

fn paths_overlap(a: &str, b: &str) -> bool {
    let (Some((mut sa, slash_a)), Some((mut sb, slash_b))) =
        (normalize_zone_segments(a), normalize_zone_segments(b))
    else {
        return false;
    };
    if slash_a && sa.last().map(String::as_str) != Some("**") {
        sa.push("**".to_owned());
    }
    if slash_b && sb.last().map(String::as_str) != Some("**") {
        sb.push("**".to_owned());
    }
    if segment_slices_overlap(&sa, &sb) {
        return true;
    }
    if !sa.iter().any(|seg| has_glob_meta(seg)) {
        let mut sa_dir = sa.clone();
        sa_dir.push("**".to_owned());
        if segment_slices_overlap(&sa_dir, &sb) {
            return true;
        }
    }
    if !sb.iter().any(|seg| has_glob_meta(seg)) {
        let mut sb_dir = sb.clone();
        sb_dir.push("**".to_owned());
        if segment_slices_overlap(&sa, &sb_dir) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::WorkZone;

    const NOW: f64 = 1_765_400_000.0;

    /// The first design of a Mock scenario, taken as the engine's own: most of them name no
    /// proof, which a planner's design must.
    fn scenario_blueprint(raw_json: &str) -> Blueprint {
        let parsed: Value = serde_json::from_str(raw_json).unwrap();
        for item in parsed["script"].as_array().unwrap() {
            if let Some(bp_val) = item["event"]["session"].get("blueprint")
                && !bp_val.is_null()
            {
                let mut bp: Blueprint = serde_json::from_value(bp_val.clone()).unwrap();
                bp.origin = TextOrigin::Engine;
                return bp;
            }
        }
        panic!("scenario contained no blueprint");
    }

    fn setup_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/src', '/tmp/can', 'main', ?1)",
                [NOW - 100.0],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "demo goal",
                    state: "active",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(NOW - 50.0),
                },
                NOW - 50.0,
            )?;
            v4::set_goal_phase(tx, "G1", "blueprint", NOW - 50.0)
        })
        .unwrap();
        (dir, conn)
    }

    /// The "must pass" column of the §27.8 table.
    #[test]
    fn a_planned_design_proves_the_milestones_its_playbook_names() {
        let mut bp = scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_ml.json"));
        bp.origin = TextOrigin::Model;
        let mut step = bp.contracts.verification.proofs[0].clone();
        step.path = ProofPath::Success;
        step.required = true;
        let unproved = |bp: &Blueprint| -> Vec<String> {
            let found = validate_blueprint(bp).into_iter();
            found
                .filter(|v| v.code == "no_success_proof")
                .map(|v| v.field_path)
                .collect()
        };
        let place = |i: usize| format!("contracts.work.milestones[{i}].proofs");
        for (playbook, needed) in [
            (PlaybookKind::Feature, &[0, 2][..]),
            (PlaybookKind::Prototype, &[0]),
            (PlaybookKind::Bugfix, &[2]),
            (PlaybookKind::Hillclimb, &[2]),
            (PlaybookKind::Gardening, &[2]),
        ] {
            bp.playbook = playbook;
            bp.contracts.verification.proofs = vec![step.clone()];
            for m in &mut bp.contracts.work.milestones {
                m.proofs.clear();
            }
            let all: Vec<String> = needed.iter().map(|&i| place(i)).collect();
            assert_eq!(unproved(&bp), all, "{playbook:?}");
            for &i in needed {
                bp.contracts.work.milestones[i].proofs = vec![step.proof_id.clone()];
            }
            assert_eq!(unproved(&bp), Vec::<String>::new(), "{playbook:?}");
            // An error path, or a step the goal may go on without, shows no result.
            bp.contracts.verification.proofs[0].path = ProofPath::Error;
            assert_eq!(unproved(&bp), all, "{playbook:?}");
            bp.contracts.verification.proofs[0].path = ProofPath::Success;
            bp.contracts.verification.proofs[0].required = false;
            assert_eq!(unproved(&bp), all, "{playbook:?}");
        }
    }

    #[test]
    fn roundtrip_save_load_stale_confirm_and_confirm_on_s1_web_scenario() {
        let (_dir, mut conn) = setup_db();
        let mut bp = scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp.hash.clear();
        assert!(validate_blueprint(&bp).is_empty());

        let saved = save_blueprint(&mut conn, &bp).unwrap();
        assert!(saved.hash.starts_with("sha256:"));
        assert!(valid_blueprint(&saved));

        let loaded = load_blueprint(&conn, "G1", None).unwrap().unwrap();
        assert_eq!(loaded, saved);
        let by_ver = load_blueprint(&conn, "G1", Some(1)).unwrap().unwrap();
        assert_eq!(by_ver, saved);

        // Wrong hash -> Stale.
        let stale = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: 1,
                hash: "sha256:wrong".into(),
            },
            "human",
            NOW + 1.0,
        )
        .unwrap();
        assert_eq!(stale, ConfirmBlueprintOutcome::Stale);

        // Matching version + hash -> Confirmed + phase moved to preparing.
        let ok = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: saved.version,
                hash: saved.hash.clone(),
            },
            "human",
            NOW + 2.0,
        )
        .unwrap();
        let ConfirmBlueprintOutcome::Confirmed(confirmed) = ok else {
            panic!("expected Confirmed, got {ok:?}");
        };
        assert!(confirmed.confirmed.is_some());
        let meta = v4::get_goal_v4_meta(&conn, "G1").unwrap().unwrap();
        assert_eq!(meta.phase, "preparing");
    }

    #[test]
    fn detects_zone_overlap_bugfix_repro_arena_and_state_violations_and_blocks_confirm() {
        let (_dir, mut conn) = setup_db();
        let mut bp = scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp.playbook = PlaybookKind::Bugfix;
        bp.contracts.verification.checks.clear();
        bp.contracts.work.zones = vec![
            WorkZone {
                zone_id: "z1".into(),
                name: DisplayText::new("API", TextOrigin::Model),
                owns_paths: vec!["src/api/**".into()],
            },
            WorkZone {
                zone_id: "z2".into(),
                name: DisplayText::new("Places", TextOrigin::Model),
                owns_paths: vec!["src/api/places.rs".into()],
            },
        ];
        bp.states = vec!["idle".into(), "idle".into()];
        bp.transitions = vec![StateEdge {
            src: "idle".into(),
            dst: "missing".into(),
            required: true,
        }];
        bp.hash.clear();

        let saved = save_blueprint(&mut conn, &bp).unwrap();
        let codes: Vec<&str> = saved.violations.iter().map(|v| v.code.as_str()).collect();
        assert!(codes.contains(&"zones_overlap"), "codes={codes:?}");
        assert!(codes.contains(&"bugfix_needs_repro"), "codes={codes:?}");
        assert!(codes.contains(&"state_name"), "codes={codes:?}");
        assert!(
            codes.contains(&"transition_unknown_state"),
            "codes={codes:?}"
        );

        let res = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: saved.version,
                hash: saved.hash.clone(),
            },
            "human",
            NOW + 1.0,
        )
        .unwrap();
        assert!(matches!(res, ConfirmBlueprintOutcome::Violations(v) if !v.is_empty()));
    }

    #[test]
    fn set_playbook_bumps_version_aligns_milestones_and_clears_disallowed_arena() {
        let (_dir, mut conn) = setup_db();
        let mut bp = scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp.hash.clear();
        let saved = save_blueprint(&mut conn, &bp).unwrap();

        let updated = set_playbook(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: saved.version,
                hash: saved.hash.clone(),
            },
            PlaybookKind::Feature,
            MessageRef {
                key: MessageKey::PlaybookFeature,
                args: BTreeMap::new(),
                text_args: BTreeMap::new(),
            },
            NOW + 5.0,
        )
        .unwrap();
        let UpdateBlueprintOutcome::Updated(v2) = updated else {
            panic!("expected Updated, got {updated:?}");
        };
        assert_eq!(v2.version, 2);
        assert_eq!(v2.playbook, PlaybookKind::Feature);
        assert!(!v2.playbook_auto);
        assert!(v2.arena.is_none());
        assert_ne!(v2.hash, saved.hash);

        // Old version 1 confirm is now Stale.
        let stale = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: 1,
                hash: saved.hash,
            },
            "human",
            NOW + 6.0,
        )
        .unwrap();
        assert_eq!(stale, ConfirmBlueprintOutcome::Stale);
    }

    #[test]
    fn a_choice_of_screen_1_is_a_new_version_with_its_own_hash() {
        let (_dir, mut conn) = setup_db();
        let mut bp = scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp.hash.clear();
        bp.approval_mode = ApprovalMode::Auto;
        bp.contracts.work.landing.available = vec![LandingTarget::Branch, LandingTarget::Main];
        let mut shown = save_blueprint(&mut conn, &bp).unwrap();
        let target = |conn: &Connection| {
            v4::get_goal_v4_meta(conn, "G1")
                .unwrap()
                .unwrap()
                .landing_target
        };
        assert_eq!(target(&conn).as_deref(), Some("branch"));

        for (field, value) in [("landing.target", "main"), ("limits.preset", "reserve_0")] {
            let value = Scalar::Str(value.into());
            let expect = BlueprintRef {
                goal_id: "G1".into(),
                version: shown.version,
                hash: shown.hash.clone(),
            };
            let set = set_field(&mut conn, "G1", &expect, (field, &value), NOW + 5.0).unwrap();
            let UpdateBlueprintOutcome::Updated(next) = set else {
                panic!("expected Updated, got {set:?}");
            };
            assert_eq!(next.version, shown.version + 1);
            assert_ne!(next.hash, shown.hash);
            let origin = next.field_origins.get(&format!("contracts.work.{field}"));
            assert_eq!(origin, Some(&FieldOrigin::Human));
            // The version before it is no longer the one on the screen.
            let old = set_field(&mut conn, "G1", &expect, (field, &value), NOW + 6.0).unwrap();
            assert_eq!(old, UpdateBlueprintOutcome::Stale);
            shown = *next;
        }
        let work = &shown.contracts.work;
        assert_eq!(work.landing.target, LandingTarget::Main);
        assert!(work.landing.auto_apply);
        assert_eq!(work.limits.human_reserve_pct, 0);
        assert_eq!(target(&conn).as_deref(), Some("main"));

        let expect = BlueprintRef {
            goal_id: "G1".into(),
            version: shown.version,
            hash: shown.hash,
        };
        for (field, value) in [
            ("landing.target", Scalar::Str("draft_pr".into())),
            ("limits.preset", Scalar::Int(20)),
            ("arena", Scalar::Str("on".into())),
        ] {
            let refused = set_field(&mut conn, "G1", &expect, (field, &value), NOW + 7.0);
            assert!(
                matches!(refused, Err(BlueprintError::Invalid(_))),
                "{field}"
            );
        }
    }

    #[test]
    fn glob_zone_overlap_and_unknown_guardrail_rule_block_confirm() {
        let (_dir, mut conn) = setup_db();

        // Non-overlapping globs should pass cleanly.
        assert!(!paths_overlap("src/*.rs", "src/*.ts"));
        assert!(!paths_overlap("src/*.rs", "src/sub/lib.rs"));
        assert!(paths_overlap("src/*.rs", "src/lib.rs"));
        assert!(paths_overlap("src/**/*.rs", "src/a/b/lib.rs"));

        // 1. Overlapping glob zones (`src/*.rs` vs `src/lib.rs`) emit zones_overlap & block confirm.
        let mut bp_overlap =
            scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp_overlap.contracts.work.zones = vec![
            WorkZone {
                zone_id: "z1".into(),
                name: DisplayText::new("Rust root", TextOrigin::Model),
                owns_paths: vec!["src/*.rs".into()],
            },
            WorkZone {
                zone_id: "z2".into(),
                name: DisplayText::new("Lib file", TextOrigin::Model),
                owns_paths: vec!["src/lib.rs".into()],
            },
        ];
        bp_overlap.hash.clear();
        let saved_overlap = save_blueprint(&mut conn, &bp_overlap).unwrap();
        assert!(
            saved_overlap
                .violations
                .iter()
                .any(|v| v.code == "zones_overlap"),
            "violations={:?}",
            saved_overlap.violations
        );
        let confirm_overlap = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: saved_overlap.version,
                hash: saved_overlap.hash.clone(),
            },
            "human",
            NOW + 1.0,
        )
        .unwrap();
        assert!(
            matches!(confirm_overlap, ConfirmBlueprintOutcome::Violations(v) if v.iter().any(|x| x.code == "zones_overlap"))
        );

        // 2. Unknown enabled lint guardrail rule_id="not_a_rule", tool="ruff" emits
        //    guardrail_unknown_rule & blocks confirm.
        let mut bp_guard =
            scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp_guard.version = 2;
        bp_guard.guardrails.push(GuardrailSpec {
            rule_id: "not_a_rule".into(),
            kind: GuardrailKind::Lint,
            tool: "ruff".into(),
            enabled: true,
            origin: "seed".into(),
            config_paths: vec!["pyproject.toml".into()],
            warn_until: None,
        });
        bp_guard.hash.clear();
        let saved_guard = save_blueprint(&mut conn, &bp_guard).unwrap();
        let unknown_v = saved_guard
            .violations
            .iter()
            .find(|v| v.code == "guardrail_unknown_rule")
            .expect("expected guardrail_unknown_rule violation");
        assert_eq!(
            unknown_v.message.args.get("rule_id"),
            Some(&Scalar::Str("not_a_rule".into()))
        );
        let confirm_guard = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: saved_guard.version,
                hash: saved_guard.hash.clone(),
            },
            "human",
            NOW + 2.0,
        )
        .unwrap();
        assert!(
            matches!(confirm_guard, ConfirmBlueprintOutcome::Violations(v) if v.iter().any(|x| x.code == "guardrail_unknown_rule"))
        );

        // Known stack guardrail rules pass validation.
        let mut bp_ok =
            scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp_ok.guardrails = vec![
            GuardrailSpec {
                rule_id: "py.ruff.F401".into(),
                kind: GuardrailKind::Unused,
                tool: "ruff".into(),
                enabled: true,
                origin: "detected".into(),
                config_paths: vec!["pyproject.toml".into()],
                warn_until: None,
            },
            GuardrailSpec {
                rule_id: "py.ruff.bugbear".into(),
                kind: GuardrailKind::Lint,
                tool: "ruff".into(),
                enabled: true,
                origin: "seed".into(),
                config_paths: vec!["pyproject.toml".into()],
                warn_until: None,
            },
            GuardrailSpec {
                rule_id: "ts.strict".into(),
                kind: GuardrailKind::Typecheck,
                tool: "tsc".into(),
                enabled: true,
                origin: "seed".into(),
                config_paths: vec!["tsconfig.json".into()],
                warn_until: None,
            },
        ];
        // Match toolchains to the guardrails' stacks.
        bp_ok.contracts.environment.toolchains = vec![
            orch_contract::Toolchain {
                lang: "python".into(),
                version: Some("3.12".into()),
                manager: "uv".into(),
            },
            orch_contract::Toolchain {
                lang: "typescript".into(),
                version: Some("5.6".into()),
                manager: "pnpm".into(),
            },
        ];
        assert!(validate_blueprint(&bp_ok).is_empty());

        // Shape-valid but unregistered ruff code (py.ruff.ZZZZ9999) must be rejected and block confirm.
        let (_dir, mut conn) = setup_db();
        let mut bp_unreg = bp_ok.clone();
        bp_unreg.guardrails = vec![orch_contract::GuardrailSpec {
            rule_id: "py.ruff.ZZZZ9999".into(),
            kind: GuardrailKind::Lint,
            tool: "ruff".into(),
            enabled: true,
            origin: "seed".into(),
            config_paths: vec!["pyproject.toml".into()],
            warn_until: None,
        }];
        bp_unreg.hash.clear();
        let saved_unreg = save_blueprint(&mut conn, &bp_unreg).unwrap();
        assert!(
            saved_unreg
                .violations
                .iter()
                .any(|v| v.code == "guardrail_unknown_rule")
        );
        let confirm_unreg = confirm_blueprint(
            &mut conn,
            &saved_unreg.goal_id,
            &BlueprintRef {
                goal_id: saved_unreg.goal_id.clone(),
                version: saved_unreg.version,
                hash: saved_unreg.hash.clone(),
            },
            "human",
            NOW + 1.0,
        )
        .unwrap();
        assert!(matches!(
            confirm_unreg,
            ConfirmBlueprintOutcome::Violations(_)
        ));

        // Cross-stack mismatch (Python rule on Rust-only toolchain) is also rejected.
        let mut bp_mismatch = bp_ok;
        bp_mismatch.contracts.environment.toolchains = vec![orch_contract::Toolchain {
            lang: "rust".into(),
            version: Some("1.85".into()),
            manager: "cargo".into(),
        }];
        bp_mismatch.guardrails = vec![orch_contract::GuardrailSpec {
            rule_id: "py.ruff.F401".into(),
            kind: GuardrailKind::Lint,
            tool: "ruff".into(),
            enabled: true,
            origin: "seed".into(),
            config_paths: vec!["pyproject.toml".into()],
            warn_until: None,
        }];
        assert!(
            validate_blueprint(&bp_mismatch)
                .iter()
                .any(|v| v.code == "guardrail_unknown_rule")
        );
    }

    #[test]
    fn canonical_hash_uses_exact_ten_fields_and_save_rejects_mismatched_hash() {
        let (_dir, mut conn) = setup_db();
        let bp = scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        let base_hash = canonical_blueprint_hash(&bp).unwrap();

        // Changing summary, playbook_reason, playbook_auto, applied_skills, or field_origins must
        // NOT alter Blueprint.hash (DESIGN.md §27.7).
        let mut non_hashed = bp.clone();
        non_hashed.playbook_auto = !bp.playbook_auto;
        non_hashed.playbook_reason = MessageRef {
            key: MessageKey::PlaybookFeature,
            args: BTreeMap::new(),
            text_args: BTreeMap::new(),
        };
        non_hashed.summary.headline =
            DisplayText::new("Completely different summary", TextOrigin::Human);
        non_hashed.applied_skills.push("extra-skill".into());
        non_hashed.field_origins.clear();
        assert_eq!(canonical_blueprint_hash(&non_hashed).unwrap(), base_hash);

        // Changing one of the 10 designated fields MUST change Blueprint.hash.
        let mut semantic = bp.clone();
        semantic.layers.push("domain".into());
        assert_ne!(canonical_blueprint_hash(&semantic).unwrap(), base_hash);

        // save_blueprint must reject a non-empty hash that mismatches canonical content.
        let mut bad_hash = bp.clone();
        bad_hash.hash = "sha256:not-the-real-hash".into();
        let err = save_blueprint(&mut conn, &bad_hash).unwrap_err();
        assert!(matches!(err, BlueprintError::Invalid(_)));

        // save_blueprint accepts the exact canonical hash.
        let mut exact_hash = bp;
        exact_hash.hash = base_hash.clone();
        let saved = save_blueprint(&mut conn, &exact_hash).unwrap();
        assert_eq!(saved.hash, base_hash);
    }

    #[test]
    fn requirements_are_hashed_when_there_are_any_and_the_goal_continued_is_not() {
        let bp = scenario_blueprint(include_str!(
            "../../../orch-mock/scenarios/s1_requirements.json"
        ));
        let hash = |edit: &dyn Fn(&mut Blueprint)| {
            let mut other = bp.clone();
            edit(&mut other);
            canonical_blueprint_hash(&other).unwrap()
        };
        let whole = hash(&|_| {});
        let without = hash(&|b| b.requirements = None);
        assert_ne!(whole, without);
        assert_ne!(
            whole,
            hash(&|b| drop(b.requirements.as_mut().unwrap().pop()))
        );
        assert_ne!(
            whole,
            hash(&|b| {
                b.requirements.as_mut().unwrap()[0].expect =
                    DisplayText::new("Something else", TextOrigin::Human);
            })
        );
        assert!(bp.follows_goal.is_some());
        assert_eq!(whole, hash(&|b| b.follows_goal = None));
        // What was found hard to undo is a judgment about the design, not a part of it.
        assert_eq!(whole, hash(&|b| b.one_way = Some(Vec::new())));
        // Whether the remote is public is part of it, once that is known.
        let public = |known| {
            hash(&move |b: &mut Blueprint| {
                b.contracts.work.landing.remote_public = known;
            })
        };
        assert_eq!(whole, public(None));
        assert_ne!(whole, public(Some(false)));
        assert_ne!(public(Some(false)), public(Some(true)));
        // Not known, it leaves no trace in what is hashed below.
        let contracts = serde_json::to_string(&bp.contracts).unwrap();
        assert!(!contracts.contains("remote_public"));
        // Without requirements the hash is what it was before they existed: the ten fields alone.
        assert_eq!(without, hash(&|b| b.requirements = Some(Vec::new())));
        let json = |v: Result<String, serde_json::Error>| v.unwrap();
        let ten = format!(
            "{{\"contracts\":{},\"skeleton\":{},\"approval_mode\":{},\"form\":{},\"playbook\":{},\
             \"arena\":{},\"guardrails\":{},\"layers\":{},\"states\":{},\"transitions\":{}}}",
            json(serde_json::to_string(&bp.contracts)),
            json(serde_json::to_string(&bp.skeleton)),
            json(serde_json::to_string(&bp.approval_mode)),
            json(serde_json::to_string(&bp.form)),
            json(serde_json::to_string(&bp.playbook)),
            json(serde_json::to_string(&bp.arena)),
            json(serde_json::to_string(&bp.guardrails)),
            json(serde_json::to_string(&bp.layers)),
            json(serde_json::to_string(&bp.states)),
            json(serde_json::to_string(&bp.transitions)),
        );
        assert_eq!(without, format!("sha256:{}", hex::sha256(ten.as_bytes())));
    }

    #[test]
    fn requirements_and_the_goal_continued_come_back_from_the_database() {
        let (_dir, mut conn) = setup_db();
        let mut bp = scenario_blueprint(include_str!(
            "../../../orch-mock/scenarios/s1_requirements.json"
        ));
        bp.hash.clear();
        assert_eq!(bp.goal_id, "G4");
        assert_eq!(bp.follows_goal.as_deref(), Some("G1"));
        conn.execute(
            "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
             updated_at, phase) VALUES ('G4', 'R1', 'p', 'active', '[]', ?1, ?1, 'blueprint')",
            [NOW - 40.0],
        )
        .unwrap();
        // The goal itself continues nothing yet: the blueprint is refused, not saved without it.
        assert!(matches!(
            save_blueprint(&mut conn, &bp),
            Err(BlueprintError::Invalid(_))
        ));
        conn.execute("UPDATE goals SET follows_goal = 'G1' WHERE id = 'G4'", [])
            .unwrap();
        let saved = save_blueprint(&mut conn, &bp).unwrap();
        assert_eq!(saved.requirements, bp.requirements);
        assert_eq!(saved.follows_goal, bp.follows_goal);
        assert_eq!(load_blueprint(&conn, "G4", None).unwrap().unwrap(), saved);

        // A new version that only drops a requirement, and does not say which goal it continues.
        let mut next = saved.clone();
        next.version += 1;
        next.hash.clear();
        next.requirements.as_mut().unwrap().pop();
        next.follows_goal = None;
        let next = save_blueprint(&mut conn, &next).unwrap();
        assert_ne!(next.hash, saved.hash);
        assert_eq!(next.follows_goal, saved.follows_goal);
        assert_eq!(load_blueprint(&conn, "G4", None).unwrap().unwrap(), next);
        // Another playbook keeps both.
        let expect = BlueprintRef {
            goal_id: "G4".into(),
            version: next.version,
            hash: next.hash.clone(),
        };
        let reason = next.playbook_reason.clone();
        let changed = set_playbook(
            &mut conn,
            "G4",
            &expect,
            PlaybookKind::Prototype,
            reason,
            NOW + 1.0,
        )
        .unwrap();
        let UpdateBlueprintOutcome::Updated(changed) = changed else {
            panic!("{changed:?}");
        };
        assert_eq!(changed.requirements, next.requirements);
        assert_eq!(
            load_blueprint(&conn, "G4", None).unwrap().unwrap(),
            *changed
        );
    }

    #[test]
    fn quality_json_omits_eta_and_load_derives_eta_from_duration_stats() {
        let (_dir, mut conn) = setup_db();
        let mut bp = scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp.hash.clear();
        let saved = save_blueprint(&mut conn, &bp).unwrap();

        // Verify stored quality_json has no "eta" key (DESIGN.md line 4550).
        let raw_row = v4::latest_blueprint(&conn, "G1").unwrap().unwrap();
        assert!(
            raw_row.quality.get("eta").is_none(),
            "quality_json must not store eta: {}",
            raw_row.quality
        );

        // Insert a version 2 row directly with a quality_json object containing no "eta" key,
        // then verify load_blueprint and confirm_blueprint both succeed.
        let mut raw_v2 = raw_row;
        raw_v2.version = 2;
        assert!(raw_v2.quality.get("eta").is_none());
        orch_store::write(&mut conn, |tx| v4::insert_blueprint(tx, &raw_v2)).unwrap();

        let loaded_v2 = load_blueprint(&conn, "G1", Some(2)).unwrap().unwrap();
        assert_eq!(loaded_v2.version, 2);
        assert!(!loaded_v2.eta.from_history);
        assert_eq!(loaded_v2.eta.tier, Some(EstimateTier::Medium));
        assert!(loaded_v2.eta.provisional);

        // Populate duration_stats and verify load_blueprint derives eta from history.
        orch_store::write(&mut conn, |tx| {
            for took in [1.0, 600.0, 900.0, 1000.0, 90_000.0] {
                v4::record_duration_stat(tx, "goal", None, None, took, NOW - 10.0)?;
            }
            Ok(())
        })
        .unwrap();
        let loaded_with_hist = load_blueprint(&conn, "G1", Some(2)).unwrap().unwrap();
        assert!(loaded_with_hist.eta.from_history);
        assert_eq!(loaded_with_hist.eta.tier, Some(EstimateTier::Short));
        let eta = &loaded_with_hist.eta;
        assert_eq!((eta.min_s, eta.max_s), (Some(600), Some(1000)));

        let confirmed = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: 2,
                hash: saved.hash,
            },
            "human",
            NOW + 5.0,
        )
        .unwrap();
        assert!(matches!(confirmed, ConfirmBlueprintOutcome::Confirmed(_)));
    }

    #[test]
    fn explicit_unregistered_toolchain_rejects_mismatched_guardrail_unlike_empty_toolchains() {
        let (_dir, mut conn) = setup_db();
        let py_rule = GuardrailSpec {
            rule_id: "py.ruff.F401".into(),
            kind: GuardrailKind::Unused,
            tool: "ruff".into(),
            enabled: true,
            origin: "detected".into(),
            config_paths: vec!["pyproject.toml".into()],
            warn_until: None,
        };

        // 1. Explicit toolchain `java` (no registered guardrail stack) MUST reject `py.ruff.F401`
        //    with `guardrail_unknown_rule` and block confirm.
        let mut bp_java =
            scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp_java.contracts.environment.toolchains = vec![orch_contract::Toolchain {
            lang: "java".into(),
            version: Some("21".into()),
            manager: "none".into(),
        }];
        bp_java.guardrails = vec![py_rule.clone()];
        bp_java.hash.clear();
        let violations_java = validate_blueprint(&bp_java);
        assert!(
            violations_java
                .iter()
                .any(|v| v.code == "guardrail_unknown_rule"),
            "java-only toolchain must reject py.ruff.F401, got {violations_java:?}"
        );
        let saved_java = save_blueprint(&mut conn, &bp_java).unwrap();
        let confirm_java = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: saved_java.version,
                hash: saved_java.hash.clone(),
            },
            "human",
            NOW + 1.0,
        )
        .unwrap();
        assert!(matches!(
            confirm_java,
            ConfirmBlueprintOutcome::Violations(v) if v.iter().any(|x| x.code == "guardrail_unknown_rule")
        ));

        // 2. Unspecified (`toolchains = []`) still allows a registered rule (`py.ruff.F401`).
        let mut bp_empty =
            scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp_empty.version = 2;
        bp_empty.contracts.environment.toolchains.clear();
        bp_empty.guardrails = vec![py_rule];
        bp_empty.hash.clear();
        let violations_empty = validate_blueprint(&bp_empty);
        assert!(
            violations_empty.is_empty(),
            "empty toolchains should accept registered py.ruff.F401, got {violations_empty:?}"
        );
    }

    #[test]
    fn duplicate_or_blank_zone_ids_produce_violations_and_block_confirm() {
        let (_dir, mut conn) = setup_db();

        // 1. Duplicate `zone_id` with non-overlapping paths must still violate and block confirm.
        let mut bp_dup =
            scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp_dup.contracts.work.zones = vec![
            orch_contract::WorkZone {
                zone_id: "z1".into(),
                name: DisplayText::new("Source", TextOrigin::Model),
                owns_paths: vec!["src/**".into()],
            },
            orch_contract::WorkZone {
                zone_id: "z1".into(),
                name: DisplayText::new("Docs", TextOrigin::Model),
                owns_paths: vec!["docs/**".into()],
            },
        ];
        bp_dup.hash.clear();
        let saved_dup = save_blueprint(&mut conn, &bp_dup).unwrap();
        assert!(
            saved_dup
                .violations
                .iter()
                .any(|v| v.code == "duplicate_zone_id"
                    && v.field_path == "contracts.work.zones[1].zone_id"),
            "duplicate zone_id must be flagged, got {:?}",
            saved_dup.violations
        );
        let confirmed_dup = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: saved_dup.version,
                hash: saved_dup.hash.clone(),
            },
            "human",
            NOW + 1.0,
        )
        .unwrap();
        assert!(matches!(
            confirmed_dup,
            ConfirmBlueprintOutcome::Violations(v) if v.iter().any(|x| x.code == "duplicate_zone_id")
        ));

        // 2. Blank `zone_id` must also violate and block confirm.
        let mut bp_blank =
            scenario_blueprint(include_str!("../../../orch-mock/scenarios/s1_web.json"));
        bp_blank.version = 2;
        bp_blank.contracts.work.zones = vec![orch_contract::WorkZone {
            zone_id: "   ".into(),
            name: DisplayText::new("Blank", TextOrigin::Model),
            owns_paths: vec!["src/**".into()],
        }];
        bp_blank.hash.clear();
        let saved_blank = save_blueprint(&mut conn, &bp_blank).unwrap();
        assert!(
            saved_blank
                .violations
                .iter()
                .any(|v| v.code == "invalid_zone_id"
                    && v.field_path == "contracts.work.zones[0].zone_id"),
            "blank zone_id must be flagged, got {:?}",
            saved_blank.violations
        );
        let confirmed_blank = confirm_blueprint(
            &mut conn,
            "G1",
            &BlueprintRef {
                goal_id: "G1".into(),
                version: saved_blank.version,
                hash: saved_blank.hash.clone(),
            },
            "human",
            NOW + 2.0,
        )
        .unwrap();
        assert!(matches!(
            confirmed_blank,
            ConfirmBlueprintOutcome::Violations(v) if v.iter().any(|x| x.code == "invalid_zone_id")
        ));
    }
}
