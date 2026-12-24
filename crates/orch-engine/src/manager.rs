//! Synchronous P1a manager loop, from card intake to a durable main merge.

mod added;
mod applied;
pub mod apply;
pub(crate) mod attempt;
mod backpressure;
mod baseline;
pub mod blind;
pub mod checker;
pub mod claim;
pub mod cli;
mod clis;
pub mod codec;
mod commit;
pub mod diff_view;
mod end_mark;
pub(crate) mod engine;
mod execution;
pub(crate) mod handoff;
mod holds;
pub mod install;
mod judging;
mod kept;
pub mod landing;
mod line_checks;
pub mod live;
pub mod local;
pub(crate) mod logins;
mod merging;
mod nonexec;
mod peaks;
pub mod pinned;
pub mod places;
pub mod planning;
pub mod ports;
pub(crate) mod previews;
mod prompt;
mod proofs;
pub mod pytest_collect;
mod python;
mod readiness;
mod recovery;
pub mod resident;
pub mod rules;
pub mod runtime;
pub mod sample;
mod scope;
mod seed;
pub mod settings;
mod setup;
pub mod setup_checks;
mod snapshot;
pub mod stall;
mod stopped;
pub mod turn;
pub mod undo;
pub mod watch;
mod worker_failure;
pub mod worker_status;

/// The key and the kind of the notice that a background job of unattended mode is gone.
pub(crate) const DAEMON_MISSING: &str = "daemon_missing";

pub(crate) use logins::SETUP_TOKEN;
pub(crate) use worker_failure::{LOGIN_REQUIRED, login_found};

pub use commit::CommitError;
pub use engine::{Engine, Error};
