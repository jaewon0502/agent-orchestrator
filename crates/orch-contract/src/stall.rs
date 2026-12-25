//! Why an unfinished card does not move (DESIGN.md §27.3 `StallReason`): the fixed list the
//! engine answers from, on `CardRow` for the screens and in `StatusJson` for scripts, so both
//! say the same.
//!
//! The list grows with the engine. A reader keeps a word it does not know instead of refusing the
//! whole snapshot, and the class still says whose matter it is.

use serde::de::{self, Deserializer};
use serde::ser::{Error as _, Serializer};
use serde::{Deserialize, Serialize};

/// A class or reason is one plain word: `StatusJson` has no free text (§31 I4), and a word of a
/// newer engine is no exception.
fn is_word(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The enum of a list of words that may grow: the known words, and `Other` for the rest.
macro_rules! open_list {
    ($(#[$meta:meta])* $name:ident { $($(#[$doc:meta])* $variant:ident = $word:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        pub enum $name {
            $($(#[$doc])* $variant,)+
            /// A word this version does not know. Never one of the known words.
            Other(String),
        }

        impl $name {
            /// Every word this version knows.
            pub const KNOWN: &'static [$name] = &[$($name::$variant),+];

            /// The JSON value.
            #[must_use]
            pub fn as_str(&self) -> &str {
                match self {
                    $($name::$variant => $word,)+
                    $name::Other(word) => word,
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let word = self.as_str();
                if !is_word(word) {
                    return Err(S::Error::custom(format_args!("{word:?} is not a word")));
                }
                s.serialize_str(word)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let word = String::deserialize(d)?;
                match word.as_str() {
                    $($word => Ok($name::$variant),)+
                    _ if is_word(&word) => Ok($name::Other(word)),
                    _ => Err(de::Error::custom(format_args!("{word:?} is not a word"))),
                }
            }
        }

        #[cfg(feature = "schema")]
        impl schemars::JsonSchema for $name {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                let known: Vec<&str> = Self::KNOWN.iter().map(Self::as_str).collect();
                schemars::json_schema!({
                    "description":
                        format!("Today one of: {}. A later version may add words.", known.join(", ")),
                    "type": "string",
                    "pattern": "^[a-z0-9_]{1,64}$",
                })
            }
        }
    };
}

open_list! {
    /// Whose matter it is that a card does not move.
    StallClass {
        /// The machine, the accounts and the tools.
        Environment = "environment",
        /// The work failed.
        Implementation = "implementation",
        /// What the card asks.
        Card = "card",
        /// It waits for other work.
        Order = "order",
        /// A person's own choice.
        Person = "person",
    }
}

open_list! {
    /// Why a card does not move. The `held_*` reasons are the kinds of its hold.
    StallCode {
        HeldStrikes = "held_strikes",
        HeldInfra = "held_infra",
        /// The queue paused itself when the screen that held its lease was lost (§26.6).
        LeaseLost = "lease_lost",
        /// Not tried again before `CardRow.retry_at`, which always stands beside it: the card backs
        /// off after a failure, or every judge left for it is set aside for a while.
        RetryAt = "retry_at",
        /// Every route it could use is off or out of quota.
        NoRoute = "no_route",
        /// It asked for a package and waits for the environment.
        WaitingEnv = "waiting_env",
        EnvironmentCheckFailed = "environment_check_failed",
        BaselineUnusable = "baseline_unusable",
        WorkerUnavailable = "worker_unavailable",
        /// Memory or disk does not allow one more worker (§7.4).
        Admission = "admission",
        /// Main cannot be updated, so nothing merges.
        MergeQueueStopped = "merge_queue_stopped",
        /// The canonical repository changed outside orch, so nothing merges until a person takes
        /// the new state (the stop with the scope `repo`).
        RepoChanged = "repo_changed",
        /// No second model can judge it, and the person has not accepted a single one
        /// (`GoalRow.single_judge`).
        NoCrossVerifier = "no_cross_verifier",
        HeldOverlap = "held_overlap",
        GoalNotActive = "goal_not_active",
        /// Waits for the card in `blocked_by` to merge.
        Dependency = "dependency",
        /// A test card that merges with its build, the card in `blocked_by`.
        AwaitsBuild = "awaits_build",
        /// Another card of its lineage is held.
        LineageHeld = "lineage_held",
        /// Waits for the card in `blocked_by`, of its lineage or of overlapping paths, to leave
        /// review.
        Behind = "behind",
        /// Too many changes wait to be merged.
        MergeQueueFull = "merge_queue_full",
        /// Merging waits for the checks of an undo a person asked for.
        UndoChecks = "undo_checks",
        HeldHumanUndo = "held_human_undo",
        HeldOneWay = "held_one_way",
        /// A full stop or a stop of this card.
        Stopped = "stopped",
        /// The person paused the queue.
        Paused = "paused",
        /// As many workers run as the person allowed (`memory.max_workers`, §27.10).
        WorkerLimit = "worker_limit",
        /// A person has to let its hard-to-undo change merge (`TodoKind::OneWayReview`).
        OneWayReview = "one_way_review",
        /// The person switched the Mac off for workers (`hosts.toml`).
        MacOff = "mac_off",
        HeldCardProblem = "held_card_problem",
        HeldBlocked = "held_blocked",
        /// Held because the card in `blocked_by`, which it waited for, was skipped.
        DependencySkipped = "dependency_skipped",
        /// A test card with no build left to merge with.
        NoBuild = "no_build",
        /// Its stored definition cannot be read.
        Unreadable = "unreadable",
    }
}

impl StallCode {
    /// The class the engine gives this reason; `None` for a word this version does not know. No
    /// wildcard arm: a new reason must choose its class here.
    #[must_use]
    pub const fn class(&self) -> Option<StallClass> {
        Some(match self {
            Self::HeldStrikes => StallClass::Implementation,
            Self::HeldInfra
            | Self::LeaseLost
            | Self::RetryAt
            | Self::NoRoute
            | Self::WaitingEnv
            | Self::EnvironmentCheckFailed
            | Self::BaselineUnusable
            | Self::WorkerUnavailable
            | Self::Admission
            | Self::MergeQueueStopped
            | Self::RepoChanged
            | Self::NoCrossVerifier => StallClass::Environment,
            Self::HeldOverlap
            | Self::GoalNotActive
            | Self::Dependency
            | Self::AwaitsBuild
            | Self::LineageHeld
            | Self::Behind
            | Self::MergeQueueFull
            | Self::UndoChecks => StallClass::Order,
            Self::HeldHumanUndo
            | Self::HeldOneWay
            | Self::Stopped
            | Self::Paused
            | Self::WorkerLimit
            | Self::OneWayReview
            | Self::MacOff => StallClass::Person,
            Self::HeldCardProblem
            | Self::HeldBlocked
            | Self::DependencySkipped
            | Self::NoBuild
            | Self::Unreadable => StallClass::Card,
            Self::Other(_) => return None,
        })
    }

    /// Whether the engine names another card with this reason (`StallReason.blocked_by`).
    #[must_use]
    pub const fn names_a_card(&self) -> bool {
        matches!(
            self,
            Self::Dependency | Self::AwaitsBuild | Self::Behind | Self::DependencySkipped
        )
    }
}

/// DESIGN.md §27.3 `StallReason`. The words are for a lookup, never for drawing: a screen shows
/// its own text for a known reason, and that of the class for one it does not know.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StallReason {
    pub class: StallClass,
    pub reason: StallCode,
    /// The card it waits for, when the reason is about another card.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub blocked_by: Option<String>,
}

/// DESIGN.md §27.4 `StalledCard`: `CardRow.stall` and `CardRow.retry_at` of one card, for
/// scripts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StalledCard {
    pub goal_id: String,
    pub card_id: String,
    pub stall: StallReason,
    #[serde(
        serialize_with = "crate::json::finite_opt",
        deserialize_with = "crate::json::nullable"
    )]
    pub retry_at: Option<f64>,
}
