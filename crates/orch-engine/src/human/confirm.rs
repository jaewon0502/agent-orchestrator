//! The confirm gate between a screen's request and the engine's run of it (DESIGN.md §27.5
//! 'confirm flow', §31 I2).
//!
//! A request whose row of the §27.5 table asks for a modal is not run: the engine answers
//! `needs_confirm` with a [`ConfirmChallenge`] and keeps the request. `confirm{challenge_id}`
//! then runs the kept request once, before `expires_at`, and its answer is the answer of that
//! run. The table is the contract's ([`ActionParams::confirm_need`]); the gate reads it with the
//! state the engine knows, so it never asks for less than a screen does.
//!
//! The gate also keeps the answers it gave by `request_id` for a while (§27.5 `ActionRequest`:
//! "the same id sent again gets the same answer"). A request sent again with the same id and
//! the same [`request_hash`] gets that answer back without running again; one with another
//! hash is `rejected` (`bad_request`).
//!
//! This is the reference's identity gate (`human/identity.py`) without its codes, tries and
//! terminal: the 2026-12-09 isolation decision keeps only the modal. The pending limit and the
//! lifetime are the reference's.

use std::collections::{BTreeMap, VecDeque};

use orch_contract::{
    ActionError, ActionParams, ActionRequest, ActionResponse, ActionStatus, ConfirmChallenge,
    ConfirmNeed, ConfirmState, MessageKey, MessageRef,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Seconds a challenge stays open (v4 `TTL_S`). At `expires_at` it is already late.
pub const TTL_S: f64 = 120.0;
/// Challenges open at once (v4 `MAX_PENDING`). A new one past this drops the oldest.
pub const MAX_PENDING: usize = 16;
/// Answers kept by `request_id`, the newest ones.
pub const ANSWERS_KEPT: usize = 256;
/// Challenge ids used, expired or dropped that the gate still tells from ids it never gave.
pub const SPENT_KEPT: usize = 256;

/// What the handler does with a request after the gate has seen it.
#[derive(Debug, PartialEq)]
pub enum Admit {
    /// Run this request, then pass its answer to [`ConfirmGate::finish`]. For a `confirm` it
    /// is the request the challenge kept, not the `confirm` itself.
    Run(Box<ActionRequest>),
    /// Send this answer as it is: one given before, a refusal or a new challenge. The gate has
    /// already kept it.
    Answer(Box<ActionResponse>),
}

/// What the engine knows when the gate looks at a request.
pub struct Known {
    pub state: ConfirmState,
    /// What the person decides about when the request does not name it, such as a repository
    /// that changed. A confirmation of anything else is stale.
    pub about: Option<Value>,
}

impl From<ConfirmState> for Known {
    fn from(state: ConfirmState) -> Self {
        Self { state, about: None }
    }
}

/// What a challenge shows, made only when one is needed.
pub struct Ask {
    /// Fresh for every challenge, never one given before.
    pub challenge_id: String,
    /// One line of what the request is about to do (§27.5 `op_label`).
    pub op_label: MessageRef,
}

struct Pending {
    request: ActionRequest,
    issued_need: ConfirmNeed,
    about: Option<Value>,
    issued_at: f64,
    order: u64,
    expires_at: f64,
}

struct Kept {
    request_id: String,
    hash: String,
    response: ActionResponse,
}

/// The open challenges and the answers kept by `request_id`. Time is the engine clock in epoch
/// seconds, the clock `expires_at` is written in.
#[derive(Default)]
pub struct ConfirmGate {
    pending: BTreeMap<String, Pending>,
    next_order: u64,
    spent: VecDeque<String>,
    answers: VecDeque<Kept>,
}

impl ConfirmGate {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Challenges open at `now`.
    #[must_use]
    pub fn open(&self, now: f64) -> usize {
        self.pending.values().filter(|p| now < p.expires_at).count()
    }

    /// The request that the challenge `challenge_id` asks about, while it is open.
    pub(super) fn asked(&self, challenge_id: &str) -> Option<ActionRequest> {
        self.pending.get(challenge_id).map(|p| p.request.clone())
    }

    /// Decide what happens to `req`.
    ///
    /// `state` computes what the engine currently knows of the stop, hold or setting touched by
    /// the action being evaluated: for an ordinary request it is called with `req`; for a live
    /// `confirm` it is called with the **stored original request** so the gate can re-check
    /// [`ActionParams::confirm_need`] against the latest state (§23.3, §27.5). If the original
    /// request now requires a stronger confirmation than the challenge carried, or is about
    /// something else ([`Known::about`]), the challenge is consumed and the gate answers
    /// [`ActionStatus::Stale`] so the caller restarts from the original request. `ask` is called
    /// only when a new challenge is needed.
    pub fn admit<K: Into<Known>>(
        &mut self,
        req: &ActionRequest,
        state: impl FnOnce(&ActionRequest) -> K,
        now: f64,
        ask: impl FnOnce() -> Ask,
    ) -> Admit {
        if let Some(answer) = self.answered(req) {
            return Admit::Answer(Box::new(answer));
        }
        let hash = request_hash(req);
        self.expire(now);
        if let ActionParams::Confirm { challenge_id } = &req.params {
            return match self.pending.remove(challenge_id) {
                Some(p) => {
                    self.spend(challenge_id.clone());
                    let now_known = state(&p.request).into();
                    let current_need = p.request.params.confirm_need(now_known.state);
                    if current_need > p.issued_need || now_known.about != p.about {
                        Admit::Answer(Box::new(self.keep(req, hash, stale(&req.request_id))))
                    } else {
                        Admit::Run(Box::new(p.request))
                    }
                }
                None => {
                    let (code, key) = if self.spent.contains(challenge_id) {
                        ("confirm_expired", MessageKey::ErrorConfirmExpired)
                    } else {
                        ("challenge_unknown", MessageKey::ErrorChallengeUnknown)
                    };
                    Admit::Answer(Box::new(self.keep(
                        req,
                        hash,
                        rejected(&req.request_id, code, key),
                    )))
                }
            };
        }
        let Known { state, about } = state(req).into();
        let issued_need = req.params.confirm_need(state);
        let human_only = match issued_need {
            ConfirmNeed::None => return Admit::Run(Box::new(req.clone())),
            ConfirmNeed::Enter => false,
            ConfirmNeed::HumanOnly => true,
        };
        while self.pending.len() >= MAX_PENDING {
            let Some(oldest) = self
                .pending
                .iter()
                .min_by(|a, b| {
                    a.1.issued_at
                        .total_cmp(&b.1.issued_at)
                        .then_with(|| a.1.order.cmp(&b.1.order))
                })
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            self.pending.remove(&oldest);
            self.spend(oldest);
        }
        let Ask {
            challenge_id,
            op_label,
        } = ask();
        let expires_at = now + TTL_S;
        let order = self.next_order;
        self.next_order = self.next_order.saturating_add(1);
        self.pending.insert(
            challenge_id.clone(),
            Pending {
                request: req.clone(),
                issued_need,
                about,
                issued_at: now,
                order,
                expires_at,
            },
        );
        let response = ActionResponse {
            request_id: req.request_id.clone(),
            status: ActionStatus::NeedsConfirm,
            receipt: None,
            error: None,
            challenge: Some(ConfirmChallenge {
                challenge_id,
                op: req.action,
                op_label,
                human_only,
                expires_at,
            }),
            effects: Vec::new(),
            result: None,
        };
        Admit::Answer(Box::new(self.keep(req, hash, response)))
    }

    /// The answer kept for `req.request_id`, if any: the same answer for the same request, and
    /// `rejected` (`bad_request`) for another request sent with that id. A caller asks this
    /// before anything the request would do.
    #[must_use]
    pub fn answered(&self, req: &ActionRequest) -> Option<ActionResponse> {
        let kept = self
            .answers
            .iter()
            .find(|k| k.request_id == req.request_id)?;
        Some(if kept.hash == request_hash(req) {
            kept.response.clone()
        } else {
            rejected(&req.request_id, "bad_request", MessageKey::ErrorBadRequest)
        })
    }

    /// The answer to `received` (the request the screen sent, a `confirm` included) after
    /// [`Admit::Run`] ran: `response` with the received `request_id`, kept for a request sent
    /// again with that id.
    pub fn finish(
        &mut self,
        received: &ActionRequest,
        mut response: ActionResponse,
    ) -> ActionResponse {
        response.request_id.clone_from(&received.request_id);
        self.keep(received, request_hash(received), response)
    }

    fn keep(
        &mut self,
        req: &ActionRequest,
        hash: String,
        response: ActionResponse,
    ) -> ActionResponse {
        if self.answers.len() >= ANSWERS_KEPT {
            self.answers.pop_front();
        }
        self.answers.push_back(Kept {
            request_id: req.request_id.clone(),
            hash,
            response: response.clone(),
        });
        response
    }

    fn expire(&mut self, now: f64) {
        let late: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| now >= p.expires_at)
            .map(|(id, _)| id.clone())
            .collect();
        for id in late {
            self.pending.remove(&id);
            self.spend(id);
        }
    }

    fn spend(&mut self, id: String) {
        if self.spent.len() >= SPENT_KEPT {
            self.spent.pop_front();
        }
        self.spent.push_back(id);
    }
}

fn rejected(request_id: &str, code: &str, key: MessageKey) -> ActionResponse {
    ActionResponse {
        request_id: request_id.to_owned(),
        status: ActionStatus::Rejected,
        receipt: None,
        error: Some(ActionError {
            code: code.into(),
            message: MessageRef {
                key,
                args: BTreeMap::new(),
                text_args: BTreeMap::new(),
            },
        }),
        challenge: None,
        effects: Vec::new(),
        result: None,
    }
}

fn stale(request_id: &str) -> ActionResponse {
    ActionResponse {
        request_id: request_id.to_owned(),
        status: ActionStatus::Stale,
        receipt: None,
        error: Some(ActionError {
            code: "conflict".into(),
            message: MessageRef {
                key: MessageKey::ErrorConflict,
                args: BTreeMap::new(),
                text_args: BTreeMap::new(),
            },
        }),
        challenge: None,
        effects: Vec::new(),
        result: None,
    }
}

/// What a challenge and a kept answer are bound to (DESIGN.md §27.5 confirm flow 1): the
/// sha256, in lowercase hex, of the request without its `request_id` as JSON with sorted keys,
/// no spaces and non-ASCII characters as they are. This is v4 `protocol.request_hash`'s rule on
/// the v5 request.
#[must_use]
pub fn request_hash(req: &ActionRequest) -> String {
    let mut value = serde_json::to_value(req).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        map.remove("request_id");
    }
    let mut text = String::new();
    canonical(&value, &mut text);
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `value` as JSON with each object's keys sorted, whatever order the map keeps them in.
fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}
