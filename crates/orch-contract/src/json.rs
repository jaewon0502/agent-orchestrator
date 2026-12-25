//! The JSON rules of DESIGN.md §27.1 that serde does not give by itself.
//!
//! - A map field refuses a key given twice. serde's `BTreeMap` keeps the last value without an
//!   error and `deny_unknown_fields` does not see inside a map, so every map field of the
//!   contract decodes through [`strict_map`] (docs/RUST_ARCHITECTURE.md §6).
//! - A number field refuses `NaN` and `Infinity` both ways. serde_json already refuses them
//!   when decoding (they are not JSON, and an overflowing literal is an error), but encodes a
//!   non-finite `f64` as `null` without an error; [`finite`] refuses it instead.
//! - A folder of a repository has one spelling, both ways ([`folder`]).

use serde::de::{Deserializer, MapAccess, Visitor};
use serde::ser::{Error as _, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;

/// `#[serde(deserialize_with = "crate::json::strict_map")]`: a JSON object into a `BTreeMap`,
/// refusing a key given twice.
pub fn strict_map<'de, D, K, V>(d: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: serde::Deserialize<'de> + Ord + fmt::Debug,
    V: serde::Deserialize<'de>,
{
    struct Strict<K, V>(PhantomData<(K, V)>);

    impl<'de, K, V> Visitor<'de> for Strict<K, V>
    where
        K: serde::Deserialize<'de> + Ord + fmt::Debug,
        V: serde::Deserialize<'de>,
    {
        type Value = BTreeMap<K, V>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object with distinct keys")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((k, v)) = map.next_entry::<K, V>()? {
                if out.contains_key(&k) {
                    return Err(serde::de::Error::custom(format_args!(
                        "duplicate key {k:?}"
                    )));
                }
                out.insert(k, v);
            }
            Ok(out)
        }
    }

    d.deserialize_map(Strict(PhantomData))
}

/// `#[serde(serialize_with = "crate::json::finite")]` on an `f64` field (`*_at` epoch
/// seconds and other numbers): encoding a non-finite value is an error, not `null`.
pub fn finite<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    if v.is_finite() {
        s.serialize_f64(*v)
    } else {
        Err(S::Error::custom(format_args!("{v} is not a JSON number")))
    }
}

/// [`finite`] for an `Option<f64>` field.
pub fn finite_opt<S: Serializer>(v: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        Some(v) => finite(v, s),
        None => s.serialize_none(),
    }
}

/// The folder at the top of a repository.
pub const TOP_FOLDER: &str = ".";

pub(crate) fn is_top_folder(path: &str) -> bool {
    path == TOP_FOLDER
}

/// Whether `path` names a folder of a repository in the one way §27.8 allows: `.`, or names with
/// one `/` between them, none of them `.` or `..`.
fn is_folder(path: &str) -> bool {
    is_top_folder(path)
        || !path.contains(char::is_control)
            && path.split('/').all(|name| !matches!(name, "" | "." | ".."))
}

/// `#[serde(serialize_with = "crate::json::folder")]` on a folder of a repository: another path
/// than [`folder_from`] takes is an error.
pub fn folder<S: Serializer>(path: &str, s: S) -> Result<S::Ok, S::Error> {
    if is_folder(path) {
        s.serialize_str(path)
    } else {
        Err(S::Error::custom(not_a_folder(path)))
    }
}

/// `#[serde(deserialize_with = "crate::json::folder_from")]`, as [`folder`].
pub fn folder_from<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let path = <String as serde::Deserialize>::deserialize(d)?;
    if is_folder(&path) {
        Ok(path)
    } else {
        Err(serde::de::Error::custom(not_a_folder(&path)))
    }
}

fn not_a_folder(path: &str) -> String {
    format!("{path:?} is not a folder of the repository")
}

/// `#[serde(deserialize_with = "crate::json::nullable")]` on an `Option` field without a
/// default: the key must be present (`null` is allowed). Without it serde would take a missing
/// key as `None`, but a missing required key is a decode error (§27.1).
pub fn nullable<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(d)
}
