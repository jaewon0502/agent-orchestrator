//! The cards of a plan, or one held card, in the person's own editor (DESIGN.md §25.4, §25.5).
//! The engine gives them out with a hash and takes them back with it, so that nobody writes over
//! cards that changed meanwhile.
use super::{Link, Operate, P, Phase, T, running};
use crate::link::LinkError;
use orch_contract::CardSpecView;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io, mem,
    sync::mpsc::{Receiver, TryRecvError},
    time::Instant,
};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum About {
    /// Every card of this goal's plan.
    Plan(String),
    Held(String),
}

struct Text {
    hash: String,
    text: String,
    /// The person changed it.
    written: bool,
    /// What the person wrote on cards that changed meanwhile.
    earlier: Vec<String>,
}

#[derive(Default)]
pub(super) struct Cards {
    asked: Option<(About, Receiver<Result<Value, LinkError>>)>,
    /// As the person left them, until the engine takes them.
    texts: HashMap<About, Text>,
    /// The ones that were opened last.
    at: Option<About>,
    /// The editor is still to open them.
    due: bool,
    /// The editor has them.
    away: bool,
    /// They are on their way to the engine.
    pub sent: bool,
}

impl Cards {
    /// Whether something that the person wrote is only here.
    pub fn keeps(&self, about: &About) -> bool {
        let text = self.texts.get(about);
        text.is_some_and(|t| t.written || !t.earlier.is_empty())
    }

    /// The last request has its answer, which is no question back to the person.
    pub fn answered(&mut self, taken: bool) {
        if mem::take(&mut self.sent)
            && taken
            && let Some(about) = &self.at
        {
            self.texts.remove(about);
        }
    }

    fn open(&mut self, about: About, spec: CardSpecView) {
        let old = self.texts.remove(&about);
        let text = match old {
            Some(old) if old.written && old.hash == spec.hash => old,
            old => {
                let mut earlier = Vec::new();
                if let Some(old) = old {
                    earlier = old.earlier;
                    earlier.extend(old.written.then_some(old.text));
                }
                Text {
                    hash: spec.hash,
                    text: spec.cards_json,
                    written: false,
                    earlier,
                }
            }
        };
        self.texts.insert(about.clone(), text);
        (self.at, self.due) = (Some(about), true);
    }

    /// The files for the editor. The first one is sent, and the rest are for reference.
    pub fn take(&mut self) -> Option<Vec<(String, String)>> {
        if !mem::take(&mut self.due) {
            return None;
        }
        let about = self.at.as_ref()?;
        let text = self.texts.get(about)?;
        let name = match about {
            About::Plan(_) => "cards",
            About::Held(card) => card,
        };
        self.away = true;
        let first = (format!("{name}.json"), text.text.clone());
        let earlier = text.earlier.iter().enumerate();
        let earlier = earlier.map(|(n, old)| (format!("my-{name}-{}.json", n + 1), old.clone()));
        Some([first].into_iter().chain(earlier).collect())
    }

    /// Whether the editor had these files.
    pub fn back(&mut self) -> bool {
        mem::take(&mut self.away)
    }
}

fn decode(reply: Value, about: &About) -> Option<CardSpecView> {
    let spec: CardSpecView = serde_json::from_value(reply).ok()?;
    match about {
        About::Plan(goal) => spec.goal_id == *goal && spec.card_id.is_none(),
        About::Held(card) => spec.card_id.as_ref() == Some(card),
    }
    .then_some(spec)
}

impl Operate {
    /// Whether the page is the one where these cards can be changed.
    fn shows_cards(&self, about: &About) -> bool {
        if !self.goal_page || !self.over.is_empty() {
            return false;
        }
        match about {
            About::Plan(goal) => self.session().is_some_and(|s| {
                s.goal_id == *goal
                    && match s.phase {
                        Phase::Launching => s.countdown_deadline.is_none(),
                        Phase::Planning => s.failure.is_some(),
                        _ => false,
                    }
            }),
            About::Held(card) => {
                let page = self.page().filter(|_| self.session().is_none());
                page.is_some_and(|(_, view)| running::held_card(&view) == Some(card))
            }
        }
    }

    /// Whether the person writes a line, answers a question or waits for another answer.
    fn does_other(&self) -> bool {
        self.busy()
            || self.asking()
            || self.dialog.is_some()
            || self.leaving.is_some()
            || self.palette.is_some()
            || self.draft.borrow().is_some()
    }

    /// Ask for the cards as text. The editor opens once they are there.
    pub(super) fn ask_cards(&mut self, about: About) {
        let Link::Live(watch) = &self.link else {
            return self.tell(self.away);
        };
        let args = match &about {
            About::Plan(goal) => json!({ "goal_id": goal }),
            About::Held(card) => json!({ "card_id": card }),
        };
        match watch.query("card_spec", args) {
            Ok(reply) => {
                self.cards.asked = Some((about, reply));
                self.tell(T::Loading);
            }
            Err(_) => self.tell(self.away),
        }
    }

    pub(super) fn receive_cards(&mut self) {
        let Some((_, reply)) = &self.cards.asked else {
            return;
        };
        let answer = match reply.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => None,
            Ok(answer) => answer.ok(),
        };
        // A key that was refused for another lookup is still to be told.
        let refused = self.refused;
        self.notice.take_if(|n| n.text == T::Loading && !refused);
        let Some((about, _)) = self.cards.asked.take() else {
            return;
        };
        // Whoever began something else meanwhile would type into an editor that came by itself.
        if !self.shows_cards(&about) || self.does_other() {
            return;
        }
        match answer.and_then(|reply| decode(reply, &about)) {
            Some(spec) => self.cards.open(about, spec),
            None => self.tell(T::CardsUnread),
        }
    }

    pub(super) fn cards_edited(&mut self, saved: io::Result<Option<Vec<String>>>, now: Instant) {
        let mut files = match saved {
            Ok(Some(files)) => files.into_iter(),
            Ok(None) => return self.tell(T::Cancelled),
            Err(_) => return self.tell(T::EditorFailed),
        };
        let Some(about) = self.cards.at.clone() else {
            return;
        };
        let (Some(new), Some(text)) = (files.next(), self.cards.texts.get_mut(&about)) else {
            return;
        };
        for (old, new) in text.earlier.iter_mut().zip(files) {
            // The person can go on writing in these too.
            *old = new;
        }
        if new.trim().is_empty() {
            // Nothing to go on with, so the next time starts from the engine's text.
            text.written = false;
            return self.tell(T::Empty);
        }
        if new != text.text {
            (text.text, text.written) = (new, true);
        } else if !text.written {
            return self.tell(T::NothingEdited);
        }
        let (json, base_hash) = (text.text.clone(), Some(text.hash.clone()));
        let shape = serde_json::from_str::<Value>(&json);
        let whole = shape.is_ok_and(|v| match about {
            About::Plan(_) => v.is_array(),
            About::Held(_) => v.is_object(),
        });
        if !whole {
            return self.tell(T::CardsNotJson);
        }
        // Looking takes in the newest frame, so the page is compared after it.
        let ready = self.ready(now);
        if self.frame.is_some() && !self.shows_cards(&about) {
            return self.tell(T::CardsLeft);
        }
        if !ready {
            return;
        }
        match about {
            About::Plan(_) => {
                let cards_json = json;
                let params = P::LaunchReplaceCards {
                    cards_json,
                    base_hash,
                };
                self.send(params, None, false, now);
            }
            About::Held(_) => {
                let page = self.page();
                let request =
                    page.and_then(|(_, view)| running::replace_card(&view, json, base_hash));
                if let Some(request) = request {
                    self.submit_request(request, false, now);
                }
            }
        }
        self.cards.sent = self.sent.is_some();
    }
}
