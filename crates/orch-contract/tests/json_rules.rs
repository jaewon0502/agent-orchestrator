//! DESIGN.md §27.1 JSON rules on the contract types: a normal round trip, then each refusal
//! (unknown key, missing required key, NaN and Infinity, a struct field twice, a map key twice).

use orch_contract::ids::{Kind, format_id, parse_id};
use orch_contract::json::{finite, finite_opt, strict_map};
use orch_contract::{
    CONTRACT_VERSION, CardKind, CardState, DisplayText, Diversity, HoldKind, Level, Outcome,
    Scalar, TargetRef, TextOrigin, VerdictValue,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Debug;

fn round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(v: &T) -> String {
    let s = serde_json::to_string(v).expect("encode");
    let back: T = serde_json::from_str(&s).expect("decode");
    assert_eq!(&back, v, "{s}");
    s
}

fn refuses<T: DeserializeOwned + Debug>(json: &str, why: &str) {
    match serde_json::from_str::<T>(json) {
        Ok(v) => panic!("{json} decoded as {v:?}, expected an error: {why}"),
        Err(e) => assert!(
            e.to_string().contains(why),
            "{json}: {e} does not mention {why:?}"
        ),
    }
}

#[test]
fn display_text_and_target_ref_round_trip() {
    let t = DisplayText::new("방금 \"끝\"", TextOrigin::Worker);
    assert!(t.tainted);
    assert_eq!(
        round_trip(&t),
        r#"{"text":"방금 \"끝\"","origin":"worker","tainted":true,"truncated":false}"#
    );
    assert!(!DisplayText::new("x", TextOrigin::Engine).tainted);
    let d: DisplayText =
        serde_json::from_str(r#"{"text":"a","origin":"human","tainted":false}"#).unwrap();
    assert!(!d.truncated, "truncated defaults to false");

    let r = TargetRef::new(Kind::Card, "C00042").unwrap();
    assert_eq!(round_trip(&r), r#"{"kind":"C","id":"C00042"}"#);
    round_trip(&TargetRef::new(Kind::Lesson, "N3").unwrap());
}

#[test]
fn shared_enums_keep_the_reference_values() {
    let cases: [(String, &str); 10] = [
        (round_trip(&CardState::RedCheck), "\"red_check\""),
        (round_trip(&CardState::WaitingEnv), "\"waiting_env\""),
        (round_trip(&CardKind::Chore), "\"chore\""),
        (round_trip(&HoldKind::HumanUndo), "\"human_undo\""),
        (round_trip(&HoldKind::OneWay), "\"one_way\""),
        (
            round_trip(&VerdictValue::PassConditional),
            "\"PASS_CONDITIONAL\"",
        ),
        (
            round_trip(&Diversity::SameVendorDiffModel),
            "\"same_vendor_diff_model\"",
        ),
        (round_trip(&Outcome::NegativeResult), "\"negative_result\""),
        (round_trip(&Level::High), "\"high\""),
        (round_trip(&Kind::PackageRequest), "\"D\""),
    ];
    for (got, want) in cases {
        assert_eq!(got, want);
    }
    refuses::<CardState>("\"Waiting\"", "unknown variant");
    refuses::<VerdictValue>("\"pass\"", "unknown variant");
}

#[test]
fn unknown_and_missing_keys_are_refused() {
    refuses::<DisplayText>(
        r#"{"text":"a","origin":"engine","tainted":false,"color":"red"}"#,
        "unknown field `color`",
    );
    refuses::<DisplayText>(r#"{"text":"a","tainted":false}"#, "missing field `origin`");
    refuses::<TargetRef>(
        r#"{"kind":"C","id":"C00001","label":"x"}"#,
        "unknown field `label`",
    );
    refuses::<TargetRef>(r#"{"kind":"C"}"#, "missing field `id`");
}

#[test]
fn a_struct_field_given_twice_is_refused() {
    refuses::<DisplayText>(
        r#"{"text":"a","text":"b","origin":"engine","tainted":false}"#,
        "duplicate field `text`",
    );
    refuses::<TargetRef>(
        r#"{"kind":"C","id":"C00001","id":"C00002"}"#,
        "duplicate field `id`",
    );
}

#[test]
fn contract_invariants_are_checked_when_decoding() {
    refuses::<DisplayText>(
        r#"{"text":"a","origin":"model","tainted":false}"#,
        "tainted",
    );
    refuses::<DisplayText>(
        r#"{"text":"a","origin":"external","tainted":false}"#,
        "tainted",
    );
    refuses::<TargetRef>(r#"{"kind":"C","id":"G12"}"#, "not a Card id");
    refuses::<TargetRef>(r#"{"kind":"C","id":"C12"}"#, "not a Card id");
    refuses::<TargetRef>(r#"{"kind":"G","id":"G1; rm -rf ~"}"#, "not a Goal id");
}

#[test]
fn a_target_ref_takes_only_the_one_spelling_of_an_id() {
    // §27.2: `TargetRef.id` is the id the manager issued, so `G01` is not another name for `G1`.
    let long = format!("G{}1", "0".repeat(10_000));
    for (kind, bad) in [
        (Kind::Goal, "G01"),
        (Kind::Goal, "G0001"),
        (Kind::Card, "C000007"),
        (Kind::Card, "C0000042"),
        (Kind::Repo, "R007"),
        (Kind::Attempt, "A00033"),
        (Kind::Lineage, "L00011"),
        (Kind::Goal, long.as_str()),
    ] {
        let at = &bad[..bad.len().min(12)];
        assert!(TargetRef::new(kind, bad).is_err(), "{at} was taken");
        let json = serde_json::json!({ "kind": kind, "id": bad }).to_string();
        assert!(
            serde_json::from_str::<TargetRef>(&json).is_err(),
            "{at} decoded"
        );
        let mut written = TargetRef::new(kind, format_id(kind, 1).unwrap()).unwrap();
        written.id = bad.to_owned();
        assert!(serde_json::to_string(&written).is_err(), "{at} encoded");
    }
    for (kind, good) in [
        (Kind::Goal, "G1"),
        (Kind::Card, "C00001"),
        (Kind::Card, "C00007"),
        (Kind::Card, "C123456"),
        (Kind::Lesson, "N3"),
        (Kind::Merge, "M18446744073709551615"),
    ] {
        round_trip(&TargetRef::new(kind, good).unwrap());
    }
    // `parse_id` stays as `ids.py` (which reads `G01` as 1) for the reference's helpers.
    assert_eq!(parse_id("G01", Some(Kind::Goal)), Ok((Kind::Goal, 1)));
    assert_eq!(parse_id("A00033", None), Ok((Kind::Attempt, 33)));
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WithMap {
    #[serde(default, deserialize_with = "strict_map")]
    args: BTreeMap<String, Scalar>,
}

#[test]
fn a_map_key_given_twice_is_refused() {
    let ok = round_trip(&WithMap {
        args: BTreeMap::from([
            ("n".into(), Scalar::Int(-3)),
            ("big".into(), Scalar::Int(i64::MAX)),
            ("pct".into(), Scalar::Float(12.5)),
            ("id".into(), Scalar::Str("C00001".into())),
            ("on".into(), Scalar::Bool(true)),
            ("none".into(), Scalar::Null),
        ]),
    });
    assert!(
        ok.contains(r#""n":-3"#) && ok.contains(r#""none":null"#),
        "{ok}"
    );
    refuses::<WithMap>(r#"{"args":{"n":1,"n":2}}"#, "duplicate key \"n\"");
    // Plain serde keeps the last value silently; this is why every map field needs strict_map.
    let lax: BTreeMap<String, i32> = serde_json::from_str(r#"{"n":1,"n":2}"#).unwrap();
    assert_eq!(lax["n"], 2);
}

#[derive(Debug, Serialize)]
struct At {
    #[serde(serialize_with = "finite")]
    at: f64,
    #[serde(serialize_with = "finite_opt")]
    until: Option<f64>,
}

#[test]
fn nan_and_infinity_are_refused_both_ways() {
    for bad in ["NaN", "Infinity", "-Infinity", "1e999"] {
        assert!(
            serde_json::from_str::<Scalar>(bad).is_err(),
            "{bad} decoded"
        );
        assert!(serde_json::from_str::<WithMap>(&format!(r#"{{"args":{{"x":{bad}}}}}"#)).is_err());
    }
    refuses::<Scalar>("18446744073709551615", "does not fit");
    // serde_json hands integers past u64::MAX or below i64::MIN to visit_f64; a whole float
    // at or past 2^63 is refused too, so such a literal never becomes a Float quietly.
    for big in [
        "18446744073709551616",
        "-9223372036854775809", // rounds to exactly -2^63
        "1e19",
        "9223372036854775807.0",
        "-9223372036854775808.0",
        "1e300",
    ] {
        refuses::<Scalar>(big, "does not fit");
        assert!(serde_json::from_str::<WithMap>(&format!(r#"{{"args":{{"x":{big}}}}}"#)).is_err());
    }
    let edge = f64::from_bits((9_223_372_036_854_775_808.0_f64).to_bits() - 1);
    for ok in [-edge, -1.5e18, -0.0, 12.5, 1.5e18, edge] {
        round_trip(&Scalar::Float(ok));
        // Bit for bit: `PartialEq` takes -0.0 for 0.0.
        let back: Scalar =
            serde_json::from_str(&serde_json::to_string(&Scalar::Float(ok)).unwrap()).unwrap();
        assert!(
            matches!(back, Scalar::Float(b) if b.to_bits() == ok.to_bits()),
            "{ok:?} came back as {back:?}"
        );
    }
    assert_eq!(
        serde_json::from_str::<Scalar>("-9223372036854775808").unwrap(),
        Scalar::Int(i64::MIN)
    );
    for v in [
        9_223_372_036_854_775_808.0,
        -9_223_372_036_854_775_808.0,
        1e19,
        f64::MAX,
    ] {
        assert!(
            serde_json::to_string(&Scalar::Float(v)).is_err(),
            "{v} encoded"
        );
    }
    for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(
            serde_json::to_string(&Scalar::Float(v)).is_err(),
            "{v} encoded"
        );
        assert!(
            serde_json::to_string(&At { at: v, until: None }).is_err(),
            "{v} encoded"
        );
        assert!(
            serde_json::to_string(&At {
                at: 1.0,
                until: Some(v)
            })
            .is_err(),
            "{v} encoded"
        );
    }
    assert_eq!(
        serde_json::to_string(&At {
            at: 1.5,
            until: None
        })
        .unwrap(),
        r#"{"at":1.5,"until":null}"#
    );
    // Without the helper serde_json writes null and the reader would see a different value.
    assert_eq!(serde_json::to_string(&f64::NAN).unwrap(), "null");
}

#[test]
fn contract_version_comes_from_the_notes() {
    // Counted again here from the notes, so the check holds after a `kind: breaking` note too
    // (that note resets the minor to 0).
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("changes");
    let mut notes: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .collect();
    notes.sort();
    assert!(!notes.is_empty(), "no change notes");
    let (mut major, mut minor) = (0u32, 0u32);
    for p in &notes {
        let text = std::fs::read_to_string(p).unwrap();
        match text.lines().next().map(str::trim) {
            Some("kind: breaking") => (major, minor) = (major + 1, 0),
            Some("kind: additive") => minor += 1,
            other => panic!("{}: first line {other:?}", p.display()),
        }
    }
    assert_eq!(CONTRACT_VERSION, format!("{major}.{minor}"));
}
