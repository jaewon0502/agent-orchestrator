//! Read historical proof from the engine without executing an artifact or its command (§25.6).
use super::{EngineLink, LinkError};
use orch_client::EngineClient;
use orch_contract::{
    DisplayText, Milestone, ProofBundle, ProofKind, TextOrigin,
    ids::{Kind, parse_canonical_id, parse_id},
};
use serde_json::json;
use std::collections::HashSet;

/// An explicit bundle, a goal with an optional milestone, or a card candidate (§27.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofTarget<'a> {
    Bundle(&'a str),
    Goal(&'a str, Option<Milestone>),
    Card(&'a str),
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.chars().any(char::is_control)
}

pub(super) fn valid_bundle(bundle: &ProofBundle) -> bool {
    let mut seen = HashSet::new();
    valid_id(&bundle.bundle_id)
        && parse_id(&bundle.goal_id, Some(Kind::Goal)).is_ok()
        && bundle
            .card_id
            .as_ref()
            .is_none_or(|id| parse_id(id, Some(Kind::Card)).is_ok())
        && valid_id(&bundle.sha)
        && bundle.artifacts.iter().all(|a| {
            valid_id(&a.artifact_id)
                && seen.insert(&a.artifact_id)
                && a.sha == bundle.sha
                && matches!(a.status.as_str(), "pass" | "fail" | "skipped")
                && a.excerpt.as_ref().is_none_or(|excerpt| {
                    excerpt.origin == TextOrigin::Worker
                        && excerpt.tainted
                        && excerpt.text.len() <= 4096
                })
        })
}

impl<C: EngineClient> EngineLink<C> {
    // A live failure names a goal milestone, never a card candidate. A historical
    // bundle with no matching decision still needs only its own query target.
    fn matches_failure(&self, bundle: &ProofBundle) -> bool {
        let Some(snapshot) = self.snapshot() else {
            return false;
        };
        snapshot.todo.decide_now.iter().all(|row| {
            let Some(reference) = &row.proof else {
                return true;
            };
            reference.bundle_id != bundle.bundle_id
                || self.failed_proof_id(row) != Some(bundle.bundle_id.as_str())
                || (bundle.card_id.is_none()
                    && reference.milestone == bundle.milestone
                    && row.target.as_ref().is_some_and(|t| t.id == bundle.goal_id))
        })
    }

    pub fn proof(&mut self, target: ProofTarget<'_>) -> Result<ProofBundle, LinkError> {
        let args = match target {
            ProofTarget::Bundle(id) if valid_id(id) => json!({"bundle_id":id}),
            // Replies echo the canonical spelling. Reject aliases before the query so a
            // matching reply cannot look like a result for a different target.
            ProofTarget::Goal(id, milestone)
                if parse_canonical_id(id, Some(Kind::Goal)).is_ok() =>
            {
                let mut args = json!({"goal_id":id});
                if let Some(m) = milestone {
                    args["milestone"] = json!(m);
                }
                args
            }
            ProofTarget::Card(id) if parse_canonical_id(id, Some(Kind::Card)).is_ok() => {
                json!({"card_id":id})
            }
            _ => return Err(LinkError::InvalidAction),
        };
        let reply = self.query("proof", &args)?;
        if let Ok(bundle) = serde_json::from_value::<ProofBundle>(reply)
            && valid_bundle(&bundle)
            && self.matches_failure(&bundle)
            && match target {
                ProofTarget::Bundle(id) => bundle.bundle_id == id,
                ProofTarget::Goal(id, milestone) => {
                    bundle.card_id.is_none()
                        && bundle.goal_id == id
                        && milestone.is_none_or(|m| bundle.milestone == m)
                }
                ProofTarget::Card(id) => bundle.card_id.as_deref() == Some(id),
            }
        {
            return Ok(bundle);
        }
        self.disconnect();
        Err(LinkError::Protocol)
    }

    /// A screenshot is never a text query. The file name and excerpt are display data only.
    pub fn proof_text(
        &mut self,
        bundle: &ProofBundle,
        artifact_id: &str,
    ) -> Result<DisplayText, LinkError> {
        let kind = selected_artifact(bundle, artifact_id)
            .ok_or(LinkError::InvalidAction)?
            .kind;
        if !matches!(
            kind,
            ProofKind::StateChart
                | ProofKind::CliTranscript
                | ProofKind::HttpCheck
                | ProofKind::DomCheck
        ) {
            return Err(LinkError::InvalidAction);
        }
        let reply = self.query("proof_text", &json!({"artifact_id":artifact_id}))?;
        // The full text may be an engine-generated chart. Preserve DisplayText's taint
        // rules without applying the worker-only, 4 KiB excerpt rule to the full reply.
        serde_json::from_value(reply).map_err(|_| {
            self.disconnect();
            LinkError::Protocol
        })
    }
}

pub(super) fn selected_artifact<'a>(
    bundle: &'a ProofBundle,
    id: &str,
) -> Option<&'a orch_contract::ProofArtifact> {
    if !valid_bundle(bundle) {
        return None;
    }
    bundle.artifacts.iter().find(|a| a.artifact_id == id)
}
