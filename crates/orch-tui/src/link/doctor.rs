//! Read the last report. Only the separate doctor command runs probes (§27.10).
use super::{EngineLink, LinkError};
use orch_client::EngineClient;
use orch_contract::{DOCTOR_CHECKS, DoctorReport, Scalar};
use serde_json::json;
use std::collections::BTreeSet;

impl<C: EngineClient> EngineLink<C> {
    /// A missing report is UnknownQuery and does not invalidate the live session.
    pub fn doctor(&mut self) -> Result<DoctorReport, LinkError> {
        let reply = self.query("doctor", &json!({}))?;
        match serde_json::from_value::<DoctorReport>(reply) {
            Ok(report) if valid_findings(&report) => Ok(report),
            _ => {
                self.disconnect();
                Err(LinkError::Protocol)
            }
        }
    }
}

// The report may predate the snapshot. Resolve each subject against its own CLI list.
fn valid_findings(report: &DoctorReport) -> bool {
    let mut previous = None;
    let mut seen = BTreeSet::new();
    for finding in &report.findings {
        let code = finding.code.as_str();
        let Some((index, check)) = DOCTOR_CHECKS
            .iter()
            .enumerate()
            .find(|(_, c)| c.code == code)
        else {
            return false;
        };
        let message = &finding.message;
        if finding.level != check.level
            || finding.fix.is_some() != check.has_fix
            || message.key.as_str().strip_prefix("onboard.check.") != Some(code)
            || !message.text_args.is_empty()
            || !message
                .args
                .keys()
                .map(String::as_str)
                .eq(message.key.args().iter().copied())
            || finding.fix.as_ref().is_some_and(|fix| {
                fix.key.as_str().strip_prefix("onboard.fix.") != Some(code)
                    || fix.args != message.args
                    || !fix.text_args.is_empty()
            })
        {
            return false;
        }
        let cli_index = match (&finding.subject, message.args.get("harness")) {
            (None, None) => None,
            (Some(id), Some(Scalar::Str(harness))) if id == harness => {
                let Some((i, cli)) = report
                    .clis
                    .iter()
                    .enumerate()
                    .find(|(_, cli)| &cli.harness == id)
                else {
                    return false;
                };
                if let Some(version) = message.args.get("version")
                    && !matches!(version, Scalar::Str(v) if cli.version.as_ref() == Some(v))
                {
                    return false;
                }
                Some(i)
            }
            _ => return false,
        };
        // Permissions are per account, even though those findings have no CLI subject.
        let account = match message.args.get("account") {
            Some(Scalar::Str(id)) if !id.trim().is_empty() => Some(id),
            Some(_) => return false,
            None => None,
        };
        // DOCTOR_CHECKS is in severity order, with each code's subjects in CLI order.
        let order = (index, cli_index);
        if previous.is_some_and(|last| last > order) || !seen.insert((order, account)) {
            return false;
        }
        previous = Some(order);
    }
    let has = |code: &str| report.findings.iter().any(|f| f.code == code);
    let docker_up = report.docker.installed && report.docker.running;
    report.git_ok != has("git_missing") && docker_up != has("docker_unavailable")
}
