//! DESIGN.md §27.10. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.10 `RemoteInfo`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteInfo {
    pub name: String,
    pub host: String,
    pub visibility: String,
    pub url_display: String,
}

/// DESIGN.md §27.10 `GuardrailTool`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardrailTool {
    pub kind: GuardrailKind,
    pub tool: String,
    pub config: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub strict: Option<bool>,
}

/// DESIGN.md §27.10 `RepoProfile`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoProfile {
    pub repo_id: String,
    pub profile_version: i64,
    pub source_display: String,
    pub source_kind: String,
    pub default_branch: String,
    pub integration_branch: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub remote: Option<RemoteInfo>,
    pub form: ArtifactForm,
    pub languages: Vec<String>,
    pub manifests: Vec<String>,
    pub verification: VerificationSpec,
    pub env: EnvConfig,
    pub guardrail_tools: Vec<GuardrailTool>,
    pub guardrail_gaps: Vec<String>,
    pub protected_extra: Vec<String>,
    pub landing_default: LandingTarget,
    pub hash: String,
    #[serde(serialize_with = "crate::json::finite")]
    pub confirmed_at: f64,
}

/// DESIGN.md §27.10 `LoginState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LoginState {
    #[serde(rename = "ok")]
    Ok,
    #[serde(rename = "missing")]
    Missing,
    #[serde(rename = "unknown")]
    Unknown,
    #[serde(rename = "not_needed")]
    NotNeeded,
}

impl LoginState {
    pub const ALL: [LoginState; 4] = [
        LoginState::Ok,
        LoginState::Missing,
        LoginState::Unknown,
        LoginState::NotNeeded,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            LoginState::Ok => "ok",
            LoginState::Missing => "missing",
            LoginState::Unknown => "unknown",
            LoginState::NotNeeded => "not_needed",
        }
    }
}

/// DESIGN.md §27.10 `CliDetect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliDetect {
    pub harness: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub path_display: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub version: Option<String>,
    pub tested: bool,
    pub adapter: String,
    pub login: LoginState,
    pub credential: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub model_tiers: Option<i64>,
    pub quota_source: QuotaSource,
    pub catalog_source: String,
}

/// DESIGN.md §27.10 `DockerDetect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DockerDetect {
    pub installed: bool,
    pub running: bool,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub version: Option<String>,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub memory_gib: Option<f64>,
}

/// DESIGN.md §27.10 `PlatformInfo`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformInfo {
    pub os: String,
    pub arch: String,
    pub apple_silicon: bool,
    pub gpu: String,
    pub secrets_backend: SecretsBackend,
    pub daemon_backend: String,
}

/// DESIGN.md §27.10 `TerminalInfo`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalInfo {
    #[serde(deserialize_with = "crate::json::nullable")]
    pub program: Option<String>,
    pub truecolor: bool,
    pub clipboard: String,
    pub select_bypass: MessageKey,
}

/// DESIGN.md §27.10 `Blocker`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blocker {
    pub code: String,
    pub message: MessageRef,
    pub fix: MessageRef,
}

/// DESIGN.md §27.10 `RouteProposal`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteProposal {
    pub role: String,
    pub offering_ids: Vec<String>,
}

/// DESIGN.md §27.10 `OnboardProposal`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnboardProposal {
    pub routes: Vec<RouteProposal>,
    pub judge_diversity: JudgeDiversity,
    pub run_mode: RunMode,
    pub approval: ApprovalMode,
    pub human_reserve_pct: i64,
    pub allow_api_fallback: bool,
    pub locale: Locale,
    pub warnings: Vec<MessageRef>,
}

/// DESIGN.md §27.10 `DetectReport`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetectReport {
    #[serde(serialize_with = "crate::json::finite")]
    pub at: f64,
    pub clis: Vec<CliDetect>,
    pub docker: DockerDetect,
    pub git_ok: bool,
    pub python_ok: bool,
    pub platform: PlatformInfo,
    pub terminal: TerminalInfo,
    pub folder: FolderInfo,
    pub proposal: OnboardProposal,
    pub blockers: Vec<Blocker>,
}

/// DESIGN.md §27.10 `DoctorFinding`: one problem the doctor found and how to fix it (`U5`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoctorFinding {
    /// A code of `DOCTOR_CHECKS`, the list `Blocker.code` takes its values from.
    pub code: String,
    /// The code's level in `DOCTOR_CHECKS`.
    pub level: Level,
    /// The `harness` of one `DoctorReport.clis` entry for a per-CLI code, else `None`.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub subject: Option<String>,
    /// `onboard.check.<code>`.
    pub message: MessageRef,
    /// `onboard.fix.<code>` (the `Blocker.fix` key) when the code has a fix, else `None`.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub fix: Option<MessageRef>,
}

/// DESIGN.md §27.10 `DoctorReport`: the answer of the read-only query `doctor` (`U5`, §22.4),
/// the last report the engine made. Before `orch doctor` has made one, the query answers as for a
/// missing target (`ClientError::UnknownQuery`, §27.12).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoctorReport {
    /// When the checks ran.
    #[serde(serialize_with = "crate::json::finite")]
    pub at: f64,
    pub clis: Vec<CliDetect>,
    pub docker: DockerDetect,
    pub git_ok: bool,
    pub limits: Vec<LimitRow>,
    pub skills: Vec<PersonalSkill>,
    pub idle_rules: Vec<String>,
    /// Ordered by level (high first), then by `DOCTOR_CHECKS`, then by `clis`.
    pub findings: Vec<DoctorFinding>,
}

/// DESIGN.md §27.10 `SettingKey`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SettingKey {
    #[serde(rename = "approval.default")]
    ApprovalDefault,
    #[serde(rename = "run.mode")]
    RunMode,
    #[serde(rename = "quota.human_reserve_pct")]
    HumanReservePct,
    #[serde(rename = "credits.allow_api_fallback")]
    AllowApiFallback,
    #[serde(rename = "landing.default")]
    LandingDefault,
    #[serde(rename = "alerts.desktop")]
    AlertsDesktop,
    #[serde(rename = "ui.locale")]
    UiLocale,
    #[serde(rename = "quality.premise_review_after")]
    PremiseReviewAfter,
    #[serde(rename = "quality.verify_share_target")]
    VerifyShareTarget,
    #[serde(rename = "quality.arena")]
    Arena,
    #[serde(rename = "seed.guardrails")]
    SeedGuardrails,
    #[serde(rename = "ui.mouse")]
    UiMouse,
    #[serde(rename = "quota.save_order")]
    QuotaSaveOrder,
    #[serde(rename = "credits.api_daily_cap_usd")]
    CreditsApiDailyCapUsd,
    #[serde(rename = "credits.api_use_when")]
    CreditsApiUseWhen,
    #[serde(rename = "skills.auto_scan")]
    SkillsAutoScan,
    #[serde(rename = "parser.enabled")]
    ParserEnabled,
    #[serde(rename = "parser.pins")]
    ParserPins,
    /// How many workers may run at once: `"auto"` (as many as the measured memory, CPU and disk
    /// allow) or a whole number from 1 up, an upper limit under the same protection.
    #[serde(rename = "memory.max_workers")]
    MemoryMaxWorkers,
}

impl SettingKey {
    pub const ALL: [SettingKey; 19] = [
        SettingKey::ApprovalDefault,
        SettingKey::RunMode,
        SettingKey::HumanReservePct,
        SettingKey::AllowApiFallback,
        SettingKey::LandingDefault,
        SettingKey::AlertsDesktop,
        SettingKey::UiLocale,
        SettingKey::PremiseReviewAfter,
        SettingKey::VerifyShareTarget,
        SettingKey::Arena,
        SettingKey::SeedGuardrails,
        SettingKey::UiMouse,
        SettingKey::QuotaSaveOrder,
        SettingKey::CreditsApiDailyCapUsd,
        SettingKey::CreditsApiUseWhen,
        SettingKey::SkillsAutoScan,
        SettingKey::ParserEnabled,
        SettingKey::ParserPins,
        SettingKey::MemoryMaxWorkers,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            SettingKey::ApprovalDefault => "approval.default",
            SettingKey::RunMode => "run.mode",
            SettingKey::HumanReservePct => "quota.human_reserve_pct",
            SettingKey::AllowApiFallback => "credits.allow_api_fallback",
            SettingKey::LandingDefault => "landing.default",
            SettingKey::AlertsDesktop => "alerts.desktop",
            SettingKey::UiLocale => "ui.locale",
            SettingKey::PremiseReviewAfter => "quality.premise_review_after",
            SettingKey::VerifyShareTarget => "quality.verify_share_target",
            SettingKey::Arena => "quality.arena",
            SettingKey::SeedGuardrails => "seed.guardrails",
            SettingKey::UiMouse => "ui.mouse",
            SettingKey::QuotaSaveOrder => "quota.save_order",
            SettingKey::CreditsApiDailyCapUsd => "credits.api_daily_cap_usd",
            SettingKey::CreditsApiUseWhen => "credits.api_use_when",
            SettingKey::SkillsAutoScan => "skills.auto_scan",
            SettingKey::ParserEnabled => "parser.enabled",
            SettingKey::ParserPins => "parser.pins",
            SettingKey::MemoryMaxWorkers => "memory.max_workers",
        }
    }
}

/// DESIGN.md §27.10 `SettingOption`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingOption {
    pub value: Scalar,
    pub label: MessageRef,
    pub security: String,
    /// The map key this option belongs to (`parser.pins`: the role); `None` on the options of a
    /// scalar or list row.
    #[serde(default)]
    pub entry: Option<String>,
}

/// DESIGN.md §27.10 `SettingRow`. A row carries its value in the field of its key's shape
/// (`SettingKey::shape()`): `value` for a scalar key, `list` or `map` (with `value` null) for the
/// others. The decoder does not check this; the engine sends rows of this shape, and the Mock
/// tests check every scenario row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingRow {
    pub key: SettingKey,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub scope: Option<String>,
    pub value: Scalar,
    pub options: Vec<SettingOption>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub disabled_reason: Option<MessageRef>,
    /// The value of a list key (`quota.save_order`: vendors, the first is spent first). Empty
    /// for the other keys.
    #[serde(default)]
    pub list: Vec<String>,
    /// The value of a map key (`parser.pins`: role -> offering id). Empty for the other keys.
    #[serde(default, deserialize_with = "crate::json::strict_map")]
    pub map: BTreeMap<String, String>,
}

/// DESIGN.md §27.10 `PromoteStep`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PromoteStep {
    #[serde(rename = "daemon")]
    Daemon,
    #[serde(rename = "setup_token")]
    SetupToken,
    #[serde(rename = "remote")]
    Remote,
    #[serde(rename = "webhook")]
    Webhook,
    #[serde(rename = "finish")]
    Finish,
}

impl PromoteStep {
    pub const ALL: [PromoteStep; 5] = [
        PromoteStep::Daemon,
        PromoteStep::SetupToken,
        PromoteStep::Remote,
        PromoteStep::Webhook,
        PromoteStep::Finish,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            PromoteStep::Daemon => "daemon",
            PromoteStep::SetupToken => "setup_token",
            PromoteStep::Remote => "remote",
            PromoteStep::Webhook => "webhook",
            PromoteStep::Finish => "finish",
        }
    }
}

/// DESIGN.md §27.10 `PromoteStepState`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromoteStepState {
    pub step: PromoteStep,
    pub status: StepStatus,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub detail: Option<MessageRef>,
}

/// DESIGN.md §27.10 `SettingsView`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsView {
    pub rows: Vec<SettingRow>,
    pub clis: Vec<CliDetect>,
    pub promote: Vec<PromoteStepState>,
}

/// DESIGN.md §27.10 `WebBlock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebBlock {
    pub run: CommandSpec,
    pub url: String,
    pub smoke_ok: bool,
}

/// DESIGN.md §27.10 `CliBlock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliBlock {
    pub run: CommandSpec,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub example_stdin: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub expect: Option<String>,
}

/// DESIGN.md §27.10 `MlBlock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MlBlock {
    pub metric_name: String,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub baseline: Option<f64>,
    #[serde(serialize_with = "crate::json::finite")]
    pub score_mean: f64,
    #[serde(serialize_with = "crate::json::finite")]
    pub score_std: f64,
    pub seeds: i64,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub submission_path: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub submission_ok: Option<bool>,
}

/// DESIGN.md §27.10 `LibraryBlock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryBlock {
    #[serde(deserialize_with = "crate::json::nullable")]
    pub install: Option<CommandSpec>,
    pub test: CommandSpec,
}

/// DESIGN.md §27.10 `ArtifactRow`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRow {
    pub path: String,
    pub bytes: i64,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub check_ok: Option<bool>,
}

/// DESIGN.md §27.10 `GenericBlock`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericBlock {
    pub artifacts: Vec<ArtifactRow>,
}

/// DESIGN.md §27.10 `OutputBlock`: tagged by `kind`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
#[non_exhaustive]
pub enum OutputBlock {
    #[serde(rename = "web")]
    WebBlock(WebBlock),
    #[serde(rename = "cli")]
    CliBlock(CliBlock),
    #[serde(rename = "ml")]
    MlBlock(MlBlock),
    #[serde(rename = "library")]
    LibraryBlock(LibraryBlock),
    #[serde(rename = "generic")]
    GenericBlock(GenericBlock),
}

/// DESIGN.md §27.10 `ProofKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ProofKind {
    #[serde(rename = "screenshot")]
    Screenshot,
    #[serde(rename = "state_chart")]
    StateChart,
    #[serde(rename = "http_check")]
    HttpCheck,
    #[serde(rename = "dom_check")]
    DomCheck,
    #[serde(rename = "cli_transcript")]
    CliTranscript,
    #[serde(rename = "metric")]
    Metric,
    #[serde(rename = "limit_check")]
    LimitCheck,
}

impl ProofKind {
    pub const ALL: [ProofKind; 7] = [
        ProofKind::Screenshot,
        ProofKind::StateChart,
        ProofKind::HttpCheck,
        ProofKind::DomCheck,
        ProofKind::CliTranscript,
        ProofKind::Metric,
        ProofKind::LimitCheck,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ProofKind::Screenshot => "screenshot",
            ProofKind::StateChart => "state_chart",
            ProofKind::HttpCheck => "http_check",
            ProofKind::DomCheck => "dom_check",
            ProofKind::CliTranscript => "cli_transcript",
            ProofKind::Metric => "metric",
            ProofKind::LimitCheck => "limit_check",
        }
    }
}

/// DESIGN.md §27.10 `MetricValue`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricValue {
    pub name: String,
    #[serde(serialize_with = "crate::json::finite")]
    pub value: f64,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub baseline: Option<f64>,
    #[serde(serialize_with = "crate::json::finite")]
    pub noise_band: f64,
    pub fold: String,
}

/// DESIGN.md §27.10 `ProofArtifact`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofArtifact {
    pub artifact_id: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub proof_id: Option<String>,
    pub kind: ProofKind,
    pub title: MessageRef,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub path: Option<ProofPath>,
    pub status: String,
    pub required: bool,
    pub flaky: bool,
    pub sha: String,
    pub how: MessageRef,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub command: Option<CommandSpec>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub file: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub excerpt: Option<DisplayText>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub metric: Option<MetricValue>,
}

/// DESIGN.md §27.10 `ProofBundle`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofBundle {
    pub bundle_id: String,
    pub goal_id: String,
    pub milestone: Milestone,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub card_id: Option<String>,
    pub sha: String,
    pub playbook: PlaybookKind,
    pub artifacts: Vec<ProofArtifact>,
    pub unexercised_transitions: Vec<String>,
    #[serde(serialize_with = "crate::json::finite")]
    pub created_at: f64,
}

/// DESIGN.md §27.10 `GuardKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum GuardKind {
    #[serde(rename = "architecture")]
    Architecture,
    #[serde(rename = "type_rule")]
    TypeRule,
    #[serde(rename = "lint_rule")]
    LintRule,
    #[serde(rename = "test")]
    Test,
}

impl GuardKind {
    pub const ALL: [GuardKind; 4] = [
        GuardKind::Architecture,
        GuardKind::TypeRule,
        GuardKind::LintRule,
        GuardKind::Test,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            GuardKind::Architecture => "architecture",
            GuardKind::TypeRule => "type_rule",
            GuardKind::LintRule => "lint_rule",
            GuardKind::Test => "test",
        }
    }
}

/// DESIGN.md §27.10 `LessonCandidate`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LessonCandidate {
    pub lesson_id: String,
    pub source: String,
    pub signature: String,
    pub occurrences: i64,
    pub evidence: Vec<TargetRef>,
    pub guard_kind: GuardKind,
    pub summary: MessageRef,
    pub draft_card_ref: String,
    pub state: String,
}

/// DESIGN.md §27.10 `FeatureMapRef`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureMapRef {
    pub area: String,
    pub path: String,
    pub sha256: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub updated_by_card: Option<String>,
    pub stale: bool,
}

/// DESIGN.md §27.10 `TrustedBase`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedBase {
    pub acceptance_ref: String,
    pub acceptance_count: i64,
    pub checks: Vec<String>,
    pub judge_vendors: Vec<String>,
    pub stubs_assumptions: Vec<MessageRef>,
    /// Protected files the merged cards changed. `None`: not counted; 0 only after a count, here
    /// and in the next one. Added after the contract was fixed, as the next one is (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_changes: Option<i64>,
    /// Tests the engine refused because they would have passed without the work, or because the
    /// work had weakened them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub false_tests_blocked: Option<i64>,
}

/// DESIGN.md §27.10 `SpecAmendment`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecAmendment {
    pub card_id: String,
    pub kind: String,
    pub tests: Vec<String>,
    pub evidence: Vec<TargetRef>,
    pub decided_by: String,
}

/// DESIGN.md §27.10 `PreviewInfo`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewInfo {
    pub goal_id: String,
    pub path_display: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub run: Option<CommandSpec>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub url: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub proof: Option<ProofBundle>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub arena: Option<ArenaOutcome>,
}

/// DESIGN.md §27.10 `LimitDelta`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitDelta {
    pub account: String,
    pub vendor: String,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub used_pct_delta: Option<f64>,
}

/// DESIGN.md §27.10 `ModelUsage`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelUsage {
    pub label: String,
    pub vendor: String,
    pub attempts: i64,
    pub verdicts: i64,
    pub confirmed: bool,
}

/// DESIGN.md §27.10 `BriefStats`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BriefStats {
    pub cards_done: i64,
    pub cards_total: i64,
    pub checks_passed: i64,
    pub merges: i64,
    pub holds_new: i64,
    pub duration_s: u64,
    pub limits: Vec<LimitDelta>,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub api_usd_est: Option<f64>,
    pub models: Vec<ModelUsage>,
    /// How the checks of the cards ended. Added after the contract was fixed, as `change_size`
    /// is (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_counts: Option<CheckCounts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_size: Option<ChangeSize>,
    /// Which model made and which one judged, by the judgments that let a card through: at most
    /// `PAIRS_MAX`, the most cards first. `models` and `TrustedBase.judge_vendors` say nothing
    /// about who judged whom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairs: Option<Vec<ModelPair>>,
}

impl BriefStats {
    pub const PAIRS_MAX: usize = 20;
}

/// DESIGN.md §27.10 `ModelPair`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPair {
    pub maker: ModelInfo,
    pub judge: ModelInfo,
    /// The cards `maker` made and `judge` passed. One with two judges counts in both pairs.
    pub cards: i64,
}

/// DESIGN.md §27.10 `CheckCounts`: each check once, by its last run. `checks_passed` counts the
/// same checks as `passed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckCounts {
    pub passed: i64,
    pub failed: i64,
    pub flaky: i64,
    pub not_run: i64,
}

/// DESIGN.md §27.10 `ChangeSize`: everything merged, against where the goal started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeSize {
    pub files: i64,
    pub added: i64,
    pub removed: i64,
}

/// DESIGN.md §27.10 `LandingStateKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LandingStateKind {
    #[serde(rename = "not_landed")]
    NotLanded,
    #[serde(rename = "landing")]
    Landing,
    #[serde(rename = "landed")]
    Landed,
    #[serde(rename = "failed")]
    Failed,
    #[serde(rename = "reverted")]
    Reverted,
}

impl LandingStateKind {
    pub const ALL: [LandingStateKind; 5] = [
        LandingStateKind::NotLanded,
        LandingStateKind::Landing,
        LandingStateKind::Landed,
        LandingStateKind::Failed,
        LandingStateKind::Reverted,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            LandingStateKind::NotLanded => "not_landed",
            LandingStateKind::Landing => "landing",
            LandingStateKind::Landed => "landed",
            LandingStateKind::Failed => "failed",
            LandingStateKind::Reverted => "reverted",
        }
    }
}

/// DESIGN.md §27.10 `LandingState`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LandingState {
    pub target: LandingTarget,
    pub state: LandingStateKind,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub r#ref: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub sha_short: Option<String>,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub at: Option<f64>,
}

/// DESIGN.md §27.10 `BriefingScope`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum BriefingScope {
    #[serde(rename = "away")]
    Away,
    #[serde(rename = "morning")]
    Morning,
    #[serde(rename = "goal_done")]
    GoalDone,
}

impl BriefingScope {
    pub const ALL: [BriefingScope; 3] = [
        BriefingScope::Away,
        BriefingScope::Morning,
        BriefingScope::GoalDone,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            BriefingScope::Away => "away",
            BriefingScope::Morning => "morning",
            BriefingScope::GoalDone => "goal_done",
        }
    }
}

/// DESIGN.md §27.10 `BriefItem`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BriefItem {
    pub kind: BriefItemKind,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub target: Option<TargetRef>,
    pub message: MessageRef,
}

/// DESIGN.md §27.10 `RequirementStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum RequirementStatus {
    #[serde(rename = "met")]
    Met,
    #[serde(rename = "not_met")]
    NotMet,
    /// Nothing that covers it was merged or run, so nobody knows.
    #[serde(rename = "not_checked")]
    NotChecked,
}

impl RequirementStatus {
    pub const ALL: [RequirementStatus; 3] = [
        RequirementStatus::Met,
        RequirementStatus::NotMet,
        RequirementStatus::NotChecked,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            RequirementStatus::Met => "met",
            RequirementStatus::NotMet => "not_met",
            RequirementStatus::NotChecked => "not_checked",
        }
    }
}

/// DESIGN.md §27.10 `RequirementResult`: what became of one requirement of the blueprint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequirementResult {
    pub requirement: Requirement,
    pub status: RequirementStatus,
    /// The cards that cover it (`PlanCard.requirement_ids`).
    pub card_ids: Vec<String>,
    /// The tests that show it, names from the worker's test code: `origin = worker`. At most
    /// [`RequirementResult::TESTS_MAX`], each of at most [`AttemptBrief::FAILED_TEST_MAX_CHARS`].
    pub tests: Vec<DisplayText>,
}

impl RequirementResult {
    /// The most names in `tests`.
    pub const TESTS_MAX: usize = 5;
}

/// DESIGN.md §27.10 `NoteSeverity`, worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum NoteSeverity {
    #[serde(rename = "high")]
    High,
    #[serde(rename = "medium")]
    Medium,
    #[serde(rename = "low")]
    Low,
}

impl NoteSeverity {
    pub const ALL: [NoteSeverity; 3] =
        [NoteSeverity::High, NoteSeverity::Medium, NoteSeverity::Low];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            NoteSeverity::High => "high",
            NoteSeverity::Medium => "medium",
            NoteSeverity::Low => "low",
        }
    }
}

/// DESIGN.md §27.10 `JudgeNote`: a finding of the judge that did not stop the merge.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeNote {
    pub card_id: String,
    pub severity: NoteSeverity,
    /// At most [`JudgeNote::TEXT_MAX_CHARS`]; `origin = model`.
    pub text: DisplayText,
}

impl JudgeNote {
    /// The longest `text`, in characters.
    pub const TEXT_MAX_CHARS: usize = 300;
}

/// DESIGN.md §27.10 `Briefing`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Briefing {
    pub briefing_id: String,
    pub scope: BriefingScope,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub goal_id: Option<String>,
    #[serde(serialize_with = "crate::json::finite")]
    pub period_from: f64,
    #[serde(serialize_with = "crate::json::finite")]
    pub period_to: f64,
    pub stats: BriefStats,
    pub outputs: Vec<OutputBlock>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub landing: Option<LandingState>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub undo_merge_id: Option<String>,
    pub items: Vec<BriefItem>,
    pub actions: Vec<ActionSpec>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub proof: Option<ProofBundle>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub trusted_base: Option<TrustedBase>,
    pub amendments: Vec<SpecAmendment>,
    pub one_way: Vec<OneWayFlag>,
    pub lessons: Vec<LessonCandidate>,
    pub idle_rules: Vec<String>,
    pub verify_share: VerifyShare,
    /// One result for each requirement of the blueprint, in its order. Added after the contract
    /// was fixed, as `judge_notes` is (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirements: Option<Vec<RequirementResult>>,
    /// Worst first, at most [`Briefing::JUDGE_NOTES_MAX`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_notes: Option<Vec<JudgeNote>>,
    /// How many more hard-to-undo changes there are than `one_way` names. `None` writes no key:
    /// it names all of them, or the engine that made the briefing did not count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_way_left_out: Option<i64>,
    /// The full tests that did not run for this goal, as `PrepareProgress.suites_left_out`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suites_left_out: Option<Vec<SuiteLeftOut>>,
}

impl Briefing {
    /// The most `judge_notes`.
    pub const JUDGE_NOTES_MAX: usize = 20;
}

/// DESIGN.md §27.10 `AttemptBrief`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptBrief {
    pub attempt_id: String,
    pub route: String,
    pub model: ModelInfo,
    pub outcome: Outcome,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub check_stage: Option<String>,
    /// Test node ids from the worker's test code: `origin = worker`.
    /// At most [`AttemptBrief::FAILED_TESTS_MAX`] names, each of at most
    /// [`AttemptBrief::FAILED_TEST_MAX_CHARS`].
    pub failed_tests: Vec<DisplayText>,
    /// How many more tests failed than `failed_tests` names. `None` writes no key (§27.1): every
    /// failed test is named, or the engine does not know which failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_tests_left_out: Option<i64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub verdict: Option<VerdictValue>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub verdict_model: Option<ModelInfo>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub diversity: Option<JudgeDiversity>,
    #[serde(serialize_with = "crate::json::finite")]
    pub started_at: f64,
    pub duration_s: u64,
    pub mode: AttemptMode,
}

impl AttemptBrief {
    /// The most names in `failed_tests`; `failed_tests_left_out` counts the rest.
    pub const FAILED_TESTS_MAX: usize = 20;
    /// The longest name in `failed_tests`, in characters.
    pub const FAILED_TEST_MAX_CHARS: usize = 200;
}

/// DESIGN.md §27.10 `DiffFile`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffFile {
    pub path: String,
    pub status: String,
    pub added: i64,
    pub removed: i64,
    pub hunks: DisplayText,
    pub truncated: bool,
    /// The cards whose merges changed the file, at most `CARDS_MAX`, in merge order. `None`: not
    /// known. Added after the contract was fixed, as `card_kinds` is (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_ids: Option<Vec<String>>,
    /// The kinds of all those cards, each once. The engine sorts
    /// `files`; a screen never guesses a kind from the path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_kinds: Option<Vec<CardKind>>,
}

impl DiffFile {
    pub const CARDS_MAX: usize = 20;
}

/// DESIGN.md §27.10 `DiffView`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffView {
    pub base_short: String,
    pub head_short: String,
    pub files: Vec<DiffFile>,
    pub truncated: bool,
}

/// DESIGN.md §27.10 `RouteOption`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteOption {
    pub offering_id: String,
    pub vendor: String,
    pub label: MessageRef,
}

/// DESIGN.md §27.10 `FailureDiagnosis`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureDiagnosis {
    pub card_id: String,
    pub lineage_id: String,
    pub lineage_name: DisplayText,
    pub hold_kind: HoldKind,
    pub strikes: i64,
    pub summary: (MessageRef, MessageRef, MessageRef),
    pub judge_notes: Vec<DisplayText>,
    pub attempts: Vec<AttemptBrief>,
    pub diff: DiffView,
    pub log_tail: Vec<DisplayText>,
    pub routes: Vec<RouteOption>,
    pub actions: Vec<ActionSpec>,
    /// §27.14: "n cards wait for this card".
    pub blocked_dependents: i64,
    /// §27.14 (U26): one recommended route, a vendor not tried yet.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub recommended_route: Option<RouteOption>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub recommended_reason: Option<MessageRef>,
    /// §27.14 (U54): set when the last attempt was a premise review.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub premise_report: Option<PremiseReport>,
    /// §27.14 (U54): the gate the last two failures share.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub same_gate: Option<MessageRef>,
    /// What became of the person's last `hold_ask_ai` on this card. Added after the contract was
    /// fixed (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause_ask: Option<CauseAsk>,
}

/// DESIGN.md §27.10 `PeekEntry`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeekEntry {
    pub index: i64,
    #[serde(serialize_with = "crate::json::finite")]
    pub at: f64,
    pub kind: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub name: Option<String>,
    pub summary: DisplayText,
    pub is_error: bool,
}

/// DESIGN.md §27.10 `PeekView`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeekView {
    pub attempt_id: String,
    pub card_id: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub model: Option<ModelInfo>,
    pub entries: Vec<PeekEntry>,
    pub next_index: i64,
    /// The number of `raw_log` pages of the attempt (`RawLogPage.pages`).
    pub raw_pages: i64,
}

/// DESIGN.md §27.10 `RawLogPage`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLogPage {
    pub attempt_id: String,
    /// Counts from 0: `0 <= page < pages`.
    pub page: i64,
    /// The attempt's page count when the engine answered: its `PeekView.raw_pages` then. A
    /// running attempt's log grows, so this can exceed the count in a view taken earlier.
    pub pages: i64,
    pub lines: Vec<DisplayText>,
}

/// DESIGN.md §27.10 `CardSpecView`: the cards behind screen 3 as the text a person edits, so
/// that `launch_replace_cards` (a goal's plan) and `hold_edit_card` (one held card) can send it
/// back whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardSpecView {
    pub goal_id: String,
    /// The one card asked for. `None`: every card of the goal's plan.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub card_id: Option<String>,
    /// JSON text: one card specification, or a list of them, as the `card_json` and `cards_json`
    /// of the two actions take it. The engine answers `refused` instead of cutting it.
    pub cards_json: String,
    /// sha256 of `cards_json`: the `base_hash` of the two actions.
    pub hash: String,
}

/// DESIGN.md §27.10 `EventRow`: one row of the event log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventRow {
    /// The place in the log, rising. `UxEvent.seq` counts something else.
    pub n: i64,
    #[serde(serialize_with = "crate::json::finite")]
    pub at: f64,
    /// The engine's own name of the event (`merge.done`). A screen shows a name it does not know
    /// as it is.
    pub kind: String,
    pub level: Level,
    pub targets: Vec<TargetRef>,
    /// The facts of the row on one line, sanitized, at most [`EventRow::TEXT_MAX_CHARS`].
    pub text: DisplayText,
}

impl EventRow {
    /// The longest `text`, in characters.
    pub const TEXT_MAX_CHARS: usize = 300;
}

/// DESIGN.md §27.10 `EventPage`: part of the event log, oldest row first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventPage {
    /// At most [`EventPage::ROWS_MAX`].
    pub rows: Vec<EventRow>,
    /// Pass it as `before` for the page before this one. `None`: this is the oldest.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub before: Option<i64>,
}

impl EventPage {
    /// The most rows of one page, and how many come without `limit`.
    pub const ROWS_MAX: usize = 100;
}
