//! DESIGN.md §27.7. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.7 `QuestionTopic`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum QuestionTopic {
    #[serde(rename = "direction")]
    Direction,
    #[serde(rename = "constraint")]
    Constraint,
    #[serde(rename = "success_criteria")]
    SuccessCriteria,
    #[serde(rename = "scope")]
    Scope,
    #[serde(rename = "data")]
    Data,
    #[serde(rename = "deadline")]
    Deadline,
    #[serde(rename = "other")]
    Other,
}

impl QuestionTopic {
    pub const ALL: [QuestionTopic; 7] = [
        QuestionTopic::Direction,
        QuestionTopic::Constraint,
        QuestionTopic::SuccessCriteria,
        QuestionTopic::Scope,
        QuestionTopic::Data,
        QuestionTopic::Deadline,
        QuestionTopic::Other,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            QuestionTopic::Direction => "direction",
            QuestionTopic::Constraint => "constraint",
            QuestionTopic::SuccessCriteria => "success_criteria",
            QuestionTopic::Scope => "scope",
            QuestionTopic::Data => "data",
            QuestionTopic::Deadline => "deadline",
            QuestionTopic::Other => "other",
        }
    }
}

/// DESIGN.md §27.7 `QuestionOption`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionOption {
    pub n: i64,
    pub text: DisplayText,
    pub recommended: bool,
}

/// DESIGN.md §27.7 `AnswerChoice`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum AnswerChoice {
    #[serde(rename = "1")]
    Opt1,
    #[serde(rename = "2")]
    Opt2,
    #[serde(rename = "3")]
    Opt3,
    #[serde(rename = "free")]
    Free,
    #[serde(rename = "ai_decide")]
    AiDecide,
}

impl AnswerChoice {
    pub const ALL: [AnswerChoice; 5] = [
        AnswerChoice::Opt1,
        AnswerChoice::Opt2,
        AnswerChoice::Opt3,
        AnswerChoice::Free,
        AnswerChoice::AiDecide,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            AnswerChoice::Opt1 => "1",
            AnswerChoice::Opt2 => "2",
            AnswerChoice::Opt3 => "3",
            AnswerChoice::Free => "free",
            AnswerChoice::AiDecide => "ai_decide",
        }
    }
}

/// DESIGN.md §27.7 `Answer`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub choice: AnswerChoice,
    #[serde(default)]
    pub free_text: Option<DisplayText>,
}

/// DESIGN.md §27.7 `Question`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub question_id: String,
    pub topic: QuestionTopic,
    pub prompt: DisplayText,
    pub options: Vec<QuestionOption>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub answer: Option<Answer>,
}

/// DESIGN.md §27.7 `FolderKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum FolderKind {
    #[serde(rename = "empty")]
    Empty,
    #[serde(rename = "git")]
    Git,
    #[serde(rename = "plain")]
    Plain,
    #[serde(rename = "refused")]
    Refused,
}

impl FolderKind {
    pub const ALL: [FolderKind; 4] = [
        FolderKind::Empty,
        FolderKind::Git,
        FolderKind::Plain,
        FolderKind::Refused,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            FolderKind::Empty => "empty",
            FolderKind::Git => "git",
            FolderKind::Plain => "plain",
            FolderKind::Refused => "refused",
        }
    }
}

/// DESIGN.md §27.7 `FolderInfo`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderInfo {
    pub path_display: String,
    pub kind: FolderKind,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub default_branch: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub dirty_files: Option<i64>,
    pub manifests: Vec<String>,
    pub languages: Vec<String>,
}

/// DESIGN.md §27.7 `AttachmentRef`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentRef {
    pub name: String,
    pub bytes: i64,
    pub sha256: String,
}

/// DESIGN.md §27.7 `ArtifactForm`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ArtifactForm {
    #[serde(rename = "web_app")]
    WebApp,
    #[serde(rename = "cli")]
    Cli,
    #[serde(rename = "bot")]
    Bot,
    #[serde(rename = "library")]
    Library,
    #[serde(rename = "ml_pipeline")]
    MlPipeline,
    #[serde(rename = "data_analysis")]
    DataAnalysis,
    #[serde(rename = "game")]
    Game,
    #[serde(rename = "other")]
    Other,
}

impl ArtifactForm {
    pub const ALL: [ArtifactForm; 8] = [
        ArtifactForm::WebApp,
        ArtifactForm::Cli,
        ArtifactForm::Bot,
        ArtifactForm::Library,
        ArtifactForm::MlPipeline,
        ArtifactForm::DataAnalysis,
        ArtifactForm::Game,
        ArtifactForm::Other,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ArtifactForm::WebApp => "web_app",
            ArtifactForm::Cli => "cli",
            ArtifactForm::Bot => "bot",
            ArtifactForm::Library => "library",
            ArtifactForm::MlPipeline => "ml_pipeline",
            ArtifactForm::DataAnalysis => "data_analysis",
            ArtifactForm::Game => "game",
            ArtifactForm::Other => "other",
        }
    }
}

/// DESIGN.md §27.7 `FreeSection`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreeSection {
    pub title: DisplayText,
    pub body: DisplayText,
}

/// DESIGN.md §27.7 `FreeDesign`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreeDesign {
    pub headline: DisplayText,
    pub sections: Vec<FreeSection>,
}

/// DESIGN.md §27.7 `SkeletonKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SkeletonKind {
    #[serde(rename = "dir")]
    Dir,
    #[serde(rename = "file")]
    File,
    #[serde(rename = "stub")]
    Stub,
}

impl SkeletonKind {
    pub const ALL: [SkeletonKind; 3] = [SkeletonKind::Dir, SkeletonKind::File, SkeletonKind::Stub];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            SkeletonKind::Dir => "dir",
            SkeletonKind::File => "file",
            SkeletonKind::Stub => "stub",
        }
    }
}

/// DESIGN.md §27.7 `SkeletonEntry`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkeletonEntry {
    pub path: String,
    pub kind: SkeletonKind,
    pub purpose: DisplayText,
    #[serde(default)]
    pub layer: Option<String>,
}

/// DESIGN.md §27.7 `LandingTarget`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LandingTarget {
    #[serde(rename = "branch")]
    Branch,
    #[serde(rename = "draft_pr")]
    DraftPr,
    #[serde(rename = "main")]
    Main,
}

impl LandingTarget {
    pub const ALL: [LandingTarget; 3] = [
        LandingTarget::Branch,
        LandingTarget::DraftPr,
        LandingTarget::Main,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            LandingTarget::Branch => "branch",
            LandingTarget::DraftPr => "draft_pr",
            LandingTarget::Main => "main",
        }
    }
}

/// DESIGN.md §27.7 `LandingPlan`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LandingPlan {
    pub target: LandingTarget,
    pub branch: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub remote: Option<String>,
    pub auto_apply: bool,
    pub available: Vec<LandingTarget>,
    /// Whether anyone can read `remote`: a Draft PR to it then needs the person's approval.
    /// `None`: no remote, or nobody could tell. Part of `Blueprint.hash` like the fields above.
    /// Added after the contract was fixed (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_public: Option<bool>,
}

/// DESIGN.md §27.7 `LimitPreset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LimitPreset {
    #[serde(rename = "reserve_20")]
    Reserve20,
    #[serde(rename = "reserve_10")]
    Reserve10,
    #[serde(rename = "reserve_0")]
    Reserve0,
}

impl LimitPreset {
    pub const ALL: [LimitPreset; 3] = [
        LimitPreset::Reserve20,
        LimitPreset::Reserve10,
        LimitPreset::Reserve0,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            LimitPreset::Reserve20 => "reserve_20",
            LimitPreset::Reserve10 => "reserve_10",
            LimitPreset::Reserve0 => "reserve_0",
        }
    }
}

/// DESIGN.md §27.7 `LimitPlan`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitPlan {
    pub preset: LimitPreset,
    pub human_reserve_pct: i64,
    pub allow_api_fallback: bool,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub time_box_min: Option<i64>,
}

/// DESIGN.md §27.7 `WorkZone`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkZone {
    pub zone_id: String,
    pub name: DisplayText,
    pub owns_paths: Vec<String>,
}

/// DESIGN.md §27.7 `MilestoneRole`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum MilestoneRole {
    #[serde(rename = "demo")]
    Demo,
    #[serde(rename = "extend")]
    Extend,
    #[serde(rename = "repro")]
    Repro,
    #[serde(rename = "root_fix")]
    RootFix,
    #[serde(rename = "baseline")]
    Baseline,
    #[serde(rename = "experiment")]
    Experiment,
    #[serde(rename = "confirm")]
    Confirm,
    #[serde(rename = "lock")]
    Lock,
    #[serde(rename = "cleanup")]
    Cleanup,
    #[serde(rename = "accept_sweep")]
    AcceptSweep,
}

impl MilestoneRole {
    pub const ALL: [MilestoneRole; 10] = [
        MilestoneRole::Demo,
        MilestoneRole::Extend,
        MilestoneRole::Repro,
        MilestoneRole::RootFix,
        MilestoneRole::Baseline,
        MilestoneRole::Experiment,
        MilestoneRole::Confirm,
        MilestoneRole::Lock,
        MilestoneRole::Cleanup,
        MilestoneRole::AcceptSweep,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            MilestoneRole::Demo => "demo",
            MilestoneRole::Extend => "extend",
            MilestoneRole::Repro => "repro",
            MilestoneRole::RootFix => "root_fix",
            MilestoneRole::Baseline => "baseline",
            MilestoneRole::Experiment => "experiment",
            MilestoneRole::Confirm => "confirm",
            MilestoneRole::Lock => "lock",
            MilestoneRole::Cleanup => "cleanup",
            MilestoneRole::AcceptSweep => "accept_sweep",
        }
    }
}

/// DESIGN.md §27.7 `HillclimbStop`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HillclimbStop {
    pub metric_check: String,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub target: Option<f64>,
    pub min_experiments: i64,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub max_experiments: Option<i64>,
}

/// DESIGN.md §27.7 `MilestonePlan`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MilestonePlan {
    pub milestone: Milestone,
    pub role: MilestoneRole,
    pub goal: DisplayText,
    pub done_when: Vec<String>,
    #[serde(default)]
    pub proofs: Vec<String>,
    #[serde(default)]
    pub hillclimb: Option<HillclimbStop>,
}

/// DESIGN.md §27.7 `WorkPlan`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkPlan {
    pub zones: Vec<WorkZone>,
    pub milestones: Vec<MilestonePlan>,
    pub landing: LandingPlan,
    pub limits: LimitPlan,
}

/// DESIGN.md §27.7 `CommonContracts`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommonContracts {
    pub verification: VerificationSpec,
    pub environment: EnvConfig,
    pub work: WorkPlan,
}

impl CommonContracts {
    /// Whether a check or a package is in a folder other than the top. A screen that does not
    /// show folders is not sent such a design and may not confirm or start it (§27.1).
    #[must_use]
    pub fn in_folders(&self) -> bool {
        let mut checks = self.verification.checks.iter();
        checks.any(|c| matches!(c, Check::JUnitCheck(c) if c.cwd != TOP_FOLDER))
            || self
                .environment
                .packages
                .iter()
                .any(|p| p.cwd != TOP_FOLDER)
    }
}

/// DESIGN.md §27.7 `ArenaSpec`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArenaSpec {
    pub question: DisplayText,
    pub options: (DisplayText, DisplayText),
    pub criteria: Vec<DisplayText>,
}

/// DESIGN.md §27.7 `GuardrailKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum GuardrailKind {
    #[serde(rename = "lint")]
    Lint,
    #[serde(rename = "typecheck")]
    Typecheck,
    #[serde(rename = "import_boundary")]
    ImportBoundary,
    #[serde(rename = "unused")]
    Unused,
}

impl GuardrailKind {
    pub const ALL: [GuardrailKind; 4] = [
        GuardrailKind::Lint,
        GuardrailKind::Typecheck,
        GuardrailKind::ImportBoundary,
        GuardrailKind::Unused,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            GuardrailKind::Lint => "lint",
            GuardrailKind::Typecheck => "typecheck",
            GuardrailKind::ImportBoundary => "import_boundary",
            GuardrailKind::Unused => "unused",
        }
    }
}

/// DESIGN.md §27.7 `GuardrailSpec`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardrailSpec {
    pub rule_id: String,
    pub kind: GuardrailKind,
    pub tool: String,
    pub enabled: bool,
    pub origin: String,
    pub config_paths: Vec<String>,
    #[serde(default)]
    pub warn_until: Option<Milestone>,
}

/// DESIGN.md §27.7 `StateEdge`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateEdge {
    pub src: String,
    pub dst: String,
    #[serde(default)]
    pub required: bool,
}

/// DESIGN.md §27.7 `Violation`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Violation {
    pub field_path: String,
    pub code: String,
    pub message: MessageRef,
    /// What the rule found, as names and paths of the checked file: which cards share which
    /// path, which file is missing. At most `REASON_MAX_CHARS`. The file can be a model's, so a
    /// screen shows it as text and acts on `code`. Added after the contract was fixed (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<DisplayText>,
}

impl Violation {
    pub const REASON_MAX_CHARS: usize = 300;
}

/// DESIGN.md §27.7 `ConfirmInfo`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmInfo {
    #[serde(serialize_with = "crate::json::finite")]
    pub at: f64,
    pub by: String,
}

/// DESIGN.md §27.7 `Requirement`: one behaviour the person confirmed with the blueprint, which a
/// test card has to cover and the briefing answers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    /// `R1`, `R2`, ... in the order shown; a new version of the blueprint keeps the id of a
    /// requirement it keeps.
    pub id: String,
    /// The situation. `None`: always.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub when: Option<DisplayText>,
    pub expect: DisplayText,
}

impl Requirement {
    /// The most characters of `when` and of `expect`.
    pub const TEXT_MAX_CHARS: usize = 300;
}

/// DESIGN.md §27.7 `Blueprint`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blueprint {
    pub goal_id: String,
    pub version: i64,
    pub hash: String,
    pub form: ArtifactForm,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub form_label: Option<DisplayText>,
    pub summary: FreeDesign,
    pub contracts: CommonContracts,
    pub skeleton: Vec<SkeletonEntry>,
    pub approval_mode: ApprovalMode,
    pub playbook: PlaybookKind,
    pub playbook_reason: MessageRef,
    pub playbook_auto: bool,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub arena: Option<ArenaSpec>,
    pub guardrails: Vec<GuardrailSpec>,
    pub layers: Vec<String>,
    pub states: Vec<String>,
    pub transitions: Vec<StateEdge>,
    pub origin: TextOrigin,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub made_by: Option<ModelInfo>,
    #[serde(serialize_with = "crate::json::finite")]
    pub created_at: f64,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub confirmed: Option<ConfirmInfo>,
    pub violations: Vec<Violation>,
    /// §27.14 (U12): where each value came from (`human`, `ai_decided`, `ai_auto`), keyed by field
    /// path such as `contracts.work.landing.target`; screen 1 counts "AI decided n" from this.
    #[serde(deserialize_with = "crate::json::strict_map")]
    pub field_origins: BTreeMap<String, FieldOrigin>,
    /// §27.14 (U13, U16): the provisional estimate shown on screen 1.
    pub eta: EtaEstimate,
    /// §27.14 (U35, U42): names of the personal skills the engine chose (screen 1 ②).
    pub applied_skills: Vec<String>,
    /// The behaviours the goal has to show, at most `REQUIREMENTS_MAX`. Part of `hash` when there
    /// are any. Added after the contract was fixed (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirements: Option<Vec<Requirement>>,
    /// The finished goal this one continues (`goal_followup`). Not part of `hash`: it changes
    /// nothing that is built. Added after the contract was fixed (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follows_goal: Option<String>,
    /// The hard-to-undo choices the engine found in this design, at most `OneWayFlag::LIST_MAX`.
    /// `None`: not checked. Empty: checked, and there are none. Not part of `hash`: it says
    /// something about the design and its approval, and changes nothing that is built. Added
    /// after the contract was fixed (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_way: Option<Vec<OneWayFlag>>,
}

impl Blueprint {
    pub const REQUIREMENTS_MAX: usize = 12;
}

/// DESIGN.md §27.7 `PrepareStep`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PrepareStep {
    #[serde(rename = "canonical")]
    Canonical,
    #[serde(rename = "seed_tree")]
    SeedTree,
    #[serde(rename = "environment")]
    Environment,
    #[serde(rename = "baseline")]
    Baseline,
    #[serde(rename = "seed_commit")]
    SeedCommit,
    #[serde(rename = "folder_land")]
    FolderLand,
}

impl PrepareStep {
    pub const ALL: [PrepareStep; 6] = [
        PrepareStep::Canonical,
        PrepareStep::SeedTree,
        PrepareStep::Environment,
        PrepareStep::Baseline,
        PrepareStep::SeedCommit,
        PrepareStep::FolderLand,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            PrepareStep::Canonical => "canonical",
            PrepareStep::SeedTree => "seed_tree",
            PrepareStep::Environment => "environment",
            PrepareStep::Baseline => "baseline",
            PrepareStep::SeedCommit => "seed_commit",
            PrepareStep::FolderLand => "folder_land",
        }
    }
}

/// DESIGN.md §27.7 `StepStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum StepStatus {
    #[serde(rename = "pending")]
    Pending,
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "ok")]
    Ok,
    #[serde(rename = "failed")]
    Failed,
    #[serde(rename = "skipped")]
    Skipped,
}

impl StepStatus {
    pub const ALL: [StepStatus; 5] = [
        StepStatus::Pending,
        StepStatus::Running,
        StepStatus::Ok,
        StepStatus::Failed,
        StepStatus::Skipped,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            StepStatus::Pending => "pending",
            StepStatus::Running => "running",
            StepStatus::Ok => "ok",
            StepStatus::Failed => "failed",
            StepStatus::Skipped => "skipped",
        }
    }
}

/// DESIGN.md §27.7 `LeftOutReason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LeftOutReason {
    /// The person took it out of the design, until they put it back.
    #[serde(rename = "person")]
    Person,
    /// The tool or the lockfile is missing. Looked at again by each preparation, as `collect` is.
    #[serde(rename = "tool")]
    Tool,
    /// Its tests cannot be collected.
    #[serde(rename = "collect")]
    Collect,
}

impl LeftOutReason {
    pub const ALL: [LeftOutReason; 3] = [
        LeftOutReason::Person,
        LeftOutReason::Tool,
        LeftOutReason::Collect,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            LeftOutReason::Person => "person",
            LeftOutReason::Tool => "tool",
            LeftOutReason::Collect => "collect",
        }
    }
}

/// DESIGN.md §27.7 `SuiteLeftOut`: a full test of the repository that does not run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuiteLeftOut {
    /// `JUnitCheck.check_id`. A screen shows `runner` and `cwd` and never takes the id apart.
    pub check_id: String,
    pub runner: String,
    /// As `JUnitCheck.cwd`, but the top is written too.
    #[serde(
        serialize_with = "crate::json::folder",
        deserialize_with = "crate::json::folder_from"
    )]
    pub cwd: String,
    pub reason: LeftOutReason,
    /// A `prepare.detail.suite_*` line. `None` for `person`.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub detail: Option<MessageRef>,
    /// When the engine last saw that it cannot run; for `person`, when they took it out.
    #[serde(serialize_with = "crate::json::finite")]
    pub checked_at: f64,
}

/// DESIGN.md §27.7 `PrepareProgress`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareProgress {
    pub steps: Vec<(PrepareStep, StepStatus)>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub failed_detail: Option<MessageRef>,
    pub log_tail: Vec<DisplayText>,
    /// Why the last skipped step was skipped, as `failed_detail` says it of a failed one. Added
    /// after the contract was fixed (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_detail: Option<MessageRef>,
    /// Every full test that does not run, each with its own reason. `None`: not known, which is
    /// not the empty list. Added after the contract was fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suites_left_out: Option<Vec<SuiteLeftOut>>,
}

/// DESIGN.md §27.7 `FailureMenu`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureMenu {
    pub menu: String,
    pub actions: Vec<ActionSpec>,
}

/// DESIGN.md §27.7 `PlanCard`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanCard {
    #[serde(deserialize_with = "crate::json::nullable")]
    pub card_id: Option<String>,
    pub slug: String,
    pub title: DisplayText,
    pub kind: CardKind,
    pub milestone: Milestone,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub zone_id: Option<String>,
    pub depends_on: Vec<String>,
    pub playbook: PlaybookKind,
    #[serde(default)]
    pub arena: bool,
    /// The requirements (`Requirement.id`) this card covers. Added after the contract was fixed,
    /// as the four fields below are (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<Difficulty>,
    /// The route the card will take (offering id): what the engine chose, or the person with
    /// `card_set_model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// The model of `route`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelInfo>,
    /// Names of the personal skills the card will be given, as in `Blueprint.applied_skills`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    /// What the intake noticed about an accepted card and the person may want to change:
    /// `plan.note.*` lines, at most `NOTES_MAX`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<Vec<MessageRef>>,
}

impl PlanCard {
    pub const NOTES_MAX: usize = 7;
}

/// DESIGN.md §27.7 `PlanPreview`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanPreview {
    pub cards: Vec<PlanCard>,
    pub review_rounds: i64,
    pub violations: Vec<Violation>,
    /// §27.14 (U19): the plan header's "first demo (M1) in", recomputed once the cards are known.
    pub m1_eta: EtaEstimate,
    /// §27.14 (U19): "everything done in".
    pub total_eta: EtaEstimate,
    /// §27.14 (U20, U44): the plan's limit verdict; only `may_spill_api` pauses the countdown.
    pub limit_safety: LimitSafety,
    /// The hard-to-undo changes the engine found in the cards, as `Blueprint.one_way`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_way: Option<Vec<OneWayFlag>>,
}

/// DESIGN.md §27.7 `PlaybookGuess`: the first guess from the person's own words, and what the
/// call for the questions chose once it answered. Shown on screen 0 before there is a blueprint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaybookGuess {
    pub playbook: PlaybookKind,
    /// A `playbook.signal.*` line, as `Blueprint.playbook_reason`.
    pub reason: MessageRef,
}

/// DESIGN.md §27.7 `PlanningWait`: no route can make the questions, the blueprint or the plan
/// now, so the goal waits in its phase.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanningWait {
    /// Every route of the planning role with the reason it is passed over. Empty: none is set up.
    pub skipped: Vec<RouteSkip>,
    /// When the first used-up limit resets, if one of them only waits for that.
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub retry_at: Option<f64>,
}

/// DESIGN.md §27.7 `StageRun`: the step before the work that runs now. Which one it is, `phase`
/// and `prepare.steps` say.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageRun {
    #[serde(serialize_with = "crate::json::finite")]
    pub started_at: f64,
    /// How long this step takes. `None`: there is nothing yet to estimate it from.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub eta: Option<EtaEstimate>,
}

/// DESIGN.md §27.7 `Phase0Session`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Phase0Session {
    pub goal_id: String,
    pub phase: GoalPhase,
    pub input_text: DisplayText,
    pub attachments: Vec<AttachmentRef>,
    pub folder: FolderInfo,
    pub approval_mode: ApprovalMode,
    pub questions: Vec<Question>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub blueprint: Option<Blueprint>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub prepare: Option<PrepareProgress>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub plan: Option<PlanPreview>,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub countdown_deadline: Option<f64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub failure: Option<FailureMenu>,
    /// Until there is a blueprint, which has its own `playbook`. Added after the contract was
    /// fixed, as `waiting` is (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playbook_guess: Option<PlaybookGuess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<PlanningWait>,
    /// The step the engine works on now: a call for the questions, the design or the plan, or
    /// the preparation. `None`: it waits, for the person or for a route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<StageRun>,
}
