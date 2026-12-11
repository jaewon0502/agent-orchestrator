//! The contract between the screens and the engine (DESIGN.md §27): the types both sides
//! exchange (`Snapshot`, `UxEvent`, `ActionRequest`, `TodoKind`, `DisplayText`, ...), the pure
//! reducer `reduce`, the pure helper `derive_limit_row` and the shape and JSON Schema of
//! `orch status --json`.
//!
//! Contract lane: changes only on a `c/` branch, each with a note under `changes/`. Depends on
//! no other orch crate; external crates are serde and serde_json only (schemars behind the
//! `schema` feature, which only xtask turns on). docs/RUST_ARCHITECTURE.md §5 rule 2.
//!
//! JSON follows §27.1: field name = key, enums are their values, `None` is `null`. Decoding
//! refuses unknown keys, missing required keys, `NaN` and `Infinity`, a struct field given
//! twice and a map key given twice; encoding refuses a non-finite number instead of writing
//! `null`. The tests under `tests/` check each of these on the real types.

pub mod ids;
pub mod json;
pub mod shared;
pub mod text;

pub use shared::{CardKind, CardState, Diversity, HoldKind, Level, Outcome, VerdictValue};
pub use text::{DisplayText, Scalar, TargetRef, TextOrigin};

/// The contract version, `<major>.<minor>`, derived from the notes under `changes/` by
/// `build.rs`. `ux_hello` exchanges it; a different major opens the screens read-only (§27.1).
pub const CONTRACT_VERSION: &str = env!("ORCH_CONTRACT_VERSION");
