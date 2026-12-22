//! Home focus and committed character routing, independent of the terminal backend (§26.8).
use crate::interaction::paste;
use crate::link::{Completions, EngineLink};
use orch_client::EngineClient;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Focus {
    #[default]
    Todo,
    Cards,
    LivePeek,
    Input,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    Insert(char),
    Shortcut(char),
    Focus(Focus),
    StopAll,
    Ignore,
}

#[derive(Default)]
pub struct HomeInput {
    focus: Focus,
    previous: Focus,
    alias_seen: bool,
    hint_pending: bool,
}

impl HomeInput {
    pub fn focus(&self) -> Focus {
        self.focus
    }

    /// Mouse clicks, the command palette and both Tab directions share the
    /// same return pane. Clicking the editor again must not overwrite it.
    pub fn focus_on(&mut self, next: Focus) {
        if next == Focus::Input && self.focus != next {
            self.previous = self.focus;
        }
        self.focus = next;
    }

    pub fn cycle(&mut self, reverse: bool) {
        use Focus::*;
        self.focus_on(match (self.focus, reverse) {
            (Todo, false) | (LivePeek, true) => Cards,
            (Cards, false) | (Input, true) => LivePeek,
            (LivePeek, false) | (Todo, true) => Input,
            (Input, false) | (Cards, true) => Todo,
        });
    }

    /// A terminal paste is a separate event and must never be replayed as keystrokes.
    pub fn character(&mut self, key: char) -> KeyAction {
        if !paste::printable(key) {
            return KeyAction::Ignore;
        }
        // §26.11 reserves a physical ! as an emergency stop in every pane.
        if key == '!' {
            return KeyAction::StopAll;
        }
        if self.focus == Focus::Input {
            return KeyAction::Insert(key);
        }
        let key = match dubeolsik(key) {
            Some(alias) => {
                if !self.alias_seen {
                    self.alias_seen = true;
                    self.hint_pending = true;
                }
                alias
            }
            None if key.is_ascii() => key,
            None => return KeyAction::Ignore,
        };
        if matches!(key, '/' | 'i') {
            self.focus_on(Focus::Input);
            KeyAction::Focus(self.focus)
        } else {
            KeyAction::Shortcut(key)
        }
    }

    pub fn take_alias_hint(&mut self) -> bool {
        std::mem::take(&mut self.hint_pending)
    }

    /// Return to the pane from which the input was entered.
    pub fn leave_input(&mut self) -> bool {
        if self.focus != Focus::Input {
            return false;
        }
        self.focus = self.previous;
        true
    }

    /// The caller passes a selection only while suggestions are visible.
    /// A completion replaces the prefix and never submits the resulting text.
    pub fn tab<'a, C: EngineClient>(
        &mut self,
        link: &EngineLink<C>,
        prefix: &str,
        selection: Option<(&'a Completions, usize)>,
    ) -> Option<&'a str> {
        if let Some(text) = self.completion(link, prefix, selection) {
            return Some(text);
        }
        self.cycle(false);
        None
    }

    /// Right arrow uses the same choice as Tab, otherwise keeps normal cursor handling.
    pub fn completion<'a, C: EngineClient>(
        &self,
        link: &EngineLink<C>,
        prefix: &str,
        selection: Option<(&'a Completions, usize)>,
    ) -> Option<&'a str> {
        if self.focus != Focus::Input || !link.writable() {
            return None;
        }
        let (list, index) = selection?;
        link.candidates(list, prefix)
            .get(index)
            .map(|c| c.text.as_str())
    }
}

pub(crate) fn dubeolsik(key: char) -> Option<char> {
    "ㅂㅈㄷㄱㅅㅛㅕㅑㅐㅔㅁㄴㅇㄹㅎㅗㅓㅏㅣㅋㅌㅊㅍㅠㅜㅡ"
        .chars()
        .zip("qwertyuiopasdfghjklzxcvbnm".chars())
        .find_map(|(jamo, latin)| (jamo == key).then_some(latin))
}
