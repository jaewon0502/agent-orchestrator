//! Codex CLI adapter: launching Codex, normalizing its output and managing ChatGPT login
//! homes. Depends on `orch-harness`, never on the engine or the store
//! (docs/RUST_ARCHITECTURE.md §5 rule 4).

mod launch;
mod output;
mod rollout;
mod run;
mod worker;

pub use launch::{LaunchSpec, LoginLease, Role};
pub use output::{Report, UntrustedText, Usage};
pub use rollout::Limit;
pub use run::{Cancel, PlanTurn, Stop, install_turn_supervisor};
pub use worker::CodexAdapter;

pub use run::LiveTurn;

/// No raw CLI diagnostics, model output, or local paths in error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    InvalidLaunch,
    InvalidHome,
    HomeBusy,
    LoginRequired,
    /// The CLI reported the requested model as not found (DESIGN.md §5 model_unavailable):
    /// the offering is blocked, the task is not charged.
    ModelUnavailable,
    Drift,
    MalformedOutput,
    OutputTooLarge,
    LimitReached,
    Transient,
    TaskFailed,
    Timeout,
    Io,
}

/// A refusal may carry quota observations needed for scheduling (§4.4).
/// A missing window has no implied reset time or remaining allowance.
#[derive(Debug)]
pub struct RunFailure {
    pub reason: Failure,
    /// A SIGKILL ended the CLI, and nothing it said explains its end. The task may not be
    /// at fault (DESIGN.md §5).
    pub killed: bool,
    /// The turn supervisor could not start the CLI: no login, quota or token was used.
    pub not_started: bool,
    /// Counts parsed from stdout's `turn.completed` before refusal, for accounting
    /// only. Never substitute rollout totals or infer that the answer was accepted.
    /// A mid-stream refusal can race with stdout. Only a completion already
    /// parsed when the refusal occurs counts, even if more output arrives
    /// during shutdown. Later protocol errors do not erase the first counts.
    pub usage: Option<Usage>,
    pub limits: Vec<Limit>,
    /// As on a successful report, a login probe alone does not attest the route.
    pub rollout_reports_chatgpt: bool,
}

impl From<Failure> for RunFailure {
    fn from(reason: Failure) -> Self {
        Self {
            reason,
            killed: false,
            not_started: false,
            usage: None,
            limits: Vec::new(),
            rollout_reports_chatgpt: false,
        }
    }
}
