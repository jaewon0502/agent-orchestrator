//! Stored rows to engine types and back (`store.repo.spec_to_json`, `spec_from_dict`, the
//! row readers): the card spec is kept as the dict `dataclasses.asdict` gives, so a database
//! either program wrote reads the same.

use orch_store::canon::dumps;
use orch_store::read::{CardRow, GoalRow};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::criteria::{DoneCriterion, Expect};
use crate::model::{
    Acceptance, Card, CardSpec, Effect, Goal, GoalState, Size, kind_str, parse_kind,
};

/// A stored value this program cannot read back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    /// What was read: `card C00001`, `goal G1`.
    pub what: String,
    pub why: String,
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} unreadable: {}", self.what, self.why)
    }
}

impl std::error::Error for Unreadable {}

fn strs(v: &[String]) -> Value {
    Value::Array(v.iter().cloned().map(Value::String).collect())
}

pub(super) fn criterion_value(c: &DoneCriterion) -> Value {
    json!({
        "runner": c.runner,
        "argv": strs(&c.argv),
        "expect": {
            "tests_min": c.expect.tests_min,
            "failed": c.expect.failed,
            "skipped": c.expect.skipped,
        },
    })
}

/// `asdict(spec)`: the `cards.spec` column.
#[must_use]
pub fn spec_to_value(spec: &CardSpec) -> Value {
    let acceptance = spec.acceptance.as_ref().map_or(
        Value::Null,
        |a| json!({"card": a.card, "paths": strs(&a.paths), "test_ids": strs(&a.test_ids)}),
    );
    let proofs = spec.proofs.iter().map(|id| json!({"proof": id}));
    let criteria: Vec<Value> = spec
        .done_criteria
        .iter()
        .map(criterion_value)
        .chain(proofs)
        .collect();
    json!({
        "slug": spec.slug,
        "kind": kind_str(spec.kind),
        "title": spec.title,
        "instructions": spec.instructions,
        "depends_on": strs(&spec.depends_on),
        "owns_paths": strs(&spec.owns_paths),
        "acceptance": acceptance,
        "done_criteria": criteria,
        "size_planned": spec.size_planned.as_str(),
        "effect_request": spec.effect_request.as_str(),
        "untrusted_inputs": spec.untrusted_inputs,
        "timeout_min": spec.timeout_min,
        "context_files": strs(&spec.context_files),
        "milestone": spec.milestone,
        "artifact_out_est_gb": spec.artifact_out_est_gb,
        "input_refs": strs(&spec.input_refs),
        "end_to_end": spec.end_to_end,
    })
}

/// sha256 of the stored spec JSON (`store.card_spec_sha256`): the card-file part of a hold
/// fingerprint.
#[must_use]
pub fn spec_sha256(spec: &CardSpec) -> String {
    crate::hex::sha256(dumps(&spec_to_value(spec)))
}

fn text_list(v: &Value, key: &str) -> Result<Vec<String>, String> {
    v.as_array()
        .ok_or_else(|| format!("{key}: not a list"))?
        .iter()
        .map(|x| {
            x.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{key}: not text"))
        })
        .collect()
}

fn text(v: &Value, key: &str) -> Result<String, String> {
    v.as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{key}: not text"))
}

fn int(v: &Value, key: &str) -> Result<i64, String> {
    v.as_i64().ok_or_else(|| format!("{key}: not an integer"))
}

pub(crate) fn criterion(v: &Value) -> Result<DoneCriterion, String> {
    let get = |k: &str| v.get(k).ok_or_else(|| format!("done_criteria: no {k}"));
    let mut expect = Expect {
        tests_min: 1,
        failed: 0,
        skipped: 0,
    };
    if let Some(e) = v.get("expect") {
        if let Some(n) = e.get("tests_min") {
            expect.tests_min = int(n, "tests_min")?;
        }
        if let Some(n) = e.get("failed") {
            expect.failed = int(n, "failed")?;
        }
        if let Some(n) = e.get("skipped") {
            expect.skipped = int(n, "skipped")?;
        }
    }
    Ok(DoneCriterion {
        runner: text(get("runner")?, "runner")?,
        argv: text_list(get("argv")?, "argv")?,
        expect,
    })
}

/// `spec_from_dict`: missing keys take the defaults.
///
/// # Errors
/// A key of the wrong shape, or an unknown kind, size or effect.
pub fn spec_from_value(v: &Value) -> Result<CardSpec, String> {
    let obj = v.as_object().ok_or("spec: not an object")?;
    let need = |k: &str| obj.get(k).ok_or_else(|| format!("spec: no {k}"));
    let kind = text(need("kind")?, "kind")?;
    let mut spec = CardSpec::new(
        &text(need("slug")?, "slug")?,
        parse_kind(&kind).ok_or_else(|| format!("kind: {kind}"))?,
        &text(need("title")?, "title")?,
        &text(need("instructions")?, "instructions")?,
    );
    for (key, val) in obj {
        match key.as_str() {
            "depends_on" => spec.depends_on = text_list(val, key)?,
            "owns_paths" => spec.owns_paths = text_list(val, key)?,
            "acceptance" if val.is_null() => spec.acceptance = None,
            "acceptance" => {
                let field = |k: &str| val.get(k).ok_or_else(|| format!("acceptance: no {k}"));
                spec.acceptance = Some(Acceptance {
                    card: text(field("card")?, "acceptance.card")?,
                    paths: text_list(field("paths")?, "acceptance.paths")?,
                    test_ids: text_list(field("test_ids")?, "acceptance.test_ids")?,
                });
            }
            "done_criteria" => {
                for item in val.as_array().ok_or("done_criteria: not a list")? {
                    match item.get("proof") {
                        Some(id) => spec.proofs.push(text(id, key)?),
                        None => spec.done_criteria.push(criterion(item)?),
                    }
                }
            }
            "size_planned" => {
                let t = text(val, key)?;
                spec.size_planned = Size::parse(&t).ok_or_else(|| format!("size: {t}"))?;
            }
            "effect_request" => {
                let t = text(val, key)?;
                spec.effect_request = Effect::parse(&t).ok_or_else(|| format!("effect: {t}"))?;
            }
            "untrusted_inputs" => {
                spec.untrusted_inputs = val.as_bool().ok_or("untrusted_inputs: not a bool")?;
            }
            "timeout_min" => spec.timeout_min = int(val, key)?,
            "context_files" => spec.context_files = text_list(val, key)?,
            "milestone" => spec.milestone = val.as_str().map(str::to_owned),
            "artifact_out_est_gb" => spec.artifact_out_est_gb = val.as_f64(),
            "input_refs" => spec.input_refs = text_list(val, key)?,
            "end_to_end" => spec.end_to_end = val.as_bool().ok_or("end_to_end: not a bool")?,
            _ => {}
        }
    }
    Ok(spec)
}

/// The text a serde enum is stored as (`CardState`, `HoldKind`).
///
/// # Panics
/// Never for the unit enums of `orch_contract::shared`.
#[must_use]
pub fn enum_text<T: Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        other => panic!("not a text enum: {other:?}"),
    }
}

/// A serde enum from its stored text; `None` for one this program does not know.
#[must_use]
pub fn enum_from<T: DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_value(Value::String(text.to_owned())).ok()
}

/// A stored card.
///
/// # Errors
/// [`Unreadable`] for a spec or state this program cannot read.
pub fn card_from_row(row: &CardRow) -> Result<Card, Unreadable> {
    let bad = |why: String| Unreadable {
        what: format!("card {}", row.id),
        why,
    };
    let spec = spec_from_value(&row.spec).map_err(bad)?;
    let state = enum_from(&row.state).ok_or_else(|| bad(format!("state {}", row.state)))?;
    let mut card = Card::new(
        &row.id,
        &row.goal_id,
        &row.repo_id,
        &row.lineage_id,
        spec,
        state,
    );
    card.acceptance_ref.clone_from(&row.acceptance_ref);
    card.acceptance_hashes.clone_from(&row.acceptance_hashes);
    card.hold_reason.clone_from(&row.hold_reason);
    card.created_at = row.created_at;
    card.hold_kind = row.hold_kind.as_deref().and_then(enum_from);
    Ok(card)
}

/// A stored goal.
///
/// # Errors
/// [`Unreadable`] for a state or effect this program cannot read.
pub fn goal_from_row(row: &GoalRow) -> Result<Goal, Unreadable> {
    let bad = |why: String| Unreadable {
        what: format!("goal {}", row.id),
        why,
    };
    let state = GoalState::parse(&row.state).ok_or_else(|| bad(format!("state {}", row.state)))?;
    let mut goal = Goal::new(&row.id, &row.repo_id, &row.prompt, state);
    goal.milestone.clone_from(&row.milestone);
    goal.allowed_effects = row
        .allowed_effects
        .iter()
        .map(|e| Effect::parse(e).ok_or_else(|| bad(format!("effect {e}"))))
        .collect::<Result<_, _>>()?;
    goal.created_at = row.created_at;
    Ok(goal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CardKind;

    #[test]
    fn a_spec_reads_back_as_written() {
        let mut spec = CardSpec::new("s", CardKind::Build, "t", "do it");
        spec.owns_paths = vec!["src/a.py".into()];
        spec.acceptance = Some(Acceptance {
            card: "C00001".into(),
            paths: vec!["tests/a/**".into()],
            test_ids: vec!["tests/a/test_a.py::test_x".into()],
        });
        spec.done_criteria = vec![DoneCriterion {
            runner: "pytest".into(),
            argv: vec!["pytest".into(), "tests/a".into()],
            expect: Expect {
                tests_min: 2,
                failed: 0,
                skipped: 1,
            },
        }];
        spec.proofs = vec!["m1-cli-1".into()];
        spec.artifact_out_est_gb = Some(1.5);
        spec.milestone = Some("m1".into());
        let back = spec_from_value(&spec_to_value(&spec)).expect("reads back");
        assert_eq!(back, spec);
        assert_eq!(spec_sha256(&back), spec_sha256(&spec));
        assert_eq!(spec_sha256(&spec).len(), 64);
    }

    /// The form of a check in a folder (change note `20261226-part-folders.md`). A reader that
    /// does not know it ignores keys it does not know, so a `cwd` beside `runner` would run at the
    /// top: inside `part` the reader finds no `runner` and refuses the card.
    #[test]
    fn a_check_in_a_folder_is_refused_and_never_read_as_one_at_the_top() {
        let expect = json!({"tests_min": 1, "failed": 0, "skipped": 0});
        let part = json!({"cwd": "web", "runner": "vitest", "argv": ["npx", "vitest", "run"]});
        let folder = json!({"part": part, "expect": expect});
        let top = json!({"runner": "pytest", "argv": ["pytest"], "expect": expect});
        assert!(criterion(&top).is_ok());
        assert_eq!(criterion(&folder).unwrap_err(), "done_criteria: no runner");
        let card = |criteria: &Value| {
            json!({"slug": "s", "kind": "chore", "title": "t", "instructions": "i",
                "owns_paths": ["web/a.ts"], "done_criteria": criteria})
        };
        assert!(spec_from_value(&card(&json!([top]))).is_ok());
        assert!(spec_from_value(&card(&json!([top, folder]))).is_err());
        // Nor by the reader of a card file.
        let file =
            |criteria: Value| crate::cards::parse_cards(&json!([card(&criteria)]).to_string());
        assert!(file(json!([top])).is_ok());
        assert!(file(json!([top, folder])).is_err());
        // `repo:<id>:full_test` of more than one suite is a list, which is no check either.
        assert!(criterion(&json!([top])).is_err());
        assert!(criterion(&json!([folder])).is_err());
    }

    #[test]
    fn missing_keys_take_the_defaults() {
        let v = json!({"slug": "s", "kind": "chore", "title": "t", "instructions": "i"});
        let spec = spec_from_value(&v).expect("reads");
        assert_eq!(spec, CardSpec::new("s", CardKind::Chore, "t", "i"));
        assert!(
            spec_from_value(
                &json!({"slug": "s", "kind": "nope", "title": "t", "instructions": "i"})
            )
            .is_err()
        );
    }
}
