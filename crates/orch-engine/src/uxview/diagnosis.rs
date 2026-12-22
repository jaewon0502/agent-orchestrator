//! Failure diagnosis synthesis for held cards (DESIGN.md §25.5, §27.10, U26, U54).
//!
//! Turns a held card's attempts, judge notes, diff, log tail, candidate routes, and
//! dependent count into a [`FailureDiagnosis`] whose structured 3-line summary,
//! unseen-vendor route recommendation (`U26`), repeated-gate notice (`U54`), and typed
//! recovery menu satisfy every invariant checked by `orch-tui` (`link::diagnosis`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use orch_contract::ids::{Kind, parse_id};
use orch_contract::{
    ActionKind, ActionSpec, AttemptBrief, AttemptMode, ChoiceOption, DiffView, DisplayText,
    FailureDiagnosis, HoldKind, JudgeDiversity, MessageKey, MessageRef, ModelConfidence, ModelInfo,
    Outcome, ParamSpec, PlainMessageRef, PremiseReport, RouteOption, Scalar, TextOrigin,
    VerdictValue,
};
use orch_store::read::{self, CardFilter};
use orch_store::{Connection, StoreError};
use serde_json::Value;

use super::shown;
use crate::diff::valid_relative_path;

/// Inputs needed to synthesize one [`FailureDiagnosis`] for a held card.
#[derive(Clone, Debug)]
pub struct DiagnosisInputs {
    pub card_id: String,
    pub lineage_id: String,
    pub lineage_slug: String,
    pub hold_kind: HoldKind,
    pub strikes: i64,
    pub attempts: Vec<AttemptBrief>,
    /// Primary judge finding category per `attempt_id` (e.g., `"missing_error_handling"`),
    /// used by `detect_same_gate` (U54) because `AttemptBrief` does not carry finding categories.
    pub verdict_finding_kinds: BTreeMap<String, String>,
    pub judge_notes: Vec<String>,
    /// Number of judge findings recorded on the latest judged attempt, if known.
    pub latest_verdict_findings: i64,
    pub diff: DiffView,
    /// Number of protected-file edits detected in the diff.
    pub protected_edits: i64,
    pub log_tail: Vec<String>,
    pub routes: Vec<RouteOption>,
    pub blocked_dependents: i64,
    pub premise_report: Option<PremiseReport>,
}

/// Build a contract [`RouteOption`] for `(offering_id, vendor)`.
#[must_use]
pub fn route_option(offering_id: impl Into<String>, vendor: impl Into<String>) -> RouteOption {
    let offering_id = offering_id.into();
    let vendor = vendor.into();
    let mut args = BTreeMap::new();
    args.insert("offering_id".to_owned(), Scalar::Str(offering_id.clone()));
    args.insert("vendor".to_owned(), Scalar::Str(vendor.clone()));
    RouteOption {
        offering_id,
        vendor,
        label: MessageRef {
            key: MessageKey::DiagnosisRouteOption,
            args,
            text_args: BTreeMap::new(),
        },
    }
}

/// Recommend the first candidate route whose vendor has not been tried yet on this card
/// (DESIGN.md §27.14, U26).
#[must_use]
pub fn recommend_route(
    routes: &[RouteOption],
    attempts: &[AttemptBrief],
) -> (Option<RouteOption>, Option<MessageRef>) {
    let tried: HashSet<&str> = attempts.iter().map(|a| a.model.vendor.as_str()).collect();
    let Some(pick) = routes.iter().find(|r| !tried.contains(r.vendor.as_str())) else {
        return (None, None);
    };
    let mut args = BTreeMap::new();
    args.insert("vendor".to_owned(), Scalar::Str(pick.vendor.clone()));
    (
        Some(pick.clone()),
        Some(MessageRef {
            key: MessageKey::DiagnosisRecommendVendorUntried,
            args,
            text_args: BTreeMap::new(),
        }),
    )
}

/// Detect when the trailing worker attempts failed at the exact same gate (`times >= 2`, U54).
///
/// Trailing [`AttemptMode::PremiseReview`] attempts are ignored so a premise review triggered by
/// two identical gate failures still surfaces the repeated-gate notice. Non-failing attempts
/// (`Succeeded` / `NegativeResult`, e.g., an uncounted `blocked` report) break a failure streak.
///
/// For judge `FAIL` streaks, `verdict_finding_kinds` supplies each `attempt_id`'s primary finding
/// category; consecutive `FAIL` attempts only count as the same gate when both carry the exact
/// same non-empty category (never assumed when evidence is absent or differs).
#[must_use]
pub fn detect_same_gate(
    attempts: &[AttemptBrief],
    verdict_finding_kinds: &BTreeMap<String, String>,
) -> Option<MessageRef> {
    let worker_attempts: Vec<&AttemptBrief> = attempts
        .iter()
        .filter(|a| a.mode != AttemptMode::PremiseReview)
        .collect();
    let last = *worker_attempts.last()?;
    if matches!(last.outcome, Outcome::Succeeded | Outcome::NegativeResult) {
        return None;
    }
    if let Some(stage) = last.check_stage.as_deref() {
        let last_failed_test = last.failed_tests.first().map(|t| t.text.as_str());
        let times = worker_attempts
            .iter()
            .rev()
            .take_while(|a| {
                !matches!(a.outcome, Outcome::Succeeded | Outcome::NegativeResult)
                    && a.check_stage.as_deref() == Some(stage)
                    && (!matches!(stage, "acceptance" | "full_test")
                        || a.failed_tests.first().map(|t| t.text.as_str()) == last_failed_test)
            })
            .count();
        if times >= 2 {
            let times_i64 = i64::try_from(times).unwrap_or(i64::MAX);
            return match stage {
                "acceptance" => {
                    let test = last
                        .failed_tests
                        .first()
                        .cloned()
                        .unwrap_or_else(|| shown("", TextOrigin::Worker));
                    Some(msg(
                        MessageKey::DiagnosisSameGateAcceptance,
                        &[("times", Scalar::Int(times_i64))],
                        vec![("failed_test", test)],
                    ))
                }
                "full_test" => {
                    let test = last
                        .failed_tests
                        .first()
                        .cloned()
                        .unwrap_or_else(|| shown("", TextOrigin::Worker));
                    Some(msg(
                        MessageKey::DiagnosisSameGateFullTest,
                        &[("times", Scalar::Int(times_i64))],
                        vec![("failed_test", test)],
                    ))
                }
                other => Some(msg(
                    MessageKey::DiagnosisSameGateCheck,
                    &[
                        ("check_id", Scalar::Str(other.to_owned())),
                        ("times", Scalar::Int(times_i64)),
                    ],
                    Vec::new(),
                )),
            };
        }
    }
    if last.verdict == Some(VerdictValue::Fail)
        && let Some(kind) = verdict_finding_kinds
            .get(&last.attempt_id)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    {
        let times = worker_attempts
            .iter()
            .rev()
            .take_while(|a| {
                !matches!(a.outcome, Outcome::Succeeded | Outcome::NegativeResult)
                    && a.verdict == Some(VerdictValue::Fail)
                    && verdict_finding_kinds.get(&a.attempt_id).map(|s| s.trim()) == Some(kind)
            })
            .count();
        if times >= 2 {
            let times_i64 = i64::try_from(times).unwrap_or(i64::MAX);
            return Some(msg(
                MessageKey::DiagnosisSameGateVerdict,
                &[
                    ("finding", Scalar::Str(kind.to_owned())),
                    ("times", Scalar::Int(times_i64)),
                ],
                Vec::new(),
            ));
        }
    }
    None
}

/// Build the typed recovery action menu for a held card (`hold_three_strikes.json`,
/// `s4_premise_review.json`, DESIGN.md §27.5).
#[must_use]
pub fn diagnosis_actions(
    routes: &[RouteOption],
    premise_report: Option<&PremiseReport>,
) -> Vec<ActionSpec> {
    let mut actions = Vec::new();
    if premise_report.is_some_and(|p| p.replan.is_some()) {
        actions.push(ActionSpec {
            action: Some(ActionKind::HoldAcceptReplan),
            query: None,
            copy: None,
            key: "enter".to_owned(),
            label: plain(MessageKey::ActionHoldAcceptReplanLabel),
            human_only: true,
            needs_confirm: true,
            destructive: false,
            params: Vec::new(),
        });
    }
    actions.push(ActionSpec {
        action: Some(ActionKind::HoldRetryHint),
        query: None,
        copy: None,
        key: "1".to_owned(),
        label: plain(MessageKey::ActionHoldRetryHintLabel),
        human_only: true,
        needs_confirm: true,
        destructive: false,
        params: vec![ParamSpec {
            name: "hint".to_owned(),
            r#type: "text".to_owned(),
            required: true,
            max_len: Some(2000),
            choices: Vec::new(),
        }],
    });
    if !routes.is_empty() {
        let choices = routes
            .iter()
            .map(|r| ChoiceOption {
                value: r.offering_id.clone(),
                label: PlainMessageRef {
                    key: r.label.key,
                    args: r.label.args.clone(),
                },
            })
            .collect();
        actions.push(ActionSpec {
            action: Some(ActionKind::HoldRetryRoute),
            query: None,
            copy: None,
            key: "2".to_owned(),
            label: plain(MessageKey::ActionHoldRetryRouteLabel),
            human_only: true,
            needs_confirm: true,
            destructive: false,
            params: vec![ParamSpec {
                name: "offering_id".to_owned(),
                r#type: "choice".to_owned(),
                required: true,
                max_len: None,
                choices,
            }],
        });
    }
    actions.push(ActionSpec {
        action: Some(ActionKind::HoldEditCard),
        query: None,
        copy: None,
        key: "3".to_owned(),
        label: plain(MessageKey::ActionHoldEditCardLabel),
        human_only: true,
        needs_confirm: true,
        destructive: false,
        params: vec![ParamSpec {
            name: "card_json".to_owned(),
            r#type: "text".to_owned(),
            required: true,
            max_len: None,
            choices: Vec::new(),
        }],
    });
    actions.push(ActionSpec {
        action: Some(ActionKind::HoldSkipCard),
        query: None,
        copy: None,
        key: "3".to_owned(),
        label: plain(MessageKey::ActionHoldSkipCardLabel),
        human_only: false,
        needs_confirm: true,
        destructive: true,
        params: Vec::new(),
    });
    actions.push(ActionSpec {
        action: Some(ActionKind::HoldOpenWorkspace),
        query: None,
        copy: None,
        key: "4".to_owned(),
        label: plain(MessageKey::ActionHoldOpenWorkspaceLabel),
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    });
    actions.push(ActionSpec {
        action: Some(ActionKind::HoldWorkspaceDone),
        query: None,
        copy: None,
        key: "4".to_owned(),
        label: plain(MessageKey::ActionHoldWorkspaceDoneLabel),
        human_only: true,
        needs_confirm: true,
        destructive: false,
        params: Vec::new(),
    });
    actions.push(ActionSpec {
        action: Some(ActionKind::HoldAskAi),
        query: None,
        copy: None,
        key: "5".to_owned(),
        label: plain(MessageKey::ActionHoldAskAiLabel),
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    });
    actions
}

/// Synthesize a complete [`FailureDiagnosis`] from [`DiagnosisInputs`].
#[must_use]
pub fn failure_diagnosis(inputs: DiagnosisInputs) -> FailureDiagnosis {
    let summary = build_summary(
        inputs.hold_kind,
        &inputs.attempts,
        inputs.latest_verdict_findings.max(0),
        i64::try_from(inputs.diff.files.len()).unwrap_or(i64::MAX),
        inputs.protected_edits.max(0),
        inputs.premise_report.as_ref(),
    );
    let judge_notes = inputs
        .judge_notes
        .iter()
        .map(|note| shown(note, TextOrigin::Model))
        .collect();
    let log_tail = inputs
        .log_tail
        .iter()
        .map(|line| shown(line, TextOrigin::Worker))
        .collect();
    let (recommended_route, recommended_reason) = recommend_route(&inputs.routes, &inputs.attempts);
    let same_gate = detect_same_gate(&inputs.attempts, &inputs.verdict_finding_kinds);
    let actions = diagnosis_actions(&inputs.routes, inputs.premise_report.as_ref());

    FailureDiagnosis {
        card_id: inputs.card_id,
        lineage_id: inputs.lineage_id,
        lineage_name: shown(&inputs.lineage_slug, TextOrigin::Model),
        hold_kind: inputs.hold_kind,
        strikes: inputs.strikes.max(0),
        summary,
        judge_notes,
        attempts: inputs.attempts,
        diff: inputs.diff,
        log_tail,
        routes: inputs.routes,
        actions,
        blocked_dependents: inputs.blocked_dependents.max(0),
        recommended_route,
        recommended_reason,
        premise_report: inputs.premise_report,
        same_gate,
    }
}

/// Count unfinished cards in the same goal that directly or transitively depend on `card_id`
/// through unfinished intermediate cards (§27.14).
///
/// # Errors
/// Propagates SQLite database errors.
pub fn blocked_dependents(conn: &Connection, card_id: &str) -> Result<i64, StoreError> {
    let Some(card) = read::get_card(conn, card_id)? else {
        return Ok(0);
    };
    let siblings = read::list_cards(
        conn,
        CardFilter {
            goal_id: Some(&card.goal_id),
            ..CardFilter::default()
        },
    )?;
    let unfinished: HashMap<&str, ()> = siblings
        .iter()
        .filter(|other| {
            other.id != card_id && !matches!(other.state.as_str(), "merged" | "cancelled")
        })
        .map(|other| (other.id.as_str(), ()))
        .collect();
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    queue.push_back(card_id.to_owned());
    while let Some(blocker) = queue.pop_front() {
        for dep_id in read::card_dependents(conn, &blocker)? {
            if unfinished.contains_key(dep_id.as_str()) && visited.insert(dep_id.clone()) {
                queue.push_back(dep_id);
            }
        }
    }
    Ok(i64::try_from(visited.len()).unwrap_or(i64::MAX))
}

fn parse_json_enum<T: serde::de::DeserializeOwned>(raw: &str) -> Option<T> {
    serde_json::from_value(Value::String(raw.to_owned())).ok()
}

struct OfferingMeta {
    harness: String,
    model_alias: String,
    model: String,
    effort: Option<String>,
    model_vendor: String,
}

fn load_offerings_map(conn: &Connection) -> Result<HashMap<String, OfferingMeta>, StoreError> {
    let mut stmt = conn
        .prepare("SELECT id, harness, model_alias, model, effort, model_vendor FROM offerings")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            OfferingMeta {
                harness: r.get(1)?,
                model_alias: r.get(2)?,
                model: r.get(3)?,
                effort: r.get(4)?,
                model_vendor: r.get(5)?,
            },
        ))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (id, meta) = row?;
        map.insert(id, meta);
    }
    Ok(map)
}

fn infer_vendor_harness(offering_id: &str, routes: &[RouteOption]) -> (String, String) {
    let first_seg = offering_id
        .split(['.', ':', '/', '-'])
        .next()
        .filter(|s| !s.is_empty());
    if let Some(route) = routes.iter().find(|r| r.offering_id == offering_id) {
        let harness = first_seg.unwrap_or("worker").to_owned();
        return (route.vendor.clone(), harness);
    }
    let lower = offering_id.to_ascii_lowercase();
    if lower.starts_with("claude") || lower.starts_with("anthropic") {
        ("anthropic".to_owned(), "claude".to_owned())
    } else if lower.starts_with("codex") || lower.starts_with("openai") {
        ("openai".to_owned(), "codex".to_owned())
    } else if lower.starts_with("gemini") || lower.starts_with("agy") || lower.starts_with("google")
    {
        ("google".to_owned(), "gemini".to_owned())
    } else {
        let tok = first_seg.unwrap_or("unknown");
        (tok.to_owned(), tok.to_owned())
    }
}

fn model_info_for_attempt(
    offering_id: &str,
    offering: Option<&OfferingMeta>,
    reported: Option<String>,
    served: Option<String>,
    routes: &[RouteOption],
) -> ModelInfo {
    let (vendor, harness, alias, requested, effort) = if let Some(off) = offering {
        (
            off.model_vendor.clone(),
            off.harness.clone(),
            (!off.model_alias.trim().is_empty()).then(|| off.model_alias.clone()),
            (!off.model.trim().is_empty()).then(|| off.model.clone()),
            off.effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        )
    } else {
        let (v, h) = infer_vendor_harness(offering_id, routes);
        (v, h, None, None, None)
    };
    let reported_clean = reported
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let served_vec: Vec<String> = served
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let confidence = if !served_vec.is_empty() {
        ModelConfidence::ServedConfirmed
    } else if reported_clean.is_some() {
        ModelConfidence::CliReported
    } else if requested.is_some() {
        ModelConfidence::Requested
    } else {
        ModelConfidence::Unknown
    };
    let mismatch = match requested.as_deref() {
        Some(req_model) if !served_vec.is_empty() => served_vec.iter().any(|s| s != req_model),
        _ => false,
    };
    ModelInfo {
        harness,
        cli_version: None,
        vendor,
        alias,
        requested,
        reported: reported_clean,
        served: served_vec,
        confidence,
        effort,
        mismatch,
    }
}

fn load_attempt_v4_meta(
    conn: &Connection,
    attempt_id: &str,
    has_v4: bool,
) -> (AttemptMode, Option<String>, Option<PremiseReport>) {
    if !has_v4 {
        return (AttemptMode::Normal, None, None);
    }
    let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT mode, reported_model, premise_json FROM attempts WHERE id = ?1",
            [attempt_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let Some((mode_raw, reported, premise_raw)) = row else {
        return (AttemptMode::Normal, None, None);
    };
    let mode = mode_raw
        .as_deref()
        .and_then(parse_json_enum)
        .unwrap_or(AttemptMode::Normal);
    let premise = premise_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str::<PremiseReport>(raw).ok());
    (mode, reported, premise)
}

/// The strike of an attempt: what failed after its CLI had ended well.
struct CountedFailure {
    reason: String,
    tests: Vec<String>,
    /// The judge failed this change, now or when an earlier attempt made the same one.
    judged: bool,
    judged_attempt: Option<String>,
}

fn counted_failure(
    conn: &Connection,
    attempt_id: &str,
) -> Result<Option<CountedFailure>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT s.reason, s.test_ids, s.verdict_id IS NOT NULL, v.attempt_id \
         FROM lineage_strikes s LEFT JOIN verdicts v ON v.id = s.verdict_id \
         WHERE s.attempt_id = ?1 ORDER BY s.id DESC LIMIT 1",
    )?;
    let mut rows = stmt.query([attempt_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let tests: Option<String> = row.get(1)?;
    Ok(Some(CountedFailure {
        reason: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
        tests: tests
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default(),
        judged: row.get(2)?,
        judged_attempt: row.get(3)?,
    }))
}

/// The stage at which the last check of an attempt failed.
fn failed_check(conn: &Connection, attempt_id: &str) -> Result<Option<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT outcome, report FROM check_results \
         WHERE attempt_id = ?1 AND purpose = 'attempt' ORDER BY checked_at DESC, id DESC LIMIT 1",
    )?;
    let mut rows = stmt.query([attempt_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let (outcome, report): (String, Option<String>) = (row.get(0)?, row.get(1)?);
    if outcome != "fail" {
        return Ok(None);
    }
    let report: Option<Value> = report.and_then(|r| serde_json::from_str(&r).ok());
    let stage = report.as_ref().and_then(|r| r["stage"].as_str());
    Ok(stage.filter(|s| !s.is_empty()).map(str::to_owned))
}

struct VerdictSummary {
    verdict: Option<VerdictValue>,
    verdict_model: Option<ModelInfo>,
    diversity: Option<JudgeDiversity>,
    finding_kind: Option<String>,
    notes: Vec<String>,
    findings_count: i64,
}

fn load_latest_verdict(
    conn: &Connection,
    attempt_id: &str,
    offerings: &HashMap<String, OfferingMeta>,
    routes: &[RouteOption],
) -> Result<Option<VerdictSummary>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT verifier_offering, served_model, diversity, verdict, findings \
         FROM verdicts \
         WHERE attempt_id = ?1 \
         ORDER BY created_at DESC, rowid DESC \
         LIMIT 1",
    )?;
    let mut rows = stmt.query([attempt_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let verifier_offering: String = row.get(0)?;
    let served_model: Option<String> = row.get(1)?;
    let diversity_raw: String = row.get(2)?;
    let verdict_raw: String = row.get(3)?;
    let findings_raw: String = row.get(4)?;

    let verdict = parse_json_enum::<VerdictValue>(&verdict_raw);
    let diversity = parse_json_enum::<JudgeDiversity>(&diversity_raw);
    let verdict_model = Some(model_info_for_attempt(
        &verifier_offering,
        offerings.get(&verifier_offering),
        None,
        served_model,
        routes,
    ));

    let mut notes = Vec::new();
    let mut finding_kind = None;
    let mut findings_count = 0i64;
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&findings_raw) {
        findings_count = i64::try_from(items.len()).unwrap_or(i64::MAX);
        for item in items {
            match item {
                Value::String(text) => {
                    if !text.trim().is_empty() {
                        notes.push(text);
                    }
                }
                Value::Object(map) => {
                    if finding_kind.is_none() {
                        finding_kind = ["kind", "category", "code", "rule_id"]
                            .into_iter()
                            .find_map(|k| map.get(k).and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                    }
                    if let Some(note) = ["text", "message", "summary", "detail", "reason"]
                        .into_iter()
                        .find_map(|k| map.get(k).and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        notes.push(note.to_owned());
                    }
                }
                _ => {}
            }
        }
    }

    Ok(Some(VerdictSummary {
        verdict,
        verdict_model,
        diversity,
        finding_kind,
        notes,
        findings_count,
    }))
}

/// Synthesize a [`FailureDiagnosis`] directly from SQLite for a held card
/// (`ux_query("diagnosis", {card_id})`). Returns `Ok(None)` when the card does not exist or is
/// not currently `held`.
///
/// # Errors
/// Propagates SQLite errors.
pub fn load_diagnosis(
    conn: &Connection,
    card_id: &str,
    diff: Option<DiffView>,
    routes: Vec<RouteOption>,
) -> Result<Option<FailureDiagnosis>, StoreError> {
    let Some(card) = read::get_card(conn, card_id)? else {
        return Ok(None);
    };
    if card.state != "held" {
        return Ok(None);
    }
    let lineage = read::get_lineage(conn, &card.lineage_id)?;
    let hold_kind = match card.hold_kind.as_deref().and_then(parse_json_enum) {
        Some(kind) => kind,
        None if lineage.as_ref().is_some_and(|l| l.held) => HoldKind::Strikes,
        None => HoldKind::CardProblem,
    };
    let strikes = lineage.as_ref().map_or(0, |l| l.strikes);
    let has_v4 = orch_store::user_version(conn)? >= 4;
    let offerings = load_offerings_map(conn)?;

    let raw_attempts = read::list_attempts_for_card(conn, card_id)?;
    let mut attempts = Vec::with_capacity(raw_attempts.len());
    let mut verdict_finding_kinds = BTreeMap::new();
    let mut judge_notes = Vec::new();
    let mut latest_verdict_findings = 0i64;
    let mut log_tail = Vec::new();
    let mut premise_report = None;
    let mut fallback_base_short = None;

    for row in &raw_attempts {
        if fallback_base_short.is_none() && !row.base_sha.trim().is_empty() {
            fallback_base_short = Some(row.base_sha.chars().take(7).collect::<String>());
        }
        let (mode, reported, premise) = load_attempt_v4_meta(conn, &row.id, has_v4);
        if let Some(p) = premise
            && p.card_id == card_id
        {
            premise_report = Some(p);
        }
        let failure = counted_failure(conn, &row.id)?;
        let mut verdict_info = load_latest_verdict(conn, &row.id, &offerings, &routes)?;
        // A change that repeats a failed one is not judged again: the strike names that verdict.
        if verdict_info.is_none()
            && let Some(judged) = failure.as_ref().and_then(|f| f.judged_attempt.as_deref())
        {
            verdict_info = load_latest_verdict(conn, judged, &offerings, &routes)?;
            if let Some(v) = &mut verdict_info {
                v.notes.clear();
            }
        }
        if let Some(v) = &verdict_info {
            if let Some(kind) = &v.finding_kind {
                verdict_finding_kinds.insert(row.id.clone(), kind.clone());
            }
            judge_notes.extend(v.notes.iter().cloned());
            latest_verdict_findings = v.findings_count;
        }
        if let Some(reason) = row
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            log_tail.push(reason.to_owned());
        }
        let outcome = row
            .outcome
            .as_deref()
            .and_then(parse_json_enum)
            .unwrap_or(Outcome::TaskFail);
        // The row says how the CLI ended. What failed after that is in the check result, the
        // verdict and the strike.
        let failed_check = failed_check(conn, &row.id)?;
        let outcome = match (&failure, outcome) {
            (Some(_), Outcome::Succeeded) if failed_check.is_some() => Outcome::TaskFail,
            (Some(f), Outcome::Succeeded) if f.judged => Outcome::VerifierFail,
            (_, outcome) => outcome,
        };
        if failed_check.is_some()
            && let Some(f) = &failure
        {
            log_tail.extend(f.reason.lines().map(str::to_owned));
        }
        let duration_s = match row.ended_at {
            Some(end) if end.is_finite() && row.started_at.is_finite() && end >= row.started_at => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    (end - row.started_at).round() as u64
                }
            }
            _ => 0,
        };
        let check_stage = if !matches!(outcome, Outcome::Succeeded | Outcome::NegativeResult) {
            row.reason
                .as_deref()
                .and_then(|r| r.split([':', ' ']).next())
                .map(str::trim)
                .filter(|s| {
                    matches!(
                        *s,
                        "acceptance"
                            | "full_test"
                            | "lint"
                            | "typecheck"
                            | "import_boundary"
                            | "unused"
                            | "scope"
                            | "proof"
                    )
                })
                .map(str::to_owned)
        } else {
            None
        }
        .or(failed_check);
        // The strike keeps the acceptance tests of the card, not which of the others failed.
        let failed_tests = match (check_stage.as_deref(), &failure) {
            (Some("acceptance"), Some(f)) => f.tests.clone(),
            _ => Vec::new(),
        };
        attempts.push(AttemptBrief {
            attempt_id: row.id.clone(),
            route: row.offering_id.clone(),
            model: model_info_for_attempt(
                &row.offering_id,
                offerings.get(&row.offering_id),
                reported,
                row.served_model.clone(),
                &routes,
            ),
            outcome,
            check_stage,
            failed_tests: failed_tests
                .iter()
                .map(|t| shown(t, TextOrigin::Worker))
                .collect(),
            verdict: verdict_info.as_ref().and_then(|v| v.verdict),
            verdict_model: verdict_info.as_ref().and_then(|v| v.verdict_model.clone()),
            diversity: verdict_info.as_ref().and_then(|v| v.diversity),
            started_at: row.started_at,
            duration_s,
            mode,
        });
    }

    let diff = diff.unwrap_or_else(|| DiffView {
        base_short: fallback_base_short.unwrap_or_else(|| "none".to_owned()),
        head_short: "none".to_owned(),
        files: Vec::new(),
        truncated: false,
    });
    let blocked = blocked_dependents(conn, card_id)?;

    let report = failure_diagnosis(DiagnosisInputs {
        card_id: card.id,
        lineage_id: card.lineage_id,
        lineage_slug: card.slug,
        hold_kind,
        strikes,
        attempts,
        verdict_finding_kinds,
        judge_notes,
        latest_verdict_findings,
        diff,
        protected_edits: 0,
        log_tail,
        routes,
        blocked_dependents: blocked,
        premise_report,
    });
    Ok(valid_diagnosis(&report).then_some(report))
}

/// Validate that `report` satisfies every contract invariant enforced by `orch-tui`
/// (`link::diagnosis` and `link::history::valid_diff`).
#[must_use]
pub fn valid_diagnosis(report: &FailureDiagnosis) -> bool {
    let mut paths = HashSet::new();
    let diff_ok = !report.diff.base_short.trim().is_empty()
        && !report.diff.head_short.trim().is_empty()
        && report.diff.files.iter().all(|file| {
            valid_relative_path(&file.path)
                && paths.insert(&file.path)
                && file.added >= 0
                && file.removed >= 0
                && file.hunks.origin == TextOrigin::Worker
        });
    let mut route_ids = HashSet::new();
    let routes_ok = report.routes.iter().all(|r| {
        !r.offering_id.trim().is_empty()
            && !r.vendor.trim().is_empty()
            && route_ids.insert(r.offering_id.as_str())
    });
    let recommended_ok = match (&report.recommended_route, &report.recommended_reason) {
        (Some(route), Some(_)) => route_ids.contains(route.offering_id.as_str()),
        (None, None) => true,
        _ => false,
    };
    let mut action_kinds = HashSet::new();
    let actions_ok = report
        .actions
        .iter()
        .all(|a| a.action.is_none_or(|kind| action_kinds.insert(kind)));
    parse_id(&report.card_id, Some(Kind::Card)).is_ok()
        && parse_id(&report.lineage_id, Some(Kind::Lineage)).is_ok()
        && report.lineage_name.origin == TextOrigin::Model
        && report.strikes >= 0
        && report.blocked_dependents >= 0
        && diff_ok
        && routes_ok
        && recommended_ok
        && actions_ok
        && report
            .judge_notes
            .iter()
            .all(|note| note.origin == TextOrigin::Model)
        && report
            .log_tail
            .iter()
            .all(|line| line.origin == TextOrigin::Worker)
        && report
            .attempts
            .iter()
            .flat_map(|attempt| &attempt.failed_tests)
            .all(|test| test.origin == TextOrigin::Worker)
        && report.premise_report.as_ref().is_none_or(|p| {
            p.card_id == report.card_id && parse_id(&p.attempt_id, Some(Kind::Attempt)).is_ok()
        })
}

fn build_summary(
    hold_kind: HoldKind,
    attempts: &[AttemptBrief],
    latest_verdict_findings: i64,
    files: i64,
    protected_edits: i64,
    premise_report: Option<&PremiseReport>,
) -> (MessageRef, MessageRef, MessageRef) {
    let latest_num = i64::try_from(attempts.len()).unwrap_or(i64::MAX).max(1);
    let last_worker = attempts
        .iter()
        .enumerate()
        .rev()
        .find(|(_, a)| a.mode != AttemptMode::PremiseReview)
        .map(|(idx, a)| (i64::try_from(idx + 1).unwrap_or(i64::MAX), a));
    let line1 = if hold_kind == HoldKind::Blocked {
        let attempt_num = last_worker.map_or(1, |(num, _)| num);
        msg(
            MessageKey::DiagnosisBlockedSpecConflict,
            &[("attempt", Scalar::Int(attempt_num))],
            Vec::new(),
        )
    } else {
        match last_worker {
            Some((attempt_num, last)) => match last.check_stage.as_deref() {
                Some("acceptance") => {
                    let test = last
                        .failed_tests
                        .first()
                        .cloned()
                        .unwrap_or_else(|| shown("", TextOrigin::Worker));
                    msg(
                        MessageKey::DiagnosisTestFailedAcceptance,
                        &[("attempt", Scalar::Int(attempt_num))],
                        vec![("failed_test", test)],
                    )
                }
                Some("full_test") => {
                    let test = last
                        .failed_tests
                        .first()
                        .cloned()
                        .unwrap_or_else(|| shown("", TextOrigin::Worker));
                    msg(
                        MessageKey::DiagnosisTestFailedFullTest,
                        &[("attempt", Scalar::Int(attempt_num))],
                        vec![("failed_test", test)],
                    )
                }
                _ if last.verdict == Some(VerdictValue::Fail) => msg(
                    MessageKey::DiagnosisVerdictFail,
                    &[
                        ("attempt", Scalar::Int(attempt_num)),
                        ("findings", Scalar::Int(latest_verdict_findings)),
                    ],
                    Vec::new(),
                ),
                // No message names one failed check of another kind, so the count is one.
                Some(stage) => msg(
                    MessageKey::DiagnosisSameGateCheck,
                    &[
                        ("check_id", Scalar::Str(stage.to_owned())),
                        ("times", Scalar::Int(1)),
                    ],
                    Vec::new(),
                ),
                _ => msg(
                    MessageKey::DiagnosisCheckNotRunRunnerCrashed,
                    &[("attempt", Scalar::Int(attempt_num))],
                    Vec::new(),
                ),
            },
            None => msg(
                MessageKey::DiagnosisCheckNotRunRunnerCrashed,
                &[("attempt", Scalar::Int(1))],
                Vec::new(),
            ),
        }
    };

    let line2 = if premise_report.is_some() {
        let premise_num = attempts
            .iter()
            .enumerate()
            .rev()
            .find(|(_, a)| a.mode == AttemptMode::PremiseReview)
            .map_or(latest_num, |(idx, _)| {
                i64::try_from(idx + 1).unwrap_or(i64::MAX)
            });
        msg(
            MessageKey::PremiseReport,
            &[("attempt", Scalar::Int(premise_num))],
            Vec::new(),
        )
    } else if hold_kind == HoldKind::Blocked
        && let Some((attempt_num, last)) = last_worker
        && last.check_stage.as_deref() == Some("acceptance")
    {
        let test = last
            .failed_tests
            .first()
            .cloned()
            .unwrap_or_else(|| shown("", TextOrigin::Worker));
        msg(
            MessageKey::DiagnosisTestFailedAcceptanceUncounted,
            &[("attempt", Scalar::Int(attempt_num))],
            vec![("failed_test", test)],
        )
    } else {
        let judged =
            attempts.iter().enumerate().rev().find_map(|(idx, a)| {
                Some((i64::try_from(idx + 1).unwrap_or(i64::MAX), a.verdict?))
            });
        match judged {
            Some((num, VerdictValue::Fail)) => msg(
                MessageKey::DiagnosisVerdictFail,
                &[
                    ("attempt", Scalar::Int(num)),
                    ("findings", Scalar::Int(latest_verdict_findings)),
                ],
                Vec::new(),
            ),
            Some((num, VerdictValue::PassConditional)) => msg(
                MessageKey::DiagnosisVerdictPassConditional,
                &[
                    ("attempt", Scalar::Int(num)),
                    ("findings", Scalar::Int(latest_verdict_findings)),
                ],
                Vec::new(),
            ),
            Some((num, VerdictValue::Error)) => msg(
                MessageKey::DiagnosisVerdictError,
                &[("attempt", Scalar::Int(num))],
                Vec::new(),
            ),
            _ => msg(
                MessageKey::DiagnosisVerdictNotJudged,
                &[("attempt", Scalar::Int(latest_num))],
                Vec::new(),
            ),
        }
    };

    let line3 = msg(
        MessageKey::DiagnosisDiffSize,
        &[
            ("files", Scalar::Int(files)),
            ("protected_edits", Scalar::Int(protected_edits)),
        ],
        Vec::new(),
    );

    (line1, line2, line3)
}

fn plain(key: MessageKey) -> PlainMessageRef {
    PlainMessageRef {
        key,
        args: BTreeMap::new(),
    }
}

fn msg(
    key: MessageKey,
    args: &[(&str, Scalar)],
    text_args: Vec<(&str, DisplayText)>,
) -> MessageRef {
    MessageRef {
        key,
        args: args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
        text_args: text_args
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn matches_hold_three_strikes_mock_scenario_structure_and_recommendation() {
        let raw = include_str!("../../../orch-mock/scenarios/hold_three_strikes.json");
        let doc: Value = serde_json::from_str(raw).unwrap();
        let expected: FailureDiagnosis =
            serde_json::from_value(doc["queries"]["diagnosis"].clone()).unwrap();

        let built = failure_diagnosis(DiagnosisInputs {
            card_id: expected.card_id.clone(),
            lineage_id: expected.lineage_id.clone(),
            lineage_slug: expected.lineage_name.text.clone(),
            hold_kind: expected.hold_kind,
            strikes: expected.strikes,
            attempts: expected.attempts.clone(),
            verdict_finding_kinds: BTreeMap::new(),
            judge_notes: expected
                .judge_notes
                .iter()
                .map(|d| d.text.clone())
                .collect(),
            latest_verdict_findings: 2,
            diff: expected.diff.clone(),
            protected_edits: 0,
            log_tail: expected.log_tail.iter().map(|d| d.text.clone()).collect(),
            routes: expected.routes.clone(),
            blocked_dependents: expected.blocked_dependents,
            premise_report: expected.premise_report.clone(),
        });

        assert!(valid_diagnosis(&built));
        assert_eq!(built.summary, expected.summary);
        assert_eq!(built.actions, expected.actions);
        assert_eq!(built.recommended_route, expected.recommended_route);
        assert_eq!(built.recommended_reason, expected.recommended_reason);
        assert_eq!(built.same_gate, expected.same_gate);
        assert_eq!(built.blocked_dependents, expected.blocked_dependents);
    }

    #[test]
    fn same_gate_detects_repeated_acceptance_full_test_and_verdict_failures() {
        let raw = include_str!("../../../orch-mock/scenarios/hold_three_strikes.json");
        let doc: Value = serde_json::from_str(raw).unwrap();
        let expected: FailureDiagnosis =
            serde_json::from_value(doc["queries"]["diagnosis"].clone()).unwrap();

        // Two trailing full_test failures trigger DiagnosisSameGateFullTest (times = 2).
        let mut last1 = expected.attempts.last().unwrap().clone();
        last1.attempt_id = "A00041".to_owned();
        let mut last2 = last1.clone();
        last2.attempt_id = "A00042".to_owned();
        let empty = BTreeMap::new();
        let repeated_test = detect_same_gate(&[last1, last2], &empty).unwrap();
        assert_eq!(repeated_test.key, MessageKey::DiagnosisSameGateFullTest);
        assert_eq!(repeated_test.args.get("times"), Some(&Scalar::Int(2)));

        // Consecutive judge FAIL attempts distinguish same finding category, different
        // categories, and missing category evidence across distinct attempts.
        let mut judged1 = expected.attempts[1].clone();
        judged1.attempt_id = "A00051".to_owned();
        let mut judged2 = judged1.clone();
        judged2.attempt_id = "A00052".to_owned();

        // Missing finding-category evidence -> never assumes same gate.
        assert_eq!(
            detect_same_gate(&[judged1.clone(), judged2.clone()], &empty),
            None
        );

        // Different finding categories -> not the same gate.
        let diff_kinds = BTreeMap::from([
            ("A00051".to_owned(), "null_user_500".to_owned()),
            ("A00052".to_owned(), "csrf_missing".to_owned()),
        ]);
        assert_eq!(
            detect_same_gate(&[judged1.clone(), judged2.clone()], &diff_kinds),
            None
        );

        // Identical finding category -> DiagnosisSameGateVerdict with that exact category.
        let same_kinds = BTreeMap::from([
            ("A00051".to_owned(), "null_user_500".to_owned()),
            ("A00052".to_owned(), "null_user_500".to_owned()),
        ]);
        let repeated_verdict = detect_same_gate(&[judged1, judged2], &same_kinds).unwrap();
        assert_eq!(repeated_verdict.key, MessageKey::DiagnosisSameGateVerdict);
        assert_eq!(
            repeated_verdict.args.get("finding"),
            Some(&Scalar::Str("null_user_500".to_owned()))
        );
        assert_eq!(repeated_verdict.args.get("times"), Some(&Scalar::Int(2)));

        // When all candidate vendors have been tried, recommend_route returns (None, None).
        let tried_only = vec![route_option("offering-a", "anthropic")];
        assert_eq!(
            recommend_route(&tried_only, &expected.attempts),
            (None, None)
        );
    }

    #[test]
    fn matches_s4_premise_review_mock_scenario_with_replan_and_same_gate() {
        let raw = include_str!("../../../orch-mock/scenarios/s4_premise_review.json");
        let doc: Value = serde_json::from_str(raw).unwrap();
        let expected: FailureDiagnosis =
            serde_json::from_value(doc["queries"]["diagnosis"].clone()).unwrap();

        let built = failure_diagnosis(DiagnosisInputs {
            card_id: expected.card_id.clone(),
            lineage_id: expected.lineage_id.clone(),
            lineage_slug: expected.lineage_name.text.clone(),
            hold_kind: expected.hold_kind,
            strikes: expected.strikes,
            attempts: expected.attempts.clone(),
            verdict_finding_kinds: BTreeMap::new(),
            judge_notes: expected
                .judge_notes
                .iter()
                .map(|d| d.text.clone())
                .collect(),
            latest_verdict_findings: 0,
            diff: expected.diff.clone(),
            protected_edits: 0,
            log_tail: expected.log_tail.iter().map(|d| d.text.clone()).collect(),
            routes: expected.routes.clone(),
            blocked_dependents: expected.blocked_dependents,
            premise_report: expected.premise_report.clone(),
        });

        assert!(valid_diagnosis(&built));
        assert_eq!(built.summary, expected.summary);
        assert_eq!(built.actions, expected.actions);
        assert_eq!(built.recommended_route, expected.recommended_route);
        assert_eq!(built.recommended_reason, expected.recommended_reason);
        assert_eq!(built.same_gate, expected.same_gate);
        assert_eq!(built.blocked_dependents, expected.blocked_dependents);
    }

    #[test]
    fn matches_hold_blocked_mock_scenario_structure_and_uncounted_acceptance() {
        let raw = include_str!("../../../orch-mock/scenarios/hold_blocked.json");
        let doc: Value = serde_json::from_str(raw).unwrap();
        let expected: FailureDiagnosis =
            serde_json::from_value(doc["queries"]["diagnosis"].clone()).unwrap();

        let built = failure_diagnosis(DiagnosisInputs {
            card_id: expected.card_id.clone(),
            lineage_id: expected.lineage_id.clone(),
            lineage_slug: expected.lineage_name.text.clone(),
            hold_kind: expected.hold_kind,
            strikes: expected.strikes,
            attempts: expected.attempts.clone(),
            verdict_finding_kinds: BTreeMap::new(),
            judge_notes: expected
                .judge_notes
                .iter()
                .map(|d| d.text.clone())
                .collect(),
            latest_verdict_findings: 0,
            diff: expected.diff.clone(),
            protected_edits: 0,
            log_tail: expected.log_tail.iter().map(|d| d.text.clone()).collect(),
            routes: expected.routes.clone(),
            blocked_dependents: expected.blocked_dependents,
            premise_report: expected.premise_report.clone(),
        });

        assert!(valid_diagnosis(&built));
        assert_eq!(built.summary, expected.summary);
        assert_eq!(built.actions, expected.actions);
        assert_eq!(built.recommended_route, expected.recommended_route);
        assert_eq!(built.recommended_reason, expected.recommended_reason);
        assert_eq!(built.same_gate, expected.same_gate);
        assert_eq!(built.blocked_dependents, expected.blocked_dependents);
    }

    #[test]
    fn valid_diagnosis_rejects_corrupted_contract_invariants() {
        let raw = include_str!("../../../orch-mock/scenarios/hold_three_strikes.json");
        let doc: Value = serde_json::from_str(raw).unwrap();
        let base: FailureDiagnosis =
            serde_json::from_value(doc["queries"]["diagnosis"].clone()).unwrap();
        assert!(valid_diagnosis(&base));

        let mut bad_route = base.clone();
        bad_route.recommended_reason = None;
        assert!(!valid_diagnosis(&bad_route));

        let mut bad_dup = base.clone();
        bad_dup.routes.push(bad_dup.routes[0].clone());
        assert!(!valid_diagnosis(&bad_dup));

        let mut bad_origin = base.clone();
        bad_origin.judge_notes[0].origin = TextOrigin::Worker;
        assert!(!valid_diagnosis(&bad_origin));

        let mut bad_diff = base;
        bad_diff.diff.files[0].path = "../escape.py".to_owned();
        assert!(!valid_diagnosis(&bad_diff));
    }

    #[test]
    fn blocked_dependents_counts_transitive_unfinished_cards_and_skips_merged_bridges() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/r', '/tmp/r', 'main', 100.0)",
                [],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G1",
                    repo_id: "R1",
                    prompt: "demo",
                    state: "active",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(100.0),
                },
                100.0,
            )?;
            let spec = serde_json::json!({});
            let deps_map: Vec<(&str, &str, Vec<String>)> = vec![
                ("C00001", "held", vec![]),
                ("C00002", "ready", vec!["C00001".to_owned()]),
                ("C00003", "held", vec!["C00002".to_owned()]),
                ("C00004", "merged", vec!["C00001".to_owned()]),
                ("C00005", "ready", vec!["C00004".to_owned()]),
                ("C00006", "cancelled", vec!["C00001".to_owned()]),
                ("C00007", "ready", vec![]),
            ];
            let lids: Vec<String> = deps_map
                .iter()
                .map(|(id, _, _)| format!("L{}", &id[1..]))
                .collect();
            for lid in &lids {
                orch_store::work::insert_lineage(tx, lid, "R1", &[], &[], 100.0)?;
            }
            let cards: Vec<orch_store::work::NewCard<'_>> = deps_map
                .iter()
                .zip(lids.iter())
                .map(|((id, state, deps), lid)| orch_store::work::NewCard {
                    id,
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: lid,
                    slug: id,
                    kind: "build",
                    spec: &spec,
                    depends_on: deps,
                    state,
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(100.0),
                })
                .collect();
            orch_store::work::insert_cards(tx, &cards, 100.0)?;
            Ok(())
        })
        .unwrap();
        // C00002 (direct) + C00003 (transitive via unfinished C00002); C00004 is merged so C00005 is not blocked.
        assert_eq!(blocked_dependents(&conn, "C00001").unwrap(), 2);
        assert_eq!(blocked_dependents(&conn, "C00999").unwrap(), 0);
    }

    /// The rows of a real three-strike hold: every CLI turn ended as `succeeded`.
    #[test]
    fn a_hold_names_the_check_or_the_verdict_that_failed_not_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
               VALUES ('R1', '/tmp/r', '/tmp/r', 'main', 1);
             INSERT INTO lineages (id, repo_id, owns_paths, test_ids, strikes, held, created_at, updated_at)
               VALUES ('L1', 'R1', '[]', '[]', 3, 1, 1, 1);
             INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
               VALUES ('C00001', 'G1', 'R1', 'L1', 'add', 'build', '{}', 'held', 1, 1);",
        )
        .unwrap();
        let attempt = |id: &str| {
            conn.execute(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, started_at, ended_at, outcome)
                 VALUES (?1, 'C00001', 'L1', 'build', 'claude.claude_plan.default.high', 'local', 'abcdef0', 't', 1, 2, 'succeeded')",
                [id],
            )
            .unwrap();
        };
        let strike = |attempt: &str, verdict: Option<&str>, reason: &str| {
            conn.execute(
                "INSERT INTO lineage_strikes (lineage_id, card_id, test_ids, attempt_id, verdict_id, reason, created_at)
                 VALUES ('L1', 'C00001', '[\"tests/test_a.py::test_it\"]', ?1, ?2, ?3, 1)",
                (attempt, verdict, reason),
            )
            .unwrap();
        };
        let failed_at = |attempt: &str, stage: &str| {
            conn.execute(
                "INSERT INTO check_results (repo_id, purpose, from_tree, tree, config_key, outcome, report, card_id, attempt_id, checked_at)
                 VALUES ('R1', 'attempt', 't', ?1, 'k', 'fail', ?2, 'C00001', ?1, 1)",
                (attempt, serde_json::json!({"stage": stage, "failures": 1}).to_string()),
            )
            .unwrap();
        };
        let load = || {
            load_diagnosis(&conn, "C00001", None, Vec::new())
                .unwrap()
                .unwrap()
        };

        // The judge failed the first change, and the second attempt made the same one.
        attempt("A1");
        conn.execute(
            "INSERT INTO verdicts (id, card_id, attempt_id, head_sha, patch_id, diff_sha256, verifier_offering, diversity, rubric_version, verdict, findings, repro_tests, created_at)
             VALUES ('V1', 'C00001', 'A1', 'h', 'p', 'd', 'claude.claude_plan.default.high', 'same_vendor_diff_model', 'r', 'FAIL', ?1, '[]', 1)",
            [r#"[{"text":"Missing edge case","path":"a.py","severity":"high"}]"#],
        )
        .unwrap();
        strike("A1", Some("V1"), "verifier failed the change");
        attempt("A2");
        strike("A2", Some("V1"), "same change as a failed verdict");
        let report = load();
        assert_eq!(report.summary.0.key, MessageKey::DiagnosisVerdictFail);
        assert_eq!(report.summary.0.args["attempt"], Scalar::Int(2));
        assert_eq!(report.summary.0.args["findings"], Scalar::Int(1));
        let notes: Vec<_> = report.judge_notes.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(notes, ["Missing edge case"]);
        let ends = |r: &FailureDiagnosis| r.attempts.iter().map(|a| a.outcome).collect::<Vec<_>>();
        assert_eq!(ends(&report), [Outcome::VerifierFail; 2]);

        // Then the acceptance tests failed twice.
        for id in ["A3", "A4"] {
            attempt(id);
            failed_at(id, "acceptance");
            strike(id, None, "acceptance criteria failed");
        }
        let report = load();
        assert_eq!(
            report.summary.0.key,
            MessageKey::DiagnosisTestFailedAcceptance
        );
        assert_eq!(
            report.summary.0.text_args["failed_test"].text,
            "tests/test_a.py::test_it"
        );
        assert_eq!(ends(&report)[2..], [Outcome::TaskFail; 2]);
        assert_eq!(
            report.same_gate.as_ref().unwrap().key,
            MessageKey::DiagnosisSameGateAcceptance
        );
        assert_eq!(report.log_tail[0].text, "acceptance criteria failed");

        // A check without a message of its own is named.
        attempt("A5");
        failed_at("A5", "red_check");
        strike("A5", None, "the test card has no red check");
        let report = load();
        assert_eq!(report.summary.0.key, MessageKey::DiagnosisSameGateCheck);
        assert_eq!(
            report.summary.0.args["check_id"],
            Scalar::Str("red_check".into())
        );

        // An end that no check, verdict or strike explains is still not a success story.
        attempt("A6");
        assert_eq!(
            load().summary.0.key,
            MessageKey::DiagnosisCheckNotRunRunnerCrashed
        );
    }

    #[test]
    fn mismatch_triggers_only_on_confirmed_served_model_not_cli_reported() {
        let offering = OfferingMeta {
            harness: "codex".into(),
            model_alias: "default".into(),
            model: "model-a".into(),
            effort: Some("high".into()),
            model_vendor: "openai".into(),
        };

        // 1. CLI reported differs from requested, but served_model is NULL -> CliReported, mismatch=false.
        let rep_only = model_info_for_attempt(
            "codex.local.default.high",
            Some(&offering),
            Some("model-b".into()),
            None,
            &[],
        );
        assert_eq!(rep_only.requested.as_deref(), Some("model-a"));
        assert_eq!(rep_only.reported.as_deref(), Some("model-b"));
        assert!(rep_only.served.is_empty());
        assert_eq!(rep_only.confidence, ModelConfidence::CliReported);
        assert!(
            !rep_only.mismatch,
            "mismatch must stay false without confirmed served model"
        );

        // 2. Confirmed served model differs from requested -> ServedConfirmed, mismatch=true.
        let served_diff = model_info_for_attempt(
            "codex.local.default.high",
            Some(&offering),
            Some("model-b".into()),
            Some("model-b".into()),
            &[],
        );
        assert_eq!(served_diff.requested.as_deref(), Some("model-a"));
        assert_eq!(served_diff.served, vec!["model-b"]);
        assert_eq!(served_diff.confidence, ModelConfidence::ServedConfirmed);
        assert!(served_diff.mismatch);

        // 3. Confirmed served model matches requested -> ServedConfirmed, mismatch=false.
        let served_same = model_info_for_attempt(
            "codex.local.default.high",
            Some(&offering),
            Some("model-a".into()),
            Some("model-a".into()),
            &[],
        );
        assert_eq!(served_same.confidence, ModelConfidence::ServedConfirmed);
        assert!(!served_same.mismatch);
    }
}
