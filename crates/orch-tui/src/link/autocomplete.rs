//! Read suggestions for one prefix and one subscription (§26.8, §27.14).
use super::{EngineLink, LinkAccess, LinkError};
use crate::interaction::{completion_query, completion_suffix, editor::MAX_BYTES, paste};
use crate::state::{ScreenState, StreamId};
use orch_client::EngineClient;
use orch_contract::{ActionKind, AutocompleteCandidate, MessageKey};
use serde_json::json;
use std::sync::{Arc, Weak};
use unicode_normalization::UnicodeNormalization;

#[derive(Clone)]
pub struct Completions {
    stream: StreamId,
    grant: Weak<()>,
    prefix: Arc<str>,
    items: Arc<[AutocompleteCandidate]>,
}

impl Completions {
    pub(crate) fn on(&self, state: Option<&ScreenState>) -> bool {
        self.grant.strong_count() != 0
            && state.is_some_and(|s| s.on_stream(&self.stream) && s.current().is_some())
    }

    pub(crate) fn matching(&self, prefix: &str) -> &[AutocompleteCandidate] {
        if prefix == self.prefix.as_ref() || prefix.nfc().eq(self.prefix.chars()) {
            &self.items
        } else {
            &[]
        }
    }

    pub(crate) fn suffix(&self, prefix: &str, index: usize) -> Option<&str> {
        let item = self.matching(prefix).get(index)?;
        completion_suffix(&self.prefix, &item.text)
    }
}

/// Published with the current foreground snapshot. The renderer never owns
/// the engine connection and cannot mix results from different subscriptions.
#[derive(Clone, Default)]
pub struct InputFrame {
    stream: Option<StreamId>,
    grant: Weak<()>,
    writable: bool,
    choices: Option<Completions>,
}

impl InputFrame {
    pub(super) fn same_grant(&self, grant: &Weak<()>) -> bool {
        self.grant.ptr_eq(grant)
    }

    pub fn writable(&self) -> bool {
        self.writable && self.can_stop()
    }

    pub fn can_stop(&self) -> bool {
        self.grant.strong_count() != 0 && self.stream.as_ref().is_some_and(StreamId::is_live)
    }

    pub(crate) fn choices(&self) -> Option<&Completions> {
        self.choices.as_ref().filter(|_| self.writable())
    }

    /// `list` while what it offers can still go on the line of this drawing.
    pub(crate) fn current<'a>(&self, list: &'a Option<Completions>) -> Option<&'a Completions> {
        let mine = |list: &&Completions| self.writable() && self.same_grant(&list.grant);
        list.as_ref().filter(mine)
    }

    pub fn candidates(&self, prefix: &str) -> &[AutocompleteCandidate] {
        self.choices().map_or(&[], |list| list.matching(prefix))
    }

    /// The exact ghost text that Tab or Right would append. A normalized
    /// prefix's byte length is not necessarily a boundary in the original.
    pub fn suffix(&self, prefix: &str, index: usize) -> Option<&str> {
        self.choices()?.suffix(prefix, index)
    }
}

// The five autocomplete labels have no arguments (§27.12). A label from
// another action or a worker-supplied argument must never reach the menu.
fn offered(c: &AutocompleteCandidate, prefix: &str) -> bool {
    let key = match c.source.as_str() {
        "hold" => MessageKey::AutocompleteHold,
        "goal" => MessageKey::AutocompleteGoal,
        "todo" => MessageKey::AutocompleteTodo,
        "wordtable" => MessageKey::AutocompleteWordtable,
        "recent" => MessageKey::AutocompleteRecent,
        _ => return false,
    };
    c.label.key == key
        && c.label.args.is_empty()
        && c.label.text_args.is_empty()
        && c.text.len() <= MAX_BYTES
        && !c.text.trim().is_empty()
        && c.text.chars().all(paste::printable)
        && !paste::private_prefix(&c.text)
        && completion_suffix(prefix, &c.text).is_some()
}

impl<C: EngineClient> EngineLink<C> {
    pub(crate) fn input_state(&self) -> Option<&ScreenState> {
        self.state.as_ref()
    }

    /// Call on the engine task for each publication, including after reconnect.
    /// Drop cancelled request IDs before passing the latest reply here.
    pub fn input_frame(&self, latest: Option<&Completions>) -> InputFrame {
        let (access, grant) = self.access_grant();
        self.input_for(access, grant, latest)
    }

    pub(super) fn input_for(
        &self,
        access: LinkAccess,
        grant: Weak<()>,
        latest: Option<&Completions>,
    ) -> InputFrame {
        let writable = matches!(access, LinkAccess::Operate { .. });
        InputFrame {
            grant,
            writable,
            stream: self
                .input_state()
                .filter(|_| access.permits(ActionKind::Stop))
                .map(ScreenState::stream_id),
            choices: latest
                .filter(|list| writable && list.on(self.input_state()))
                .cloned(),
        }
    }

    /// Only the input prefix goes to the engine. Never parse a displayed sentence into a command.
    pub fn autocomplete(&mut self, prefix: &str) -> Result<Completions, LinkError> {
        let stream = self.state.as_ref().ok_or(LinkError::Offline)?.stream_id();
        let frame = self.input_frame(None);
        if !frame.writable() {
            return Err(LinkError::ReadOnly);
        }
        let prefix = completion_query(prefix).ok_or(LinkError::InvalidAction)?;
        let reply = self.query("autocomplete", &json!({"prefix":prefix}))?;
        if !frame.writable() {
            return Err(LinkError::ReadOnly);
        }
        let Ok(mut items) = serde_json::from_value::<Vec<AutocompleteCandidate>>(reply) else {
            self.disconnect();
            return Err(LinkError::Protocol);
        };
        items.retain(|c| offered(c, &prefix));
        Ok(Completions {
            stream,
            grant: frame.grant,
            prefix: prefix.into(),
            items: items.into(),
        })
    }

    /// An answer from before a reconnect or a subsequent edit cannot fill the input.
    pub fn candidates<'a>(
        &self,
        list: &'a Completions,
        prefix: &str,
    ) -> &'a [AutocompleteCandidate] {
        if self.writable() && list.on(self.input_state()) {
            list.matching(prefix)
        } else {
            &[]
        }
    }
}
