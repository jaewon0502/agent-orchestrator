//! Synchronous P1a manager loop, from card intake to a durable main merge.

mod attempt;
pub mod codec;
mod commit;
mod engine;
mod holds;
mod judging;
mod merging;
pub mod ports;
mod recovery;
pub mod rules;

pub use commit::CommitError;
pub use engine::{Engine, Error};
