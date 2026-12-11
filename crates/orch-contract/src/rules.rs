//! Contract rules that a field type alone cannot state, checked when decoding.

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
