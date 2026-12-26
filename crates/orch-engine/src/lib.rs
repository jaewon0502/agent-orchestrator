//! The manager program: card intake, routing, admission and measurement, watching,
//! deterministic checks, judging, merging (git), landing, the human socket server and the
//! platform boundary (daemon, notifications, secrets). Never depends on the TUI
//! (docs/RUST_ARCHITECTURE.md §5 rule 5).

pub mod acceptance;
pub mod activity;
pub mod admission;
pub mod cards;
pub mod casefold;
mod cause_ask;
mod clean;
pub mod control;
pub mod criteria;
pub mod decisions;
pub mod dependencies;
pub mod diff;
mod estimate;
pub mod events;
pub mod feedback;
pub mod gitops;
pub mod guardrails;
mod hex;
pub mod hold_actions;
pub mod human;
pub mod intake;
pub mod junit;
pub mod loopback;
pub mod manager;
pub mod mergeq;
pub mod model;
pub mod oneway;
mod pasted;
pub mod peercheck;
pub mod phase0;
pub mod platform;
pub mod playbooks;
pub mod policy;
pub mod problem_codes;
pub mod protected;
mod pyjson;
mod pystr;
pub mod quota;
pub mod redact;
pub mod router;
pub mod sizing;
pub mod skills;
pub mod stacks;
pub mod state;
#[cfg(test)]
mod test_program;
pub mod testfiles;
pub mod uxview;
