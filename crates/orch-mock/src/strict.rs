//! The free JSON of a scenario (query answers and `match.params`) read with the contract's
//! rule that an object gives each key once (DESIGN.md §27.1). serde_json's `Value` keeps the
//! last of two equal keys without an error, while the contract types refuse them
//! (`orch_contract::json::strict_map`, and serde's derive for struct fields); so a scenario
//! could hold an answer that the real engine never sends and that its typed reader refuses.

use std::collections::BTreeMap;
use std::fmt;

use serde::Deserialize;
use serde::de::{Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// A JSON value whose objects, at any depth, give each key once.
pub(crate) struct StrictValue(pub(crate) Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Strict).map(StrictValue)
    }
}

struct Strict;

impl<'de> Visitor<'de> for Strict {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON whose objects give each key once")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Value, E> {
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom(format_args!("{v} is not a JSON number")))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        StrictValue::deserialize(d).map(|StrictValue(v)| v)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(StrictValue(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if out.contains_key(&key) {
                return Err(A::Error::custom(format_args!("duplicate key {key:?}")));
            }
            let StrictValue(v) = map.next_value()?;
            out.insert(key, v);
        }
        Ok(Value::Object(out))
    }
}

/// `Scenario.queries`: a query name once, and an answer whose objects give each key once.
pub(crate) fn queries<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, Value>, D::Error> {
    let answers: BTreeMap<String, StrictValue> = orch_contract::json::strict_map(d)?;
    Ok(answers
        .into_iter()
        .map(|(k, StrictValue(v))| (k, v))
        .collect())
}

/// `Match.params`: `null` (no constraint) or an object whose objects give each key once.
pub(crate) fn params<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<Map<String, Value>>, D::Error> {
    match Option::<StrictValue>::deserialize(d)? {
        None => Ok(None),
        Some(StrictValue(Value::Object(m))) => Ok(Some(m)),
        Some(StrictValue(other)) => Err(D::Error::custom(format_args!(
            "`params` is an object of the keys a request must have, not {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::StrictValue;
    use serde_json::Value;

    fn strict(text: &str) -> Result<Value, String> {
        serde_json::from_str::<StrictValue>(text)
            .map(|StrictValue(v)| v)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn distinct_keys_read_as_serde_json_reads_them() {
        for text in [
            "null",
            "true",
            "0",
            "-1",
            "18446744073709551615",
            "18446744073709551616",
            "-9223372036854775808",
            "0.1",
            "1.5e300",
            r#""글 ✓ \"q\"""#,
            "[]",
            "{}",
            r#"[1, [2, [3, {"a": {"b": [null, false, "x"]}}]]]"#,
            r#"{"a": 1, "b": {"a": 2}, "c": [{"a": 3}, {"a": 4}]}"#,
        ] {
            let loose: Value = serde_json::from_str(text).unwrap();
            assert_eq!(strict(text), Ok(loose), "{text}");
        }
    }

    #[test]
    fn a_key_given_twice_is_refused_at_any_depth() {
        for text in [
            r#"{"a": 1, "a": 1}"#,
            r#"{"a": 1, "b": 2, "a": 3}"#,
            r#"{"x": {"a": 1, "a": 2}}"#,
            r#"[{"ok": 1}, {"a": [], "a": {}}]"#,
            r#"{"x": [[{"deep": {"a": null, "a": null}}]]}"#,
        ] {
            let err = strict(text).unwrap_err();
            assert!(err.contains("duplicate key \"a\""), "{text}: {err}");
        }
        // Equal keys in different objects are fine.
        assert!(strict(r#"{"a": {"a": {"a": 1}}, "b": [{"a": 1}, {"a": 2}]}"#).is_ok());
    }

    #[test]
    fn what_serde_json_refuses_stays_refused() {
        for text in [
            "NaN",
            "Infinity",
            "1e400",
            r#"{"a": 1,}"#,
            "[1, 2",
            "{1: 2}",
        ] {
            assert!(strict(text).is_err(), "{text}");
        }
    }
}
