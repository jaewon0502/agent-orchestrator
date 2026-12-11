//! Use the engine's current options and security grades (§23.3, §27.5).
use super::{EngineLink, LinkError, validate::Confirmation};
use orch_client::EngineClient;
use orch_contract::{ActionParams, ActionRequest, RunMode, Scalar, SettingKey, SettingsView};
use serde_json::json;

impl<C: EngineClient> EngineLink<C> {
    pub fn settings(&mut self) -> Result<SettingsView, LinkError> {
        let reply = self.query("settings", &json!({}))?;
        serde_json::from_value(reply).map_err(|_| {
            self.disconnect();
            LinkError::Protocol
        })
    }

    pub(super) fn setting_confirmation(
        &mut self,
        request: &ActionRequest,
        minimum: Confirmation,
    ) -> Result<Confirmation, LinkError> {
        let invalid = LinkError::InvalidAction;
        let ActionParams::SettingsSet { key, value } = &request.params else {
            return Err(invalid);
        };
        if request.item_id.is_some()
            || request.target.is_some()
            || request.expect.item_version.is_some()
            || request.expect.blueprint.is_some()
            || request.expect.merge_id.is_some()
        {
            return Err(invalid);
        }
        // SettingsSet carries no scope. Never pick the first of several matching rows.
        let view = self.settings()?;
        let mut rows = view.rows.iter().filter(|row| row.key == *key);
        let row = rows.next().ok_or(invalid)?;
        if rows.next().is_some() || row.disabled_reason.is_some() {
            return Err(invalid);
        }
        let mode = *key == SettingKey::RunMode;
        if mode && !matches!(value, Scalar::Str(v) if RunMode::ALL.iter().any(|m| m.as_str() == v))
        {
            return Err(invalid);
        }
        // For direct input there is no advertised grade. The engine classifies
        // the proposed value and may require a stronger challenge.
        let mut human = mode || matches!(minimum, Confirmation::Human);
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

    #[test]
    fn settings_cannot_lower_a_stricter_menu_requirement() {
        let snapshot = MockEngine::load("home_quota_levels")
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
