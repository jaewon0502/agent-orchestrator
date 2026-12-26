//! Phase 0 backend (DESIGN.md §25.1-§25.3): folder classification before starting a goal,
//! repo profiling, and pre-execution setup helpers.

pub mod blueprint;
pub mod detect;
pub(crate) mod drive;
pub mod folder;
pub(crate) mod gate;
pub(crate) mod git;
pub(crate) mod plan_cards;
pub mod proof;
pub mod seed;
pub mod session;
