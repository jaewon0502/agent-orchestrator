//! DESIGN.md §27.4. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.4 `Urgency`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum Urgency {
    #[serde(rename = "decide_now")]
    DecideNow,
    #[serde(rename = "fyi")]
    Fyi,
}

impl Urgency {
    pub const ALL: [Urgency; 2] = [Urgency::DecideNow, Urgency::Fyi];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Urgency::DecideNow => "decide_now",
            Urgency::Fyi => "fyi",
        }
    }
}

/// DESIGN.md §27.4 `TodoKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum TodoKind {
    #[serde(rename = "resume_all")]
    ResumeAll,
    #[serde(rename = "resume_pause")]
    ResumePause,
    #[serde(rename = "resume_scope")]
    ResumeScope,
    #[serde(rename = "unhold")]
    Unhold,
    #[serde(rename = "package_request")]
    PackageRequest,
    #[serde(rename = "one_way_review")]
    OneWayReview,
    #[serde(rename = "proof_failed")]
    ProofFailed,
    #[serde(rename = "hillclimb_decision")]
    HillclimbDecision,
    #[serde(rename = "phase0_waiting")]
    Phase0Waiting,
    #[serde(rename = "prep_failed")]
    PrepFailed,
    #[serde(rename = "plan_failed")]
    PlanFailed,
    #[serde(rename = "se4_approval")]
    Se4Approval,
    #[serde(rename = "se4_unknown")]
    Se4Unknown,
    #[serde(rename = "credential_missing")]
    CredentialMissing,
    #[serde(rename = "token_age")]
    TokenAge,
    #[serde(rename = "agy_login")]
    AgyLogin,
    #[serde(rename = "offering_token")]
    OfferingToken,
    #[serde(rename = "no_cross_verifier")]
    NoCrossVerifier,
    #[serde(rename = "baseline_blocked")]
    BaselineBlocked,
    #[serde(rename = "cli_stopped")]
    CliStopped,
    #[serde(rename = "control_apply")]
    ControlApply,
    #[serde(rename = "commander_mass_action")]
    CommanderMassAction,
    #[serde(rename = "decision_confirm")]
    DecisionConfirm,
    #[serde(rename = "daemon_missing")]
    DaemonMissing,
    #[serde(rename = "state_root_instructions")]
    StateRootInstructions,
    #[serde(rename = "m1_preview")]
    M1Preview,
    #[serde(rename = "landing_pending")]
    LandingPending,
    #[serde(rename = "briefing_unread")]
    BriefingUnread,
    #[serde(rename = "cli_refused")]
    CliRefused,
    #[serde(rename = "cli_followed")]
    CliFollowed,
    #[serde(rename = "skills_confirm")]
    SkillsConfirm,
    #[serde(rename = "package_auto_installed")]
    PackageAutoInstalled,
    #[serde(rename = "model_plan_changed")]
    ModelPlanChanged,
    #[serde(rename = "lesson_suggest")]
    LessonSuggest,
    #[serde(rename = "arena_result")]
    ArenaResult,
    // The engine switched a route off by itself; `TodoItem.route_off` says which and why.
    #[serde(rename = "offering_off")]
    OfferingOff,
    // Every account the work could use has used up its limit.
    #[serde(rename = "limits_exhausted")]
    LimitsExhausted,
    // The subscription is used up and the work goes on with bought credits.
    #[serde(rename = "paid_credits")]
    PaidCredits,
}

impl TodoKind {
    pub const ALL: [TodoKind; 38] = [
        TodoKind::ResumeAll,
        TodoKind::ResumePause,
        TodoKind::ResumeScope,
        TodoKind::Unhold,
        TodoKind::PackageRequest,
        TodoKind::OneWayReview,
        TodoKind::ProofFailed,
        TodoKind::HillclimbDecision,
        TodoKind::Phase0Waiting,
        TodoKind::PrepFailed,
        TodoKind::PlanFailed,
        TodoKind::Se4Approval,
        TodoKind::Se4Unknown,
        TodoKind::CredentialMissing,
        TodoKind::TokenAge,
        TodoKind::AgyLogin,
        TodoKind::OfferingToken,
        TodoKind::NoCrossVerifier,
        TodoKind::BaselineBlocked,
        TodoKind::CliStopped,
        TodoKind::ControlApply,
        TodoKind::CommanderMassAction,
        TodoKind::DecisionConfirm,
        TodoKind::DaemonMissing,
        TodoKind::StateRootInstructions,
        TodoKind::M1Preview,
        TodoKind::LandingPending,
        TodoKind::BriefingUnread,
        TodoKind::CliRefused,
        TodoKind::CliFollowed,
        TodoKind::SkillsConfirm,
        TodoKind::PackageAutoInstalled,
        TodoKind::ModelPlanChanged,
        TodoKind::LessonSuggest,
        TodoKind::ArenaResult,
        TodoKind::OfferingOff,
        TodoKind::LimitsExhausted,
        TodoKind::PaidCredits,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            TodoKind::ResumeAll => "resume_all",
            TodoKind::ResumePause => "resume_pause",
            TodoKind::ResumeScope => "resume_scope",
            TodoKind::Unhold => "unhold",
            TodoKind::PackageRequest => "package_request",
            TodoKind::OneWayReview => "one_way_review",
            TodoKind::ProofFailed => "proof_failed",
            TodoKind::HillclimbDecision => "hillclimb_decision",
            TodoKind::Phase0Waiting => "phase0_waiting",
            TodoKind::PrepFailed => "prep_failed",
            TodoKind::PlanFailed => "plan_failed",
            TodoKind::Se4Approval => "se4_approval",
            TodoKind::Se4Unknown => "se4_unknown",
            TodoKind::CredentialMissing => "credential_missing",
            TodoKind::TokenAge => "token_age",
            TodoKind::AgyLogin => "agy_login",
            TodoKind::OfferingToken => "offering_token",
            TodoKind::NoCrossVerifier => "no_cross_verifier",
            TodoKind::BaselineBlocked => "baseline_blocked",
            TodoKind::CliStopped => "cli_stopped",
            TodoKind::ControlApply => "control_apply",
            TodoKind::CommanderMassAction => "commander_mass_action",
            TodoKind::DecisionConfirm => "decision_confirm",
            TodoKind::DaemonMissing => "daemon_missing",
            TodoKind::StateRootInstructions => "state_root_instructions",
            TodoKind::M1Preview => "m1_preview",
            TodoKind::LandingPending => "landing_pending",
            TodoKind::BriefingUnread => "briefing_unread",
            TodoKind::CliRefused => "cli_refused",
            TodoKind::CliFollowed => "cli_followed",
            TodoKind::SkillsConfirm => "skills_confirm",
            TodoKind::PackageAutoInstalled => "package_auto_installed",
            TodoKind::ModelPlanChanged => "model_plan_changed",
            TodoKind::LessonSuggest => "lesson_suggest",
            TodoKind::ArenaResult => "arena_result",
            TodoKind::OfferingOff => "offering_off",
            TodoKind::LimitsExhausted => "limits_exhausted",
            TodoKind::PaidCredits => "paid_credits",
        }
    }
}

/// DESIGN.md §27.4 `ChoiceOption`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ChoiceOption {
    pub value: String,
    pub label: PlainMessageRef,
}

/// DESIGN.md §27.4 `ParamSpec`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ParamSpec {
    pub name: String,
    pub r#type: String,
    pub required: bool,
    #[serde(default)]
    pub max_len: Option<i64>,
    #[serde(default)]
    pub choices: Vec<ChoiceOption>,
}

/// DESIGN.md §27.4 `ActionSpec`. `Serialize` and the rule both ways are in `rules.rs`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, try_from = "ActionSpecWire")]
pub struct ActionSpec {
    #[serde(default)]
    pub action: Option<ActionKind>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub copy: Option<CommandSpec>,
    pub key: String,
    pub label: PlainMessageRef,
    pub human_only: bool,
    pub needs_confirm: bool,
    pub destructive: bool,
    #[serde(default)]
    pub params: Vec<ParamSpec>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub(crate) struct ActionSpecWire {
    #[serde(default)]
    pub(crate) action: Option<ActionKind>,
    #[serde(default)]
    pub(crate) query: Option<String>,
    #[serde(default)]
    pub(crate) copy: Option<CommandSpec>,
    pub(crate) key: String,
    pub(crate) label: PlainMessageRef,
    pub(crate) human_only: bool,
    pub(crate) needs_confirm: bool,
    pub(crate) destructive: bool,
    #[serde(default)]
    pub(crate) params: Vec<ParamSpec>,
}

/// DESIGN.md §27.4 `PremiseReport`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PremiseReport {
    pub card_id: String,
    pub attempt_id: String,
    pub premise: DisplayText,
    pub evidence: DisplayText,
    pub proposal: DisplayText,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub reviewer: Option<ModelInfo>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub replan: Option<PlanPreview>,
    pub weakens_acceptance: bool,
}

/// DESIGN.md §27.4 `ProofFailedRef`: the bundle a `proof_failed` row is about, so a screen sends
/// `proof_rerun{bundle_id}` and `proof_fix_card{bundle_id}` from the row alone, also after it
/// connects again (change note `20261216-todo-proof-ref.md`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofFailedRef {
    pub bundle_id: String,
    pub milestone: Milestone,
}

/// DESIGN.md §27.4 `ControlApplyRef`: the plan a `control_apply` row shows, so a screen sends
/// `control_apply{plan_hash}` from the row alone, with the hash of the changes the person saw on
/// that row (change note `20261217-todo-control-apply-ref.md`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlApplyRef {
    pub plan_hash: String,
}

/// DESIGN.md §27.4 `TodoItem`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    pub item_id: String,
    pub version: i64,
    pub kind: TodoKind,
    pub urgency: Urgency,
    pub level: Level,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub target: Option<TargetRef>,
    pub title: MessageRef,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub detail: Option<DisplayText>,
    #[serde(serialize_with = "crate::json::finite")]
    pub created_at: f64,
    pub actions: Vec<ActionSpec>,
    #[serde(default)]
    pub premise_report: Option<PremiseReport>,
    #[serde(default)]
    pub one_way: Vec<OneWayFlag>,
    #[serde(default)]
    pub package: Option<PackageRequest>,
    /// Added after the contract was fixed, so `None` writes no key: a peer built before it
    /// refuses the key, `null` included. The engine sends a value only to a peer whose
    /// `contract_version` is its own (§27.1 '판 고정 뒤 더한 칸').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<ProofFailedRef>,
    /// Added after the contract was fixed, as `proof` is: on a `control_apply` row that carries
    /// the `control_apply` action only, and only to a peer of this contract version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_apply: Option<ControlApplyRef>,
    /// The cards this one row stands for, `target` first: held for the same cause, which one
    /// decision (`hold_retry_group`) answers for all. Added after the contract was fixed, as
    /// `proof` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covers: Option<Vec<String>>,
    /// What changed in the canonical repository, on the row of a stop with the scope `repo`:
    /// `repo_change.*` lines, each key once. Added after the contract was fixed, as `proof` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_changes: Option<Vec<MessageRef>>,
    /// The route an `offering_off` row is about and why it is off (`route.off.*` or
    /// `route.skip.*`), so a screen sends `offering_enable{offering_id}` from the row alone. A
    /// row without that action is one the person cannot switch on here. Added after the contract
    /// was fixed, as `proof` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_off: Option<RouteSkip>,
    /// Why the changed control files are not applied, on a `control_apply` row without the
    /// action: `violation.control_file` lines, at most `VIOLATIONS_MAX`; the title counts them
    /// all. Added after the contract was fixed, as `proof` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub violations: Option<Vec<Violation>>,
}

impl TodoItem {
    /// The most cards one row covers; the engine starts another row for more.
    pub const COVERS_MAX: usize = 50;
    pub const VIOLATIONS_MAX: usize = 20;
}

/// DESIGN.md §27.4 `TodoBoard`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoBoard {
    pub decide_now: Vec<TodoItem>,
    pub fyi: Vec<TodoItem>,
}

/// DESIGN.md §27.4 `GoalStatus`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct GoalStatus {
    pub goal_id: String,
    pub phase: GoalPhase,
    pub playbook: PlaybookKind,
    pub cards_total: i64,
    pub cards_merged: i64,
    pub held: i64,
}

/// DESIGN.md §27.4 `TodoBrief`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct TodoBrief {
    pub item_id: String,
    pub kind: TodoKind,
    pub urgency: Urgency,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub target: Option<TargetRef>,
}

/// DESIGN.md §27.4 `StatusJson`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StatusJson {
    pub contract_version: String,
    #[serde(serialize_with = "crate::json::finite")]
    pub at: f64,
    pub engine: EngineHealth,
    pub modes: Modes,
    pub counters: Counters,
    pub limits: Vec<LimitRow>,
    pub goals: Vec<GoalStatus>,
    pub todo: Vec<TodoBrief>,
    /// The cards with a `CardRow.stall`, in the order of the snapshot. The key is left out in three
    /// cases: no card has a reason; no engine answers, since the reason is of the moment and not of
    /// the database; or the engine does not send the reasons, as one of another contract version
    /// than this `orch`. So a missing key alone does not say that no card is stuck.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalled: Option<Vec<StalledCard>>,
}
