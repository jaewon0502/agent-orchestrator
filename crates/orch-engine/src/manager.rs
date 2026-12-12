//! Manager rules and stored-row conversions for the P1a flow.

pub mod codec;
mod commit;
pub mod ports;
pub mod rules;

pub use commit::CommitError;
