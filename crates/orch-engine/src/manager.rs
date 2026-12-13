//! Synchronous P1a manager loop, from card intake to a durable main merge.

mod added;
mod applied;
mod attempt;
mod backpressure;
pub mod checker;
pub mod cli;
pub mod codec;
mod commit;
mod end_mark;
mod engine;
mod handoff;
mod holds;
mod judging;
mod kept;
mod line_checks;
mod merging;
mod nonexec;
pub mod pinned;
pub mod places;
pub mod ports;
mod prompt;
pub mod pytest_collect;
mod readiness;
mod recovery;
pub mod rules;
pub mod runtime;
pub mod sample;
mod seed;
mod setup;
pub mod setup_checks;
mod snapshot;
pub mod watch;
mod worker_failure;
pub mod worker_status;

pub use commit::CommitError;
pub use engine::{Engine, Error};
