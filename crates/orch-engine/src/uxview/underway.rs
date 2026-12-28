//! The work that goes on beside the manager's own thread and that no table names (DESIGN.md
//! §26.2, §26.13): the step of a goal before its launch, the turn of a card in review and the
//! proofs of a milestone. A restart ends all of it, so nothing is stored.

use std::cell::Cell;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use orch_contract::Milestone;

/// What a snapshot says of that work.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Underway {
    pub steps: Vec<StepRun>,
    /// The full test of a new main runs, which every card that may start waits for.
    pub full_test: bool,
    /// The card in review and what is done with it: one has its turn at a time.
    pub review: Option<(String, Review)>,
    pub proofs: Option<ProofRun>,
}

/// A call for the questions, the design or the plan of a goal, or its preparation.
#[derive(Clone, Debug, PartialEq)]
pub struct StepRun {
    pub goal_id: String,
    /// The stage its duration is recorded under.
    pub stage: &'static str,
    pub model: Option<String>,
    pub started_at: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Count {
    pub done: usize,
    pub total: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Review {
    /// Its checks.
    Check(Count),
    /// The driving proofs it names, after its checks.
    Prove(Count),
    Judge,
    /// Its checks once more, on the main it is merged into.
    Recheck,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProofRun {
    pub goal_id: String,
    pub milestone: Milestone,
    pub count: Count,
}

/// The one [`Underway`] of a manager, which the threads that work write to.
#[derive(Clone, Debug, Default)]
pub(crate) struct Shared(Arc<Mutex<Underway>>);

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Underway> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn now(&self) -> Underway {
        self.lock().clone()
    }

    pub(crate) fn set_steps(&self, steps: Vec<StepRun>) {
        self.lock().steps = steps;
    }

    pub(crate) fn set_full_test(&self, runs: bool) {
        self.lock().full_test = runs;
    }

    pub(crate) fn set_proofs(&self, proofs: Option<ProofRun>) {
        self.lock().proofs = proofs;
    }

    pub(crate) fn check(&self, card: &str, total: usize) -> Turn {
        self.turn(card, Review::Check(Count { done: 0, total }))
    }

    pub(crate) fn recheck(&self, card: &str) -> Turn {
        self.turn(card, Review::Recheck)
    }

    pub(crate) fn judge(&self, card: &str) -> Turn {
        self.turn(card, Review::Judge)
    }

    fn turn(&self, card: &str, review: Review) -> Turn {
        self.lock().review = Some((card.to_owned(), review));
        Turn {
            shared: self.clone(),
            card: card.to_owned(),
            review: Cell::new(review),
        }
    }
}

/// The turn of one card in review, until this drops.
pub(crate) struct Turn {
    shared: Shared,
    card: String,
    review: Cell<Review>,
}

impl Turn {
    fn at(&self, review: Review) {
        self.review.set(review);
        self.shared.lock().review = Some((self.card.clone(), review));
    }

    /// One more check passed.
    pub(crate) fn passed(&self) {
        if let Review::Check(Count { done, total }) = self.review.get() {
            let done = done + 1;
            self.at(Review::Check(Count { done, total }));
        }
    }

    /// `done` of the card's `total` proofs were run. In a recheck they are a part of it.
    pub(crate) fn proved(&self, done: usize, total: usize) {
        if self.review.get() != Review::Recheck {
            self.at(Review::Prove(Count { done, total }));
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.shared.lock().review = None;
    }
}
