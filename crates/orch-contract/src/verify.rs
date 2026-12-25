//! DESIGN.md §27.8. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.8 `NetworkNeed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum NetworkNeed {
    #[serde(rename = "none")]
    None,
    #[serde(rename = "loopback")]
    Loopback,
}

impl NetworkNeed {
    pub const ALL: [NetworkNeed; 2] = [NetworkNeed::None, NetworkNeed::Loopback];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            NetworkNeed::None => "none",
            NetworkNeed::Loopback => "loopback",
        }
    }
}

/// DESIGN.md §27.8 `GpuNeed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum GpuNeed {
    #[serde(rename = "none")]
    None,
    #[serde(rename = "optional")]
    Optional,
    #[serde(rename = "required")]
    Required,
}

impl GpuNeed {
    pub const ALL: [GpuNeed; 3] = [GpuNeed::None, GpuNeed::Optional, GpuNeed::Required];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            GpuNeed::None => "none",
            GpuNeed::Optional => "optional",
            GpuNeed::Required => "required",
        }
    }
}

/// DESIGN.md §27.8 `CheckScope`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CheckScope {
    #[serde(rename = "seed")]
    Seed,
    #[serde(rename = "smoke")]
    Smoke,
    #[serde(rename = "acceptance")]
    Acceptance,
    #[serde(rename = "full")]
    Full,
}

impl CheckScope {
    pub const ALL: [CheckScope; 4] = [
        CheckScope::Seed,
        CheckScope::Smoke,
        CheckScope::Acceptance,
        CheckScope::Full,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            CheckScope::Seed => "seed",
            CheckScope::Smoke => "smoke",
            CheckScope::Acceptance => "acceptance",
            CheckScope::Full => "full",
        }
    }
}

/// DESIGN.md §27.8 `EnvVar`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct EnvVar {
    pub name: String,
    pub value: String,
}

/// DESIGN.md §27.8 `CommandSpec`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub argv: Vec<String>,
    #[serde(default = "crate::defaults::top_folder")]
    pub cwd: String,
    #[serde(default)]
    pub env: Vec<EnvVar>,
    pub timeout_s: u64,
    pub display: String,
}

/// DESIGN.md §27.8 `JUnitCheck`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JUnitCheck {
    pub check_id: String,
    pub runner: String,
    pub argv: Vec<String>,
    pub expect: JunitExpect,
    pub scope: CheckScope,
    /// The folder the command runs in, from the top of the repository. The top writes no key: the
    /// designs made before this field keep their bytes and their hash. Added after the contract
    /// was fixed (§27.1).
    #[serde(
        default = "crate::defaults::top_folder",
        skip_serializing_if = "crate::json::is_top_folder",
        serialize_with = "crate::json::folder",
        deserialize_with = "crate::json::folder_from"
    )]
    pub cwd: String,
}

/// DESIGN.md §27.8 `HttpProbe`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpProbe {
    pub method: String,
    pub path: String,
    pub expect_status: i64,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub body_contains: Option<String>,
    pub json_keys: Vec<String>,
}

/// DESIGN.md §27.8 `SmokeHttpCheck`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmokeHttpCheck {
    pub check_id: String,
    pub start: CommandSpec,
    pub ready_path: String,
    pub ready_timeout_s: u64,
    pub probes: Vec<HttpProbe>,
}

/// DESIGN.md §27.8 `SmokeCliCheck`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmokeCliCheck {
    pub check_id: String,
    pub command: CommandSpec,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub stdin: Option<String>,
    pub expect_exit: i64,
    pub stdout_contains: Vec<String>,
    pub stdout_json_keys: Vec<String>,
}

/// DESIGN.md §27.8 `ScorerRef`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScorerRef {
    pub scorer_id: String,
    pub sha256: String,
}

/// DESIGN.md §27.8 `DatasetRef`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetRef {
    pub dataset_id: String,
    pub sha256: String,
}

/// DESIGN.md §27.8 `Improvement`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Improvement {
    pub mode: String,
    #[serde(
        default = "crate::defaults::default_improvement_k",
        serialize_with = "crate::json::finite"
    )]
    pub k: f64,
}

/// DESIGN.md §27.8 `FoldPlan`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FoldPlan {
    pub select: Vec<i64>,
    pub confirm: Vec<i64>,
}

/// DESIGN.md §27.8 `MetricScoring`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum MetricScoring {
    #[serde(rename = "local")]
    Local,
    #[serde(rename = "docker")]
    Docker,
}

impl MetricScoring {
    pub const ALL: [MetricScoring; 2] = [MetricScoring::Local, MetricScoring::Docker];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            MetricScoring::Local => "local",
            MetricScoring::Docker => "docker",
        }
    }
}

/// DESIGN.md §27.8 `MetricCheck`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricCheck {
    pub check_id: String,
    pub predict: CommandSpec,
    pub scorer: ScorerRef,
    pub holdout: DatasetRef,
    pub metric_name: String,
    pub direction: String,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub baseline: Option<f64>,
    pub improvement: Improvement,
    pub seeds: i64,
    pub folds: FoldPlan,
}

/// DESIGN.md §27.8 `ArtifactCheck`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCheck {
    pub check_id: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub produce: Option<CommandSpec>,
    pub path_glob: String,
    pub format: String,
    pub columns: Vec<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub rows_min: Option<i64>,
    pub size_max_mb: i64,
}

/// DESIGN.md §27.8 `GuardrailCheck`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardrailCheck {
    pub check_id: String,
    pub guardrail_kind: GuardrailKind,
    pub tool: String,
    pub command: CommandSpec,
    pub rules: Vec<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub warn_until: Option<Milestone>,
}

/// DESIGN.md §27.8 `Check`: tagged by `kind`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
#[non_exhaustive]
pub enum Check {
    #[serde(rename = "junit")]
    JUnitCheck(JUnitCheck),
    #[serde(rename = "smoke_http")]
    SmokeHttpCheck(SmokeHttpCheck),
    #[serde(rename = "smoke_cli")]
    SmokeCliCheck(SmokeCliCheck),
    #[serde(rename = "metric")]
    MetricCheck(MetricCheck),
    #[serde(rename = "artifact")]
    ArtifactCheck(ArtifactCheck),
    #[serde(rename = "guardrail")]
    GuardrailCheck(GuardrailCheck),
}

/// DESIGN.md §27.8 `RatchetCount`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RatchetCount {
    pub rule_id: String,
    pub path: String,
    pub count: i64,
}

/// DESIGN.md §27.8 `RatchetBaseline`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RatchetBaseline {
    pub counts: Vec<RatchetCount>,
    #[serde(serialize_with = "crate::json::finite")]
    pub updated_at: f64,
}

/// DESIGN.md §27.8 `ProofPath`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ProofPath {
    #[serde(rename = "success")]
    Success,
    #[serde(rename = "cancel")]
    Cancel,
    #[serde(rename = "error")]
    Error,
    #[serde(rename = "empty")]
    Empty,
    #[serde(rename = "persistence")]
    Persistence,
}

impl ProofPath {
    pub const ALL: [ProofPath; 5] = [
        ProofPath::Success,
        ProofPath::Cancel,
        ProofPath::Error,
        ProofPath::Empty,
        ProofPath::Persistence,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ProofPath::Success => "success",
            ProofPath::Cancel => "cancel",
            ProofPath::Error => "error",
            ProofPath::Empty => "empty",
            ProofPath::Persistence => "persistence",
        }
    }
}

/// DESIGN.md §27.8 `UiStep`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiStep {
    pub op: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub selector: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub value: Option<String>,
}

/// DESIGN.md §27.8 `DomExpect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomExpect {
    pub selector: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub text_contains: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub role: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub count_min: Option<i64>,
}

/// DESIGN.md §27.8 `SubmissionLimits`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionLimits {
    #[serde(deserialize_with = "crate::json::nullable")]
    pub runtime_s: Option<u64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub memory_mib: Option<i64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub file_mb: Option<i64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub format: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub per_day: Option<i64>,
}

/// DESIGN.md §27.8 `ProofExpect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofExpect {
    #[serde(default)]
    pub http: Vec<HttpProbe>,
    #[serde(default)]
    pub dom: Vec<DomExpect>,
    #[serde(default)]
    pub exit_code: Option<i64>,
    #[serde(default)]
    pub stdout_contains: Vec<String>,
    #[serde(default)]
    pub metric_check: Option<String>,
    #[serde(default)]
    pub limits: Option<SubmissionLimits>,
}

/// DESIGN.md §27.8 `ProofStep`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofStep {
    pub proof_id: String,
    pub kind: ProofKind,
    pub path: ProofPath,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub area: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub command: Option<CommandSpec>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub route: Option<String>,
    #[serde(default)]
    pub ui: Vec<UiStep>,
    #[serde(default)]
    pub stdin: Option<String>,
    #[serde(default)]
    pub transitions: Vec<String>,
    pub expect: ProofExpect,
    pub required: bool,
}

/// DESIGN.md §27.8 `BasePolarity`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum BasePolarity {
    #[serde(rename = "must_fail")]
    MustFail,
    #[serde(rename = "must_pass")]
    MustPass,
}

impl BasePolarity {
    pub const ALL: [BasePolarity; 2] = [BasePolarity::MustFail, BasePolarity::MustPass];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            BasePolarity::MustFail => "must_fail",
            BasePolarity::MustPass => "must_pass",
        }
    }
}

/// DESIGN.md §27.8 `FeatureArea`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureArea {
    pub area: String,
    pub paths: Vec<String>,
}

/// DESIGN.md §27.8 `FeatureMapChecks`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureMapChecks {
    pub areas: Vec<FeatureArea>,
    #[serde(default = "crate::defaults::yes")]
    pub format_blocking: bool,
    #[serde(default = "crate::defaults::yes")]
    pub stale_to_judge: bool,
    #[serde(default = "crate::defaults::default_featuremapchecks_max_bytes")]
    pub max_bytes: i64,
}

/// DESIGN.md §27.8 `VerificationSpec`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationSpec {
    pub spec_version: i64,
    pub checks: Vec<Check>,
    pub seed_check: String,
    pub full_test: Vec<String>,
    pub m1_checks: Vec<String>,
    pub network: NetworkNeed,
    pub gpu: GpuNeed,
    pub metric_scoring: MetricScoring,
    pub proofs: Vec<ProofStep>,
    #[serde(deserialize_with = "crate::json::strict_map")]
    pub red_on_base: BTreeMap<MilestoneRole, BasePolarity>,
    pub feature_map_checks: FeatureMapChecks,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub ratchet: Option<RatchetBaseline>,
    pub hash: String,
}

/// DESIGN.md §27.8 `JunitExpect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JunitExpect {
    #[serde(default = "crate::defaults::default_junitexpect_tests_min")]
    pub tests_min: i64,
    #[serde(default)]
    pub failed: i64,
    #[serde(default)]
    pub skipped: i64,
}
