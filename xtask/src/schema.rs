//! `cargo run -p xtask -- schema [--check]`: the JSON Schema (2020-12) of `orch status --json`,
//! made from the Rust type `StatusJson` (DESIGN.md §27.1 "스키마 고정") and committed as
//! `crates/orch-contract/status_schema.json`. `--check` fails when the committed file differs;
//! the test below does the same in `cargo test`.

use std::path::PathBuf;

/// Where the schema is committed.
pub fn path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crates/orch-contract/status_schema.json")
}

/// The file's text: pretty JSON with a final newline, keys in the generator's order.
pub fn generate() -> String {
    let mut text = serde_json::to_string_pretty(&orch_contract::status_schema())
        .expect("a schema is plain JSON");
    text.push('\n');
    text
}

/// Write the schema, or with `check` only compare. Returns a message for the user.
pub fn run(check: bool) -> Result<String, String> {
    let path = path();
    let want = generate();
    if check {
        let have = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if have == want {
            Ok("schema: crates/orch-contract/status_schema.json matches StatusJson".into())
        } else {
            Err(
                "schema: crates/orch-contract/status_schema.json differs from StatusJson; run \
                 `cargo run -p xtask -- schema` and commit it with a contract change note"
                    .into(),
            )
        }
    } else {
        std::fs::write(&path, want).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok("schema: wrote crates/orch-contract/status_schema.json".into())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    #[test]
    fn the_committed_schema_is_the_generated_one() {
        let have = std::fs::read_to_string(super::path()).expect("status_schema.json is committed");
        assert!(
            have == super::generate(),
            "crates/orch-contract/status_schema.json is stale: run `cargo run -p xtask -- schema`"
        );
    }

    #[test]
    fn the_schema_is_2020_12_and_closed() {
        let v: Value = serde_json::from_str(&super::generate()).unwrap();
        assert_eq!(v["$schema"], "https://json-schema.org/draft/2020-12/schema");
        assert_eq!(v["title"], "StatusJson");
        assert_eq!(
            v["additionalProperties"], false,
            "unknown keys are refused (§27.1)"
        );
        let required: Vec<&str> = v["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k.as_str().unwrap())
            .collect();
        for key in [
            "contract_version",
            "at",
            "engine",
            "modes",
            "counters",
            "limits",
            "goals",
            "todo",
        ] {
            assert!(required.contains(&key), "{key} is required");
        }
    }

    /// A JSON number as an exact whole number, `None` for one with a fraction. As in 2020-12,
    /// a number with a zero fraction is an integer (`1.0` is `1`). `as` saturates past `i128`,
    /// which keeps the order against 64-bit bounds.
    fn whole(n: &serde_json::Number) -> Option<i128> {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i128))
    }

    /// `a` against `b`: exact when both are whole; a number with a fraction is below 2^52, where
    /// `f64` holds every whole bound it can meet exactly.
    fn order(a: &serde_json::Number, b: &serde_json::Number) -> std::cmp::Ordering {
        match (whole(a), whole(b)) {
            (Some(x), Some(y)) => x.cmp(&y),
            _ => a
                .as_f64()
                .unwrap()
                .partial_cmp(&b.as_f64().unwrap())
                .unwrap(),
        }
    }

    /// The forms of ECMA-262 regular expression the schema's `pattern` uses: `^`, `$`, `(?:…)`,
    /// `|`, `[…]` with ranges, literal characters and `{m}` or `{m,n}`. It panics on any other
    /// form so that a new one is noticed. `test` semantics: a match anywhere, anchored by `^` and
    /// `$`, and `$` only at the end (not before a final newline as in Python).
    mod regex {
        type Seq = Vec<(Node, usize, usize)>;

        enum Node {
            Start,
            End,
            Char(char),
            Class(Vec<(char, char)>),
            Group(Vec<Seq>),
        }

        pub fn matches(pattern: &str, text: &str) -> bool {
            let p: Vec<char> = pattern.chars().collect();
            let mut at = 0;
            let alts = alternatives(&p, &mut at);
            assert_eq!(at, p.len(), "pattern {pattern}: unmatched `)`");
            let t: Vec<char> = text.chars().collect();
            (0..=t.len()).any(|i| any_of(&alts, &t, i, &mut |_| true))
        }

        fn alternatives(p: &[char], at: &mut usize) -> Vec<Seq> {
            let mut alts = vec![Vec::new()];
            while let Some(&c) = p.get(*at) {
                match c {
                    ')' => break,
                    '|' => {
                        *at += 1;
                        alts.push(Vec::new());
                    }
                    _ => {
                        let node = atom(p, at);
                        let (min, max) = count(p, at);
                        alts.last_mut().unwrap().push((node, min, max));
                    }
                }
            }
            alts
        }

        fn atom(p: &[char], at: &mut usize) -> Node {
            let c = p[*at];
            *at += 1;
            match c {
                '^' => Node::Start,
                '$' => Node::End,
                '(' => {
                    assert_eq!(
                        p.get(*at..*at + 2),
                        Some(&['?', ':'][..]),
                        "only (?: groups"
                    );
                    *at += 2;
                    let alts = alternatives(p, at);
                    assert_eq!(p.get(*at), Some(&')'), "unclosed group");
                    *at += 1;
                    Node::Group(alts)
                }
                '[' => {
                    let mut ranges = Vec::new();
                    while p[*at] != ']' {
                        let a = p[*at];
                        assert!(!matches!(a, '\\' | '^' | '['), "class form {a}");
                        if p.get(*at + 1) == Some(&'-') && p.get(*at + 2) != Some(&']') {
                            ranges.push((a, p[*at + 2]));
                            *at += 3;
                        } else {
                            ranges.push((a, a));
                            *at += 1;
                        }
                    }
                    *at += 1;
                    Node::Class(ranges)
                }
                '\\' | '.' | '*' | '+' | '?' | '{' | '}' | ']' => panic!("pattern form {c}"),
                c => Node::Char(c),
            }
        }

        fn count(p: &[char], at: &mut usize) -> (usize, usize) {
            if p.get(*at) != Some(&'{') {
                return (1, 1);
            }
            let end = *at + p[*at..].iter().position(|&c| c == '}').expect("unclosed {");
            let body: String = p[*at + 1..end].iter().collect();
            *at = end + 1;
            match body.split_once(',') {
                Some((m, n)) => (m.parse().unwrap(), n.parse().unwrap()),
                None => (body.parse().unwrap(), body.parse().unwrap()),
            }
        }

        fn any_of(alts: &[Seq], t: &[char], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
            alts.iter().any(|seq| sequence(seq, t, i, &mut *k))
        }

        fn sequence(
            seq: &[(Node, usize, usize)],
            t: &[char],
            i: usize,
            k: &mut dyn FnMut(usize) -> bool,
        ) -> bool {
            match seq.split_first() {
                None => k(i),
                Some(((node, min, max), rest)) => repeat(node, *min, *max, t, i, &mut |j| {
                    sequence(rest, t, j, &mut *k)
                }),
            }
        }

        /// `node` at least `min` and at most `max` times from `i`, as many as can be first.
        fn repeat(
            node: &Node,
            min: usize,
            max: usize,
            t: &[char],
            i: usize,
            k: &mut dyn FnMut(usize) -> bool,
        ) -> bool {
            if max > 0
                && one(node, t, i, &mut |j| {
                    repeat(node, min.saturating_sub(1), max - 1, t, j, &mut *k)
                })
            {
                return true;
            }
            min == 0 && k(i)
        }

        fn one(node: &Node, t: &[char], i: usize, k: &mut dyn FnMut(usize) -> bool) -> bool {
            match node {
                Node::Start => i == 0 && k(i),
                Node::End => i == t.len() && k(i),
                Node::Char(c) => t.get(i) == Some(c) && k(i + 1),
                Node::Class(ranges) => {
                    t.get(i)
                        .is_some_and(|c| ranges.iter().any(|(a, b)| a <= c && c <= b))
                        && k(i + 1)
                }
                Node::Group(alts) => any_of(alts, t, i, k),
            }
        }

        #[test]
        fn the_forms_mean_what_ecma_262_says() {
            for (p, t, want) in [
                ("^a$", "a", true),
                ("^a$", "a\n", false),
                ("a", "xax", true),
                ("^(?:ab|c)$", "c", true),
                ("^(?:ab|c)$", "abc", false),
                ("^[0-9a-c]{2,3}$", "1b", true),
                ("^[0-9a-c]{2,3}$", "1bd", false),
                ("^[0-9]{2,3}$", "1234", false),
                ("^x[1-9][0-9]{0}$", "x5", true),
                ("^(?:0[1-9]|[1-9][0-9]{1})$", "07", true),
                ("^(?:0[1-9]|[1-9][0-9]{1})$", "70", true),
                ("^(?:0[1-9]|[1-9][0-9]{1})$", "00", false),
            ] {
                assert_eq!(matches(p, t), want, "{p} on {t:?}");
            }
        }
    }

    /// A small validator for the keywords this schema uses (`$ref` into `$defs`, `type`,
    /// `minimum`, `maximum`, `enum`, `const`, `oneOf`, `anyOf`, `properties`, `required`,
    /// `additionalProperties`, `items`, `pattern`) with 2020-12's meaning; `format`,
    /// `description` and `title` only annotate. It fails on any other keyword so that a new one is
    /// noticed.
    fn valid(root: &Value, schema: &Value, v: &Value) -> bool {
        let Value::Object(s) = schema else {
            return schema == &Value::Bool(true);
        };
        for (k, rule) in s {
            let ok = match k.as_str() {
                "$ref" => {
                    let name = rule.as_str().unwrap().strip_prefix("#/$defs/").unwrap();
                    valid(root, &root["$defs"][name], v)
                }
                "type" => {
                    let types: Vec<&str> = match rule {
                        Value::String(t) => vec![t.as_str()],
                        Value::Array(a) => a.iter().map(|t| t.as_str().unwrap()).collect(),
                        _ => panic!("type {rule}"),
                    };
                    types.iter().any(|t| match *t {
                        "object" => v.is_object(),
                        "array" => v.is_array(),
                        "string" => v.is_string(),
                        "integer" => v.as_number().and_then(whole).is_some(),
                        "number" => v.is_number(),
                        "boolean" => v.is_boolean(),
                        "null" => v.is_null(),
                        other => panic!("type {other}"),
                    })
                }
                "minimum" => v
                    .as_number()
                    .is_none_or(|n| order(n, rule.as_number().unwrap()).is_ge()),
                "maximum" => v
                    .as_number()
                    .is_none_or(|n| order(n, rule.as_number().unwrap()).is_le()),
                "enum" => rule.as_array().unwrap().contains(v),
                "const" => rule == v,
                "oneOf" => {
                    rule.as_array()
                        .unwrap()
                        .iter()
                        .filter(|s| valid(root, s, v))
                        .count()
                        == 1
                }
                "anyOf" => rule.as_array().unwrap().iter().any(|s| valid(root, s, v)),
                "properties" => v.as_object().is_none_or(|o| {
                    o.iter()
                        .all(|(key, x)| rule.get(key).is_none_or(|ps| valid(root, ps, x)))
                }),
                "required" => v.as_object().is_none_or(|o| {
                    rule.as_array()
                        .unwrap()
                        .iter()
                        .all(|key| o.contains_key(key.as_str().unwrap()))
                }),
                "additionalProperties" => {
                    assert_eq!(rule, &Value::Bool(false));
                    v.as_object()
                        .is_none_or(|o| o.keys().all(|key| s["properties"].get(key).is_some()))
                }
                "items" => v
                    .as_array()
                    .is_none_or(|a| a.iter().all(|x| valid(root, rule, x))),
                "pattern" => v
                    .as_str()
                    .is_none_or(|t| regex::matches(rule.as_str().unwrap(), t)),
                "format" | "description" | "title" | "$schema" | "$defs" => true,
                other => panic!("keyword {other} is not handled by this test"),
            };
            if !ok {
                return false;
            }
        }
        true
    }

    fn sample() -> Value {
        serde_json::json!({
            "contract_version": "0.5",
            "at": 1000.5,
            "engine": {
                "state": "running", "run_id": "r1", "started_at": 900.0, "heartbeat_age_s": null,
                "lease": "held", "paused_reason": null,
                "stops": [{"scope": "card", "targets": ["C00001"], "since": 950.0}]
            },
            "modes": {
                "run_mode": "foreground", "judge_diversity": "cross_vendor",
                "approval_default": "auto", "locale": "ko", "onboarding_tier": 1,
                "human_reserve_pct": 20
            },
            "counters": {
                "merged_today": 3, "running": 2, "judging": 0, "merge_queue": 1, "held": 0,
                "waiting_human": 1
            },
            "limits": [
                {"account": "acct-a", "vendor": "anthropic", "used_pct": 42.0, "window": "weekly",
                 "resets_at": 5000.0, "source": "passive", "knowledge": "exact",
                 "observed_at": 990.0, "concurrency_cap": null},
                {"account": "acct-b", "vendor": "openai", "used_pct": null, "window": null,
                 "resets_at": null, "source": "none", "knowledge": "unknown",
                 "observed_at": null, "concurrency_cap": 1}
            ],
            "goals": [{"goal_id": "G1", "phase": "running", "playbook": "bugfix",
                       "cards_total": 5, "cards_merged": 2, "held": 0}],
            "todo": [
                {"item_id": "unhold:C00001", "kind": "unhold", "urgency": "decide_now",
                 "target": {"kind": "C", "id": "C00001"}},
                {"item_id": "lesson_suggest:K1", "kind": "lesson_suggest", "urgency": "fyi",
                 "target": null}
            ]
        })
    }

    /// Each change of the sample, and whether the decoder must take it.
    fn variants() -> Vec<(&'static str, Value, bool)> {
        let mut out = vec![("sample", sample(), true)];
        let mut add = |what, f: &dyn Fn(&mut Value), ok| {
            let mut v = sample();
            f(&mut v);
            out.push((what, v, ok));
        };
        add(
            "unknown top key",
            &|v| {
                v["extra"] = 1.into();
            },
            false,
        );
        add(
            "unknown nested key",
            &|v| {
                v["limits"][0]["extra"] = 1.into();
            },
            false,
        );
        add(
            "missing top key",
            &|v| {
                v.as_object_mut().unwrap().remove("todo");
            },
            false,
        );
        add(
            "missing nullable key",
            &|v| {
                v["engine"].as_object_mut().unwrap().remove("paused_reason");
            },
            false,
        );
        add(
            "missing nullable target",
            &|v| {
                v["todo"][1].as_object_mut().unwrap().remove("target");
            },
            false,
        );
        add(
            "unknown enum value",
            &|v| {
                v["engine"]["state"] = "zz".into();
            },
            false,
        );
        add(
            "unknown to-do kind",
            &|v| {
                v["todo"][0]["kind"] = "zz".into();
            },
            false,
        );
        add(
            "unknown id letter",
            &|v| {
                v["todo"][0]["target"]["kind"] = "Z".into();
            },
            false,
        );
        add(
            "card id padded past five digits",
            &|v| {
                v["todo"][0]["target"]["id"] = "C000001".into();
            },
            false,
        );
        add(
            "zero-padded goal id",
            &|v| {
                v["todo"][0]["target"] = serde_json::json!({"kind": "G", "id": "G01"});
            },
            false,
        );
        add(
            "canonical target id of another kind",
            &|v| {
                v["todo"][0]["target"] =
                    serde_json::json!({"kind": "M", "id": "M18446744073709551615"});
            },
            true,
        );
        add(
            "string for a number",
            &|v| {
                v["at"] = "1".into();
            },
            false,
        );
        add(
            "float for an integer",
            &|v| {
                v["counters"]["held"] = 1.5.into();
            },
            false,
        );
        add(
            "i64::MAX and i64::MIN",
            &|v| {
                v["counters"]["held"] = i64::MAX.into();
                v["counters"]["running"] = i64::MIN.into();
            },
            true,
        );
        add(
            "integer above i64::MAX",
            &|v| {
                v["counters"]["held"] = (i64::MAX as u64 + 1).into();
            },
            false,
        );
        add(
            "nullable integer above i64::MAX",
            &|v| {
                v["limits"][1]["concurrency_cap"] = u64::MAX.into();
            },
            false,
        );
        add(
            // serde_json reads -9223372036854775809 as the float -2^63, so the test goes further.
            "integer below i64::MIN",
            &|v| {
                v["goals"][0]["cards_total"] = (-1e19).into();
            },
            false,
        );
        add(
            "zero-fraction float above i64::MAX",
            &|v| {
                v["modes"]["onboarding_tier"] = 1e19.into();
            },
            false,
        );
        add(
            "null for a required value",
            &|v| {
                v["modes"]["locale"] = Value::Null;
            },
            false,
        );
        add(
            "integer for a float",
            &|v| {
                v["at"] = 1000.into();
            },
            true,
        );
        add(
            "null where allowed",
            &|v| {
                v["limits"][0]["used_pct"] = Value::Null;
            },
            true,
        );
        // `stalled` came after the contract was fixed (§27.1): the sample above has no such key.
        let stalled = |class: &str, reason: &str| {
            serde_json::json!([{"goal_id": "G1", "card_id": "C00001", "retry_at": null,
                "stall": {"class": class, "reason": reason, "blocked_by": "C00002"}}])
        };
        add(
            "stalled cards",
            &|v| {
                v["stalled"] = stalled("order", "dependency");
            },
            true,
        );
        add(
            "stalled as null",
            &|v| {
                v["stalled"] = Value::Null;
            },
            true,
        );
        add(
            "a stall class and reason of a later version",
            &|v| {
                v["stalled"] = stalled("weather", "rain_2");
            },
            true,
        );
        add(
            "a sentence for a stall reason",
            &|v| {
                v["stalled"] = stalled("order", "waits for C00002");
            },
            false,
        );
        add(
            "a stalled card without retry_at",
            &|v| {
                v["stalled"] = stalled("order", "dependency");
                v["stalled"][0].as_object_mut().unwrap().remove("retry_at");
            },
            false,
        );
        add(
            "no rows",
            &|v| {
                v["limits"] = serde_json::json!([]);
                v["goals"] = serde_json::json!([]);
            },
            true,
        );
        out
    }

    #[test]
    fn the_schema_and_the_decoder_agree_on_good_and_bad_status_json() {
        let schema: Value = serde_json::from_str(&super::generate()).unwrap();
        for (what, v, ok) in variants() {
            let decoded = serde_json::from_value::<orch_contract::StatusJson>(v.clone());
            assert_eq!(decoded.is_ok(), ok, "{what}: decoder {decoded:?}");
            assert_eq!(valid(&schema, &schema, &v), ok, "{what}: schema");
        }
    }

    /// What the schema takes and the decoder refuses: 2020-12 counts a number with a zero
    /// fraction as an integer and no keyword can tell `1.0` from `1`, while serde_json reads
    /// `1.0`, `1e2` and `-0` as floats, which an `i64` refuses. Change note
    /// `20261211-contract-strict.md`.
    #[test]
    fn the_schema_takes_zero_fraction_integers_that_the_decoder_refuses() {
        let schema: Value = serde_json::from_str(&super::generate()).unwrap();
        for (what, held) in [("1.0", "1.0"), ("1e2", "1e2"), ("-0", "-0")] {
            let mut v = sample();
            v["counters"]["held"] = serde_json::from_str(held).unwrap();
            assert!(
                v["counters"]["held"].is_f64(),
                "{what}: serde_json reads a float"
            );
            let decoded = serde_json::from_value::<orch_contract::StatusJson>(v.clone());
            assert!(decoded.is_err(), "{what}: decoder {decoded:?}");
            assert!(valid(&schema, &schema, &v), "{what}: schema");
        }
    }

    /// What the schema takes and the decoder refuses in `TargetRef.id`: the pattern bounds the
    /// digits, not the value, and does not tie the letter to `kind`. Change note
    /// `20261214-target-id-canonical.md`.
    #[test]
    fn the_schema_takes_target_ids_that_only_the_decoder_refuses() {
        let schema: Value = serde_json::from_str(&super::generate()).unwrap();
        for (what, target) in [
            (
                "a letter of another kind",
                serde_json::json!({"kind": "C", "id": "G1"}),
            ),
            (
                "20 digits above u64::MAX",
                serde_json::json!({"kind": "G", "id": "G99999999999999999999"}),
            ),
        ] {
            let mut v = sample();
            v["todo"][0]["target"] = target;
            let decoded = serde_json::from_value::<orch_contract::StatusJson>(v.clone());
            assert!(decoded.is_err(), "{what}: decoder {decoded:?}");
            assert!(valid(&schema, &schema, &v), "{what}: schema");
        }
    }

    /// Every integer of the schema carries the range of `i64`, the only integer type
    /// `StatusJson` reaches.
    #[test]
    fn every_integer_of_the_schema_has_the_i64_range() {
        fn walk(v: &Value, n: &mut usize) {
            match v {
                Value::Object(m) => {
                    let integer = match &m.get("type") {
                        Some(Value::String(t)) => t == "integer",
                        Some(Value::Array(ts)) => ts.iter().any(|t| t == "integer"),
                        _ => false,
                    };
                    if integer {
                        *n += 1;
                        assert_eq!(m["format"], "int64", "{v}");
                        assert_eq!(m["minimum"], i64::MIN, "{v}");
                        assert_eq!(m["maximum"], i64::MAX, "{v}");
                    }
                    m.values().for_each(|x| walk(x, n));
                }
                Value::Array(a) => a.iter().for_each(|x| walk(x, n)),
                _ => {}
            }
        }
        let mut n = 0;
        walk(&serde_json::from_str(&super::generate()).unwrap(), &mut n);
        assert!(n > 0, "the schema has integers");
    }

    #[test]
    fn every_enum_of_the_schema_lists_the_rust_values() {
        use orch_contract::*;
        let schema: Value = serde_json::from_str(&super::generate()).unwrap();
        let values = |name: &str| -> Vec<String> {
            let d = &schema["$defs"][name];
            let mut out: Vec<String> = Vec::new();
            if let Some(e) = d["enum"].as_array() {
                out.extend(e.iter().map(|x| x.as_str().unwrap().to_owned()));
            }
            for alt in d["oneOf"].as_array().into_iter().flatten() {
                match (&alt["const"], alt["enum"].as_array()) {
                    (Value::String(c), _) => out.push(c.clone()),
                    (_, Some(e)) => out.extend(e.iter().map(|x| x.as_str().unwrap().to_owned())),
                    _ => panic!("{name}: {alt}"),
                }
            }
            out.sort();
            out
        };
        fn rust<T: Copy>(all: &[T], s: fn(T) -> &'static str) -> Vec<String> {
            let mut v: Vec<String> = all.iter().map(|x| s(*x).to_owned()).collect();
            v.sort();
            v
        }
        assert_eq!(values("TodoKind"), rust(&TodoKind::ALL, TodoKind::as_str));
        assert_eq!(
            values("GoalPhase"),
            rust(&GoalPhase::ALL, GoalPhase::as_str)
        );
        assert_eq!(
            values("EngineState"),
            rust(&EngineState::ALL, EngineState::as_str)
        );
        assert_eq!(
            values("QuotaKnowledge"),
            rust(&QuotaKnowledge::ALL, QuotaKnowledge::as_str)
        );
        assert_eq!(
            values("QuotaSource"),
            rust(&QuotaSource::ALL, QuotaSource::as_str)
        );
        assert_eq!(
            values("PlaybookKind"),
            rust(&PlaybookKind::ALL, PlaybookKind::as_str)
        );
        assert_eq!(values("Urgency"), rust(&Urgency::ALL, Urgency::as_str));
        let mut letters: Vec<String> = ids::Kind::ALL
            .iter()
            .map(|k| k.letter().to_string())
            .collect();
        letters.sort();
        assert_eq!(values("Kind"), letters);
    }
}
