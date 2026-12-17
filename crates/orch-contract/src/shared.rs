//! The enums the v4 reference shares between engine and screens, defined once here
//! (DESIGN.md §27.1): `CardState`, `CardKind`, `HoldKind`, `VerdictValue`, `Diversity`,
//! `Outcome` and `events.Level` (`ids.Kind` is [`crate::ids::Kind`]). Values are the strings of
//! `model.py`, `types.py` and `events.py`, plus the v5 values `CardState::WaitingEnv`,
//! `HoldKind::HumanUndo`, `HoldKind::OneWay` (§32.1) and `Outcome::NegativeResult` (§27.14).
//! Every contract enum is `#[non_exhaustive]`: adding a member is additive.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CardKind {
    Build,
    /// Writes acceptance tests for a build card (§3.1).
    Test,
    /// The only kind allowed to change protected repository files (§9.3).
    Plan,
    /// Setup that must already pass on the base SHA (§3.1).
    Chore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CardState {
    Waiting,
    Ready,
    Running,
    Checking,
    RedCheck,
    Judging,
    Pinned,
    Queued,
    Merging,
    Merged,
    Held,
    Stopped,
    Cancelled,
    /// The attempt asked for a package; the card waits for the environment (§32.1).
    WaitingEnv,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HoldKind {
    CardProblem,
    /// Three counted failures in a row (§5).
    Strikes,
    /// The worker reported status blocked (§10, §11.1).
    Blocked,
    Infra,
    /// Held at intake for overlapping a held lineage (§3.1).
    Overlap,
    /// A person undid the card's merge; not a lineage failure (§32.1).
    HumanUndo,
    /// A person held a hard-to-undo change for review; not a strike (§32.1).
    OneWay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum VerdictValue {
    Pass,
    PassConditional,
    Fail,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Diversity {
    CrossVendor,
    SameVendorDiffModel,
    SameModelFresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Outcome {
    Succeeded,
    TaskFail,
    VerifierFail,
    VerifierError,
    QuotaExhausted,
    BillingBlocked,
    AuthInvalid,
    ModelUnavailable,
    HarnessDrift,
    Transient,
    TimeoutInfra,
    Superseded,
    CommanderCheckFail,
    ResourcePressure,
    ResourceLeak,
    PolicyBlock,
    /// A `hillclimb` experiment inside the seed noise band: recorded, not a failure (§30 X36).
    NegativeResult,
}

/// Event level (`events.Level`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Level {
    Info,
    Warn,
    High,
}
