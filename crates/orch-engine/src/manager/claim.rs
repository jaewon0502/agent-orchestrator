//! Immutable inputs shared by the manager and a worker thread. No database
//! connection, live scheduler or adapter crosses this boundary.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use orch_contract::{BasePolarity, MockBoundary};
use orch_store::{Connection, StoreError, read, routes, work, write};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::engine::Result;
use super::ports::Work;
use super::scope::Scope;
use super::{applied, rules, stall};
use crate::decisions::Decision;
use crate::gitops::Canonical;
use crate::model::{Card, CardState, DoneCriterion, kind_str};
use crate::router::{self, Offering};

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
    pub mocks: Vec<MockBoundary>,
    pub handoff: Option<Value>,
    pub skills: String,
    pub decisions: Vec<Decision>,
    pub review: Vec<Value>,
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
            mocks: &self.mocks,
            handoff: self.handoff.as_ref(),
            skills: &self.skills,
            decisions: &self.decisions,
            review: &self.review,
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

/// §4.4: the work that waited for a limit, or for the share kept of one, does not start all at
/// once when the limit resets. Each card gets a start of its own, kept as its back-off so that
/// a restart does not lose it.
pub(super) fn release(conn: &mut Connection, cards: &[Card], now: f64) -> Result<()> {
    let Some(reset) = routes::first_reset(conn, now)? else {
        return Ok(());
    };
    let stops = read::active_stops(conn)?;
    let before = applied::unavailable(conn, reset - 1.0)?;
    let after = applied::unavailable(conn, now)?;
    let mut waited = Vec::new();
    for card in cards {
        if card.state != CardState::Ready || !rules::deps_ready(card, cards) {
            continue;
        }
        let config = applied::routes(conn, kind_str(card.spec.kind))?;
        let pinned = pinned(conn, card)?.is_some();
        let retry = work::get_card_retry(conn, &card.id)?.unwrap_or_default();
        let routed = |off, at| -> Result<bool> {
            let mut workers = config.workers.clone();
            if !pinned {
                applied::keep_shares(
                    conn,
                    Some(&card.goal_id),
                    &mut workers,
                    &config.quota,
                    off,
                    at,
                )?;
            }
            let judged =
                stall::routed(conn, card, &workers, &config.verifiers, &retry, &stops, off)?;
            Ok(judged.possible())
        };
        if !routed(&before, reset - 1.0)? && routed(&after, now)? {
            waited.push((&card.id, retry));
        }
    }
    let starts = router::release_plan(waited.len(), now, |i| spread(waited[i].0, reset));
    write(conn, |tx| {
        for ((card, mut retry), at) in waited.into_iter().zip(starts) {
            retry.not_before = retry.not_before.max(at);
            work::save_card_retry(tx, card, &retry, now)?;
        }
        routes::forget_resets(tx, now)
    })?;
    Ok(())
}

/// Leave the workers that may start `card` now, best first ([`applied::keep_shares`]). One
/// that would spend bought credits is left out while another route takes the card (§12). A
/// card the person pinned goes where they sent it.
pub(super) fn choose_workers(
    conn: &Connection,
    card: &Card,
    config: &mut applied::Config,
    now: f64,
) -> Result<()> {
    if pinned(conn, card)?.is_some() {
        return Ok(());
    }
    let off = applied::unavailable(conn, now)?;
    applied::keep_shares(
        conn,
        Some(&card.goal_id),
        &mut config.workers,
        &config.quota,
        &off,
        now,
    )?;
    if off.credits.is_empty() {
        return Ok(());
    }
    let stops = read::active_stops(conn)?;
    let retry = work::get_card_retry(conn, &card.id)?.unwrap_or_default();
    let mut free = config.workers.clone();
    free.retain(|o| !off.on_credits(&o.limit_owner, &o.model));
    let judged = stall::routed(conn, card, &free, &config.verifiers, &retry, &stops, &off)?;
    if judged.possible() {
        config.workers = free;
    }
    Ok(())
}

/// The offering a person sent `card` to: it takes no other.
pub(super) fn pinned(
    conn: &Connection,
    card: &Card,
) -> std::result::Result<Option<String>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    Ok(orch_store::v4::get_card_v4_fields(conn, &card.id)?.and_then(|f| f.pinned_offering))
}

/// A wait of 0 to 120 s that differs from card to card and from reset to reset.
fn spread(card: &str, reset: f64) -> f64 {
    let hash = Sha256::digest(format!("{card} {reset}"));
    f64::from(u16::from_be_bytes([hash[0], hash[1]])) / f64::from(u16::MAX) * 120.0
}
