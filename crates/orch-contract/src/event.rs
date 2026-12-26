//! DESIGN.md §27.6. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.6 `UxEventBody`: tagged by `kind`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
#[non_exhaustive]
pub enum UxEventBody {
    #[serde(rename = "heartbeat")]
    Heartbeat {},
    #[serde(rename = "resync_required")]
    ResyncRequired { reason: String },
    #[serde(rename = "engine_health")]
    EngineHealth { engine: EngineHealth },
    #[serde(rename = "modes_changed")]
    ModesChanged { modes: Modes },
    #[serde(rename = "orchestration")]
    Orchestration { orchestration: OrchestrationView },
    #[serde(rename = "counters")]
    Counters { counters: Counters },
    #[serde(rename = "limits")]
    Limits { limits: Vec<LimitRow> },
    #[serde(rename = "limit_upsert")]
    LimitUpsert { limit: LimitRow },
    /// All rows of `Snapshot.places` at once. Added after the contract was fixed: a peer of
    /// another version gets a `resync_required` instead ([`crate::trim_for_older`]).
    #[serde(rename = "places")]
    Places { places: Vec<PlaceRow> },
    #[serde(rename = "goal_upsert")]
    GoalUpsert { goal: GoalRow },
    #[serde(rename = "goal_phase")]
    GoalPhase {
        goal_id: String,
        phase: GoalPhase,
        prev: GoalPhase,
    },
    #[serde(rename = "card_upsert")]
    CardUpsert { card: CardRow },
    #[serde(rename = "card_removed")]
    CardRemoved { card_id: String },
    #[serde(rename = "activity")]
    Activity {
        card_id: String,
        attempt_id: String,
        line: ActivityLine,
    },
    #[serde(rename = "todo_upsert")]
    TodoUpsert { item: TodoItem },
    #[serde(rename = "todo_removed")]
    TodoRemoved { item_id: String },
    #[serde(rename = "phase0_update")]
    Phase0Update { session: Phase0Session },
    #[serde(rename = "countdown")]
    Countdown {
        goal_id: String,
        purpose: String,
        #[serde(
            serialize_with = "crate::json::finite_opt",
            deserialize_with = "crate::json::nullable"
        )]
        deadline_at: Option<f64>,
    },
    #[serde(rename = "prepare_progress")]
    PrepareProgress {
        goal_id: String,
        step: PrepareStep,
        status: StepStatus,
        #[serde(deserialize_with = "crate::json::nullable")]
        detail: Option<MessageRef>,
        /// The whole of `PrepareProgress.suites_left_out`. `None`: as it was. Added after the
        /// contract was fixed (§27.1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suites_left_out: Option<Vec<SuiteLeftOut>>,
    },
    #[serde(rename = "receipt")]
    Receipt {
        receipt_id: String,
        goal_id: String,
        state: String,
        affected_cards: Vec<String>,
        message: MessageRef,
    },
    #[serde(rename = "m1_preview_ready")]
    M1PreviewReady {
        goal_id: String,
        preview: PreviewInfo,
    },
    #[serde(rename = "briefing_ready")]
    BriefingReady {
        briefing_id: String,
        scope: BriefingScope,
        #[serde(deserialize_with = "crate::json::nullable")]
        goal_id: Option<String>,
    },
    #[serde(rename = "merged")]
    Merged {
        merge_id: String,
        card_id: String,
        goal_id: String,
        repo_id: String,
        short_sha: String,
    },
    #[serde(rename = "landing")]
    Landing {
        goal_id: String,
        landing_seq: i64,
        target: LandingTarget,
        state: LandingStateKind,
    },
    #[serde(rename = "undo")]
    Undo {
        goal_id: String,
        merge_id: String,
        state: String,
    },
    #[serde(rename = "banner")]
    Banner { banner: Banner },
    #[serde(rename = "proof_ready")]
    ProofReady {
        goal_id: String,
        milestone: Milestone,
        bundle_id: String,
        #[serde(deserialize_with = "crate::json::nullable")]
        card_id: Option<String>,
    },
    #[serde(rename = "lesson_suggested")]
    LessonSuggested { lesson_id: String },
    #[serde(rename = "premise_review_started")]
    PremiseReviewStarted { card_id: String, attempt_id: String },
    #[serde(rename = "arena_started")]
    ArenaStarted {
        goal_id: String,
        card_id: String,
        attempt_ids: (String, String),
    },
    #[serde(rename = "arena_decided")]
    ArenaDecided {
        goal_id: String,
        card_id: String,
        #[serde(deserialize_with = "crate::json::nullable")]
        winner: Option<i64>,
        #[serde(deserialize_with = "crate::json::nullable")]
        by: Option<String>,
        #[serde(deserialize_with = "crate::json::nullable")]
        graft_card_id: Option<String>,
    },
}

/// DESIGN.md §27.6 `UxEvent`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UxEvent {
    pub run_id: String,
    pub seq: i64,
    #[serde(serialize_with = "crate::json::finite")]
    pub at: f64,
    pub body: UxEventBody,
}
