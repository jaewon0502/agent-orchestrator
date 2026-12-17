//! Generic checks of one contract type, used by the generated `samples` and the tests: round
//! trip, unknown key, missing and duplicate keys (also one level down, inside a map or nested
//! object), enum values, non-finite numbers.
#![allow(dead_code)]

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::fmt::Debug;

pub fn obj<T: Serialize>(v: &T) -> Map<String, Value> {
    match serde_json::to_value(v).expect("encode") {
        Value::Object(m) => m,
        other => panic!("not an object: {other}"),
    }
}

pub fn decodes<T: DeserializeOwned>(m: &Map<String, Value>) -> Result<T, String> {
    serde_json::from_value(Value::Object(m.clone())).map_err(|e| e.to_string())
}

pub fn check_struct<T>(sample: &T, defaulted: &[&str])
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let name = std::any::type_name::<T>();
    let text = serde_json::to_string(sample).expect("encode");
    let back: T = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}\n{text}"));
    assert_eq!(&back, sample, "{name} round trip");

    let m = obj(sample);
    let mut extra = m.clone();
    extra.insert("zz_unknown".into(), Value::Bool(true));
    let err = decodes::<T>(&extra).expect_err(&format!("{name} took an unknown key"));
    assert!(err.contains("unknown field"), "{name}: {err}");

    for k in m.keys() {
        let mut less = m.clone();
        less.remove(k);
        let got = decodes::<T>(&less);
        if defaulted.contains(&k.as_str()) {
            got.unwrap_or_else(|e| panic!("{name}.{k} has a default but: {e}"));
        } else {
            let err = got.expect_err(&format!("{name} decoded without required `{k}`"));
            // ActionSpec without its one target fails its own rule instead.
            let rule = err.contains("exactly one of action, query and copy");
            assert!(err.contains("missing field") || rule, "{name}.{k}: {err}");
        }
    }

    let (k, v) = m.iter().next().expect("a field");
    let twice = format!("{{{}:{},{}", Value::String(k.clone()), v, &text[1..]);
    let err = serde_json::from_str::<T>(&twice).expect_err(&format!("{name}: `{k}` twice"));
    assert!(err.to_string().contains("duplicate field"), "{name}: {err}");
    nested_duplicates_refused::<T>(name, &m);
}

/// The JSON text of `m` with the first key of the object under `key` given twice.
fn with_inner_key_twice(m: &Map<String, Value>, key: &str) -> Option<String> {
    let Value::Object(inner) = &m[key] else {
        return None;
    };
    let (ik, iv) = inner.iter().next()?;
    let inner_text = Value::Object(inner.clone()).to_string();
    let inner_twice = format!(
        "{{{}:{},{}",
        Value::String(ik.clone()),
        iv,
        &inner_text[1..]
    );
    let fields: Vec<String> = m
        .iter()
        .map(|(k, v)| {
            let v = if k == key {
                inner_twice.clone()
            } else {
                v.to_string()
            };
            format!("{}:{v}", Value::String(k.clone()))
        })
        .collect();
    Some(format!("{{{}}}", fields.join(",")))
}

/// DESIGN.md §33 'Mapping 필드 안 키 중복': for every field holding a non-empty object (a map such
/// as `MessageRef.args`, or a nested struct), a key given twice inside it is refused.
fn nested_duplicates_refused<T: DeserializeOwned>(name: &str, m: &Map<String, Value>) {
    for k in m.keys() {
        let Some(text) = with_inner_key_twice(m, k) else {
            continue;
        };
        let err = serde_json::from_str::<T>(&text)
            .err()
            .unwrap_or_else(|| panic!("{name}.{k}: a key given twice inside it was taken\n{text}"));
        assert!(err.to_string().contains("duplicate"), "{name}.{k}: {err}");
    }
}

pub fn check_union<U>(all: &[U], defaulted: &[&[&str]])
where
    U: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let name = std::any::type_name::<U>();
    let mut tags = Vec::new();
    assert_eq!(all.len(), defaulted.len());
    for (v, defaulted) in all.iter().zip(defaulted) {
        let text = serde_json::to_string(v).expect("encode");
        let back: U = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}\n{text}"));
        assert_eq!(&back, v, "{name} round trip");
        let m = obj(v);
        let tag = m
            .get("kind")
            .and_then(Value::as_str)
            .expect("kind tag")
            .to_owned();
        assert!(!tags.contains(&tag), "{name}: tag {tag} twice");
        tags.push(tag.clone());

        let mut extra = m.clone();
        extra.insert("zz_unknown".into(), Value::Bool(true));
        let err = decodes::<U>(&extra).expect_err(&format!("{name}: unknown key in {text}"));
        assert!(err.contains("unknown field"), "{name}: {err}");

        let mut untagged = m.clone();
        untagged.remove("kind");
        decodes::<U>(&untagged).expect_err(&format!("{name}: no kind in {text}"));

        for k in m.keys().filter(|k| *k != "kind") {
            let mut less = m.clone();
            less.remove(k);
            let got = decodes::<U>(&less);
            if defaulted.contains(&k.as_str()) {
                got.unwrap_or_else(|e| panic!("{name} {tag}.{k} has a default but: {e}"));
            } else {
                let err = got.expect_err(&format!("{name} {tag} decoded without `{k}`"));
                assert!(err.contains("missing field"), "{name} {tag}.{k}: {err}");
            }
            let twice = format!("{{{}:{},{}", Value::String(k.clone()), m[k], &text[1..]);
            let err =
                serde_json::from_str::<U>(&twice).expect_err(&format!("{name} {tag}: `{k}` twice"));
            assert!(
                err.to_string().contains("duplicate field"),
                "{name} {tag}.{k}: {err}"
            );
        }

        nested_duplicates_refused::<U>(&format!("{name} {tag}"), &m);

        let mut wrong = m.clone();
        wrong.insert("kind".into(), Value::String("zz_unknown".into()));
        decodes::<U>(&wrong).expect_err(&format!("{name}: unknown kind"));
    }
}

pub fn check_enum<E>(all: &[(E, &str)])
where
    E: Serialize + DeserializeOwned + PartialEq + Debug + Copy,
{
    let name = std::any::type_name::<E>();
    let mut seen = std::collections::BTreeSet::new();
    for (v, s) in all {
        assert!(seen.insert(*s), "{name}: value {s} twice");
        assert_eq!(
            serde_json::to_value(v).unwrap(),
            Value::String((*s).to_owned()),
            "{name}"
        );
        assert_eq!(
            &serde_json::from_value::<E>(Value::String((*s).to_owned())).unwrap(),
            v
        );
    }
    serde_json::from_value::<E>(Value::String("zz_unknown".into()))
        .expect_err(&format!("{name} took an unknown value"));
}

pub fn refuses_to_encode<T: Serialize>(what: &str, v: &T) {
    match serde_json::to_string(v) {
        Ok(_) => panic!("{what}: a non-finite number encoded"),
        Err(e) => assert!(
            e.to_string().contains("is not a JSON number"),
            "{what}: {e}"
        ),
    }
}
