//! Immutable inputs shared by the manager and a worker thread. No database
//! connection, live scheduler or adapter crosses this boundary.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use orch_contract::BasePolarity;
use serde_json::Value;

use super::ports::Work;
use super::scope::Scope;
use crate::gitops::Canonical;
use crate::model::{Card, DoneCriterion};
use crate::router::Offering;

/// A committed attempt. The supervisor keeps its own reference until it
/// applies the result, including when the worker thread could not start.
pub struct Claim {
    pub(super) git: Arc<Canonical>,
    pub(super) inputs: Box<Inputs>,
    pub(super) stop: AtomicU8,
    pub(super) scope: Mutex<Option<Scope>>,
}

/// Why the manager ended a running attempt (the reference's `stop_kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StopKind {
    /// A person stopped all work (§11.2).
    All = 1,
    /// Memory pressure shed the attempt (§17.5).
    Shed = 2,
    /// A person stopped its card, offering or vendor (§11.2). It ends as a full stop does.
    Scoped = 3,
}

impl Claim {
    /// Borrow the same snapshot and route the manager used for admission.
    #[must_use]
    pub fn work(&self) -> Work<'_> {
        Work {
            stop: Some(&self.stop),
            scope: Some(&self.scope),
            ..self.inputs.work(&self.git)
        }
    }

    /// Whether the manager ended this attempt: a full stop or memory shedding.
    #[must_use]
    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire) != 0
    }

    /// What the last snapshot broke, once.
    pub(super) fn take_scope(&self) -> Option<Scope> {
        self.scope
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    pub(super) fn stop_kind(&self) -> Option<StopKind> {
        match self.stop.load(Ordering::Acquire) {
            1 => Some(StopKind::All),
            2 => Some(StopKind::Shed),
            3 => Some(StopKind::Scoped),
            _ => None,
        }
    }

    /// Mark the attempt as stopped; the first reason stays. The pool ends the worker's
    /// process group, and the worker hands back its partial work as
    /// [`super::ports::WorkResult::Stopped`].
    pub(super) fn request_stop(&self, kind: StopKind) {
        let _ = self
            .stop
            .compare_exchange(0, kind as u8, Ordering::AcqRel, Ordering::Acquire);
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
    pub test_after_build: bool,
    pub on_base: BasePolarity,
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
            test_after_build: self.test_after_build,
            on_base: self.on_base,
            attempt_id: &self.attempt_id,
            offering: &self.offering,
            effort: self.effort.as_deref(),
            base_sha: &self.base_sha,
            start_tree: &self.start_tree,
            seed_tree: self.seed_tree.as_deref(),
            stop: None,
            scope: None,
        }
    }
}
