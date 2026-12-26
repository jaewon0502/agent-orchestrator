//! What the line of a new goal can be completed to (DESIGN.md §26.8, U28, U29).
//!
//! The engine answers by rule from the present state. It is asked beside the typing, one text at
//! a time, and an answer about a text that has changed since is never shown.
use super::{Link, LinkError, Operate, Purpose, T};
use crate::{
    interaction::completion_query,
    link::Completions,
    maedeup::{mapping::notice, theme::*},
};
use orch_contract::{AutocompleteCandidate, Locale};
use ratatui::{crossterm::event::KeyCode, text::Line};
use std::sync::mpsc::{Receiver, TryRecvError};

#[derive(Default)]
pub(super) struct Suggest {
    /// The text that the engine was asked about last.
    asked: String,
    reply: Option<Receiver<Result<Completions, LinkError>>>,
    list: Option<Completions>,
    /// The one of the list that Tab writes out.
    chosen: usize,
}

impl Operate {
    /// The text that can be completed: one line without a paste, with the cursor at its end.
    fn unfinished(&self) -> Option<String> {
        let compose = self.compose.as_ref()?;
        // A letter that can still be a key of the home becomes it when it is left alone.
        let waits = compose.choosing || compose.line.may_be_key();
        if waits || self.sent.is_some() || self.dialog.is_some() {
            return None;
        }
        let draft = self.draft.borrow();
        let editor = &draft
            .as_ref()
            .filter(|d| d.purpose == Purpose::Goal)?
            .editor;
        let text = editor.text();
        let ends = editor.cursor() == text.len() && editor.chips().is_empty();
        completion_query(text).filter(|_| ends && !text.is_empty())
    }

    pub(super) fn follow_suggestions(&mut self) {
        let text = self.unfinished();
        let Some(compose) = &mut self.compose else {
            return;
        };
        let suggest = &mut compose.suggest;
        let Link::Live(watch) = &self.link else {
            // The next connection is asked again.
            *suggest = Suggest::default();
            return;
        };
        if let Some(reply) = &suggest.reply {
            let answer = reply.try_recv();
            if matches!(answer, Err(TryRecvError::Empty)) {
                return;
            }
            suggest.reply = None;
            suggest.list = answer.ok().and_then(Result::ok);
            suggest.chosen = 0;
        }
        if let Some(text) = text.filter(|text| *text != suggest.asked) {
            suggest.reply = watch.autocomplete(&text).ok();
            suggest.asked = text;
        }
    }

    /// The suggestions for the text as it is now, the chosen one and what it adds to the text.
    fn suggestions(&self) -> Option<(&[AutocompleteCandidate], usize, &str)> {
        let text = self.unfinished()?;
        let suggest = &self.compose.as_ref()?.suggest;
        let list = self.frame.as_ref()?.input().current(&suggest.list)?;
        let rest = list.suffix(&text, suggest.chosen)?;
        Some((list.matching(&text), suggest.chosen, rest))
    }

    /// The end of the chosen suggestion, for the place after the cursor.
    pub(super) fn ghost(&self) -> Option<String> {
        self.suggestions().map(|(.., rest)| rest.to_owned())
    }

    /// Tab or Right writes out the chosen suggestion, and the arrows choose another one. Without
    /// a suggestion the key keeps its other meaning.
    pub(super) fn take_suggestion(&mut self, code: KeyCode) -> bool {
        let Some((all, chosen, rest)) = self.suggestions() else {
            return false;
        };
        let (count, rest) = (all.len(), rest.to_owned());
        let next = match code {
            KeyCode::Tab | KeyCode::Right => {
                if let Some(draft) = self.draft.get_mut() {
                    draft.editor.insert(&rest);
                }
                return true;
            }
            KeyCode::Down => (chosen + 1) % count,
            KeyCode::Up => (chosen + count - 1) % count,
            _ => return false,
        };
        if let Some(compose) = &mut self.compose {
            compose.suggest.chosen = next;
        }
        true
    }

    /// The list, with the keys that act on it. It begins at the chosen one, which a narrow
    /// window would cut off otherwise. In a single row of `room` columns the keys that choose
    /// give way to it as well.
    pub(super) fn suggestion_line(&self, l: Locale, room: Option<u16>) -> Option<Line<'static>> {
        let (all, chosen, _) = self.suggestions()?;
        let fits = |keys: T| {
            let first = format!("{}  ▸ {}", keys.text(l), all[chosen].text);
            room.is_none_or(|room| Line::from(first).width() <= usize::from(room))
        };
        let keys = if all.len() > 1 && fits(T::SuggestPick) {
            T::SuggestPick
        } else {
            T::SuggestFill
        };
        let mut line = Line::from(span(keys.text(l), GOLD));
        let from_chosen = all[chosen..].iter().chain(&all[..chosen]);
        for (n, one) in from_chosen.enumerate() {
            let (mark, color) = if n == 0 { ("▸", WHITE) } else { (" ", TEXT) };
            line.push_span(span(format!("  {mark} {}", one.text), color));
            line.push_span(span(format!(" ({})", notice(l, &one.label)), MUTED));
        }
        Some(line)
    }
}
