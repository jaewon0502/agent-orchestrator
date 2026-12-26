//! DESIGN.md §27.14. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.14 `Difficulty`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Difficulty {
    #[serde(rename = "easy")]
    Easy,
    #[serde(rename = "medium")]
    Medium,
    #[serde(rename = "hard")]
    Hard,
}

impl Difficulty {
    pub const ALL: [Difficulty; 3] = [Difficulty::Easy, Difficulty::Medium, Difficulty::Hard];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Difficulty::Easy => "easy",
            Difficulty::Medium => "medium",
            Difficulty::Hard => "hard",
        }
    }
}

/// DESIGN.md §27.14 `EstimateTier`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum EstimateTier {
    #[serde(rename = "short")]
    Short,
    #[serde(rename = "medium")]
    Medium,
    #[serde(rename = "long")]
    Long,
}

impl EstimateTier {
    pub const ALL: [EstimateTier; 3] = [
        EstimateTier::Short,
        EstimateTier::Medium,
        EstimateTier::Long,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            EstimateTier::Short => "short",
            EstimateTier::Medium => "medium",
            EstimateTier::Long => "long",
        }
    }
}

/// DESIGN.md §27.14 `LimitSafety`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LimitSafety {
    #[serde(rename = "ok")]
    Ok,
    #[serde(rename = "caution")]
    Caution,
    #[serde(rename = "may_spill_api")]
    MaySpillApi,
    #[serde(rename = "unknown")]
    Unknown,
}

impl LimitSafety {
    pub const ALL: [LimitSafety; 4] = [
        LimitSafety::Ok,
        LimitSafety::Caution,
        LimitSafety::MaySpillApi,
        LimitSafety::Unknown,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            LimitSafety::Ok => "ok",
            LimitSafety::Caution => "caution",
            LimitSafety::MaySpillApi => "may_spill_api",
            LimitSafety::Unknown => "unknown",
        }
    }
}

/// DESIGN.md §27.14 `EtaEstimate`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EtaEstimate {
    pub stage: String,
    pub elapsed_s: u64,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub min_s: Option<u64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub max_s: Option<u64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub tier: Option<EstimateTier>,
    pub provisional: bool,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub overrun_reason: Option<MessageRef>,
    pub from_history: bool,
}

/// DESIGN.md §27.14 `ModelPreset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ModelPreset {
    #[serde(rename = "fast")]
    Fast,
    #[serde(rename = "balanced")]
    Balanced,
    #[serde(rename = "best")]
    Best,
    #[serde(rename = "save_limit")]
    SaveLimit,
}

impl ModelPreset {
    pub const ALL: [ModelPreset; 4] = [
        ModelPreset::Fast,
        ModelPreset::Balanced,
        ModelPreset::Best,
        ModelPreset::SaveLimit,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ModelPreset::Fast => "fast",
            ModelPreset::Balanced => "balanced",
            ModelPreset::Best => "best",
            ModelPreset::SaveLimit => "save_limit",
        }
    }
}

/// DESIGN.md §27.14 `GoalModelOverride`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalModelOverride {
    pub preset: ModelPreset,
    pub enabled_vendors: Vec<String>,
    pub allow_api: bool,
    pub allow_free_tier: bool,
    #[serde(deserialize_with = "crate::json::strict_map")]
    pub role_pins: BTreeMap<String, String>,
    pub auto_adjusted: Vec<String>,
    pub downgraded_same_vendor: bool,
}

/// DESIGN.md §27.14 `FieldOrigin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum FieldOrigin {
    #[serde(rename = "human")]
    Human,
    #[serde(rename = "ai_decided")]
    AiDecided,
    #[serde(rename = "ai_auto")]
    AiAuto,
}

impl FieldOrigin {
    pub const ALL: [FieldOrigin; 3] = [
        FieldOrigin::Human,
        FieldOrigin::AiDecided,
        FieldOrigin::AiAuto,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            FieldOrigin::Human => "human",
            FieldOrigin::AiDecided => "ai_decided",
            FieldOrigin::AiAuto => "ai_auto",
        }
    }
}

/// DESIGN.md §27.14 `SkillSource`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SkillSource {
    #[serde(rename = "claude")]
    Claude,
    #[serde(rename = "agents")]
    Agents,
    #[serde(rename = "codex")]
    Codex,
    #[serde(rename = "other")]
    Other,
}

impl SkillSource {
    pub const ALL: [SkillSource; 4] = [
        SkillSource::Claude,
        SkillSource::Agents,
        SkillSource::Codex,
        SkillSource::Other,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            SkillSource::Claude => "claude",
            SkillSource::Agents => "agents",
            SkillSource::Codex => "codex",
            SkillSource::Other => "other",
        }
    }
}

/// DESIGN.md §27.14 `SkillState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SkillState {
    #[serde(rename = "confirmed")]
    Confirmed,
    #[serde(rename = "pending")]
    Pending,
    #[serde(rename = "changed")]
    Changed,
    #[serde(rename = "disabled")]
    Disabled,
}

impl SkillState {
    pub const ALL: [SkillState; 4] = [
        SkillState::Confirmed,
        SkillState::Pending,
        SkillState::Changed,
        SkillState::Disabled,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            SkillState::Confirmed => "confirmed",
            SkillState::Pending => "pending",
            SkillState::Changed => "changed",
            SkillState::Disabled => "disabled",
        }
    }
}

/// DESIGN.md §27.14 `PersonalSkill`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonalSkill {
    pub skill_id: String,
    pub name: String,
    pub source: SkillSource,
    pub sha256: String,
    pub state: SkillState,
    pub size_bytes: i64,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub host_only_hint: Option<MessageRef>,
}

/// DESIGN.md §27.14 `AutocompleteCandidate`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutocompleteCandidate {
    pub text: String,
    pub label: MessageRef,
    pub source: String,
}

/// DESIGN.md §27.14 `CauseExplain`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CauseExplain {
    pub card_id: String,
    pub model: ModelInfo,
    pub summary: DisplayText,
    pub suggested_hint: DisplayText,
}

/// DESIGN.md §27.14 `CauseAskState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CauseAskState {
    #[serde(rename = "asked")]
    Asked,
    #[serde(rename = "answered")]
    Answered,
    #[serde(rename = "failed")]
    Failed,
}

impl CauseAskState {
    pub const ALL: [CauseAskState; 3] = [
        CauseAskState::Asked,
        CauseAskState::Answered,
        CauseAskState::Failed,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            CauseAskState::Asked => "asked",
            CauseAskState::Answered => "answered",
            CauseAskState::Failed => "failed",
        }
    }
}

/// DESIGN.md §27.14 `CauseAsk`: what became of the person's last `hold_ask_ai` on a held card.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CauseAsk {
    pub state: CauseAskState,
    #[serde(serialize_with = "crate::json::finite")]
    pub asked_at: f64,
    /// The answer, when `state` is `answered`. Its `suggested_hint` goes nowhere by itself: the
    /// person sends it, changed or not, with `hold_retry_hint`.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub explain: Option<CauseExplain>,
    /// A `cause_ask.*` line, when `state` is `failed`.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub failed: Option<MessageRef>,
}

/// DESIGN.md §27.14 `AttemptMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum AttemptMode {
    #[serde(rename = "normal")]
    Normal,
    #[serde(rename = "premise_review")]
    PremiseReview,
    #[serde(rename = "arena")]
    Arena,
}

impl AttemptMode {
    pub const ALL: [AttemptMode; 3] = [
        AttemptMode::Normal,
        AttemptMode::PremiseReview,
        AttemptMode::Arena,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            AttemptMode::Normal => "normal",
            AttemptMode::PremiseReview => "premise_review",
            AttemptMode::Arena => "arena",
        }
    }
}

/// DESIGN.md §27.14 `Counterexample`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counterexample {
    pub argv: Vec<String>,
    pub observed: DisplayText,
    pub required: DisplayText,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub reproduced: Option<bool>,
}

/// DESIGN.md §27.14 `PremiseBroken`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PremiseBroken {
    pub premise: DisplayText,
    pub evidence: DisplayText,
    pub proposal: DisplayText,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub counterexample: Option<Counterexample>,
    pub weakens_acceptance: bool,
}

/// DESIGN.md §27.14 `ArenaScore`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArenaScore {
    pub criterion: DisplayText,
    pub scores: (i64, i64),
}

/// DESIGN.md §27.14 `ArenaOutcome`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArenaOutcome {
    pub goal_id: String,
    pub card_id: String,
    pub question: DisplayText,
    pub attempt_ids: (String, String),
    pub bundle_ids: (String, String),
    pub rubric: Vec<ArenaScore>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub judge: Option<ModelInfo>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub winner: Option<i64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub by: Option<String>,
    pub graft: Vec<DisplayText>,
}
