//! What a briefing says beyond its counts (DESIGN.md §26.6, §27.10): who did the work, how
//! far it moved each plan limit, how to try the result and what it rests on. Everything is
//! read from stored records; a value without a record behind it is left empty.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use orch_contract::ids::Kind;
use orch_contract::{
    BriefItem, BriefItemKind, BriefStats, Briefing, ChangeSize, CliBlock, DisplayText, JudgeNote,
    LimitDelta, MessageKey, MessageRef, ModelConfidence, ModelInfo, ModelPair, ModelUsage,
    NoteSeverity, OneWayFlag, OutputBlock, ProofArtifact, ProofBundle, ProofKind, ProofPath,
    Scalar, SpecAmendment, TargetRef, TextOrigin, TodoKind, TrustedBase, WebBlock,
};
use orch_store::read::{CardRow, GoalRow};
use orch_store::{Connection, StoreError, read, v4};
use serde::Deserialize as _;
use serde_json::Value;

use crate::diff::diff_stats;
use crate::gitops::Canonical;
use crate::manager::live::READING_HOLDS_S;
use crate::manager::{draft_pr, nonexec, oneway, packages};
use crate::model::CardKind;
use crate::pasted;
use crate::phase0::gate;
use crate::phase0::proof::{ProofSelector, address_to_try, load_bundle, to_try};
use crate::pystr::py_prefix;
use crate::quota::{SAME_RESET_S, WEEKLY};
use crate::router::same_model;
use crate::uxview::message;

struct Offering {
    harness: String,
    model: String,
    alias: String,
    vendor: String,
    account: String,
}

type Offerings = HashMap<String, Offering>;

/// One attempt or verdict: the offering asked for and the model that answered, if known.
struct Run {
    /// The attempt, or the one the verdict is about.
    attempt: String,
    offering: String,
    served: Option<String>,
    /// The vendor and model the run itself recorded. An alias can be pointed at another model
    /// later.
    asked: Option<(String, String)>,
    judged: bool,
}

fn offerings(conn: &Connection) -> Result<Offerings, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, model, model_alias, model_vendor, limit_owner, harness FROM offerings",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            Offering {
                model: r.get(1)?,
                alias: r.get(2)?,
                vendor: r.get(3)?,
                account: r.get(4)?,
                harness: r.get(5)?,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The work of one goal, or with no goal the work that overlaps `from..=to`. A person's own
/// fix is an attempt row but no model's work.
fn runs(
    conn: &Connection,
    goal_id: Option<&str>,
    from: f64,
    to: f64,
) -> Result<Vec<Run>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT a.offering_id, a.served_model, k.value, 0, a.id FROM attempts a \
         JOIN cards c ON c.id = a.card_id \
         LEFT JOIN kv k ON k.key = 'attempt:' || a.id || ':builder' \
         WHERE a.host_id != 'human' \
           AND ((?1 IS NULL AND a.started_at <= ?3 AND COALESCE(a.ended_at, ?3) >= ?2) \
                OR c.goal_id = ?1) \
         UNION ALL \
         SELECT v.verifier_offering, v.served_model, k.value, 1, v.attempt_id FROM verdicts v \
         JOIN cards c ON c.id = v.card_id \
         LEFT JOIN kv k ON k.key = 'verdict:' || v.id || ':verifier' \
         WHERE (?1 IS NULL AND v.created_at BETWEEN ?2 AND ?3) OR c.goal_id = ?1",
    )?;
    let rows = stmt.query_map((goal_id, from, to), |r| {
        Ok(Run {
            offering: r.get(0)?,
            served: r
                .get::<_, Option<String>>(1)?
                .filter(|s| !s.trim().is_empty()),
            asked: r
                .get::<_, Option<String>>(2)?
                .and_then(|text| recorded(&text)),
            judged: r.get(3)?,
            attempt: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The vendor and model of an `attempt:<id>:builder` or `verdict:<id>:verifier` record.
fn recorded(text: &str) -> Option<(String, String)> {
    let value: Value = serde_json::from_str(text).ok()?;
    let field = |name: &str| value[name].as_str().filter(|s| !s.trim().is_empty());
    Some((
        field("model_vendor")?.to_owned(),
        field("model")?.to_owned(),
    ))
}

/// The company of the model that answered. Empty when the records do not say: a served model
/// that is not the one asked for is not credited to the company of the one asked for.
fn vendor_of(run: &Run, offerings: &Offerings) -> String {
    let asked = offerings.get(&run.offering);
    let Some(served) = run.served.as_deref() else {
        return match &run.asked {
            Some((vendor, _)) => vendor.clone(),
            None => asked.map(|o| o.vendor.clone()).unwrap_or_default(),
        };
    };
    if let Some((vendor, _)) = run.asked.as_ref().filter(|(_, m)| same_model(m, served)) {
        return vendor.clone();
    }
    let matches = |o: &&Offering| !o.model.is_empty() && same_model(&o.model, served);
    if let Some(o) = asked.filter(matches) {
        return o.vendor.clone();
    }
    let vendors: BTreeSet<&str> = offerings
        .values()
        .filter(matches)
        .map(|o| o.vendor.as_str())
        .collect();
    match vendors.len() {
        1 => vendors.into_iter().collect(),
        _ => String::new(),
    }
}

/// The served model when the CLI reported it, else the name of the one asked for.
fn label_of(run: &Run, offerings: &Offerings) -> String {
    if let Some(served) = &run.served {
        return served.clone();
    }
    if let Some((_, model)) = &run.asked {
        return model.clone();
    }
    offerings
        .get(&run.offering)
        .and_then(|o| {
            [&o.model, &o.alias]
                .into_iter()
                .find(|n| !n.trim().is_empty())
        })
        .unwrap_or(&run.offering)
        .clone()
}

fn models(runs: &[Run], offerings: &Offerings) -> Vec<ModelUsage> {
    let mut by_model: BTreeMap<(String, String), ModelUsage> = BTreeMap::new();
    let served: BTreeSet<(&str, String)> = runs
        .iter()
        .filter_map(|r| Some((r.served.as_deref()?, vendor_of(r, offerings))))
        .collect();
    for run in runs {
        let (mut label, vendor) = (label_of(run, offerings), vendor_of(run, offerings));
        // A run that reported no model joins the line of the one model it can have been.
        if run.served.is_none() {
            let mut alike = served
                .iter()
                .filter(|(s, v)| *v == vendor && same_model(&label, s));
            if let (Some((only, _)), None) = (alike.next(), alike.next()) {
                label = (*only).to_owned();
            }
        }
        let usage = by_model
            .entry((label.clone(), vendor.clone()))
            .or_insert(ModelUsage {
                label,
                vendor,
                attempts: 0,
                verdicts: 0,
                confirmed: true,
            });
        if run.judged {
            usage.verdicts += 1;
        } else {
            usage.attempts += 1;
        }
        usage.confirmed &= run.served.is_some();
    }
    let mut out: Vec<ModelUsage> = by_model.into_values().collect();
    // Stable: ties keep the order of their names.
    out.sort_by_key(|m| (-m.attempts, -m.verdicts));
    out
}

/// How many percent points the account's weekly window rose from the last reading before the
/// period (or else the first one in it) to the last one in it. A reading from long before the
/// period is not where it began: others may have used the account since.
fn weekly_rise(
    conn: &Connection,
    account: &str,
    from: f64,
    to: f64,
) -> Result<Option<f64>, StoreError> {
    for window in WEEKLY {
        let mut read = v4::list_quota_observations(conn, account, window)?;
        read.retain(|o| o.observed_at <= to);
        let Some(last) = read.last().filter(|o| o.observed_at > from) else {
            continue;
        };
        // A window that had ended before the period began says nothing about it.
        let before = read.iter().rposition(|o| {
            o.observed_at <= from
                && from - o.observed_at <= READING_HOLDS_S
                && o.resets_at.is_none_or(|end| end > from)
        });
        let Some(first) = before.or_else(|| read.iter().position(|o| o.observed_at > from)) else {
            continue;
        };
        let span = &read[first..];
        let one_window = span.iter().all(|o| match (o.resets_at, last.resets_at) {
            (Some(a), Some(b)) => (a - b).abs() < SAME_RESET_S,
            (a, b) => a == b,
        });
        let rise = last.used_frac - span[0].used_frac;
        if span.len() > 1 && one_window && rise >= 0.0 {
            return Ok(Some((rise * 10_000.0).round() / 100.0));
        }
    }
    Ok(None)
}

/// The models that worked and judged, and what that moved on each account they used.
pub(super) fn work(
    conn: &Connection,
    goal_id: Option<&str>,
    from: f64,
    to: f64,
) -> Result<(Vec<ModelUsage>, Vec<LimitDelta>), StoreError> {
    let offerings = offerings(conn)?;
    let runs = runs(conn, goal_id, from, to)?;
    let accounts: BTreeSet<&str> = runs
        .iter()
        .filter_map(|r| offerings.get(&r.offering))
        .map(|o| o.account.as_str())
        .filter(|a| !a.is_empty())
        .collect();
    let limits = accounts
        .into_iter()
        .map(|account| {
            Ok(LimitDelta {
                account: account.to_owned(),
                vendor: account.split(':').next().unwrap_or_default().to_owned(),
                used_pct_delta: weekly_rise(conn, account, from, to)?,
            })
        })
        .collect::<Result<_, StoreError>>()?;
    Ok((models(&runs, &offerings), limits))
}

fn item(
    kind: BriefItemKind,
    goal_id: &str,
    key: MessageKey,
    args: &[(&str, Scalar)],
) -> Option<BriefItem> {
    Some(BriefItem {
        kind,
        target: Some(TargetRef::new(Kind::Goal, goal_id).ok()?),
        message: MessageRef {
            key,
            args: args
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.clone()))
                .collect(),
            text_args: BTreeMap::new(),
        },
    })
}

fn count(n: usize) -> Scalar {
    Scalar::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

/// The goals that reached the person's repository in the period.
pub(super) fn landed(conn: &Connection, from: f64, to: f64) -> Result<Vec<BriefItem>, StoreError> {
    let mut out = Vec::new();
    for (goal_id, landings) in v4::list_landings_of_goals(conn, |_| true)? {
        // What came last is where the goal is now: one that was undone again is no news.
        let Some(last) = landings.last().filter(|l| {
            l.state == "landed"
                && l.undo_of_merge_id.is_none()
                && l.updated_at >= from
                && l.updated_at <= to
        }) else {
            continue;
        };
        let kind = BriefItemKind::Other("landed".to_owned());
        let goal = ("goal_id", Scalar::Str(goal_id.clone()));
        let told = if last.target == "main" {
            let mut told = item(kind, &goal_id, MessageKey::BriefItemLandedMain, &[goal]);
            if let Some(told) = &mut told {
                let branch = crate::uxview::shown(&last.branch, TextOrigin::Engine);
                told.message.text_args.insert("branch".to_owned(), branch);
            }
            told
        } else {
            let url = match last.target.as_str() {
                "draft_pr" => draft_pr::of_goal(conn, &goal_id)?.and_then(|d| d.url),
                _ => None,
            };
            let to = (
                "ref",
                Scalar::Str(url.unwrap_or_else(|| last.branch.clone())),
            );
            item(kind, &goal_id, MessageKey::BriefItemLanded, &[goal, to])
        };
        out.extend(told.map(|told| (last.updated_at, told)));
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(out.into_iter().map(|(_, told)| told).collect())
}

/// What the evidence of a goal found wrong; `None` when all of it holds.
pub(super) fn proof_found(bundle: &ProofBundle) -> Option<BriefItem> {
    let of = |wrong: &dyn Fn(&ProofArtifact) -> bool| {
        bundle.artifacts.iter().filter(|a| wrong(a)).count()
    };
    let found = [
        ("failed", of(&|a| a.status == "fail" && !a.flaky)),
        ("flaky", of(&|a| a.flaky)),
        ("not_run", of(&|a| a.status == "skipped")),
        ("unexercised", bundle.unexercised_transitions.len()),
    ];
    if found.iter().all(|(_, n)| *n == 0) {
        return None;
    }
    item(
        BriefItemKind::Todo(TodoKind::ProofFailed),
        &bundle.goal_id,
        MessageKey::BriefItemProofFailed,
        &found.map(|(name, n)| (name, count(n))),
    )
}

/// The open goals with work left, and how much.
pub(super) fn goals_left(goals: &[GoalRow], cards: &[CardRow]) -> Vec<BriefItem> {
    goals
        .iter()
        .filter_map(|goal| {
            let left = cards
                .iter()
                .filter(|c| c.goal_id == goal.id)
                .filter(|c| !matches!(c.state.as_str(), "merged" | "cancelled"))
                .count();
            (left > 0).then(|| {
                item(
                    BriefItemKind::Other("goal_open".to_owned()),
                    &goal.id,
                    MessageKey::BriefItemGoalOpen,
                    &[("cards_left", count(left))],
                )
            })?
        })
        .collect()
}

/// What was paid beyond the subscriptions in the period; `None` when nothing was.
pub(super) fn paid(
    conn: &Connection,
    goal_id: Option<&str>,
    from: f64,
    to: f64,
) -> Result<Option<f64>, StoreError> {
    Ok(conn.query_row(
        "SELECT SUM(l.usd_est) FROM ledger l LEFT JOIN attempts a ON a.id = l.attempt_id \
         LEFT JOIN cards c ON c.id = a.card_id \
         WHERE l.paid = 1 AND l.ts >= ?2 AND l.ts <= ?3 \
           AND (?1 IS NULL OR COALESCE(l.goal_id, c.goal_id) = ?1)",
        (goal_id, from, to),
        |r| r.get(0),
    )?)
}

/// The hard-to-undo parts of the changes that are on main (§25.6): those of one goal, or with
/// no goal those merged in the period. A change that was undone since is none.
pub(super) fn one_way(
    conn: &Connection,
    goal_id: Option<&str>,
    from: f64,
    to: f64,
) -> Result<(Vec<OneWayFlag>, Option<i64>), StoreError> {
    let mut stmt = conn.prepare(
        "SELECT c.id FROM cards c WHERE c.state = 'merged' AND (?1 IS NULL OR c.goal_id = ?1) \
           AND (?1 IS NOT NULL OR EXISTS (SELECT 1 FROM merges m WHERE m.card_id = c.id \
                AND m.status = 'merged' AND m.revert_of IS NULL \
                AND COALESCE(m.merged_at, m.updated_at) BETWEEN ?2 AND ?3)) ORDER BY c.id",
    )?;
    let cards = stmt
        .query_map((goal_id, from, to), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut flags: Vec<_> = packages::added(conn, goal_id, from, to)?
        .into_iter()
        .collect();
    for card in cards {
        flags.extend(oneway::of_card(conn, &card)?);
    }
    // Stable: the cards of one kind keep their order.
    flags.sort_by_key(|f| f.kind);
    let left_out = flags.len().saturating_sub(OneWayFlag::LIST_MAX);
    flags.truncate(OneWayFlag::LIST_MAX);
    Ok((flags, i64::try_from(left_out).ok().filter(|n| *n > 0)))
}

/// What changed on the way from what was asked (§25.6): the held cards a person edited, skipped
/// or replaced by the new plan of a premise review, and the cards the planner changed for their
/// feedback, which it never weakens. The weakened ones first.
pub(super) fn amendments(
    conn: &Connection,
    goal_id: &str,
) -> Result<Vec<SpecAmendment>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT c.id, json_extract(e.payload, '$.change'), \
           iif(e.kind = 'unheld', 'human', 'auto') FROM events e \
         JOIN cards c ON c.id = json_extract(e.subject_ids, '$.card') \
         WHERE e.kind IN ('unheld', 'card_state') AND c.goal_id = ?1 \
           AND json_type(e.payload, '$.change') = 'object' ORDER BY e.n",
    )?;
    let rows = stmt.query_map([goal_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (card_id, change, decided_by) = row?;
        let change: Value = serde_json::from_str(&change)
            .map_err(|_| StoreError::Invalid("an event is not JSON"))?;
        let attempt = change["attempt"].as_str();
        out.push(SpecAmendment {
            card_id,
            kind: change["kind"].as_str().unwrap_or("neutral").to_owned(),
            tests: change["tests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str().map(str::to_owned))
                .collect(),
            evidence: attempt
                .and_then(|id| TargetRef::new(Kind::Attempt, id).ok())
                .into_iter()
                .collect(),
            decided_by: change["by"].as_str().unwrap_or(&decided_by).to_owned(),
        });
    }
    out.sort_by_key(|a| a.kind != "weaken");
    Ok(out)
}

/// The card and the judge of each PASS of the goal that counted: one that can open the merge
/// gate, on the work of a card that was kept. A PASS on work that was done again afterwards did
/// not count. One of the model that built it counts only where the person accepted that for the
/// goal (§23.1) and no other model let the same work through.
fn passes(conn: &Connection, goal_id: &str) -> Result<Vec<(String, Run)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT v.card_id, v.attempt_id, v.verifier_offering, v.served_model, k.value \
         FROM verdicts v JOIN cards c ON c.id = v.card_id \
         LEFT JOIN kv k ON k.key = 'verdict:' || v.id || ':verifier' \
         WHERE c.goal_id = ?1 AND c.state != 'cancelled' AND v.verdict = 'PASS' \
           AND (v.diversity != 'same_model_fresh' OR ?2 AND NOT EXISTS ( \
                SELECT 1 FROM verdicts o WHERE o.card_id = v.card_id \
                  AND o.attempt_id = v.attempt_id AND o.verdict = 'PASS' \
                  AND o.diversity != 'same_model_fresh')) \
         ORDER BY v.created_at, v.rowid",
    )?;
    let one = v4::single_judges(conn)?.contains_key(goal_id);
    let rows = stmt.query_map((goal_id, one), |r| {
        Ok((
            r.get::<_, String>(0)?,
            Run {
                attempt: r.get(1)?,
                offering: r.get(2)?,
                served: r
                    .get::<_, Option<String>>(3)?
                    .filter(|s| !s.trim().is_empty()),
                asked: r
                    .get::<_, Option<String>>(4)?
                    .and_then(|text| recorded(&text)),
                judged: true,
            },
        ))
    })?;
    let mut passes: Vec<(String, Run)> = rows.collect::<Result<_, _>>()?;
    let last: HashMap<String, String> = passes
        .iter()
        .map(|(card, run)| (card.clone(), run.attempt.clone()))
        .collect();
    passes.retain(|(card, run)| last.get(card) == Some(&run.attempt));
    Ok(passes)
}

/// The companies of the judges whose PASS counted.
fn judges(
    conn: &Connection,
    goal_id: &str,
    offerings: &Offerings,
) -> Result<Vec<String>, StoreError> {
    let vendors: BTreeSet<String> = passes(conn, goal_id)?
        .iter()
        .map(|(_, run)| vendor_of(run, offerings))
        .filter(|v| !v.is_empty())
        .collect();
    Ok(vendors.into_iter().collect())
}

/// The checks the merged work of the goal passed, each once, in the order they ran.
fn checks(conn: &Connection, goal_id: &str) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT r.report FROM check_results r JOIN cards c ON c.id = r.card_id \
         WHERE c.goal_id = ?1 AND c.state = 'merged' AND r.outcome IN ('pass', 'flaky') \
           AND r.purpose IN ('attempt', 'recheck') \
         ORDER BY r.checked_at, r.id",
    )?;
    let mut rows = stmt.query([goal_id])?;
    let mut out: Vec<String> = Vec::new();
    while let Some(row) = rows.next()? {
        // A check an older version stored does not say what ran.
        let report: Value = serde_json::from_str(&row.get::<_, String>(0)?).unwrap_or_default();
        for check in report["ran"].as_array().into_iter().flatten() {
            if let Some(check) = check.as_str()
                && !out.iter().any(|c| c == check)
            {
                out.push(check.to_owned());
            }
        }
    }
    Ok(out)
}

/// What the records say of the model of one run.
fn info_of(run: &Run, offerings: &Offerings) -> ModelInfo {
    let asked = offerings.get(&run.offering);
    let named = |name: &String| (!name.trim().is_empty()).then(|| name.clone());
    let requested = match &run.asked {
        Some((_, model)) => Some(model.clone()),
        None => asked.and_then(|o| named(&o.model)),
    };
    let mismatch = match (&requested, &run.served) {
        (Some(requested), Some(served)) => !same_model(requested, served),
        _ => false,
    };
    ModelInfo {
        harness: asked.map(|o| o.harness.clone()).unwrap_or_default(),
        cli_version: None,
        vendor: vendor_of(run, offerings),
        alias: asked.and_then(|o| named(&o.alias)),
        confidence: match (&run.served, &requested) {
            (Some(_), _) => ModelConfidence::ServedConfirmed,
            (None, Some(_)) => ModelConfidence::Requested,
            (None, None) => ModelConfidence::Unknown,
        },
        requested,
        reported: None,
        served: run.served.iter().cloned().collect(),
        effort: None,
        mismatch,
    }
}

/// Which model made and which one judged the goal's cards, by the PASSes that counted. `None`
/// when there are none. A person's own fix has no maker here.
pub(super) fn pairs(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<Vec<ModelPair>>, StoreError> {
    let offerings = offerings(conn)?;
    let makers: HashMap<String, Run> = runs(conn, Some(goal_id), 0.0, 0.0)?
        .into_iter()
        .filter(|r| !r.judged)
        .map(|r| (r.attempt.clone(), r))
        .collect();
    let name = |run: &Run| (vendor_of(run, &offerings), label_of(run, &offerings));
    let mut by_pair = BTreeMap::new();
    for (card, judge) in passes(conn, goal_id)? {
        let Some(maker) = makers.get(&judge.attempt) else {
            continue;
        };
        let (_, cards) = by_pair
            .entry((name(maker), name(&judge)))
            .or_insert_with(|| {
                let models = (info_of(maker, &offerings), info_of(&judge, &offerings));
                (models, BTreeSet::new())
            });
        cards.insert(card);
    }
    let mut out: Vec<ModelPair> = by_pair
        .into_values()
        .map(|((maker, judge), cards)| ModelPair {
            maker,
            judge,
            cards: i64::try_from(cards.len()).unwrap_or(i64::MAX),
        })
        .collect();
    // Stable: ties keep the order of their names.
    out.sort_by_key(|p| -p.cards);
    out.truncate(BriefStats::PAIRS_MAX);
    Ok((!out.is_empty()).then_some(out))
}

/// What the goal's merges changed, against where they started.
pub(super) struct Change {
    pub(super) size: ChangeSize,
    protected: i64,
}

/// `None` when somebody else moved main between two merges of the goal, so that no comparison of
/// two commits shows the goal alone, and when git cannot say.
pub(super) fn change(
    conn: &Connection,
    git: &Canonical,
    goal_id: &str,
) -> Result<Option<Change>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT m.expected_old_sha, m.candidate_sha FROM merges m \
         JOIN cards c ON c.id = m.card_id WHERE c.goal_id = ?1 AND m.status = 'merged' \
           AND m.expected_old_sha != '' AND m.candidate_sha != '' \
         ORDER BY COALESCE(m.merged_at, m.updated_at), m.rowid",
    )?;
    let mut rows = stmt.query([goal_id])?;
    let mut range: Option<(String, String)> = None;
    while let Some(row) = rows.next()? {
        let (old, new): (String, String) = (row.get(0)?, row.get(1)?);
        range = match range {
            None => Some((old, new)),
            Some((base, head)) if head == old => Some((base, new)),
            Some(_) => return Ok(None),
        };
    }
    let Some((base, head)) = range else {
        return Ok(None);
    };
    let Ok(stat) = diff_stats(&git.path, &base, &head) else {
        return Ok(None);
    };
    // As for a build, whose every protected file counts.
    let protected = git
        .changes::<&str>(&base, &head, &[])
        .and_then(|changes| nonexec::protected_edits(git, &changes, CardKind::Build));
    let Ok(protected) = protected else {
        return Ok(None);
    };
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    Ok(Some(Change {
        size: ChangeSize {
            files: count(stat.files_changed),
            added: stat.added,
            removed: stat.removed,
        },
        protected: count(protected),
    }))
}

/// What the judges remarked on the merged work and let through, the worst first. `None` when
/// none of it was judged.
pub(super) fn judge_notes(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<Vec<JudgeNote>>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT v.card_id, v.findings FROM verdicts v JOIN cards c ON c.id = v.card_id \
         WHERE c.goal_id = ?1 AND c.state = 'merged' AND v.verdict = 'PASS' \
           AND v.attempt_id = (SELECT l.attempt_id FROM verdicts l WHERE l.card_id = c.id \
               AND l.verdict = 'PASS' ORDER BY l.created_at DESC, l.rowid DESC LIMIT 1) \
         ORDER BY v.created_at, v.rowid",
    )?;
    let mut rows = stmt.query([goal_id])?;
    let mut notes: Option<Vec<JudgeNote>> = None;
    while let Some(row) = rows.next()? {
        let notes = notes.get_or_insert_default();
        let findings: Value = serde_json::from_str(&row.get::<_, String>(1)?).unwrap_or_default();
        for finding in findings.as_array().into_iter().flatten() {
            let severity = NoteSeverity::deserialize(&finding["severity"]);
            let (Ok(severity), Some(text)) = (severity, finding["text"].as_str()) else {
                continue;
            };
            let cut = py_prefix(text, JudgeNote::TEXT_MAX_CHARS);
            let mut shown = DisplayText::new(cut, TextOrigin::Model);
            shown.truncated = cut.len() < text.len();
            notes.push(JudgeNote {
                card_id: row.get(0)?,
                severity,
                text: shown,
            });
        }
    }
    if let Some(notes) = &mut notes {
        // Stable: notes as bad as each other keep the order of the judgments.
        notes.sort_by_key(|n| n.severity);
        notes.truncate(Briefing::JUDGE_NOTES_MAX);
    }
    Ok(notes)
}

/// How many tests of the goal were refused because they pass without the work they are for
/// (§27.8 rule 11). `None` when a refusal was written down before they were counted.
fn false_tests(conn: &Connection, goal_id: &str) -> Result<Option<i64>, StoreError> {
    let (uncounted, tests) = conn.query_row(
        "SELECT COALESCE(SUM(json_type(e.payload, '$.false_tests') IS NULL), 0), \
             COUNT(DISTINCT t.value) \
         FROM events e JOIN cards c ON c.id = json_extract(e.subject_ids, '$.card') \
         LEFT JOIN json_each(e.payload, '$.false_tests') t \
         WHERE e.kind = 'check_failed' AND c.goal_id = ?1 \
           AND json_extract(e.payload, '$.stage') = 'red_check'",
        [goal_id],
        |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)),
    )?;
    Ok((uncounted == 0).then_some(tests))
}

/// The pinned tests the goal's cards had to pass, the checks that ran, who judged them and which
/// services were replaced. `None` when the goal pinned none.
pub(super) fn trusted_base(
    conn: &Connection,
    goal_id: &str,
    change: Option<&Change>,
) -> Result<Option<TrustedBase>, StoreError> {
    let of_goal = read::CardFilter {
        goal_id: Some(goal_id),
        ..Default::default()
    };
    let cards: Vec<read::CardRow> = read::list_cards(conn, of_goal)?
        .into_iter()
        .filter(|c| c.state != "cancelled")
        .collect();
    let pins: HashMap<&str, &str> = cards
        .iter()
        .filter_map(|c| Some((c.id.as_str(), c.acceptance_ref.as_deref()?)))
        .filter(|(_, pin)| !pin.is_empty())
        .collect();
    let mut refs = BTreeSet::new();
    let mut tests = BTreeSet::new();
    for card in &cards {
        let named = &card.spec["acceptance"];
        let Some(pin) = named["card"].as_str().and_then(|id| pins.get(id)) else {
            continue;
        };
        for test in named["test_ids"].as_array().into_iter().flatten() {
            if let Some(test) = test.as_str() {
                refs.insert(*pin);
                tests.insert(test);
            }
        }
    }
    if tests.is_empty() {
        return Ok(None);
    }
    Ok(Some(TrustedBase {
        acceptance_ref: refs.into_iter().collect::<Vec<_>>().join(", "),
        acceptance_count: i64::try_from(tests.len()).unwrap_or(i64::MAX),
        checks: checks(conn, goal_id)?,
        judge_vendors: judges(conn, goal_id, &offerings(conn)?)?,
        stubs_assumptions: assumptions(conn, goal_id)?,
        protected_changes: change.map(|c| c.protected),
        false_tests_blocked: false_tests(conn, goal_id)?,
    }))
}

/// The services that were replaced, and that a metric was scored on this machine beside the work
/// (§27.8 rule 3).
fn assumptions(conn: &Connection, goal_id: &str) -> Result<Vec<MessageRef>, StoreError> {
    let mut out = stand_ins(conn, goal_id)?;
    let scored: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM goals g JOIN proof_bundles b ON b.goal_id = g.id \
             JOIN proof_artifacts a ON a.bundle_id = b.id \
             WHERE g.id = ?1 AND g.metric_scoring = 'local' AND a.metric_json IS NOT NULL)",
        [goal_id],
        |r| r.get(0),
    )?;
    if scored {
        out.push(message(MessageKey::BriefAssumeLocalScoring, &[]));
    }
    Ok(out)
}

/// The services of the goal's design that the checks and proofs did not call.
fn stand_ins(conn: &Connection, goal_id: &str) -> Result<Vec<MessageRef>, StoreError> {
    let design = gate::design(conn, goal_id)?;
    let mocks = design.map(|bp| bp.contracts.environment.external_api_mocks);
    Ok(mocks
        .into_iter()
        .flatten()
        .map(|mock| MessageRef {
            key: MessageKey::BriefStubLoopback,
            args: BTreeMap::new(),
            text_args: BTreeMap::from([(
                "stub".to_owned(),
                DisplayText::new(mock.name, TextOrigin::Model),
            )]),
        })
        .collect())
}

/// The commands the plan shows the result works with, each once, as lines that run when
/// pasted. A step that is meant to fail or be cancelled is no way to try the result.
pub(super) fn outputs(conn: &Connection, goal_id: &str) -> Result<Vec<OutputBlock>, StoreError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let steps = gate::steps(conn, goal_id)?.into_iter();
    for (milestone, step) in steps.flat_map(|(m, s)| s.into_iter().map(move |s| (m, s))) {
        let served = step.kind == ProofKind::HttpCheck;
        if !(served || step.kind == ProofKind::CliTranscript) || step.path != ProofPath::Success {
            continue;
        }
        let Some(mut run) = to_try(&step) else {
            continue;
        };
        if !seen.insert((run.argv.clone(), step.stdin.clone())) {
            continue;
        }
        run.display = pasted::line(&run, step.stdin.as_deref());
        if served {
            let shown = load_bundle(conn, ProofSelector::Goal(goal_id, Some(milestone)))?;
            out.push(OutputBlock::WebBlock(WebBlock {
                run,
                url: address_to_try(&step),
                smoke_ok: shown.is_some_and(|b| {
                    b.artifacts.iter().any(|a| {
                        a.proof_id.as_ref() == Some(&step.proof_id)
                            && a.status == "pass"
                            && !a.flaky
                    })
                }),
            }));
            continue;
        }
        let expect = step.expect.stdout_contains.join(", ");
        out.push(OutputBlock::CliBlock(CliBlock {
            run,
            example_stdin: step.stdin,
            expect: (!expect.is_empty()).then_some(expect),
        }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use orch_contract::{
        Blueprint, CommandSpec, EnvVar, LimitDelta, MessageKey, MessageRef, ModelConfidence,
        ModelUsage, OutputBlock, ProofKind, ProofPath, ProofStep, TrustedBase,
    };
    use orch_store::{Connection, v4};
    use serde_json::{Value, json};

    use crate::phase0::blueprint::save_blueprint;
    use crate::uxview::briefing::{generate_away_briefing, generate_goal_done_briefing};

    const NOW: f64 = 1_765_400_000.0;
    const WEEK_END: f64 = NOW + 400_000.0;
    const PIN: &str = "refs/orch/acceptance/C00001";

    /// A goal with a merged test card (pinned) and a merged build card naming two of its tests.
    fn setup() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/src', '/tmp/can', 'main', ?1)",
                [NOW - 500.0],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: "G3",
                    repo_id: "R1",
                    prompt: "demo",
                    state: "active",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(NOW - 300.0),
                },
                NOW - 300.0,
            )?;
            v4::set_goal_phase(tx, "G3", "running", NOW - 300.0)?;
            orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], NOW - 300.0)?;
            let test_spec = json!({});
            let build_spec = json!({"acceptance": {
                "card": "C00001",
                "paths": ["tests/test_a.py"],
                "test_ids": ["tests/test_a.py::test_one", "tests/test_a.py::test_two"],
            }});
            let card = |id, slug, kind, spec, acceptance_ref| orch_store::work::NewCard {
                id,
                goal_id: "G3",
                repo_id: "R1",
                lineage_id: "L1",
                slug,
                kind,
                spec,
                depends_on: &[],
                state: "merged",
                acceptance_ref,
                acceptance_hashes: &[],
                hold_reason: None,
                hold_kind: None,
                created_at: Some(NOW - 200.0),
            };
            orch_store::work::insert_cards(
                tx,
                &[
                    card("C00001", "tests", "test", &test_spec, Some(PIN)),
                    card("C00002", "build", "build", &build_spec, None),
                ],
                NOW - 200.0,
            )?;
            tx.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, candidate_sha, \
                 expected_old_sha, enqueued_at, updated_at, merged_at) \
                 VALUES ('M1', 'R1', 'C00002', 'merged', \
                 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', \
                 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', ?1, ?1, ?1)",
                [NOW - 50.0],
            )?;
            for (id, model, vendor, owner) in [
                ("claude-sonnet", "sonnet", "anthropic", "anthropic:main"),
                ("gemini-pro", "gemini-pro", "google", "google:main"),
            ] {
                tx.execute(
                    "INSERT INTO offerings (id, harness, route, model_alias, model, effort, \
                     model_vendor, limit_owner, in_config, disabled, disabled_reason, updated_at) \
                     VALUES (?1, 'h', 'r', '', ?2, NULL, ?3, ?4, 1, 0, NULL, ?5)",
                    (id, model, vendor, owner, NOW - 400.0),
                )?;
            }
            Ok(())
        })
        .unwrap();
        (dir, conn)
    }

    fn attempt(conn: &Connection, id: &str, card: &str, offering: &str, served: Option<&str>) {
        attempt_at(conn, id, card, offering, served, (NOW - 150.0, NOW - 120.0));
    }

    fn attempt_at(
        conn: &Connection,
        id: &str,
        card: &str,
        offering: &str,
        served: Option<&str>,
        (started_at, ended_at): (f64, f64),
    ) {
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at, ended_at, counts_as_failure, served_model) \
             VALUES (?1, ?2, 'L1', 'build', ?3, 'local', 'b', 't', ?4, ?5, 0, ?6)",
            (id, card, offering, started_at, ended_at, served),
        )
        .unwrap();
    }

    fn judged(
        conn: &Connection,
        id: &str,
        (card, attempt): (&str, &str),
        offering: &str,
        verdict: &str,
        diversity: &str,
        at: f64,
    ) {
        conn.execute(
            "INSERT INTO verdicts (id, card_id, attempt_id, head_sha, patch_id, diff_sha256, \
             verifier_offering, served_model, diversity, rubric_version, verdict, findings, \
             repro_tests, cost_usd, created_at) \
             VALUES (?1, ?2, ?3, 'h', 'p', 'd', ?4, NULL, ?5, 'v1', ?6, '[]', '[]', NULL, ?7)",
            (id, card, attempt, offering, diversity, verdict, at),
        )
        .unwrap();
    }

    fn verdict(conn: &Connection, id: &str, attempt: &str, offering: &str, at: f64) {
        conn.execute(
            "INSERT INTO verdicts (id, card_id, attempt_id, head_sha, patch_id, diff_sha256, \
             verifier_offering, served_model, diversity, rubric_version, verdict, findings, \
             repro_tests, cost_usd, created_at) \
             VALUES (?1, 'C00002', ?2, 'h', 'p', 'd', ?3, NULL, 'cross_vendor', 'v1', 'PASS', \
             '[]', '[]', NULL, ?4)",
            (id, attempt, offering, at),
        )
        .unwrap();
    }

    fn observe(conn: &mut Connection, account: &str, window: &str, used: f64, at: f64, end: f64) {
        orch_store::write(conn, |tx| {
            v4::record_quota_observation(tx, account, window, used, Some(end), at, "passive")
        })
        .unwrap();
    }

    fn usage(label: &str, vendor: &str, runs: (i64, i64), confirmed: bool) -> ModelUsage {
        ModelUsage {
            label: label.to_owned(),
            vendor: vendor.to_owned(),
            attempts: runs.0,
            verdicts: runs.1,
            confirmed,
        }
    }

    fn delta(account: &str, vendor: &str, used_pct_delta: Option<f64>) -> LimitDelta {
        LimitDelta {
            account: account.to_owned(),
            vendor: vendor.to_owned(),
            used_pct_delta,
        }
    }

    fn worked_and_judged(conn: &Connection) {
        let served = Some("claude-sonnet-5-1");
        attempt(conn, "A1", "C00001", "claude-sonnet", served);
        attempt(conn, "A2", "C00002", "claude-sonnet", served);
        attempt(conn, "A3", "C00002", "gemini-pro", None);
        verdict(conn, "V1", "A2", "gemini-pro", NOW - 100.0);
    }

    fn goal_done(conn: &mut Connection) -> orch_contract::Briefing {
        generate_goal_done_briefing(conn, None, "G3", 0.7, NOW)
            .unwrap()
            .expect("goal_done briefing")
    }

    #[test]
    fn a_briefing_counts_the_attempts_and_verdicts_of_each_model() {
        let (_dir, mut conn) = setup();
        worked_and_judged(&conn);

        assert_eq!(
            goal_done(&mut conn).stats.models,
            vec![
                usage("claude-sonnet-5-1", "anthropic", (2, 0), true),
                usage("gemini-pro", "google", (1, 1), false),
            ]
        );
    }

    #[test]
    fn a_briefing_counts_the_hard_to_undo_changes_it_does_not_name() {
        let (_dir, mut conn) = setup();
        attempt(&conn, "A1", "C00001", "claude-sonnet", None);
        let flag = serde_json::json!({
            "kind": "license", "paths": ["LICENSE"], "judge_note": null,
            "why": {"key": "one_way.license.why"}, "undo": {"key": "one_way.license.undo"},
        });
        for (n, left_out) in [(20, None), (22, Some(2))] {
            let flags = serde_json::Value::Array(vec![flag.clone(); n]).to_string();
            conn.execute(
                "UPDATE attempts SET one_way_json = ?1, result_tree = 't', outcome = 'succeeded'",
                [flags],
            )
            .unwrap();
            conn.execute("DELETE FROM briefings", []).unwrap();
            let told = goal_done(&mut conn);
            assert_eq!((told.one_way.len(), told.one_way_left_out), (20, left_out));
        }
    }

    #[test]
    fn a_summary_names_the_goals_that_landed_and_the_ones_that_are_left() {
        let (_dir, mut conn) = setup();
        let summary = |conn: &mut Connection, from: f64| -> Vec<serde_json::Value> {
            let made = crate::uxview::briefing::generate_morning_briefing(conn, from, 0.7, NOW);
            let items = made.unwrap().map(|b| b.items).unwrap_or_default();
            let named = items
                .iter()
                .filter(|i| matches!(i.kind, super::BriefItemKind::Other(_)));
            named.map(|i| serde_json::to_value(i).unwrap()).collect()
        };
        let landing = |conn: &Connection, target: &str, at: f64, state: &str| {
            conn.execute(
                "INSERT INTO landings (goal_id, repo_id, target, branch, sha, state, created_at, \
                     updated_at) VALUES ('G3', 'R1', ?1, 'orch/G3', 'abc', ?2, ?3, ?3)",
                (target, state, at),
            )
            .unwrap();
        };
        // One card of the goal is merged, the other is not.
        conn.execute("UPDATE cards SET state = 'ready' WHERE id = 'C00002'", [])
            .unwrap();
        landing(&conn, "branch", NOW - 50.0, "landed");
        let told = summary(&mut conn, NOW - 60.0);
        assert_eq!(told[0]["kind"], "landed");
        assert_eq!(told[0]["message"]["key"], "brief.item.landed");
        assert_eq!(told[0]["message"]["args"]["ref"], "orch/G3");
        assert_eq!(told[1]["kind"], "goal_open");
        assert_eq!(told[1]["message"]["args"]["cards_left"], 1);
        assert_eq!(told.len(), 2);

        // It landed before the person left.
        assert_eq!(summary(&mut conn, NOW - 40.0).len(), 1);
        landing(&conn, "main", NOW - 30.0, "landed");
        let told = summary(&mut conn, NOW - 40.0);
        assert_eq!(told[0]["message"]["key"], "brief.item.landed_main");
        assert_eq!(told[0]["message"]["text_args"]["branch"]["text"], "orch/G3");
        // The goal was undone meanwhile.
        landing(&conn, "main", NOW - 20.0, "reverted");
        assert_eq!(summary(&mut conn, NOW - 40.0).len(), 1);
    }

    #[test]
    fn only_paid_calls_of_the_goal_and_the_period_are_money() {
        let (_dir, mut conn) = setup();
        attempt(&conn, "A1", "C00001", "claude-sonnet", None);
        assert_eq!(goal_done(&mut conn).stats.api_usd_est, None);
        // The other goal's.
        conn.execute(
            "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at) \
             VALUES ('G9', 'R1', 'p', 'active', '[]', 0, 0)",
            [],
        )
        .unwrap();
        for (ts, attempt, goal, usd, paid) in [
            (NOW - 100.0, Some("A1"), None, 0.25, Some(1)),
            (NOW - 90.0, None, Some("G3"), 0.5, Some(1)),
            (NOW - 80.0, None, Some("G9"), 4.0, Some(1)),
            (NOW - 70.0, Some("A1"), None, 8.0, None),
            (NOW + 10.0, Some("A1"), None, 16.0, Some(1)),
        ] {
            conn.execute(
                "INSERT INTO ledger (ts, attempt_id, goal_id, offering_id, usd_est, paid) \
                 VALUES (?1, ?2, ?3, 'o', ?4, ?5)",
                (ts, attempt, goal, usd, paid),
            )
            .unwrap();
        }
        let spent = |goal| super::paid(&conn, goal, NOW - 200.0, NOW).unwrap();
        assert_eq!(spent(Some("G3")), Some(0.75));
        assert_eq!(spent(None), Some(4.75));
    }

    #[test]
    fn a_served_model_is_credited_to_its_own_vendor_or_to_none() {
        let (_dir, mut conn) = setup();
        attempt(&conn, "A1", "C00002", "claude-sonnet", Some("gemini-pro"));
        attempt(&conn, "A2", "C00002", "claude-sonnet", Some("mystery-1"));

        assert_eq!(
            goal_done(&mut conn).stats.models,
            vec![
                usage("gemini-pro", "google", (1, 0), true),
                usage("mystery-1", "", (1, 0), true),
            ]
        );
    }

    #[test]
    fn a_limit_delta_is_the_rise_of_the_weekly_window_over_the_period() {
        let (_dir, mut conn) = setup();
        worked_and_judged(&conn);
        let claude = "anthropic:main";
        observe(&mut conn, claude, "seven_day", 0.40, NOW - 400.0, WEEK_END);
        observe(&mut conn, claude, "seven_day", 0.47, NOW - 200.0, WEEK_END);
        observe(&mut conn, claude, "seven_day", 0.58, NOW - 60.0, WEEK_END);
        observe(
            &mut conn,
            claude,
            "five_hour",
            0.10,
            NOW - 200.0,
            NOW + 100.0,
        );
        observe(
            &mut conn,
            claude,
            "five_hour",
            0.90,
            NOW - 60.0,
            NOW + 100.0,
        );
        // One reading says where the account stands, not how much this work used.
        observe(
            &mut conn,
            "google:main",
            "weekly",
            0.30,
            NOW - 60.0,
            WEEK_END,
        );

        assert_eq!(
            goal_done(&mut conn).stats.limits,
            vec![
                delta("anthropic:main", "anthropic", Some(18.0)),
                delta("google:main", "google", None),
            ]
        );
    }

    #[test]
    fn a_weekly_window_that_reset_during_the_period_has_no_delta() {
        let (_dir, mut conn) = setup();
        attempt(&conn, "A1", "C00002", "claude-sonnet", None);
        let claude = "anthropic:main";
        observe(
            &mut conn,
            claude,
            "seven_day",
            0.90,
            NOW - 400.0,
            NOW - 90.0,
        );
        observe(&mut conn, claude, "seven_day", 0.05, NOW - 60.0, WEEK_END);

        assert_eq!(
            goal_done(&mut conn).stats.limits,
            vec![delta("anthropic:main", "anthropic", None)]
        );
    }

    /// What others used since a reading of hours ago is not this work's.
    #[test]
    fn a_limit_delta_does_not_start_from_an_old_reading() {
        let (_dir, mut conn) = setup();
        attempt(&conn, "A1", "C00002", "claude-sonnet", None);
        let claude = "anthropic:main";
        observe(&mut conn, claude, "seven_day", 0.10, NOW - 9000.0, WEEK_END);
        observe(&mut conn, claude, "seven_day", 0.47, NOW - 200.0, WEEK_END);
        assert_eq!(
            goal_done(&mut conn).stats.limits,
            vec![delta("anthropic:main", "anthropic", None)]
        );

        observe(&mut conn, claude, "seven_day", 0.58, NOW - 60.0, WEEK_END);
        assert_eq!(
            super::work(&conn, Some("G3"), NOW - 300.0, NOW).unwrap().1,
            vec![delta("anthropic:main", "anthropic", Some(11.0))]
        );
    }

    #[test]
    fn only_the_goal_done_briefing_says_what_the_result_rests_on() {
        let (_dir, mut conn) = setup();
        worked_and_judged(&conn);

        assert_eq!(
            goal_done(&mut conn).trusted_base,
            Some(TrustedBase {
                acceptance_ref: PIN.to_owned(),
                acceptance_count: 2,
                checks: Vec::new(),
                judge_vendors: vec!["google".to_owned()],
                stubs_assumptions: Vec::new(),
                protected_changes: None,
                false_tests_blocked: Some(0)
            })
        );
        let away = generate_away_briefing(&mut conn, NOW - 250.0, 0.7, NOW + 1.0)
            .unwrap()
            .expect("away briefing");
        assert_eq!(away.trusted_base, None);
    }

    #[test]
    fn a_briefing_says_how_much_changed_and_which_of_it_was_protected() {
        use crate::gitops::{Canonical, Git, GitOptions, Run};
        let (dir, mut conn) = setup();
        let git = Git::new(&dir.path().join("gitconfig"), GitOptions::default()).unwrap();
        let repo = dir.path().join("repo.git");
        let bare = ["init", "--bare", "-q", repo.to_str().unwrap()];
        git.run(&bare, &Run::default()).unwrap();
        let git = Canonical::new(git, &repo);
        let commit = |files: &[(&str, &str)], parent: Option<&str>| {
            let folder = tempfile::tempdir().unwrap();
            let mut listing = String::new();
            for (n, (name, text)) in files.iter().enumerate() {
                let file = folder.path().join(n.to_string());
                std::fs::write(&file, text).unwrap();
                let args = ["hash-object", "-w", file.to_str().unwrap()];
                let blob = git.run(&args, Run::default()).unwrap().stdout;
                let blob = String::from_utf8(blob).unwrap();
                listing.push_str(&format!("100644 blob {}\t{name}\n", blob.trim()));
            }
            let input = Run {
                input: Some(listing.as_bytes()),
                ..Run::default()
            };
            let tree = git.run(&["mktree"], input).unwrap().stdout;
            let tree = String::from_utf8(tree).unwrap();
            git.commit_for_tree(tree.trim(), parent).unwrap()
        };
        let start = commit(&[("a.py", "x = 1\n")], None);
        let first = commit(&[("a.py", "x = 2\ny = 3\n")], Some(&start));
        let files = [("a.py", "x = 2\ny = 3\n"), ("AGENTS.md", "Read me\n")];
        let last = commit(&files, Some(&first));
        let merged = |conn: &Connection, id: &str, (old, new): (&str, &str), at: f64| {
            conn.execute(
                "INSERT OR REPLACE INTO merges (id, repo_id, card_id, status, candidate_sha, \
                 expected_old_sha, enqueued_at, updated_at, merged_at) \
                 VALUES (?1, 'R1', 'C00002', 'merged', ?3, ?2, ?4, ?4, ?4)",
                (id, old, new, at),
            )
            .unwrap();
        };
        merged(&conn, "M1", (&start, &first), NOW - 50.0);
        merged(&conn, "M2", (&first, &last), NOW - 40.0);
        let made = |conn: &mut Connection| {
            let made = generate_goal_done_briefing(conn, Some(&git), "G3", 0.7, NOW);
            let made = made.unwrap().expect("goal_done briefing");
            let size = made
                .stats
                .change_size
                .map(|s| (s.files, s.added, s.removed));
            (size, made.trusted_base.unwrap().protected_changes)
        };
        assert_eq!(made(&mut conn), (Some((2, 3, 1)), Some(1)));

        // Main moved between them by something that is not of this goal.
        merged(&conn, "M2", (&start, &last), NOW - 40.0);
        assert_eq!(made(&mut conn), (None, None));
    }

    #[test]
    fn a_briefing_has_the_remarks_that_stopped_no_merge_the_worst_first() {
        let (_dir, mut conn) = setup();
        assert_eq!(goal_done(&mut conn).judge_notes, None, "nothing was judged");
        worked_and_judged(&conn);
        let found = |id: &str, verdict: &str, findings: Value, at: f64| {
            conn.execute(
                "INSERT INTO verdicts (id, card_id, attempt_id, head_sha, patch_id, \
                 diff_sha256, verifier_offering, diversity, rubric_version, verdict, findings, \
                 repro_tests, created_at) VALUES (?1, 'C00002', 'A2', 'h', 'p', 'd', \
                 'gemini-pro', 'cross_vendor', 'v1', ?2, ?3, '[]', ?4)",
                (id, verdict, findings.to_string(), at),
            )
            .unwrap();
        };
        let long = "x".repeat(400);
        found(
            "V2",
            "PASS_CONDITIONAL",
            json!([{"text": "had to be fixed", "severity": "high"}]),
            NOW - 95.0,
        );
        found(
            "V3",
            "PASS",
            json!([
                {"text": "a name is unclear", "severity": "low"},
                {"text": long, "severity": "medium"},
            ]),
            NOW - 90.0,
        );
        let notes = goal_done(&mut conn).judge_notes.expect("the remarks");
        let told: Vec<_> = notes
            .iter()
            .map(|n| {
                (
                    n.card_id.as_str(),
                    n.severity.as_str(),
                    n.text.text.as_str(),
                )
            })
            .collect();
        let low = ("C00002", "low", "a name is unclear");
        assert_eq!(told, [("C00002", "medium", &long[..300]), low]);
        assert!(notes[0].text.truncated && !notes[1].text.truncated);
    }

    #[test]
    fn a_briefing_counts_how_the_checks_ended_and_the_fake_tests_that_were_refused() {
        let (_dir, mut conn) = setup();
        worked_and_judged(&conn);
        let counts = |conn: &mut Connection| {
            let made = goal_done(conn);
            let n = made.stats.check_counts.expect("counted");
            assert_eq!(n.passed, made.stats.checks_passed);
            (n.passed, n.failed, n.flaky, n.not_run)
        };
        assert_eq!(counts(&mut conn), (0, 0, 0, 2));
        for (card, tree, outcome, at) in [
            ("C00001", "t1", "pass", 60.0),
            ("C00002", "t2", "fail", 50.0),
            ("C00002", "t3", "flaky", 40.0),
        ] {
            conn.execute(
                "INSERT INTO check_results (repo_id, purpose, tree, config_key, outcome, card_id, \
                 checked_at) VALUES ('R1', 'attempt', ?2, 'k', ?3, ?1, ?4)",
                (card, tree, outcome, NOW - at),
            )
            .unwrap();
        }
        assert_eq!(counts(&mut conn), (1, 0, 1, 0), "only the last run counts");

        // The result of a card that worked weeks ago is deleted: it is not one that never ran.
        conn.execute("DELETE FROM check_results WHERE card_id = 'C00001'", [])
            .unwrap();
        assert_eq!(counts(&mut conn), (0, 0, 1, 1));
        conn.execute(
            "UPDATE attempts SET ended_at = ?1 WHERE card_id = 'C00001'",
            [NOW - 15.0 * 86_400.0],
        )
        .unwrap();
        assert_eq!(goal_done(&mut conn).stats.check_counts, None);

        let refused = |conn: &mut Connection, payload: Value| {
            let subjects = BTreeMap::from([("card".to_owned(), "C00001".to_owned())]);
            orch_store::write(conn, |tx| {
                crate::events::emit(
                    tx,
                    "check_failed",
                    crate::events::Level::Info,
                    &subjects,
                    payload.as_object().unwrap(),
                    NOW - 100.0,
                )
                .map_err(|_| orch_store::StoreError::Invalid("event"))
            })
            .unwrap();
        };
        let blocked =
            |conn: &mut Connection| goal_done(conn).trusted_base.unwrap().false_tests_blocked;
        // The same test refused again is no second one.
        for tests in [json!([7, 8]), json!([7]), json!([])] {
            refused(
                &mut conn,
                json!({"stage": "red_check", "false_tests": tests}),
            );
        }
        refused(&mut conn, json!({"stage": "acceptance"}));
        assert_eq!(blocked(&mut conn), Some(2));
        // An older manager did not write down how many.
        refused(&mut conn, json!({"stage": "red_check", "failures": 3}));
        assert_eq!(blocked(&mut conn), None);
    }

    #[test]
    fn a_metric_that_was_scored_on_this_machine_is_named_as_an_assumption() {
        let (_dir, conn) = setup();
        worked_and_judged(&conn);
        conn.execute_batch(
            "UPDATE goals SET metric_scoring = 'local';
             INSERT INTO proof_bundles (id, goal_id, milestone, sha, playbook, created_at)
                 VALUES ('B1', 'G3', 'M1', 'abc', 'hillclimb', 1);",
        )
        .unwrap();
        let named = |conn: &Connection| {
            let named = super::assumptions(conn, "G3").unwrap();
            named.iter().map(|m| m.key).collect::<Vec<_>>()
        };
        assert_eq!(named(&conn), [], "nothing was scored yet");
        conn.execute(
            "INSERT INTO proof_artifacts (bundle_id, kind, title_json, how_json, status, sha, \
             metric_json, created_at) VALUES ('B1', 'metric', '{}', '{}', 'pass', 'abc', '{}', 1)",
            [],
        )
        .unwrap();
        assert_eq!(named(&conn), [MessageKey::BriefAssumeLocalScoring]);
    }

    #[test]
    fn the_trusted_base_names_the_checks_the_merged_work_passed() {
        let (_dir, mut conn) = setup();
        worked_and_judged(&conn);
        for (tree, card, purpose, outcome, ran, at) in [
            (
                "t1",
                "C00001",
                "attempt",
                "pass",
                json!(["nonexec", "red_check"]),
                9.0,
            ),
            ("t2", "C00002", "attempt", "fail", json!(["other"]), 8.0),
            (
                "t3",
                "C00002",
                "attempt",
                "flaky",
                json!(["nonexec", "acceptance"]),
                7.0,
            ),
            (
                "t4",
                "C00002",
                "recheck",
                "pass",
                json!(["nonexec", "full_test"]),
                6.0,
            ),
            ("t5", "C00002", "baseline", "pass", json!(["other"]), 5.0),
        ] {
            conn.execute(
                "INSERT INTO check_results (repo_id, purpose, tree, config_key, outcome, \
                 report, card_id, checked_at) VALUES ('R1', ?1, ?2, 'k', ?3, ?4, ?5, ?6)",
                (
                    purpose,
                    tree,
                    outcome,
                    json!({"ran": ran}).to_string(),
                    card,
                    NOW - at,
                ),
            )
            .unwrap();
        }

        let base = goal_done(&mut conn).trusted_base.expect("pinned tests");

        let ran = ["nonexec", "red_check", "acceptance", "full_test"];
        assert_eq!(base.checks, ran);
    }

    #[test]
    fn a_goal_without_pinned_tests_claims_no_trusted_base() {
        let (_dir, mut conn) = setup();
        worked_and_judged(&conn);
        conn.execute("UPDATE cards SET acceptance_ref = NULL", [])
            .unwrap();

        assert_eq!(goal_done(&mut conn).trusted_base, None);
    }

    #[test]
    fn an_away_briefing_reports_only_the_work_of_its_window() {
        let (_dir, mut conn) = setup();
        let before = (NOW - 250.0, NOW - 200.0);
        attempt_at(&conn, "A1", "C00001", "gemini-pro", None, before);
        attempt(&conn, "A2", "C00002", "claude-sonnet", None);
        verdict(&conn, "V1", "A1", "gemini-pro", NOW - 210.0);

        let away = generate_away_briefing(&mut conn, NOW - 180.0, 0.7, NOW)
            .unwrap()
            .expect("away briefing");

        assert_eq!(
            away.stats.models,
            vec![usage("sonnet", "anthropic", (1, 0), false)]
        );
        assert_eq!(
            away.stats.limits,
            vec![delta("anthropic:main", "anthropic", None)]
        );
    }

    fn cli_step(id: &str, argv: &[&str], stdin: Option<&str>, contains: &[&str]) -> ProofStep {
        let mut step: ProofStep = serde_json::from_value(json!({
            "proof_id": id,
            "kind": "cli_transcript",
            "path": "success",
            "area": null,
            "command": {
                "argv": argv, "cwd": ".", "env": [], "timeout_s": 60,
                "display": argv.join(" "),
            },
            "route": null,
            "ui": [],
            "stdin": stdin,
            "transitions": [],
            "expect": {
                "http": [], "dom": [], "exit_code": 0, "stdout_contains": contains,
                "metric_check": null, "limits": null,
            },
            "required": true,
        }))
        .unwrap();
        step.kind = ProofKind::CliTranscript;
        step
    }

    /// The blueprint of the Mock's web scenario, with `steps` as every milestone's proofs.
    fn blueprint_with(steps: Vec<ProofStep>) -> Blueprint {
        let scenario: Value =
            serde_json::from_str(include_str!("../../../../orch-mock/scenarios/s1_web.json"))
                .unwrap();
        let stored = scenario["script"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|item| {
                item["event"]["session"]
                    .get("blueprint")
                    .filter(|bp| !bp.is_null())
            })
            .unwrap()
            .clone();
        let mut bp: Blueprint = serde_json::from_value(stored).unwrap();
        bp.goal_id = "G3".to_owned();
        bp.version = 1;
        bp.hash.clear();
        bp.confirmed = None;
        for milestone in &mut bp.contracts.work.milestones {
            milestone.proofs = steps.iter().map(|s| s.proof_id.clone()).collect();
        }
        bp.contracts.verification.proofs = steps;
        bp
    }

    #[test]
    fn a_goal_done_briefing_shows_each_planned_command_once() {
        let (_dir, mut conn) = setup();
        let bp = blueprint_with(vec![
            cli_step("p1", &["todo", "list"], None, &["milk", "eggs"]),
            cli_step("p2", &["todo", "add"], Some("bread"), &[]),
        ]);
        save_blueprint(&mut conn, &bp).unwrap();

        let outputs = goal_done(&mut conn).outputs;

        let shown: Vec<(CommandSpec, Option<String>, Option<String>)> = outputs
            .into_iter()
            .map(|block| match block {
                OutputBlock::CliBlock(c) => (c.run, c.example_stdin, c.expect),
                other => panic!("only commands have a stored source: {other:?}"),
            })
            .collect();
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0].0.display, "todo list");
        assert_eq!(shown[0].2.as_deref(), Some("milk, eggs"));
        assert_eq!(shown[1].0.display, "printf 'bread' | todo add");
        assert_eq!(shown[1].1.as_deref(), Some("bread"));
        assert_eq!(shown[1].2, None);
    }

    #[test]
    fn a_persons_own_fix_is_not_a_model() {
        let (_dir, mut conn) = setup();
        attempt(&conn, "A1", "C00002", "claude-sonnet", None);
        attempt(&conn, "A2", "C00002", "human", None);
        conn.execute("UPDATE attempts SET host_id = 'human' WHERE id = 'A2'", [])
            .unwrap();

        assert_eq!(
            goal_done(&mut conn).stats.models,
            vec![usage("sonnet", "anthropic", (1, 0), false)]
        );
    }

    #[test]
    fn an_attempt_without_a_served_model_joins_its_models_line() {
        let (_dir, mut conn) = setup();
        attempt(
            &conn,
            "A1",
            "C00002",
            "claude-sonnet",
            Some("claude-sonnet-5-1"),
        );
        attempt(&conn, "A2", "C00002", "claude-sonnet", None);

        assert_eq!(
            goal_done(&mut conn).stats.models,
            vec![usage("claude-sonnet-5-1", "anthropic", (2, 0), false)]
        );
    }

    #[test]
    fn an_attempt_keeps_the_model_it_asked_for_when_its_alias_moves() {
        let (_dir, mut conn) = setup();
        attempt(&conn, "A1", "C00002", "claude-sonnet", None);
        orch_store::write(&mut conn, |tx| {
            orch_store::write::kv_set(
                tx,
                "attempt:A1:builder",
                &json!({"model_vendor": "anthropic", "model": "opus"}),
                NOW - 150.0,
            )?;
            tx.execute(
                "UPDATE offerings SET model = 'gemini-flash', model_vendor = 'google' \
                 WHERE id = 'claude-sonnet'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        assert_eq!(
            goal_done(&mut conn).stats.models,
            vec![usage("opus", "anthropic", (1, 0), false)]
        );
    }

    #[test]
    fn a_verdict_keeps_the_model_it_asked_for_when_its_alias_moves() {
        let (_dir, mut conn) = setup();
        attempt(&conn, "A1", "C00002", "claude-sonnet", None);
        verdict(&conn, "V1", "A1", "gemini-pro", NOW - 100.0);
        orch_store::write(&mut conn, |tx| {
            orch_store::write::kv_set(
                tx,
                "verdict:V1:verifier",
                &json!({"model_vendor": "google", "model": "gemini-pro"}),
                NOW - 100.0,
            )?;
            tx.execute(
                "UPDATE offerings SET model = 'gpt-5', model_vendor = 'openai' \
                 WHERE id = 'gemini-pro'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let briefing = goal_done(&mut conn);
        assert_eq!(
            briefing.stats.models,
            vec![
                usage("sonnet", "anthropic", (1, 0), false),
                usage("gemini-pro", "google", (0, 1), false),
            ]
        );
        assert_eq!(briefing.trusted_base.unwrap().judge_vendors, ["google"]);
    }

    #[test]
    fn only_a_pass_that_counted_puts_a_judge_in_the_trusted_base() {
        let (_dir, mut conn) = setup();
        conn.execute(
            "INSERT INTO offerings (id, harness, route, model_alias, model, effort, \
             model_vendor, limit_owner, in_config, disabled, disabled_reason, updated_at) \
             VALUES ('codex-gpt', 'h', 'r', '', 'gpt', NULL, 'openai', 'openai:main', 1, 0, \
             NULL, 1)",
            [],
        )
        .unwrap();
        attempt(&conn, "A1", "C00002", "claude-sonnet", None);
        attempt_at(
            &conn,
            "A2",
            "C00002",
            "claude-sonnet",
            None,
            (NOW - 110.0, NOW - 90.0),
        );
        // A rejection, a PASS on work that was then redone, and a PASS that opens no gate.
        judged(
            &conn,
            "V1",
            ("C00002", "A1"),
            "gemini-pro",
            "FAIL",
            "cross_vendor",
            NOW - 118.0,
        );
        judged(
            &conn,
            "V2",
            ("C00002", "A1"),
            "gemini-pro",
            "PASS",
            "cross_vendor",
            NOW - 115.0,
        );
        judged(
            &conn,
            "V3",
            ("C00002", "A2"),
            "codex-gpt",
            "PASS",
            "cross_vendor",
            NOW - 80.0,
        );
        judged(
            &conn,
            "V4",
            ("C00002", "A2"),
            "claude-sonnet",
            "PASS",
            "same_model_fresh",
            NOW - 85.0,
        );
        // A PASS on a card that was cancelled afterwards.
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 created_at, updated_at) \
                 VALUES ('C00003', 'G3', 'R1', 'L1', 'dropped', 'build', '{}', 'cancelled', 1, 1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        attempt(&conn, "A3", "C00003", "claude-sonnet", None);
        judged(
            &conn,
            "V5",
            ("C00003", "A3"),
            "gemini-pro",
            "PASS",
            "cross_vendor",
            NOW - 70.0,
        );

        let base = goal_done(&mut conn).trusted_base.expect("pinned tests");

        assert_eq!(base.judge_vendors, ["openai"]);
    }

    #[test]
    fn a_pair_names_who_made_the_work_and_who_let_it_through() {
        let (_dir, mut conn) = setup();
        let served = Some("claude-sonnet-5-1");
        attempt(&conn, "A1", "C00001", "claude-sonnet", served);
        attempt(&conn, "A2", "C00002", "claude-sonnet", served);
        // Done again by another model, which the same judge let through.
        attempt(&conn, "A3", "C00002", "gemini-pro", None);
        for (id, card, attempt, by, at) in [
            ("V1", "C00001", "A1", "gemini-pro", 100.0),
            ("V2", "C00002", "A2", "gemini-pro", 90.0),
            ("V3", "C00002", "A3", "claude-sonnet", 80.0),
        ] {
            judged(
                &conn,
                id,
                (card, attempt),
                by,
                "PASS",
                "cross_vendor",
                NOW - at,
            );
        }

        let pairs = goal_done(&mut conn).stats.pairs.expect("pairs");

        let told: Vec<_> = pairs
            .iter()
            .map(|p| {
                (
                    p.maker.vendor.as_str(),
                    p.maker.served.as_slice(),
                    p.judge.requested.as_deref(),
                    p.cards,
                )
            })
            .collect();
        assert_eq!(
            told,
            [
                (
                    "anthropic",
                    &["claude-sonnet-5-1".to_owned()][..],
                    Some("gemini-pro"),
                    1
                ),
                ("google", &[][..], Some("sonnet"), 1),
            ]
        );
        assert_eq!(pairs[0].maker.confidence, ModelConfidence::ServedConfirmed);
        assert_eq!(pairs[1].judge.confidence, ModelConfidence::Requested);
    }

    #[test]
    fn an_unreadable_card_of_another_goal_costs_no_briefing() {
        let (_dir, mut conn) = setup();
        worked_and_judged(&conn);
        orch_store::write(&mut conn, |tx| {
            tx.execute_batch(
                "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
                     updated_at) VALUES ('G9', 'R1', 'old', 'done', '[]', 1, 1);
                 INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                     created_at, updated_at) \
                     VALUES ('C00009', 'G9', 'R1', 'L1', 'old', 'build', 'not json', 'merged', 1, 1);",
            )?;
            Ok(())
        })
        .unwrap();

        assert!(goal_done(&mut conn).trusted_base.is_some());
    }

    #[test]
    fn outputs_offer_only_success_paths_as_lines_that_run_when_pasted() {
        let (_dir, mut conn) = setup();
        let mut error = cli_step("p1", &["todo", "add", ""], None, &[]);
        error.path = ProofPath::Error;
        error.expect.exit_code = Some(2);
        let mut quoted = cli_step(
            "p2",
            &["python3", "-m", "todo", "it's two words"],
            None,
            &[],
        );
        quoted.command.as_mut().unwrap().env = vec![EnvVar {
            name: "PYTHONPATH".to_owned(),
            value: "src:.".to_owned(),
        }];
        let fed = cli_step("p3", &["todo", "add"], Some("oat milk"), &[]);
        save_blueprint(&mut conn, &blueprint_with(vec![error, quoted, fed])).unwrap();

        let lines: Vec<String> = goal_done(&mut conn)
            .outputs
            .into_iter()
            .map(|block| match block {
                OutputBlock::CliBlock(c) => c.run.display,
                other => panic!("only commands have a stored source: {other:?}"),
            })
            .collect();

        assert_eq!(
            lines,
            [
                "PYTHONPATH=src:. python3 -m todo 'it'\"'\"'s two words'",
                "printf 'oat milk' | todo add",
            ]
        );
    }

    /// A web program is started by hand on a fixed port. What its proof showed, and the
    /// services that were replaced for it, are said beside it.
    #[test]
    fn a_web_result_has_an_address_and_names_its_stand_ins() {
        let (_dir, mut conn) = setup();
        worked_and_judged(&conn);
        let mut server = cli_step("m1-http-1", &["python3", "-m", "todo"], None, &[]);
        server.kind = ProofKind::HttpCheck;
        server.route = Some("/list".to_owned());
        let mut bp = blueprint_with(vec![server]);
        bp.contracts.environment.external_api_mocks = vec![orch_contract::MockBoundary {
            name: "Weather".to_owned(),
            base_url_env: "WEATHER_URL".to_owned(),
            fixture_dir: "tests/weather".to_owned(),
        }];
        save_blueprint(&mut conn, &bp).unwrap();

        let web = |conn: &mut Connection| match &goal_done(conn).outputs[..] {
            [OutputBlock::WebBlock(web)] => web.clone(),
            other => panic!("one page to open: {other:?}"),
        };
        let shown = web(&mut conn);
        assert_eq!(shown.url, "http://127.0.0.1:8000/list");
        assert_eq!(shown.run.display, "PORT=8000 python3 -m todo");
        assert!(!shown.smoke_ok, "nothing was proved yet");

        let text = MessageRef {
            key: MessageKey::ProofTitleHttpCheck,
            args: BTreeMap::new(),
            text_args: BTreeMap::new(),
        };
        let bundle = orch_contract::ProofBundle {
            bundle_id: "PB1".to_owned(),
            goal_id: "G3".to_owned(),
            milestone: orch_contract::Milestone::M1,
            card_id: None,
            sha: "5d21c8a".to_owned(),
            playbook: orch_contract::PlaybookKind::Feature,
            artifacts: vec![orch_contract::ProofArtifact {
                artifact_id: "pa-1".to_owned(),
                proof_id: Some("m1-http-1".to_owned()),
                kind: ProofKind::HttpCheck,
                title: text.clone(),
                path: Some(ProofPath::Success),
                status: "pass".to_owned(),
                required: true,
                flaky: false,
                sha: "5d21c8a".to_owned(),
                how: text,
                command: None,
                file: None,
                excerpt: None,
                metric: None,
            }],
            unexercised_transitions: Vec::new(),
            created_at: NOW - 40.0,
        };
        crate::phase0::proof::store_bundle(&mut conn, &bundle).unwrap();
        assert!(web(&mut conn).smoke_ok);

        let rests = goal_done(&mut conn).trusted_base.unwrap().stubs_assumptions;
        assert_eq!(rests[0].key, MessageKey::BriefStubLoopback);
        assert_eq!(rests[0].text_args["stub"].text, "Weather");
    }
}
