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
use orch_store::read::{self, AttemptRow, CardFilter, CardRow};
use orch_store::{Connection, StoreError, work};
use serde_json::Value;

use super::shown;
use crate::diff::{MAX_FILES, valid_relative_path};
use crate::manager::pytest_collect::path_args;
use crate::manager::repro;
use crate::router::Offering;

/// Inputs needed to synthesize one [`FailureDiagnosis`] for a held card.
#[derive(Clone, Debug)]
pub struct DiagnosisInputs {
    pub card_id: String,
    pub lineage_id: String,
    pub lineage_slug: String,
    pub hold_kind: HoldKind,
    /// What the worker of a blocked card said it lacks (`worker_status::BLOCKED_REASONS`).
    pub blocked_reason: Option<String>,
    pub strikes: i64,
    pub attempts: Vec<AttemptBrief>,
    /// For a card without attempts that another card's strike holds: the struck attempt and its
    /// number on that card.
    pub lineage_cause: Option<(i64, AttemptBrief)>,
    /// Primary judge finding category per `attempt_id` (e.g., `"missing_error_handling"`),
    /// used by `detect_same_gate` (U54) because `AttemptBrief` does not carry finding categories.
    pub verdict_finding_kinds: BTreeMap<String, String>,
    pub judge_notes: Vec<String>,
    /// Number of judge findings recorded on the latest judged attempt, if known.
    pub latest_verdict_findings: i64,
    pub diff: DiffView,
    /// How many edits of protected files the change holds. `None`: the change could not be
    /// read, or the diff does not list every file.
    pub protected_edits: Option<i64>,
    pub log_tail: Vec<String>,
    pub routes: Vec<RouteOption>,
    pub blocked_dependents: i64,
    pub premise_report: Option<PremiseReport>,
    /// The person opened the work folder of the card and has not handed it back.
    pub folder_open: bool,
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
        let failed_test = last.failed_tests.first();
        let times = worker_attempts
            .iter()
            .rev()
            .take_while(|a| {
                !matches!(a.outcome, Outcome::Succeeded | Outcome::NegativeResult)
                    && a.check_stage.as_deref() == Some(stage)
                    && a.failed_tests.first().map(|t| t.text.as_str())
                        == failed_test.map(|t| t.text.as_str())
            })
            .count();
        if times >= 2 {
            let times = Scalar::Int(i64::try_from(times).unwrap_or(i64::MAX));
            let named = match stage {
                "acceptance" => Some(MessageKey::DiagnosisSameGateAcceptance),
                "full_test" => Some(MessageKey::DiagnosisSameGateFullTest),
                _ => None,
            };
            return Some(match (named, failed_test) {
                (Some(key), Some(test)) => msg(
                    key,
                    &[("times", times)],
                    vec![("failed_test", test.clone())],
                ),
                // Without a name only the check is known to be the same.
                _ => msg(
                    MessageKey::DiagnosisSameGateCheck,
                    &[
                        ("check_id", Scalar::Str(stage.to_owned())),
                        ("times", times),
                    ],
                    Vec::new(),
                ),
            });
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

/// Names only the check, where no test of it is known.
fn check_failed(stage: &str) -> MessageRef {
    msg(
        MessageKey::PrepareDetailCheckFailed,
        &[("check_id", Scalar::Str(stage.to_owned()))],
        Vec::new(),
    )
}

/// Build the typed recovery action menu for a held card (`hold_three_strikes.json`,
/// `s4_premise_review.json`, DESIGN.md §27.5). Handing the folder back follows opening it: until
/// then both have the key `4`, and with `folder_open` it has one of its own (§25.5).
#[must_use]
pub fn diagnosis_actions(
    routes: &[RouteOption],
    premise_report: Option<&PremiseReport>,
    folder_open: bool,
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
        key: if folder_open { "6" } else { "4" }.to_owned(),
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
    let summary = build_summary(&inputs);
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
    let actions = diagnosis_actions(
        &inputs.routes,
        inputs.premise_report.as_ref(),
        inputs.folder_open,
    );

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
        cause_ask: None,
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

pub(super) struct OfferingMeta {
    pub harness: String,
    pub route: String,
    model_alias: String,
    pub model: String,
    effort: Option<String>,
    pub model_vendor: String,
    pub limit_owner: String,
    /// Why the route is off, empty when nothing was written down. `None`: it is on.
    pub disabled: Option<String>,
}

pub(super) fn load_offerings_map(
    conn: &Connection,
) -> Result<HashMap<String, OfferingMeta>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, harness, model_alias, model, effort, model_vendor, limit_owner, \
         CASE WHEN disabled THEN COALESCE(disabled_reason, '') END, route FROM offerings",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            OfferingMeta {
                harness: r.get(1)?,
                route: r.get(8)?,
                model_alias: r.get(2)?,
                model: r.get(3)?,
                effort: r.get(4)?,
                model_vendor: r.get(5)?,
                limit_owner: r.get(6)?,
                disabled: r.get(7)?,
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

/// The most a model name of [`ModelInfo`] shows (§26.12).
const MODEL_NAME_CHARS: usize = 80;

/// A model name a CLI or a configuration gave, as a screen shows it: cleaned, on one line and
/// cut. `None` when nothing is left.
pub(crate) fn model_name(raw: &str) -> Option<String> {
    let name: String = super::peek::clean_inline_label(raw, &crate::redact::DEFAULT)
        .chars()
        .take(MODEL_NAME_CHARS)
        .collect();
    (!name.is_empty()).then_some(name)
}

pub(super) fn model_info_for_attempt(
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
            model_name(&off.model_alias),
            model_name(&off.model),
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
    let reported_clean = reported.as_deref().and_then(model_name);
    let served_vec: Vec<String> = served.as_deref().and_then(model_name).into_iter().collect();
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
        // A dated or shortened name is the same model.
        Some(req_model) => served_vec
            .iter()
            .any(|s| !crate::router::same_model(s, req_model)),
        None => false,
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

/// The model of a call that belongs to no attempt.
pub(crate) fn model_info(offering: &Offering, served: Option<String>) -> ModelInfo {
    let meta = OfferingMeta {
        harness: offering.harness.clone(),
        route: offering.route.clone(),
        model_alias: offering.model_alias.clone(),
        model: offering.model.clone(),
        effort: offering.effort.clone(),
        model_vendor: offering.model_vendor.clone(),
        limit_owner: offering.limit_owner.clone(),
        disabled: None,
    };
    model_info_for_attempt(&offering.id, Some(&meta), None, served, &[])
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

/// Why an attempt counted as a failure. Its row only says how the CLI ended; what failed after
/// that is in the strike, the stored check and the verdict the strike names.
struct Cause {
    struck: bool,
    /// The check that failed, unless the judge failed the change.
    stage: Option<String>,
    /// The tests that failed in it, and how many more did.
    tests: Vec<String>,
    left_out: i64,
    /// The FAIL verdict of the strike, which can be of an earlier attempt or another card.
    verdict: Option<String>,
    /// The strike's reason, unless a FAIL verdict says more.
    reason: Option<String>,
}

fn cause(
    conn: &Connection,
    card: &CardRow,
    row: &AttemptRow,
    next_start: Option<f64>,
) -> Result<Cause, StoreError> {
    // A strike counted at merge names no attempt: it is of the last one started before it.
    let mut stmt = conn.prepare(
        "SELECT s.reason, s.test_ids, s.attempt_id IS NULL, v.id FROM lineage_strikes s \
         LEFT JOIN verdicts v ON v.id = s.verdict_id AND v.verdict = 'FAIL' \
         WHERE s.attempt_id = ?1 OR (s.attempt_id IS NULL AND s.card_id = ?2 \
             AND s.created_at >= ?3 AND s.created_at < ?4) \
         ORDER BY s.id DESC LIMIT 1",
    )?;
    let mut rows = stmt.query((
        &row.id,
        &card.id,
        row.started_at,
        next_start.unwrap_or(f64::MAX),
    ))?;
    let mut struck = false;
    let mut at_merge = false;
    let mut reason = None;
    let mut tests: Vec<String> = Vec::new();
    if let Some(strike) = rows.next()? {
        struck = true;
        reason = strike.get::<_, Option<String>>(0)?;
        tests = serde_json::from_str(&strike.get::<_, String>(1)?).unwrap_or_default();
        at_merge = strike.get(2)?;
        let verdict: Option<String> = strike.get(3)?;
        if verdict.is_some() {
            return Ok(Cause {
                struck,
                stage: None,
                tests: Vec::new(),
                left_out: 0,
                verdict,
                reason: None,
            });
        }
    }
    let failed = failed_check(conn, row, at_merge, reason.as_deref())?;
    let FailedCheck {
        mut stage,
        tests: named,
        left_out,
    } = failed.unwrap_or_default();
    if stage.is_none() && struck {
        // These strikes can come without a stored check.
        let reason = reason.as_deref().unwrap_or_default();
        stage = if at_merge {
            Some("recheck")
        } else if reason.starts_with("non-executing check failed") {
            Some("nonexec")
        } else if reason.starts_with("cannot pin acceptance") {
            Some("pin")
        } else {
            None
        }
        .map(str::to_owned);
    }
    // The checks of a blocked attempt count no strike: the hold keeps what they said.
    let mut said = reason.clone();
    if !struck
        && next_start.is_none()
        && let Some(facts) = read::card_hold(conn, &card.id)?.and_then(|h| h.facts)
    {
        said = facts
            .get("check_report")
            .and_then(Value::as_str)
            .map(str::to_owned);
        tests = facts
            .get("test_ids")
            .and_then(|t| serde_json::from_value(t.clone()).ok())
            .unwrap_or_default();
    }
    let tests = match tests.as_slice() {
        _ if !named.is_empty() => named,
        // An older check names none: then it can only have been the one there is.
        [id] if stage.as_deref() == Some("acceptance")
            && said.as_deref() == Some("acceptance criteria failed")
            && runs_only(&card.spec, id) =>
        {
            vec![id.clone()]
        }
        _ => Vec::new(),
    };
    Ok(Cause {
        struck,
        stage,
        tests,
        left_out,
        verdict: None,
        reason,
    })
}

/// Do the criteria of the card run no other test than `id`? The strike and the hold list the
/// acceptance tests of the card, not which test failed.
fn runs_only(spec: &Value, id: &str) -> bool {
    spec["done_criteria"].as_array().is_some_and(|criteria| {
        !criteria.is_empty()
            && criteria.iter().all(|c| {
                serde_json::from_value::<Vec<String>>(c["argv"].clone())
                    .is_ok_and(|argv| path_args(&argv).skip(1).eq([id]))
            })
    })
}

#[derive(Default)]
struct FailedCheck {
    stage: Option<String>,
    /// The tests it names, and how many more failed.
    tests: Vec<String>,
    left_out: i64,
}

/// How the last check of an attempt, or its recheck at merge, failed.
fn failed_check(
    conn: &Connection,
    row: &AttemptRow,
    at_merge: bool,
    reason: Option<&str>,
) -> Result<Option<FailedCheck>, StoreError> {
    // A later attempt that made the same tree takes over the stored row. The row still tells
    // what failed here when that attempt was struck for the same reason.
    let mut stmt = conn.prepare(
        "SELECT outcome, report FROM check_results c WHERE purpose = ?1 \
         AND (attempt_id = ?2 OR (from_tree = ?3 AND tree = ?4 AND EXISTS \
             (SELECT 1 FROM lineage_strikes s WHERE s.attempt_id = c.attempt_id AND s.reason = ?5))) \
         ORDER BY attempt_id = ?2 DESC, checked_at DESC, id DESC LIMIT 1",
    )?;
    let mut rows = stmt.query((
        if at_merge { "recheck" } else { "attempt" },
        &row.id,
        &row.start_tree,
        &row.result_tree,
        reason,
    ))?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let (outcome, report): (String, Option<String>) = (row.get(0)?, row.get(1)?);
    if outcome != "fail" {
        return Ok(None);
    }
    let report: Value = report
        .and_then(|r| serde_json::from_str(&r).ok())
        .unwrap_or_default();
    let stage = report["stage"].as_str().filter(|s| !s.is_empty());
    let tests = report["failed_tests"].as_array().into_iter().flatten();
    let tests = tests.filter_map(|t| t.as_str().map(str::to_owned));
    let left_out = report["failed_tests_left_out"].as_i64().unwrap_or(0);
    Ok(Some(FailedCheck {
        stage: stage.map(str::to_owned),
        tests: tests.collect(),
        left_out,
    }))
}

struct VerdictSummary {
    id: String,
    verdict: Option<VerdictValue>,
    verdict_model: Option<ModelInfo>,
    diversity: Option<JudgeDiversity>,
    finding_kind: Option<String>,
    notes: Vec<String>,
    findings_count: i64,
    /// The tests of its counterexamples that prove a defect, and how many more do.
    proved: Vec<String>,
    proved_left_out: i64,
}

/// The verdict `verdict_id`, or else the latest one on the attempt.
fn load_verdict(
    conn: &Connection,
    attempt_id: &str,
    verdict_id: Option<&str>,
    offerings: &HashMap<String, OfferingMeta>,
    routes: &[RouteOption],
) -> Result<Option<VerdictSummary>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT verifier_offering, served_model, diversity, verdict, findings, id \
         FROM verdicts \
         WHERE CASE WHEN ?2 IS NULL THEN attempt_id = ?1 ELSE id = ?2 END \
         ORDER BY created_at DESC, rowid DESC \
         LIMIT 1",
    )?;
    let mut rows = stmt.query((attempt_id, verdict_id))?;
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

    let id: String = row.get(5)?;
    let counterexamples = repro::load(conn, &id)?;
    notes.extend(repro::told(&counterexamples));
    let (mut proved, mut left_out) = (Vec::new(), 0);
    for found in counterexamples.into_iter().flat_map(|c| c.found) {
        if found.shows.proves() {
            proved.extend(found.tests);
            left_out += found.left_out;
        }
    }
    left_out += proved.len().saturating_sub(AttemptBrief::FAILED_TESTS_MAX);
    proved.truncate(AttemptBrief::FAILED_TESTS_MAX);

    Ok(Some(VerdictSummary {
        id,
        proved,
        proved_left_out: i64::try_from(left_out).unwrap_or(i64::MAX),
        verdict,
        verdict_model,
        diversity,
        finding_kind,
        notes,
        findings_count,
    }))
}

struct LoadedAttempt {
    brief: AttemptBrief,
    verdict: Option<VerdictSummary>,
    log: Vec<String>,
    premise: Option<PremiseReport>,
}

/// The attempt a counted failure is of, among all of its card.
pub(crate) struct Struck {
    card: CardRow,
    attempts: Vec<AttemptRow>,
    at: usize,
}

impl Struck {
    pub(crate) fn attempt(&self) -> &AttemptRow {
        &self.attempts[self.at]
    }
}

pub(crate) fn struck(
    conn: &Connection,
    strike: &work::StrikeRow,
) -> Result<Option<Struck>, StoreError> {
    let Some(id) = &strike.card_id else {
        return Ok(None);
    };
    let Some(card) = read::get_card(conn, id)? else {
        return Ok(None);
    };
    let attempts = read::list_attempts_for_card(conn, id)?;
    // A strike counted at merge names no attempt: it is of the last one started before it.
    let at = attempts.iter().rposition(|a| match &strike.attempt_id {
        Some(id) => a.id == *id,
        None => a.started_at <= strike.created_at,
    });
    Ok(at.map(|at| Struck { card, attempts, at }))
}

/// Whether two counted failures stopped at one gate (§25.5 U54): the same check and test, or a
/// judge's findings of one kind.
pub(crate) fn same_gate(conn: &Connection, a: &Struck, b: &Struck) -> Result<bool, StoreError> {
    let mut briefs = Vec::new();
    let mut kinds = BTreeMap::new();
    let mut reasons = Vec::new();
    for s in [a, b] {
        let none = HashMap::new();
        let loaded = load_attempt(conn, &s.card, &s.attempts, s.at, &none, &[], true)?;
        if let Some(kind) = loaded.verdict.and_then(|v| v.finding_kind) {
            kinds.insert(loaded.brief.attempt_id.clone(), kind);
        }
        briefs.push(loaded.brief);
        reasons.push(loaded.log);
    }
    // One stage runs many rules, and only the reason names the one that failed.
    let one_rule = briefs[0].check_stage.as_deref() != Some("nonexec") || reasons[0] == reasons[1];
    Ok(one_rule && detect_same_gate(&briefs, &kinds).is_some())
}

/// The model that made an attempt.
pub(crate) fn attempt_model(
    conn: &Connection,
    attempt: &AttemptRow,
) -> Result<ModelInfo, StoreError> {
    let (_, reported, _) = load_attempt_v4_meta(conn, &attempt.id, true);
    let offerings = load_offerings_map(conn)?;
    Ok(model_info_for_attempt(
        &attempt.offering_id,
        offerings.get(&attempt.offering_id),
        reported,
        attempt.served_model.clone(),
        &[],
    ))
}

/// Attempt `i` of the attempts of `card`, oldest first.
fn load_attempt(
    conn: &Connection,
    card: &CardRow,
    attempts: &[AttemptRow],
    i: usize,
    offerings: &HashMap<String, OfferingMeta>,
    routes: &[RouteOption],
    has_v4: bool,
) -> Result<LoadedAttempt, StoreError> {
    let row = &attempts[i];
    let (mode, reported, premise) = load_attempt_v4_meta(conn, &row.id, has_v4);
    let cause = cause(conn, card, row, attempts.get(i + 1).map(|a| a.started_at))?;
    let verdict = load_verdict(conn, &row.id, cause.verdict.as_deref(), offerings, routes)?;
    // A FAIL names no check. What its counterexamples showed failed all the same.
    let (failed_tests, left_out) = match &verdict {
        Some(v) if cause.verdict.is_some() => (&v.proved, v.proved_left_out),
        _ => (&cause.tests, cause.left_out),
    };
    let row_reason = row.reason.as_deref().map_or("", str::trim);
    let mut log = Vec::new();
    if !row_reason.is_empty() {
        log.push(row_reason.to_owned());
    }
    // The strike of a CLI that ended badly repeats the reason of its row.
    if let Some(reason) = &cause.reason
        && !row_reason.starts_with(reason.trim())
    {
        log.extend(reason.lines().map(str::to_owned));
    }
    let outcome = match row.outcome.as_deref().and_then(parse_json_enum) {
        Some(Outcome::Succeeded) if cause.verdict.is_some() => Outcome::VerifierFail,
        Some(Outcome::Succeeded) if cause.struck => Outcome::TaskFail,
        outcome => outcome.unwrap_or(Outcome::TaskFail),
    };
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
    .or(cause.stage);
    let brief = AttemptBrief {
        attempt_id: row.id.clone(),
        route: row.offering_id.clone(),
        model: model_info_for_attempt(
            &row.offering_id,
            offerings.get(&row.offering_id),
            reported,
            row.served_model.clone(),
            routes,
        ),
        outcome,
        check_stage,
        failed_tests: failed_tests
            .iter()
            .map(|t| shown(t, TextOrigin::Worker))
            .collect(),
        failed_tests_left_out: (left_out > 0).then_some(left_out),
        verdict: verdict.as_ref().and_then(|v| v.verdict),
        verdict_model: verdict.as_ref().and_then(|v| v.verdict_model.clone()),
        diversity: verdict.as_ref().and_then(|v| v.diversity),
        started_at: row.started_at,
        duration_s,
        mode,
    };
    Ok(LoadedAttempt {
        brief,
        verdict,
        log,
        premise,
    })
}

/// Synthesize a [`FailureDiagnosis`] directly from SQLite for a held card
/// (`ux_query("diagnosis", {card_id})`). Returns `Ok(None)` when the card does not exist or is
/// not currently `held`. `protected_edits` counts the edits of protected files in `diff`.
///
/// # Errors
/// Propagates SQLite errors.
pub fn load_diagnosis(
    conn: &Connection,
    card_id: &str,
    diff: Option<DiffView>,
    protected_edits: Option<i64>,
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
    let blocked_reason = card
        .hold_reason
        .as_deref()
        .and_then(|reason| reason.strip_prefix("blocked: "))
        .map(str::to_owned);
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

    // Attempts that repeat one failed change share its verdict; its notes are shown once.
    let mut noted = HashSet::new();
    let mut add_verdict = |v: &VerdictSummary| {
        if noted.insert(v.id.clone()) {
            judge_notes.extend(v.notes.iter().cloned());
        }
        latest_verdict_findings = v.findings_count;
    };

    for (i, row) in raw_attempts.iter().enumerate() {
        if fallback_base_short.is_none() && !row.base_sha.trim().is_empty() {
            fallback_base_short = Some(row.base_sha.chars().take(7).collect::<String>());
        }
        let loaded = load_attempt(conn, &card, &raw_attempts, i, &offerings, &routes, has_v4)?;
        // Only of the last attempt: a later failure has another reason (§27.4).
        premise_report = loaded.premise.filter(|p| p.card_id == card_id);
        if let Some(v) = &loaded.verdict {
            if let Some(kind) = &v.finding_kind {
                verdict_finding_kinds.insert(row.id.clone(), kind.clone());
            }
            add_verdict(v);
        }
        log_tail.extend(loaded.log);
        attempts.push(loaded.brief);
    }

    // The third strike of a lineage also holds its cards that were never attempted.
    let mut lineage_cause = None;
    if attempts.is_empty()
        && hold_kind == HoldKind::Strikes
        && let Some(strike) = work::open_strikes(conn, &card.lineage_id)?.pop()
        && let Some(struck) = struck(conn, &strike)?
    {
        let Struck { card, attempts, at } = struck;
        let loaded = load_attempt(conn, &card, &attempts, at, &offerings, &routes, has_v4)?;
        if let Some(v) = &loaded.verdict {
            add_verdict(v);
        }
        log_tail = loaded.log;
        lineage_cause = Some((i64::try_from(at + 1).unwrap_or(i64::MAX), loaded.brief));
    }

    // What is wrong with the card itself is no failure of an attempt, so no other line says it.
    if hold_kind == HoldKind::CardProblem
        && let Some(reason) = &card.hold_reason
        && !log_tail.contains(reason)
    {
        log_tail.push(reason.clone());
    }

    let protected_edits = match &diff {
        Some(diff) if diff.truncated && diff.files.len() >= MAX_FILES => None,
        Some(_) => protected_edits,
        // A card that never ran changed nothing.
        None => raw_attempts.is_empty().then_some(0),
    };
    let diff = diff.unwrap_or_else(|| DiffView {
        base_short: fallback_base_short.unwrap_or_else(|| "none".to_owned()),
        head_short: "none".to_owned(),
        files: Vec::new(),
        truncated: false,
    });
    let blocked = blocked_dependents(conn, card_id)?;

    // A card that never ran has no attempt to summarize: what stopped it is its dependency.
    let facts = read::card_hold(conn, card_id)?
        .and_then(|h| h.facts)
        .map_or(serde_json::Value::Null, serde_json::Value::Object);
    let dependency_skipped = facts["blocker"] == crate::manager::rules::DEPENDENCY_CANCELLED;
    // Why the package its worker asked for could not be installed (§25.5).
    let install_log = facts["install_log"].as_array().into_iter().flatten();
    log_tail.extend(
        install_log
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned),
    );
    let mut report = failure_diagnosis(DiagnosisInputs {
        card_id: card.id,
        lineage_id: card.lineage_id,
        lineage_slug: card.slug,
        hold_kind,
        blocked_reason,
        strikes,
        attempts,
        lineage_cause,
        verdict_finding_kinds,
        judge_notes,
        latest_verdict_findings,
        diff,
        protected_edits,
        log_tail,
        routes,
        blocked_dependents: blocked,
        premise_report,
        folder_open: crate::hold_actions::folder_open(conn, card_id)?,
    });
    report.cause_ask = crate::cause_ask::load(conn, card_id)?;
    // No failure holds a card whose merge a person undid.
    if hold_kind == HoldKind::HumanUndo
        && let Some(merge) = last_undone_merge(conn, card_id)?
    {
        let args = [("merge_id", Scalar::Str(merge))];
        let undone = msg(MessageKey::DiagnosisHumanUndo, &args, Vec::new());
        let (cause, judged, size) = &mut report.summary;
        for line in [cause, judged, size] {
            if line.key == MessageKey::BriefItemUnhold {
                line.clone_from(&undone);
            }
        }
    }
    if dependency_skipped {
        let last_attempt = report
            .attempts
            .iter()
            .rposition(|a| a.mode != AttemptMode::PremiseReview)
            .map_or(1, |i| i64::try_from(i + 1).unwrap_or(i64::MAX));
        report.summary.0 = msg(
            MessageKey::DiagnosisBlockedMissingSubtask,
            &[("attempt", Scalar::Int(last_attempt))],
            Vec::new(),
        );
        // The line of a worker's own blocked report: here the failure was counted.
        if report.summary.1.key == MessageKey::DiagnosisTestFailedAcceptanceUncounted {
            report.summary.1.key = MessageKey::DiagnosisTestFailedAcceptance;
        }
        // It did not fail, so no line may say that failures in a row hold it.
        if protected_edits.is_none() {
            report.summary.2 = report.summary.0.clone();
        }
        if report.summary.1.key == MessageKey::BriefItemUnhold {
            let passed = report
                .attempts
                .iter()
                .any(|a| a.verdict == Some(VerdictValue::Pass));
            report.summary.1 = if passed {
                let files = &report.diff.files;
                msg(
                    MessageKey::DiagnosisDiffLines,
                    &[
                        ("added", Scalar::Int(files.iter().map(|f| f.added).sum())),
                        (
                            "files",
                            Scalar::Int(i64::try_from(files.len()).unwrap_or(i64::MAX)),
                        ),
                        (
                            "removed",
                            Scalar::Int(files.iter().map(|f| f.removed).sum()),
                        ),
                    ],
                    Vec::new(),
                )
            } else {
                let latest = i64::try_from(report.attempts.len()).unwrap_or(i64::MAX);
                msg(
                    MessageKey::DiagnosisVerdictNotJudged,
                    &[("attempt", Scalar::Int(latest.max(1)))],
                    Vec::new(),
                )
            };
        }
    }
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

/// What the last finished attempt of a card that goes on was turned down for: the line that
/// says why it is worked on again (§26.2). None when no check and no judge turned it down.
///
/// # Errors
/// Propagates SQLite errors.
pub(super) fn last_result(
    conn: &Connection,
    card_id: &str,
    offerings: &HashMap<String, OfferingMeta>,
) -> Result<Option<MessageRef>, StoreError> {
    let attempts = read::list_attempts_for_card(conn, card_id)?;
    let Some(last) = attempts.iter().rposition(|a| a.ended_at.is_some()) else {
        return Ok(None);
    };
    let Some(card) = read::get_card(conn, card_id)? else {
        return Ok(None);
    };
    let has_v4 = orch_store::user_version(conn)? >= 4;
    let loaded = load_attempt(conn, &card, &attempts, last, offerings, &[], has_v4)?;
    let findings = loaded.verdict.map_or(0, |v| v.findings_count);
    let num = i64::try_from(last + 1).unwrap_or(i64::MAX);
    Ok(turned_down(num, &loaded.brief, findings))
}

/// The check or the judge that turned attempt `num` down.
fn turned_down(num: i64, attempt: &AttemptBrief, findings: i64) -> Option<MessageRef> {
    let failed = |key, test: &DisplayText| {
        msg(
            key,
            &[("attempt", Scalar::Int(num))],
            vec![("failed_test", test.clone())],
        )
    };
    match (attempt.check_stage.as_deref(), attempt.failed_tests.first()) {
        (Some("acceptance"), Some(test)) => {
            Some(failed(MessageKey::DiagnosisTestFailedAcceptance, test))
        }
        (Some("full_test"), Some(test)) => {
            Some(failed(MessageKey::DiagnosisTestFailedFullTest, test))
        }
        _ if attempt.verdict == Some(VerdictValue::Fail) => Some(msg(
            MessageKey::DiagnosisVerdictFail,
            &[
                ("attempt", Scalar::Int(num)),
                ("findings", Scalar::Int(findings)),
            ],
            Vec::new(),
        )),
        (Some(stage), _) => Some(check_failed(stage)),
        _ => None,
    }
}

/// The merge of `card_id` that was undone last.
fn last_undone_merge(conn: &Connection, card_id: &str) -> Result<Option<String>, StoreError> {
    let sql = "SELECT (SELECT revert_of FROM merges WHERE card_id = ?1 AND status = 'merged' \
               AND revert_of IS NOT NULL ORDER BY merged_at DESC, rowid DESC LIMIT 1)";
    Ok(conn.query_row(sql, [card_id], |row| row.get(0))?)
}

fn build_summary(inputs: &DiagnosisInputs) -> (MessageRef, MessageRef, MessageRef) {
    let hold_kind = inputs.hold_kind;
    let attempts = &inputs.attempts;
    let latest_verdict_findings = inputs.latest_verdict_findings.max(0);
    let files = i64::try_from(inputs.diff.files.len()).unwrap_or(i64::MAX);
    let latest_num = i64::try_from(attempts.len()).unwrap_or(i64::MAX).max(1);
    let last_worker = attempts
        .iter()
        .enumerate()
        .rev()
        .find(|(_, a)| a.mode != AttemptMode::PremiseReview)
        .map(|(idx, a)| (i64::try_from(idx + 1).unwrap_or(i64::MAX), a));
    // True of every hold. For a strike that no other message explains, the log has the reason.
    let on_hold = || {
        if hold_kind == HoldKind::OneWay {
            return msg(MessageKey::OneWayHeld, &[], Vec::new());
        }
        msg(
            MessageKey::BriefItemUnhold,
            &[("strikes", Scalar::Int(inputs.strikes.max(0)))],
            Vec::new(),
        )
    };
    let line1 = if hold_kind == HoldKind::Blocked {
        let attempt_num = last_worker.map_or(1, |(num, _)| num);
        let key = match inputs.blocked_reason.as_deref() {
            Some("spec_conflict") => Some(MessageKey::DiagnosisBlockedSpecConflict),
            Some("needs_contract_change") => Some(MessageKey::DiagnosisBlockedNeedsContractChange),
            Some("missing_subtask") => Some(MessageKey::DiagnosisBlockedMissingSubtask),
            Some("missing_env" | "missing_dependency") => {
                Some(MessageKey::DiagnosisBlockedMissingEnv)
            }
            _ => None,
        };
        key.map_or_else(on_hold, |key| {
            msg(key, &[("attempt", Scalar::Int(attempt_num))], Vec::new())
        })
    } else {
        match last_worker.or(inputs.lineage_cause.as_ref().map(|(num, a)| (*num, a))) {
            Some((attempt_num, last)) => turned_down(attempt_num, last, latest_verdict_findings)
                .unwrap_or_else(|| {
                    if matches!(
                        last.outcome,
                        Outcome::Transient
                            | Outcome::TimeoutInfra
                            | Outcome::HarnessDrift
                            | Outcome::ResourcePressure
                            | Outcome::ResourceLeak
                    ) {
                        msg(
                            MessageKey::DiagnosisCheckNotRunRunnerCrashed,
                            &[("attempt", Scalar::Int(attempt_num))],
                            Vec::new(),
                        )
                    } else {
                        on_hold()
                    }
                }),
            None => on_hold(),
        }
    };

    let line2 = if let Some(report) = &inputs.premise_report {
        let premise_num = attempts
            .iter()
            .enumerate()
            .rev()
            .find(|(_, a)| a.mode == AttemptMode::PremiseReview)
            .map_or(latest_num, |(idx, _)| {
                i64::try_from(idx + 1).unwrap_or(i64::MAX)
            });
        msg(
            if report.weakens_acceptance {
                MessageKey::PremiseReportWeakens
            } else {
                MessageKey::PremiseReport
            },
            &[("attempt", Scalar::Int(premise_num))],
            Vec::new(),
        )
    } else if hold_kind == HoldKind::Blocked
        && let Some((attempt_num, last)) = last_worker
        && last.check_stage.as_deref() == Some("acceptance")
    {
        match last.failed_tests.first() {
            Some(test) => msg(
                MessageKey::DiagnosisTestFailedAcceptanceUncounted,
                &[("attempt", Scalar::Int(attempt_num))],
                vec![("failed_test", test.clone())],
            ),
            None => check_failed("acceptance"),
        }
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
            // No message says that the review passed, and a card without attempts had none to miss.
            _ if last_worker.is_none_or(|(_, a)| a.verdict == Some(VerdictValue::Pass)) => {
                on_hold()
            }
            _ => msg(
                MessageKey::DiagnosisVerdictNotJudged,
                &[("attempt", Scalar::Int(latest_num))],
                Vec::new(),
            ),
        }
    };

    let line3 = match inputs.protected_edits {
        Some(edits) => msg(
            MessageKey::DiagnosisDiffSize,
            &[
                ("files", Scalar::Int(files)),
                ("protected_edits", Scalar::Int(edits)),
            ],
            Vec::new(),
        ),
        None if hold_kind == HoldKind::Strikes => on_hold(),
        // No failures in a row hold it.
        None => line1.clone(),
    };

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
            blocked_reason: None,
            strikes: expected.strikes,
            attempts: expected.attempts.clone(),
            lineage_cause: None,
            verdict_finding_kinds: BTreeMap::new(),
            judge_notes: expected
                .judge_notes
                .iter()
                .map(|d| d.text.clone())
                .collect(),
            latest_verdict_findings: 2,
            diff: expected.diff.clone(),
            protected_edits: Some(0),
            log_tail: expected.log_tail.iter().map(|d| d.text.clone()).collect(),
            routes: expected.routes.clone(),
            blocked_dependents: expected.blocked_dependents,
            premise_report: expected.premise_report.clone(),
            folder_open: false,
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
            blocked_reason: None,
            strikes: expected.strikes,
            attempts: expected.attempts.clone(),
            lineage_cause: None,
            verdict_finding_kinds: BTreeMap::new(),
            judge_notes: expected
                .judge_notes
                .iter()
                .map(|d| d.text.clone())
                .collect(),
            latest_verdict_findings: 0,
            diff: expected.diff.clone(),
            protected_edits: Some(0),
            log_tail: expected.log_tail.iter().map(|d| d.text.clone()).collect(),
            routes: expected.routes.clone(),
            blocked_dependents: expected.blocked_dependents,
            premise_report: expected.premise_report.clone(),
            folder_open: false,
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
            blocked_reason: Some("spec_conflict".to_owned()),
            strikes: expected.strikes,
            attempts: expected.attempts.clone(),
            lineage_cause: None,
            verdict_finding_kinds: BTreeMap::new(),
            judge_notes: expected
                .judge_notes
                .iter()
                .map(|d| d.text.clone())
                .collect(),
            latest_verdict_findings: 0,
            diff: expected.diff.clone(),
            protected_edits: Some(0),
            log_tail: expected.log_tail.iter().map(|d| d.text.clone()).collect(),
            routes: expected.routes.clone(),
            blocked_dependents: expected.blocked_dependents,
            premise_report: expected.premise_report.clone(),
            folder_open: false,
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
               VALUES ('C00001', 'G1', 'R1', 'L1', 'add', 'build',
                 '{\"done_criteria\":[{\"argv\":[\"pytest\",\"tests/test_a.py::test_it\"]}]}', 'held', 1, 1);",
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
            load_diagnosis(&conn, "C00001", None, None, Vec::new())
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
        assert!(report.attempts[0].failed_tests.is_empty());

        // The manager ran the counterexamples that came with it: one proves the defect.
        let test = |shows: &str, name: &str| serde_json::json!({"text":"", "found":[{"shows":shows, "tests":[name], "cases":[[]], "left_out":0, "error":"assert 1 == 2"}]});
        conn.execute(
            "INSERT INTO kv (key, value, updated_at) VALUES ('verdict:V1:repros', ?1, 1)",
            [serde_json::json!([test("broke", "test_a"), test("flips", "test_b")]).to_string()],
        )
        .unwrap();
        let report = load();
        let failed = |a: &AttemptBrief| texts(&a.failed_tests).join(" ");
        assert_eq!(failed(&report.attempts[0]), "test_a");
        assert_eq!(report.judge_notes.len(), 3, "said once for both attempts");
        for (note, says) in [(1, "test_a: fails in 3 of 3"), (2, "test_b: fails in some")] {
            let note = &report.judge_notes[note].text;
            assert!(
                note.contains(says) && note.ends_with("assert 1 == 2"),
                "{note}"
            );
        }

        // Two of them prove 11 tests each, and one of these did not keep all of its names.
        let many = |file: &str| {
            let names: Vec<_> = (0..11).map(|n| format!("test_{file}{n}")).collect();
            serde_json::json!({"text":"", "found":[{"shows":"broke", "tests":names, "cases":[], "left_out":0, "error":""}]})
        };
        let mut both = [many("a"), many("b")];
        for (left_out, all) in [(0, 2), (3, 5)] {
            both[1]["found"][0]["left_out"] = left_out.into();
            conn.execute(
                "UPDATE kv SET value = ?1 WHERE key = 'verdict:V1:repros'",
                [serde_json::json!(both).to_string()],
            )
            .unwrap();
            let first = &load().attempts[0];
            assert_eq!(first.failed_tests.len(), 20);
            assert_eq!(first.failed_tests_left_out, Some(all));
        }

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
        assert_eq!(report.summary.0.key, MessageKey::PrepareDetailCheckFailed);
        assert_eq!(
            report.summary.0.args["check_id"],
            Scalar::Str("red_check".into())
        );

        // An end that no check, verdict or strike explains is no crash either.
        attempt("A6");
        assert_eq!(load().summary.0.key, MessageKey::BriefItemUnhold);
    }

    const T1: &str = "tests/test_a.py::test_one";
    const T2: &str = "tests/test_a.py::test_two";

    /// Rows of held cards of one lineage, as the manager writes them. Attempt `n` of a card
    /// runs from `10n` to `10n + 1`; what is decided about it follows at `10n + 2`.
    struct Rows {
        _dir: tempfile::TempDir,
        conn: Connection,
    }

    impl Rows {
        /// The cards `C00001` and `C00002`. The criterion of each runs only `criterion`.
        fn new(kind: &str, criterion: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
            orch_store::migrate(&mut conn).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
                   VALUES ('R1', '/tmp/r', '/tmp/r', 'main', 1);
                 INSERT INTO lineages (id, repo_id, owns_paths, test_ids, strikes, held, created_at, updated_at)
                   VALUES ('L1', 'R1', '[]', '[]', 3, 1, 1, 1);",
            )
            .unwrap();
            let spec = serde_json::json!({
                "done_criteria": [{"runner": "pytest", "argv": ["pytest", "-q", criterion]}]
            });
            for card in ["C00001", "C00002"] {
                conn.execute(
                    "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, hold_kind, created_at, updated_at)
                     VALUES (?1, 'G1', 'R1', 'L1', ?1, 'build', ?2, 'held', ?3, 1, 1)",
                    (card, spec.to_string(), kind),
                )
                .unwrap();
            }
            Self { _dir: dir, conn }
        }

        /// Attempt `A<n>`: it starts from the tree `t` and ends well with the tree `tree`.
        fn attempt(&self, card: &str, n: i64, tree: &str) {
            self.conn
                .execute(
                    "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, result_tree, started_at, ended_at, outcome)
                     VALUES ('A' || ?2, ?1, 'L1', 'build', 'claude.claude_plan.default.high', 'local', 'abcdef0', 't', ?3, 10 * ?2, 10 * ?2 + 1, 'succeeded')",
                    (card, n, tree),
                )
                .unwrap();
        }

        /// One stored check, replaced by a later check of the same trees as the store does.
        fn check(&self, purpose: &str, n: i64, tree: &str, outcome: &str, stage: &str) {
            self.conn
                .execute(
                    "INSERT INTO check_results (repo_id, purpose, from_tree, tree, config_key, outcome, report, card_id, attempt_id, checked_at)
                     VALUES ('R1', ?1, 't', ?3, 'k', ?4, json_object('stage', ?5, 'failures', 1), 'C00001', 'A' || ?2, 10 * ?2 + 2)
                     ON CONFLICT (repo_id, purpose, from_tree, tree, config_key) DO UPDATE SET
                       outcome = excluded.outcome, report = excluded.report,
                       attempt_id = excluded.attempt_id, checked_at = excluded.checked_at",
                    (purpose, n, tree, outcome, stage),
                )
                .unwrap();
        }

        /// The verdict `V<n>` on attempt `A<n>`, with one finding when it is a FAIL.
        fn verdict(&self, card: &str, n: i64, verdict: &str) {
            let findings = if verdict == "FAIL" {
                r#"[{"text":"Missing edge case"}]"#
            } else {
                "[]"
            };
            self.conn
                .execute(
                    "INSERT INTO verdicts (id, card_id, attempt_id, head_sha, patch_id, diff_sha256, verifier_offering, diversity, rubric_version, verdict, findings, repro_tests, created_at)
                     VALUES ('V' || ?2, ?1, 'A' || ?2, 'h', 'p', 'd', 'claude.claude_plan.default.high', 'same_vendor_diff_model', 'r', ?3, ?4, '[]', 10 * ?2 + 2)",
                    (card, n, verdict, findings),
                )
                .unwrap();
        }

        /// The strike of attempt `n`, which a strike counted at merge does not name.
        fn strike(
            &self,
            card: &str,
            n: i64,
            at_merge: bool,
            verdict: Option<&str>,
            tests: &[&str],
            reason: &str,
        ) {
            self.conn
                .execute(
                    "INSERT INTO lineage_strikes (lineage_id, card_id, test_ids, attempt_id, verdict_id, reason, created_at)
                     VALUES ('L1', ?1, ?3, iif(?4, NULL, 'A' || ?2), ?5, ?6, 10 * ?2 + 3)",
                    (
                        card,
                        n,
                        serde_json::json!(tests).to_string(),
                        at_merge,
                        verdict,
                        reason,
                    ),
                )
                .unwrap();
        }

        fn load(&self, card: &str) -> FailureDiagnosis {
            load_diagnosis(&self.conn, card, None, None, Vec::new())
                .unwrap()
                .unwrap()
        }
    }

    fn changed(paths: &[&str], truncated: bool) -> DiffView {
        let file = |path: &&str| orch_contract::DiffFile {
            path: (*path).to_owned(),
            status: "modified".to_owned(),
            added: 1,
            removed: 0,
            hunks: DisplayText::new("", TextOrigin::Worker),
            truncated: false,
            card_ids: None,
            card_kinds: None,
        };
        DiffView {
            base_short: "abcdef0".to_owned(),
            head_short: "abcdef1".to_owned(),
            files: paths.iter().map(file).collect(),
            truncated,
        }
    }

    #[test]
    fn the_size_line_claims_no_number_that_is_not_known() {
        let rows = Rows::new("strikes", T1);
        let third = |diff: Option<DiffView>, edits| {
            let report = load_diagnosis(&rows.conn, "C00001", diff, edits, Vec::new());
            report.unwrap().unwrap().summary.2
        };
        let counted = |line: &MessageRef, files, edits| {
            assert_eq!(line.key, MessageKey::DiagnosisDiffSize);
            assert_eq!(line.args["files"], Scalar::Int(files));
            assert_eq!(line.args["protected_edits"], Scalar::Int(edits));
        };
        counted(&third(None, None), 0, 0); // It never ran.

        rows.attempt("C00001", 1, "t1");
        let diff = changed(&["src/a.py", "conftest.py"], false);
        counted(&third(Some(diff.clone()), Some(1)), 2, 1);

        // A change that could not be read or counted, and one whose list of files was cut.
        let many: Vec<String> = (0..MAX_FILES).map(|n| format!("src/{n}.py")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        for (diff, edits) in [
            (None, None),
            (Some(diff), None),
            (Some(changed(&many, true)), Some(1)),
        ] {
            says_only_that_the_streak_holds_it(&third(diff, edits));
        }
    }

    #[test]
    fn a_hold_without_a_streak_and_without_a_change_to_read_names_no_streak() {
        for (kind, reason, outcome, key) in [
            (
                "infra",
                "the worker did not start",
                "transient",
                MessageKey::DiagnosisCheckNotRunRunnerCrashed,
            ),
            (
                "blocked",
                "blocked: spec_conflict",
                "succeeded",
                MessageKey::DiagnosisBlockedSpecConflict,
            ),
        ] {
            let rows = Rows::new(kind, T1);
            rows.attempt("C00001", 1, "one");
            rows.conn
                .execute("UPDATE cards SET hold_reason = ?1", [reason])
                .unwrap();
            rows.conn
                .execute("UPDATE attempts SET outcome = ?1", [outcome])
                .unwrap();
            let (held, _, size) = rows.load("C00001").summary;
            assert_eq!(held.key, key);
            assert_eq!(size, held, "{kind}");
        }
    }

    #[test]
    fn a_card_whose_merge_a_person_undid_names_that_merge_and_no_streak() {
        let rows = Rows::new("human_undo", T1);
        rows.attempt("C00001", 1, "one");
        rows.verdict("C00001", 1, "PASS");
        // Undone, built again, and undone once more.
        for (id, undoes) in [
            ("M9", None),
            ("M10", Some("M9")),
            ("M11", None),
            ("M12", Some("M11")),
        ] {
            let sql = "INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at, merged_at, revert_of)
                       SELECT ?1, 'R1', 'C00001', 'merged', n, n, n, ?2 FROM (SELECT count(*) AS n FROM merges)";
            rows.conn.execute(sql, (id, undoes)).unwrap();
        }
        let (cause, judged, size) = rows.load("C00001").summary;
        for line in [cause, judged, size] {
            assert_eq!(line.key, MessageKey::DiagnosisHumanUndo);
            assert_eq!(line.args["merge_id"], Scalar::Str("M11".into()));
        }
    }

    fn texts(lines: &[DisplayText]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[track_caller]
    fn names_only_the_check(line: &MessageRef, check: &str, times: i64) {
        let key = match times {
            1 => MessageKey::PrepareDetailCheckFailed,
            _ => MessageKey::DiagnosisSameGateCheck,
        };
        assert_eq!(line.key, key);
        assert_eq!(line.args["check_id"], Scalar::Str(check.into()));
        let counted = (times > 1).then_some(Scalar::Int(times));
        assert_eq!(line.args.get("times").cloned(), counted);
        assert!(line.text_args.is_empty());
    }

    #[track_caller]
    fn says_only_that_the_streak_holds_it(line: &MessageRef) {
        assert_eq!(line.key, MessageKey::BriefItemUnhold);
        assert_eq!(line.args["strikes"], Scalar::Int(3));
    }

    #[test]
    fn a_strike_counted_at_merge_names_the_recheck_or_the_failed_verdict() {
        let rows = Rows::new("strikes", T1);
        rows.attempt("C00001", 1, "one");
        rows.check("attempt", 1, "one", "pass", "done");
        rows.verdict("C00001", 1, "PASS");
        rows.check("recheck", 1, "merged", "fail", "full_test");
        let regressed = "tests passing on the base regressed on the candidate";
        rows.strike("C00001", 1, true, None, &[T1], regressed);
        let report = rows.load("C00001");
        names_only_the_check(&report.summary.0, "full_test", 1);
        // The judge passed it, so there was a review.
        says_only_that_the_streak_holds_it(&report.summary.1);
        assert_eq!(report.attempts[0].outcome, Outcome::TaskFail);
        assert_eq!(texts(&report.log_tail), [regressed]);

        // The candidate of the next attempt is a change the judge failed on another card.
        rows.attempt("C00002", 2, "two");
        rows.verdict("C00002", 2, "FAIL");
        rows.attempt("C00001", 3, "three");
        rows.verdict("C00001", 3, "PASS");
        let repeated = "candidate matches a failed verdict";
        rows.strike("C00001", 3, true, Some("V2"), &[T1], repeated);
        let report = rows.load("C00001");
        for line in [&report.summary.0, &report.summary.1] {
            assert_eq!(line.key, MessageKey::DiagnosisVerdictFail);
            assert_eq!(line.args["attempt"], Scalar::Int(2));
            assert_eq!(line.args["findings"], Scalar::Int(1));
        }
        assert_eq!(report.attempts[1].verdict, Some(VerdictValue::Fail));
        assert_eq!(texts(&report.judge_notes), ["Missing edge case"]);
        // The first strike stays with the attempt it was counted for.
        assert_eq!(report.attempts[0].check_stage.as_deref(), Some("full_test"));
        assert_eq!(texts(&report.log_tail), [regressed]);

        // The recheck of an attempt may have left no row of its own.
        rows.attempt("C00001", 4, "four");
        rows.verdict("C00001", 4, "PASS");
        rows.strike("C00001", 4, true, None, &[T1], regressed);
        names_only_the_check(&rows.load("C00001").summary.0, "recheck", 1);
    }

    #[test]
    fn failures_of_the_full_test_name_the_check_and_no_test() {
        let rows = Rows::new("strikes", T1);
        for (n, tree) in [(1, "one"), (2, "two")] {
            rows.attempt("C00001", n, tree);
            rows.check("attempt", n, tree, "fail", "full_test");
            rows.strike("C00001", n, false, None, &[T1], "full suite regression");
        }
        let report = rows.load("C00001");
        names_only_the_check(&report.summary.0, "full_test", 1);
        names_only_the_check(report.same_gate.as_ref().unwrap(), "full_test", 2);
        assert_eq!(report.summary.1.key, MessageKey::DiagnosisVerdictNotJudged);
    }

    #[test]
    fn an_acceptance_test_is_named_only_when_no_other_test_can_have_failed() {
        let failed = "acceptance criteria failed";
        for (criterion, tests, reason, known) in [
            (T1, &[T1][..], failed, true),
            // The criterion ran more than the one listed test.
            ("tests/test_a.py", &[T1], failed, false),
            (T1, &[T1, T2], failed, false),
            (T1, &[], failed, false),
            // No test ran.
            (T1, &[T1], "acceptance files differ from the pin", false),
        ] {
            let rows = Rows::new("strikes", criterion);
            for (n, tree) in [(1, "one"), (2, "two")] {
                rows.attempt("C00001", n, tree);
                rows.check("attempt", n, tree, "fail", "acceptance");
                rows.strike("C00001", n, false, None, tests, reason);
            }
            let report = rows.load("C00001");
            let same_gate = report.same_gate.as_ref().unwrap();
            if known {
                let line = &report.summary.0;
                assert_eq!(line.key, MessageKey::DiagnosisTestFailedAcceptance);
                assert_eq!(line.text_args["failed_test"].text, T1);
                assert_eq!(same_gate.key, MessageKey::DiagnosisSameGateAcceptance);
                assert_eq!(same_gate.text_args["failed_test"].text, T1);
            } else {
                names_only_the_check(&report.summary.0, "acceptance", 1);
                names_only_the_check(same_gate, "acceptance", 2);
                assert!(report.attempts.iter().all(|a| a.failed_tests.is_empty()));
            }
        }
    }

    #[test]
    fn a_hold_names_the_tests_its_check_says_failed_and_counts_the_rest() {
        let rows = Rows::new("strikes", T1);
        rows.attempt("C00001", 1, "one");
        rows.check("attempt", 1, "one", "fail", "full_test");
        rows.strike("C00001", 1, false, None, &[], "full suite regression");
        rows.conn
            .execute(
                "UPDATE check_results SET report = json_set(report, '$.failed_tests', \
                 json_array(?1, ?2), '$.failed_tests_left_out', 3)",
                [T2, T1],
            )
            .unwrap();
        let report = rows.load("C00001");
        let [attempt] = &report.attempts[..] else {
            panic!("{:?}", report.attempts);
        };
        let named: Vec<_> = attempt.failed_tests.iter().map(|t| t.text()).collect();
        assert_eq!(named, [T2, T1]);
        assert_eq!(attempt.failed_tests_left_out, Some(3));
        let line = &report.summary.0;
        assert_eq!(line.key, MessageKey::DiagnosisTestFailedFullTest);
        assert_eq!(line.text_args["failed_test"].text, T2);
    }

    #[test]
    fn a_blocked_hold_says_what_its_worker_lacks() {
        let rows = Rows::new("blocked", T1);
        rows.attempt("C00001", 1, "one");
        for (reason, key) in [
            ("spec_conflict", MessageKey::DiagnosisBlockedSpecConflict),
            (
                "needs_contract_change",
                MessageKey::DiagnosisBlockedNeedsContractChange,
            ),
            (
                "missing_subtask",
                MessageKey::DiagnosisBlockedMissingSubtask,
            ),
            ("missing_env", MessageKey::DiagnosisBlockedMissingEnv),
            ("missing_dependency", MessageKey::DiagnosisBlockedMissingEnv),
            // Nothing is made up for a reason that is not known.
            ("", MessageKey::BriefItemUnhold),
        ] {
            rows.conn
                .execute(
                    "UPDATE cards SET hold_reason = ?1",
                    [format!("blocked: {reason}")],
                )
                .unwrap();
            assert_eq!(rows.load("C00001").summary.0.key, key, "{reason}");
        }

        // A package that could not be installed: the end of what its manager printed.
        let before = rows.load("C00001").log_tail.len();
        let facts = serde_json::json!({"install_log": ["no matching version", "exit 1"]});
        rows.conn
            .execute("UPDATE cards SET hold_facts = ?1", [facts.to_string()])
            .unwrap();
        let log = rows.load("C00001").log_tail;
        assert_eq!(texts(&log[before..]), ["no matching version", "exit 1"]);
        assert!(log[before..].iter().all(|l| l.origin == TextOrigin::Worker));
    }

    #[test]
    fn a_blocked_hold_never_shows_a_failed_test_without_a_name() {
        for (tests, known) in [(&[T1][..], true), (&[T1, T2], false)] {
            let rows = Rows::new("blocked", T1);
            rows.attempt("C00001", 1, "one");
            rows.check("attempt", 1, "one", "fail", "acceptance");
            let facts = serde_json::json!({
                "checks": "fail", "check_report": "acceptance criteria failed", "test_ids": tests
            });
            rows.conn
                .execute("UPDATE cards SET hold_facts = ?1", [facts.to_string()])
                .unwrap();
            let line = rows.load("C00001").summary.1;
            if known {
                assert_eq!(line.key, MessageKey::DiagnosisTestFailedAcceptanceUncounted);
                assert_eq!(line.text_args["failed_test"].text, T1);
            } else {
                names_only_the_check(&line, "acceptance", 1);
            }
        }
    }

    /// Held for a skipped dependency after an acceptance failure that was counted.
    #[test]
    fn a_skipped_dependency_hold_keeps_a_counted_failure_counted() {
        let rows = Rows::new("blocked", T1);
        rows.attempt("C00001", 1, "one");
        rows.attempt("C00001", 2, "two");
        rows.check("attempt", 2, "two", "fail", "acceptance");
        rows.strike(
            "C00001",
            2,
            false,
            None,
            &[T1],
            "acceptance criteria failed",
        );
        let facts = serde_json::json!({"blocker": "dependency_cancelled", "card": "C00009"});
        rows.conn
            .execute("UPDATE cards SET hold_facts = ?1", [facts.to_string()])
            .unwrap();
        let report = rows.load("C00001");
        let (held, last, size) = report.summary;
        assert_eq!(size, held, "the change could not be read");
        assert_eq!(last.key, MessageKey::DiagnosisTestFailedAcceptance);
        assert_eq!(held.key, MessageKey::DiagnosisBlockedMissingSubtask);
        assert_eq!(held.args["attempt"], Scalar::Int(2));
        assert_eq!(last.args["attempt"], Scalar::Int(2));
        assert_eq!(last.text_args["failed_test"].text, T1);
    }

    #[test]
    fn a_strike_without_a_stored_check_is_a_failure_with_its_reason() {
        let rows = Rows::new("strikes", T1);
        rows.attempt("C00001", 1, "one");
        let unowned = "non-executing check failed (outside_owns)";
        rows.strike("C00001", 1, false, None, &[T1], unowned);
        let report = rows.load("C00001");
        names_only_the_check(&report.summary.0, "nonexec", 1);
        assert_eq!(report.attempts[0].outcome, Outcome::TaskFail);
        assert_eq!(texts(&report.log_tail), [unowned]);

        // The attempt row already says why: once is enough.
        rows.attempt("C00001", 2, "t");
        rows.conn
            .execute(
                "UPDATE attempts SET outcome = 'task_fail', reason = 'no change' WHERE id = 'A2'",
                [],
            )
            .unwrap();
        rows.strike("C00001", 2, false, None, &[T1], "no change");
        let report = rows.load("C00001");
        says_only_that_the_streak_holds_it(&report.summary.0);
        assert_eq!(texts(&report.log_tail), [unowned, "no change"]);
    }

    #[test]
    fn a_card_held_with_its_lineage_shows_the_strike_of_the_other_card() {
        let rows = Rows::new("strikes", T1);
        // Nothing says which card was struck (a strike counted before schema 3).
        let report = rows.load("C00002");
        says_only_that_the_streak_holds_it(&report.summary.0);
        says_only_that_the_streak_holds_it(&report.summary.1);

        rows.attempt("C00001", 1, "one");
        rows.verdict("C00001", 1, "FAIL");
        rows.strike(
            "C00001",
            1,
            false,
            Some("V1"),
            &[T1],
            "verifier failed the change",
        );
        let report = rows.load("C00002");
        assert_eq!(report.summary.0.key, MessageKey::DiagnosisVerdictFail);
        assert_eq!(report.summary.0.args["findings"], Scalar::Int(1));
        says_only_that_the_streak_holds_it(&report.summary.1);
        assert_eq!(texts(&report.judge_notes), ["Missing edge case"]);

        rows.attempt("C00001", 2, "two");
        rows.check("attempt", 2, "two", "fail", "full_test");
        rows.strike("C00001", 2, false, None, &[T1], "full suite regression");
        let report = rows.load("C00002");
        names_only_the_check(&report.summary.0, "full_test", 1);
        assert_eq!(texts(&report.log_tail), ["full suite regression"]);
        // The attempts stay those of the card that is shown.
        assert!(report.attempts.is_empty() && report.same_gate.is_none());
    }

    #[test]
    fn the_notes_of_another_cards_verdict_are_shown_once() {
        let rows = Rows::new("strikes", T1);
        rows.attempt("C00001", 1, "one");
        rows.verdict("C00001", 1, "FAIL");
        for n in [2, 3] {
            rows.attempt("C00002", n, "one");
            let why = "same change as a failed verdict";
            rows.strike("C00002", n, false, Some("V1"), &[T1], why);
        }
        let report = rows.load("C00002");
        assert_eq!(report.summary.0.key, MessageKey::DiagnosisVerdictFail);
        assert_eq!(texts(&report.judge_notes), ["Missing edge case"]);
        assert!(report.log_tail.is_empty());
    }

    #[test]
    fn a_failed_pin_after_a_passed_review_is_not_a_judge_failure() {
        let rows = Rows::new("strikes", T1);
        rows.attempt("C00001", 1, "one");
        rows.check("attempt", 1, "one", "pass", "done");
        rows.verdict("C00001", 1, "PASS");
        let why = "cannot pin acceptance: no acceptance test file to pin";
        rows.strike("C00001", 1, false, Some("V1"), &[T1], why);
        let report = rows.load("C00001");
        assert_eq!(report.attempts[0].outcome, Outcome::TaskFail);
        assert_eq!(report.attempts[0].verdict, Some(VerdictValue::Pass));
        names_only_the_check(&report.summary.0, "pin", 1);
        says_only_that_the_streak_holds_it(&report.summary.1);
        assert_eq!(texts(&report.log_tail), [why]);
    }

    #[test]
    fn an_attempt_keeps_its_failed_check_when_a_later_one_made_the_same_tree() {
        let rows = Rows::new("strikes", T1);
        for n in [1, 2] {
            rows.attempt("C00001", n, "same");
            rows.check("attempt", n, "same", "fail", "red_check");
            rows.strike(
                "C00001",
                n,
                false,
                None,
                &[T1],
                "the test card has no red check",
            );
        }
        let report = rows.load("C00001");
        for a in &report.attempts {
            assert_eq!(a.outcome, Outcome::TaskFail);
            assert_eq!(a.check_stage.as_deref(), Some("red_check"));
        }
        names_only_the_check(report.same_gate.as_ref().unwrap(), "red_check", 2);

        // The stored row now tells of another failure, so it is not that of the first two.
        rows.attempt("C00001", 3, "same");
        rows.check("attempt", 3, "same", "fail", "full_test");
        rows.strike("C00001", 3, false, None, &[T1], "full suite regression");
        let report = rows.load("C00001");
        let stages: Vec<_> = report
            .attempts
            .iter()
            .map(|a| a.check_stage.as_deref())
            .collect();
        assert_eq!(stages, [None, None, Some("full_test")]);
        assert_eq!(report.attempts[0].outcome, Outcome::TaskFail);
    }

    #[test]
    fn a_runner_crash_is_shown_when_the_runner_ended_badly() {
        let rows = Rows::new("infra", T1);
        rows.attempt("C00001", 1, "one");
        rows.conn
            .execute(
                "UPDATE attempts SET outcome = 'timeout_infra', reason = 'worker timed out'",
                [],
            )
            .unwrap();
        let summary = rows.load("C00001").summary;
        assert_eq!(summary.0.key, MessageKey::DiagnosisCheckNotRunRunnerCrashed);
        assert_eq!(summary.1.key, MessageKey::DiagnosisVerdictNotJudged);
    }

    #[test]
    fn mismatch_triggers_only_on_confirmed_served_model_not_cli_reported() {
        let offering = OfferingMeta {
            harness: "codex".into(),
            route: "codex_chatgpt".into(),
            model_alias: "default".into(),
            model: "model-a".into(),
            effort: Some("high".into()),
            model_vendor: "openai".into(),
            limit_owner: "openai:subscription".into(),
            disabled: None,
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

        // 4. The dated name of the requested model is that model.
        let dated = model_info_for_attempt(
            "codex.local.default.high",
            Some(&offering),
            None,
            Some("model-a-20260101".into()),
            &[],
        );
        assert!(!dated.mismatch);
    }

    #[test]
    fn a_model_name_is_cleaned_and_cut_for_a_screen() {
        assert_eq!(model_name(" model-a\n"), Some("model-a".to_owned()));
        assert_eq!(
            model_name("\u{1b}[31mmodel\u{7}-a"),
            Some("model-a".to_owned())
        );
        assert_eq!(model_name(" \u{1b}[0m "), None);
        assert_eq!(model_name(&"m".repeat(200)).unwrap().len(), 80);
    }
}
