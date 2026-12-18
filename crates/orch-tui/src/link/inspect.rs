//! Onboarding and runtime reports (§23.1, §26.12). The engine owns CLI discovery.
use super::{EngineLink, LinkError};
use orch_client::EngineClient;
use orch_contract::{
    ActionParams, ActionResponse, ActionResult, ActionStatus, CliDetect, DetectReport, MessageRef,
    OrchestrationView,
};
use serde_json::json;

pub(super) fn valid_harness(harness: &str) -> bool {
    !harness.trim().is_empty() && !harness.chars().any(char::is_control)
}

pub(super) fn valid_cli(cli: &CliDetect) -> bool {
    valid_harness(&cli.harness) && cli.model_tiers.is_none_or(|n| n >= 0)
}

// Onboarding messages have engine-provided scalar arguments only (§27.10).
fn valid_notice(message: &MessageRef) -> bool {
    message.text_args.is_empty()
        && message
            .args
            .keys()
            .map(String::as_str)
            .eq(message.key.args().iter().copied())
}

fn valid_detect_messages(report: &DetectReport) -> bool {
    report
        .terminal
        .select_bypass
        .as_str()
        .starts_with("onboard.select_bypass.")
        && report.proposal.warnings.iter().all(|warning| {
            warning.key.as_str().starts_with("onboard.warn.") && valid_notice(warning)
        })
        && report.blockers.iter().all(|blocker| {
            let code = Some(blocker.code.as_str());
            blocker.message.key.as_str().strip_prefix("onboard.check.") == code
                && blocker.fix.key.as_str().strip_prefix("onboard.fix.") == code
                && valid_notice(&blocker.message)
                && valid_notice(&blocker.fix)
                && blocker.message.args == blocker.fix.args
        })
}

impl<C: EngineClient> EngineLink<C> {
    pub fn detect(&mut self) -> Result<DetectReport, LinkError> {
        let reply = self.query("detect", &json!({}))?;
        if let Ok(report) = serde_json::from_value::<DetectReport>(reply)
            && report.clis.iter().all(valid_cli)
            && valid_detect_messages(&report)
            && report.folder.dirty_files.is_none_or(|n| n >= 0)
            && report.docker.memory_gib.is_none_or(|n| n >= 0.0)
            && (0..=100).contains(&report.proposal.human_reserve_pct)
        {
            return Ok(report);
        }
        self.disconnect();
        Err(LinkError::Protocol)
    }

    pub fn orchestration(&mut self) -> Result<OrchestrationView, LinkError> {
        let reply = self.query("orchestration", &json!({}))?;
        if let Ok(view) = serde_json::from_value::<OrchestrationView>(reply)
            && view.roles.iter().all(|role| role.running_attempts >= 0)
            && view.workers_by_model.iter().all(|model| model.running >= 0)
            && view.commander.actions_pending >= 0
            && (0.0..=1.0).contains(&view.verify_share.target)
            && view
                .verify_share
                .actual
                .is_none_or(|n| (0.0..=1.0).contains(&n))
        {
            return Ok(view);
        }
        self.disconnect();
        Err(LinkError::Protocol)
    }

    /// Ask for one explicit recheck. Reading the initial report never launches this action.
    pub fn recheck_cli(
        &mut self,
        request_id: String,
        harness: &str,
    ) -> Result<ActionResponse, LinkError> {
        self.snapshot_action(
            request_id,
            ActionParams::CliRecheck {
                harness: harness.into(),
            },
        )
    }
}

pub(super) fn valid_recheck(harness: &str, response: &ActionResponse) -> bool {
    match &response.result {
        Some(ActionResult::CliDetect { detect }) => {
            response.status == ActionStatus::Done
                && response.error.is_none()
                && detect.harness == harness
                && valid_cli(detect)
        }
        None => match response.status {
            ActionStatus::Rejected | ActionStatus::Stale => true,
            ActionStatus::Accepted => response.error.is_none(),
            _ => false,
        },
        _ => false,
    }
}
