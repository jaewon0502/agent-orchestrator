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

mod defaults;
pub mod ids;
pub mod json;
pub mod limits;
mod reduce;
mod rules;
pub use rules::{
    ConfirmNeed, ConfirmState, DOCTOR_CHECKS, DoctorCheck, QUERIES, SettingChange, SettingShape,
};
pub mod shared;
pub mod text;

// §27.2 (message references) to §27.14, generated from the sketches.
pub mod action;
pub mod env;
pub mod event;
pub mod ext;
pub mod message;
pub mod message_key;
mod older;
pub mod phase0;
pub mod platform;
pub mod snapshot;
pub mod stall;
pub mod todo;
pub mod verify;
pub mod views;

pub use action::*;
pub use env::*;
pub use event::*;
pub use ext::*;
pub use message::*;
pub use message_key::*;
pub use phase0::*;
pub use platform::*;
pub use snapshot::*;
pub use stall::*;
pub use todo::*;
pub use verify::*;
pub use views::*;

pub use json::TOP_FOLDER;
pub use limits::{LimitAccount, derive_limit_row};
pub use older::{SCREENS_SHOW_FOLDERS, hide_folders, trim_for_older};
pub use reduce::{ReduceError, is_phase0, prune_expired_banners, reduce, reduce_all};
pub use shared::{CardKind, CardState, Diversity, HoldKind, Level, Outcome, VerdictValue};
pub use text::{BriefItemKind, DisplayText, Scalar, TargetRef, TextOrigin};

/// The contract version, `<major>.<minor>`, derived from the notes under `changes/` by
/// `build.rs`. `ux_hello` exchanges it; a different major opens the screens read-only (§27.1).
pub const CONTRACT_VERSION: &str = env!("ORCH_CONTRACT_VERSION");

/// The JSON Schema (2020-12) of `orch status --json` (`StatusJson`, DESIGN.md §27.4), as
/// committed in `status_schema.json`. Only with the `schema` feature, which only xtask turns on.
///
/// Every key of every object is required, since a `None` is written as `null` (§27.1), which the
/// decoder also demands. schemars leaves `Option` keys out of `required`, so this adds them. The
/// one exception is `StatusJson.stalled`, added after the contract was fixed: it is left out
/// while it is empty.
///
/// Every `i64` also gets `minimum` and `maximum`: schemars writes only `"format": "int64"`,
/// which 2020-12 validators do not check, so `9223372036854775808` would pass the schema and
/// fail the decoder. A number with a zero fraction (`1.0`) is an integer in 2020-12 and no
/// keyword can tell it from `1`; the decoder refuses it (change note
/// `20261211-contract-strict.md`).
///
/// `TargetRef.id` gets the `pattern` of a canonical id (`ids::parse_canonical_id`), added here
/// because the contract takes no schemars attribute (`tests/contract_types.rs`).
#[cfg(feature = "schema")]
#[must_use]
pub fn status_schema() -> serde_json::Value {
    let mut schema = schemars::generate::SchemaSettings::draft2020_12()
        .into_generator()
        .into_root_schema_for::<StatusJson>()
        .to_value();
    require_every_key(&mut schema);
    leave_out_added_later(&mut schema);
    bound_integers(&mut schema);
    pattern_target_ids(&mut schema);
    schema
}

/// Takes the key added after the contract was fixed (§27.1) out of `required`; stops if the schema
/// has no such key, so that a rename cannot make it required quietly.
#[cfg(feature = "schema")]
fn leave_out_added_later(v: &mut serde_json::Value) {
    let Some(serde_json::Value::Array(required)) = v.get_mut("required") else {
        panic!("status_schema: no required keys");
    };
    let before = required.len();
    required.retain(|k| k != "stalled");
    assert_eq!(
        required.len() + 1,
        before,
        "status_schema: no key `stalled`"
    );
}

/// Gives `$defs.TargetRef.properties.id` the pattern of a canonical id; stops if the schema has
/// no such place, so that a schemars change cannot drop the rule quietly.
#[cfg(feature = "schema")]
fn pattern_target_ids(v: &mut serde_json::Value) {
    let Some(serde_json::Value::Object(id)) = v.pointer_mut("/$defs/TargetRef/properties/id")
    else {
        panic!("status_schema: no $defs.TargetRef.properties.id");
    };
    id.insert("pattern".into(), ids::canonical_id_pattern().into());
}

/// Gives every integer the range of its Rust type. Only `i64` reaches `StatusJson` today; another
/// integer format stops generation here, so that its range is decided when it first appears.
#[cfg(feature = "schema")]
fn bound_integers(v: &mut serde_json::Value) {
    use serde_json::Value;
    match v {
        Value::Object(m) => {
            let integer = match m.get("type") {
                Some(Value::String(t)) => t == "integer",
                Some(Value::Array(ts)) => ts.iter().any(|t| t == "integer"),
                _ => false,
            };
            if integer {
                match m.get("format").and_then(Value::as_str) {
                    Some("int64") => {
                        m.insert("minimum".into(), i64::MIN.into());
                        m.insert("maximum".into(), i64::MAX.into());
                    }
                    other => panic!("status_schema: no range for integer format {other:?}"),
                }
            }
            m.values_mut().for_each(bound_integers);
        }
        Value::Array(a) => a.iter_mut().for_each(bound_integers),
        _ => {}
    }
}

#[cfg(feature = "schema")]
fn require_every_key(v: &mut serde_json::Value) {
    use serde_json::Value;
    match v {
        Value::Object(m) => {
            if let Some(Value::Object(props)) = m.get("properties") {
                let keys = props.keys().cloned().map(Value::String).collect();
                m.insert("required".into(), Value::Array(keys));
            }
            m.values_mut().for_each(require_every_key);
        }
        Value::Array(a) => a.iter_mut().for_each(require_every_key),
        _ => {}
    }
}
