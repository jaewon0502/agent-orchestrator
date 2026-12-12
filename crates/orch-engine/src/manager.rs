//! Synchronous P1a manager loop, from card intake to a durable main merge.

pub mod codec;
mod commit;
pub mod ports;
pub mod rules;

pub use commit::CommitError;
mod attempt;
mod engine;
mod holds;
mod judging;
pub use engine::{Engine, Error};
