//! A person asks what holds a card (`hold_ask_ai`, DESIGN.md §25.5, §30 X16): one planning call
//! with an empty folder, so the model has the prompt and nothing else to go by. What it answers
//! is a guess for the person to read, with a hint they may send themselves. Nothing here or
//! elsewhere acts on it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

use orch_contract::{CauseAsk, CauseAskState, CauseExplain, MessageKey};
use orch_store::Connection;
use orch_store::read::{self, CardRow};

use super::super::engine::{Error, Result};
use super::{Context, PlanCall, PlanReply, Planner, Planning, call_began, draft, prompt, spent};
use crate::cause_ask;
use crate::control::message;
use crate::router::Offering;
use crate::uxview::diagnosis::model_info;

/// The question that runs now.
pub(super) struct Task {
    card_id: String,
    goal_id: String,
    asked_at: f64,
    offering: Offering,
    cancel: Arc<AtomicBool>,
    started: Instant,
    /// The newest event when the call started.
    since: i64,
    thread: JoinHandle<(Box<dyn Planner>, PlanReply)>,
}

impl Task {
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub(super) fn end(self) {
        self.cancel();
        let _ = self.thread.join();
    }
}

/// The card, while it is held.
fn held(conn: &Connection, card_id: &str) -> Result<Option<CardRow>> {
    Ok(read::get_card(conn, card_id)?.filter(|c| c.state == "held"))
}

fn unanswered(asked_at: f64, why: MessageKey) -> CauseAsk {
    CauseAsk {
        state: CauseAskState::Failed,
        asked_at,
        explain: None,
        failed: Some(message(why)),
    }
}

impl Planning {
    /// Ask the next open question when no other call runs. A pause does not keep it waiting: it
    /// starts no work, and a person asked for this one.
    pub(in crate::manager) fn ask_cause(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
    ) -> Result<bool> {
        let mut changed = false;
        for card_id in cause_ask::cards(conn)? {
            let Some(card) = held(conn, &card_id)? else {
                cause_ask::forget(conn, &card_id)?;
                changed = true;
                continue;
            };
            let open = cause_ask::load(conn, &card_id)?
                .filter(|ask| ask.state == CauseAskState::Asked && !self.busy());
            if let Some(ask) = open {
                changed |= self.start_cause(conn, cx, &card, ask.asked_at)?;
            }
        }
        Ok(changed)
    }

    fn start_cause(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        card: &CardRow,
        asked_at: f64,
    ) -> Result<bool> {
        // Without a planner this manager asks nobody anything.
        let route = match &self.planner {
            Some(_) => self.route(conn, cx.clock.now())?.ok(),
            None => None,
        };
        let Some(offering) = route else {
            let ask = unanswered(asked_at, MessageKey::CauseAskNoRoute);
            cause_ask::save(conn, &card.id, &ask, cx.clock.now())?;
            return Ok(true);
        };
        let handoff = read::kv_get(conn, &format!("card:{}:handoff", card.id))?;
        // The whole change of the last attempt that left one, from the commit it was made on.
        let change = read::list_attempts_for_card(conn, &card.id)?
            .into_iter()
            .rev()
            .find_map(|a| Some((a.base_sha, a.result_tree?)));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut call = PlanCall {
            git: Arc::clone(cx.git),
            tree: None,
            goal_id: card.goal_id.clone(),
            offering: offering.clone(),
            schema: draft::cause_schema(),
            prompt: String::new(),
            cancel: Arc::clone(&cancel),
        };
        let since = crate::control::newest_event(conn)?;
        let asked = card.clone();
        call_began(conn, &offering, cx.clock.now())?;
        let Some(mut planner) = self.planner.take() else {
            return Ok(false);
        };
        let thread = std::thread::Builder::new()
            .name("orch-cause".to_owned())
            .spawn(move || {
                let diff = change.and_then(|(base, tree)| {
                    let base = call.git.tree_of(&base).ok()?;
                    call.git.diff_text::<&str>(&base, &tree, &[]).ok()
                });
                call.prompt = prompt::cause(&asked, handoff.as_ref(), diff.as_deref());
                let reply = planner.plan(&call);
                (planner, reply)
            })
            .map_err(|_| Error::Invalid("cannot start the planning thread"))?;
        self.cause = Some(Task {
            card_id: card.id.clone(),
            goal_id: card.goal_id.clone(),
            asked_at,
            offering,
            cancel,
            started: Instant::now(),
            since,
            thread,
        });
        Ok(true)
    }

    /// Take the answer, if there is one. A question a stop interrupted stays open.
    pub(in crate::manager) fn collect_cause(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
    ) -> Result<bool> {
        let Some(task) = self.cause.take() else {
            return Ok(false);
        };
        let wanted = held(conn, &task.card_id)?.is_some()
            && cause_ask::load(conn, &task.card_id)?.is_some_and(|ask| {
                ask.state == CauseAskState::Asked && ask.asked_at == task.asked_at
            });
        if !task.thread.is_finished() {
            if !wanted {
                task.cancel();
            }
            self.cause = Some(task);
            return Ok(false);
        }
        let Ok((planner, reply)) = task.thread.join() else {
            return Err(Error::Invalid("the planning thread failed"));
        };
        self.planner = Some(planner);
        let now = cx.clock.now();
        let elapsed = task.started.elapsed().as_secs_f64();
        let usage = reply.usage.as_ref();
        spent(conn, &task.goal_id, &task.offering, usage, elapsed, now)?;
        if !wanted || task.cancel.load(Ordering::Relaxed) {
            return Ok(true);
        }
        if reply.answer.is_ok() {
            self.faltered.remove(&task.offering.limit_owner);
        }
        let ask = match reply.answer {
            Ok(answer) => match draft::cause(&answer) {
                Ok((summary, suggested_hint)) => CauseAsk {
                    state: CauseAskState::Answered,
                    asked_at: task.asked_at,
                    explain: Some(CauseExplain {
                        card_id: task.card_id.clone(),
                        model: model_info(&task.offering, reply.usage.and_then(|u| u.served_model)),
                        summary,
                        suggested_hint,
                    }),
                    failed: None,
                },
                Err(_) => unanswered(task.asked_at, MessageKey::CauseAskNoAnswer),
            },
            Err(_) if crate::control::full_stop_since(conn, task.since)? => return Ok(true),
            Err(failure) => {
                self.rest(conn, &task.offering, failure, now)?;
                unanswered(task.asked_at, MessageKey::CauseAskNoAnswer)
            }
        };
        cause_ask::save(conn, &task.card_id, &ask, now)?;
        Ok(true)
    }
}
