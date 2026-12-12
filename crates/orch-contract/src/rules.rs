//! Contract rules that a field type alone cannot state: those checked when decoding, and the
//! tables the engine follows and the tests check (setting shapes, doctor checks, queries).

use crate::{ActionRequest, ActionRequestWire, ActionSpec, ActionSpecWire};

impl TryFrom<ActionSpecWire> for ActionSpec {
    type Error = &'static str;

    /// §27.4: an `ActionSpec` is exactly one of an action, a read-only query or a copy target.
    fn try_from(w: ActionSpecWire) -> Result<Self, &'static str> {
        let set = usize::from(w.action.is_some())
            + usize::from(w.query.is_some())
            + usize::from(w.copy.is_some());
        if set != 1 {
            return Err("an ActionSpec has exactly one of action, query and copy");
        }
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

impl TryFrom<ActionRequestWire> for ActionRequest {
    type Error = String;

    /// §27.5: `params` is the structure of `action`, so its `kind` tag names the same action.
    fn try_from(w: ActionRequestWire) -> Result<Self, String> {
        if w.params.action() != w.action {
            return Err(format!(
                "params are for {}, the request is {}",
                w.params.action().as_str(),
                w.action.as_str()
            ));
        }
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

impl crate::ActionKind {
    /// Actions whose confirm modal is always the human-only one (§27.5 table, 'human confirm'
    /// = yes; §31 I2). Others may still need it depending on state (lifting a full stop,
    /// weakening a setting, approving SE4); the engine decides those per request and says so in
    /// `ActionSpec.human_only` and `ConfirmChallenge.human_only`.
    pub const fn always_human_only(self) -> bool {
        use crate::ActionKind as A;
        matches!(
            self,
            A::HoldRetryHint
                | A::HoldRetryRoute
                | A::HoldEditCard
                | A::HoldAcceptReplan
                | A::HoldWorkspaceDone
                | A::SettingsPromote
                | A::ControlApply
        )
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
            | K::ParserEnabled => SettingShape::Scalar,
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
];
