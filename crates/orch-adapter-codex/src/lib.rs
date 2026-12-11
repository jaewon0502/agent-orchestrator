//! Codex CLI adapter: launching Codex, normalizing its output and managing ChatGPT login
//! homes. Depends on `orch-harness`, never on the engine or the store
//! (docs/RUST_ARCHITECTURE.md §5 rule 4).

mod launch;
mod output;
mod rollout;
mod run;

pub use launch::{LaunchSpec, Role};
pub use output::{Report, Usage};
pub use rollout::Limit;

/// No raw CLI diagnostics, model output, or local paths in error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    InvalidLaunch,
    InvalidHome,
    HomeBusy,
    LoginRequired,
    Drift,
    MalformedOutput,
    OutputTooLarge,
    LimitReached,
    Transient,
    TaskFailed,
    Timeout,
    Io,
}
