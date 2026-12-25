//! The commands of DESIGN.md §19.3 for scripts, tests and a terminal without the screen.

use crate::light::{Msg, Reply, line, locale};

/// The first words of the commands of §19.3 that a later version runs. Another form
/// of one is a mistake, never a goal: a sentence that starts with one goes in quotes.
pub(crate) const WORDS: [&str; 22] = [
    "approve",
    "artifact",
    "card",
    "decision",
    "events",
    "goal",
    "host",
    "inbox",
    "init",
    "log",
    "offering",
    "policy",
    "reject",
    "resolve-unknown",
    "say",
    "start",
    "tmux",
    "top",
    "undo",
    "unhold",
    "veto",
    "watch",
];

pub(crate) fn mistaken(word: &str) -> Reply {
    Reply::err(2, line(locale(), Msg::ScriptForm, &[("word", word)]))
}
