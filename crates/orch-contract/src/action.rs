//! DESIGN.md §27.5. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.5 `ActionRequest`. `Serialize`, `new` and the rule both ways are in `rules.rs`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, try_from = "ActionRequestWire")]
pub struct ActionRequest {
    pub request_id: String,
    pub action: ActionKind,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub item_id: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub target: Option<TargetRef>,
    pub params: ActionParams,
    pub expect: Expect,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActionRequestWire {
    pub(crate) request_id: String,
    pub(crate) action: ActionKind,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub(crate) item_id: Option<String>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub(crate) target: Option<TargetRef>,
    pub(crate) params: ActionParams,
    pub(crate) expect: Expect,
}

/// DESIGN.md §27.5 `BlueprintRef`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlueprintRef {
    pub goal_id: String,
    pub version: i64,
    pub hash: String,
}

/// DESIGN.md §27.5 `Expect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    #[serde(default)]
    pub snapshot_seq: Option<i64>,
    #[serde(default)]
    pub item_version: Option<i64>,
    #[serde(default)]
    pub blueprint: Option<BlueprintRef>,
    #[serde(default)]
    pub merge_id: Option<String>,
}

/// DESIGN.md §27.5 `ActionStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ActionStatus {
    #[serde(rename = "done")]
    Done,
    #[serde(rename = "accepted")]
    Accepted,
    #[serde(rename = "rejected")]
    Rejected,
    #[serde(rename = "stale")]
    Stale,
    #[serde(rename = "needs_confirm")]
    NeedsConfirm,
}

impl ActionStatus {
    pub const ALL: [ActionStatus; 5] = [
        ActionStatus::Done,
        ActionStatus::Accepted,
        ActionStatus::Rejected,
        ActionStatus::Stale,
        ActionStatus::NeedsConfirm,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ActionStatus::Done => "done",
            ActionStatus::Accepted => "accepted",
            ActionStatus::Rejected => "rejected",
            ActionStatus::Stale => "stale",
            ActionStatus::NeedsConfirm => "needs_confirm",
        }
    }
}

/// DESIGN.md §27.5 `Receipt`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub receipt_id: String,
    pub message: MessageRef,
}

/// DESIGN.md §27.5 `ActionError`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionError {
    pub code: String,
    pub message: MessageRef,
}

/// DESIGN.md §27.5 `ConfirmChallenge`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmChallenge {
    pub challenge_id: String,
    pub op: ActionKind,
    pub op_label: MessageRef,
    pub human_only: bool,
    #[serde(serialize_with = "crate::json::finite")]
    pub expires_at: f64,
}

/// DESIGN.md §27.5 `ActionResponse`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionResponse {
    pub request_id: String,
    pub status: ActionStatus,
    #[serde(default)]
    pub receipt: Option<Receipt>,
    #[serde(default)]
    pub error: Option<ActionError>,
    #[serde(default)]
    pub challenge: Option<ConfirmChallenge>,
    #[serde(default)]
    pub effects: Vec<TargetRef>,
    #[serde(default)]
    pub result: Option<ActionResult>,
}

/// DESIGN.md §27.5 `ActionKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum ActionKind {
    #[serde(rename = "phase0_start")]
    Phase0Start,
    #[serde(rename = "phase0_answer")]
    Phase0Answer,
    #[serde(rename = "phase0_questions_done")]
    Phase0QuestionsDone,
    #[serde(rename = "phase0_cancel")]
    Phase0Cancel,
    #[serde(rename = "goal_set_approval_mode")]
    GoalSetApprovalMode,
    #[serde(rename = "blueprint_confirm")]
    BlueprintConfirm,
    #[serde(rename = "blueprint_revise")]
    BlueprintRevise,
    #[serde(rename = "blueprint_export")]
    BlueprintExport,
    #[serde(rename = "blueprint_replace")]
    BlueprintReplace,
    #[serde(rename = "blueprint_set")]
    BlueprintSet,
    #[serde(rename = "blueprint_set_playbook")]
    BlueprintSetPlaybook,
    #[serde(rename = "blueprint_cancel")]
    BlueprintCancel,
    #[serde(rename = "prepare_retry")]
    PrepareRetry,
    #[serde(rename = "prepare_fix_auto")]
    PrepareFixAuto,
    #[serde(rename = "prepare_back_to_blueprint")]
    PrepareBackToBlueprint,
    #[serde(rename = "prepare_cancel")]
    PrepareCancel,
    #[serde(rename = "launch_now")]
    LaunchNow,
    #[serde(rename = "launch_hold")]
    LaunchHold,
    #[serde(rename = "launch_seed_only")]
    LaunchSeedOnly,
    #[serde(rename = "launch_revise")]
    LaunchRevise,
    #[serde(rename = "launch_replace_cards")]
    LaunchReplaceCards,
    #[serde(rename = "feedback_submit")]
    FeedbackSubmit,
    #[serde(rename = "package_decide")]
    PackageDecide,
    #[serde(rename = "skills_confirm")]
    SkillsConfirm,
    #[serde(rename = "lesson_accept")]
    LessonAccept,
    #[serde(rename = "lesson_dismiss")]
    LessonDismiss,
    #[serde(rename = "proof_open")]
    ProofOpen,
    #[serde(rename = "proof_rerun")]
    ProofRerun,
    #[serde(rename = "proof_fix_card")]
    ProofFixCard,
    #[serde(rename = "arena_pick")]
    ArenaPick,
    #[serde(rename = "arena_drop_graft")]
    ArenaDropGraft,
    #[serde(rename = "one_way_approve")]
    OneWayApprove,
    #[serde(rename = "one_way_hold")]
    OneWayHold,
    #[serde(rename = "hillclimb_decide")]
    HillclimbDecide,
    #[serde(rename = "hold_retry_hint")]
    HoldRetryHint,
    #[serde(rename = "hold_retry_route")]
    HoldRetryRoute,
    #[serde(rename = "hold_edit_card")]
    HoldEditCard,
    #[serde(rename = "hold_accept_replan")]
    HoldAcceptReplan,
    #[serde(rename = "hold_skip_card")]
    HoldSkipCard,
    #[serde(rename = "hold_open_workspace")]
    HoldOpenWorkspace,
    #[serde(rename = "hold_workspace_done")]
    HoldWorkspaceDone,
    #[serde(rename = "landing_apply")]
    LandingApply,
    #[serde(rename = "se4_decide")]
    Se4Decide,
    #[serde(rename = "undo_last_merge")]
    UndoLastMerge,
    #[serde(rename = "goal_followup")]
    GoalFollowup,
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "pause")]
    Pause,
    #[serde(rename = "resume")]
    Resume,
    #[serde(rename = "recovery_resume")]
    RecoveryResume,
    #[serde(rename = "exit_choice")]
    ExitChoice,
    #[serde(rename = "settings_set")]
    SettingsSet,
    #[serde(rename = "settings_promote")]
    SettingsPromote,
    #[serde(rename = "cred_connect")]
    CredConnect,
    #[serde(rename = "cli_recheck")]
    CliRecheck,
    #[serde(rename = "offering_enable")]
    OfferingEnable,
    #[serde(rename = "offering_disable")]
    OfferingDisable,
    #[serde(rename = "control_apply")]
    ControlApply,
    #[serde(rename = "briefing_mark_read")]
    BriefingMarkRead,
    #[serde(rename = "todo_dismiss")]
    TodoDismiss,
    #[serde(rename = "confirm")]
    Confirm,
    #[serde(rename = "hold_ask_ai")]
    HoldAskAi,
    #[serde(rename = "card_set_model")]
    CardSetModel,
    #[serde(rename = "goal_set_models")]
    GoalSetModels,
    #[serde(rename = "undo_goal")]
    UndoGoal,
    #[serde(rename = "skill_set_excluded")]
    SkillSetExcluded,
    #[serde(rename = "settings_set_list")]
    SettingsSetList,
    #[serde(rename = "settings_pin")]
    SettingsPin,
    #[serde(rename = "blueprint_hold")]
    BlueprintHold,
    #[serde(rename = "goal_cancel")]
    GoalCancel,
    #[serde(rename = "goal_accept_single_judge")]
    GoalAcceptSingleJudge,
    #[serde(rename = "hold_retry_group")]
    HoldRetryGroup,
    #[serde(rename = "card_start")]
    CardStart,
}

impl ActionKind {
    pub const ALL: [ActionKind; 72] = [
        ActionKind::Phase0Start,
        ActionKind::Phase0Answer,
        ActionKind::Phase0QuestionsDone,
        ActionKind::Phase0Cancel,
        ActionKind::GoalSetApprovalMode,
        ActionKind::BlueprintConfirm,
        ActionKind::BlueprintRevise,
        ActionKind::BlueprintExport,
        ActionKind::BlueprintReplace,
        ActionKind::BlueprintSet,
        ActionKind::BlueprintSetPlaybook,
        ActionKind::BlueprintCancel,
        ActionKind::PrepareRetry,
        ActionKind::PrepareFixAuto,
        ActionKind::PrepareBackToBlueprint,
        ActionKind::PrepareCancel,
        ActionKind::LaunchNow,
        ActionKind::LaunchHold,
        ActionKind::LaunchSeedOnly,
        ActionKind::LaunchRevise,
        ActionKind::LaunchReplaceCards,
        ActionKind::FeedbackSubmit,
        ActionKind::PackageDecide,
        ActionKind::SkillsConfirm,
        ActionKind::LessonAccept,
        ActionKind::LessonDismiss,
        ActionKind::ProofOpen,
        ActionKind::ProofRerun,
        ActionKind::ProofFixCard,
        ActionKind::ArenaPick,
        ActionKind::ArenaDropGraft,
        ActionKind::OneWayApprove,
        ActionKind::OneWayHold,
        ActionKind::HillclimbDecide,
        ActionKind::HoldRetryHint,
        ActionKind::HoldRetryRoute,
        ActionKind::HoldEditCard,
        ActionKind::HoldAcceptReplan,
        ActionKind::HoldSkipCard,
        ActionKind::HoldOpenWorkspace,
        ActionKind::HoldWorkspaceDone,
        ActionKind::LandingApply,
        ActionKind::Se4Decide,
        ActionKind::UndoLastMerge,
        ActionKind::GoalFollowup,
        ActionKind::Stop,
        ActionKind::Pause,
        ActionKind::Resume,
        ActionKind::RecoveryResume,
        ActionKind::ExitChoice,
        ActionKind::SettingsSet,
        ActionKind::SettingsPromote,
        ActionKind::CredConnect,
        ActionKind::CliRecheck,
        ActionKind::OfferingEnable,
        ActionKind::OfferingDisable,
        ActionKind::ControlApply,
        ActionKind::BriefingMarkRead,
        ActionKind::TodoDismiss,
        ActionKind::Confirm,
        ActionKind::HoldAskAi,
        ActionKind::CardSetModel,
        ActionKind::GoalSetModels,
        ActionKind::UndoGoal,
        ActionKind::SkillSetExcluded,
        ActionKind::SettingsSetList,
        ActionKind::SettingsPin,
        ActionKind::BlueprintHold,
        ActionKind::GoalCancel,
        ActionKind::GoalAcceptSingleJudge,
        ActionKind::HoldRetryGroup,
        ActionKind::CardStart,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            ActionKind::Phase0Start => "phase0_start",
            ActionKind::Phase0Answer => "phase0_answer",
            ActionKind::Phase0QuestionsDone => "phase0_questions_done",
            ActionKind::Phase0Cancel => "phase0_cancel",
            ActionKind::GoalSetApprovalMode => "goal_set_approval_mode",
            ActionKind::BlueprintConfirm => "blueprint_confirm",
            ActionKind::BlueprintRevise => "blueprint_revise",
            ActionKind::BlueprintExport => "blueprint_export",
            ActionKind::BlueprintReplace => "blueprint_replace",
            ActionKind::BlueprintSet => "blueprint_set",
            ActionKind::BlueprintSetPlaybook => "blueprint_set_playbook",
            ActionKind::BlueprintCancel => "blueprint_cancel",
            ActionKind::PrepareRetry => "prepare_retry",
            ActionKind::PrepareFixAuto => "prepare_fix_auto",
            ActionKind::PrepareBackToBlueprint => "prepare_back_to_blueprint",
            ActionKind::PrepareCancel => "prepare_cancel",
            ActionKind::LaunchNow => "launch_now",
            ActionKind::LaunchHold => "launch_hold",
            ActionKind::LaunchSeedOnly => "launch_seed_only",
            ActionKind::LaunchRevise => "launch_revise",
            ActionKind::LaunchReplaceCards => "launch_replace_cards",
            ActionKind::FeedbackSubmit => "feedback_submit",
            ActionKind::PackageDecide => "package_decide",
            ActionKind::SkillsConfirm => "skills_confirm",
            ActionKind::LessonAccept => "lesson_accept",
            ActionKind::LessonDismiss => "lesson_dismiss",
            ActionKind::ProofOpen => "proof_open",
            ActionKind::ProofRerun => "proof_rerun",
            ActionKind::ProofFixCard => "proof_fix_card",
            ActionKind::ArenaPick => "arena_pick",
            ActionKind::ArenaDropGraft => "arena_drop_graft",
            ActionKind::OneWayApprove => "one_way_approve",
            ActionKind::OneWayHold => "one_way_hold",
            ActionKind::HillclimbDecide => "hillclimb_decide",
            ActionKind::HoldRetryHint => "hold_retry_hint",
            ActionKind::HoldRetryRoute => "hold_retry_route",
            ActionKind::HoldEditCard => "hold_edit_card",
            ActionKind::HoldAcceptReplan => "hold_accept_replan",
            ActionKind::HoldSkipCard => "hold_skip_card",
            ActionKind::HoldOpenWorkspace => "hold_open_workspace",
            ActionKind::HoldWorkspaceDone => "hold_workspace_done",
            ActionKind::LandingApply => "landing_apply",
            ActionKind::Se4Decide => "se4_decide",
            ActionKind::UndoLastMerge => "undo_last_merge",
            ActionKind::GoalFollowup => "goal_followup",
            ActionKind::Stop => "stop",
            ActionKind::Pause => "pause",
            ActionKind::Resume => "resume",
            ActionKind::RecoveryResume => "recovery_resume",
            ActionKind::ExitChoice => "exit_choice",
            ActionKind::SettingsSet => "settings_set",
            ActionKind::SettingsPromote => "settings_promote",
            ActionKind::CredConnect => "cred_connect",
            ActionKind::CliRecheck => "cli_recheck",
            ActionKind::OfferingEnable => "offering_enable",
            ActionKind::OfferingDisable => "offering_disable",
            ActionKind::ControlApply => "control_apply",
            ActionKind::BriefingMarkRead => "briefing_mark_read",
            ActionKind::TodoDismiss => "todo_dismiss",
            ActionKind::Confirm => "confirm",
            ActionKind::HoldAskAi => "hold_ask_ai",
            ActionKind::CardSetModel => "card_set_model",
            ActionKind::GoalSetModels => "goal_set_models",
            ActionKind::UndoGoal => "undo_goal",
            ActionKind::SkillSetExcluded => "skill_set_excluded",
            ActionKind::SettingsSetList => "settings_set_list",
            ActionKind::SettingsPin => "settings_pin",
            ActionKind::BlueprintHold => "blueprint_hold",
            ActionKind::GoalCancel => "goal_cancel",
            ActionKind::GoalAcceptSingleJudge => "goal_accept_single_judge",
            ActionKind::HoldRetryGroup => "hold_retry_group",
            ActionKind::CardStart => "card_start",
        }
    }
}

/// DESIGN.md §27.5 `ActionParams`: tagged by `kind`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
#[non_exhaustive]
pub enum ActionParams {
    #[serde(rename = "phase0_start")]
    Phase0Start {
        text: String,
        attachments: Vec<AttachmentIn>,
        folder_choice: String,
        #[serde(default)]
        approval_mode: Option<ApprovalMode>,
    },
    #[serde(rename = "phase0_answer")]
    Phase0Answer {
        question_id: String,
        choice: AnswerChoice,
        #[serde(default)]
        free_text: Option<String>,
    },
    #[serde(rename = "phase0_questions_done")]
    Phase0QuestionsDone {},
    #[serde(rename = "phase0_cancel")]
    Phase0Cancel {},
    #[serde(rename = "goal_set_approval_mode")]
    GoalSetApprovalMode { goal_id: String, mode: ApprovalMode },
    #[serde(rename = "blueprint_confirm")]
    BlueprintConfirm {},
    #[serde(rename = "blueprint_revise")]
    BlueprintRevise { text: String },
    #[serde(rename = "blueprint_export")]
    BlueprintExport {},
    #[serde(rename = "blueprint_replace")]
    BlueprintReplace {
        base_version: i64,
        toml: String,
        markdown: String,
    },
    #[serde(rename = "blueprint_set")]
    BlueprintSet { field: String, value: Scalar },
    #[serde(rename = "blueprint_set_playbook")]
    BlueprintSetPlaybook { playbook: PlaybookKind },
    #[serde(rename = "blueprint_cancel")]
    BlueprintCancel {},
    #[serde(rename = "prepare_retry")]
    PrepareRetry {},
    #[serde(rename = "prepare_fix_auto")]
    PrepareFixAuto {},
    #[serde(rename = "prepare_back_to_blueprint")]
    PrepareBackToBlueprint {},
    #[serde(rename = "prepare_cancel")]
    PrepareCancel {},
    #[serde(rename = "launch_now")]
    LaunchNow {},
    #[serde(rename = "launch_hold")]
    LaunchHold {},
    #[serde(rename = "launch_seed_only")]
    LaunchSeedOnly {},
    #[serde(rename = "launch_revise")]
    LaunchRevise { text: String },
    #[serde(rename = "launch_replace_cards")]
    LaunchReplaceCards {
        cards_json: String,
        /// `CardSpecView.hash` of the text the person started from: other cards by now are
        /// `stale`. Added after the contract was fixed, as are `base_hash` of `hold_edit_card`
        /// and `branch` of `landing_apply`: only for an engine of this version (§27.1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_hash: Option<String>,
    },
    #[serde(rename = "feedback_submit")]
    FeedbackSubmit { goal_id: String, text: String },
    #[serde(rename = "package_decide")]
    PackageDecide {
        request_id: String,
        decision: String,
    },
    #[serde(rename = "skills_confirm")]
    SkillsConfirm {
        skill_ids: Vec<String>,
        sha256s: Vec<String>,
    },
    #[serde(rename = "lesson_accept")]
    LessonAccept { lesson_id: String },
    #[serde(rename = "lesson_dismiss")]
    LessonDismiss { lesson_id: String },
    #[serde(rename = "proof_open")]
    ProofOpen { artifact_id: String },
    #[serde(rename = "proof_rerun")]
    ProofRerun { bundle_id: String },
    #[serde(rename = "proof_fix_card")]
    ProofFixCard { bundle_id: String },
    #[serde(rename = "arena_pick")]
    ArenaPick { goal_id: String, option: i64 },
    #[serde(rename = "arena_drop_graft")]
    ArenaDropGraft { goal_id: String },
    #[serde(rename = "one_way_approve")]
    OneWayApprove { card_id: String },
    #[serde(rename = "one_way_hold")]
    OneWayHold { card_id: String },
    #[serde(rename = "hillclimb_decide")]
    HillclimbDecide { goal_id: String, choice: String },
    #[serde(rename = "hold_retry_hint")]
    HoldRetryHint { card_id: String, hint: String },
    #[serde(rename = "hold_retry_route")]
    HoldRetryRoute {
        card_id: String,
        offering_id: String,
    },
    #[serde(rename = "hold_edit_card")]
    HoldEditCard {
        card_id: String,
        card_json: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_hash: Option<String>,
    },
    #[serde(rename = "hold_accept_replan")]
    HoldAcceptReplan { card_id: String },
    #[serde(rename = "hold_skip_card")]
    HoldSkipCard { card_id: String },
    #[serde(rename = "hold_open_workspace")]
    HoldOpenWorkspace { card_id: String },
    #[serde(rename = "hold_workspace_done")]
    HoldWorkspaceDone {
        card_id: String,
        /// What the person wants the next worker and the judge to know, at most
        /// `WORKSPACE_NOTE_MAX_CHARS`. Text of the person, which the engine masks before it
        /// keeps it. Added after the contract was fixed (§27.1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    #[serde(rename = "landing_apply")]
    LandingApply {
        goal_id: String,
        target: LandingTarget,
        /// The branch to land on instead of `orch/<goal>`, for the targets `branch` and
        /// `draft_pr`: the name `brief.landing.branch_moved` suggested.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    #[serde(rename = "se4_decide")]
    Se4Decide { item_id: String, decision: String },
    #[serde(rename = "undo_last_merge")]
    UndoLastMerge {
        #[serde(deserialize_with = "crate::json::nullable")]
        goal_id: Option<String>,
        #[serde(deserialize_with = "crate::json::nullable")]
        repo_id: Option<String>,
    },
    #[serde(rename = "goal_followup")]
    GoalFollowup { goal_id: String },
    #[serde(rename = "stop")]
    Stop {
        scope: String,
        #[serde(default)]
        target: Option<String>,
    },
    #[serde(rename = "pause")]
    Pause {
        scope: String,
        #[serde(default)]
        target: Option<String>,
    },
    #[serde(rename = "resume")]
    Resume {
        scope: String,
        #[serde(default)]
        target: Option<String>,
    },
    #[serde(rename = "recovery_resume")]
    RecoveryResume { goal_ids: Vec<String> },
    #[serde(rename = "exit_choice")]
    ExitChoice { choice: String },
    #[serde(rename = "settings_set")]
    SettingsSet { key: SettingKey, value: Scalar },
    #[serde(rename = "settings_promote")]
    SettingsPromote { step: PromoteStep },
    #[serde(rename = "cred_connect")]
    CredConnect { harness: String },
    #[serde(rename = "cli_recheck")]
    CliRecheck { harness: String },
    #[serde(rename = "offering_enable")]
    OfferingEnable { offering_id: String },
    #[serde(rename = "offering_disable")]
    OfferingDisable { offering_id: String },
    #[serde(rename = "control_apply")]
    ControlApply { plan_hash: String },
    #[serde(rename = "briefing_mark_read")]
    BriefingMarkRead { briefing_id: String },
    #[serde(rename = "todo_dismiss")]
    TodoDismiss { item_id: String },
    #[serde(rename = "confirm")]
    Confirm { challenge_id: String },
    #[serde(rename = "hold_ask_ai")]
    HoldAskAi { card_id: String },
    #[serde(rename = "card_set_model")]
    CardSetModel {
        card_id: String,
        offering_id: String,
    },
    #[serde(rename = "goal_set_models")]
    GoalSetModels {
        goal_id: String,
        r#override: GoalModelOverride,
    },
    #[serde(rename = "undo_goal")]
    UndoGoal { goal_id: String },
    #[serde(rename = "skill_set_excluded")]
    SkillSetExcluded { skill_id: String, excluded: bool },
    /// §27.5: a list key's whole new value, distinct option values; `[]` clears it.
    #[serde(rename = "settings_set_list")]
    SettingsSetList {
        key: SettingKey,
        values: Vec<String>,
    },
    /// §27.5: one map entry of `parser.pins`. `None` unpins the role; the key is required, so a
    /// request that leaves it out does not unpin by accident.
    #[serde(rename = "settings_pin")]
    SettingsPin {
        role: String,
        #[serde(deserialize_with = "crate::json::nullable")]
        offering_id: Option<String>,
    },
    /// Stops the `Auto` countdown of the blueprint of `goal_id`; the person confirms it then.
    /// The one action of screens 0 to 3 whose goal is named here and not by `target`: `target` may
    /// be left out, and one that names another goal is refused (`bad_request`, §27.5).
    #[serde(rename = "blueprint_hold")]
    BlueprintHold { goal_id: String },
    /// Ends a goal that has left screens 0 to 3: what is not merged stops, what is merged stays.
    #[serde(rename = "goal_cancel")]
    GoalCancel { goal_id: String },
    /// Lets one model write and judge this goal (`GoalRow.single_judge`, §23.1).
    #[serde(rename = "goal_accept_single_judge")]
    GoalAcceptSingleJudge { goal_id: String },
    /// Tries the held cards of one row (`TodoItem.covers`) again. All of them or none: a card that
    /// is no longer held for that cause makes the request `stale`.
    #[serde(rename = "hold_retry_group")]
    HoldRetryGroup { card_ids: Vec<String> },
    /// Start one card without a goal: no questions, design or plan. `card_json` is the card in
    /// the form of `hold_edit_card`, the other two are those of `phase0_start`. The engine makes a
    /// goal of this one card (`GoalOrigin::SingleCard`) and names it in `ActionResult::Goal`; its
    /// checks, its tests and the judgment by another model stay as for any card.
    #[serde(rename = "card_start")]
    CardStart {
        card_json: String,
        folder_choice: String,
        #[serde(default)]
        approval_mode: Option<ApprovalMode>,
    },
}

impl ActionParams {
    /// The most characters of `HoldWorkspaceDone.note`, as of a hint.
    pub const WORKSPACE_NOTE_MAX_CHARS: usize = 2000;

    /// The action these params belong to (their `kind` tag).
    pub const fn action(&self) -> ActionKind {
        match self {
            ActionParams::Phase0Start { .. } => ActionKind::Phase0Start,
            ActionParams::Phase0Answer { .. } => ActionKind::Phase0Answer,
            ActionParams::Phase0QuestionsDone { .. } => ActionKind::Phase0QuestionsDone,
            ActionParams::Phase0Cancel { .. } => ActionKind::Phase0Cancel,
            ActionParams::GoalSetApprovalMode { .. } => ActionKind::GoalSetApprovalMode,
            ActionParams::BlueprintConfirm { .. } => ActionKind::BlueprintConfirm,
            ActionParams::BlueprintRevise { .. } => ActionKind::BlueprintRevise,
            ActionParams::BlueprintExport { .. } => ActionKind::BlueprintExport,
            ActionParams::BlueprintReplace { .. } => ActionKind::BlueprintReplace,
            ActionParams::BlueprintSet { .. } => ActionKind::BlueprintSet,
            ActionParams::BlueprintSetPlaybook { .. } => ActionKind::BlueprintSetPlaybook,
            ActionParams::BlueprintCancel { .. } => ActionKind::BlueprintCancel,
            ActionParams::PrepareRetry { .. } => ActionKind::PrepareRetry,
            ActionParams::PrepareFixAuto { .. } => ActionKind::PrepareFixAuto,
            ActionParams::PrepareBackToBlueprint { .. } => ActionKind::PrepareBackToBlueprint,
            ActionParams::PrepareCancel { .. } => ActionKind::PrepareCancel,
            ActionParams::LaunchNow { .. } => ActionKind::LaunchNow,
            ActionParams::LaunchHold { .. } => ActionKind::LaunchHold,
            ActionParams::LaunchSeedOnly { .. } => ActionKind::LaunchSeedOnly,
            ActionParams::LaunchRevise { .. } => ActionKind::LaunchRevise,
            ActionParams::LaunchReplaceCards { .. } => ActionKind::LaunchReplaceCards,
            ActionParams::FeedbackSubmit { .. } => ActionKind::FeedbackSubmit,
            ActionParams::PackageDecide { .. } => ActionKind::PackageDecide,
            ActionParams::SkillsConfirm { .. } => ActionKind::SkillsConfirm,
            ActionParams::LessonAccept { .. } => ActionKind::LessonAccept,
            ActionParams::LessonDismiss { .. } => ActionKind::LessonDismiss,
            ActionParams::ProofOpen { .. } => ActionKind::ProofOpen,
            ActionParams::ProofRerun { .. } => ActionKind::ProofRerun,
            ActionParams::ProofFixCard { .. } => ActionKind::ProofFixCard,
            ActionParams::ArenaPick { .. } => ActionKind::ArenaPick,
            ActionParams::ArenaDropGraft { .. } => ActionKind::ArenaDropGraft,
            ActionParams::OneWayApprove { .. } => ActionKind::OneWayApprove,
            ActionParams::OneWayHold { .. } => ActionKind::OneWayHold,
            ActionParams::HillclimbDecide { .. } => ActionKind::HillclimbDecide,
            ActionParams::HoldRetryHint { .. } => ActionKind::HoldRetryHint,
            ActionParams::HoldRetryRoute { .. } => ActionKind::HoldRetryRoute,
            ActionParams::HoldEditCard { .. } => ActionKind::HoldEditCard,
            ActionParams::HoldAcceptReplan { .. } => ActionKind::HoldAcceptReplan,
            ActionParams::HoldSkipCard { .. } => ActionKind::HoldSkipCard,
            ActionParams::HoldOpenWorkspace { .. } => ActionKind::HoldOpenWorkspace,
            ActionParams::HoldWorkspaceDone { .. } => ActionKind::HoldWorkspaceDone,
            ActionParams::LandingApply { .. } => ActionKind::LandingApply,
            ActionParams::Se4Decide { .. } => ActionKind::Se4Decide,
            ActionParams::UndoLastMerge { .. } => ActionKind::UndoLastMerge,
            ActionParams::GoalFollowup { .. } => ActionKind::GoalFollowup,
            ActionParams::Stop { .. } => ActionKind::Stop,
            ActionParams::Pause { .. } => ActionKind::Pause,
            ActionParams::Resume { .. } => ActionKind::Resume,
            ActionParams::RecoveryResume { .. } => ActionKind::RecoveryResume,
            ActionParams::ExitChoice { .. } => ActionKind::ExitChoice,
            ActionParams::SettingsSet { .. } => ActionKind::SettingsSet,
            ActionParams::SettingsPromote { .. } => ActionKind::SettingsPromote,
            ActionParams::CredConnect { .. } => ActionKind::CredConnect,
            ActionParams::CliRecheck { .. } => ActionKind::CliRecheck,
            ActionParams::OfferingEnable { .. } => ActionKind::OfferingEnable,
            ActionParams::OfferingDisable { .. } => ActionKind::OfferingDisable,
            ActionParams::ControlApply { .. } => ActionKind::ControlApply,
            ActionParams::BriefingMarkRead { .. } => ActionKind::BriefingMarkRead,
            ActionParams::TodoDismiss { .. } => ActionKind::TodoDismiss,
            ActionParams::Confirm { .. } => ActionKind::Confirm,
            ActionParams::HoldAskAi { .. } => ActionKind::HoldAskAi,
            ActionParams::CardSetModel { .. } => ActionKind::CardSetModel,
            ActionParams::GoalSetModels { .. } => ActionKind::GoalSetModels,
            ActionParams::UndoGoal { .. } => ActionKind::UndoGoal,
            ActionParams::SkillSetExcluded { .. } => ActionKind::SkillSetExcluded,
            ActionParams::SettingsSetList { .. } => ActionKind::SettingsSetList,
            ActionParams::SettingsPin { .. } => ActionKind::SettingsPin,
            ActionParams::BlueprintHold { .. } => ActionKind::BlueprintHold,
            ActionParams::GoalCancel { .. } => ActionKind::GoalCancel,
            ActionParams::GoalAcceptSingleJudge { .. } => ActionKind::GoalAcceptSingleJudge,
            ActionParams::HoldRetryGroup { .. } => ActionKind::HoldRetryGroup,
            ActionParams::CardStart { .. } => ActionKind::CardStart,
        }
    }
}

/// DESIGN.md §27.5 `ActionResult`: tagged by `kind`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
#[non_exhaustive]
pub enum ActionResult {
    #[serde(rename = "goal")]
    Goal { goal_id: String },
    #[serde(rename = "blueprint_export")]
    BlueprintExport {
        version: i64,
        toml: String,
        markdown: String,
    },
    #[serde(rename = "violations")]
    Violations { violations: Vec<Violation> },
    #[serde(rename = "proof_file_path")]
    ProofFilePath { path: String },
    #[serde(rename = "workspace_path")]
    WorkspacePath {
        path: String,
        /// Protected files that the last work had changed and that are back as they were before
        /// it, since an editor runs some of them by itself: repository paths, at most
        /// `PUT_BACK_MAX`. Added after the contract was fixed, as the next two are (§27.1).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        put_back: Option<Vec<String>>,
        /// How many more there are than `put_back` names.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        put_back_left_out: Option<i64>,
        /// Where the person's folder of an earlier attempt is now, with what they wrote in it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        moved_to: Option<String>,
    },
    #[serde(rename = "suspend_command")]
    SuspendCommand { argv: Vec<String>, hint: MessageRef },
    #[serde(rename = "cli_detect")]
    CliDetect { detect: CliDetect },
    #[serde(rename = "promote_guide")]
    PromoteGuide { steps: Vec<PromoteStepState> },
    /// §27.14 `hold_ask_ai` (U27): a view-only answer.
    #[serde(rename = "cause_explain")]
    CauseExplain { explain: CauseExplain },
}

impl ActionResult {
    /// The most paths in `WorkspacePath.put_back`.
    pub const PUT_BACK_MAX: usize = 20;
}

/// DESIGN.md §27.5 `AttachmentIn`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentIn {
    pub name: String,
    pub text: String,
}
