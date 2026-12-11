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
        let mut human = mode;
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
