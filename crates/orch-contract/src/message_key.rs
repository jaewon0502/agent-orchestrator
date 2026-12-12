//! DESIGN.md §27.12. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.12 `MessageKey`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum MessageKey {
    #[serde(rename = "todo.resume_all.title")]
    TodoResumeAllTitle,
    #[serde(rename = "todo.resume_pause.title")]
    TodoResumePauseTitle,
    #[serde(rename = "todo.resume_scope.title")]
    TodoResumeScopeTitle,
    #[serde(rename = "todo.unhold.title")]
    TodoUnholdTitle,
    #[serde(rename = "todo.package_request.title")]
    TodoPackageRequestTitle,
    #[serde(rename = "todo.one_way_review.title")]
    TodoOneWayReviewTitle,
    #[serde(rename = "todo.proof_failed.title")]
    TodoProofFailedTitle,
    #[serde(rename = "todo.hillclimb_decision.title")]
    TodoHillclimbDecisionTitle,
    #[serde(rename = "todo.phase0_waiting.title")]
    TodoPhase0WaitingTitle,
    #[serde(rename = "todo.prep_failed.title")]
    TodoPrepFailedTitle,
    #[serde(rename = "todo.plan_failed.title")]
    TodoPlanFailedTitle,
    #[serde(rename = "todo.se4_approval.title")]
    TodoSe4ApprovalTitle,
    #[serde(rename = "todo.se4_unknown.title")]
    TodoSe4UnknownTitle,
    #[serde(rename = "todo.credential_missing.title")]
    TodoCredentialMissingTitle,
    #[serde(rename = "todo.token_age.title")]
    TodoTokenAgeTitle,
    #[serde(rename = "todo.agy_login.title")]
    TodoAgyLoginTitle,
    #[serde(rename = "todo.offering_token.title")]
    TodoOfferingTokenTitle,
    #[serde(rename = "todo.r2_place_missing.title")]
    TodoR2PlaceMissingTitle,
    #[serde(rename = "todo.no_cross_verifier.title")]
    TodoNoCrossVerifierTitle,
    #[serde(rename = "todo.baseline_blocked.title")]
    TodoBaselineBlockedTitle,
    #[serde(rename = "todo.cli_stopped.title")]
    TodoCliStoppedTitle,
    #[serde(rename = "todo.control_apply.title")]
    TodoControlApplyTitle,
    #[serde(rename = "todo.commander_mass_action.title")]
    TodoCommanderMassActionTitle,
    #[serde(rename = "todo.decision_confirm.title")]
    TodoDecisionConfirmTitle,
    #[serde(rename = "todo.daemon_missing.title")]
    TodoDaemonMissingTitle,
    #[serde(rename = "todo.state_root_instructions.title")]
    TodoStateRootInstructionsTitle,
    #[serde(rename = "todo.m1_preview.title")]
    TodoM1PreviewTitle,
    #[serde(rename = "todo.landing_pending.title")]
    TodoLandingPendingTitle,
    #[serde(rename = "todo.briefing_unread.title")]
    TodoBriefingUnreadTitle,
    #[serde(rename = "todo.cli_refused.title")]
    TodoCliRefusedTitle,
    #[serde(rename = "todo.cli_followed.title")]
    TodoCliFollowedTitle,
    #[serde(rename = "todo.skills_confirm.title")]
    TodoSkillsConfirmTitle,
    #[serde(rename = "todo.package_auto_installed.title")]
    TodoPackageAutoInstalledTitle,
    #[serde(rename = "todo.model_plan_changed.title")]
    TodoModelPlanChangedTitle,
    #[serde(rename = "todo.lesson_suggest.title")]
    TodoLessonSuggestTitle,
    #[serde(rename = "todo.arena_result.title")]
    TodoArenaResultTitle,
    #[serde(rename = "action.phase0_start.label")]
    ActionPhase0StartLabel,
    #[serde(rename = "action.phase0_answer.label")]
    ActionPhase0AnswerLabel,
    #[serde(rename = "action.phase0_questions_done.label")]
    ActionPhase0QuestionsDoneLabel,
    #[serde(rename = "action.phase0_cancel.label")]
    ActionPhase0CancelLabel,
    #[serde(rename = "action.goal_set_approval_mode.label")]
    ActionGoalSetApprovalModeLabel,
    #[serde(rename = "action.blueprint_confirm.label")]
    ActionBlueprintConfirmLabel,
    #[serde(rename = "action.blueprint_revise.label")]
    ActionBlueprintReviseLabel,
    #[serde(rename = "action.blueprint_export.label")]
    ActionBlueprintExportLabel,
    #[serde(rename = "action.blueprint_replace.label")]
    ActionBlueprintReplaceLabel,
    #[serde(rename = "action.blueprint_set.label")]
    ActionBlueprintSetLabel,
    #[serde(rename = "action.blueprint_set_playbook.label")]
    ActionBlueprintSetPlaybookLabel,
    #[serde(rename = "action.blueprint_cancel.label")]
    ActionBlueprintCancelLabel,
    #[serde(rename = "action.prepare_retry.label")]
    ActionPrepareRetryLabel,
    #[serde(rename = "action.prepare_fix_auto.label")]
    ActionPrepareFixAutoLabel,
    #[serde(rename = "action.prepare_back_to_blueprint.label")]
    ActionPrepareBackToBlueprintLabel,
    #[serde(rename = "action.prepare_cancel.label")]
    ActionPrepareCancelLabel,
    #[serde(rename = "action.launch_now.label")]
    ActionLaunchNowLabel,
    #[serde(rename = "action.launch_hold.label")]
    ActionLaunchHoldLabel,
    #[serde(rename = "action.launch_seed_only.label")]
    ActionLaunchSeedOnlyLabel,
    #[serde(rename = "action.launch_revise.label")]
    ActionLaunchReviseLabel,
    #[serde(rename = "action.launch_replace_cards.label")]
    ActionLaunchReplaceCardsLabel,
    #[serde(rename = "action.feedback_submit.label")]
    ActionFeedbackSubmitLabel,
    #[serde(rename = "action.package_decide.label")]
    ActionPackageDecideLabel,
    #[serde(rename = "action.skills_confirm.label")]
    ActionSkillsConfirmLabel,
    #[serde(rename = "action.lesson_accept.label")]
    ActionLessonAcceptLabel,
    #[serde(rename = "action.lesson_dismiss.label")]
    ActionLessonDismissLabel,
    #[serde(rename = "action.proof_open.label")]
    ActionProofOpenLabel,
    #[serde(rename = "action.proof_rerun.label")]
    ActionProofRerunLabel,
    #[serde(rename = "action.proof_fix_card.label")]
    ActionProofFixCardLabel,
    #[serde(rename = "action.arena_pick.label")]
    ActionArenaPickLabel,
    #[serde(rename = "action.arena_drop_graft.label")]
    ActionArenaDropGraftLabel,
    #[serde(rename = "action.one_way_approve.label")]
    ActionOneWayApproveLabel,
    #[serde(rename = "action.one_way_hold.label")]
    ActionOneWayHoldLabel,
    #[serde(rename = "action.hillclimb_decide.label")]
    ActionHillclimbDecideLabel,
    #[serde(rename = "action.hold_retry_hint.label")]
    ActionHoldRetryHintLabel,
    #[serde(rename = "action.hold_retry_route.label")]
    ActionHoldRetryRouteLabel,
    #[serde(rename = "action.hold_edit_card.label")]
    ActionHoldEditCardLabel,
    #[serde(rename = "action.hold_accept_replan.label")]
    ActionHoldAcceptReplanLabel,
    #[serde(rename = "action.hold_skip_card.label")]
    ActionHoldSkipCardLabel,
    #[serde(rename = "action.hold_open_workspace.label")]
    ActionHoldOpenWorkspaceLabel,
    #[serde(rename = "action.hold_workspace_done.label")]
    ActionHoldWorkspaceDoneLabel,
    #[serde(rename = "action.landing_apply.label")]
    ActionLandingApplyLabel,
    #[serde(rename = "action.se4_decide.label")]
    ActionSe4DecideLabel,
    #[serde(rename = "action.undo_last_merge.label")]
    ActionUndoLastMergeLabel,
    #[serde(rename = "action.goal_followup.label")]
    ActionGoalFollowupLabel,
    #[serde(rename = "action.stop.label")]
    ActionStopLabel,
    #[serde(rename = "action.pause.label")]
    ActionPauseLabel,
    #[serde(rename = "action.resume.label")]
    ActionResumeLabel,
    #[serde(rename = "action.recovery_resume.label")]
    ActionRecoveryResumeLabel,
    #[serde(rename = "action.exit_choice.label")]
    ActionExitChoiceLabel,
    #[serde(rename = "action.settings_set.label")]
    ActionSettingsSetLabel,
    #[serde(rename = "action.settings_promote.label")]
    ActionSettingsPromoteLabel,
    #[serde(rename = "action.cred_connect.label")]
    ActionCredConnectLabel,
    #[serde(rename = "action.cli_recheck.label")]
    ActionCliRecheckLabel,
    #[serde(rename = "action.offering_enable.label")]
    ActionOfferingEnableLabel,
    #[serde(rename = "action.offering_disable.label")]
    ActionOfferingDisableLabel,
    #[serde(rename = "action.control_apply.label")]
    ActionControlApplyLabel,
    #[serde(rename = "action.briefing_mark_read.label")]
    ActionBriefingMarkReadLabel,
    #[serde(rename = "action.todo_dismiss.label")]
    ActionTodoDismissLabel,
    #[serde(rename = "action.confirm.label")]
    ActionConfirmLabel,
    #[serde(rename = "action.hold_ask_ai.label")]
    ActionHoldAskAiLabel,
    #[serde(rename = "action.card_set_model.label")]
    ActionCardSetModelLabel,
    #[serde(rename = "action.goal_set_models.label")]
    ActionGoalSetModelsLabel,
    #[serde(rename = "action.undo_goal.label")]
    ActionUndoGoalLabel,
    #[serde(rename = "action.skill_set_excluded.label")]
    ActionSkillSetExcludedLabel,
    #[serde(rename = "error.bad_request")]
    ErrorBadRequest,
    #[serde(rename = "error.bad_version")]
    ErrorBadVersion,
    #[serde(rename = "error.too_large")]
    ErrorTooLarge,
    #[serde(rename = "error.secret_detected")]
    ErrorSecretDetected,
    #[serde(rename = "error.denied")]
    ErrorDenied,
    #[serde(rename = "error.readonly")]
    ErrorReadonly,
    #[serde(rename = "error.stop_only")]
    ErrorStopOnly,
    #[serde(rename = "error.challenge_unknown")]
    ErrorChallengeUnknown,
    #[serde(rename = "error.challenge_mismatch")]
    ErrorChallengeMismatch,
    #[serde(rename = "error.not_found")]
    ErrorNotFound,
    #[serde(rename = "error.conflict")]
    ErrorConflict,
    #[serde(rename = "error.refused")]
    ErrorRefused,
    #[serde(rename = "error.busy")]
    ErrorBusy,
    #[serde(rename = "error.internal")]
    ErrorInternal,
    #[serde(rename = "error.confirm_expired")]
    ErrorConfirmExpired,
    #[serde(rename = "prepare.canonical")]
    PrepareCanonical,
    #[serde(rename = "prepare.seed_tree")]
    PrepareSeedTree,
    #[serde(rename = "prepare.environment")]
    PrepareEnvironment,
    #[serde(rename = "prepare.baseline")]
    PrepareBaseline,
    #[serde(rename = "prepare.seed_commit")]
    PrepareSeedCommit,
    #[serde(rename = "prepare.folder_land")]
    PrepareFolderLand,
    #[serde(rename = "setting.approval.default")]
    SettingApprovalDefault,
    #[serde(rename = "setting.run.mode")]
    SettingRunMode,
    #[serde(rename = "setting.quota.human_reserve_pct")]
    SettingQuotaHumanReservePct,
    #[serde(rename = "setting.credits.allow_api_fallback")]
    SettingCreditsAllowApiFallback,
    #[serde(rename = "setting.landing.default")]
    SettingLandingDefault,
    #[serde(rename = "setting.alerts.desktop")]
    SettingAlertsDesktop,
    #[serde(rename = "setting.ui.locale")]
    SettingUiLocale,
    #[serde(rename = "setting.quality.premise_review_after")]
    SettingQualityPremiseReviewAfter,
    #[serde(rename = "setting.quality.verify_share_target")]
    SettingQualityVerifyShareTarget,
    #[serde(rename = "setting.quality.arena")]
    SettingQualityArena,
    #[serde(rename = "setting.seed.guardrails")]
    SettingSeedGuardrails,
    #[serde(rename = "setting.ui.mouse")]
    SettingUiMouse,
    #[serde(rename = "setting.quota.save_order")]
    SettingQuotaSaveOrder,
    #[serde(rename = "setting.credits.api_daily_cap_usd")]
    SettingCreditsApiDailyCapUsd,
    #[serde(rename = "setting.credits.api_use_when")]
    SettingCreditsApiUseWhen,
    #[serde(rename = "setting.skills.auto_scan")]
    SettingSkillsAutoScan,
    #[serde(rename = "setting.parser.enabled")]
    SettingParserEnabled,
    #[serde(rename = "setting.parser.pins")]
    SettingParserPins,
    #[serde(rename = "playbook.feature")]
    PlaybookFeature,
    #[serde(rename = "playbook.prototype")]
    PlaybookPrototype,
    #[serde(rename = "playbook.bugfix")]
    PlaybookBugfix,
    #[serde(rename = "playbook.hillclimb")]
    PlaybookHillclimb,
    #[serde(rename = "playbook.gardening")]
    PlaybookGardening,
    #[serde(rename = "proof.screenshot")]
    ProofScreenshot,
    #[serde(rename = "proof.state_chart")]
    ProofStateChart,
    #[serde(rename = "proof.http_check")]
    ProofHttpCheck,
    #[serde(rename = "proof.dom_check")]
    ProofDomCheck,
    #[serde(rename = "proof.cli_transcript")]
    ProofCliTranscript,
    #[serde(rename = "proof.metric")]
    ProofMetric,
    #[serde(rename = "proof.limit_check")]
    ProofLimitCheck,
    #[serde(rename = "one_way.db_migration.why")]
    OneWayDbMigrationWhy,
    #[serde(rename = "one_way.public_api.why")]
    OneWayPublicApiWhy,
    #[serde(rename = "one_way.dependency_major.why")]
    OneWayDependencyMajorWhy,
    #[serde(rename = "one_way.data_format.why")]
    OneWayDataFormatWhy,
    #[serde(rename = "one_way.auth_permission.why")]
    OneWayAuthPermissionWhy,
    #[serde(rename = "one_way.destructive_data.why")]
    OneWayDestructiveDataWhy,
    #[serde(rename = "one_way.license.why")]
    OneWayLicenseWhy,
    #[serde(rename = "one_way.ci_release.why")]
    OneWayCiReleaseWhy,
    #[serde(rename = "one_way.db_migration.undo")]
    OneWayDbMigrationUndo,
    #[serde(rename = "one_way.public_api.undo")]
    OneWayPublicApiUndo,
    #[serde(rename = "one_way.dependency_major.undo")]
    OneWayDependencyMajorUndo,
    #[serde(rename = "one_way.data_format.undo")]
    OneWayDataFormatUndo,
    #[serde(rename = "one_way.auth_permission.undo")]
    OneWayAuthPermissionUndo,
    #[serde(rename = "one_way.destructive_data.undo")]
    OneWayDestructiveDataUndo,
    #[serde(rename = "one_way.license.undo")]
    OneWayLicenseUndo,
    #[serde(rename = "one_way.ci_release.undo")]
    OneWayCiReleaseUndo,
    #[serde(rename = "lesson.architecture")]
    LessonArchitecture,
    #[serde(rename = "lesson.type_rule")]
    LessonTypeRule,
    #[serde(rename = "lesson.lint_rule")]
    LessonLintRule,
    #[serde(rename = "lesson.test")]
    LessonTest,
}

impl MessageKey {
    pub const ALL: [MessageKey; 172] = [
        MessageKey::TodoResumeAllTitle,
        MessageKey::TodoResumePauseTitle,
        MessageKey::TodoResumeScopeTitle,
        MessageKey::TodoUnholdTitle,
        MessageKey::TodoPackageRequestTitle,
        MessageKey::TodoOneWayReviewTitle,
        MessageKey::TodoProofFailedTitle,
        MessageKey::TodoHillclimbDecisionTitle,
        MessageKey::TodoPhase0WaitingTitle,
        MessageKey::TodoPrepFailedTitle,
        MessageKey::TodoPlanFailedTitle,
        MessageKey::TodoSe4ApprovalTitle,
        MessageKey::TodoSe4UnknownTitle,
        MessageKey::TodoCredentialMissingTitle,
        MessageKey::TodoTokenAgeTitle,
        MessageKey::TodoAgyLoginTitle,
        MessageKey::TodoOfferingTokenTitle,
        MessageKey::TodoR2PlaceMissingTitle,
        MessageKey::TodoNoCrossVerifierTitle,
        MessageKey::TodoBaselineBlockedTitle,
        MessageKey::TodoCliStoppedTitle,
        MessageKey::TodoControlApplyTitle,
        MessageKey::TodoCommanderMassActionTitle,
        MessageKey::TodoDecisionConfirmTitle,
        MessageKey::TodoDaemonMissingTitle,
        MessageKey::TodoStateRootInstructionsTitle,
        MessageKey::TodoM1PreviewTitle,
        MessageKey::TodoLandingPendingTitle,
        MessageKey::TodoBriefingUnreadTitle,
        MessageKey::TodoCliRefusedTitle,
        MessageKey::TodoCliFollowedTitle,
        MessageKey::TodoSkillsConfirmTitle,
        MessageKey::TodoPackageAutoInstalledTitle,
        MessageKey::TodoModelPlanChangedTitle,
        MessageKey::TodoLessonSuggestTitle,
        MessageKey::TodoArenaResultTitle,
        MessageKey::ActionPhase0StartLabel,
        MessageKey::ActionPhase0AnswerLabel,
        MessageKey::ActionPhase0QuestionsDoneLabel,
        MessageKey::ActionPhase0CancelLabel,
        MessageKey::ActionGoalSetApprovalModeLabel,
        MessageKey::ActionBlueprintConfirmLabel,
        MessageKey::ActionBlueprintReviseLabel,
        MessageKey::ActionBlueprintExportLabel,
        MessageKey::ActionBlueprintReplaceLabel,
        MessageKey::ActionBlueprintSetLabel,
        MessageKey::ActionBlueprintSetPlaybookLabel,
        MessageKey::ActionBlueprintCancelLabel,
        MessageKey::ActionPrepareRetryLabel,
        MessageKey::ActionPrepareFixAutoLabel,
        MessageKey::ActionPrepareBackToBlueprintLabel,
        MessageKey::ActionPrepareCancelLabel,
        MessageKey::ActionLaunchNowLabel,
        MessageKey::ActionLaunchHoldLabel,
        MessageKey::ActionLaunchSeedOnlyLabel,
        MessageKey::ActionLaunchReviseLabel,
        MessageKey::ActionLaunchReplaceCardsLabel,
        MessageKey::ActionFeedbackSubmitLabel,
        MessageKey::ActionPackageDecideLabel,
        MessageKey::ActionSkillsConfirmLabel,
        MessageKey::ActionLessonAcceptLabel,
        MessageKey::ActionLessonDismissLabel,
        MessageKey::ActionProofOpenLabel,
        MessageKey::ActionProofRerunLabel,
        MessageKey::ActionProofFixCardLabel,
        MessageKey::ActionArenaPickLabel,
        MessageKey::ActionArenaDropGraftLabel,
        MessageKey::ActionOneWayApproveLabel,
        MessageKey::ActionOneWayHoldLabel,
        MessageKey::ActionHillclimbDecideLabel,
        MessageKey::ActionHoldRetryHintLabel,
        MessageKey::ActionHoldRetryRouteLabel,
        MessageKey::ActionHoldEditCardLabel,
        MessageKey::ActionHoldAcceptReplanLabel,
        MessageKey::ActionHoldSkipCardLabel,
        MessageKey::ActionHoldOpenWorkspaceLabel,
        MessageKey::ActionHoldWorkspaceDoneLabel,
        MessageKey::ActionLandingApplyLabel,
        MessageKey::ActionSe4DecideLabel,
        MessageKey::ActionUndoLastMergeLabel,
        MessageKey::ActionGoalFollowupLabel,
        MessageKey::ActionStopLabel,
        MessageKey::ActionPauseLabel,
        MessageKey::ActionResumeLabel,
        MessageKey::ActionRecoveryResumeLabel,
        MessageKey::ActionExitChoiceLabel,
        MessageKey::ActionSettingsSetLabel,
        MessageKey::ActionSettingsPromoteLabel,
        MessageKey::ActionCredConnectLabel,
        MessageKey::ActionCliRecheckLabel,
        MessageKey::ActionOfferingEnableLabel,
        MessageKey::ActionOfferingDisableLabel,
        MessageKey::ActionControlApplyLabel,
        MessageKey::ActionBriefingMarkReadLabel,
        MessageKey::ActionTodoDismissLabel,
        MessageKey::ActionConfirmLabel,
        MessageKey::ActionHoldAskAiLabel,
        MessageKey::ActionCardSetModelLabel,
        MessageKey::ActionGoalSetModelsLabel,
        MessageKey::ActionUndoGoalLabel,
        MessageKey::ActionSkillSetExcludedLabel,
        MessageKey::ErrorBadRequest,
        MessageKey::ErrorBadVersion,
        MessageKey::ErrorTooLarge,
        MessageKey::ErrorSecretDetected,
        MessageKey::ErrorDenied,
        MessageKey::ErrorReadonly,
        MessageKey::ErrorStopOnly,
        MessageKey::ErrorChallengeUnknown,
        MessageKey::ErrorChallengeMismatch,
        MessageKey::ErrorNotFound,
        MessageKey::ErrorConflict,
        MessageKey::ErrorRefused,
        MessageKey::ErrorBusy,
        MessageKey::ErrorInternal,
        MessageKey::ErrorConfirmExpired,
        MessageKey::PrepareCanonical,
        MessageKey::PrepareSeedTree,
        MessageKey::PrepareEnvironment,
        MessageKey::PrepareBaseline,
        MessageKey::PrepareSeedCommit,
        MessageKey::PrepareFolderLand,
        MessageKey::SettingApprovalDefault,
        MessageKey::SettingRunMode,
        MessageKey::SettingQuotaHumanReservePct,
        MessageKey::SettingCreditsAllowApiFallback,
        MessageKey::SettingLandingDefault,
        MessageKey::SettingAlertsDesktop,
        MessageKey::SettingUiLocale,
        MessageKey::SettingQualityPremiseReviewAfter,
        MessageKey::SettingQualityVerifyShareTarget,
        MessageKey::SettingQualityArena,
        MessageKey::SettingSeedGuardrails,
        MessageKey::SettingUiMouse,
        MessageKey::SettingQuotaSaveOrder,
        MessageKey::SettingCreditsApiDailyCapUsd,
        MessageKey::SettingCreditsApiUseWhen,
        MessageKey::SettingSkillsAutoScan,
        MessageKey::SettingParserEnabled,
        MessageKey::SettingParserPins,
        MessageKey::PlaybookFeature,
        MessageKey::PlaybookPrototype,
        MessageKey::PlaybookBugfix,
        MessageKey::PlaybookHillclimb,
        MessageKey::PlaybookGardening,
        MessageKey::ProofScreenshot,
        MessageKey::ProofStateChart,
        MessageKey::ProofHttpCheck,
        MessageKey::ProofDomCheck,
        MessageKey::ProofCliTranscript,
        MessageKey::ProofMetric,
        MessageKey::ProofLimitCheck,
        MessageKey::OneWayDbMigrationWhy,
        MessageKey::OneWayPublicApiWhy,
        MessageKey::OneWayDependencyMajorWhy,
        MessageKey::OneWayDataFormatWhy,
        MessageKey::OneWayAuthPermissionWhy,
        MessageKey::OneWayDestructiveDataWhy,
        MessageKey::OneWayLicenseWhy,
        MessageKey::OneWayCiReleaseWhy,
        MessageKey::OneWayDbMigrationUndo,
        MessageKey::OneWayPublicApiUndo,
        MessageKey::OneWayDependencyMajorUndo,
        MessageKey::OneWayDataFormatUndo,
        MessageKey::OneWayAuthPermissionUndo,
        MessageKey::OneWayDestructiveDataUndo,
        MessageKey::OneWayLicenseUndo,
        MessageKey::OneWayCiReleaseUndo,
        MessageKey::LessonArchitecture,
        MessageKey::LessonTypeRule,
        MessageKey::LessonLintRule,
        MessageKey::LessonTest,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            MessageKey::TodoResumeAllTitle => "todo.resume_all.title",
            MessageKey::TodoResumePauseTitle => "todo.resume_pause.title",
            MessageKey::TodoResumeScopeTitle => "todo.resume_scope.title",
            MessageKey::TodoUnholdTitle => "todo.unhold.title",
            MessageKey::TodoPackageRequestTitle => "todo.package_request.title",
            MessageKey::TodoOneWayReviewTitle => "todo.one_way_review.title",
            MessageKey::TodoProofFailedTitle => "todo.proof_failed.title",
            MessageKey::TodoHillclimbDecisionTitle => "todo.hillclimb_decision.title",
            MessageKey::TodoPhase0WaitingTitle => "todo.phase0_waiting.title",
            MessageKey::TodoPrepFailedTitle => "todo.prep_failed.title",
            MessageKey::TodoPlanFailedTitle => "todo.plan_failed.title",
            MessageKey::TodoSe4ApprovalTitle => "todo.se4_approval.title",
            MessageKey::TodoSe4UnknownTitle => "todo.se4_unknown.title",
            MessageKey::TodoCredentialMissingTitle => "todo.credential_missing.title",
            MessageKey::TodoTokenAgeTitle => "todo.token_age.title",
            MessageKey::TodoAgyLoginTitle => "todo.agy_login.title",
            MessageKey::TodoOfferingTokenTitle => "todo.offering_token.title",
            MessageKey::TodoR2PlaceMissingTitle => "todo.r2_place_missing.title",
            MessageKey::TodoNoCrossVerifierTitle => "todo.no_cross_verifier.title",
            MessageKey::TodoBaselineBlockedTitle => "todo.baseline_blocked.title",
            MessageKey::TodoCliStoppedTitle => "todo.cli_stopped.title",
            MessageKey::TodoControlApplyTitle => "todo.control_apply.title",
            MessageKey::TodoCommanderMassActionTitle => "todo.commander_mass_action.title",
            MessageKey::TodoDecisionConfirmTitle => "todo.decision_confirm.title",
            MessageKey::TodoDaemonMissingTitle => "todo.daemon_missing.title",
            MessageKey::TodoStateRootInstructionsTitle => "todo.state_root_instructions.title",
            MessageKey::TodoM1PreviewTitle => "todo.m1_preview.title",
            MessageKey::TodoLandingPendingTitle => "todo.landing_pending.title",
            MessageKey::TodoBriefingUnreadTitle => "todo.briefing_unread.title",
            MessageKey::TodoCliRefusedTitle => "todo.cli_refused.title",
            MessageKey::TodoCliFollowedTitle => "todo.cli_followed.title",
            MessageKey::TodoSkillsConfirmTitle => "todo.skills_confirm.title",
            MessageKey::TodoPackageAutoInstalledTitle => "todo.package_auto_installed.title",
            MessageKey::TodoModelPlanChangedTitle => "todo.model_plan_changed.title",
            MessageKey::TodoLessonSuggestTitle => "todo.lesson_suggest.title",
            MessageKey::TodoArenaResultTitle => "todo.arena_result.title",
            MessageKey::ActionPhase0StartLabel => "action.phase0_start.label",
            MessageKey::ActionPhase0AnswerLabel => "action.phase0_answer.label",
            MessageKey::ActionPhase0QuestionsDoneLabel => "action.phase0_questions_done.label",
            MessageKey::ActionPhase0CancelLabel => "action.phase0_cancel.label",
            MessageKey::ActionGoalSetApprovalModeLabel => "action.goal_set_approval_mode.label",
            MessageKey::ActionBlueprintConfirmLabel => "action.blueprint_confirm.label",
            MessageKey::ActionBlueprintReviseLabel => "action.blueprint_revise.label",
            MessageKey::ActionBlueprintExportLabel => "action.blueprint_export.label",
            MessageKey::ActionBlueprintReplaceLabel => "action.blueprint_replace.label",
            MessageKey::ActionBlueprintSetLabel => "action.blueprint_set.label",
            MessageKey::ActionBlueprintSetPlaybookLabel => "action.blueprint_set_playbook.label",
            MessageKey::ActionBlueprintCancelLabel => "action.blueprint_cancel.label",
            MessageKey::ActionPrepareRetryLabel => "action.prepare_retry.label",
            MessageKey::ActionPrepareFixAutoLabel => "action.prepare_fix_auto.label",
            MessageKey::ActionPrepareBackToBlueprintLabel => {
                "action.prepare_back_to_blueprint.label"
            }
            MessageKey::ActionPrepareCancelLabel => "action.prepare_cancel.label",
            MessageKey::ActionLaunchNowLabel => "action.launch_now.label",
            MessageKey::ActionLaunchHoldLabel => "action.launch_hold.label",
            MessageKey::ActionLaunchSeedOnlyLabel => "action.launch_seed_only.label",
            MessageKey::ActionLaunchReviseLabel => "action.launch_revise.label",
            MessageKey::ActionLaunchReplaceCardsLabel => "action.launch_replace_cards.label",
            MessageKey::ActionFeedbackSubmitLabel => "action.feedback_submit.label",
            MessageKey::ActionPackageDecideLabel => "action.package_decide.label",
            MessageKey::ActionSkillsConfirmLabel => "action.skills_confirm.label",
            MessageKey::ActionLessonAcceptLabel => "action.lesson_accept.label",
            MessageKey::ActionLessonDismissLabel => "action.lesson_dismiss.label",
            MessageKey::ActionProofOpenLabel => "action.proof_open.label",
            MessageKey::ActionProofRerunLabel => "action.proof_rerun.label",
            MessageKey::ActionProofFixCardLabel => "action.proof_fix_card.label",
            MessageKey::ActionArenaPickLabel => "action.arena_pick.label",
            MessageKey::ActionArenaDropGraftLabel => "action.arena_drop_graft.label",
            MessageKey::ActionOneWayApproveLabel => "action.one_way_approve.label",
            MessageKey::ActionOneWayHoldLabel => "action.one_way_hold.label",
            MessageKey::ActionHillclimbDecideLabel => "action.hillclimb_decide.label",
            MessageKey::ActionHoldRetryHintLabel => "action.hold_retry_hint.label",
            MessageKey::ActionHoldRetryRouteLabel => "action.hold_retry_route.label",
            MessageKey::ActionHoldEditCardLabel => "action.hold_edit_card.label",
            MessageKey::ActionHoldAcceptReplanLabel => "action.hold_accept_replan.label",
            MessageKey::ActionHoldSkipCardLabel => "action.hold_skip_card.label",
            MessageKey::ActionHoldOpenWorkspaceLabel => "action.hold_open_workspace.label",
            MessageKey::ActionHoldWorkspaceDoneLabel => "action.hold_workspace_done.label",
            MessageKey::ActionLandingApplyLabel => "action.landing_apply.label",
            MessageKey::ActionSe4DecideLabel => "action.se4_decide.label",
            MessageKey::ActionUndoLastMergeLabel => "action.undo_last_merge.label",
            MessageKey::ActionGoalFollowupLabel => "action.goal_followup.label",
            MessageKey::ActionStopLabel => "action.stop.label",
            MessageKey::ActionPauseLabel => "action.pause.label",
            MessageKey::ActionResumeLabel => "action.resume.label",
            MessageKey::ActionRecoveryResumeLabel => "action.recovery_resume.label",
            MessageKey::ActionExitChoiceLabel => "action.exit_choice.label",
            MessageKey::ActionSettingsSetLabel => "action.settings_set.label",
            MessageKey::ActionSettingsPromoteLabel => "action.settings_promote.label",
            MessageKey::ActionCredConnectLabel => "action.cred_connect.label",
            MessageKey::ActionCliRecheckLabel => "action.cli_recheck.label",
            MessageKey::ActionOfferingEnableLabel => "action.offering_enable.label",
            MessageKey::ActionOfferingDisableLabel => "action.offering_disable.label",
            MessageKey::ActionControlApplyLabel => "action.control_apply.label",
            MessageKey::ActionBriefingMarkReadLabel => "action.briefing_mark_read.label",
            MessageKey::ActionTodoDismissLabel => "action.todo_dismiss.label",
            MessageKey::ActionConfirmLabel => "action.confirm.label",
            MessageKey::ActionHoldAskAiLabel => "action.hold_ask_ai.label",
            MessageKey::ActionCardSetModelLabel => "action.card_set_model.label",
            MessageKey::ActionGoalSetModelsLabel => "action.goal_set_models.label",
            MessageKey::ActionUndoGoalLabel => "action.undo_goal.label",
            MessageKey::ActionSkillSetExcludedLabel => "action.skill_set_excluded.label",
            MessageKey::ErrorBadRequest => "error.bad_request",
            MessageKey::ErrorBadVersion => "error.bad_version",
            MessageKey::ErrorTooLarge => "error.too_large",
            MessageKey::ErrorSecretDetected => "error.secret_detected",
            MessageKey::ErrorDenied => "error.denied",
            MessageKey::ErrorReadonly => "error.readonly",
            MessageKey::ErrorStopOnly => "error.stop_only",
            MessageKey::ErrorChallengeUnknown => "error.challenge_unknown",
            MessageKey::ErrorChallengeMismatch => "error.challenge_mismatch",
            MessageKey::ErrorNotFound => "error.not_found",
            MessageKey::ErrorConflict => "error.conflict",
            MessageKey::ErrorRefused => "error.refused",
            MessageKey::ErrorBusy => "error.busy",
            MessageKey::ErrorInternal => "error.internal",
            MessageKey::ErrorConfirmExpired => "error.confirm_expired",
            MessageKey::PrepareCanonical => "prepare.canonical",
            MessageKey::PrepareSeedTree => "prepare.seed_tree",
            MessageKey::PrepareEnvironment => "prepare.environment",
            MessageKey::PrepareBaseline => "prepare.baseline",
            MessageKey::PrepareSeedCommit => "prepare.seed_commit",
            MessageKey::PrepareFolderLand => "prepare.folder_land",
            MessageKey::SettingApprovalDefault => "setting.approval.default",
            MessageKey::SettingRunMode => "setting.run.mode",
            MessageKey::SettingQuotaHumanReservePct => "setting.quota.human_reserve_pct",
            MessageKey::SettingCreditsAllowApiFallback => "setting.credits.allow_api_fallback",
            MessageKey::SettingLandingDefault => "setting.landing.default",
            MessageKey::SettingAlertsDesktop => "setting.alerts.desktop",
            MessageKey::SettingUiLocale => "setting.ui.locale",
            MessageKey::SettingQualityPremiseReviewAfter => "setting.quality.premise_review_after",
            MessageKey::SettingQualityVerifyShareTarget => "setting.quality.verify_share_target",
            MessageKey::SettingQualityArena => "setting.quality.arena",
            MessageKey::SettingSeedGuardrails => "setting.seed.guardrails",
            MessageKey::SettingUiMouse => "setting.ui.mouse",
            MessageKey::SettingQuotaSaveOrder => "setting.quota.save_order",
            MessageKey::SettingCreditsApiDailyCapUsd => "setting.credits.api_daily_cap_usd",
            MessageKey::SettingCreditsApiUseWhen => "setting.credits.api_use_when",
            MessageKey::SettingSkillsAutoScan => "setting.skills.auto_scan",
            MessageKey::SettingParserEnabled => "setting.parser.enabled",
            MessageKey::SettingParserPins => "setting.parser.pins",
            MessageKey::PlaybookFeature => "playbook.feature",
            MessageKey::PlaybookPrototype => "playbook.prototype",
            MessageKey::PlaybookBugfix => "playbook.bugfix",
            MessageKey::PlaybookHillclimb => "playbook.hillclimb",
            MessageKey::PlaybookGardening => "playbook.gardening",
            MessageKey::ProofScreenshot => "proof.screenshot",
            MessageKey::ProofStateChart => "proof.state_chart",
            MessageKey::ProofHttpCheck => "proof.http_check",
            MessageKey::ProofDomCheck => "proof.dom_check",
            MessageKey::ProofCliTranscript => "proof.cli_transcript",
            MessageKey::ProofMetric => "proof.metric",
            MessageKey::ProofLimitCheck => "proof.limit_check",
            MessageKey::OneWayDbMigrationWhy => "one_way.db_migration.why",
            MessageKey::OneWayPublicApiWhy => "one_way.public_api.why",
            MessageKey::OneWayDependencyMajorWhy => "one_way.dependency_major.why",
            MessageKey::OneWayDataFormatWhy => "one_way.data_format.why",
            MessageKey::OneWayAuthPermissionWhy => "one_way.auth_permission.why",
            MessageKey::OneWayDestructiveDataWhy => "one_way.destructive_data.why",
            MessageKey::OneWayLicenseWhy => "one_way.license.why",
            MessageKey::OneWayCiReleaseWhy => "one_way.ci_release.why",
            MessageKey::OneWayDbMigrationUndo => "one_way.db_migration.undo",
            MessageKey::OneWayPublicApiUndo => "one_way.public_api.undo",
            MessageKey::OneWayDependencyMajorUndo => "one_way.dependency_major.undo",
            MessageKey::OneWayDataFormatUndo => "one_way.data_format.undo",
            MessageKey::OneWayAuthPermissionUndo => "one_way.auth_permission.undo",
            MessageKey::OneWayDestructiveDataUndo => "one_way.destructive_data.undo",
            MessageKey::OneWayLicenseUndo => "one_way.license.undo",
            MessageKey::OneWayCiReleaseUndo => "one_way.ci_release.undo",
            MessageKey::LessonArchitecture => "lesson.architecture",
            MessageKey::LessonTypeRule => "lesson.type_rule",
            MessageKey::LessonLintRule => "lesson.lint_rule",
            MessageKey::LessonTest => "lesson.test",
        }
    }
}
