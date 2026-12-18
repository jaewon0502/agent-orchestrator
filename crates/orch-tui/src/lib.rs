//! Ratatui screens, input and localized messages for orch (DESIGN.md §22.2, §23, §25–26).
//! The UI reads engine state through `orch-client` and `orch-contract`. Only tests may use
//! `orch-mock` (docs/RUST_ARCHITECTURE.md §5 rule 1).

pub mod i18n;
pub mod input;
pub mod interaction;
pub mod link;
pub mod maedeup;
pub mod state;
