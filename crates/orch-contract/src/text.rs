//! Display-only text and references (DESIGN.md §27.2).
//!
//! `DisplayText` is text the screens only draw (§31 I4): never a target, never a command,
//! never a URL to open. Targets are [`TargetRef`]s, whose id must be a whole manager id.
//! `MessageRef` and `PlainMessageRef` are in [`crate::message`].

use crate::ids::{self, Kind};
use serde::de::{self, Deserializer, Visitor};
use serde::ser::{Error as _, Serializer};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Who wrote a piece of text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TextOrigin {
    /// The manager made it (paths, number phrases).
    Engine,
    /// A person wrote it: a sentence, an attached file, an editor result.
    Human,
    /// A planning, counter-question, blueprint or judging model wrote it.
    Model,
    /// Worker output, tool input (paths, commands), diffs, logs.
    Worker,
    /// Outside data: the web, datasets, issue bodies.
    External,
}

impl TextOrigin {
    /// Model, worker and outside text is always tainted.
    pub const fn always_tainted(self) -> bool {
        matches!(
            self,
            TextOrigin::Model | TextOrigin::Worker | TextOrigin::External
        )
    }
}

/// Text the engine has already cleaned (`session.clean_text`: control, ESC, OSC, direction,
/// zero-width and tag characters removed, secrets masked) and the screens draw as plain text.
///
/// No `JsonSchema` impl, unlike every type that `ActionSpec`, `CommandSpec`, `TargetRef` and
/// `StatusJson` reach: those derive it under the `schema` feature, so a `DisplayText` anywhere
/// inside them, in any variant of any enum, does not compile with that feature on (xtask turns
/// it on, so every workspace build has it). That is the compile-time half of the §31 I4 check.
/// `tests/contract_types.rs` fails if this type gets an impl, or if a serde `skip` or a
/// schemars attribute could hide a field from the derive.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, try_from = "DisplayTextWire")]
pub struct DisplayText {
    pub text: String,
    pub origin: TextOrigin,
    /// Always true when `origin` is model, worker or external; decoding refuses `false` there.
    pub tainted: bool,
    #[serde(default)]
    pub truncated: bool,
}

impl DisplayText {
    /// Text of `origin`, tainted exactly when the origin always is.
    pub fn new(text: impl Into<String>, origin: TextOrigin) -> Self {
        Self {
            text: text.into(),
            origin,
            tainted: origin.always_tainted(),
            truncated: false,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayTextWire {
    text: String,
    origin: TextOrigin,
    tainted: bool,
    #[serde(default)]
    truncated: bool,
}

impl TryFrom<DisplayTextWire> for DisplayText {
    type Error = String;

    fn try_from(w: DisplayTextWire) -> Result<Self, String> {
        if w.origin.always_tainted() && !w.tainted {
            return Err(format!("{:?} text must be tainted", w.origin));
        }
        Ok(Self {
            text: w.text,
            origin: w.origin,
            tainted: w.tainted,
            truncated: w.truncated,
        })
    }
}

/// What an action or a row points at: always a manager id, never text pulled out of a
/// `DisplayText`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, try_from = "TargetRefWire")]
pub struct TargetRef {
    pub kind: Kind,
    /// Passes `ids::parse_id` for `kind`.
    pub id: String,
}

impl TargetRef {
    pub fn new(kind: Kind, id: impl Into<String>) -> Result<Self, ids::NotAnId> {
        let id = id.into();
        ids::parse_id(&id, Some(kind))?;
        Ok(Self { kind, id })
    }
}

#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
struct TargetRefWire {
    kind: Kind,
    id: String,
}

impl TryFrom<TargetRefWire> for TargetRef {
    type Error = ids::NotAnId;

    fn try_from(w: TargetRefWire) -> Result<Self, ids::NotAnId> {
        TargetRef::new(w.kind, w.id)
    }
}

/// An engine value inside a message: `str | int | float | bool | None`. Strings are only
/// engine values (ids, setting names, number strings), never model or worker text.
#[derive(Clone, Debug, PartialEq)]
pub enum Scalar {
    Str(String),
    Int(i64),
    /// Finite with |v| < 2^63; anything else is refused when encoding and when decoding.
    Float(f64),
    Bool(bool),
    Null,
}

/// 2^63. Every f64 at or past this magnitude is a whole number, and serde_json hands integer
/// literals outside i64/u64 to `visit_f64`, so such a float may be an integer that did not fit.
const I64_LIMIT: f64 = 9_223_372_036_854_775_808.0;

/// Why `v` cannot be a `Scalar::Float`, the same rule both ways: finite, and |v| < 2^63
/// (open: `-9223372036854775809` rounds to exactly -2^63).
fn float_problem(v: f64) -> Option<&'static str> {
    if !v.is_finite() {
        Some("is not a JSON number")
    } else if v.abs() >= I64_LIMIT {
        Some("is a whole number that does not fit in an i64")
    } else {
        None
    }
}

impl Serialize for Scalar {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Scalar::Str(v) => s.serialize_str(v),
            Scalar::Int(v) => s.serialize_i64(*v),
            Scalar::Float(v) => match float_problem(*v) {
                None => s.serialize_f64(*v),
                Some(why) => Err(S::Error::custom(format_args!("{v:?} {why}"))),
            },
            Scalar::Bool(v) => s.serialize_bool(*v),
            Scalar::Null => s.serialize_unit(),
        }
    }
}

impl<'de> Deserialize<'de> for Scalar {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;

        impl Visitor<'_> for V {
            type Value = Scalar;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string, number, boolean or null")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Scalar, E> {
                Ok(Scalar::Str(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Scalar, E> {
                Ok(Scalar::Str(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Scalar, E> {
                Ok(Scalar::Int(v))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Scalar, E> {
                i64::try_from(v)
                    .map(Scalar::Int)
                    .map_err(|_| E::custom(format_args!("{v} does not fit in an i64")))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Scalar, E> {
                match float_problem(v) {
                    None => Ok(Scalar::Float(v)),
                    Some(why) => Err(E::custom(format_args!("{v:?} {why}"))),
                }
            }

            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Scalar, E> {
                Ok(Scalar::Bool(v))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Scalar, E> {
                Ok(Scalar::Null)
            }

            fn visit_none<E: de::Error>(self) -> Result<Scalar, E> {
                Ok(Scalar::Null)
            }
        }

        d.deserialize_any(V)
    }
}

/// So that the types holding a `Scalar` (`PlainMessageRef`) can derive `JsonSchema` for the
/// compile-time half of the §31 I4 check. `StatusJson` does not reach it; if it ever does,
/// `status_schema` stops on the integer without a range, so that its range is decided then.
#[cfg(feature = "schema")]
impl schemars::JsonSchema for Scalar {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Scalar".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": ["string", "integer", "number", "boolean", "null"]})
    }
}

/// `BriefItem.kind` (§27.10): a to-do kind, or another engine word for briefing-only items.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BriefItemKind {
    Todo(crate::TodoKind),
    Other(String),
}
