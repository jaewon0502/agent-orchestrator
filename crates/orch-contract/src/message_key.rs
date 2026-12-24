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
    #[serde(rename = "todo.package_request.upgrade.title")]
    TodoPackageRequestUpgradeTitle,
    #[serde(rename = "todo.package_request.remove.title")]
    TodoPackageRequestRemoveTitle,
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
    #[serde(rename = "todo.package_auto_installed.upgrade.title")]
    TodoPackageAutoInstalledUpgradeTitle,
    #[serde(rename = "todo.package_auto_installed.remove.title")]
    TodoPackageAutoInstalledRemoveTitle,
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
    #[serde(rename = "action.blueprint_hold.label")]
    ActionBlueprintHoldLabel,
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
    #[serde(rename = "action.settings_set_list.label")]
    ActionSettingsSetListLabel,
    #[serde(rename = "action.settings_pin.label")]
    ActionSettingsPinLabel,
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
    #[serde(rename = "setting.memory.max_workers")]
    SettingMemoryMaxWorkers,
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
    #[serde(rename = "brief.banner.goal_done")]
    BriefBannerGoalDone,
    #[serde(rename = "brief.banner.away")]
    BriefBannerAway,
    #[serde(rename = "brief.banner.morning")]
    BriefBannerMorning,
    #[serde(rename = "brief.landing.done_branch")]
    BriefLandingDoneBranch,
    #[serde(rename = "brief.landing.done_main")]
    BriefLandingDoneMain,
    #[serde(rename = "brief.landing.done_draft_pr")]
    BriefLandingDoneDraftPr,
    #[serde(rename = "brief.landing.fallback_dirty")]
    BriefLandingFallbackDirty,
    #[serde(rename = "brief.landing.fallback_not_ff")]
    BriefLandingFallbackNotFf,
    #[serde(rename = "brief.landing.branch_moved")]
    BriefLandingBranchMoved,
    #[serde(rename = "brief.landing.reverted_branch")]
    BriefLandingRevertedBranch,
    #[serde(rename = "brief.item.goal_open")]
    BriefItemGoalOpen,
    #[serde(rename = "brief.item.hillclimb.min_met")]
    BriefItemHillclimbMinMet,
    #[serde(rename = "brief.item.hillclimb.min_unmet")]
    BriefItemHillclimbMinUnmet,
    #[serde(rename = "brief.item.landed")]
    BriefItemLanded,
    #[serde(rename = "brief.item.landed_main")]
    BriefItemLandedMain,
    #[serde(rename = "brief.item.unhold")]
    BriefItemUnhold,
    #[serde(rename = "brief.item.m1_preview")]
    BriefItemM1Preview,
    #[serde(rename = "brief.item.proof_failed")]
    BriefItemProofFailed,
    #[serde(rename = "brief.item.lesson_suggest")]
    BriefItemLessonSuggest,
    #[serde(rename = "brief.stub.loopback")]
    BriefStubLoopback,
    #[serde(rename = "brief.assume.local_scoring")]
    BriefAssumeLocalScoring,
    #[serde(rename = "brief.assume.no_gpu")]
    BriefAssumeNoGpu,
    #[serde(rename = "onboard.select_bypass.terminal_app")]
    OnboardSelectBypassTerminalApp,
    #[serde(rename = "onboard.select_bypass.iterm2")]
    OnboardSelectBypassIterm2,
    #[serde(rename = "onboard.select_bypass.shift_drag")]
    OnboardSelectBypassShiftDrag,
    #[serde(rename = "onboard.select_bypass.unknown")]
    OnboardSelectBypassUnknown,
    #[serde(rename = "onboard.check.no_cli")]
    OnboardCheckNoCli,
    #[serde(rename = "onboard.fix.no_cli")]
    OnboardFixNoCli,
    #[serde(rename = "onboard.check.no_route")]
    OnboardCheckNoRoute,
    #[serde(rename = "onboard.fix.no_route")]
    OnboardFixNoRoute,
    #[serde(rename = "onboard.check.git_missing")]
    OnboardCheckGitMissing,
    #[serde(rename = "onboard.fix.git_missing")]
    OnboardFixGitMissing,
    #[serde(rename = "onboard.check.secrets_perms")]
    OnboardCheckSecretsPerms,
    #[serde(rename = "onboard.fix.secrets_perms")]
    OnboardFixSecretsPerms,
    #[serde(rename = "onboard.check.agent_terminal")]
    OnboardCheckAgentTerminal,
    #[serde(rename = "onboard.fix.agent_terminal")]
    OnboardFixAgentTerminal,
    #[serde(rename = "onboard.check.login_missing")]
    OnboardCheckLoginMissing,
    #[serde(rename = "onboard.fix.login_missing")]
    OnboardFixLoginMissing,
    #[serde(rename = "onboard.check.credential_expiring")]
    OnboardCheckCredentialExpiring,
    #[serde(rename = "onboard.fix.credential_expiring")]
    OnboardFixCredentialExpiring,
    #[serde(rename = "onboard.check.cli_untested")]
    OnboardCheckCliUntested,
    #[serde(rename = "onboard.check.cli_detect_only")]
    OnboardCheckCliDetectOnly,
    #[serde(rename = "onboard.check.docker_unavailable")]
    OnboardCheckDockerUnavailable,
    #[serde(rename = "onboard.warn.same_vendor_judge")]
    OnboardWarnSameVendorJudge,
    #[serde(rename = "onboard.warn.single_judge")]
    OnboardWarnSingleJudge,
    #[serde(rename = "onboard.warn.version_untested")]
    OnboardWarnVersionUntested,
    #[serde(rename = "onboard.suspend.login")]
    OnboardSuspendLogin,
    #[serde(rename = "onboard.suspend.setup_token")]
    OnboardSuspendSetupToken,
    #[serde(rename = "onboard.suspend.webhook")]
    OnboardSuspendWebhook,
    #[serde(rename = "onboard.promote_step.daemon")]
    OnboardPromoteStepDaemon,
    #[serde(rename = "onboard.promote_step.setup_token")]
    OnboardPromoteStepSetupToken,
    #[serde(rename = "onboard.promote_step.remote")]
    OnboardPromoteStepRemote,
    #[serde(rename = "onboard.promote_step.webhook")]
    OnboardPromoteStepWebhook,
    #[serde(rename = "onboard.promote_step.finish")]
    OnboardPromoteStepFinish,
    #[serde(rename = "onboard.promote.daemon.launchd")]
    OnboardPromoteDaemonLaunchd,
    #[serde(rename = "onboard.promote.daemon.systemd")]
    OnboardPromoteDaemonSystemd,
    #[serde(rename = "onboard.promote.daemon.systemd_linger")]
    OnboardPromoteDaemonSystemdLinger,
    #[serde(rename = "onboard.promote.setup_token.login_ok")]
    OnboardPromoteSetupTokenLoginOk,
    #[serde(rename = "onboard.promote.setup_token.token_keychain")]
    OnboardPromoteSetupTokenTokenKeychain,
    #[serde(rename = "onboard.promote.setup_token.token_file")]
    OnboardPromoteSetupTokenTokenFile,
    #[serde(rename = "onboard.promote.remote.later")]
    OnboardPromoteRemoteLater,
    #[serde(rename = "onboard.promote.webhook.keychain")]
    OnboardPromoteWebhookKeychain,
    #[serde(rename = "onboard.promote.webhook.file")]
    OnboardPromoteWebhookFile,
    #[serde(rename = "onboard.promote.webhook.tested_keychain")]
    OnboardPromoteWebhookTestedKeychain,
    #[serde(rename = "onboard.promote.webhook.tested_file")]
    OnboardPromoteWebhookTestedFile,
    #[serde(rename = "onboard.promote.finish.unattended")]
    OnboardPromoteFinishUnattended,
    #[serde(rename = "premise.reviewing.other_vendor")]
    PremiseReviewingOtherVendor,
    #[serde(rename = "premise.reviewing.same_vendor")]
    PremiseReviewingSameVendor,
    #[serde(rename = "premise.broken.replanning")]
    PremiseBrokenReplanning,
    #[serde(rename = "premise.broken.weakens")]
    PremiseBrokenWeakens,
    #[serde(rename = "premise.report")]
    PremiseReport,
    #[serde(rename = "premise.report_weakens")]
    PremiseReportWeakens,
    #[serde(rename = "arena.judging")]
    ArenaJudging,
    #[serde(rename = "arena.adopted")]
    ArenaAdopted,
    #[serde(rename = "arena.both_failed")]
    ArenaBothFailed,
    #[serde(rename = "arena.split")]
    ArenaSplit,
    #[serde(rename = "arena.skipped.admission")]
    ArenaSkippedAdmission,
    #[serde(rename = "arena.skipped.quota")]
    ArenaSkippedQuota,
    #[serde(rename = "arena.option")]
    ArenaOption,
    #[serde(rename = "stage.checking")]
    StageChecking,
    #[serde(rename = "stage.red_check")]
    StageRedCheck,
    #[serde(rename = "stage.judging")]
    StageJudging,
    #[serde(rename = "stage.queued")]
    StageQueued,
    #[serde(rename = "stage.merging")]
    StageMerging,
    #[serde(rename = "stage.waiting_env")]
    StageWaitingEnv,
    #[serde(rename = "stage.guardrail_failed.lint")]
    StageGuardrailFailedLint,
    #[serde(rename = "stage.guardrail_failed.typecheck")]
    StageGuardrailFailedTypecheck,
    #[serde(rename = "stage.guardrail_failed.import_boundary")]
    StageGuardrailFailedImportBoundary,
    #[serde(rename = "stage.guardrail_failed.unused")]
    StageGuardrailFailedUnused,
    #[serde(rename = "stage.ratchet_regressed")]
    StageRatchetRegressed,
    #[serde(rename = "stage.gate_weakening.skip_added")]
    StageGateWeakeningSkipAdded,
    #[serde(rename = "stage.gate_weakening.assert_weakened")]
    StageGateWeakeningAssertWeakened,
    #[serde(rename = "stage.gate_weakening.exception_swallowed")]
    StageGateWeakeningExceptionSwallowed,
    #[serde(rename = "stage.gate_weakening.rule_disabled")]
    StageGateWeakeningRuleDisabled,
    #[serde(rename = "stage.gate_weakening.escape_hatch")]
    StageGateWeakeningEscapeHatch,
    #[serde(rename = "stage.passes_on_base")]
    StagePassesOnBase,
    #[serde(rename = "stage.pinned_test_fails")]
    StagePinnedTestFails,
    #[serde(rename = "stage.not_run.tool_missing")]
    StageNotRunToolMissing,
    #[serde(rename = "stage.not_run.zero_collected")]
    StageNotRunZeroCollected,
    #[serde(rename = "stage.not_run.all_skipped")]
    StageNotRunAllSkipped,
    #[serde(rename = "stage.not_run.timeout")]
    StageNotRunTimeout,
    #[serde(rename = "stage.not_run.runner_crashed")]
    StageNotRunRunnerCrashed,
    #[serde(rename = "stage.not_run.port_in_use")]
    StageNotRunPortInUse,
    #[serde(rename = "stage.not_run.browser_failed")]
    StageNotRunBrowserFailed,
    #[serde(rename = "stage.experiment.negative")]
    StageExperimentNegative,
    #[serde(rename = "stage.experiment.adopted")]
    StageExperimentAdopted,
    #[serde(rename = "proof.progress")]
    ProofProgress,
    #[serde(rename = "proof.progress_shots")]
    ProofProgressShots,
    #[serde(rename = "proof.failed_required")]
    ProofFailedRequired,
    #[serde(rename = "proof.flaky")]
    ProofFlaky,
    #[serde(rename = "proof.optional_failed")]
    ProofOptionalFailed,
    #[serde(rename = "proof.title.screenshot")]
    ProofTitleScreenshot,
    #[serde(rename = "proof.title.screenshot_route")]
    ProofTitleScreenshotRoute,
    #[serde(rename = "proof.title.state_chart")]
    ProofTitleStateChart,
    #[serde(rename = "proof.title.http_check")]
    ProofTitleHttpCheck,
    #[serde(rename = "proof.title.http_no_response")]
    ProofTitleHttpNoResponse,
    #[serde(rename = "proof.title.dom_check")]
    ProofTitleDomCheck,
    #[serde(rename = "proof.title.cli_transcript")]
    ProofTitleCliTranscript,
    #[serde(rename = "proof.title.metric")]
    ProofTitleMetric,
    #[serde(rename = "proof.title.limit_check")]
    ProofTitleLimitCheck,
    #[serde(rename = "proof.title.limit_check_submission")]
    ProofTitleLimitCheckSubmission,
    #[serde(rename = "proof.title.limit_check_format_mismatch")]
    ProofTitleLimitCheckFormatMismatch,
    #[serde(rename = "proof.title.later_milestone")]
    ProofTitleLaterMilestone,
    #[serde(rename = "proof.title.not_run")]
    ProofTitleNotRun,
    #[serde(rename = "proof.how.playwright")]
    ProofHowPlaywright,
    #[serde(rename = "proof.how.later_milestone")]
    ProofHowLaterMilestone,
    #[serde(rename = "proof.how.rerun")]
    ProofHowRerun,
    #[serde(rename = "proof.how.ran")]
    ProofHowRan,
    #[serde(rename = "proof.how.state_chart")]
    ProofHowStateChart,
    #[serde(rename = "proof.how.scoring_local")]
    ProofHowScoringLocal,
    #[serde(rename = "proof.how.scoring_docker")]
    ProofHowScoringDocker,
    #[serde(rename = "proof.how.not_run.tool_missing")]
    ProofHowNotRunToolMissing,
    #[serde(rename = "proof.how.not_run.zero_collected")]
    ProofHowNotRunZeroCollected,
    #[serde(rename = "proof.how.not_run.all_skipped")]
    ProofHowNotRunAllSkipped,
    #[serde(rename = "proof.how.not_run.timeout")]
    ProofHowNotRunTimeout,
    #[serde(rename = "proof.how.not_run.runner_crashed")]
    ProofHowNotRunRunnerCrashed,
    #[serde(rename = "proof.how.not_run.port_in_use")]
    ProofHowNotRunPortInUse,
    #[serde(rename = "proof.how.not_run.browser_failed")]
    ProofHowNotRunBrowserFailed,
    #[serde(rename = "one_way.waiting")]
    OneWayWaiting,
    #[serde(rename = "route.skip.limit_exhausted")]
    RouteSkipLimitExhausted,
    #[serde(rename = "route.skip.own_share_reserved")]
    RouteSkipOwnShareReserved,
    #[serde(rename = "route.skip.turned_off")]
    RouteSkipTurnedOff,
    #[serde(rename = "route.skip.login_needed")]
    RouteSkipLoginNeeded,
    #[serde(rename = "route.skip.adapter_off")]
    RouteSkipAdapterOff,
    #[serde(rename = "receipt.received")]
    ReceiptReceived,
    #[serde(rename = "receipt.applied")]
    ReceiptApplied,
    #[serde(rename = "receipt.applied_kept")]
    ReceiptAppliedKept,
    #[serde(rename = "receipt.archived")]
    ReceiptArchived,
    #[serde(rename = "diagnosis.test_failed.acceptance")]
    DiagnosisTestFailedAcceptance,
    #[serde(rename = "diagnosis.test_failed.full_test")]
    DiagnosisTestFailedFullTest,
    #[serde(rename = "diagnosis.test_failed.acceptance_uncounted")]
    DiagnosisTestFailedAcceptanceUncounted,
    #[serde(rename = "diagnosis.check.guardrail.lint")]
    DiagnosisCheckGuardrailLint,
    #[serde(rename = "diagnosis.check.guardrail.typecheck")]
    DiagnosisCheckGuardrailTypecheck,
    #[serde(rename = "diagnosis.check.guardrail.import_boundary")]
    DiagnosisCheckGuardrailImportBoundary,
    #[serde(rename = "diagnosis.check.guardrail.unused")]
    DiagnosisCheckGuardrailUnused,
    #[serde(rename = "diagnosis.check.ratchet_regressed")]
    DiagnosisCheckRatchetRegressed,
    #[serde(rename = "diagnosis.check.gate_weakening.skip_added")]
    DiagnosisCheckGateWeakeningSkipAdded,
    #[serde(rename = "diagnosis.check.gate_weakening.assert_weakened")]
    DiagnosisCheckGateWeakeningAssertWeakened,
    #[serde(rename = "diagnosis.check.gate_weakening.exception_swallowed")]
    DiagnosisCheckGateWeakeningExceptionSwallowed,
    #[serde(rename = "diagnosis.check.gate_weakening.rule_disabled")]
    DiagnosisCheckGateWeakeningRuleDisabled,
    #[serde(rename = "diagnosis.check.gate_weakening.escape_hatch")]
    DiagnosisCheckGateWeakeningEscapeHatch,
    #[serde(rename = "diagnosis.check.passes_on_base")]
    DiagnosisCheckPassesOnBase,
    #[serde(rename = "diagnosis.check.pinned_test_fails")]
    DiagnosisCheckPinnedTestFails,
    #[serde(rename = "diagnosis.check.not_run.tool_missing")]
    DiagnosisCheckNotRunToolMissing,
    #[serde(rename = "diagnosis.check.not_run.zero_collected")]
    DiagnosisCheckNotRunZeroCollected,
    #[serde(rename = "diagnosis.check.not_run.all_skipped")]
    DiagnosisCheckNotRunAllSkipped,
    #[serde(rename = "diagnosis.check.not_run.timeout")]
    DiagnosisCheckNotRunTimeout,
    #[serde(rename = "diagnosis.check.not_run.runner_crashed")]
    DiagnosisCheckNotRunRunnerCrashed,
    #[serde(rename = "diagnosis.check.not_run.port_in_use")]
    DiagnosisCheckNotRunPortInUse,
    #[serde(rename = "diagnosis.check.not_run.browser_failed")]
    DiagnosisCheckNotRunBrowserFailed,
    #[serde(rename = "diagnosis.blocked.spec_conflict")]
    DiagnosisBlockedSpecConflict,
    #[serde(rename = "diagnosis.blocked.needs_contract_change")]
    DiagnosisBlockedNeedsContractChange,
    #[serde(rename = "diagnosis.blocked.missing_subtask")]
    DiagnosisBlockedMissingSubtask,
    #[serde(rename = "diagnosis.blocked.missing_env")]
    DiagnosisBlockedMissingEnv,
    #[serde(rename = "diagnosis.verdict.fail")]
    DiagnosisVerdictFail,
    #[serde(rename = "diagnosis.verdict.pass_conditional")]
    DiagnosisVerdictPassConditional,
    #[serde(rename = "diagnosis.verdict.error")]
    DiagnosisVerdictError,
    #[serde(rename = "diagnosis.verdict.not_judged")]
    DiagnosisVerdictNotJudged,
    #[serde(rename = "diagnosis.diff_size")]
    DiagnosisDiffSize,
    #[serde(rename = "diagnosis.diff_lines")]
    DiagnosisDiffLines,
    #[serde(rename = "diagnosis.human_undo")]
    DiagnosisHumanUndo,
    #[serde(rename = "diagnosis.revert.checks_only")]
    DiagnosisRevertChecksOnly,
    #[serde(rename = "diagnosis.revert.full_checks")]
    DiagnosisRevertFullChecks,
    #[serde(rename = "diagnosis.same_gate.acceptance")]
    DiagnosisSameGateAcceptance,
    #[serde(rename = "diagnosis.same_gate.full_test")]
    DiagnosisSameGateFullTest,
    #[serde(rename = "diagnosis.same_gate.check")]
    DiagnosisSameGateCheck,
    #[serde(rename = "diagnosis.same_gate.verdict")]
    DiagnosisSameGateVerdict,
    #[serde(rename = "diagnosis.recommend.vendor_untried")]
    DiagnosisRecommendVendorUntried,
    #[serde(rename = "diagnosis.route_option")]
    DiagnosisRouteOption,
    #[serde(rename = "view.snapshot")]
    ViewSnapshot,
    #[serde(rename = "view.peek")]
    ViewPeek,
    #[serde(rename = "view.raw_log")]
    ViewRawLog,
    #[serde(rename = "view.diagnosis")]
    ViewDiagnosis,
    #[serde(rename = "view.diff")]
    ViewDiff,
    #[serde(rename = "view.briefing")]
    ViewBriefing,
    #[serde(rename = "view.briefings")]
    ViewBriefings,
    #[serde(rename = "view.detect")]
    ViewDetect,
    #[serde(rename = "view.folder")]
    ViewFolder,
    #[serde(rename = "view.settings")]
    ViewSettings,
    #[serde(rename = "view.blueprint")]
    ViewBlueprint,
    #[serde(rename = "view.plan")]
    ViewPlan,
    #[serde(rename = "view.orchestration")]
    ViewOrchestration,
    #[serde(rename = "view.proof")]
    ViewProof,
    #[serde(rename = "view.proof_text")]
    ViewProofText,
    #[serde(rename = "view.lesson")]
    ViewLesson,
    #[serde(rename = "view.lessons")]
    ViewLessons,
    #[serde(rename = "view.arena")]
    ViewArena,
    #[serde(rename = "view.doctor")]
    ViewDoctor,
    #[serde(rename = "view.skills")]
    ViewSkills,
    #[serde(rename = "view.autocomplete")]
    ViewAutocomplete,
    #[serde(rename = "view.feature_maps")]
    ViewFeatureMaps,
    #[serde(rename = "copy.run_command")]
    CopyRunCommand,
    #[serde(rename = "copy.git_switch")]
    CopyGitSwitch,
    #[serde(rename = "value.on")]
    ValueOn,
    #[serde(rename = "value.off")]
    ValueOff,
    #[serde(rename = "value.approval.review_important")]
    ValueApprovalReviewImportant,
    #[serde(rename = "value.approval.auto")]
    ValueApprovalAuto,
    #[serde(rename = "value.run_mode.foreground")]
    ValueRunModeForeground,
    #[serde(rename = "value.run_mode.unattended")]
    ValueRunModeUnattended,
    #[serde(rename = "value.landing.branch")]
    ValueLandingBranch,
    #[serde(rename = "value.landing.draft_pr")]
    ValueLandingDraftPr,
    #[serde(rename = "value.landing.main")]
    ValueLandingMain,
    #[serde(rename = "value.locale.auto")]
    ValueLocaleAuto,
    #[serde(rename = "value.locale.ko")]
    ValueLocaleKo,
    #[serde(rename = "value.locale.en")]
    ValueLocaleEn,
    #[serde(rename = "value.guardrails.strict")]
    ValueGuardrailsStrict,
    #[serde(rename = "value.guardrails.light")]
    ValueGuardrailsLight,
    #[serde(rename = "value.arena.ask")]
    ValueArenaAsk,
    #[serde(rename = "value.api_use_when.after_subscription")]
    ValueApiUseWhenAfterSubscription,
    #[serde(rename = "value.api_use_when.always")]
    ValueApiUseWhenAlways,
    #[serde(rename = "value.premise_review.after")]
    ValuePremiseReviewAfter,
    #[serde(rename = "value.percent")]
    ValuePercent,
    #[serde(rename = "value.usd")]
    ValueUsd,
    #[serde(rename = "value.vendor.anthropic")]
    ValueVendorAnthropic,
    #[serde(rename = "value.vendor.google")]
    ValueVendorGoogle,
    #[serde(rename = "value.vendor.openai")]
    ValueVendorOpenai,
    #[serde(rename = "value.offering")]
    ValueOffering,
    #[serde(rename = "value.pin_auto")]
    ValuePinAuto,
    #[serde(rename = "value.max_workers.auto")]
    ValueMaxWorkersAuto,
    #[serde(rename = "value.max_workers.up_to")]
    ValueMaxWorkersUpTo,
    #[serde(rename = "value.package.approve")]
    ValuePackageApprove,
    #[serde(rename = "value.package.reject")]
    ValuePackageReject,
    #[serde(rename = "value.hillclimb.more")]
    ValueHillclimbMore,
    #[serde(rename = "value.hillclimb.finish")]
    ValueHillclimbFinish,
    #[serde(rename = "value.connect")]
    ValueConnect,
    #[serde(rename = "confirm.landing.branch")]
    ConfirmLandingBranch,
    #[serde(rename = "confirm.landing.main")]
    ConfirmLandingMain,
    #[serde(rename = "confirm.landing.draft_pr")]
    ConfirmLandingDraftPr,
    #[serde(rename = "confirm.undo_last_merge")]
    ConfirmUndoLastMerge,
    #[serde(rename = "confirm.undo_goal")]
    ConfirmUndoGoal,
    #[serde(rename = "confirm.unhold")]
    ConfirmUnhold,
    #[serde(rename = "confirm.resume_all")]
    ConfirmResumeAll,
    #[serde(rename = "confirm.setting.approval.default.auto")]
    ConfirmSettingApprovalDefaultAuto,
    #[serde(rename = "confirm.setting.run.mode.foreground")]
    ConfirmSettingRunModeForeground,
    #[serde(rename = "confirm.setting.quota.human_reserve_pct.lower")]
    ConfirmSettingQuotaHumanReservePctLower,
    #[serde(rename = "confirm.setting.credits.allow_api_fallback.on")]
    ConfirmSettingCreditsAllowApiFallbackOn,
    #[serde(rename = "confirm.setting.credits.api_use_when.always")]
    ConfirmSettingCreditsApiUseWhenAlways,
    #[serde(rename = "confirm.setting.credits.api_daily_cap_usd.raise")]
    ConfirmSettingCreditsApiDailyCapUsdRaise,
    #[serde(rename = "confirm.setting.landing.default.main")]
    ConfirmSettingLandingDefaultMain,
    #[serde(rename = "confirm.setting.seed.guardrails.light")]
    ConfirmSettingSeedGuardrailsLight,
    #[serde(rename = "confirm.setting.seed.guardrails.off")]
    ConfirmSettingSeedGuardrailsOff,
    #[serde(rename = "playbook.signal.stack_trace")]
    PlaybookSignalStackTrace,
    #[serde(rename = "playbook.signal.error_words")]
    PlaybookSignalErrorWords,
    #[serde(rename = "playbook.signal.failing_test")]
    PlaybookSignalFailingTest,
    #[serde(rename = "playbook.signal.hurry_words")]
    PlaybookSignalHurryWords,
    #[serde(rename = "playbook.signal.short_deadline")]
    PlaybookSignalShortDeadline,
    #[serde(rename = "playbook.signal.metric_words")]
    PlaybookSignalMetricWords,
    #[serde(rename = "playbook.signal.metric_repo")]
    PlaybookSignalMetricRepo,
    #[serde(rename = "playbook.signal.cleanup_words")]
    PlaybookSignalCleanupWords,
    #[serde(rename = "playbook.signal.from_lesson")]
    PlaybookSignalFromLesson,
    #[serde(rename = "playbook.signal.none")]
    PlaybookSignalNone,
    #[serde(rename = "playbook.signal.model_differs")]
    PlaybookSignalModelDiffers,
    #[serde(rename = "playbook.signal.person_chose")]
    PlaybookSignalPersonChose,
    #[serde(rename = "prepare.detail.git_error")]
    PrepareDetailGitError,
    #[serde(rename = "prepare.detail.path_rule")]
    PrepareDetailPathRule,
    #[serde(rename = "prepare.detail.install_failed")]
    PrepareDetailInstallFailed,
    #[serde(rename = "prepare.detail.docker_down")]
    PrepareDetailDockerDown,
    #[serde(rename = "prepare.detail.check_failed")]
    PrepareDetailCheckFailed,
    #[serde(rename = "prepare.detail.guardrail_failed.lint")]
    PrepareDetailGuardrailFailedLint,
    #[serde(rename = "prepare.detail.guardrail_failed.typecheck")]
    PrepareDetailGuardrailFailedTypecheck,
    #[serde(rename = "prepare.detail.guardrail_failed.import_boundary")]
    PrepareDetailGuardrailFailedImportBoundary,
    #[serde(rename = "prepare.detail.guardrail_failed.unused")]
    PrepareDetailGuardrailFailedUnused,
    #[serde(rename = "prepare.detail.folder_not_empty")]
    PrepareDetailFolderNotEmpty,
    #[serde(rename = "violation.zones_overlap")]
    ViolationZonesOverlap,
    #[serde(rename = "violation.bugfix_needs_repro")]
    ViolationBugfixNeedsRepro,
    #[serde(rename = "violation.build_without_test")]
    ViolationBuildWithoutTest,
    #[serde(rename = "violation.arena_not_prototype")]
    ViolationArenaNotPrototype,
    #[serde(rename = "violation.arena_options")]
    ViolationArenaOptions,
    #[serde(rename = "violation.arena_criteria")]
    ViolationArenaCriteria,
    #[serde(rename = "violation.state_name")]
    ViolationStateName,
    #[serde(rename = "violation.transition_unknown_state")]
    ViolationTransitionUnknownState,
    #[serde(rename = "violation.hillclimb_needs_metric")]
    ViolationHillclimbNeedsMetric,
    #[serde(rename = "violation.milestone_role")]
    ViolationMilestoneRole,
    #[serde(rename = "violation.guardrail_unknown_rule")]
    ViolationGuardrailUnknownRule,
    #[serde(rename = "violation.zone_no_success_path")]
    ViolationZoneNoSuccessPath,
    #[serde(rename = "violation.intake")]
    ViolationIntake,
    #[serde(rename = "eta.overrun.limit_wait")]
    EtaOverrunLimitWait,
    #[serde(rename = "eta.overrun.retrying")]
    EtaOverrunRetrying,
    #[serde(rename = "eta.overrun.slow_tests")]
    EtaOverrunSlowTests,
    #[serde(rename = "skill.host_only.mcp")]
    SkillHostOnlyMcp,
    #[serde(rename = "skill.host_only.network")]
    SkillHostOnlyNetwork,
    #[serde(rename = "skill.host_only.credentials")]
    SkillHostOnlyCredentials,
    #[serde(rename = "autocomplete.hold")]
    AutocompleteHold,
    #[serde(rename = "autocomplete.goal")]
    AutocompleteGoal,
    #[serde(rename = "autocomplete.todo")]
    AutocompleteTodo,
    #[serde(rename = "autocomplete.wordtable")]
    AutocompleteWordtable,
    #[serde(rename = "autocomplete.recent")]
    AutocompleteRecent,
    #[serde(rename = "place.blocked.memory")]
    PlaceBlockedMemory,
    #[serde(rename = "place.blocked.cpu")]
    PlaceBlockedCpu,
    #[serde(rename = "place.blocked.disk")]
    PlaceBlockedDisk,
    #[serde(rename = "place.blocked.limit")]
    PlaceBlockedLimit,
    #[serde(rename = "place.blocked.login_home")]
    PlaceBlockedLoginHome,
    #[serde(rename = "place.blocked.ssh")]
    PlaceBlockedSsh,
    #[serde(rename = "place.blocked.stale_sample")]
    PlaceBlockedStaleSample,
    #[serde(rename = "place.blocked.merge_queue")]
    PlaceBlockedMergeQueue,
    #[serde(rename = "disabled.single_judge")]
    DisabledSingleJudge,
    #[serde(rename = "disabled.needs_promote")]
    DisabledNeedsPromote,
    #[serde(rename = "disabled.no_api_key")]
    DisabledNoApiKey,
    #[serde(rename = "notify.open_orch")]
    NotifyOpenOrch,
    #[serde(rename = "notify.unhold")]
    NotifyUnhold,
    #[serde(rename = "notify.goal_done")]
    NotifyGoalDone,
    #[serde(rename = "notify.api_switch")]
    NotifyApiSwitch,
    #[serde(rename = "notify.spend_spike")]
    NotifySpendSpike,
    #[serde(rename = "notify.runaway_stop")]
    NotifyRunawayStop,
    #[serde(rename = "notify.infra_breaker")]
    NotifyInfraBreaker,
    #[serde(rename = "notify.low_diversity_merge")]
    NotifyLowDiversityMerge,
    #[serde(rename = "notify.auto_revert")]
    NotifyAutoRevert,
    #[serde(rename = "notify.agy_login_lost")]
    NotifyAgyLoginLost,
    #[serde(rename = "notify.setup_token_expiring")]
    NotifySetupTokenExpiring,
    #[serde(rename = "notify.content_block")]
    NotifyContentBlock,
    #[serde(rename = "lesson.setup.lint")]
    LessonSetupLint,
    #[serde(rename = "lesson.setup.typecheck")]
    LessonSetupTypecheck,
    #[serde(rename = "lesson.setup.import_boundary")]
    LessonSetupImportBoundary,
    #[serde(rename = "lesson.setup.unused")]
    LessonSetupUnused,
    #[serde(rename = "todo.unhold.premise.title")]
    TodoUnholdPremiseTitle,
    #[serde(rename = "todo.unhold.blocked.title")]
    TodoUnholdBlockedTitle,
    #[serde(rename = "todo.unhold.one_way.title")]
    TodoUnholdOneWayTitle,
    #[serde(rename = "todo.unhold.human_undo.title")]
    TodoUnholdHumanUndoTitle,
    #[serde(rename = "todo.briefing_unread.away.title")]
    TodoBriefingUnreadAwayTitle,
    #[serde(rename = "todo.briefing_unread.morning.title")]
    TodoBriefingUnreadMorningTitle,
    #[serde(rename = "todo.proof_failed.optional.title")]
    TodoProofFailedOptionalTitle,
    #[serde(rename = "todo.unhold.group.title")]
    TodoUnholdGroupTitle,
    #[serde(rename = "todo.resume_scope.repo_changed.title")]
    TodoResumeScopeRepoChangedTitle,
    #[serde(rename = "todo.phase0_waiting.no_route.title")]
    TodoPhase0WaitingNoRouteTitle,
    #[serde(rename = "confirm.unhold_group")]
    ConfirmUnholdGroup,
    #[serde(rename = "confirm.resume_repo")]
    ConfirmResumeRepo,
    #[serde(rename = "confirm.goal_cancel")]
    ConfirmGoalCancel,
    #[serde(rename = "confirm.single_judge")]
    ConfirmSingleJudge,
    #[serde(rename = "error.single_judge")]
    ErrorSingleJudge,
    #[serde(rename = "repo_change.config")]
    RepoChangeConfig,
    #[serde(rename = "repo_change.hooks")]
    RepoChangeHooks,
    #[serde(rename = "repo_change.refs")]
    RepoChangeRefs,
    #[serde(rename = "repo_change.worktrees")]
    RepoChangeWorktrees,
    #[serde(rename = "repo_change.objects")]
    RepoChangeObjects,
    #[serde(rename = "repo_change.head")]
    RepoChangeHead,
    #[serde(rename = "repo_change.info")]
    RepoChangeInfo,
    #[serde(rename = "repo_change.main")]
    RepoChangeMain,
    #[serde(rename = "repo_change.no_baseline")]
    RepoChangeNoBaseline,
    #[serde(rename = "cause_ask.no_route")]
    CauseAskNoRoute,
    #[serde(rename = "cause_ask.no_answer")]
    CauseAskNoAnswer,
    #[serde(rename = "phase0.fixed_questions")]
    Phase0FixedQuestions,
    #[serde(rename = "size.files")]
    SizeFiles,
    #[serde(rename = "size.lines")]
    SizeLines,
    #[serde(rename = "size.binary")]
    SizeBinary,
    #[serde(rename = "size.public_api")]
    SizePublicApi,
    #[serde(rename = "size.dependency")]
    SizeDependency,
    #[serde(rename = "size.sensitive")]
    SizeSensitive,
    #[serde(rename = "size.untrusted_inputs")]
    SizeUntrustedInputs,
    #[serde(rename = "stage.check_progress")]
    StageCheckProgress,
    #[serde(rename = "stage.check_failed")]
    StageCheckFailed,
    #[serde(rename = "stage.checks_passed")]
    StageChecksPassed,
    #[serde(rename = "stage.judge_progress")]
    StageJudgeProgress,
    #[serde(rename = "stage.judge_passed")]
    StageJudgePassed,
    #[serde(rename = "stage.judge_failed")]
    StageJudgeFailed,
    #[serde(rename = "stage.judge_error")]
    StageJudgeError,
    #[serde(rename = "stage.merge_recheck")]
    StageMergeRecheck,
    #[serde(rename = "stage.merge_conflict")]
    StageMergeConflict,
    #[serde(rename = "stage.milestone_proof")]
    StageMilestoneProof,
    #[serde(rename = "stage.milestone_proof_done")]
    StageMilestoneProofDone,
    #[serde(rename = "action.goal_cancel.label")]
    ActionGoalCancelLabel,
    #[serde(rename = "action.goal_accept_single_judge.label")]
    ActionGoalAcceptSingleJudgeLabel,
    #[serde(rename = "action.hold_retry_group.label")]
    ActionHoldRetryGroupLabel,
    #[serde(rename = "view.card_spec")]
    ViewCardSpec,
    #[serde(rename = "view.events")]
    ViewEvents,
    #[serde(rename = "hold.workspace.put_back")]
    HoldWorkspacePutBack,
    #[serde(rename = "hold.workspace.moved_aside")]
    HoldWorkspaceMovedAside,
    #[serde(rename = "hold.workspace.no_changes")]
    HoldWorkspaceNoChanges,
    #[serde(rename = "checks.stopped")]
    ChecksStopped,
    #[serde(rename = "checks.changed")]
    ChecksChanged,
    #[serde(rename = "checks.full_stop")]
    ChecksFullStop,
    #[serde(rename = "undo.landing_behind")]
    UndoLandingBehind,
    #[serde(rename = "undo.refused.no_checks")]
    UndoRefusedNoChecks,
    #[serde(rename = "undo.refused.conflict")]
    UndoRefusedConflict,
    #[serde(rename = "undo.refused.in_progress")]
    UndoRefusedInProgress,
    #[serde(rename = "undo.refused.repository")]
    UndoRefusedRepository,
    #[serde(rename = "undo.refused.branch_checked_out")]
    UndoRefusedBranchCheckedOut,
    #[serde(rename = "undo.refused.unsaved_changes")]
    UndoRefusedUnsavedChanges,
    #[serde(rename = "undo.refused.branch_missing")]
    UndoRefusedBranchMissing,
    #[serde(rename = "undo.refused.branch_moved")]
    UndoRefusedBranchMoved,
    #[serde(rename = "undo.refused.other_work")]
    UndoRefusedOtherWork,
    #[serde(rename = "brief.landing.reverted_main")]
    BriefLandingRevertedMain,
    #[serde(rename = "disabled.not_available_yet")]
    DisabledNotAvailableYet,
    #[serde(rename = "copy.show_files")]
    CopyShowFiles,
    #[serde(rename = "todo.offering_off.title")]
    TodoOfferingOffTitle,
    #[serde(rename = "todo.limits_exhausted.title")]
    TodoLimitsExhaustedTitle,
    #[serde(rename = "todo.limits_exhausted.unknown.title")]
    TodoLimitsExhaustedUnknownTitle,
    #[serde(rename = "todo.paid_credits.title")]
    TodoPaidCreditsTitle,
    #[serde(rename = "todo.credential_missing.cli.title")]
    TodoCredentialMissingCliTitle,
    #[serde(rename = "todo.cli_stopped.cli.title")]
    TodoCliStoppedCliTitle,
    #[serde(rename = "todo.cli_refused.cli.title")]
    TodoCliRefusedCliTitle,
    #[serde(rename = "todo.control_apply.refused.title")]
    TodoControlApplyRefusedTitle,
    #[serde(rename = "route.off.content_refused")]
    RouteOffContentRefused,
    #[serde(rename = "route.off.model_gone")]
    RouteOffModelGone,
    #[serde(rename = "route.off.cli_changed")]
    RouteOffCliChanged,
    #[serde(rename = "route.off.secret_leaked")]
    RouteOffSecretLeaked,
    #[serde(rename = "place.blocked.processes")]
    PlaceBlockedProcesses,
    #[serde(rename = "plan.note.size_raised")]
    PlanNoteSizeRaised,
    #[serde(rename = "plan.note.names_test_file")]
    PlanNoteNamesTestFile,
    #[serde(rename = "plan.note.names_outside_file")]
    PlanNoteNamesOutsideFile,
    #[serde(rename = "plan.note.joined_lineage")]
    PlanNoteJoinedLineage,
    #[serde(rename = "violation.control_file")]
    ViolationControlFile,
    #[serde(rename = "action.card_start.label")]
    ActionCardStartLabel,
    #[serde(rename = "hold.workspace.broken_rule")]
    HoldWorkspaceBrokenRule,
    #[serde(rename = "brief.landing.fallback_held")]
    BriefLandingFallbackHeld,
    #[serde(rename = "brief.landing.fallback_filter")]
    BriefLandingFallbackFilter,
    #[serde(rename = "brief.landing.fallback_git")]
    BriefLandingFallbackGit,
    #[serde(rename = "brief.landing.fallback_one_judge")]
    BriefLandingFallbackOneJudge,
    #[serde(rename = "brief.landing.auto_failed")]
    BriefLandingAutoFailed,
    #[serde(rename = "confirm.goal_set_auto")]
    ConfirmGoalSetAuto,
    #[serde(rename = "undo.refused.main_moved")]
    UndoRefusedMainMoved,
    #[serde(rename = "violation.no_success_proof")]
    ViolationNoSuccessProof,
}

impl MessageKey {
    pub const ALL: [MessageKey; 610] = [
        MessageKey::TodoResumeAllTitle,
        MessageKey::TodoResumePauseTitle,
        MessageKey::TodoResumeScopeTitle,
        MessageKey::TodoUnholdTitle,
        MessageKey::TodoPackageRequestTitle,
        MessageKey::TodoPackageRequestUpgradeTitle,
        MessageKey::TodoPackageRequestRemoveTitle,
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
        MessageKey::TodoPackageAutoInstalledUpgradeTitle,
        MessageKey::TodoPackageAutoInstalledRemoveTitle,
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
        MessageKey::ActionBlueprintHoldLabel,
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
        MessageKey::ActionSettingsSetListLabel,
        MessageKey::ActionSettingsPinLabel,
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
        MessageKey::SettingMemoryMaxWorkers,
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
        MessageKey::BriefBannerGoalDone,
        MessageKey::BriefBannerAway,
        MessageKey::BriefBannerMorning,
        MessageKey::BriefLandingDoneBranch,
        MessageKey::BriefLandingDoneMain,
        MessageKey::BriefLandingDoneDraftPr,
        MessageKey::BriefLandingFallbackDirty,
        MessageKey::BriefLandingFallbackNotFf,
        MessageKey::BriefLandingBranchMoved,
        MessageKey::BriefLandingRevertedBranch,
        MessageKey::BriefItemGoalOpen,
        MessageKey::BriefItemHillclimbMinMet,
        MessageKey::BriefItemHillclimbMinUnmet,
        MessageKey::BriefItemLanded,
        MessageKey::BriefItemLandedMain,
        MessageKey::BriefItemUnhold,
        MessageKey::BriefItemM1Preview,
        MessageKey::BriefItemProofFailed,
        MessageKey::BriefItemLessonSuggest,
        MessageKey::BriefStubLoopback,
        MessageKey::BriefAssumeLocalScoring,
        MessageKey::BriefAssumeNoGpu,
        MessageKey::OnboardSelectBypassTerminalApp,
        MessageKey::OnboardSelectBypassIterm2,
        MessageKey::OnboardSelectBypassShiftDrag,
        MessageKey::OnboardSelectBypassUnknown,
        MessageKey::OnboardCheckNoCli,
        MessageKey::OnboardFixNoCli,
        MessageKey::OnboardCheckNoRoute,
        MessageKey::OnboardFixNoRoute,
        MessageKey::OnboardCheckGitMissing,
        MessageKey::OnboardFixGitMissing,
        MessageKey::OnboardCheckSecretsPerms,
        MessageKey::OnboardFixSecretsPerms,
        MessageKey::OnboardCheckAgentTerminal,
        MessageKey::OnboardFixAgentTerminal,
        MessageKey::OnboardCheckLoginMissing,
        MessageKey::OnboardFixLoginMissing,
        MessageKey::OnboardCheckCredentialExpiring,
        MessageKey::OnboardFixCredentialExpiring,
        MessageKey::OnboardCheckCliUntested,
        MessageKey::OnboardCheckCliDetectOnly,
        MessageKey::OnboardCheckDockerUnavailable,
        MessageKey::OnboardWarnSameVendorJudge,
        MessageKey::OnboardWarnSingleJudge,
        MessageKey::OnboardWarnVersionUntested,
        MessageKey::OnboardSuspendLogin,
        MessageKey::OnboardSuspendSetupToken,
        MessageKey::OnboardSuspendWebhook,
        MessageKey::OnboardPromoteStepDaemon,
        MessageKey::OnboardPromoteStepSetupToken,
        MessageKey::OnboardPromoteStepRemote,
        MessageKey::OnboardPromoteStepWebhook,
        MessageKey::OnboardPromoteStepFinish,
        MessageKey::OnboardPromoteDaemonLaunchd,
        MessageKey::OnboardPromoteDaemonSystemd,
        MessageKey::OnboardPromoteDaemonSystemdLinger,
        MessageKey::OnboardPromoteSetupTokenLoginOk,
        MessageKey::OnboardPromoteSetupTokenTokenKeychain,
        MessageKey::OnboardPromoteSetupTokenTokenFile,
        MessageKey::OnboardPromoteRemoteLater,
        MessageKey::OnboardPromoteWebhookKeychain,
        MessageKey::OnboardPromoteWebhookFile,
        MessageKey::OnboardPromoteWebhookTestedKeychain,
        MessageKey::OnboardPromoteWebhookTestedFile,
        MessageKey::OnboardPromoteFinishUnattended,
        MessageKey::PremiseReviewingOtherVendor,
        MessageKey::PremiseReviewingSameVendor,
        MessageKey::PremiseBrokenReplanning,
        MessageKey::PremiseBrokenWeakens,
        MessageKey::PremiseReport,
        MessageKey::PremiseReportWeakens,
        MessageKey::ArenaJudging,
        MessageKey::ArenaAdopted,
        MessageKey::ArenaBothFailed,
        MessageKey::ArenaSplit,
        MessageKey::ArenaSkippedAdmission,
        MessageKey::ArenaSkippedQuota,
        MessageKey::ArenaOption,
        MessageKey::StageChecking,
        MessageKey::StageRedCheck,
        MessageKey::StageJudging,
        MessageKey::StageQueued,
        MessageKey::StageMerging,
        MessageKey::StageWaitingEnv,
        MessageKey::StageGuardrailFailedLint,
        MessageKey::StageGuardrailFailedTypecheck,
        MessageKey::StageGuardrailFailedImportBoundary,
        MessageKey::StageGuardrailFailedUnused,
        MessageKey::StageRatchetRegressed,
        MessageKey::StageGateWeakeningSkipAdded,
        MessageKey::StageGateWeakeningAssertWeakened,
        MessageKey::StageGateWeakeningExceptionSwallowed,
        MessageKey::StageGateWeakeningRuleDisabled,
        MessageKey::StageGateWeakeningEscapeHatch,
        MessageKey::StagePassesOnBase,
        MessageKey::StagePinnedTestFails,
        MessageKey::StageNotRunToolMissing,
        MessageKey::StageNotRunZeroCollected,
        MessageKey::StageNotRunAllSkipped,
        MessageKey::StageNotRunTimeout,
        MessageKey::StageNotRunRunnerCrashed,
        MessageKey::StageNotRunPortInUse,
        MessageKey::StageNotRunBrowserFailed,
        MessageKey::StageExperimentNegative,
        MessageKey::StageExperimentAdopted,
        MessageKey::ProofProgress,
        MessageKey::ProofProgressShots,
        MessageKey::ProofFailedRequired,
        MessageKey::ProofFlaky,
        MessageKey::ProofOptionalFailed,
        MessageKey::ProofTitleScreenshot,
        MessageKey::ProofTitleScreenshotRoute,
        MessageKey::ProofTitleStateChart,
        MessageKey::ProofTitleHttpCheck,
        MessageKey::ProofTitleHttpNoResponse,
        MessageKey::ProofTitleDomCheck,
        MessageKey::ProofTitleCliTranscript,
        MessageKey::ProofTitleMetric,
        MessageKey::ProofTitleLimitCheck,
        MessageKey::ProofTitleLimitCheckSubmission,
        MessageKey::ProofTitleLimitCheckFormatMismatch,
        MessageKey::ProofTitleLaterMilestone,
        MessageKey::ProofTitleNotRun,
        MessageKey::ProofHowPlaywright,
        MessageKey::ProofHowLaterMilestone,
        MessageKey::ProofHowRerun,
        MessageKey::ProofHowRan,
        MessageKey::ProofHowStateChart,
        MessageKey::ProofHowScoringLocal,
        MessageKey::ProofHowScoringDocker,
        MessageKey::ProofHowNotRunToolMissing,
        MessageKey::ProofHowNotRunZeroCollected,
        MessageKey::ProofHowNotRunAllSkipped,
        MessageKey::ProofHowNotRunTimeout,
        MessageKey::ProofHowNotRunRunnerCrashed,
        MessageKey::ProofHowNotRunPortInUse,
        MessageKey::ProofHowNotRunBrowserFailed,
        MessageKey::OneWayWaiting,
        MessageKey::RouteSkipLimitExhausted,
        MessageKey::RouteSkipOwnShareReserved,
        MessageKey::RouteSkipTurnedOff,
        MessageKey::RouteSkipLoginNeeded,
        MessageKey::RouteSkipAdapterOff,
        MessageKey::ReceiptReceived,
        MessageKey::ReceiptApplied,
        MessageKey::ReceiptAppliedKept,
        MessageKey::ReceiptArchived,
        MessageKey::DiagnosisTestFailedAcceptance,
        MessageKey::DiagnosisTestFailedFullTest,
        MessageKey::DiagnosisTestFailedAcceptanceUncounted,
        MessageKey::DiagnosisCheckGuardrailLint,
        MessageKey::DiagnosisCheckGuardrailTypecheck,
        MessageKey::DiagnosisCheckGuardrailImportBoundary,
        MessageKey::DiagnosisCheckGuardrailUnused,
        MessageKey::DiagnosisCheckRatchetRegressed,
        MessageKey::DiagnosisCheckGateWeakeningSkipAdded,
        MessageKey::DiagnosisCheckGateWeakeningAssertWeakened,
        MessageKey::DiagnosisCheckGateWeakeningExceptionSwallowed,
        MessageKey::DiagnosisCheckGateWeakeningRuleDisabled,
        MessageKey::DiagnosisCheckGateWeakeningEscapeHatch,
        MessageKey::DiagnosisCheckPassesOnBase,
        MessageKey::DiagnosisCheckPinnedTestFails,
        MessageKey::DiagnosisCheckNotRunToolMissing,
        MessageKey::DiagnosisCheckNotRunZeroCollected,
        MessageKey::DiagnosisCheckNotRunAllSkipped,
        MessageKey::DiagnosisCheckNotRunTimeout,
        MessageKey::DiagnosisCheckNotRunRunnerCrashed,
        MessageKey::DiagnosisCheckNotRunPortInUse,
        MessageKey::DiagnosisCheckNotRunBrowserFailed,
        MessageKey::DiagnosisBlockedSpecConflict,
        MessageKey::DiagnosisBlockedNeedsContractChange,
        MessageKey::DiagnosisBlockedMissingSubtask,
        MessageKey::DiagnosisBlockedMissingEnv,
        MessageKey::DiagnosisVerdictFail,
        MessageKey::DiagnosisVerdictPassConditional,
        MessageKey::DiagnosisVerdictError,
        MessageKey::DiagnosisVerdictNotJudged,
        MessageKey::DiagnosisDiffSize,
        MessageKey::DiagnosisDiffLines,
        MessageKey::DiagnosisHumanUndo,
        MessageKey::DiagnosisRevertChecksOnly,
        MessageKey::DiagnosisRevertFullChecks,
        MessageKey::DiagnosisSameGateAcceptance,
        MessageKey::DiagnosisSameGateFullTest,
        MessageKey::DiagnosisSameGateCheck,
        MessageKey::DiagnosisSameGateVerdict,
        MessageKey::DiagnosisRecommendVendorUntried,
        MessageKey::DiagnosisRouteOption,
        MessageKey::ViewSnapshot,
        MessageKey::ViewPeek,
        MessageKey::ViewRawLog,
        MessageKey::ViewDiagnosis,
        MessageKey::ViewDiff,
        MessageKey::ViewBriefing,
        MessageKey::ViewBriefings,
        MessageKey::ViewDetect,
        MessageKey::ViewFolder,
        MessageKey::ViewSettings,
        MessageKey::ViewBlueprint,
        MessageKey::ViewPlan,
        MessageKey::ViewOrchestration,
        MessageKey::ViewProof,
        MessageKey::ViewProofText,
        MessageKey::ViewLesson,
        MessageKey::ViewLessons,
        MessageKey::ViewArena,
        MessageKey::ViewDoctor,
        MessageKey::ViewSkills,
        MessageKey::ViewAutocomplete,
        MessageKey::ViewFeatureMaps,
        MessageKey::CopyRunCommand,
        MessageKey::CopyGitSwitch,
        MessageKey::ValueOn,
        MessageKey::ValueOff,
        MessageKey::ValueApprovalReviewImportant,
        MessageKey::ValueApprovalAuto,
        MessageKey::ValueRunModeForeground,
        MessageKey::ValueRunModeUnattended,
        MessageKey::ValueLandingBranch,
        MessageKey::ValueLandingDraftPr,
        MessageKey::ValueLandingMain,
        MessageKey::ValueLocaleAuto,
        MessageKey::ValueLocaleKo,
        MessageKey::ValueLocaleEn,
        MessageKey::ValueGuardrailsStrict,
        MessageKey::ValueGuardrailsLight,
        MessageKey::ValueArenaAsk,
        MessageKey::ValueApiUseWhenAfterSubscription,
        MessageKey::ValueApiUseWhenAlways,
        MessageKey::ValuePremiseReviewAfter,
        MessageKey::ValuePercent,
        MessageKey::ValueUsd,
        MessageKey::ValueVendorAnthropic,
        MessageKey::ValueVendorGoogle,
        MessageKey::ValueVendorOpenai,
        MessageKey::ValueOffering,
        MessageKey::ValuePinAuto,
        MessageKey::ValueMaxWorkersAuto,
        MessageKey::ValueMaxWorkersUpTo,
        MessageKey::ValuePackageApprove,
        MessageKey::ValuePackageReject,
        MessageKey::ValueHillclimbMore,
        MessageKey::ValueHillclimbFinish,
        MessageKey::ValueConnect,
        MessageKey::ConfirmLandingBranch,
        MessageKey::ConfirmLandingMain,
        MessageKey::ConfirmLandingDraftPr,
        MessageKey::ConfirmUndoLastMerge,
        MessageKey::ConfirmUndoGoal,
        MessageKey::ConfirmUnhold,
        MessageKey::ConfirmResumeAll,
        MessageKey::ConfirmSettingApprovalDefaultAuto,
        MessageKey::ConfirmSettingRunModeForeground,
        MessageKey::ConfirmSettingQuotaHumanReservePctLower,
        MessageKey::ConfirmSettingCreditsAllowApiFallbackOn,
        MessageKey::ConfirmSettingCreditsApiUseWhenAlways,
        MessageKey::ConfirmSettingCreditsApiDailyCapUsdRaise,
        MessageKey::ConfirmSettingLandingDefaultMain,
        MessageKey::ConfirmSettingSeedGuardrailsLight,
        MessageKey::ConfirmSettingSeedGuardrailsOff,
        MessageKey::PlaybookSignalStackTrace,
        MessageKey::PlaybookSignalErrorWords,
        MessageKey::PlaybookSignalFailingTest,
        MessageKey::PlaybookSignalHurryWords,
        MessageKey::PlaybookSignalShortDeadline,
        MessageKey::PlaybookSignalMetricWords,
        MessageKey::PlaybookSignalMetricRepo,
        MessageKey::PlaybookSignalCleanupWords,
        MessageKey::PlaybookSignalFromLesson,
        MessageKey::PlaybookSignalNone,
        MessageKey::PlaybookSignalModelDiffers,
        MessageKey::PlaybookSignalPersonChose,
        MessageKey::PrepareDetailGitError,
        MessageKey::PrepareDetailPathRule,
        MessageKey::PrepareDetailInstallFailed,
        MessageKey::PrepareDetailDockerDown,
        MessageKey::PrepareDetailCheckFailed,
        MessageKey::PrepareDetailGuardrailFailedLint,
        MessageKey::PrepareDetailGuardrailFailedTypecheck,
        MessageKey::PrepareDetailGuardrailFailedImportBoundary,
        MessageKey::PrepareDetailGuardrailFailedUnused,
        MessageKey::PrepareDetailFolderNotEmpty,
        MessageKey::ViolationZonesOverlap,
        MessageKey::ViolationBugfixNeedsRepro,
        MessageKey::ViolationBuildWithoutTest,
        MessageKey::ViolationArenaNotPrototype,
        MessageKey::ViolationArenaOptions,
        MessageKey::ViolationArenaCriteria,
        MessageKey::ViolationStateName,
        MessageKey::ViolationTransitionUnknownState,
        MessageKey::ViolationHillclimbNeedsMetric,
        MessageKey::ViolationMilestoneRole,
        MessageKey::ViolationGuardrailUnknownRule,
        MessageKey::ViolationZoneNoSuccessPath,
        MessageKey::ViolationIntake,
        MessageKey::EtaOverrunLimitWait,
        MessageKey::EtaOverrunRetrying,
        MessageKey::EtaOverrunSlowTests,
        MessageKey::SkillHostOnlyMcp,
        MessageKey::SkillHostOnlyNetwork,
        MessageKey::SkillHostOnlyCredentials,
        MessageKey::AutocompleteHold,
        MessageKey::AutocompleteGoal,
        MessageKey::AutocompleteTodo,
        MessageKey::AutocompleteWordtable,
        MessageKey::AutocompleteRecent,
        MessageKey::PlaceBlockedMemory,
        MessageKey::PlaceBlockedCpu,
        MessageKey::PlaceBlockedDisk,
        MessageKey::PlaceBlockedLimit,
        MessageKey::PlaceBlockedLoginHome,
        MessageKey::PlaceBlockedSsh,
        MessageKey::PlaceBlockedStaleSample,
        MessageKey::PlaceBlockedMergeQueue,
        MessageKey::DisabledSingleJudge,
        MessageKey::DisabledNeedsPromote,
        MessageKey::DisabledNoApiKey,
        MessageKey::NotifyOpenOrch,
        MessageKey::NotifyUnhold,
        MessageKey::NotifyGoalDone,
        MessageKey::NotifyApiSwitch,
        MessageKey::NotifySpendSpike,
        MessageKey::NotifyRunawayStop,
        MessageKey::NotifyInfraBreaker,
        MessageKey::NotifyLowDiversityMerge,
        MessageKey::NotifyAutoRevert,
        MessageKey::NotifyAgyLoginLost,
        MessageKey::NotifySetupTokenExpiring,
        MessageKey::NotifyContentBlock,
        MessageKey::LessonSetupLint,
        MessageKey::LessonSetupTypecheck,
        MessageKey::LessonSetupImportBoundary,
        MessageKey::LessonSetupUnused,
        MessageKey::TodoUnholdPremiseTitle,
        MessageKey::TodoUnholdBlockedTitle,
        MessageKey::TodoUnholdOneWayTitle,
        MessageKey::TodoUnholdHumanUndoTitle,
        MessageKey::TodoBriefingUnreadAwayTitle,
        MessageKey::TodoBriefingUnreadMorningTitle,
        MessageKey::TodoProofFailedOptionalTitle,
        MessageKey::TodoUnholdGroupTitle,
        MessageKey::TodoResumeScopeRepoChangedTitle,
        MessageKey::TodoPhase0WaitingNoRouteTitle,
        MessageKey::ConfirmUnholdGroup,
        MessageKey::ConfirmResumeRepo,
        MessageKey::ConfirmGoalCancel,
        MessageKey::ConfirmSingleJudge,
        MessageKey::ErrorSingleJudge,
        MessageKey::RepoChangeConfig,
        MessageKey::RepoChangeHooks,
        MessageKey::RepoChangeRefs,
        MessageKey::RepoChangeWorktrees,
        MessageKey::RepoChangeObjects,
        MessageKey::RepoChangeHead,
        MessageKey::RepoChangeInfo,
        MessageKey::RepoChangeMain,
        MessageKey::RepoChangeNoBaseline,
        MessageKey::CauseAskNoRoute,
        MessageKey::CauseAskNoAnswer,
        MessageKey::Phase0FixedQuestions,
        MessageKey::SizeFiles,
        MessageKey::SizeLines,
        MessageKey::SizeBinary,
        MessageKey::SizePublicApi,
        MessageKey::SizeDependency,
        MessageKey::SizeSensitive,
        MessageKey::SizeUntrustedInputs,
        MessageKey::StageCheckProgress,
        MessageKey::StageCheckFailed,
        MessageKey::StageChecksPassed,
        MessageKey::StageJudgeProgress,
        MessageKey::StageJudgePassed,
        MessageKey::StageJudgeFailed,
        MessageKey::StageJudgeError,
        MessageKey::StageMergeRecheck,
        MessageKey::StageMergeConflict,
        MessageKey::StageMilestoneProof,
        MessageKey::StageMilestoneProofDone,
        MessageKey::ActionGoalCancelLabel,
        MessageKey::ActionGoalAcceptSingleJudgeLabel,
        MessageKey::ActionHoldRetryGroupLabel,
        MessageKey::ViewCardSpec,
        MessageKey::ViewEvents,
        MessageKey::HoldWorkspacePutBack,
        MessageKey::HoldWorkspaceMovedAside,
        MessageKey::HoldWorkspaceNoChanges,
        MessageKey::ChecksStopped,
        MessageKey::ChecksChanged,
        MessageKey::ChecksFullStop,
        MessageKey::UndoLandingBehind,
        MessageKey::UndoRefusedNoChecks,
        MessageKey::UndoRefusedConflict,
        MessageKey::UndoRefusedInProgress,
        MessageKey::UndoRefusedRepository,
        MessageKey::UndoRefusedBranchCheckedOut,
        MessageKey::UndoRefusedUnsavedChanges,
        MessageKey::UndoRefusedBranchMissing,
        MessageKey::UndoRefusedBranchMoved,
        MessageKey::UndoRefusedOtherWork,
        MessageKey::BriefLandingRevertedMain,
        MessageKey::DisabledNotAvailableYet,
        MessageKey::CopyShowFiles,
        MessageKey::TodoOfferingOffTitle,
        MessageKey::TodoLimitsExhaustedTitle,
        MessageKey::TodoLimitsExhaustedUnknownTitle,
        MessageKey::TodoPaidCreditsTitle,
        MessageKey::TodoCredentialMissingCliTitle,
        MessageKey::TodoCliStoppedCliTitle,
        MessageKey::TodoCliRefusedCliTitle,
        MessageKey::TodoControlApplyRefusedTitle,
        MessageKey::RouteOffContentRefused,
        MessageKey::RouteOffModelGone,
        MessageKey::RouteOffCliChanged,
        MessageKey::RouteOffSecretLeaked,
        MessageKey::PlaceBlockedProcesses,
        MessageKey::PlanNoteSizeRaised,
        MessageKey::PlanNoteNamesTestFile,
        MessageKey::PlanNoteNamesOutsideFile,
        MessageKey::PlanNoteJoinedLineage,
        MessageKey::ViolationControlFile,
        MessageKey::ActionCardStartLabel,
        MessageKey::HoldWorkspaceBrokenRule,
        MessageKey::BriefLandingFallbackHeld,
        MessageKey::BriefLandingFallbackFilter,
        MessageKey::BriefLandingFallbackGit,
        MessageKey::BriefLandingFallbackOneJudge,
        MessageKey::BriefLandingAutoFailed,
        MessageKey::ConfirmGoalSetAuto,
        MessageKey::UndoRefusedMainMoved,
        MessageKey::ViolationNoSuccessProof,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            MessageKey::TodoResumeAllTitle => "todo.resume_all.title",
            MessageKey::TodoResumePauseTitle => "todo.resume_pause.title",
            MessageKey::TodoResumeScopeTitle => "todo.resume_scope.title",
            MessageKey::TodoUnholdTitle => "todo.unhold.title",
            MessageKey::TodoPackageRequestTitle => "todo.package_request.title",
            MessageKey::TodoPackageRequestUpgradeTitle => "todo.package_request.upgrade.title",
            MessageKey::TodoPackageRequestRemoveTitle => "todo.package_request.remove.title",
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
            MessageKey::TodoPackageAutoInstalledUpgradeTitle => {
                "todo.package_auto_installed.upgrade.title"
            }
            MessageKey::TodoPackageAutoInstalledRemoveTitle => {
                "todo.package_auto_installed.remove.title"
            }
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
            MessageKey::ActionBlueprintHoldLabel => "action.blueprint_hold.label",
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
            MessageKey::ActionSettingsSetListLabel => "action.settings_set_list.label",
            MessageKey::ActionSettingsPinLabel => "action.settings_pin.label",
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
            MessageKey::SettingMemoryMaxWorkers => "setting.memory.max_workers",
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
            MessageKey::BriefBannerGoalDone => "brief.banner.goal_done",
            MessageKey::BriefBannerAway => "brief.banner.away",
            MessageKey::BriefBannerMorning => "brief.banner.morning",
            MessageKey::BriefLandingDoneBranch => "brief.landing.done_branch",
            MessageKey::BriefLandingDoneMain => "brief.landing.done_main",
            MessageKey::BriefLandingDoneDraftPr => "brief.landing.done_draft_pr",
            MessageKey::BriefLandingFallbackDirty => "brief.landing.fallback_dirty",
            MessageKey::BriefLandingFallbackNotFf => "brief.landing.fallback_not_ff",
            MessageKey::BriefLandingBranchMoved => "brief.landing.branch_moved",
            MessageKey::BriefLandingRevertedBranch => "brief.landing.reverted_branch",
            MessageKey::BriefItemGoalOpen => "brief.item.goal_open",
            MessageKey::BriefItemHillclimbMinMet => "brief.item.hillclimb.min_met",
            MessageKey::BriefItemHillclimbMinUnmet => "brief.item.hillclimb.min_unmet",
            MessageKey::BriefItemLanded => "brief.item.landed",
            MessageKey::BriefItemLandedMain => "brief.item.landed_main",
            MessageKey::BriefItemUnhold => "brief.item.unhold",
            MessageKey::BriefItemM1Preview => "brief.item.m1_preview",
            MessageKey::BriefItemProofFailed => "brief.item.proof_failed",
            MessageKey::BriefItemLessonSuggest => "brief.item.lesson_suggest",
            MessageKey::BriefStubLoopback => "brief.stub.loopback",
            MessageKey::BriefAssumeLocalScoring => "brief.assume.local_scoring",
            MessageKey::BriefAssumeNoGpu => "brief.assume.no_gpu",
            MessageKey::OnboardSelectBypassTerminalApp => "onboard.select_bypass.terminal_app",
            MessageKey::OnboardSelectBypassIterm2 => "onboard.select_bypass.iterm2",
            MessageKey::OnboardSelectBypassShiftDrag => "onboard.select_bypass.shift_drag",
            MessageKey::OnboardSelectBypassUnknown => "onboard.select_bypass.unknown",
            MessageKey::OnboardCheckNoCli => "onboard.check.no_cli",
            MessageKey::OnboardFixNoCli => "onboard.fix.no_cli",
            MessageKey::OnboardCheckNoRoute => "onboard.check.no_route",
            MessageKey::OnboardFixNoRoute => "onboard.fix.no_route",
            MessageKey::OnboardCheckGitMissing => "onboard.check.git_missing",
            MessageKey::OnboardFixGitMissing => "onboard.fix.git_missing",
            MessageKey::OnboardCheckSecretsPerms => "onboard.check.secrets_perms",
            MessageKey::OnboardFixSecretsPerms => "onboard.fix.secrets_perms",
            MessageKey::OnboardCheckAgentTerminal => "onboard.check.agent_terminal",
            MessageKey::OnboardFixAgentTerminal => "onboard.fix.agent_terminal",
            MessageKey::OnboardCheckLoginMissing => "onboard.check.login_missing",
            MessageKey::OnboardFixLoginMissing => "onboard.fix.login_missing",
            MessageKey::OnboardCheckCredentialExpiring => "onboard.check.credential_expiring",
            MessageKey::OnboardFixCredentialExpiring => "onboard.fix.credential_expiring",
            MessageKey::OnboardCheckCliUntested => "onboard.check.cli_untested",
            MessageKey::OnboardCheckCliDetectOnly => "onboard.check.cli_detect_only",
            MessageKey::OnboardCheckDockerUnavailable => "onboard.check.docker_unavailable",
            MessageKey::OnboardWarnSameVendorJudge => "onboard.warn.same_vendor_judge",
            MessageKey::OnboardWarnSingleJudge => "onboard.warn.single_judge",
            MessageKey::OnboardWarnVersionUntested => "onboard.warn.version_untested",
            MessageKey::OnboardSuspendLogin => "onboard.suspend.login",
            MessageKey::OnboardSuspendSetupToken => "onboard.suspend.setup_token",
            MessageKey::OnboardSuspendWebhook => "onboard.suspend.webhook",
            MessageKey::OnboardPromoteStepDaemon => "onboard.promote_step.daemon",
            MessageKey::OnboardPromoteStepSetupToken => "onboard.promote_step.setup_token",
            MessageKey::OnboardPromoteStepRemote => "onboard.promote_step.remote",
            MessageKey::OnboardPromoteStepWebhook => "onboard.promote_step.webhook",
            MessageKey::OnboardPromoteStepFinish => "onboard.promote_step.finish",
            MessageKey::OnboardPromoteDaemonLaunchd => "onboard.promote.daemon.launchd",
            MessageKey::OnboardPromoteDaemonSystemd => "onboard.promote.daemon.systemd",
            MessageKey::OnboardPromoteDaemonSystemdLinger => {
                "onboard.promote.daemon.systemd_linger"
            }
            MessageKey::OnboardPromoteSetupTokenLoginOk => "onboard.promote.setup_token.login_ok",
            MessageKey::OnboardPromoteSetupTokenTokenKeychain => {
                "onboard.promote.setup_token.token_keychain"
            }
            MessageKey::OnboardPromoteSetupTokenTokenFile => {
                "onboard.promote.setup_token.token_file"
            }
            MessageKey::OnboardPromoteRemoteLater => "onboard.promote.remote.later",
            MessageKey::OnboardPromoteWebhookKeychain => "onboard.promote.webhook.keychain",
            MessageKey::OnboardPromoteWebhookFile => "onboard.promote.webhook.file",
            MessageKey::OnboardPromoteWebhookTestedKeychain => {
                "onboard.promote.webhook.tested_keychain"
            }
            MessageKey::OnboardPromoteWebhookTestedFile => "onboard.promote.webhook.tested_file",
            MessageKey::OnboardPromoteFinishUnattended => "onboard.promote.finish.unattended",
            MessageKey::PremiseReviewingOtherVendor => "premise.reviewing.other_vendor",
            MessageKey::PremiseReviewingSameVendor => "premise.reviewing.same_vendor",
            MessageKey::PremiseBrokenReplanning => "premise.broken.replanning",
            MessageKey::PremiseBrokenWeakens => "premise.broken.weakens",
            MessageKey::PremiseReport => "premise.report",
            MessageKey::PremiseReportWeakens => "premise.report_weakens",
            MessageKey::ArenaJudging => "arena.judging",
            MessageKey::ArenaAdopted => "arena.adopted",
            MessageKey::ArenaBothFailed => "arena.both_failed",
            MessageKey::ArenaSplit => "arena.split",
            MessageKey::ArenaSkippedAdmission => "arena.skipped.admission",
            MessageKey::ArenaSkippedQuota => "arena.skipped.quota",
            MessageKey::ArenaOption => "arena.option",
            MessageKey::StageChecking => "stage.checking",
            MessageKey::StageRedCheck => "stage.red_check",
            MessageKey::StageJudging => "stage.judging",
            MessageKey::StageQueued => "stage.queued",
            MessageKey::StageMerging => "stage.merging",
            MessageKey::StageWaitingEnv => "stage.waiting_env",
            MessageKey::StageGuardrailFailedLint => "stage.guardrail_failed.lint",
            MessageKey::StageGuardrailFailedTypecheck => "stage.guardrail_failed.typecheck",
            MessageKey::StageGuardrailFailedImportBoundary => {
                "stage.guardrail_failed.import_boundary"
            }
            MessageKey::StageGuardrailFailedUnused => "stage.guardrail_failed.unused",
            MessageKey::StageRatchetRegressed => "stage.ratchet_regressed",
            MessageKey::StageGateWeakeningSkipAdded => "stage.gate_weakening.skip_added",
            MessageKey::StageGateWeakeningAssertWeakened => "stage.gate_weakening.assert_weakened",
            MessageKey::StageGateWeakeningExceptionSwallowed => {
                "stage.gate_weakening.exception_swallowed"
            }
            MessageKey::StageGateWeakeningRuleDisabled => "stage.gate_weakening.rule_disabled",
            MessageKey::StageGateWeakeningEscapeHatch => "stage.gate_weakening.escape_hatch",
            MessageKey::StagePassesOnBase => "stage.passes_on_base",
            MessageKey::StagePinnedTestFails => "stage.pinned_test_fails",
            MessageKey::StageNotRunToolMissing => "stage.not_run.tool_missing",
            MessageKey::StageNotRunZeroCollected => "stage.not_run.zero_collected",
            MessageKey::StageNotRunAllSkipped => "stage.not_run.all_skipped",
            MessageKey::StageNotRunTimeout => "stage.not_run.timeout",
            MessageKey::StageNotRunRunnerCrashed => "stage.not_run.runner_crashed",
            MessageKey::StageNotRunPortInUse => "stage.not_run.port_in_use",
            MessageKey::StageNotRunBrowserFailed => "stage.not_run.browser_failed",
            MessageKey::StageExperimentNegative => "stage.experiment.negative",
            MessageKey::StageExperimentAdopted => "stage.experiment.adopted",
            MessageKey::ProofProgress => "proof.progress",
            MessageKey::ProofProgressShots => "proof.progress_shots",
            MessageKey::ProofFailedRequired => "proof.failed_required",
            MessageKey::ProofFlaky => "proof.flaky",
            MessageKey::ProofOptionalFailed => "proof.optional_failed",
            MessageKey::ProofTitleScreenshot => "proof.title.screenshot",
            MessageKey::ProofTitleScreenshotRoute => "proof.title.screenshot_route",
            MessageKey::ProofTitleStateChart => "proof.title.state_chart",
            MessageKey::ProofTitleHttpCheck => "proof.title.http_check",
            MessageKey::ProofTitleHttpNoResponse => "proof.title.http_no_response",
            MessageKey::ProofTitleDomCheck => "proof.title.dom_check",
            MessageKey::ProofTitleCliTranscript => "proof.title.cli_transcript",
            MessageKey::ProofTitleMetric => "proof.title.metric",
            MessageKey::ProofTitleLimitCheck => "proof.title.limit_check",
            MessageKey::ProofTitleLimitCheckSubmission => "proof.title.limit_check_submission",
            MessageKey::ProofTitleLimitCheckFormatMismatch => {
                "proof.title.limit_check_format_mismatch"
            }
            MessageKey::ProofTitleLaterMilestone => "proof.title.later_milestone",
            MessageKey::ProofTitleNotRun => "proof.title.not_run",
            MessageKey::ProofHowPlaywright => "proof.how.playwright",
            MessageKey::ProofHowLaterMilestone => "proof.how.later_milestone",
            MessageKey::ProofHowRerun => "proof.how.rerun",
            MessageKey::ProofHowRan => "proof.how.ran",
            MessageKey::ProofHowStateChart => "proof.how.state_chart",
            MessageKey::ProofHowScoringLocal => "proof.how.scoring_local",
            MessageKey::ProofHowScoringDocker => "proof.how.scoring_docker",
            MessageKey::ProofHowNotRunToolMissing => "proof.how.not_run.tool_missing",
            MessageKey::ProofHowNotRunZeroCollected => "proof.how.not_run.zero_collected",
            MessageKey::ProofHowNotRunAllSkipped => "proof.how.not_run.all_skipped",
            MessageKey::ProofHowNotRunTimeout => "proof.how.not_run.timeout",
            MessageKey::ProofHowNotRunRunnerCrashed => "proof.how.not_run.runner_crashed",
            MessageKey::ProofHowNotRunPortInUse => "proof.how.not_run.port_in_use",
            MessageKey::ProofHowNotRunBrowserFailed => "proof.how.not_run.browser_failed",
            MessageKey::OneWayWaiting => "one_way.waiting",
            MessageKey::RouteSkipLimitExhausted => "route.skip.limit_exhausted",
            MessageKey::RouteSkipOwnShareReserved => "route.skip.own_share_reserved",
            MessageKey::RouteSkipTurnedOff => "route.skip.turned_off",
            MessageKey::RouteSkipLoginNeeded => "route.skip.login_needed",
            MessageKey::RouteSkipAdapterOff => "route.skip.adapter_off",
            MessageKey::ReceiptReceived => "receipt.received",
            MessageKey::ReceiptApplied => "receipt.applied",
            MessageKey::ReceiptAppliedKept => "receipt.applied_kept",
            MessageKey::ReceiptArchived => "receipt.archived",
            MessageKey::DiagnosisTestFailedAcceptance => "diagnosis.test_failed.acceptance",
            MessageKey::DiagnosisTestFailedFullTest => "diagnosis.test_failed.full_test",
            MessageKey::DiagnosisTestFailedAcceptanceUncounted => {
                "diagnosis.test_failed.acceptance_uncounted"
            }
            MessageKey::DiagnosisCheckGuardrailLint => "diagnosis.check.guardrail.lint",
            MessageKey::DiagnosisCheckGuardrailTypecheck => "diagnosis.check.guardrail.typecheck",
            MessageKey::DiagnosisCheckGuardrailImportBoundary => {
                "diagnosis.check.guardrail.import_boundary"
            }
            MessageKey::DiagnosisCheckGuardrailUnused => "diagnosis.check.guardrail.unused",
            MessageKey::DiagnosisCheckRatchetRegressed => "diagnosis.check.ratchet_regressed",
            MessageKey::DiagnosisCheckGateWeakeningSkipAdded => {
                "diagnosis.check.gate_weakening.skip_added"
            }
            MessageKey::DiagnosisCheckGateWeakeningAssertWeakened => {
                "diagnosis.check.gate_weakening.assert_weakened"
            }
            MessageKey::DiagnosisCheckGateWeakeningExceptionSwallowed => {
                "diagnosis.check.gate_weakening.exception_swallowed"
            }
            MessageKey::DiagnosisCheckGateWeakeningRuleDisabled => {
                "diagnosis.check.gate_weakening.rule_disabled"
            }
            MessageKey::DiagnosisCheckGateWeakeningEscapeHatch => {
                "diagnosis.check.gate_weakening.escape_hatch"
            }
            MessageKey::DiagnosisCheckPassesOnBase => "diagnosis.check.passes_on_base",
            MessageKey::DiagnosisCheckPinnedTestFails => "diagnosis.check.pinned_test_fails",
            MessageKey::DiagnosisCheckNotRunToolMissing => "diagnosis.check.not_run.tool_missing",
            MessageKey::DiagnosisCheckNotRunZeroCollected => {
                "diagnosis.check.not_run.zero_collected"
            }
            MessageKey::DiagnosisCheckNotRunAllSkipped => "diagnosis.check.not_run.all_skipped",
            MessageKey::DiagnosisCheckNotRunTimeout => "diagnosis.check.not_run.timeout",
            MessageKey::DiagnosisCheckNotRunRunnerCrashed => {
                "diagnosis.check.not_run.runner_crashed"
            }
            MessageKey::DiagnosisCheckNotRunPortInUse => "diagnosis.check.not_run.port_in_use",
            MessageKey::DiagnosisCheckNotRunBrowserFailed => {
                "diagnosis.check.not_run.browser_failed"
            }
            MessageKey::DiagnosisBlockedSpecConflict => "diagnosis.blocked.spec_conflict",
            MessageKey::DiagnosisBlockedNeedsContractChange => {
                "diagnosis.blocked.needs_contract_change"
            }
            MessageKey::DiagnosisBlockedMissingSubtask => "diagnosis.blocked.missing_subtask",
            MessageKey::DiagnosisBlockedMissingEnv => "diagnosis.blocked.missing_env",
            MessageKey::DiagnosisVerdictFail => "diagnosis.verdict.fail",
            MessageKey::DiagnosisVerdictPassConditional => "diagnosis.verdict.pass_conditional",
            MessageKey::DiagnosisVerdictError => "diagnosis.verdict.error",
            MessageKey::DiagnosisVerdictNotJudged => "diagnosis.verdict.not_judged",
            MessageKey::DiagnosisDiffSize => "diagnosis.diff_size",
            MessageKey::DiagnosisDiffLines => "diagnosis.diff_lines",
            MessageKey::DiagnosisHumanUndo => "diagnosis.human_undo",
            MessageKey::DiagnosisRevertChecksOnly => "diagnosis.revert.checks_only",
            MessageKey::DiagnosisRevertFullChecks => "diagnosis.revert.full_checks",
            MessageKey::DiagnosisSameGateAcceptance => "diagnosis.same_gate.acceptance",
            MessageKey::DiagnosisSameGateFullTest => "diagnosis.same_gate.full_test",
            MessageKey::DiagnosisSameGateCheck => "diagnosis.same_gate.check",
            MessageKey::DiagnosisSameGateVerdict => "diagnosis.same_gate.verdict",
            MessageKey::DiagnosisRecommendVendorUntried => "diagnosis.recommend.vendor_untried",
            MessageKey::DiagnosisRouteOption => "diagnosis.route_option",
            MessageKey::ViewSnapshot => "view.snapshot",
            MessageKey::ViewPeek => "view.peek",
            MessageKey::ViewRawLog => "view.raw_log",
            MessageKey::ViewDiagnosis => "view.diagnosis",
            MessageKey::ViewDiff => "view.diff",
            MessageKey::ViewBriefing => "view.briefing",
            MessageKey::ViewBriefings => "view.briefings",
            MessageKey::ViewDetect => "view.detect",
            MessageKey::ViewFolder => "view.folder",
            MessageKey::ViewSettings => "view.settings",
            MessageKey::ViewBlueprint => "view.blueprint",
            MessageKey::ViewPlan => "view.plan",
            MessageKey::ViewOrchestration => "view.orchestration",
            MessageKey::ViewProof => "view.proof",
            MessageKey::ViewProofText => "view.proof_text",
            MessageKey::ViewLesson => "view.lesson",
            MessageKey::ViewLessons => "view.lessons",
            MessageKey::ViewArena => "view.arena",
            MessageKey::ViewDoctor => "view.doctor",
            MessageKey::ViewSkills => "view.skills",
            MessageKey::ViewAutocomplete => "view.autocomplete",
            MessageKey::ViewFeatureMaps => "view.feature_maps",
            MessageKey::CopyRunCommand => "copy.run_command",
            MessageKey::CopyGitSwitch => "copy.git_switch",
            MessageKey::ValueOn => "value.on",
            MessageKey::ValueOff => "value.off",
            MessageKey::ValueApprovalReviewImportant => "value.approval.review_important",
            MessageKey::ValueApprovalAuto => "value.approval.auto",
            MessageKey::ValueRunModeForeground => "value.run_mode.foreground",
            MessageKey::ValueRunModeUnattended => "value.run_mode.unattended",
            MessageKey::ValueLandingBranch => "value.landing.branch",
            MessageKey::ValueLandingDraftPr => "value.landing.draft_pr",
            MessageKey::ValueLandingMain => "value.landing.main",
            MessageKey::ValueLocaleAuto => "value.locale.auto",
            MessageKey::ValueLocaleKo => "value.locale.ko",
            MessageKey::ValueLocaleEn => "value.locale.en",
            MessageKey::ValueGuardrailsStrict => "value.guardrails.strict",
            MessageKey::ValueGuardrailsLight => "value.guardrails.light",
            MessageKey::ValueArenaAsk => "value.arena.ask",
            MessageKey::ValueApiUseWhenAfterSubscription => "value.api_use_when.after_subscription",
            MessageKey::ValueApiUseWhenAlways => "value.api_use_when.always",
            MessageKey::ValuePremiseReviewAfter => "value.premise_review.after",
            MessageKey::ValuePercent => "value.percent",
            MessageKey::ValueUsd => "value.usd",
            MessageKey::ValueVendorAnthropic => "value.vendor.anthropic",
            MessageKey::ValueVendorGoogle => "value.vendor.google",
            MessageKey::ValueVendorOpenai => "value.vendor.openai",
            MessageKey::ValueOffering => "value.offering",
            MessageKey::ValuePinAuto => "value.pin_auto",
            MessageKey::ValueMaxWorkersAuto => "value.max_workers.auto",
            MessageKey::ValueMaxWorkersUpTo => "value.max_workers.up_to",
            MessageKey::ValuePackageApprove => "value.package.approve",
            MessageKey::ValuePackageReject => "value.package.reject",
            MessageKey::ValueHillclimbMore => "value.hillclimb.more",
            MessageKey::ValueHillclimbFinish => "value.hillclimb.finish",
            MessageKey::ValueConnect => "value.connect",
            MessageKey::ConfirmLandingBranch => "confirm.landing.branch",
            MessageKey::ConfirmLandingMain => "confirm.landing.main",
            MessageKey::ConfirmLandingDraftPr => "confirm.landing.draft_pr",
            MessageKey::ConfirmUndoLastMerge => "confirm.undo_last_merge",
            MessageKey::ConfirmUndoGoal => "confirm.undo_goal",
            MessageKey::ConfirmUnhold => "confirm.unhold",
            MessageKey::ConfirmResumeAll => "confirm.resume_all",
            MessageKey::ConfirmSettingApprovalDefaultAuto => {
                "confirm.setting.approval.default.auto"
            }
            MessageKey::ConfirmSettingRunModeForeground => "confirm.setting.run.mode.foreground",
            MessageKey::ConfirmSettingQuotaHumanReservePctLower => {
                "confirm.setting.quota.human_reserve_pct.lower"
            }
            MessageKey::ConfirmSettingCreditsAllowApiFallbackOn => {
                "confirm.setting.credits.allow_api_fallback.on"
            }
            MessageKey::ConfirmSettingCreditsApiUseWhenAlways => {
                "confirm.setting.credits.api_use_when.always"
            }
            MessageKey::ConfirmSettingCreditsApiDailyCapUsdRaise => {
                "confirm.setting.credits.api_daily_cap_usd.raise"
            }
            MessageKey::ConfirmSettingLandingDefaultMain => "confirm.setting.landing.default.main",
            MessageKey::ConfirmSettingSeedGuardrailsLight => {
                "confirm.setting.seed.guardrails.light"
            }
            MessageKey::ConfirmSettingSeedGuardrailsOff => "confirm.setting.seed.guardrails.off",
            MessageKey::PlaybookSignalStackTrace => "playbook.signal.stack_trace",
            MessageKey::PlaybookSignalErrorWords => "playbook.signal.error_words",
            MessageKey::PlaybookSignalFailingTest => "playbook.signal.failing_test",
            MessageKey::PlaybookSignalHurryWords => "playbook.signal.hurry_words",
            MessageKey::PlaybookSignalShortDeadline => "playbook.signal.short_deadline",
            MessageKey::PlaybookSignalMetricWords => "playbook.signal.metric_words",
            MessageKey::PlaybookSignalMetricRepo => "playbook.signal.metric_repo",
            MessageKey::PlaybookSignalCleanupWords => "playbook.signal.cleanup_words",
            MessageKey::PlaybookSignalFromLesson => "playbook.signal.from_lesson",
            MessageKey::PlaybookSignalNone => "playbook.signal.none",
            MessageKey::PlaybookSignalModelDiffers => "playbook.signal.model_differs",
            MessageKey::PlaybookSignalPersonChose => "playbook.signal.person_chose",
            MessageKey::PrepareDetailGitError => "prepare.detail.git_error",
            MessageKey::PrepareDetailPathRule => "prepare.detail.path_rule",
            MessageKey::PrepareDetailInstallFailed => "prepare.detail.install_failed",
            MessageKey::PrepareDetailDockerDown => "prepare.detail.docker_down",
            MessageKey::PrepareDetailCheckFailed => "prepare.detail.check_failed",
            MessageKey::PrepareDetailGuardrailFailedLint => "prepare.detail.guardrail_failed.lint",
            MessageKey::PrepareDetailGuardrailFailedTypecheck => {
                "prepare.detail.guardrail_failed.typecheck"
            }
            MessageKey::PrepareDetailGuardrailFailedImportBoundary => {
                "prepare.detail.guardrail_failed.import_boundary"
            }
            MessageKey::PrepareDetailGuardrailFailedUnused => {
                "prepare.detail.guardrail_failed.unused"
            }
            MessageKey::PrepareDetailFolderNotEmpty => "prepare.detail.folder_not_empty",
            MessageKey::ViolationZonesOverlap => "violation.zones_overlap",
            MessageKey::ViolationBugfixNeedsRepro => "violation.bugfix_needs_repro",
            MessageKey::ViolationBuildWithoutTest => "violation.build_without_test",
            MessageKey::ViolationArenaNotPrototype => "violation.arena_not_prototype",
            MessageKey::ViolationArenaOptions => "violation.arena_options",
            MessageKey::ViolationArenaCriteria => "violation.arena_criteria",
            MessageKey::ViolationStateName => "violation.state_name",
            MessageKey::ViolationTransitionUnknownState => "violation.transition_unknown_state",
            MessageKey::ViolationHillclimbNeedsMetric => "violation.hillclimb_needs_metric",
            MessageKey::ViolationMilestoneRole => "violation.milestone_role",
            MessageKey::ViolationGuardrailUnknownRule => "violation.guardrail_unknown_rule",
            MessageKey::ViolationZoneNoSuccessPath => "violation.zone_no_success_path",
            MessageKey::ViolationIntake => "violation.intake",
            MessageKey::EtaOverrunLimitWait => "eta.overrun.limit_wait",
            MessageKey::EtaOverrunRetrying => "eta.overrun.retrying",
            MessageKey::EtaOverrunSlowTests => "eta.overrun.slow_tests",
            MessageKey::SkillHostOnlyMcp => "skill.host_only.mcp",
            MessageKey::SkillHostOnlyNetwork => "skill.host_only.network",
            MessageKey::SkillHostOnlyCredentials => "skill.host_only.credentials",
            MessageKey::AutocompleteHold => "autocomplete.hold",
            MessageKey::AutocompleteGoal => "autocomplete.goal",
            MessageKey::AutocompleteTodo => "autocomplete.todo",
            MessageKey::AutocompleteWordtable => "autocomplete.wordtable",
            MessageKey::AutocompleteRecent => "autocomplete.recent",
            MessageKey::PlaceBlockedMemory => "place.blocked.memory",
            MessageKey::PlaceBlockedCpu => "place.blocked.cpu",
            MessageKey::PlaceBlockedDisk => "place.blocked.disk",
            MessageKey::PlaceBlockedLimit => "place.blocked.limit",
            MessageKey::PlaceBlockedLoginHome => "place.blocked.login_home",
            MessageKey::PlaceBlockedSsh => "place.blocked.ssh",
            MessageKey::PlaceBlockedStaleSample => "place.blocked.stale_sample",
            MessageKey::PlaceBlockedMergeQueue => "place.blocked.merge_queue",
            MessageKey::DisabledSingleJudge => "disabled.single_judge",
            MessageKey::DisabledNeedsPromote => "disabled.needs_promote",
            MessageKey::DisabledNoApiKey => "disabled.no_api_key",
            MessageKey::NotifyOpenOrch => "notify.open_orch",
            MessageKey::NotifyUnhold => "notify.unhold",
            MessageKey::NotifyGoalDone => "notify.goal_done",
            MessageKey::NotifyApiSwitch => "notify.api_switch",
            MessageKey::NotifySpendSpike => "notify.spend_spike",
            MessageKey::NotifyRunawayStop => "notify.runaway_stop",
            MessageKey::NotifyInfraBreaker => "notify.infra_breaker",
            MessageKey::NotifyLowDiversityMerge => "notify.low_diversity_merge",
            MessageKey::NotifyAutoRevert => "notify.auto_revert",
            MessageKey::NotifyAgyLoginLost => "notify.agy_login_lost",
            MessageKey::NotifySetupTokenExpiring => "notify.setup_token_expiring",
            MessageKey::NotifyContentBlock => "notify.content_block",
            MessageKey::LessonSetupLint => "lesson.setup.lint",
            MessageKey::LessonSetupTypecheck => "lesson.setup.typecheck",
            MessageKey::LessonSetupImportBoundary => "lesson.setup.import_boundary",
            MessageKey::LessonSetupUnused => "lesson.setup.unused",
            MessageKey::TodoUnholdPremiseTitle => "todo.unhold.premise.title",
            MessageKey::TodoUnholdBlockedTitle => "todo.unhold.blocked.title",
            MessageKey::TodoUnholdOneWayTitle => "todo.unhold.one_way.title",
            MessageKey::TodoUnholdHumanUndoTitle => "todo.unhold.human_undo.title",
            MessageKey::TodoBriefingUnreadAwayTitle => "todo.briefing_unread.away.title",
            MessageKey::TodoBriefingUnreadMorningTitle => "todo.briefing_unread.morning.title",
            MessageKey::TodoProofFailedOptionalTitle => "todo.proof_failed.optional.title",
            MessageKey::TodoUnholdGroupTitle => "todo.unhold.group.title",
            MessageKey::TodoResumeScopeRepoChangedTitle => "todo.resume_scope.repo_changed.title",
            MessageKey::TodoPhase0WaitingNoRouteTitle => "todo.phase0_waiting.no_route.title",
            MessageKey::ConfirmUnholdGroup => "confirm.unhold_group",
            MessageKey::ConfirmResumeRepo => "confirm.resume_repo",
            MessageKey::ConfirmGoalCancel => "confirm.goal_cancel",
            MessageKey::ConfirmSingleJudge => "confirm.single_judge",
            MessageKey::ErrorSingleJudge => "error.single_judge",
            MessageKey::RepoChangeConfig => "repo_change.config",
            MessageKey::RepoChangeHooks => "repo_change.hooks",
            MessageKey::RepoChangeRefs => "repo_change.refs",
            MessageKey::RepoChangeWorktrees => "repo_change.worktrees",
            MessageKey::RepoChangeObjects => "repo_change.objects",
            MessageKey::RepoChangeHead => "repo_change.head",
            MessageKey::RepoChangeInfo => "repo_change.info",
            MessageKey::RepoChangeMain => "repo_change.main",
            MessageKey::RepoChangeNoBaseline => "repo_change.no_baseline",
            MessageKey::CauseAskNoRoute => "cause_ask.no_route",
            MessageKey::CauseAskNoAnswer => "cause_ask.no_answer",
            MessageKey::Phase0FixedQuestions => "phase0.fixed_questions",
            MessageKey::SizeFiles => "size.files",
            MessageKey::SizeLines => "size.lines",
            MessageKey::SizeBinary => "size.binary",
            MessageKey::SizePublicApi => "size.public_api",
            MessageKey::SizeDependency => "size.dependency",
            MessageKey::SizeSensitive => "size.sensitive",
            MessageKey::SizeUntrustedInputs => "size.untrusted_inputs",
            MessageKey::StageCheckProgress => "stage.check_progress",
            MessageKey::StageCheckFailed => "stage.check_failed",
            MessageKey::StageChecksPassed => "stage.checks_passed",
            MessageKey::StageJudgeProgress => "stage.judge_progress",
            MessageKey::StageJudgePassed => "stage.judge_passed",
            MessageKey::StageJudgeFailed => "stage.judge_failed",
            MessageKey::StageJudgeError => "stage.judge_error",
            MessageKey::StageMergeRecheck => "stage.merge_recheck",
            MessageKey::StageMergeConflict => "stage.merge_conflict",
            MessageKey::StageMilestoneProof => "stage.milestone_proof",
            MessageKey::StageMilestoneProofDone => "stage.milestone_proof_done",
            MessageKey::ActionGoalCancelLabel => "action.goal_cancel.label",
            MessageKey::ActionGoalAcceptSingleJudgeLabel => "action.goal_accept_single_judge.label",
            MessageKey::ActionHoldRetryGroupLabel => "action.hold_retry_group.label",
            MessageKey::ViewCardSpec => "view.card_spec",
            MessageKey::ViewEvents => "view.events",
            MessageKey::HoldWorkspacePutBack => "hold.workspace.put_back",
            MessageKey::HoldWorkspaceMovedAside => "hold.workspace.moved_aside",
            MessageKey::HoldWorkspaceNoChanges => "hold.workspace.no_changes",
            MessageKey::ChecksStopped => "checks.stopped",
            MessageKey::ChecksChanged => "checks.changed",
            MessageKey::ChecksFullStop => "checks.full_stop",
            MessageKey::UndoLandingBehind => "undo.landing_behind",
            MessageKey::UndoRefusedNoChecks => "undo.refused.no_checks",
            MessageKey::UndoRefusedConflict => "undo.refused.conflict",
            MessageKey::UndoRefusedInProgress => "undo.refused.in_progress",
            MessageKey::UndoRefusedRepository => "undo.refused.repository",
            MessageKey::UndoRefusedBranchCheckedOut => "undo.refused.branch_checked_out",
            MessageKey::UndoRefusedUnsavedChanges => "undo.refused.unsaved_changes",
            MessageKey::UndoRefusedBranchMissing => "undo.refused.branch_missing",
            MessageKey::UndoRefusedBranchMoved => "undo.refused.branch_moved",
            MessageKey::UndoRefusedOtherWork => "undo.refused.other_work",
            MessageKey::BriefLandingRevertedMain => "brief.landing.reverted_main",
            MessageKey::DisabledNotAvailableYet => "disabled.not_available_yet",
            MessageKey::CopyShowFiles => "copy.show_files",
            MessageKey::TodoOfferingOffTitle => "todo.offering_off.title",
            MessageKey::TodoLimitsExhaustedTitle => "todo.limits_exhausted.title",
            MessageKey::TodoLimitsExhaustedUnknownTitle => "todo.limits_exhausted.unknown.title",
            MessageKey::TodoPaidCreditsTitle => "todo.paid_credits.title",
            MessageKey::TodoCredentialMissingCliTitle => "todo.credential_missing.cli.title",
            MessageKey::TodoCliStoppedCliTitle => "todo.cli_stopped.cli.title",
            MessageKey::TodoCliRefusedCliTitle => "todo.cli_refused.cli.title",
            MessageKey::TodoControlApplyRefusedTitle => "todo.control_apply.refused.title",
            MessageKey::RouteOffContentRefused => "route.off.content_refused",
            MessageKey::RouteOffModelGone => "route.off.model_gone",
            MessageKey::RouteOffCliChanged => "route.off.cli_changed",
            MessageKey::RouteOffSecretLeaked => "route.off.secret_leaked",
            MessageKey::PlaceBlockedProcesses => "place.blocked.processes",
            MessageKey::PlanNoteSizeRaised => "plan.note.size_raised",
            MessageKey::PlanNoteNamesTestFile => "plan.note.names_test_file",
            MessageKey::PlanNoteNamesOutsideFile => "plan.note.names_outside_file",
            MessageKey::PlanNoteJoinedLineage => "plan.note.joined_lineage",
            MessageKey::ViolationControlFile => "violation.control_file",
            MessageKey::ActionCardStartLabel => "action.card_start.label",
            MessageKey::HoldWorkspaceBrokenRule => "hold.workspace.broken_rule",
            MessageKey::BriefLandingFallbackHeld => "brief.landing.fallback_held",
            MessageKey::BriefLandingFallbackFilter => "brief.landing.fallback_filter",
            MessageKey::BriefLandingFallbackGit => "brief.landing.fallback_git",
            MessageKey::BriefLandingFallbackOneJudge => "brief.landing.fallback_one_judge",
            MessageKey::BriefLandingAutoFailed => "brief.landing.auto_failed",
            MessageKey::ConfirmGoalSetAuto => "confirm.goal_set_auto",
            MessageKey::UndoRefusedMainMoved => "undo.refused.main_moved",
            MessageKey::ViolationNoSuccessProof => "violation.no_success_proof",
        }
    }

    /// The names of the `args` this key takes, sorted (DESIGN.md §27.12: one key, one fixed
    /// argument set). The engine sends exactly these names; a locale string may print some of
    /// them. Only engine values: ids, setting names, enum codes, numbers and numeric strings.
    pub const fn args(self) -> &'static [&'static str] {
        match self {
            MessageKey::TodoResumeAllTitle => &[],
            MessageKey::TodoResumePauseTitle => &[],
            MessageKey::TodoResumeScopeTitle => &[],
            MessageKey::TodoUnholdTitle => &["card", "lineage_id", "strikes"],
            MessageKey::TodoPackageRequestTitle => &["card_id"],
            MessageKey::TodoPackageRequestUpgradeTitle => &["card_id"],
            MessageKey::TodoPackageRequestRemoveTitle => &["card_id"],
            MessageKey::TodoOneWayReviewTitle => &["card"],
            MessageKey::TodoProofFailedTitle => {
                &["failed", "flaky", "milestone", "not_run", "total"]
            }
            MessageKey::TodoHillclimbDecisionTitle => &["best", "experiments", "metric", "target"],
            MessageKey::TodoPhase0WaitingTitle => &[],
            MessageKey::TodoPrepFailedTitle => &[],
            MessageKey::TodoPlanFailedTitle => &[],
            MessageKey::TodoSe4ApprovalTitle => &[],
            MessageKey::TodoSe4UnknownTitle => &[],
            MessageKey::TodoCredentialMissingTitle => &[],
            MessageKey::TodoTokenAgeTitle => &[],
            MessageKey::TodoAgyLoginTitle => &[],
            MessageKey::TodoOfferingTokenTitle => &[],
            MessageKey::TodoNoCrossVerifierTitle => &[],
            MessageKey::TodoBaselineBlockedTitle => &[],
            MessageKey::TodoCliStoppedTitle => &[],
            MessageKey::TodoControlApplyTitle => &[],
            MessageKey::TodoCommanderMassActionTitle => &[],
            MessageKey::TodoDecisionConfirmTitle => &[],
            MessageKey::TodoDaemonMissingTitle => &[],
            MessageKey::TodoStateRootInstructionsTitle => &[],
            MessageKey::TodoM1PreviewTitle => &[],
            MessageKey::TodoLandingPendingTitle => &[],
            MessageKey::TodoBriefingUnreadTitle => &["goal_id"],
            MessageKey::TodoCliRefusedTitle => &[],
            MessageKey::TodoCliFollowedTitle => &[],
            MessageKey::TodoSkillsConfirmTitle => &["changed", "new"],
            MessageKey::TodoPackageAutoInstalledTitle => &["card_id"],
            MessageKey::TodoPackageAutoInstalledUpgradeTitle => &["card_id"],
            MessageKey::TodoPackageAutoInstalledRemoveTitle => &["card_id"],
            MessageKey::TodoModelPlanChangedTitle => &[],
            MessageKey::TodoLessonSuggestTitle => &[],
            MessageKey::TodoArenaResultTitle => &[],
            MessageKey::ActionPhase0StartLabel => &[],
            MessageKey::ActionPhase0AnswerLabel => &[],
            MessageKey::ActionPhase0QuestionsDoneLabel => &[],
            MessageKey::ActionPhase0CancelLabel => &[],
            MessageKey::ActionGoalSetApprovalModeLabel => &[],
            MessageKey::ActionBlueprintConfirmLabel => &[],
            MessageKey::ActionBlueprintReviseLabel => &[],
            MessageKey::ActionBlueprintExportLabel => &[],
            MessageKey::ActionBlueprintReplaceLabel => &[],
            MessageKey::ActionBlueprintSetLabel => &[],
            MessageKey::ActionBlueprintSetPlaybookLabel => &[],
            MessageKey::ActionBlueprintHoldLabel => &[],
            MessageKey::ActionBlueprintCancelLabel => &[],
            MessageKey::ActionPrepareRetryLabel => &[],
            MessageKey::ActionPrepareFixAutoLabel => &[],
            MessageKey::ActionPrepareBackToBlueprintLabel => &[],
            MessageKey::ActionPrepareCancelLabel => &[],
            MessageKey::ActionLaunchNowLabel => &[],
            MessageKey::ActionLaunchHoldLabel => &[],
            MessageKey::ActionLaunchSeedOnlyLabel => &[],
            MessageKey::ActionLaunchReviseLabel => &[],
            MessageKey::ActionLaunchReplaceCardsLabel => &[],
            MessageKey::ActionFeedbackSubmitLabel => &[],
            MessageKey::ActionPackageDecideLabel => &[],
            MessageKey::ActionSkillsConfirmLabel => &[],
            MessageKey::ActionLessonAcceptLabel => &[],
            MessageKey::ActionLessonDismissLabel => &[],
            MessageKey::ActionProofOpenLabel => &[],
            MessageKey::ActionProofRerunLabel => &[],
            MessageKey::ActionProofFixCardLabel => &[],
            MessageKey::ActionArenaPickLabel => &[],
            MessageKey::ActionArenaDropGraftLabel => &[],
            MessageKey::ActionOneWayApproveLabel => &[],
            MessageKey::ActionOneWayHoldLabel => &[],
            MessageKey::ActionHillclimbDecideLabel => &[],
            MessageKey::ActionHoldRetryHintLabel => &[],
            MessageKey::ActionHoldRetryRouteLabel => &[],
            MessageKey::ActionHoldEditCardLabel => &[],
            MessageKey::ActionHoldAcceptReplanLabel => &[],
            MessageKey::ActionHoldSkipCardLabel => &[],
            MessageKey::ActionHoldOpenWorkspaceLabel => &[],
            MessageKey::ActionHoldWorkspaceDoneLabel => &[],
            MessageKey::ActionLandingApplyLabel => &[],
            MessageKey::ActionSe4DecideLabel => &[],
            MessageKey::ActionUndoLastMergeLabel => &[],
            MessageKey::ActionGoalFollowupLabel => &[],
            MessageKey::ActionStopLabel => &[],
            MessageKey::ActionPauseLabel => &[],
            MessageKey::ActionResumeLabel => &[],
            MessageKey::ActionRecoveryResumeLabel => &[],
            MessageKey::ActionExitChoiceLabel => &[],
            MessageKey::ActionSettingsSetLabel => &[],
            MessageKey::ActionSettingsPromoteLabel => &[],
            MessageKey::ActionSettingsSetListLabel => &[],
            MessageKey::ActionSettingsPinLabel => &[],
            MessageKey::ActionCredConnectLabel => &[],
            MessageKey::ActionCliRecheckLabel => &[],
            MessageKey::ActionOfferingEnableLabel => &[],
            MessageKey::ActionOfferingDisableLabel => &[],
            MessageKey::ActionControlApplyLabel => &[],
            MessageKey::ActionBriefingMarkReadLabel => &[],
            MessageKey::ActionTodoDismissLabel => &[],
            MessageKey::ActionConfirmLabel => &[],
            MessageKey::ActionHoldAskAiLabel => &[],
            MessageKey::ActionCardSetModelLabel => &[],
            MessageKey::ActionGoalSetModelsLabel => &[],
            MessageKey::ActionUndoGoalLabel => &[],
            MessageKey::ActionSkillSetExcludedLabel => &[],
            MessageKey::ErrorBadRequest => &[],
            MessageKey::ErrorBadVersion => &[],
            MessageKey::ErrorTooLarge => &[],
            MessageKey::ErrorSecretDetected => &[],
            MessageKey::ErrorDenied => &[],
            MessageKey::ErrorReadonly => &[],
            MessageKey::ErrorStopOnly => &[],
            MessageKey::ErrorChallengeUnknown => &[],
            MessageKey::ErrorChallengeMismatch => &[],
            MessageKey::ErrorNotFound => &[],
            MessageKey::ErrorConflict => &[],
            MessageKey::ErrorRefused => &[],
            MessageKey::ErrorBusy => &[],
            MessageKey::ErrorInternal => &[],
            MessageKey::ErrorConfirmExpired => &[],
            MessageKey::PrepareCanonical => &[],
            MessageKey::PrepareSeedTree => &[],
            MessageKey::PrepareEnvironment => &[],
            MessageKey::PrepareBaseline => &[],
            MessageKey::PrepareSeedCommit => &[],
            MessageKey::PrepareFolderLand => &[],
            MessageKey::SettingApprovalDefault => &[],
            MessageKey::SettingRunMode => &[],
            MessageKey::SettingQuotaHumanReservePct => &[],
            MessageKey::SettingCreditsAllowApiFallback => &[],
            MessageKey::SettingLandingDefault => &[],
            MessageKey::SettingAlertsDesktop => &[],
            MessageKey::SettingUiLocale => &[],
            MessageKey::SettingQualityPremiseReviewAfter => &[],
            MessageKey::SettingQualityVerifyShareTarget => &[],
            MessageKey::SettingQualityArena => &[],
            MessageKey::SettingSeedGuardrails => &[],
            MessageKey::SettingUiMouse => &[],
            MessageKey::SettingQuotaSaveOrder => &[],
            MessageKey::SettingCreditsApiDailyCapUsd => &[],
            MessageKey::SettingCreditsApiUseWhen => &[],
            MessageKey::SettingSkillsAutoScan => &[],
            MessageKey::SettingParserEnabled => &[],
            MessageKey::SettingParserPins => &[],
            MessageKey::SettingMemoryMaxWorkers => &[],
            MessageKey::PlaybookFeature => &[],
            MessageKey::PlaybookPrototype => &[],
            MessageKey::PlaybookBugfix => &[],
            MessageKey::PlaybookHillclimb => &[],
            MessageKey::PlaybookGardening => &[],
            MessageKey::ProofScreenshot => &[],
            MessageKey::ProofStateChart => &[],
            MessageKey::ProofHttpCheck => &[],
            MessageKey::ProofDomCheck => &[],
            MessageKey::ProofCliTranscript => &[],
            MessageKey::ProofMetric => &[],
            MessageKey::ProofLimitCheck => &[],
            MessageKey::OneWayDbMigrationWhy => &[],
            MessageKey::OneWayPublicApiWhy => &[],
            MessageKey::OneWayDependencyMajorWhy => &[],
            MessageKey::OneWayDataFormatWhy => &[],
            MessageKey::OneWayAuthPermissionWhy => &[],
            MessageKey::OneWayDestructiveDataWhy => &[],
            MessageKey::OneWayLicenseWhy => &[],
            MessageKey::OneWayCiReleaseWhy => &[],
            MessageKey::OneWayDbMigrationUndo => &[],
            MessageKey::OneWayPublicApiUndo => &[],
            MessageKey::OneWayDependencyMajorUndo => &[],
            MessageKey::OneWayDataFormatUndo => &["cards"],
            MessageKey::OneWayAuthPermissionUndo => &[],
            MessageKey::OneWayDestructiveDataUndo => &[],
            MessageKey::OneWayLicenseUndo => &[],
            MessageKey::OneWayCiReleaseUndo => &[],
            MessageKey::LessonArchitecture => &["cards", "occurrences"],
            MessageKey::LessonTypeRule => &["cards", "occurrences"],
            MessageKey::LessonLintRule => &["cards", "occurrences"],
            MessageKey::LessonTest => &["cards", "occurrences"],
            MessageKey::BriefBannerGoalDone => &["goal_id"],
            MessageKey::BriefBannerAway => &[],
            MessageKey::BriefBannerMorning => &[],
            MessageKey::BriefLandingDoneBranch => &["ref"],
            MessageKey::BriefLandingDoneMain => &[],
            MessageKey::BriefLandingDoneDraftPr => &["ref"],
            MessageKey::BriefLandingFallbackDirty => &["dirty_files", "fallback"],
            MessageKey::BriefLandingFallbackNotFf => &["fallback"],
            MessageKey::BriefLandingBranchMoved => &["ref", "suggest"],
            MessageKey::BriefLandingRevertedBranch => &["ref"],
            MessageKey::BriefItemGoalOpen => &["cards_left"],
            MessageKey::BriefItemHillclimbMinMet => &[
                "adopted",
                "experiments",
                "min_experiments",
                "negative_results",
            ],
            MessageKey::BriefItemHillclimbMinUnmet => &[
                "adopted",
                "experiments",
                "min_experiments",
                "negative_results",
            ],
            MessageKey::BriefItemLanded => &["goal_id", "ref"],
            MessageKey::BriefItemLandedMain => &["goal_id"],
            MessageKey::BriefItemUnhold => &["strikes"],
            MessageKey::BriefItemM1Preview => &[],
            MessageKey::BriefItemProofFailed => &["failed", "flaky", "not_run", "unexercised"],
            MessageKey::BriefItemLessonSuggest => &[],
            MessageKey::BriefStubLoopback => &[],
            MessageKey::BriefAssumeLocalScoring => &[],
            MessageKey::BriefAssumeNoGpu => &[],
            MessageKey::OnboardSelectBypassTerminalApp => &[],
            MessageKey::OnboardSelectBypassIterm2 => &[],
            MessageKey::OnboardSelectBypassShiftDrag => &[],
            MessageKey::OnboardSelectBypassUnknown => &[],
            MessageKey::OnboardCheckNoCli => &[],
            MessageKey::OnboardFixNoCli => &[],
            MessageKey::OnboardCheckNoRoute => &[],
            MessageKey::OnboardFixNoRoute => &[],
            MessageKey::OnboardCheckGitMissing => &["min_version"],
            MessageKey::OnboardFixGitMissing => &["min_version"],
            MessageKey::OnboardCheckSecretsPerms => &["account"],
            MessageKey::OnboardFixSecretsPerms => &["account"],
            MessageKey::OnboardCheckAgentTerminal => &[],
            MessageKey::OnboardFixAgentTerminal => &[],
            MessageKey::OnboardCheckLoginMissing => &["harness"],
            MessageKey::OnboardFixLoginMissing => &["harness"],
            MessageKey::OnboardCheckCredentialExpiring => &["harness"],
            MessageKey::OnboardFixCredentialExpiring => &["harness"],
            MessageKey::OnboardCheckCliUntested => &["harness", "version"],
            MessageKey::OnboardCheckCliDetectOnly => &["harness"],
            MessageKey::OnboardCheckDockerUnavailable => &[],
            MessageKey::OnboardWarnSameVendorJudge => &[],
            MessageKey::OnboardWarnSingleJudge => &[],
            MessageKey::OnboardWarnVersionUntested => &["harness", "min_version"],
            MessageKey::OnboardSuspendLogin => &["harness"],
            MessageKey::OnboardSuspendSetupToken => &[],
            MessageKey::OnboardSuspendWebhook => &["channel"],
            MessageKey::OnboardPromoteStepDaemon => &[],
            MessageKey::OnboardPromoteStepSetupToken => &[],
            MessageKey::OnboardPromoteStepRemote => &[],
            MessageKey::OnboardPromoteStepWebhook => &[],
            MessageKey::OnboardPromoteStepFinish => &[],
            MessageKey::OnboardPromoteDaemonLaunchd => &["jobs"],
            MessageKey::OnboardPromoteDaemonSystemd => &["jobs"],
            MessageKey::OnboardPromoteDaemonSystemdLinger => &["jobs"],
            MessageKey::OnboardPromoteSetupTokenLoginOk => &[],
            MessageKey::OnboardPromoteSetupTokenTokenKeychain => &[],
            MessageKey::OnboardPromoteSetupTokenTokenFile => &[],
            MessageKey::OnboardPromoteRemoteLater => &[],
            MessageKey::OnboardPromoteWebhookKeychain => &[],
            MessageKey::OnboardPromoteWebhookFile => &[],
            MessageKey::OnboardPromoteWebhookTestedKeychain => &["channel"],
            MessageKey::OnboardPromoteWebhookTestedFile => &["channel"],
            MessageKey::OnboardPromoteFinishUnattended => &[],
            MessageKey::PremiseReviewingOtherVendor => &[],
            MessageKey::PremiseReviewingSameVendor => &[],
            MessageKey::PremiseBrokenReplanning => &[],
            MessageKey::PremiseBrokenWeakens => &[],
            MessageKey::PremiseReport => &["attempt"],
            MessageKey::PremiseReportWeakens => &["attempt"],
            MessageKey::ArenaJudging => &[],
            MessageKey::ArenaAdopted => &["grafts", "kept", "winner"],
            MessageKey::ArenaBothFailed => &[],
            MessageKey::ArenaSplit => &[],
            MessageKey::ArenaSkippedAdmission => &[],
            MessageKey::ArenaSkippedQuota => &[],
            MessageKey::ArenaOption => &["option"],
            MessageKey::StageChecking => &[],
            MessageKey::StageRedCheck => &["tests"],
            MessageKey::StageJudging => &[],
            MessageKey::StageQueued => &[],
            MessageKey::StageMerging => &[],
            MessageKey::StageWaitingEnv => &[],
            MessageKey::StageGuardrailFailedLint => &["count"],
            MessageKey::StageGuardrailFailedTypecheck => &["count"],
            MessageKey::StageGuardrailFailedImportBoundary => &["count", "from_layer", "to_layer"],
            MessageKey::StageGuardrailFailedUnused => &["count"],
            MessageKey::StageRatchetRegressed => &["after", "before", "rule_id"],
            MessageKey::StageGateWeakeningSkipAdded => &["line"],
            MessageKey::StageGateWeakeningAssertWeakened => &["line"],
            MessageKey::StageGateWeakeningExceptionSwallowed => &["line"],
            MessageKey::StageGateWeakeningRuleDisabled => &["line"],
            MessageKey::StageGateWeakeningEscapeHatch => &["line"],
            MessageKey::StagePassesOnBase => &["tests"],
            MessageKey::StagePinnedTestFails => &["tests"],
            MessageKey::StageNotRunToolMissing => &[],
            MessageKey::StageNotRunZeroCollected => &[],
            MessageKey::StageNotRunAllSkipped => &[],
            MessageKey::StageNotRunTimeout => &[],
            MessageKey::StageNotRunRunnerCrashed => &[],
            MessageKey::StageNotRunPortInUse => &[],
            MessageKey::StageNotRunBrowserFailed => &[],
            MessageKey::StageExperimentNegative => &[],
            MessageKey::StageExperimentAdopted => &[],
            MessageKey::ProofProgress => &["done", "total"],
            MessageKey::ProofProgressShots => &["done", "screenshots", "total"],
            MessageKey::ProofFailedRequired => &["failed", "total"],
            MessageKey::ProofFlaky => &[],
            MessageKey::ProofOptionalFailed => &["done", "total", "unexercised"],
            MessageKey::ProofTitleScreenshot => &["shots"],
            MessageKey::ProofTitleScreenshotRoute => &[],
            MessageKey::ProofTitleStateChart => &["states", "unexercised"],
            MessageKey::ProofTitleHttpCheck => &["method", "status"],
            MessageKey::ProofTitleHttpNoResponse => &["method"],
            MessageKey::ProofTitleDomCheck => &[],
            MessageKey::ProofTitleCliTranscript => &["exit"],
            MessageKey::ProofTitleMetric => &["name"],
            MessageKey::ProofTitleLimitCheck => &[
                "memory_gb",
                "memory_limit_gb",
                "runtime_limit_h",
                "runtime_min",
            ],
            MessageKey::ProofTitleLimitCheckSubmission => &[
                "memory_gb",
                "memory_limit_gb",
                "runtime_limit_h",
                "runtime_min",
                "submissions_left",
            ],
            MessageKey::ProofTitleLimitCheckFormatMismatch => &[
                "memory_gb",
                "memory_limit_gb",
                "runtime_limit_h",
                "runtime_min",
                "submissions_left",
            ],
            MessageKey::ProofTitleLaterMilestone => &["milestone"],
            MessageKey::ProofTitleNotRun => &[],
            MessageKey::ProofHowPlaywright => &["sha"],
            MessageKey::ProofHowLaterMilestone => &["milestone"],
            MessageKey::ProofHowRerun => &["runs", "sha"],
            MessageKey::ProofHowRan => &["sha"],
            MessageKey::ProofHowStateChart => &["sha"],
            MessageKey::ProofHowScoringLocal => &["sha"],
            MessageKey::ProofHowScoringDocker => &["sha"],
            MessageKey::ProofHowNotRunToolMissing => &["sha"],
            MessageKey::ProofHowNotRunZeroCollected => &["sha"],
            MessageKey::ProofHowNotRunAllSkipped => &["sha"],
            MessageKey::ProofHowNotRunTimeout => &["sha"],
            MessageKey::ProofHowNotRunRunnerCrashed => &["sha"],
            MessageKey::ProofHowNotRunPortInUse => &["sha"],
            MessageKey::ProofHowNotRunBrowserFailed => &["sha"],
            MessageKey::OneWayWaiting => &[],
            MessageKey::RouteSkipLimitExhausted => &[],
            MessageKey::RouteSkipOwnShareReserved => &[],
            MessageKey::RouteSkipTurnedOff => &[],
            MessageKey::RouteSkipLoginNeeded => &[],
            MessageKey::RouteSkipAdapterOff => &[],
            MessageKey::ReceiptReceived => &["receipt_id"],
            MessageKey::ReceiptApplied => &["card_ids", "receipt_id"],
            MessageKey::ReceiptAppliedKept => &["card_ids", "kept_ids", "receipt_id"],
            MessageKey::ReceiptArchived => &["receipt_id"],
            MessageKey::DiagnosisTestFailedAcceptance => &["attempt"],
            MessageKey::DiagnosisTestFailedFullTest => &["attempt"],
            MessageKey::DiagnosisTestFailedAcceptanceUncounted => &["attempt"],
            MessageKey::DiagnosisCheckGuardrailLint => &["attempt", "count"],
            MessageKey::DiagnosisCheckGuardrailTypecheck => &["attempt", "count"],
            MessageKey::DiagnosisCheckGuardrailImportBoundary => {
                &["attempt", "count", "from_layer", "to_layer"]
            }
            MessageKey::DiagnosisCheckGuardrailUnused => &["attempt", "count"],
            MessageKey::DiagnosisCheckRatchetRegressed => {
                &["after", "attempt", "before", "rule_id"]
            }
            MessageKey::DiagnosisCheckGateWeakeningSkipAdded => &["attempt", "line"],
            MessageKey::DiagnosisCheckGateWeakeningAssertWeakened => &["attempt", "line"],
            MessageKey::DiagnosisCheckGateWeakeningExceptionSwallowed => &["attempt", "line"],
            MessageKey::DiagnosisCheckGateWeakeningRuleDisabled => &["attempt", "line"],
            MessageKey::DiagnosisCheckGateWeakeningEscapeHatch => &["attempt", "line"],
            MessageKey::DiagnosisCheckPassesOnBase => &["attempt", "tests"],
            MessageKey::DiagnosisCheckPinnedTestFails => &["attempt", "tests"],
            MessageKey::DiagnosisCheckNotRunToolMissing => &["attempt"],
            MessageKey::DiagnosisCheckNotRunZeroCollected => &["attempt"],
            MessageKey::DiagnosisCheckNotRunAllSkipped => &["attempt"],
            MessageKey::DiagnosisCheckNotRunTimeout => &["attempt"],
            MessageKey::DiagnosisCheckNotRunRunnerCrashed => &["attempt"],
            MessageKey::DiagnosisCheckNotRunPortInUse => &["attempt"],
            MessageKey::DiagnosisCheckNotRunBrowserFailed => &["attempt"],
            MessageKey::DiagnosisBlockedSpecConflict => &["attempt"],
            MessageKey::DiagnosisBlockedNeedsContractChange => &["attempt"],
            MessageKey::DiagnosisBlockedMissingSubtask => &["attempt"],
            MessageKey::DiagnosisBlockedMissingEnv => &["attempt"],
            MessageKey::DiagnosisVerdictFail => &["attempt", "findings"],
            MessageKey::DiagnosisVerdictPassConditional => &["attempt", "findings"],
            MessageKey::DiagnosisVerdictError => &["attempt"],
            MessageKey::DiagnosisVerdictNotJudged => &["attempt"],
            MessageKey::DiagnosisDiffSize => &["files", "protected_edits"],
            MessageKey::DiagnosisDiffLines => &["added", "files", "removed"],
            MessageKey::DiagnosisHumanUndo => &["merge_id"],
            MessageKey::DiagnosisRevertChecksOnly => &[],
            MessageKey::DiagnosisRevertFullChecks => &[],
            MessageKey::DiagnosisSameGateAcceptance => &["times"],
            MessageKey::DiagnosisSameGateFullTest => &["times"],
            MessageKey::DiagnosisSameGateCheck => &["check_id", "times"],
            MessageKey::DiagnosisSameGateVerdict => &["finding", "times"],
            MessageKey::DiagnosisRecommendVendorUntried => &["vendor"],
            MessageKey::DiagnosisRouteOption => &["offering_id", "vendor"],
            MessageKey::ViewSnapshot => &[],
            MessageKey::ViewPeek => &[],
            MessageKey::ViewRawLog => &[],
            MessageKey::ViewDiagnosis => &[],
            MessageKey::ViewDiff => &[],
            MessageKey::ViewBriefing => &[],
            MessageKey::ViewBriefings => &[],
            MessageKey::ViewDetect => &[],
            MessageKey::ViewFolder => &[],
            MessageKey::ViewSettings => &[],
            MessageKey::ViewBlueprint => &[],
            MessageKey::ViewPlan => &[],
            MessageKey::ViewOrchestration => &[],
            MessageKey::ViewProof => &[],
            MessageKey::ViewProofText => &[],
            MessageKey::ViewLesson => &[],
            MessageKey::ViewLessons => &[],
            MessageKey::ViewArena => &[],
            MessageKey::ViewDoctor => &[],
            MessageKey::ViewSkills => &[],
            MessageKey::ViewAutocomplete => &[],
            MessageKey::ViewFeatureMaps => &[],
            MessageKey::CopyRunCommand => &[],
            MessageKey::CopyGitSwitch => &[],
            MessageKey::ValueOn => &[],
            MessageKey::ValueOff => &[],
            MessageKey::ValueApprovalReviewImportant => &[],
            MessageKey::ValueApprovalAuto => &[],
            MessageKey::ValueRunModeForeground => &[],
            MessageKey::ValueRunModeUnattended => &[],
            MessageKey::ValueLandingBranch => &[],
            MessageKey::ValueLandingDraftPr => &[],
            MessageKey::ValueLandingMain => &[],
            MessageKey::ValueLocaleAuto => &[],
            MessageKey::ValueLocaleKo => &[],
            MessageKey::ValueLocaleEn => &[],
            MessageKey::ValueGuardrailsStrict => &[],
            MessageKey::ValueGuardrailsLight => &[],
            MessageKey::ValueArenaAsk => &[],
            MessageKey::ValueApiUseWhenAfterSubscription => &[],
            MessageKey::ValueApiUseWhenAlways => &[],
            MessageKey::ValuePremiseReviewAfter => &["value"],
            MessageKey::ValuePercent => &["value"],
            MessageKey::ValueUsd => &["usd"],
            MessageKey::ValueVendorAnthropic => &[],
            MessageKey::ValueVendorGoogle => &[],
            MessageKey::ValueVendorOpenai => &[],
            MessageKey::ValueOffering => &["offering_id"],
            MessageKey::ValuePinAuto => &[],
            MessageKey::ValueMaxWorkersAuto => &[],
            MessageKey::ValueMaxWorkersUpTo => &["value"],
            MessageKey::ValuePackageApprove => &[],
            MessageKey::ValuePackageReject => &[],
            MessageKey::ValueHillclimbMore => &[],
            MessageKey::ValueHillclimbFinish => &[],
            MessageKey::ValueConnect => &["harness"],
            MessageKey::ConfirmLandingBranch => &["commits", "ref"],
            MessageKey::ConfirmLandingMain => &["commits"],
            MessageKey::ConfirmLandingDraftPr => &["commits", "ref"],
            MessageKey::ConfirmUndoLastMerge => &["card_id", "merge_id"],
            MessageKey::ConfirmUndoGoal => &["goal_id", "merges"],
            MessageKey::ConfirmUnhold => &["card_id"],
            MessageKey::ConfirmResumeAll => &[],
            MessageKey::ConfirmSettingApprovalDefaultAuto => &[],
            MessageKey::ConfirmSettingRunModeForeground => &[],
            MessageKey::ConfirmSettingQuotaHumanReservePctLower => &["value"],
            MessageKey::ConfirmSettingCreditsAllowApiFallbackOn => &[],
            MessageKey::ConfirmSettingCreditsApiUseWhenAlways => &[],
            MessageKey::ConfirmSettingCreditsApiDailyCapUsdRaise => &["usd"],
            MessageKey::ConfirmSettingLandingDefaultMain => &[],
            MessageKey::ConfirmSettingSeedGuardrailsLight => &[],
            MessageKey::ConfirmSettingSeedGuardrailsOff => &[],
            MessageKey::PlaybookSignalStackTrace => &[],
            MessageKey::PlaybookSignalErrorWords => &[],
            MessageKey::PlaybookSignalFailingTest => &[],
            MessageKey::PlaybookSignalHurryWords => &[],
            MessageKey::PlaybookSignalShortDeadline => &[],
            MessageKey::PlaybookSignalMetricWords => &[],
            MessageKey::PlaybookSignalMetricRepo => &[],
            MessageKey::PlaybookSignalCleanupWords => &[],
            MessageKey::PlaybookSignalFromLesson => &["lesson_id"],
            MessageKey::PlaybookSignalNone => &[],
            MessageKey::PlaybookSignalModelDiffers => &[],
            MessageKey::PlaybookSignalPersonChose => &[],
            MessageKey::PrepareDetailGitError => &[],
            MessageKey::PrepareDetailPathRule => &[],
            MessageKey::PrepareDetailInstallFailed => &["manager"],
            MessageKey::PrepareDetailDockerDown => &[],
            MessageKey::PrepareDetailCheckFailed => &["check_id"],
            MessageKey::PrepareDetailGuardrailFailedLint => &["rule_id"],
            MessageKey::PrepareDetailGuardrailFailedTypecheck => &["rule_id"],
            MessageKey::PrepareDetailGuardrailFailedImportBoundary => &["rule_id"],
            MessageKey::PrepareDetailGuardrailFailedUnused => &["rule_id"],
            MessageKey::PrepareDetailFolderNotEmpty => &[],
            MessageKey::ViolationZonesOverlap => &[],
            MessageKey::ViolationBugfixNeedsRepro => &[],
            MessageKey::ViolationBuildWithoutTest => &[],
            MessageKey::ViolationArenaNotPrototype => &[],
            MessageKey::ViolationArenaOptions => &[],
            MessageKey::ViolationArenaCriteria => &[],
            MessageKey::ViolationStateName => &[],
            MessageKey::ViolationTransitionUnknownState => &[],
            MessageKey::ViolationHillclimbNeedsMetric => &[],
            MessageKey::ViolationMilestoneRole => &[],
            MessageKey::ViolationGuardrailUnknownRule => &["rule_id"],
            MessageKey::ViolationZoneNoSuccessPath => &[],
            MessageKey::ViolationIntake => &["code"],
            MessageKey::EtaOverrunLimitWait => &["resets_local"],
            MessageKey::EtaOverrunRetrying => &["retries"],
            MessageKey::EtaOverrunSlowTests => &[],
            MessageKey::SkillHostOnlyMcp => &[],
            MessageKey::SkillHostOnlyNetwork => &[],
            MessageKey::SkillHostOnlyCredentials => &[],
            MessageKey::AutocompleteHold => &[],
            MessageKey::AutocompleteGoal => &[],
            MessageKey::AutocompleteTodo => &[],
            MessageKey::AutocompleteWordtable => &[],
            MessageKey::AutocompleteRecent => &[],
            MessageKey::PlaceBlockedMemory => &[],
            MessageKey::PlaceBlockedCpu => &[],
            MessageKey::PlaceBlockedDisk => &[],
            MessageKey::PlaceBlockedLimit => &[],
            MessageKey::PlaceBlockedLoginHome => &[],
            MessageKey::PlaceBlockedSsh => &[],
            MessageKey::PlaceBlockedStaleSample => &[],
            MessageKey::PlaceBlockedMergeQueue => &[],
            MessageKey::DisabledSingleJudge => &[],
            MessageKey::DisabledNeedsPromote => &[],
            MessageKey::DisabledNoApiKey => &[],
            MessageKey::NotifyOpenOrch => &["item_id"],
            MessageKey::NotifyUnhold => &["card"],
            MessageKey::NotifyGoalDone => &["goal_id"],
            MessageKey::NotifyApiSwitch => &["offering_id"],
            MessageKey::NotifySpendSpike => &[],
            MessageKey::NotifyRunawayStop => &[],
            MessageKey::NotifyInfraBreaker => &[],
            MessageKey::NotifyLowDiversityMerge => &["card_id"],
            MessageKey::NotifyAutoRevert => &["card_id"],
            MessageKey::NotifyAgyLoginLost => &["offering_id"],
            MessageKey::NotifySetupTokenExpiring => &["days"],
            MessageKey::NotifyContentBlock => &["card_id"],
            MessageKey::LessonSetupLint => &[],
            MessageKey::LessonSetupTypecheck => &[],
            MessageKey::LessonSetupImportBoundary => &[],
            MessageKey::LessonSetupUnused => &[],
            MessageKey::TodoUnholdPremiseTitle => &["card", "lineage_id", "strikes"],
            MessageKey::TodoUnholdBlockedTitle => &["card", "lineage_id"],
            MessageKey::TodoUnholdOneWayTitle => &["card", "lineage_id"],
            MessageKey::TodoUnholdHumanUndoTitle => &["card", "lineage_id"],
            MessageKey::TodoBriefingUnreadAwayTitle => &[],
            MessageKey::TodoBriefingUnreadMorningTitle => &[],
            MessageKey::TodoProofFailedOptionalTitle => &["failed", "flaky", "unexercised"],
            MessageKey::TodoUnholdGroupTitle => &["count"],
            MessageKey::TodoResumeScopeRepoChangedTitle => &["repo_id"],
            MessageKey::TodoPhase0WaitingNoRouteTitle => &[],
            MessageKey::ConfirmUnholdGroup => &["count"],
            MessageKey::ConfirmResumeRepo => &["repo_id"],
            MessageKey::ConfirmGoalCancel => &["goal_id"],
            MessageKey::ConfirmSingleJudge => &["goal_id"],
            MessageKey::ErrorSingleJudge => &[],
            MessageKey::RepoChangeConfig => &[],
            MessageKey::RepoChangeHooks => &[],
            MessageKey::RepoChangeRefs => &[],
            MessageKey::RepoChangeWorktrees => &[],
            MessageKey::RepoChangeObjects => &[],
            MessageKey::RepoChangeHead => &[],
            MessageKey::RepoChangeInfo => &[],
            MessageKey::RepoChangeMain => &[],
            MessageKey::RepoChangeNoBaseline => &[],
            MessageKey::CauseAskNoRoute => &[],
            MessageKey::CauseAskNoAnswer => &[],
            MessageKey::Phase0FixedQuestions => &["goal_id"],
            MessageKey::SizeFiles => &["count"],
            MessageKey::SizeLines => &["count"],
            MessageKey::SizeBinary => &["count"],
            MessageKey::SizePublicApi => &["count"],
            MessageKey::SizeDependency => &["count"],
            MessageKey::SizeSensitive => &["count"],
            MessageKey::SizeUntrustedInputs => &[],
            MessageKey::StageCheckProgress => &["done", "total"],
            MessageKey::StageCheckFailed => &["failed", "total"],
            MessageKey::StageChecksPassed => &["total"],
            MessageKey::StageJudgeProgress => &["done", "total"],
            MessageKey::StageJudgePassed => &[],
            MessageKey::StageJudgeFailed => &["findings"],
            MessageKey::StageJudgeError => &[],
            MessageKey::StageMergeRecheck => &[],
            MessageKey::StageMergeConflict => &[],
            MessageKey::StageMilestoneProof => &["done", "milestone", "total"],
            MessageKey::StageMilestoneProofDone => &["milestone", "total"],
            MessageKey::ActionGoalCancelLabel => &[],
            MessageKey::ActionGoalAcceptSingleJudgeLabel => &[],
            MessageKey::ActionHoldRetryGroupLabel => &[],
            MessageKey::ViewCardSpec => &[],
            MessageKey::ViewEvents => &[],
            MessageKey::HoldWorkspacePutBack => &["count"],
            MessageKey::HoldWorkspaceMovedAside => &[],
            MessageKey::HoldWorkspaceNoChanges => &[],
            MessageKey::ChecksStopped => &[],
            MessageKey::ChecksChanged => &[],
            MessageKey::ChecksFullStop => &[],
            MessageKey::UndoLandingBehind => &[],
            MessageKey::UndoRefusedNoChecks => &[],
            MessageKey::UndoRefusedConflict => &["card_id"],
            MessageKey::UndoRefusedInProgress => &[],
            MessageKey::UndoRefusedRepository => &[],
            MessageKey::UndoRefusedBranchCheckedOut => &[],
            MessageKey::UndoRefusedUnsavedChanges => &[],
            MessageKey::UndoRefusedBranchMissing => &[],
            MessageKey::UndoRefusedBranchMoved => &[],
            MessageKey::UndoRefusedOtherWork => &[],
            MessageKey::BriefLandingRevertedMain => &[],
            MessageKey::DisabledNotAvailableYet => &[],
            MessageKey::CopyShowFiles => &[],
            MessageKey::TodoOfferingOffTitle => &["offering_id"],
            MessageKey::TodoLimitsExhaustedTitle => &["resets_local"],
            MessageKey::TodoLimitsExhaustedUnknownTitle => &[],
            MessageKey::TodoPaidCreditsTitle => &["harness"],
            MessageKey::TodoCredentialMissingCliTitle => &["harness"],
            MessageKey::TodoCliStoppedCliTitle => &["harness"],
            MessageKey::TodoCliRefusedCliTitle => &["harness"],
            MessageKey::TodoControlApplyRefusedTitle => &["problems"],
            MessageKey::RouteOffContentRefused => &[],
            MessageKey::RouteOffModelGone => &[],
            MessageKey::RouteOffCliChanged => &[],
            MessageKey::RouteOffSecretLeaked => &[],
            MessageKey::PlaceBlockedProcesses => &[],
            MessageKey::PlanNoteSizeRaised => &[],
            MessageKey::PlanNoteNamesTestFile => &[],
            MessageKey::PlanNoteNamesOutsideFile => &[],
            MessageKey::PlanNoteJoinedLineage => &[],
            MessageKey::ViolationControlFile => &["code"],
            MessageKey::ActionCardStartLabel => &[],
            MessageKey::HoldWorkspaceBrokenRule => &["code"],
            MessageKey::BriefLandingFallbackHeld => &["fallback"],
            MessageKey::BriefLandingFallbackFilter => &["fallback"],
            MessageKey::BriefLandingFallbackGit => &["fallback"],
            MessageKey::BriefLandingFallbackOneJudge => &["fallback"],
            MessageKey::BriefLandingAutoFailed => &["goal_id"],
            MessageKey::ConfirmGoalSetAuto => &["goal_id"],
            MessageKey::UndoRefusedMainMoved => &[],
            MessageKey::ViolationNoSuccessProof => &["milestone"],
        }
    }

    /// The names of the `text_args` (`DisplayText`) this key takes, sorted: text a person, a
    /// model or a worker wrote. Empty for the keys of `PlainMessageRef` fields,
    /// `ActivityLine.stage` and `Notification.title` (DESIGN.md §27.12).
    pub const fn text_args(self) -> &'static [&'static str] {
        match self {
            MessageKey::TodoResumeAllTitle => &[],
            MessageKey::TodoResumePauseTitle => &[],
            MessageKey::TodoResumeScopeTitle => &[],
            MessageKey::TodoUnholdTitle => &["lineage"],
            MessageKey::TodoPackageRequestTitle => &["package"],
            MessageKey::TodoPackageRequestUpgradeTitle => &["package"],
            MessageKey::TodoPackageRequestRemoveTitle => &["package"],
            MessageKey::TodoOneWayReviewTitle => &[],
            MessageKey::TodoProofFailedTitle => &[],
            MessageKey::TodoHillclimbDecisionTitle => &[],
            MessageKey::TodoPhase0WaitingTitle => &[],
            MessageKey::TodoPrepFailedTitle => &[],
            MessageKey::TodoPlanFailedTitle => &[],
            MessageKey::TodoSe4ApprovalTitle => &[],
            MessageKey::TodoSe4UnknownTitle => &[],
            MessageKey::TodoCredentialMissingTitle => &[],
            MessageKey::TodoTokenAgeTitle => &[],
            MessageKey::TodoAgyLoginTitle => &[],
            MessageKey::TodoOfferingTokenTitle => &[],
            MessageKey::TodoNoCrossVerifierTitle => &[],
            MessageKey::TodoBaselineBlockedTitle => &[],
            MessageKey::TodoCliStoppedTitle => &[],
            MessageKey::TodoControlApplyTitle => &[],
            MessageKey::TodoCommanderMassActionTitle => &[],
            MessageKey::TodoDecisionConfirmTitle => &[],
            MessageKey::TodoDaemonMissingTitle => &[],
            MessageKey::TodoStateRootInstructionsTitle => &[],
            MessageKey::TodoM1PreviewTitle => &[],
            MessageKey::TodoLandingPendingTitle => &[],
            MessageKey::TodoBriefingUnreadTitle => &[],
            MessageKey::TodoCliRefusedTitle => &[],
            MessageKey::TodoCliFollowedTitle => &[],
            MessageKey::TodoSkillsConfirmTitle => &[],
            MessageKey::TodoPackageAutoInstalledTitle => &["package"],
            MessageKey::TodoPackageAutoInstalledUpgradeTitle => &["package"],
            MessageKey::TodoPackageAutoInstalledRemoveTitle => &["package"],
            MessageKey::TodoModelPlanChangedTitle => &[],
            MessageKey::TodoLessonSuggestTitle => &[],
            MessageKey::TodoArenaResultTitle => &[],
            MessageKey::ActionPhase0StartLabel => &[],
            MessageKey::ActionPhase0AnswerLabel => &[],
            MessageKey::ActionPhase0QuestionsDoneLabel => &[],
            MessageKey::ActionPhase0CancelLabel => &[],
            MessageKey::ActionGoalSetApprovalModeLabel => &[],
            MessageKey::ActionBlueprintConfirmLabel => &[],
            MessageKey::ActionBlueprintReviseLabel => &[],
            MessageKey::ActionBlueprintExportLabel => &[],
            MessageKey::ActionBlueprintReplaceLabel => &[],
            MessageKey::ActionBlueprintSetLabel => &[],
            MessageKey::ActionBlueprintSetPlaybookLabel => &[],
            MessageKey::ActionBlueprintHoldLabel => &[],
            MessageKey::ActionBlueprintCancelLabel => &[],
            MessageKey::ActionPrepareRetryLabel => &[],
            MessageKey::ActionPrepareFixAutoLabel => &[],
            MessageKey::ActionPrepareBackToBlueprintLabel => &[],
            MessageKey::ActionPrepareCancelLabel => &[],
            MessageKey::ActionLaunchNowLabel => &[],
            MessageKey::ActionLaunchHoldLabel => &[],
            MessageKey::ActionLaunchSeedOnlyLabel => &[],
            MessageKey::ActionLaunchReviseLabel => &[],
            MessageKey::ActionLaunchReplaceCardsLabel => &[],
            MessageKey::ActionFeedbackSubmitLabel => &[],
            MessageKey::ActionPackageDecideLabel => &[],
            MessageKey::ActionSkillsConfirmLabel => &[],
            MessageKey::ActionLessonAcceptLabel => &[],
            MessageKey::ActionLessonDismissLabel => &[],
            MessageKey::ActionProofOpenLabel => &[],
            MessageKey::ActionProofRerunLabel => &[],
            MessageKey::ActionProofFixCardLabel => &[],
            MessageKey::ActionArenaPickLabel => &[],
            MessageKey::ActionArenaDropGraftLabel => &[],
            MessageKey::ActionOneWayApproveLabel => &[],
            MessageKey::ActionOneWayHoldLabel => &[],
            MessageKey::ActionHillclimbDecideLabel => &[],
            MessageKey::ActionHoldRetryHintLabel => &[],
            MessageKey::ActionHoldRetryRouteLabel => &[],
            MessageKey::ActionHoldEditCardLabel => &[],
            MessageKey::ActionHoldAcceptReplanLabel => &[],
            MessageKey::ActionHoldSkipCardLabel => &[],
            MessageKey::ActionHoldOpenWorkspaceLabel => &[],
            MessageKey::ActionHoldWorkspaceDoneLabel => &[],
            MessageKey::ActionLandingApplyLabel => &[],
            MessageKey::ActionSe4DecideLabel => &[],
            MessageKey::ActionUndoLastMergeLabel => &[],
            MessageKey::ActionGoalFollowupLabel => &[],
            MessageKey::ActionStopLabel => &[],
            MessageKey::ActionPauseLabel => &[],
            MessageKey::ActionResumeLabel => &[],
            MessageKey::ActionRecoveryResumeLabel => &[],
            MessageKey::ActionExitChoiceLabel => &[],
            MessageKey::ActionSettingsSetLabel => &[],
            MessageKey::ActionSettingsPromoteLabel => &[],
            MessageKey::ActionSettingsSetListLabel => &[],
            MessageKey::ActionSettingsPinLabel => &[],
            MessageKey::ActionCredConnectLabel => &[],
            MessageKey::ActionCliRecheckLabel => &[],
            MessageKey::ActionOfferingEnableLabel => &[],
            MessageKey::ActionOfferingDisableLabel => &[],
            MessageKey::ActionControlApplyLabel => &[],
            MessageKey::ActionBriefingMarkReadLabel => &[],
            MessageKey::ActionTodoDismissLabel => &[],
            MessageKey::ActionConfirmLabel => &[],
            MessageKey::ActionHoldAskAiLabel => &[],
            MessageKey::ActionCardSetModelLabel => &[],
            MessageKey::ActionGoalSetModelsLabel => &[],
            MessageKey::ActionUndoGoalLabel => &[],
            MessageKey::ActionSkillSetExcludedLabel => &[],
            MessageKey::ErrorBadRequest => &[],
            MessageKey::ErrorBadVersion => &[],
            MessageKey::ErrorTooLarge => &[],
            MessageKey::ErrorSecretDetected => &[],
            MessageKey::ErrorDenied => &[],
            MessageKey::ErrorReadonly => &[],
            MessageKey::ErrorStopOnly => &[],
            MessageKey::ErrorChallengeUnknown => &[],
            MessageKey::ErrorChallengeMismatch => &[],
            MessageKey::ErrorNotFound => &[],
            MessageKey::ErrorConflict => &[],
            MessageKey::ErrorRefused => &[],
            MessageKey::ErrorBusy => &[],
            MessageKey::ErrorInternal => &[],
            MessageKey::ErrorConfirmExpired => &[],
            MessageKey::PrepareCanonical => &[],
            MessageKey::PrepareSeedTree => &[],
            MessageKey::PrepareEnvironment => &[],
            MessageKey::PrepareBaseline => &[],
            MessageKey::PrepareSeedCommit => &[],
            MessageKey::PrepareFolderLand => &[],
            MessageKey::SettingApprovalDefault => &[],
            MessageKey::SettingRunMode => &[],
            MessageKey::SettingQuotaHumanReservePct => &[],
            MessageKey::SettingCreditsAllowApiFallback => &[],
            MessageKey::SettingLandingDefault => &[],
            MessageKey::SettingAlertsDesktop => &[],
            MessageKey::SettingUiLocale => &[],
            MessageKey::SettingQualityPremiseReviewAfter => &[],
            MessageKey::SettingQualityVerifyShareTarget => &[],
            MessageKey::SettingQualityArena => &[],
            MessageKey::SettingSeedGuardrails => &[],
            MessageKey::SettingUiMouse => &[],
            MessageKey::SettingQuotaSaveOrder => &[],
            MessageKey::SettingCreditsApiDailyCapUsd => &[],
            MessageKey::SettingCreditsApiUseWhen => &[],
            MessageKey::SettingSkillsAutoScan => &[],
            MessageKey::SettingParserEnabled => &[],
            MessageKey::SettingParserPins => &[],
            MessageKey::SettingMemoryMaxWorkers => &[],
            MessageKey::PlaybookFeature => &[],
            MessageKey::PlaybookPrototype => &[],
            MessageKey::PlaybookBugfix => &[],
            MessageKey::PlaybookHillclimb => &[],
            MessageKey::PlaybookGardening => &[],
            MessageKey::ProofScreenshot => &[],
            MessageKey::ProofStateChart => &[],
            MessageKey::ProofHttpCheck => &[],
            MessageKey::ProofDomCheck => &[],
            MessageKey::ProofCliTranscript => &[],
            MessageKey::ProofMetric => &[],
            MessageKey::ProofLimitCheck => &[],
            MessageKey::OneWayDbMigrationWhy => &[],
            MessageKey::OneWayPublicApiWhy => &[],
            MessageKey::OneWayDependencyMajorWhy => &[],
            MessageKey::OneWayDataFormatWhy => &["field_from", "field_to"],
            MessageKey::OneWayAuthPermissionWhy => &[],
            MessageKey::OneWayDestructiveDataWhy => &[],
            MessageKey::OneWayLicenseWhy => &[],
            MessageKey::OneWayCiReleaseWhy => &[],
            MessageKey::OneWayDbMigrationUndo => &[],
            MessageKey::OneWayPublicApiUndo => &[],
            MessageKey::OneWayDependencyMajorUndo => &[],
            MessageKey::OneWayDataFormatUndo => &[],
            MessageKey::OneWayAuthPermissionUndo => &[],
            MessageKey::OneWayDestructiveDataUndo => &[],
            MessageKey::OneWayLicenseUndo => &[],
            MessageKey::OneWayCiReleaseUndo => &[],
            MessageKey::LessonArchitecture => &[],
            MessageKey::LessonTypeRule => &[],
            MessageKey::LessonLintRule => &[],
            MessageKey::LessonTest => &[],
            MessageKey::BriefBannerGoalDone => &[],
            MessageKey::BriefBannerAway => &[],
            MessageKey::BriefBannerMorning => &[],
            MessageKey::BriefLandingDoneBranch => &[],
            MessageKey::BriefLandingDoneMain => &["branch"],
            MessageKey::BriefLandingDoneDraftPr => &[],
            MessageKey::BriefLandingFallbackDirty => &[],
            MessageKey::BriefLandingFallbackNotFf => &[],
            MessageKey::BriefLandingBranchMoved => &[],
            MessageKey::BriefLandingRevertedBranch => &[],
            MessageKey::BriefItemGoalOpen => &[],
            MessageKey::BriefItemHillclimbMinMet => &[],
            MessageKey::BriefItemHillclimbMinUnmet => &[],
            MessageKey::BriefItemLanded => &[],
            MessageKey::BriefItemLandedMain => &["branch"],
            MessageKey::BriefItemUnhold => &[],
            MessageKey::BriefItemM1Preview => &[],
            MessageKey::BriefItemProofFailed => &[],
            MessageKey::BriefItemLessonSuggest => &[],
            MessageKey::BriefStubLoopback => &["stub"],
            MessageKey::BriefAssumeLocalScoring => &[],
            MessageKey::BriefAssumeNoGpu => &[],
            MessageKey::OnboardSelectBypassTerminalApp => &[],
            MessageKey::OnboardSelectBypassIterm2 => &[],
            MessageKey::OnboardSelectBypassShiftDrag => &[],
            MessageKey::OnboardSelectBypassUnknown => &[],
            MessageKey::OnboardCheckNoCli => &[],
            MessageKey::OnboardFixNoCli => &[],
            MessageKey::OnboardCheckNoRoute => &[],
            MessageKey::OnboardFixNoRoute => &[],
            MessageKey::OnboardCheckGitMissing => &[],
            MessageKey::OnboardFixGitMissing => &[],
            MessageKey::OnboardCheckSecretsPerms => &[],
            MessageKey::OnboardFixSecretsPerms => &[],
            MessageKey::OnboardCheckAgentTerminal => &[],
            MessageKey::OnboardFixAgentTerminal => &[],
            MessageKey::OnboardCheckLoginMissing => &[],
            MessageKey::OnboardFixLoginMissing => &[],
            MessageKey::OnboardCheckCredentialExpiring => &[],
            MessageKey::OnboardFixCredentialExpiring => &[],
            MessageKey::OnboardCheckCliUntested => &[],
            MessageKey::OnboardCheckCliDetectOnly => &[],
            MessageKey::OnboardCheckDockerUnavailable => &[],
            MessageKey::OnboardWarnSameVendorJudge => &[],
            MessageKey::OnboardWarnSingleJudge => &[],
            MessageKey::OnboardWarnVersionUntested => &[],
            MessageKey::OnboardSuspendLogin => &[],
            MessageKey::OnboardSuspendSetupToken => &[],
            MessageKey::OnboardSuspendWebhook => &[],
            MessageKey::OnboardPromoteStepDaemon => &[],
            MessageKey::OnboardPromoteStepSetupToken => &[],
            MessageKey::OnboardPromoteStepRemote => &[],
            MessageKey::OnboardPromoteStepWebhook => &[],
            MessageKey::OnboardPromoteStepFinish => &[],
            MessageKey::OnboardPromoteDaemonLaunchd => &[],
            MessageKey::OnboardPromoteDaemonSystemd => &[],
            MessageKey::OnboardPromoteDaemonSystemdLinger => &[],
            MessageKey::OnboardPromoteSetupTokenLoginOk => &[],
            MessageKey::OnboardPromoteSetupTokenTokenKeychain => &[],
            MessageKey::OnboardPromoteSetupTokenTokenFile => &[],
            MessageKey::OnboardPromoteRemoteLater => &[],
            MessageKey::OnboardPromoteWebhookKeychain => &[],
            MessageKey::OnboardPromoteWebhookFile => &[],
            MessageKey::OnboardPromoteWebhookTestedKeychain => &[],
            MessageKey::OnboardPromoteWebhookTestedFile => &[],
            MessageKey::OnboardPromoteFinishUnattended => &[],
            MessageKey::PremiseReviewingOtherVendor => &[],
            MessageKey::PremiseReviewingSameVendor => &[],
            MessageKey::PremiseBrokenReplanning => &[],
            MessageKey::PremiseBrokenWeakens => &[],
            MessageKey::PremiseReport => &[],
            MessageKey::PremiseReportWeakens => &[],
            MessageKey::ArenaJudging => &[],
            MessageKey::ArenaAdopted => &[],
            MessageKey::ArenaBothFailed => &[],
            MessageKey::ArenaSplit => &[],
            MessageKey::ArenaSkippedAdmission => &[],
            MessageKey::ArenaSkippedQuota => &[],
            MessageKey::ArenaOption => &[],
            MessageKey::StageChecking => &[],
            MessageKey::StageRedCheck => &[],
            MessageKey::StageJudging => &[],
            MessageKey::StageQueued => &[],
            MessageKey::StageMerging => &[],
            MessageKey::StageWaitingEnv => &[],
            MessageKey::StageGuardrailFailedLint => &[],
            MessageKey::StageGuardrailFailedTypecheck => &[],
            MessageKey::StageGuardrailFailedImportBoundary => &[],
            MessageKey::StageGuardrailFailedUnused => &[],
            MessageKey::StageRatchetRegressed => &[],
            MessageKey::StageGateWeakeningSkipAdded => &[],
            MessageKey::StageGateWeakeningAssertWeakened => &[],
            MessageKey::StageGateWeakeningExceptionSwallowed => &[],
            MessageKey::StageGateWeakeningRuleDisabled => &[],
            MessageKey::StageGateWeakeningEscapeHatch => &[],
            MessageKey::StagePassesOnBase => &[],
            MessageKey::StagePinnedTestFails => &[],
            MessageKey::StageNotRunToolMissing => &[],
            MessageKey::StageNotRunZeroCollected => &[],
            MessageKey::StageNotRunAllSkipped => &[],
            MessageKey::StageNotRunTimeout => &[],
            MessageKey::StageNotRunRunnerCrashed => &[],
            MessageKey::StageNotRunPortInUse => &[],
            MessageKey::StageNotRunBrowserFailed => &[],
            MessageKey::StageExperimentNegative => &[],
            MessageKey::StageExperimentAdopted => &[],
            MessageKey::ProofProgress => &[],
            MessageKey::ProofProgressShots => &[],
            MessageKey::ProofFailedRequired => &[],
            MessageKey::ProofFlaky => &[],
            MessageKey::ProofOptionalFailed => &[],
            MessageKey::ProofTitleScreenshot => &["step"],
            MessageKey::ProofTitleScreenshotRoute => &["route", "step"],
            MessageKey::ProofTitleStateChart => &["edges", "states_path"],
            MessageKey::ProofTitleHttpCheck => &["route", "step"],
            MessageKey::ProofTitleHttpNoResponse => &["route", "step"],
            MessageKey::ProofTitleDomCheck => &["selector", "step"],
            MessageKey::ProofTitleCliTranscript => &["step"],
            MessageKey::ProofTitleMetric => &["step"],
            MessageKey::ProofTitleLimitCheck => &["step"],
            MessageKey::ProofTitleLimitCheckSubmission => &["file", "step"],
            MessageKey::ProofTitleLimitCheckFormatMismatch => &["file", "step"],
            MessageKey::ProofTitleLaterMilestone => &["step"],
            MessageKey::ProofTitleNotRun => &["step"],
            MessageKey::ProofHowPlaywright => &[],
            MessageKey::ProofHowLaterMilestone => &[],
            MessageKey::ProofHowRerun => &[],
            MessageKey::ProofHowRan => &[],
            MessageKey::ProofHowStateChart => &[],
            MessageKey::ProofHowScoringLocal => &[],
            MessageKey::ProofHowScoringDocker => &[],
            MessageKey::ProofHowNotRunToolMissing => &[],
            MessageKey::ProofHowNotRunZeroCollected => &[],
            MessageKey::ProofHowNotRunAllSkipped => &[],
            MessageKey::ProofHowNotRunTimeout => &[],
            MessageKey::ProofHowNotRunRunnerCrashed => &[],
            MessageKey::ProofHowNotRunPortInUse => &[],
            MessageKey::ProofHowNotRunBrowserFailed => &[],
            MessageKey::OneWayWaiting => &[],
            MessageKey::RouteSkipLimitExhausted => &[],
            MessageKey::RouteSkipOwnShareReserved => &[],
            MessageKey::RouteSkipTurnedOff => &[],
            MessageKey::RouteSkipLoginNeeded => &[],
            MessageKey::RouteSkipAdapterOff => &[],
            MessageKey::ReceiptReceived => &[],
            MessageKey::ReceiptApplied => &[],
            MessageKey::ReceiptAppliedKept => &[],
            MessageKey::ReceiptArchived => &[],
            MessageKey::DiagnosisTestFailedAcceptance => &["failed_test"],
            MessageKey::DiagnosisTestFailedFullTest => &["failed_test"],
            MessageKey::DiagnosisTestFailedAcceptanceUncounted => &["failed_test"],
            MessageKey::DiagnosisCheckGuardrailLint => &[],
            MessageKey::DiagnosisCheckGuardrailTypecheck => &[],
            MessageKey::DiagnosisCheckGuardrailImportBoundary => &[],
            MessageKey::DiagnosisCheckGuardrailUnused => &[],
            MessageKey::DiagnosisCheckRatchetRegressed => &["path"],
            MessageKey::DiagnosisCheckGateWeakeningSkipAdded => &["path"],
            MessageKey::DiagnosisCheckGateWeakeningAssertWeakened => &["path"],
            MessageKey::DiagnosisCheckGateWeakeningExceptionSwallowed => &["path"],
            MessageKey::DiagnosisCheckGateWeakeningRuleDisabled => &["path"],
            MessageKey::DiagnosisCheckGateWeakeningEscapeHatch => &["path"],
            MessageKey::DiagnosisCheckPassesOnBase => &[],
            MessageKey::DiagnosisCheckPinnedTestFails => &[],
            MessageKey::DiagnosisCheckNotRunToolMissing => &[],
            MessageKey::DiagnosisCheckNotRunZeroCollected => &[],
            MessageKey::DiagnosisCheckNotRunAllSkipped => &[],
            MessageKey::DiagnosisCheckNotRunTimeout => &[],
            MessageKey::DiagnosisCheckNotRunRunnerCrashed => &[],
            MessageKey::DiagnosisCheckNotRunPortInUse => &[],
            MessageKey::DiagnosisCheckNotRunBrowserFailed => &[],
            MessageKey::DiagnosisBlockedSpecConflict => &[],
            MessageKey::DiagnosisBlockedNeedsContractChange => &[],
            MessageKey::DiagnosisBlockedMissingSubtask => &[],
            MessageKey::DiagnosisBlockedMissingEnv => &[],
            MessageKey::DiagnosisVerdictFail => &[],
            MessageKey::DiagnosisVerdictPassConditional => &[],
            MessageKey::DiagnosisVerdictError => &[],
            MessageKey::DiagnosisVerdictNotJudged => &[],
            MessageKey::DiagnosisDiffSize => &[],
            MessageKey::DiagnosisDiffLines => &[],
            MessageKey::DiagnosisHumanUndo => &[],
            MessageKey::DiagnosisRevertChecksOnly => &[],
            MessageKey::DiagnosisRevertFullChecks => &[],
            MessageKey::DiagnosisSameGateAcceptance => &["failed_test"],
            MessageKey::DiagnosisSameGateFullTest => &["failed_test"],
            MessageKey::DiagnosisSameGateCheck => &[],
            MessageKey::DiagnosisSameGateVerdict => &[],
            MessageKey::DiagnosisRecommendVendorUntried => &[],
            MessageKey::DiagnosisRouteOption => &[],
            MessageKey::ViewSnapshot => &[],
            MessageKey::ViewPeek => &[],
            MessageKey::ViewRawLog => &[],
            MessageKey::ViewDiagnosis => &[],
            MessageKey::ViewDiff => &[],
            MessageKey::ViewBriefing => &[],
            MessageKey::ViewBriefings => &[],
            MessageKey::ViewDetect => &[],
            MessageKey::ViewFolder => &[],
            MessageKey::ViewSettings => &[],
            MessageKey::ViewBlueprint => &[],
            MessageKey::ViewPlan => &[],
            MessageKey::ViewOrchestration => &[],
            MessageKey::ViewProof => &[],
            MessageKey::ViewProofText => &[],
            MessageKey::ViewLesson => &[],
            MessageKey::ViewLessons => &[],
            MessageKey::ViewArena => &[],
            MessageKey::ViewDoctor => &[],
            MessageKey::ViewSkills => &[],
            MessageKey::ViewAutocomplete => &[],
            MessageKey::ViewFeatureMaps => &[],
            MessageKey::CopyRunCommand => &[],
            MessageKey::CopyGitSwitch => &[],
            MessageKey::ValueOn => &[],
            MessageKey::ValueOff => &[],
            MessageKey::ValueApprovalReviewImportant => &[],
            MessageKey::ValueApprovalAuto => &[],
            MessageKey::ValueRunModeForeground => &[],
            MessageKey::ValueRunModeUnattended => &[],
            MessageKey::ValueLandingBranch => &[],
            MessageKey::ValueLandingDraftPr => &[],
            MessageKey::ValueLandingMain => &[],
            MessageKey::ValueLocaleAuto => &[],
            MessageKey::ValueLocaleKo => &[],
            MessageKey::ValueLocaleEn => &[],
            MessageKey::ValueGuardrailsStrict => &[],
            MessageKey::ValueGuardrailsLight => &[],
            MessageKey::ValueArenaAsk => &[],
            MessageKey::ValueApiUseWhenAfterSubscription => &[],
            MessageKey::ValueApiUseWhenAlways => &[],
            MessageKey::ValuePremiseReviewAfter => &[],
            MessageKey::ValuePercent => &[],
            MessageKey::ValueUsd => &[],
            MessageKey::ValueVendorAnthropic => &[],
            MessageKey::ValueVendorGoogle => &[],
            MessageKey::ValueVendorOpenai => &[],
            MessageKey::ValueOffering => &[],
            MessageKey::ValuePinAuto => &[],
            MessageKey::ValueMaxWorkersAuto => &[],
            MessageKey::ValueMaxWorkersUpTo => &[],
            MessageKey::ValuePackageApprove => &[],
            MessageKey::ValuePackageReject => &[],
            MessageKey::ValueHillclimbMore => &[],
            MessageKey::ValueHillclimbFinish => &[],
            MessageKey::ValueConnect => &[],
            MessageKey::ConfirmLandingBranch => &[],
            MessageKey::ConfirmLandingMain => &["branch"],
            MessageKey::ConfirmLandingDraftPr => &[],
            MessageKey::ConfirmUndoLastMerge => &[],
            MessageKey::ConfirmUndoGoal => &[],
            MessageKey::ConfirmUnhold => &[],
            MessageKey::ConfirmResumeAll => &[],
            MessageKey::ConfirmSettingApprovalDefaultAuto => &[],
            MessageKey::ConfirmSettingRunModeForeground => &[],
            MessageKey::ConfirmSettingQuotaHumanReservePctLower => &[],
            MessageKey::ConfirmSettingCreditsAllowApiFallbackOn => &[],
            MessageKey::ConfirmSettingCreditsApiUseWhenAlways => &[],
            MessageKey::ConfirmSettingCreditsApiDailyCapUsdRaise => &[],
            MessageKey::ConfirmSettingLandingDefaultMain => &[],
            MessageKey::ConfirmSettingSeedGuardrailsLight => &[],
            MessageKey::ConfirmSettingSeedGuardrailsOff => &[],
            MessageKey::PlaybookSignalStackTrace => &[],
            MessageKey::PlaybookSignalErrorWords => &["words"],
            MessageKey::PlaybookSignalFailingTest => &[],
            MessageKey::PlaybookSignalHurryWords => &["words"],
            MessageKey::PlaybookSignalShortDeadline => &[],
            MessageKey::PlaybookSignalMetricWords => &["words"],
            MessageKey::PlaybookSignalMetricRepo => &[],
            MessageKey::PlaybookSignalCleanupWords => &["words"],
            MessageKey::PlaybookSignalFromLesson => &[],
            MessageKey::PlaybookSignalNone => &[],
            MessageKey::PlaybookSignalModelDiffers => &[],
            MessageKey::PlaybookSignalPersonChose => &[],
            MessageKey::PrepareDetailGitError => &[],
            MessageKey::PrepareDetailPathRule => &["path"],
            MessageKey::PrepareDetailInstallFailed => &[],
            MessageKey::PrepareDetailDockerDown => &[],
            MessageKey::PrepareDetailCheckFailed => &[],
            MessageKey::PrepareDetailGuardrailFailedLint => &[],
            MessageKey::PrepareDetailGuardrailFailedTypecheck => &[],
            MessageKey::PrepareDetailGuardrailFailedImportBoundary => &[],
            MessageKey::PrepareDetailGuardrailFailedUnused => &[],
            MessageKey::PrepareDetailFolderNotEmpty => &[],
            MessageKey::ViolationZonesOverlap => &[],
            MessageKey::ViolationBugfixNeedsRepro => &[],
            MessageKey::ViolationBuildWithoutTest => &[],
            MessageKey::ViolationArenaNotPrototype => &[],
            MessageKey::ViolationArenaOptions => &[],
            MessageKey::ViolationArenaCriteria => &[],
            MessageKey::ViolationStateName => &[],
            MessageKey::ViolationTransitionUnknownState => &[],
            MessageKey::ViolationHillclimbNeedsMetric => &[],
            MessageKey::ViolationMilestoneRole => &[],
            MessageKey::ViolationGuardrailUnknownRule => &[],
            MessageKey::ViolationZoneNoSuccessPath => &[],
            MessageKey::ViolationIntake => &[],
            MessageKey::EtaOverrunLimitWait => &[],
            MessageKey::EtaOverrunRetrying => &[],
            MessageKey::EtaOverrunSlowTests => &[],
            MessageKey::SkillHostOnlyMcp => &[],
            MessageKey::SkillHostOnlyNetwork => &[],
            MessageKey::SkillHostOnlyCredentials => &[],
            MessageKey::AutocompleteHold => &[],
            MessageKey::AutocompleteGoal => &[],
            MessageKey::AutocompleteTodo => &[],
            MessageKey::AutocompleteWordtable => &[],
            MessageKey::AutocompleteRecent => &[],
            MessageKey::PlaceBlockedMemory => &[],
            MessageKey::PlaceBlockedCpu => &[],
            MessageKey::PlaceBlockedDisk => &[],
            MessageKey::PlaceBlockedLimit => &[],
            MessageKey::PlaceBlockedLoginHome => &[],
            MessageKey::PlaceBlockedSsh => &[],
            MessageKey::PlaceBlockedStaleSample => &[],
            MessageKey::PlaceBlockedMergeQueue => &[],
            MessageKey::DisabledSingleJudge => &[],
            MessageKey::DisabledNeedsPromote => &[],
            MessageKey::DisabledNoApiKey => &[],
            MessageKey::NotifyOpenOrch => &[],
            MessageKey::NotifyUnhold => &[],
            MessageKey::NotifyGoalDone => &[],
            MessageKey::NotifyApiSwitch => &[],
            MessageKey::NotifySpendSpike => &[],
            MessageKey::NotifyRunawayStop => &[],
            MessageKey::NotifyInfraBreaker => &[],
            MessageKey::NotifyLowDiversityMerge => &[],
            MessageKey::NotifyAutoRevert => &[],
            MessageKey::NotifyAgyLoginLost => &[],
            MessageKey::NotifySetupTokenExpiring => &[],
            MessageKey::NotifyContentBlock => &[],
            MessageKey::LessonSetupLint => &[],
            MessageKey::LessonSetupTypecheck => &[],
            MessageKey::LessonSetupImportBoundary => &[],
            MessageKey::LessonSetupUnused => &[],
            MessageKey::TodoUnholdPremiseTitle => &["lineage"],
            MessageKey::TodoUnholdBlockedTitle => &["lineage"],
            MessageKey::TodoUnholdOneWayTitle => &["lineage"],
            MessageKey::TodoUnholdHumanUndoTitle => &["lineage"],
            MessageKey::TodoBriefingUnreadAwayTitle => &[],
            MessageKey::TodoBriefingUnreadMorningTitle => &[],
            MessageKey::TodoProofFailedOptionalTitle => &[],
            MessageKey::TodoUnholdGroupTitle => &[],
            MessageKey::TodoResumeScopeRepoChangedTitle => &[],
            MessageKey::TodoPhase0WaitingNoRouteTitle => &[],
            MessageKey::ConfirmUnholdGroup => &[],
            MessageKey::ConfirmResumeRepo => &[],
            MessageKey::ConfirmGoalCancel => &[],
            MessageKey::ConfirmSingleJudge => &[],
            MessageKey::ErrorSingleJudge => &[],
            MessageKey::RepoChangeConfig => &[],
            MessageKey::RepoChangeHooks => &[],
            MessageKey::RepoChangeRefs => &[],
            MessageKey::RepoChangeWorktrees => &[],
            MessageKey::RepoChangeObjects => &[],
            MessageKey::RepoChangeHead => &[],
            MessageKey::RepoChangeInfo => &[],
            MessageKey::RepoChangeMain => &[],
            MessageKey::RepoChangeNoBaseline => &[],
            MessageKey::CauseAskNoRoute => &[],
            MessageKey::CauseAskNoAnswer => &[],
            MessageKey::Phase0FixedQuestions => &[],
            MessageKey::SizeFiles => &[],
            MessageKey::SizeLines => &[],
            MessageKey::SizeBinary => &[],
            MessageKey::SizePublicApi => &[],
            MessageKey::SizeDependency => &[],
            MessageKey::SizeSensitive => &[],
            MessageKey::SizeUntrustedInputs => &[],
            MessageKey::StageCheckProgress => &[],
            MessageKey::StageCheckFailed => &[],
            MessageKey::StageChecksPassed => &[],
            MessageKey::StageJudgeProgress => &[],
            MessageKey::StageJudgePassed => &[],
            MessageKey::StageJudgeFailed => &[],
            MessageKey::StageJudgeError => &[],
            MessageKey::StageMergeRecheck => &[],
            MessageKey::StageMergeConflict => &[],
            MessageKey::StageMilestoneProof => &[],
            MessageKey::StageMilestoneProofDone => &[],
            MessageKey::ActionGoalCancelLabel => &[],
            MessageKey::ActionGoalAcceptSingleJudgeLabel => &[],
            MessageKey::ActionHoldRetryGroupLabel => &[],
            MessageKey::ViewCardSpec => &[],
            MessageKey::ViewEvents => &[],
            MessageKey::HoldWorkspacePutBack => &[],
            MessageKey::HoldWorkspaceMovedAside => &["path"],
            MessageKey::HoldWorkspaceNoChanges => &[],
            MessageKey::ChecksStopped => &[],
            MessageKey::ChecksChanged => &[],
            MessageKey::ChecksFullStop => &[],
            MessageKey::UndoLandingBehind => &["branch"],
            MessageKey::UndoRefusedNoChecks => &[],
            MessageKey::UndoRefusedConflict => &[],
            MessageKey::UndoRefusedInProgress => &[],
            MessageKey::UndoRefusedRepository => &[],
            MessageKey::UndoRefusedBranchCheckedOut => &["branch"],
            MessageKey::UndoRefusedUnsavedChanges => &["branch"],
            MessageKey::UndoRefusedBranchMissing => &["branch"],
            MessageKey::UndoRefusedBranchMoved => &["branch"],
            MessageKey::UndoRefusedOtherWork => &["branch"],
            MessageKey::BriefLandingRevertedMain => &["branch"],
            MessageKey::DisabledNotAvailableYet => &[],
            MessageKey::CopyShowFiles => &[],
            MessageKey::TodoOfferingOffTitle => &[],
            MessageKey::TodoLimitsExhaustedTitle => &[],
            MessageKey::TodoLimitsExhaustedUnknownTitle => &[],
            MessageKey::TodoPaidCreditsTitle => &[],
            MessageKey::TodoCredentialMissingCliTitle => &[],
            MessageKey::TodoCliStoppedCliTitle => &[],
            MessageKey::TodoCliRefusedCliTitle => &[],
            MessageKey::TodoControlApplyRefusedTitle => &[],
            MessageKey::RouteOffContentRefused => &[],
            MessageKey::RouteOffModelGone => &[],
            MessageKey::RouteOffCliChanged => &[],
            MessageKey::RouteOffSecretLeaked => &[],
            MessageKey::PlaceBlockedProcesses => &[],
            MessageKey::PlanNoteSizeRaised => &[],
            MessageKey::PlanNoteNamesTestFile => &["path"],
            MessageKey::PlanNoteNamesOutsideFile => &["path"],
            MessageKey::PlanNoteJoinedLineage => &["lineage"],
            MessageKey::ViolationControlFile => &["file"],
            MessageKey::ActionCardStartLabel => &[],
            MessageKey::HoldWorkspaceBrokenRule => &["paths"],
            MessageKey::BriefLandingFallbackHeld => &[],
            MessageKey::BriefLandingFallbackFilter => &[],
            MessageKey::BriefLandingFallbackGit => &[],
            MessageKey::BriefLandingFallbackOneJudge => &[],
            MessageKey::BriefLandingAutoFailed => &[],
            MessageKey::ConfirmGoalSetAuto => &[],
            MessageKey::UndoRefusedMainMoved => &[],
            MessageKey::ViolationNoSuccessProof => &[],
        }
    }
}
