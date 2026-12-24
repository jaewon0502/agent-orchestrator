//! Read-only attempt timeline and engine-cleaned log pages (§26.3, §27.10).
use super::{EngineLink, LinkError};
use crate::state::StreamId;
use orch_client::EngineClient;
use orch_contract::{
    PeekView, RawLogPage, TextOrigin,
    ids::{Kind, parse_id},
};
use serde_json::json;
use std::time::{Duration, Instant};

const HISTORY: usize = 200;

/// One attempt on one subscription. Log text is display-only, never a file path.
#[derive(Clone)]
pub struct LivePeek {
    stream: StreamId,
    view: PeekView,
    last_query: Instant,
}

impl LivePeek {
    pub fn view(&self) -> &PeekView {
        &self.view
    }
}

impl<C: EngineClient> EngineLink<C> {
    fn check_attempt(&self, card: &str, attempt: &str) -> Result<(), LinkError> {
        let s = self.snapshot().ok_or(LinkError::Offline)?;
        if parse_id(card, Some(Kind::Card)).is_err()
            || parse_id(attempt, Some(Kind::Attempt)).is_err()
            || !s.cards.iter().any(|c| {
                c.card_id == card
                    && (c.attempt_id.as_deref() == Some(attempt)
                        || c.arena_peer.as_deref() == Some(attempt))
            })
        {
            return Err(LinkError::InvalidAction);
        }
        Ok(())
    }

    fn check_peek(&self, peek: &LivePeek) -> Result<(), LinkError> {
        let state = self.state.as_ref().ok_or(LinkError::Offline)?;
        if !state.on_stream(&peek.stream) {
            return Err(LinkError::InvalidAction);
        }
        self.check_attempt(&peek.view.card_id, &peek.view.attempt_id)
    }

    fn peek_batch(&mut self, card: &str, attempt: &str, since: i64) -> Result<PeekView, LinkError> {
        let args = json!({"attempt_id": attempt, "since_index": since});
        let reply = self.query("peek", &args)?;
        match serde_json::from_value::<PeekView>(reply) {
            Ok(mut batch)
                if batch.card_id == card
                    && batch.attempt_id == attempt
                    && batch.raw_pages >= 0
                    && batch.next_index >= since
                    // Match the display-only summary rules of the peek_testing scenario.
                    && batch.entries.iter().all(|e| {
                        (0..=batch.next_index).contains(&e.index)
                            && e.summary.tainted
                            && e.summary.origin != TextOrigin::Engine
                    })
                    && batch.entries.is_sorted_by(|a, b| a.index < b.index) =>
            {
                if batch.entries.len() > HISTORY {
                    batch.entries = batch.entries.split_off(batch.entries.len() - HISTORY);
                }
                Ok(batch)
            }
            _ => {
                self.disconnect();
                Err(LinkError::Protocol)
            }
        }
    }

    /// Use the current card's attempt or its other arena candidate.
    pub fn peek(&mut self, card: &str, attempt: &str, now: Instant) -> Result<LivePeek, LinkError> {
        self.check_attempt(card, attempt)?;
        Ok(LivePeek {
            stream: self.state.as_ref().ok_or(LinkError::Offline)?.stream_id(),
            view: self.peek_batch(card, attempt, 0)?,
            last_query: now,
        })
    }

    /// Called by the engine task with its monotonic clock. False means no query was due.
    pub fn poll_peek(&mut self, peek: &mut LivePeek, now: Instant) -> Result<bool, LinkError> {
        self.check_peek(peek)?;
        if now.saturating_duration_since(peek.last_query) < Duration::from_secs(1) {
            return Ok(false);
        }
        peek.last_query = now;
        let old = &mut peek.view;
        let mut batch = self.peek_batch(&old.card_id, &old.attempt_id, old.next_index)?;
        // The cursor can advance over gaps. Ignore earlier rows and a repeated boundary.
        batch.entries.retain(|e| {
            e.index >= old.next_index && old.entries.last().is_none_or(|last| e.index > last.index)
        });
        let excess = (old.entries.len() + batch.entries.len()).saturating_sub(HISTORY);
        old.entries.drain(..excess);
        old.entries.append(&mut batch.entries);
        old.next_index = batch.next_index;
        old.raw_pages = batch.raw_pages;
        old.model = batch.model;
        Ok(true)
    }

    pub fn raw_log(&mut self, peek: &LivePeek, page: i64) -> Result<RawLogPage, LinkError> {
        self.check_peek(peek)?;
        let view = &peek.view;
        if !(0..view.raw_pages).contains(&page) {
            return Err(LinkError::InvalidAction);
        }
        let args = json!({"attempt_id": view.attempt_id, "page": page});
        let reply = self.query("raw_log", &args)?;
        match serde_json::from_value::<RawLogPage>(reply) {
            Ok(log)
                if log.attempt_id == view.attempt_id
                    && log.page == page
                    && (0..log.pages).contains(&log.page)
                    // A cleaned log still contains worker output (§27.2).
                    && log.lines.iter().all(|line| line.origin == TextOrigin::Worker) =>
            {
                Ok(log)
            }
            _ => {
                self.disconnect();
                Err(LinkError::Protocol)
            }
        }
    }
}
