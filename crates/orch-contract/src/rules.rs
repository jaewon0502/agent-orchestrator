//! Contract rules that a field type alone cannot state: those checked when decoding and
//! encoding, and the tables the engine follows and the tests check (confirmations, setting
//! shapes, doctor checks, queries).
//!
//! The fields of `ActionSpec` and `ActionRequest` are public (docs/RUST_ARCHITECTURE.md §6), so
//! a value can break a rule after it was built. Encoding refuses what decoding refuses, so such a
//! value fails where it was made instead of in the peer that reads it.

use crate::{
    ActionKind, ActionParams, ActionRequest, ActionRequestWire, ActionSpec, ActionSpecWire,
    CommandSpec, Expect, ParamSpec, PlainMessageRef, TargetRef,
};
use serde::Serialize;
use serde::ser::{Error as _, Serializer};

/// §27.4: an `ActionSpec` is exactly one of an action, a read-only query or a copy target.
fn one_target(
    action: Option<ActionKind>,
    query: Option<&String>,
    copy: Option<&CommandSpec>,
) -> Result<(), &'static str> {
    let set =
        usize::from(action.is_some()) + usize::from(query.is_some()) + usize::from(copy.is_some());
    if set == 1 {
        Ok(())
    } else {
        Err("an ActionSpec has exactly one of action, query and copy")
    }
}

/// §27.5: `params` is the structure of `action`, so its `kind` tag names the same action.
fn params_of(action: ActionKind, params: &ActionParams) -> Result<(), String> {
    if params.action() == action {
        Ok(())
    } else {
        Err(format!(
            "params are for {}, the request is {}",
            params.action().as_str(),
            action.as_str()
        ))
    }
}

impl TryFrom<ActionSpecWire> for ActionSpec {
    type Error = &'static str;

    fn try_from(w: ActionSpecWire) -> Result<Self, &'static str> {
        one_target(w.action, w.query.as_ref(), w.copy.as_ref())?;
        Ok(ActionSpec {
            action: w.action,
            query: w.query,
            copy: w.copy,
            key: w.key,
            label: w.label,
            human_only: w.human_only,
            needs_confirm: w.needs_confirm,
            destructive: w.destructive,
            params: w.params,
        })
    }
}

impl ActionSpec {
    #[must_use]
    pub fn action(&self) -> Option<ActionKind> {
        self.action
    }

    #[must_use]
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }

    #[must_use]
    pub fn copy(&self) -> Option<&CommandSpec> {
        self.copy.as_ref()
    }
}

impl Serialize for ActionSpec {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            action: Option<ActionKind>,
            query: &'a Option<String>,
            copy: &'a Option<CommandSpec>,
            key: &'a str,
            label: &'a PlainMessageRef,
            human_only: bool,
            needs_confirm: bool,
            destructive: bool,
            params: &'a [ParamSpec],
        }
        let Self {
            action,
            query,
            copy,
            key,
            label,
            human_only,
            needs_confirm,
            destructive,
            params,
        } = self;
        one_target(*action, query.as_ref(), copy.as_ref()).map_err(S::Error::custom)?;
        Wire {
            action: *action,
            query,
            copy,
            key,
            label,
            human_only: *human_only,
            needs_confirm: *needs_confirm,
            destructive: *destructive,
            params,
        }
        .serialize(s)
    }
}

impl TryFrom<ActionRequestWire> for ActionRequest {
    type Error = String;

    fn try_from(w: ActionRequestWire) -> Result<Self, String> {
        params_of(w.action, &w.params)?;
        Ok(ActionRequest {
            request_id: w.request_id,
            action: w.action,
            item_id: w.item_id,
            target: w.target,
            params: w.params,
            expect: w.expect,
        })
    }
}

impl ActionRequest {
    /// A request for the action `params` are the structure of (§27.5).
    pub fn new(
        request_id: impl Into<String>,
        params: ActionParams,
        item_id: Option<String>,
        target: Option<TargetRef>,
        expect: Expect,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            action: params.action(),
            item_id,
            target,
            params,
            expect,
        }
    }

    #[must_use]
    pub fn action(&self) -> ActionKind {
        self.action
    }
}

impl Serialize for ActionRequest {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            request_id: &'a str,
            action: ActionKind,
            item_id: &'a Option<String>,
            target: &'a Option<TargetRef>,
            params: &'a ActionParams,
            expect: &'a Expect,
        }
        let Self {
            request_id,
            action,
            item_id,
            target,
            params,
            expect,
        } = self;
        params_of(*action, params).map_err(S::Error::custom)?;
        Wire {
            request_id,
            action: *action,
            item_id,
            target,
            params,
            expect,
        }
        .serialize(s)
    }
}

impl crate::ActionKind {
    /// Actions whose confirm modal is always the human-only one (§27.5 table, 'human confirm'
    /// = yes; §31 I2). Others may still need it depending on their params or the state (lifting
    /// the full stop, weakening a setting, approving SE4): `ActionParams::confirm_need` answers
    /// for one request, and the engine says so in `ActionSpec.human_only` and
    /// `ConfirmChallenge.human_only`.
    pub const fn always_human_only(self) -> bool {
        use crate::ActionKind as A;
        matches!(
            self,
            A::HoldRetryHint
                | A::HoldRetryRoute
                | A::HoldEditCard
                | A::HoldAcceptReplan
                | A::HoldWorkspaceDone
                | A::HoldRetryGroup
                | A::SettingsPromote
                | A::ControlApply
        )
    }
}

/// The confirmation an action needs before the engine runs it (§27.5 '사람 확인', §31 I2),
/// lowest first: knowing more about a request can only raise it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConfirmNeed {
    /// No modal ('아니요').
    None,
    /// The ordinary `Enter` modal ('아니요(확인)', '아니요(확인 모달)'): `needs_confirm` with
    /// `ConfirmChallenge.human_only = false`.
    Enter,
    /// The human-only modal ('예'): `needs_confirm` with `ConfirmChallenge.human_only = true`.
    /// `Auto` never skips it.
    HumanOnly,
}

/// What a `settings_set` does to the value it replaces (§23.3, §27.5 `settings_set` '사람 확인').
/// Only the engine knows the value in force, so a screen leaves this `Neutral`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SettingChange {
    /// Strengthens the setting or leaves its strength as it is (§23.3 `strengthen`, `neutral`):
    /// the ordinary modal. Turning premise review or the arena off and lowering the verify-share
    /// target are here.
    #[default]
    Neutral,
    /// Weakens the setting (X8, lowering `seed.guardrails` included): the human-only modal.
    Weakens,
}

/// What the state a request meets adds to its params (§27.5 '사람 확인'). The engine knows all
/// of it. A screen sets what its snapshot shows and leaves the rest at the default, so its answer
/// is the least the request needs: the engine may ask for more than that, never for less.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ConfirmState {
    /// `resume` lifts the full stop (a stop with `scope = all`, the `resume_all` item), or takes
    /// the state of a canonical repository that changed outside orch as the new baseline (a stop
    /// with `scope = repo`, §24.2 1). Lifting any other scoped stop or a queue pause is not one of
    /// them.
    pub lifts_full_stop: bool,
    /// `one_way_approve` releases a `HoldKind.ONE_WAY` hold (its `unhold` item), not a
    /// `one_way_review` item.
    pub releases_one_way_hold: bool,
    /// What a `settings_set` does to the value in force.
    pub setting: SettingChange,
}

impl crate::ActionParams {
    /// The confirmation this request needs (§27.5 '사람 확인', §31 I2). Only `resume`,
    /// `one_way_approve` and `settings_set` read `state`; every other action has the same answer
    /// in any state. Unless the answer is `None`, the engine answers `needs_confirm` with
    /// `ConfirmChallenge.human_only` set exactly when it is `HumanOnly`. `confirm` needs none: it
    /// is the answer to a modal. No wildcard arm: a new action must choose its row here.
    #[must_use]
    pub fn confirm_need(&self, state: ConfirmState) -> ConfirmNeed {
        use crate::ActionParams as P;
        use ConfirmNeed::{Enter, HumanOnly, None};
        match self {
            // '예': a hold the person lifts (v4 `unhold`), unattended mode, the control plan.
            P::HoldRetryHint { .. }
            | P::HoldRetryRoute { .. }
            | P::HoldEditCard { .. }
            | P::HoldAcceptReplan { .. }
            | P::HoldWorkspaceDone { .. }
            | P::HoldRetryGroup { .. }
            | P::SettingsPromote { .. }
            | P::ControlApply { .. } => HumanOnly,
            // Approving SE4 and settling its unknown outcome are human-only; rejecting is not.
            P::Se4Decide { decision, .. } if decision == "reject" => Enter,
            P::Se4Decide { .. } => HumanOnly,
            P::Resume { .. } if state.lifts_full_stop => HumanOnly,
            P::OneWayApprove { .. } if state.releases_one_way_hold => Enter,
            // Changing the run mode switches between foreground and unattended.
            P::SettingsSet { key, .. } => match state.setting {
                _ if *key == crate::SettingKey::RunMode => HumanOnly,
                SettingChange::Weakens => HumanOnly,
                SettingChange::Neutral => Enter,
            },
            // '아니요(확인)', '아니요(확인 모달)'.
            P::GoalSetApprovalMode { .. }
            | P::BlueprintCancel { .. }
            | P::GoalCancel { .. }
            | P::GoalAcceptSingleJudge { .. }
            | P::ArenaPick { .. }
            | P::ArenaDropGraft { .. }
            | P::HoldSkipCard { .. }
            | P::LandingApply { .. }
            | P::UndoLastMerge { .. }
            | P::UndoGoal { .. }
            | P::SettingsSetList { .. }
            | P::SettingsPin { .. }
            | P::OfferingEnable { .. }
            | P::OfferingDisable { .. } => Enter,
            // '아니요'.
            P::Resume { .. }
            | P::OneWayApprove { .. }
            | P::Phase0Start { .. }
            | P::Phase0Answer { .. }
            | P::Phase0QuestionsDone { .. }
            | P::Phase0Cancel { .. }
            | P::BlueprintConfirm { .. }
            | P::BlueprintRevise { .. }
            | P::BlueprintExport { .. }
            | P::BlueprintReplace { .. }
            | P::BlueprintSet { .. }
            | P::BlueprintSetPlaybook { .. }
            | P::BlueprintHold { .. }
            | P::PrepareRetry { .. }
            | P::PrepareFixAuto { .. }
            | P::PrepareBackToBlueprint { .. }
            | P::PrepareCancel { .. }
            | P::LaunchNow { .. }
            | P::LaunchHold { .. }
            | P::LaunchSeedOnly { .. }
            | P::LaunchRevise { .. }
            | P::LaunchReplaceCards { .. }
            | P::FeedbackSubmit { .. }
            | P::PackageDecide { .. }
            | P::SkillsConfirm { .. }
            | P::LessonAccept { .. }
            | P::LessonDismiss { .. }
            | P::ProofOpen { .. }
            | P::ProofRerun { .. }
            | P::ProofFixCard { .. }
            | P::OneWayHold { .. }
            | P::HillclimbDecide { .. }
            | P::HoldOpenWorkspace { .. }
            | P::HoldAskAi { .. }
            | P::GoalFollowup { .. }
            | P::Stop { .. }
            | P::Pause { .. }
            | P::RecoveryResume { .. }
            | P::ExitChoice { .. }
            | P::CredConnect { .. }
            | P::CliRecheck { .. }
            | P::BriefingMarkRead { .. }
            | P::TodoDismiss { .. }
            | P::CardSetModel { .. }
            | P::GoalSetModels { .. }
            | P::SkillSetExcluded { .. }
            | P::CardStart { .. }
            | P::Confirm { .. } => None,
        }
    }
}

/// How a setting's value travels (§27.10 `SettingRow`): one `Scalar` in `value`, a list in
/// `list`, a map in `map`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingShape {
    Scalar,
    List,
    Map,
}

impl crate::SettingKey {
    /// The shape of this key's value (§27.10 '목록·맵 설정 값'). A list key changes with
    /// `settings_set_list`, a map key with `settings_pin`, every other key with `settings_set`
    /// (§27.5); the engine answers a request naming a key of another shape with `rejected`
    /// (`error.bad_request`). No wildcard arm: a new key must choose its shape here.
    pub const fn shape(self) -> SettingShape {
        use crate::SettingKey as K;
        match self {
            K::QuotaSaveOrder => SettingShape::List,
            K::ParserPins => SettingShape::Map,
            K::ApprovalDefault
            | K::RunMode
            | K::HumanReservePct
            | K::AllowApiFallback
            | K::LandingDefault
            | K::AlertsDesktop
            | K::UiLocale
            | K::PremiseReviewAfter
            | K::VerifyShareTarget
            | K::Arena
            | K::SeedGuardrails
            | K::UiMouse
            | K::CreditsApiDailyCapUsd
            | K::CreditsApiUseWhen
            | K::SkillsAutoScan
            | K::ParserEnabled
            | K::MemoryMaxWorkers => SettingShape::Scalar,
        }
    }
}

/// One check the doctor reports (§27.10 '감지와 `doctor` 점검 항목'): its code, the level a
/// finding of it always has, and whether it carries a fix (`onboard.fix.<code>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoctorCheck {
    pub code: &'static str,
    pub level: crate::Level,
    pub has_fix: bool,
}

const fn check(code: &'static str, level: crate::Level, has_fix: bool) -> DoctorCheck {
    DoctorCheck {
        code,
        level,
        has_fix,
    }
}

/// The codes `DoctorFinding.code` takes, in the order findings of one level are listed.
/// `Blocker.code` takes its values from the same list, plus the blocker-only `agent_terminal`
/// (the agent-app terminal cannot send `ux_query doctor`, §27.5). A code without a fix is one
/// where the person has nothing to do: the engine follows an untested CLI version itself (§4.7),
/// a detect-only CLI has no adapter yet, and Docker is needed only for competition scoring.
pub const DOCTOR_CHECKS: &[DoctorCheck] = {
    use crate::Level::{High, Info, Warn};
    &[
        check("no_cli", High, true),              // §23.1: no CLI with an adapter
        check("no_route", High, true),            // §23.1: CLIs but no credential at all
        check("git_missing", High, true),         // §23.1: git below the floor
        check("secrets_perms", High, true),       // §23.1, §27.11: a secrets file's permissions
        check("login_missing", Warn, true),       // `CliDetect.login` or `credential` missing
        check("credential_expiring", Warn, true), // `CliDetect.credential` expiring
        check("cli_untested", Warn, false),       // §23.1: a version outside the tested range
        check("cli_detect_only", Info, false),    // §23.1: detected, no adapter yet
        check("docker_unavailable", Info, false), // §22.4, §24.1: only competition scoring
    ]
};

/// Names of the read-only queries (`ux_query`, §27.5) an `ActionSpec.query` may name.
pub const QUERIES: &[&str] = &[
    "snapshot",
    "peek",
    "raw_log",
    "diagnosis",
    "diff",
    "briefing",
    "briefings",
    "detect",
    "folder",
    "settings",
    "blueprint",
    "plan",
    "orchestration",
    "proof",
    "proof_text",
    "lesson",
    "lessons",
    "arena",
    "doctor",
    "skills",
    "autocomplete",
    "feature_maps",
    "card_spec",
    "events",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::Kind;

    fn expect() -> Expect {
        Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        }
    }

    #[test]
    fn a_new_request_takes_its_action_from_its_params() {
        let target = TargetRef::new(Kind::Card, "C00001").unwrap();
        let r = ActionRequest::new(
            "r1",
            ActionParams::Stop {
                scope: "card".into(),
                target: Some("C00001".into()),
            },
            Some("stop:C00001".into()),
            Some(target.clone()),
            expect(),
        );
        assert_eq!(r.action(), ActionKind::Stop);
        assert_eq!(r.action, ActionKind::Stop);
        assert_eq!(
            (
                r.request_id.as_str(),
                r.item_id.as_deref(),
                r.target.as_ref()
            ),
            ("r1", Some("stop:C00001"), Some(&target))
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["action"], "stop");
        let back: ActionRequest = serde_json::from_value(json).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn action_spec_accessors_read_its_one_target() {
        let spec: ActionSpec = serde_json::from_value(serde_json::json!({
            "query": "diff", "key": "d", "label": {"key": "view.diff"},
            "human_only": false, "needs_confirm": false, "destructive": false
        }))
        .unwrap();
        assert_eq!(
            (spec.action(), spec.query(), spec.copy()),
            (None, Some("diff"), None)
        );
    }
}
