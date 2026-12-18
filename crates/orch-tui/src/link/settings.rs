//! Use the engine's current options and security grades (§23.3, §27.5).
use super::{EngineLink, LinkError, validate::Confirmation};
use orch_client::EngineClient;
use orch_contract::{
    ActionParams, ActionRequest, MessageKey, MessageRef, RunMode, Scalar, SettingKey, SettingRow,
    SettingShape, SettingsView,
};
use serde_json::json;
use std::collections::BTreeSet;

// The decoder accepts all three fields. Check the stored shape separately from
// today's choices: a disconnected route must still be clearable.
fn valid_row(row: &SettingRow) -> bool {
    match row.key.shape() {
        SettingShape::Scalar => {
            row.list.is_empty()
                && row.map.is_empty()
                && row.options.iter().all(|o| o.entry.is_none())
        }
        SettingShape::List => {
            let mut vendors = BTreeSet::new();
            let mut saved = BTreeSet::new();
            row.value == Scalar::Null
                && row.map.is_empty()
                && row.options.iter().all(|o| {
                    let Scalar::Str(id) = &o.value else {
                        return false;
                    };
                    o.entry.is_none()
                        && !id.trim().is_empty()
                        && vendors.insert(id)
                        && o.security == "neutral"
                        && o.label.key.as_str().strip_prefix("value.vendor.") == Some(id.as_str())
                        && o.label.args.is_empty()
                        && o.label.text_args.is_empty()
                })
                && row
                    .list
                    .iter()
                    .all(|id| !id.trim().is_empty() && saved.insert(id))
        }
        SettingShape::Map => {
            // Different roles may share the same offering or automatic choice.
            let mut choices = BTreeSet::new();
            row.value == Scalar::Null
                && row.list.is_empty()
                && row.options.iter().all(|o| {
                    let Some(role) = o.entry.as_deref() else {
                        return false;
                    };
                    let id = match &o.value {
                        Scalar::Null
                            if o.label.key == MessageKey::ValuePinAuto
                                && o.label.args.is_empty() =>
                        {
                            None
                        }
                        Scalar::Str(id)
                            if !id.trim().is_empty()
                                && o.label.key == MessageKey::ValueOffering
                                && o.label.args.len() == 1
                                && o.label.args.get("offering_id") == Some(&o.value) =>
                        {
                            Some(id.as_str())
                        }
                        _ => return false,
                    };
                    !role.trim().is_empty()
                        && o.security == "neutral"
                        && o.label.text_args.is_empty()
                        && choices.insert((role, id))
                })
                && choices
                    .iter()
                    .all(|(role, _)| choices.contains(&(role, None)))
                && row
                    .map
                    .iter()
                    .all(|(role, id)| !role.trim().is_empty() && !id.trim().is_empty())
        }
    }
}

// A scalar prompt can name the setting or describe a particular change (§27.5).
// Match the requested value, leaving the security classification to the engine.
fn scalar_label(key: SettingKey, value: &Scalar, label: &MessageRef) -> bool {
    use MessageKey as M;
    use SettingKey as K;
    let named =
        |setting, choice: &str| key == setting && matches!(value, Scalar::Str(v) if v == choice);
    match label.key {
        M::ConfirmSettingQuotaHumanReservePctLower => {
            key == K::HumanReservePct
                && matches!(value, Scalar::Int(_))
                && label.args.len() == 1
                && label.args.get("value") == Some(value)
        }
        M::ConfirmSettingCreditsApiDailyCapUsdRaise => {
            key == K::CreditsApiDailyCapUsd
                && label.args.len() == 1
                && matches!(value, Scalar::Float(usd)
                    if label.args.get("usd") == Some(&Scalar::Str(usd.to_string())))
        }
        _ if !label.args.is_empty() => false,
        M::ActionSettingsSetLabel => true,
        M::ConfirmSettingApprovalDefaultAuto => named(K::ApprovalDefault, "auto"),
        M::ConfirmSettingRunModeForeground => named(K::RunMode, "foreground"),
        M::ConfirmSettingCreditsAllowApiFallbackOn => {
            key == K::AllowApiFallback && *value == Scalar::Bool(true)
        }
        M::ConfirmSettingCreditsApiUseWhenAlways => named(K::CreditsApiUseWhen, "always"),
        M::ConfirmSettingLandingDefaultMain => named(K::LandingDefault, "main"),
        M::ConfirmSettingSeedGuardrailsLight => named(K::SeedGuardrails, "light"),
        M::ConfirmSettingSeedGuardrailsOff => named(K::SeedGuardrails, "off"),
        _ => label.key.as_str().strip_prefix("setting.") == Some(key.as_str()),
    }
}

pub(super) fn valid_label(params: &ActionParams, label: &MessageRef) -> bool {
    let key = match params {
        ActionParams::SettingsSet { key, value } => {
            return label.text_args.is_empty() && scalar_label(*key, value, label);
        }
        // Collection prompts name the setting. Their values come from the request.
        ActionParams::SettingsSetList { key, .. } => *key,
        ActionParams::SettingsPin { .. } => SettingKey::ParserPins,
        _ => return true,
    };
    label.key.as_str().strip_prefix("setting.") == Some(key.as_str())
        && label.args.is_empty()
        && label.text_args.is_empty()
}

impl<C: EngineClient> EngineLink<C> {
    pub fn settings(&mut self) -> Result<SettingsView, LinkError> {
        let reply = self.query("settings", &json!({}))?;
        match serde_json::from_value::<SettingsView>(reply) {
            Ok(view)
                if view.rows.iter().all(valid_row)
                    && view.clis.iter().all(super::inspect::valid_cli) =>
            {
                Ok(view)
            }
            _ => {
                self.disconnect();
                Err(LinkError::Protocol)
            }
        }
    }

    pub(super) fn setting_confirmation(
        &mut self,
        request: &ActionRequest,
        minimum: Confirmation,
    ) -> Result<Confirmation, LinkError> {
        let invalid = LinkError::InvalidAction;
        let (key, shape) = match &request.params {
            ActionParams::SettingsSet { key, .. } => (*key, SettingShape::Scalar),
            ActionParams::SettingsSetList { key, .. } => (*key, SettingShape::List),
            ActionParams::SettingsPin { .. } => (SettingKey::ParserPins, SettingShape::Map),
            _ => return Ok(minimum),
        };
        if key.shape() != shape
            || request.item_id.is_some()
            || request.target.is_some()
            || request.expect.item_version.is_some()
            || request.expect.blueprint.is_some()
            || request.expect.merge_id.is_some()
        {
            return Err(invalid);
        }
        // Settings actions carry no scope. Never pick the first of several matching rows.
        let view = self.settings()?;
        let mut rows = view.rows.iter().filter(|row| row.key == key);
        let row = rows.next().ok_or(invalid)?;
        if rows.next().is_some() || row.disabled_reason.is_some() {
            return Err(invalid);
        }
        let mut human = matches!(minimum, Confirmation::Human);
        match &request.params {
            ActionParams::SettingsSet { value, .. } => {
                if key == SettingKey::RunMode
                    && !matches!(value, Scalar::Str(v) if RunMode::ALL.iter().any(|m| m.as_str() == v))
                {
                    return Err(invalid);
                }
                // For direct input the engine classifies the proposed value.
                if !row.options.is_empty() {
                    let mut options = row.options.iter().filter(|o| &o.value == value);
                    let option = options.next().ok_or(invalid)?;
                    if options.next().is_some() {
                        return Err(invalid);
                    }
                    match option.security.as_str() {
                        "weaken" => human = true,
                        "strengthen" | "neutral" => {}
                        _ => return Err(invalid),
                    }
                }
            }
            ActionParams::SettingsSetList { values, .. } => {
                let mut seen = BTreeSet::new();
                if !values.iter().all(|id| {
                    seen.insert(id)
                        && row
                            .options
                            .iter()
                            .any(|o| matches!(&o.value, Scalar::Str(v) if v == id))
                }) {
                    return Err(invalid);
                }
            }
            ActionParams::SettingsPin { role, offering_id } => {
                if !row.options.iter().any(|o| {
                    o.entry.as_ref() == Some(role)
                        && match (&o.value, offering_id) {
                            (Scalar::Null, None) => true,
                            (Scalar::Str(id), Some(want)) => id == want,
                            _ => false,
                        }
                }) {
                    return Err(invalid);
                }
            }
            _ => return Err(invalid),
        }
        Ok(if human {
            Confirmation::Human
        } else {
            Confirmation::Required
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{ActionKind, ActionSpec, Expect};
    use orch_mock::MockEngine;

    fn setting_label(key: SettingKey) -> Option<MessageRef> {
        serde_json::from_value(json!({"key": format!("setting.{}", key.as_str())})).ok()
    }

    // A prompt must name the requested key, so a second list key needs no change here.
    #[test]
    fn collection_prompts_must_name_the_requested_key() {
        let labelled: Vec<_> = SettingKey::ALL
            .iter()
            .filter_map(|k| Some((*k, setting_label(*k)?)))
            .collect();
        assert!(labelled.len() > 2);
        for &requested in &SettingKey::ALL {
            let mut params = vec![ActionParams::SettingsSetList {
                key: requested,
                values: vec![],
            }];
            if requested == SettingKey::ParserPins {
                params.push(ActionParams::SettingsPin {
                    role: "verify".into(),
                    offering_id: None,
                });
            }
            for params in &params {
                for (key, label) in &labelled {
                    assert_eq!(
                        valid_label(params, label),
                        *key == requested,
                        "{params:?} {key:?}"
                    );
                    let mut with_arg = label.clone();
                    with_arg.args.insert("value".into(), Scalar::Bool(true));
                    assert!(!valid_label(params, &with_arg));
                }
            }
        }
    }

    #[test]
    fn settings_cannot_lower_a_stricter_menu_requirement() {
        let snapshot = MockEngine::load("settings_default")
            .unwrap()
            .scenario_start();
        let data = json!({
            "about":"A strict menu on an ordinary setting", "snapshot":snapshot,
            "queries":{"settings":{"rows":[{
                "key":"ui.mouse","value":false,"options":[],"scope":null,"disabled_reason":null
            }],"clis":[],"promote":[]}},
            "responses":[{"match":{"action":"settings_set"}, "response":{
                "request_id":"","status":"needs_confirm","challenge":{
                    "op":"settings_set","challenge_id":"change","human_only":false,
                    "op_label":{"key":"action.settings_set.label"},"expires_at":snapshot.at+60.0
                }
            }}]
        });
        let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
        link.connect().unwrap();
        let spec: ActionSpec = serde_json::from_value(json!({
            "action":"settings_set","label":{"key":"action.settings_set.label"},
            "key":"enter","human_only":true,"needs_confirm":true,"destructive":false
        }))
        .unwrap();
        let request = ActionRequest {
            request_id: "setting".into(),
            action: ActionKind::SettingsSet,
            item_id: None,
            target: None,
            params: ActionParams::SettingsSet {
                key: SettingKey::UiMouse,
                value: Scalar::Bool(true),
            },
            expect: Expect {
                snapshot_seq: Some(snapshot.seq),
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        };
        assert_eq!(
            link.act_from(&request, Some(&spec)),
            Err(LinkError::Protocol)
        );
        assert!(link.challenge().is_none());
    }
}
