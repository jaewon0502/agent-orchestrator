//! DESIGN.md §27.3. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.3 `RunMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum RunMode {
    #[serde(rename = "foreground")]
    Foreground,
    #[serde(rename = "unattended")]
    Unattended,
}

impl RunMode {
    pub const ALL: [RunMode; 2] = [RunMode::Foreground, RunMode::Unattended];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            RunMode::Foreground => "foreground",
            RunMode::Unattended => "unattended",
        }
    }
}

/// DESIGN.md §27.3 `ApprovalMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum ApprovalMode {
    #[serde(rename = "review_important")]
    ReviewImportant,
    #[serde(rename = "auto")]
    Auto,
}

impl ApprovalMode {
    pub const ALL: [ApprovalMode; 2] = [ApprovalMode::ReviewImportant, ApprovalMode::Auto];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ApprovalMode::ReviewImportant => "review_important",
            ApprovalMode::Auto => "auto",
        }
    }
}

/// DESIGN.md §27.3 `JudgeDiversity`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum JudgeDiversity {
    #[serde(rename = "cross_vendor")]
    CrossVendor,
    #[serde(rename = "same_vendor_diff_model")]
    SameVendorDiffModel,
    #[serde(rename = "single_model")]
    SingleModel,
    #[serde(rename = "none")]
    None,
}

impl JudgeDiversity {
    pub const ALL: [JudgeDiversity; 4] = [
        JudgeDiversity::CrossVendor,
        JudgeDiversity::SameVendorDiffModel,
        JudgeDiversity::SingleModel,
        JudgeDiversity::None,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            JudgeDiversity::CrossVendor => "cross_vendor",
            JudgeDiversity::SameVendorDiffModel => "same_vendor_diff_model",
            JudgeDiversity::SingleModel => "single_model",
            JudgeDiversity::None => "none",
        }
    }
}

/// DESIGN.md §27.3 `EngineState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum EngineState {
    #[serde(rename = "starting")]
    Starting,
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "paused")]
    Paused,
    #[serde(rename = "stopped")]
    Stopped,
    #[serde(rename = "degraded")]
    Degraded,
    #[serde(rename = "offline")]
    Offline,
}

impl EngineState {
    pub const ALL: [EngineState; 6] = [
        EngineState::Starting,
        EngineState::Running,
        EngineState::Paused,
        EngineState::Stopped,
        EngineState::Degraded,
        EngineState::Offline,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            EngineState::Starting => "starting",
            EngineState::Running => "running",
            EngineState::Paused => "paused",
            EngineState::Stopped => "stopped",
            EngineState::Degraded => "degraded",
            EngineState::Offline => "offline",
        }
    }
}

/// DESIGN.md §27.3 `LeaseState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum LeaseState {
    #[serde(rename = "held")]
    Held,
    #[serde(rename = "released")]
    Released,
    #[serde(rename = "lost")]
    Lost,
    #[serde(rename = "not_used")]
    NotUsed,
}

impl LeaseState {
    pub const ALL: [LeaseState; 4] = [
        LeaseState::Held,
        LeaseState::Released,
        LeaseState::Lost,
        LeaseState::NotUsed,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            LeaseState::Held => "held",
            LeaseState::Released => "released",
            LeaseState::Lost => "lost",
            LeaseState::NotUsed => "not_used",
        }
    }
}

/// DESIGN.md §27.3 `GoalPhase`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum GoalPhase {
    #[serde(rename = "intake")]
    Intake,
    #[serde(rename = "questioning")]
    Questioning,
    #[serde(rename = "blueprint")]
    Blueprint,
    #[serde(rename = "preparing")]
    Preparing,
    #[serde(rename = "prep_failed")]
    PrepFailed,
    #[serde(rename = "planning")]
    Planning,
    #[serde(rename = "launching")]
    Launching,
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "briefing")]
    Briefing,
    #[serde(rename = "landed")]
    Landed,
    #[serde(rename = "done")]
    Done,
    #[serde(rename = "seed_only")]
    SeedOnly,
    #[serde(rename = "cancelled")]
    Cancelled,
}

impl GoalPhase {
    pub const ALL: [GoalPhase; 13] = [
        GoalPhase::Intake,
        GoalPhase::Questioning,
        GoalPhase::Blueprint,
        GoalPhase::Preparing,
        GoalPhase::PrepFailed,
        GoalPhase::Planning,
        GoalPhase::Launching,
        GoalPhase::Running,
        GoalPhase::Briefing,
        GoalPhase::Landed,
        GoalPhase::Done,
        GoalPhase::SeedOnly,
        GoalPhase::Cancelled,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            GoalPhase::Intake => "intake",
            GoalPhase::Questioning => "questioning",
            GoalPhase::Blueprint => "blueprint",
            GoalPhase::Preparing => "preparing",
            GoalPhase::PrepFailed => "prep_failed",
            GoalPhase::Planning => "planning",
            GoalPhase::Launching => "launching",
            GoalPhase::Running => "running",
            GoalPhase::Briefing => "briefing",
            GoalPhase::Landed => "landed",
            GoalPhase::Done => "done",
            GoalPhase::SeedOnly => "seed_only",
            GoalPhase::Cancelled => "cancelled",
        }
    }
}

/// DESIGN.md §27.3 `Milestone`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Milestone {
    #[serde(rename = "M1")]
    M1,
    #[serde(rename = "M2")]
    M2,
    #[serde(rename = "M3")]
    M3,
}

impl Milestone {
    pub const ALL: [Milestone; 3] = [Milestone::M1, Milestone::M2, Milestone::M3];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Milestone::M1 => "M1",
            Milestone::M2 => "M2",
            Milestone::M3 => "M3",
        }
    }
}

/// DESIGN.md §27.3 `Locale`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum Locale {
    #[serde(rename = "ko")]
    Ko,
    #[serde(rename = "en")]
    En,
}

impl Locale {
    pub const ALL: [Locale; 2] = [Locale::Ko, Locale::En];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Locale::Ko => "ko",
            Locale::En => "en",
        }
    }

    /// The system's language as `LANG` names it: Korean for `ko` and `ko_KR.UTF-8`, English for
    /// any other and for none (DESIGN.md §32.2, U3).
    #[must_use]
    pub fn of_system(lang: Option<&str>) -> Self {
        let language = lang.and_then(|l| l.split(['_', '-', '.', '@']).next());
        if language.is_some_and(|l| l.eq_ignore_ascii_case("ko")) {
            Locale::Ko
        } else {
            Locale::En
        }
    }
}

/// DESIGN.md §27.3 `PlaybookKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum PlaybookKind {
    #[serde(rename = "feature")]
    Feature,
    #[serde(rename = "prototype")]
    Prototype,
    #[serde(rename = "bugfix")]
    Bugfix,
    #[serde(rename = "hillclimb")]
    Hillclimb,
    #[serde(rename = "gardening")]
    Gardening,
}

impl PlaybookKind {
    pub const ALL: [PlaybookKind; 5] = [
        PlaybookKind::Feature,
        PlaybookKind::Prototype,
        PlaybookKind::Bugfix,
        PlaybookKind::Hillclimb,
        PlaybookKind::Gardening,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            PlaybookKind::Feature => "feature",
            PlaybookKind::Prototype => "prototype",
            PlaybookKind::Bugfix => "bugfix",
            PlaybookKind::Hillclimb => "hillclimb",
            PlaybookKind::Gardening => "gardening",
        }
    }
}

/// DESIGN.md §27.3 `OneWayKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum OneWayKind {
    #[serde(rename = "db_migration")]
    DbMigration,
    #[serde(rename = "public_api")]
    PublicApi,
    #[serde(rename = "dependency_major")]
    DependencyMajor,
    #[serde(rename = "data_format")]
    DataFormat,
    #[serde(rename = "auth_permission")]
    AuthPermission,
    #[serde(rename = "destructive_data")]
    DestructiveData,
    #[serde(rename = "license")]
    License,
    #[serde(rename = "ci_release")]
    CiRelease,
}

impl OneWayKind {
    pub const ALL: [OneWayKind; 8] = [
        OneWayKind::DbMigration,
        OneWayKind::PublicApi,
        OneWayKind::DependencyMajor,
        OneWayKind::DataFormat,
        OneWayKind::AuthPermission,
        OneWayKind::DestructiveData,
        OneWayKind::License,
        OneWayKind::CiRelease,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            OneWayKind::DbMigration => "db_migration",
            OneWayKind::PublicApi => "public_api",
            OneWayKind::DependencyMajor => "dependency_major",
            OneWayKind::DataFormat => "data_format",
            OneWayKind::AuthPermission => "auth_permission",
            OneWayKind::DestructiveData => "destructive_data",
            OneWayKind::License => "license",
            OneWayKind::CiRelease => "ci_release",
        }
    }
}

/// DESIGN.md §27.3 `OneWayFlag`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OneWayFlag {
    pub kind: OneWayKind,
    pub paths: Vec<String>,
    pub why: MessageRef,
    pub undo: MessageRef,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub judge_note: Option<DisplayText>,
    /// Who approved this change and when. `None`: not known, which a screen must not show as
    /// approved nor as waiting. Added after the contract was fixed (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ConfirmInfo>,
    /// How many more files are in the change than `paths` names. `None` writes no key: `paths`
    /// names every file, or the engine that found the change did not count. Added after the
    /// contract was fixed (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths_left_out: Option<i64>,
}

impl OneWayFlag {
    /// The most `paths`; `paths_left_out` counts the rest.
    pub const PATHS_MAX: usize = 20;
    /// The most flags of one list, the most important first.
    pub const LIST_MAX: usize = 20;
}

/// DESIGN.md §27.3 `Modes`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Modes {
    pub run_mode: RunMode,
    pub judge_diversity: JudgeDiversity,
    pub approval_default: ApprovalMode,
    pub locale: Locale,
    pub onboarding_tier: i64,
    pub human_reserve_pct: i64,
}

/// DESIGN.md §27.3 `StopState`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StopState {
    pub scope: String,
    pub targets: Vec<String>,
    #[serde(serialize_with = "crate::json::finite")]
    pub since: f64,
}

/// DESIGN.md §27.3 `EngineHealth`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EngineHealth {
    pub state: EngineState,
    pub run_id: String,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub started_at: Option<f64>,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub heartbeat_age_s: Option<f64>,
    pub lease: LeaseState,
    pub stops: Vec<StopState>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub paused_reason: Option<String>,
}

/// DESIGN.md §27.3 `Counters`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Counters {
    pub merged_today: i64,
    pub running: i64,
    pub judging: i64,
    pub merge_queue: i64,
    pub held: i64,
    pub waiting_human: i64,
}

/// DESIGN.md §27.3 `QuotaSource`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum QuotaSource {
    #[serde(rename = "probe")]
    Probe,
    #[serde(rename = "passive")]
    Passive,
    #[serde(rename = "ledger")]
    Ledger,
    #[serde(rename = "none")]
    None,
}

impl QuotaSource {
    pub const ALL: [QuotaSource; 4] = [
        QuotaSource::Probe,
        QuotaSource::Passive,
        QuotaSource::Ledger,
        QuotaSource::None,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            QuotaSource::Probe => "probe",
            QuotaSource::Passive => "passive",
            QuotaSource::Ledger => "ledger",
            QuotaSource::None => "none",
        }
    }
}

/// DESIGN.md §27.3 `QuotaKnowledge`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum QuotaKnowledge {
    #[serde(rename = "exact")]
    Exact,
    #[serde(rename = "lower_bound")]
    LowerBound,
    #[serde(rename = "unknown")]
    Unknown,
}

impl QuotaKnowledge {
    pub const ALL: [QuotaKnowledge; 3] = [
        QuotaKnowledge::Exact,
        QuotaKnowledge::LowerBound,
        QuotaKnowledge::Unknown,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            QuotaKnowledge::Exact => "exact",
            QuotaKnowledge::LowerBound => "lower_bound",
            QuotaKnowledge::Unknown => "unknown",
        }
    }
}

/// DESIGN.md §27.3 `LimitObservation`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitObservation {
    pub account: String,
    pub window: String,
    #[serde(serialize_with = "crate::json::finite")]
    pub used_frac: f64,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub resets_at: Option<f64>,
    #[serde(serialize_with = "crate::json::finite")]
    pub observed_at: f64,
    pub source: QuotaSource,
}

/// DESIGN.md §27.3 `LimitRow`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct LimitRow {
    pub account: String,
    pub vendor: String,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub used_pct: Option<f64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub window: Option<String>,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub resets_at: Option<f64>,
    pub source: QuotaSource,
    pub knowledge: QuotaKnowledge,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub observed_at: Option<f64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub concurrency_cap: Option<i64>,
}

/// DESIGN.md §27.3 `MilestoneRow`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MilestoneRow {
    pub milestone: Milestone,
    pub total: i64,
    pub merged: i64,
    pub running: i64,
    pub held: i64,
}

/// DESIGN.md §27.3 `GoalRow`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalRow {
    pub goal_id: String,
    pub repo_id: String,
    pub title: DisplayText,
    pub phase: GoalPhase,
    pub approval_mode: ApprovalMode,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub metric_scoring: Option<MetricScoring>,
    pub landing_target: LandingTarget,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub form: Option<ArtifactForm>,
    pub playbook: PlaybookKind,
    pub verify_share: VerifyShare,
    pub milestones: Vec<MilestoneRow>,
    pub cards_total: i64,
    pub cards_merged: i64,
    #[serde(serialize_with = "crate::json::finite")]
    pub started_at: f64,
    #[serde(serialize_with = "crate::json::finite")]
    pub updated_at: f64,
    pub interrupted: bool,
    pub preview_ready: bool,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub briefing_id: Option<String>,
    /// How long the rest of the goal takes. Added after the contract was fixed, as the two
    /// fields below are (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta: Option<EtaEstimate>,
    /// What the engine does for the goal itself and not for one card, such as collecting the
    /// proofs of a milestone: a `stage.*` line without text arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<MessageRef>,
    /// The person accepted that one model writes and judges this goal
    /// (`goal_accept_single_judge`): who and when. It then lands on a branch at most (§23.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_judge: Option<ConfirmInfo>,
    /// How the goal began. `None`: not recorded, as for every goal older than the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<GoalOrigin>,
}

/// DESIGN.md §27.3 `GoalOrigin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum GoalOrigin {
    /// A sentence on screen 0 (`phase0_start`).
    #[serde(rename = "sentence")]
    Sentence,
    /// One card the person wrote (`card_start`): there were no questions, design or plan.
    #[serde(rename = "single_card")]
    SingleCard,
}

impl GoalOrigin {
    pub const ALL: [GoalOrigin; 2] = [GoalOrigin::Sentence, GoalOrigin::SingleCard];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            GoalOrigin::Sentence => "sentence",
            GoalOrigin::SingleCard => "single_card",
        }
    }
}

/// DESIGN.md §27.3 `ActivityVerb`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ActivityVerb {
    #[serde(rename = "reading")]
    Reading,
    #[serde(rename = "editing")]
    Editing,
    #[serde(rename = "testing")]
    Testing,
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "thinking")]
    Thinking,
    #[serde(rename = "waiting_limit")]
    WaitingLimit,
    #[serde(rename = "retrying")]
    Retrying,
    #[serde(rename = "compacting")]
    Compacting,
    #[serde(rename = "idle")]
    Idle,
    #[serde(rename = "checking")]
    Checking,
    #[serde(rename = "judging")]
    Judging,
    #[serde(rename = "merging")]
    Merging,
    #[serde(rename = "waiting_env")]
    WaitingEnv,
    #[serde(rename = "proving")]
    Proving,
    #[serde(rename = "premise_review")]
    PremiseReview,
}

impl ActivityVerb {
    pub const ALL: [ActivityVerb; 15] = [
        ActivityVerb::Reading,
        ActivityVerb::Editing,
        ActivityVerb::Testing,
        ActivityVerb::Running,
        ActivityVerb::Thinking,
        ActivityVerb::WaitingLimit,
        ActivityVerb::Retrying,
        ActivityVerb::Compacting,
        ActivityVerb::Idle,
        ActivityVerb::Checking,
        ActivityVerb::Judging,
        ActivityVerb::Merging,
        ActivityVerb::WaitingEnv,
        ActivityVerb::Proving,
        ActivityVerb::PremiseReview,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ActivityVerb::Reading => "reading",
            ActivityVerb::Editing => "editing",
            ActivityVerb::Testing => "testing",
            ActivityVerb::Running => "running",
            ActivityVerb::Thinking => "thinking",
            ActivityVerb::WaitingLimit => "waiting_limit",
            ActivityVerb::Retrying => "retrying",
            ActivityVerb::Compacting => "compacting",
            ActivityVerb::Idle => "idle",
            ActivityVerb::Checking => "checking",
            ActivityVerb::Judging => "judging",
            ActivityVerb::Merging => "merging",
            ActivityVerb::WaitingEnv => "waiting_env",
            ActivityVerb::Proving => "proving",
            ActivityVerb::PremiseReview => "premise_review",
        }
    }
}

/// DESIGN.md §27.3 `ActivityLine`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityLine {
    #[serde(serialize_with = "crate::json::finite")]
    pub at: f64,
    pub verb: ActivityVerb,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub object: Option<DisplayText>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub stage: Option<MessageRef>,
    pub idle_s: u64,
    pub tool_calls: i64,
}

/// DESIGN.md §27.3 `HoldBrief`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldBrief {
    pub hold_kind: HoldKind,
    pub strikes: i64,
    #[serde(serialize_with = "crate::json::finite")]
    pub since: f64,
}

/// DESIGN.md §27.3 `CardRow`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardRow {
    pub card_id: String,
    pub goal_id: String,
    pub lineage_id: String,
    pub lineage_name: DisplayText,
    pub title: DisplayText,
    pub kind: CardKind,
    pub playbook: PlaybookKind,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub milestone: Option<Milestone>,
    pub state: CardState,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub activity: Option<ActivityLine>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub attempt_id: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub attempt_mode: Option<AttemptMode>,
    #[serde(default)]
    pub arena_peer: Option<String>,
    #[serde(default)]
    pub one_way: Vec<OneWayKind>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub route: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub model: Option<ModelInfo>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub place: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub elapsed_s: Option<u64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub hold: Option<HoldBrief>,
    /// Why the card is held, as the engine stored it: secrets masked, at most
    /// [`CardRow::HOLD_REASON_MAX_CHARS`]. It may quote a worker or a test, so `origin = worker`.
    /// `None` writes no key (§27.1), here and in the next two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_reason: Option<DisplayText>,
    /// The time before which the engine does not try the card again: its stored back-off, or for a
    /// card in judging the earliest end of a judge's exclusion. `stall.reason = retry_at` always
    /// comes with it. The engine sends a stored 0 or a time already past as `None`.
    #[serde(serialize_with = "crate::json::finite_opt")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<f64>,
    /// Why the card does not move; `None` while a worker is on it or its turn is next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall: Option<StallReason>,
    /// How long the rest of the card takes. Added after the contract was fixed, as the two
    /// fields below are (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta: Option<EtaEstimate>,
    /// The size the change really has, when it is above the planned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_raised: Option<SizeRaise>,
    /// How far the question of `hold_ask_ai` is; `FailureDiagnosis.cause_ask` has the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause_ask: Option<CauseAskState>,
}

/// DESIGN.md §27.3 `CardSize` (§8.3), smallest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CardSize {
    #[serde(rename = "trivial")]
    Trivial,
    #[serde(rename = "small")]
    Small,
    #[serde(rename = "standard")]
    Standard,
    #[serde(rename = "large")]
    Large,
}

impl CardSize {
    pub const ALL: [CardSize; 4] = [
        CardSize::Trivial,
        CardSize::Small,
        CardSize::Standard,
        CardSize::Large,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            CardSize::Trivial => "trivial",
            CardSize::Small => "small",
            CardSize::Standard => "standard",
            CardSize::Large => "large",
        }
    }
}

/// DESIGN.md §27.3 `SizeRaise`: the real change is larger than the plan said, so the card is
/// checked and judged as the larger size.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SizeRaise {
    pub from: CardSize,
    pub to: CardSize,
    /// `size.*` lines, at least one and each key once.
    pub reasons: Vec<MessageRef>,
}

impl CardRow {
    /// The longest `hold_reason`, in characters.
    pub const HOLD_REASON_MAX_CHARS: usize = 300;
}

/// DESIGN.md §27.3 `PlaceRow`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaceRow {
    pub place: String,
    pub kind: String,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub free_gib: Option<f64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub pressure: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub blocked_reason: Option<MessageRef>,
    /// Free disk where the place keeps its work, as `free_gib` is free memory. `None`: not
    /// measured. Added after the contract was fixed (§27.1).
    #[serde(serialize_with = "crate::json::finite_opt")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_disk_gib: Option<f64>,
}

/// DESIGN.md §27.3 `ModelConfidence`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ModelConfidence {
    #[serde(rename = "requested")]
    Requested,
    #[serde(rename = "cli_reported")]
    CliReported,
    #[serde(rename = "served_confirmed")]
    ServedConfirmed,
    #[serde(rename = "unknown")]
    Unknown,
}

impl ModelConfidence {
    pub const ALL: [ModelConfidence; 4] = [
        ModelConfidence::Requested,
        ModelConfidence::CliReported,
        ModelConfidence::ServedConfirmed,
        ModelConfidence::Unknown,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ModelConfidence::Requested => "requested",
            ModelConfidence::CliReported => "cli_reported",
            ModelConfidence::ServedConfirmed => "served_confirmed",
            ModelConfidence::Unknown => "unknown",
        }
    }
}

/// DESIGN.md §27.3 `ModelInfo`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelInfo {
    pub harness: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub cli_version: Option<String>,
    pub vendor: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub alias: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub requested: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub reported: Option<String>,
    pub served: Vec<String>,
    pub confidence: ModelConfidence,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub effort: Option<String>,
    pub mismatch: bool,
}

/// DESIGN.md §27.3 `RouteSkip`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteSkip {
    pub offering_id: String,
    pub reason: MessageRef,
}

/// DESIGN.md §27.3 `RoleRouteView`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleRouteView {
    pub role: String,
    pub order: Vec<String>,
    pub active: Vec<String>,
    pub models: Vec<ModelInfo>,
    pub skipped: Vec<RouteSkip>,
    pub running_attempts: i64,
}

/// DESIGN.md §27.3 `CommanderState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CommanderState {
    #[serde(rename = "not_yet")]
    NotYet,
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "starting")]
    Starting,
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "replacing")]
    Replacing,
    #[serde(rename = "unavailable")]
    Unavailable,
}

impl CommanderState {
    pub const ALL: [CommanderState; 6] = [
        CommanderState::NotYet,
        CommanderState::Off,
        CommanderState::Starting,
        CommanderState::Running,
        CommanderState::Replacing,
        CommanderState::Unavailable,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            CommanderState::NotYet => "not_yet",
            CommanderState::Off => "off",
            CommanderState::Starting => "starting",
            CommanderState::Running => "running",
            CommanderState::Replacing => "replacing",
            CommanderState::Unavailable => "unavailable",
        }
    }
}

/// DESIGN.md §27.3 `CommanderView`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommanderView {
    pub state: CommanderState,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub generation: Option<i64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub route: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub model: Option<ModelInfo>,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub context_pct: Option<f64>,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub last_turn_at: Option<f64>,
    pub actions_pending: i64,
}

/// DESIGN.md §27.3 `ModelCount`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCount {
    pub label: String,
    pub vendor: String,
    pub running: i64,
}

/// DESIGN.md §27.3 `VerifyShare`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyShare {
    #[serde(serialize_with = "crate::json::finite")]
    pub target: f64,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub actual: Option<f64>,
}

/// DESIGN.md §27.3 `OrchestrationView`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrchestrationView {
    pub engine_version: String,
    pub run_mode: RunMode,
    pub commander: CommanderView,
    pub roles: Vec<RoleRouteView>,
    pub workers_by_model: Vec<ModelCount>,
    pub verify_share: VerifyShare,
    /// How many workers the checks, the judging and the merges keep up with (§12): the cards that
    /// pass all three in the time of an attempt.
    /// `None`: too little history. Added after the contract was fixed (§27.1).
    #[serde(serialize_with = "crate::json::finite_opt")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_width: Option<f64>,
}

/// DESIGN.md §27.3 `RecoveryBanner`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryBanner {
    pub goal_ids: Vec<String>,
    pub cards_left: i64,
    pub cause: String,
}

/// DESIGN.md §27.3 `Banner`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Banner {
    pub banner_id: String,
    pub kind: String,
    pub message: MessageRef,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub expires_at: Option<f64>,
}

/// DESIGN.md §27.3 `Snapshot`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub contract_version: String,
    pub run_id: String,
    pub seq: i64,
    #[serde(serialize_with = "crate::json::finite")]
    pub at: f64,
    pub modes: Modes,
    pub engine: EngineHealth,
    pub orchestration: OrchestrationView,
    pub counters: Counters,
    pub limits: Vec<LimitRow>,
    pub places: Vec<PlaceRow>,
    pub goals: Vec<GoalRow>,
    pub cards: Vec<CardRow>,
    pub todo: TodoBoard,
    pub phase0: Vec<Phase0Session>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub recovery: Option<RecoveryBanner>,
    pub banners: Vec<Banner>,
    pub unread_briefings: i64,
}
