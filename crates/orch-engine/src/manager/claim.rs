//! Immutable inputs shared by the manager and a worker thread. No database
//! connection, live scheduler or adapter crosses this boundary.

use std::sync::Arc;

use serde_json::Value;

use super::ports::Work;
use crate::gitops::Canonical;
use crate::model::{Card, DoneCriterion};
use crate::router::Offering;

/// A committed attempt. The supervisor keeps its own reference until it
/// applies the result, including when the worker thread could not start.
pub struct Claim {
    pub(super) git: Arc<Canonical>,
    pub(super) inputs: Box<Inputs>,
}

impl Claim {
    /// Borrow the same snapshot and route the manager used for admission.
    #[must_use]
    pub fn work(&self) -> Work<'_> {
        self.inputs.work(&self.git)
    }
}

/// The synchronous engine borrows a repository. The resident manager owns
/// an Arc to it. Both use the same attempt inputs and worker view.
pub(super) struct Inputs {
    pub cards: Arc<[Card]>,
    pub index: usize,
    pub goal_prompt: String,
    pub full_test: Option<DoneCriterion>,
    pub handoff: Option<Value>,
    pub e2e_after_build: bool,
    pub attempt_id: String,
    pub started_at: f64,
    pub offering: Offering,
    pub effort: Option<String>,
    pub base_sha: String,
    pub start_tree: String,
    pub seed_tree: Option<String>,
}

impl Inputs {
    pub(super) fn work<'a>(&'a self, git: &'a Canonical) -> Work<'a> {
        Work {
            git,
            card: &self.cards[self.index],
            cards: &self.cards,
            goal_prompt: &self.goal_prompt,
            full_test: self.full_test.as_ref(),
            handoff: self.handoff.as_ref(),
            e2e_after_build: self.e2e_after_build,
            attempt_id: &self.attempt_id,
            offering: &self.offering,
            effort: self.effort.as_deref(),
            base_sha: &self.base_sha,
            start_tree: &self.start_tree,
            seed_tree: self.seed_tree.as_deref(),
        }
    }
}
