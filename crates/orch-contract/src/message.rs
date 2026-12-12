//! DESIGN.md §27.2. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.2 `MessageRef`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageRef {
    pub key: MessageKey,
    #[serde(default, deserialize_with = "crate::json::strict_map")]
    pub args: BTreeMap<String, Scalar>,
    #[serde(default, deserialize_with = "crate::json::strict_map")]
    pub text_args: BTreeMap<String, DisplayText>,
}

/// DESIGN.md §27.2 `PlainMessageRef`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PlainMessageRef {
    pub key: MessageKey,
    #[serde(default, deserialize_with = "crate::json::strict_map")]
    pub args: BTreeMap<String, Scalar>,
}
