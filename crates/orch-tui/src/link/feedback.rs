//! Feedback receipts are signals, so the contract reducer does not keep them in Snapshot.
use super::{EngineLink, LinkError};
use orch_client::EngineClient;
use orch_contract::{
    ActionParams, ActionResponse, ActionStatus, MessageRef, TargetRef, UxEventBody,
    ids::{Kind, parse_id},
};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackState {
    Received,
    Applied,
    Archived,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FeedbackUpdate {
    pub goal_id: String,
    pub receipt_id: String,
    pub state: FeedbackState,
    pub affected_cards: Vec<String>,
    pub message: MessageRef,
}

// Keep recent status only. The user's submitted text never enters this cache.
const HISTORY: usize = 64;

#[derive(Clone, Default)]
pub(super) struct FeedbackLog(pub Arc<Vec<FeedbackUpdate>>);

impl FeedbackLog {
    fn record(&mut self, update: FeedbackUpdate) {
        let entries = Arc::make_mut(&mut self.0);
        if let Some(index) = entries
            .iter()
            .position(|e| e.goal_id == update.goal_id && e.receipt_id == update.receipt_id)
        {
            // A repeated acknowledgement cannot undo a terminal event.
            if entries[index].state != FeedbackState::Received {
                return;
            }
            entries.remove(index);
        } else if entries.len() == HISTORY {
            entries.remove(0);
        }
        entries.push(update);
    }

    pub(super) fn acknowledge(&mut self, goal_id: &str, reply: &ActionResponse) -> bool {
        match reply.status {
            ActionStatus::Done | ActionStatus::Accepted => {
                let Some(receipt) = &reply.receipt else {
                    return false;
                };
                if parse_id(&receipt.receipt_id, Some(Kind::Feedback)).is_err() {
                    return false;
                }
                self.record(FeedbackUpdate {
                    goal_id: goal_id.into(),
                    receipt_id: receipt.receipt_id.clone(),
                    state: FeedbackState::Received,
                    affected_cards: vec![],
                    message: receipt.message.clone(),
                });
                true
            }
            ActionStatus::Rejected | ActionStatus::Stale => true,
            _ => false,
        }
    }

    pub(super) fn observe(&mut self, event: &UxEventBody) {
        let UxEventBody::Receipt {
            goal_id,
            receipt_id,
            state,
            affected_cards,
            message,
        } = event
        else {
            return;
        };
        // Other kinds of receipt share the stream. Card rows may already be gone.
        if parse_id(receipt_id, Some(Kind::Feedback)).is_err()
            || parse_id(goal_id, Some(Kind::Goal)).is_err()
            || affected_cards
                .iter()
                .any(|id| parse_id(id, Some(Kind::Card)).is_err())
        {
            return;
        }
        let state = match state.as_str() {
            "received" => FeedbackState::Received,
            "applied" => FeedbackState::Applied,
            "archived" => FeedbackState::Archived,
            _ => return,
        };
        self.record(FeedbackUpdate {
            goal_id: goal_id.clone(),
            receipt_id: receipt_id.clone(),
            state,
            affected_cards: affected_cards.clone(),
            message: message.clone(),
        });
    }
}

impl<C: EngineClient> EngineLink<C> {
    /// Recent feedback on this connection, most recently updated last.
    pub fn feedback(&self) -> &[FeedbackUpdate] {
        &self.feedback.0
    }

    /// Send the confirmed, secret-checked input unchanged. Acceptance is not application.
    pub fn submit_feedback(
        &mut self,
        request_id: String,
        goal_id: &str,
        text: &str,
    ) -> Result<ActionResponse, LinkError> {
        let params = ActionParams::FeedbackSubmit {
            goal_id: goal_id.into(),
            text: text.into(),
        };
        self.act_on(
            request_id,
            TargetRef::new(Kind::Goal, goal_id).map_err(|_| LinkError::InvalidAction)?,
            params,
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::MessageKey;

    fn receipt(n: usize, state: &str, card: &str) -> UxEventBody {
        UxEventBody::Receipt {
            receipt_id: format!("F{n}"),
            goal_id: "G1".into(),
            state: state.into(),
            affected_cards: vec![card.into()],
            message: MessageRef {
                key: MessageKey::ActionFeedbackSubmitLabel,
                args: Default::default(),
                text_args: Default::default(),
            },
        }
    }

    #[test]
    fn invalid_signals_and_delayed_acknowledgements_do_not_replace_a_result() {
        let mut log = FeedbackLog::default();
        log.observe(&receipt(1, "applied", "C00003"));
        let published = log.clone();
        for event in [
            receipt(1, "received", "C00003"),
            receipt(1, "archived", "C00004"),
            receipt(2, "other", "C00003"),
            receipt(3, "applied", "G3"),
        ] {
            log.observe(&event);
        }
        assert_eq!(log.0.len(), 1);
        assert_eq!(log.0[0].state, FeedbackState::Applied);
        assert_eq!(log.0, published.0);
        for n in 2..=HISTORY + 1 {
            log.observe(&receipt(n, "received", "C00003"));
        }
        assert_eq!(log.0.len(), HISTORY);
        assert_eq!(log.0[0].receipt_id, "F2");
        assert_eq!(published.0.len(), 1);
    }
}
