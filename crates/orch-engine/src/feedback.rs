//! Mid-run human feedback submission, receipt lifecycle, and banner projection
//! (DESIGN.md §25.4, §27.5, §27.6, `feedback_applied.json`, `feedback_archived.json`).
//!
//! Feedback moves monotonically from `received` to a terminal state (`applied` or `archived`);
//! terminal entries are never overwritten, and stored text is stripped of control characters
//! and secret-redacted defensively.

use std::collections::{BTreeMap, HashSet};

use orch_contract::ids::{Kind, parse_canonical_id, parse_id};
use orch_contract::{Banner, MessageKey, MessageRef, Receipt, Scalar, UxEventBody};
use orch_store::{Connection, StoreError, Transaction, read, v4};

use crate::phase0::gate::unbriefed_goals;
use crate::redact::redact;

/// Maximum UTF-8 bytes accepted for one feedback submission (§26.10: 256 KiB).
pub const MAX_FEEDBACK_BYTES: usize = 256 * 1024;
/// Lifetime (seconds) of terminal `applied`/`archived` receipt banners (`feedback_*.json`).
pub const RECEIPT_BANNER_TTL_S: f64 = 60.0;

/// Lifecycle state of one stored feedback entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackState {
    Received,
    Applied,
    Archived,
}

impl FeedbackState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Applied => "applied",
            Self::Archived => "archived",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "received" => Some(Self::Received),
            "applied" => Some(Self::Applied),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

/// Receipt response + wire events emitted when feedback is submitted, applied, or archived.
#[derive(Clone, Debug, PartialEq)]
pub struct FeedbackEvents {
    pub receipt_id: String,
    pub goal_id: String,
    pub state: FeedbackState,
    pub receipt: Receipt,
    pub receipt_event: UxEventBody,
    pub banner_event: UxEventBody,
}

/// Outcome of submitting feedback on a goal (`ActionParams::FeedbackSubmit`).
#[derive(Clone, Debug, PartialEq)]
pub enum SubmitOutcome {
    Accepted(Box<FeedbackEvents>),
    /// Invalid `goal_id`, empty text, or text exceeding [`MAX_FEEDBACK_BYTES`].
    InvalidInput,
    /// Goal does not exist.
    GoalNotFound,
    /// Goal is already finished or cancelled and cannot accept mid-run feedback.
    GoalNotActive,
}

/// Outcome of transitioning a `received` feedback entry to `applied` or `archived`.
#[derive(Clone, Debug, PartialEq)]
pub enum TransitionOutcome {
    Updated(Box<FeedbackEvents>),
    /// Invalid `feedback_id` or card IDs.
    InvalidInput,
    /// Feedback entry does not exist.
    NotFound,
    /// Feedback entry is already in a terminal state (`applied` or `archived`).
    AlreadyTerminal,
}

/// Submit human feedback for a goal that runs, allocating the next sequential `F<n>` receipt ID
/// and persisting sanitized text in schema 4 `feedbacks`.
///
/// # Errors
/// Returns [`StoreError`] on schema < 4, non-finite `now`, or SQLite failure.
pub fn submit_feedback(
    conn: &mut Connection,
    goal_id: &str,
    text: &str,
    now: f64,
) -> Result<SubmitOutcome, StoreError> {
    if !now.is_finite() {
        return Err(StoreError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid("feedbacks requires schema version 4"));
    }
    if parse_canonical_id(goal_id, Some(Kind::Goal)).is_err()
        || text.trim().is_empty()
        || text.len() > MAX_FEEDBACK_BYTES
    {
        return Ok(SubmitOutcome::InvalidInput);
    }
    let clean_text = redact(&strip_controls(text));
    if clean_text.trim().is_empty() {
        return Ok(SubmitOutcome::InvalidInput);
    }

    orch_store::write(conn, |tx| {
        let Some(goal) = read::get_goal(tx, goal_id)? else {
            return Ok(SubmitOutcome::GoalNotFound);
        };
        // One that waits for its completion briefing still runs. No card is left that could take
        // the feedback in, so it is kept for a later goal.
        if goal.state != "active" && !unbriefed_goals(tx, None)?.contains(&goal.id) {
            return Ok(SubmitOutcome::GoalNotActive);
        }
        let next_id = next_feedback_id(tx)?;
        v4::insert_feedback(
            tx,
            &v4::FeedbackRow {
                id: next_id.clone(),
                goal_id: goal_id.to_owned(),
                text: clean_text,
                state: FeedbackState::Received.as_str().to_owned(),
                affected_cards: Vec::new(),
                created_at: now,
                applied_at: None,
            },
        )?;
        Ok(SubmitOutcome::Accepted(Box::new(received_events(
            goal_id, &next_id,
        ))))
    })
}

/// Transition a `received` feedback entry to `applied` with its affected (and optionally
/// kept-running) card IDs, emitting `receipt.applied` or `receipt.applied_kept` events.
///
/// # Errors
/// Returns [`StoreError`] on schema < 4, non-finite `now`, or SQLite failure.
pub fn apply_feedback(
    conn: &mut Connection,
    feedback_id: &str,
    affected_cards: &[String],
    kept_cards: &[String],
    now: f64,
) -> Result<TransitionOutcome, StoreError> {
    if !now.is_finite() {
        return Err(StoreError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid("feedbacks requires schema version 4"));
    }
    orch_store::write(conn, |tx| {
        apply_in(tx, feedback_id, affected_cards, kept_cards, now)
    })
}

/// [`apply_feedback`] in the transaction that stores the cards.
pub(crate) fn apply_in(
    tx: &Transaction<'_>,
    feedback_id: &str,
    affected_cards: &[String],
    kept_cards: &[String],
    now: f64,
) -> Result<TransitionOutcome, StoreError> {
    let mut seen_cards = HashSet::with_capacity(affected_cards.len() + kept_cards.len());
    if parse_canonical_id(feedback_id, Some(Kind::Feedback)).is_err()
        || affected_cards.iter().chain(kept_cards.iter()).any(|id| {
            parse_canonical_id(id, Some(Kind::Card)).is_err() || !seen_cards.insert(id.as_str())
        })
    {
        return Ok(TransitionOutcome::InvalidInput);
    }
    let Some((goal_id, state)) = lookup_feedback_state(tx, feedback_id)? else {
        return Ok(TransitionOutcome::NotFound);
    };
    if state != FeedbackState::Received.as_str() {
        return Ok(TransitionOutcome::AlreadyTerminal);
    }
    for card_id in affected_cards.iter().chain(kept_cards.iter()) {
        let Some(card) = read::get_card(tx, card_id)? else {
            return Ok(TransitionOutcome::InvalidInput);
        };
        if card.goal_id != goal_id {
            return Ok(TransitionOutcome::InvalidInput);
        }
    }
    let updated = v4::apply_feedback(
        tx,
        feedback_id,
        FeedbackState::Applied.as_str(),
        affected_cards,
        now,
    )?;
    if !updated {
        return Ok(TransitionOutcome::NotFound);
    }
    Ok(TransitionOutcome::Updated(Box::new(applied_events(
        &goal_id,
        feedback_id,
        affected_cards,
        kept_cards,
        now,
    ))))
}

/// Transition a `received` feedback entry to `archived` (no cards changed), emitting
/// `receipt.archived` events.
///
/// # Errors
/// Returns [`StoreError`] on schema < 4, non-finite `now`, or SQLite failure.
pub fn archive_feedback(
    conn: &mut Connection,
    feedback_id: &str,
    now: f64,
) -> Result<TransitionOutcome, StoreError> {
    if !now.is_finite() {
        return Err(StoreError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid("feedbacks requires schema version 4"));
    }
    orch_store::write(conn, |tx| archive_in(tx, feedback_id, now))
}

/// [`archive_feedback`] in a transaction that is open.
pub(crate) fn archive_in(
    tx: &Transaction<'_>,
    feedback_id: &str,
    now: f64,
) -> Result<TransitionOutcome, StoreError> {
    if parse_canonical_id(feedback_id, Some(Kind::Feedback)).is_err() {
        return Ok(TransitionOutcome::InvalidInput);
    }
    let Some((goal_id, state)) = lookup_feedback_state(tx, feedback_id)? else {
        return Ok(TransitionOutcome::NotFound);
    };
    if state != FeedbackState::Received.as_str() {
        return Ok(TransitionOutcome::AlreadyTerminal);
    }
    let updated = v4::apply_feedback(tx, feedback_id, FeedbackState::Archived.as_str(), &[], now)?;
    if !updated {
        return Ok(TransitionOutcome::NotFound);
    }
    Ok(TransitionOutcome::Updated(Box::new(archived_events(
        &goal_id,
        feedback_id,
        now,
    ))))
}

/// The goals of `repo` with feedback nobody has handled.
pub(crate) fn goals_waiting(conn: &Connection, repo: &str) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id FROM goals WHERE repo_id = ?1 AND EXISTS \
         (SELECT 1 FROM feedbacks WHERE goal_id = goals.id AND state = 'received') ORDER BY id",
    )?;
    let rows = stmt.query_map([repo], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The feedback on `goal_id` nobody has handled, the oldest first.
pub(crate) fn waiting(
    conn: &Connection,
    goal_id: &str,
) -> Result<Vec<v4::FeedbackRow>, StoreError> {
    let mut rows = list_goal_feedbacks(conn, goal_id)?;
    rows.retain(|f| f.state == FeedbackState::Received.as_str());
    Ok(rows)
}

/// The feedback on `goal_id` that its cards took in, the oldest first.
pub(crate) fn applied(
    conn: &Connection,
    goal_id: &str,
) -> Result<Vec<v4::FeedbackRow>, StoreError> {
    let mut rows = list_goal_feedbacks(conn, goal_id)?;
    rows.retain(|f| f.state == FeedbackState::Applied.as_str());
    Ok(rows)
}

/// Where the cards are noted that could not change any more when `feedback_id` was taken in.
pub(crate) fn left_key(feedback_id: &str) -> String {
    format!("feedback:left:{feedback_id}")
}

/// The banner of each piece of feedback that waits, which a new manager shows again.
pub(crate) fn waiting_banners(conn: &Connection) -> Result<Vec<Banner>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT goal_id, id FROM feedbacks WHERE state = 'received' ORDER BY created_at, id",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut banners = Vec::new();
    for row in rows {
        let (goal_id, id) = row?;
        if let UxEventBody::Banner { banner } = received_events(&goal_id, &id).banner_event {
            banners.push(banner);
        }
    }
    Ok(banners)
}

/// List valid feedback rows for `goal_id` ordered by `(created_at ASC, numeric id ASC)`.
///
/// Isolates any row with corrupted `affected_cards_json` or unrecognized `state`, and degrades
/// to an empty list on schema 1–3 databases.
///
/// # Errors
/// Propagates SQLite database errors.
pub fn list_goal_feedbacks(
    conn: &Connection,
    goal_id: &str,
) -> Result<Vec<v4::FeedbackRow>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT id, goal_id, text, state, affected_cards_json, created_at, applied_at \
         FROM feedbacks WHERE goal_id = ?1",
    )?;
    let rows = stmt.query_map([goal_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, f64>(5)?,
            row.get::<_, Option<f64>>(6)?,
        ))
    })?;
    let mut out: Vec<(u64, v4::FeedbackRow)> = Vec::new();
    for item in rows {
        let (id, gid, text, state, cards_raw, created_at, applied_at) = item?;
        let Ok((_, num)) = parse_id(&id, Some(Kind::Feedback)) else {
            continue;
        };
        if FeedbackState::parse(&state).is_none() || !created_at.is_finite() {
            continue;
        }
        if applied_at.is_some_and(|t| !t.is_finite()) {
            continue;
        }
        let Ok(affected_cards) = serde_json::from_str::<Vec<String>>(&cards_raw) else {
            continue;
        };
        if affected_cards
            .iter()
            .any(|cid| parse_id(cid, Some(Kind::Card)).is_err())
        {
            continue;
        }
        out.push((
            num,
            v4::FeedbackRow {
                id,
                goal_id: gid,
                text,
                state,
                affected_cards,
                created_at,
                applied_at,
            },
        ));
    }
    out.sort_by(|(num_a, a), (num_b, b)| {
        a.created_at
            .total_cmp(&b.created_at)
            .then_with(|| num_a.cmp(num_b))
    });
    Ok(out.into_iter().map(|(_, row)| row).collect())
}

/// Build the `received` receipt + banner events for `(goal_id, receipt_id)`.
#[must_use]
pub fn received_events(goal_id: &str, receipt_id: &str) -> FeedbackEvents {
    let message = msg(
        MessageKey::ReceiptReceived,
        &[("receipt_id", Scalar::Str(receipt_id.to_owned()))],
    );
    build_events(
        goal_id,
        receipt_id,
        FeedbackState::Received,
        Vec::new(),
        message,
        None,
    )
}

/// Build the `applied` receipt + banner events for `(goal_id, receipt_id, affected, kept, now)`.
#[must_use]
pub fn applied_events(
    goal_id: &str,
    receipt_id: &str,
    affected_cards: &[String],
    kept_cards: &[String],
    now: f64,
) -> FeedbackEvents {
    let card_ids = affected_cards.join(", ");
    let message = if kept_cards.is_empty() {
        msg(
            MessageKey::ReceiptApplied,
            &[
                ("card_ids", Scalar::Str(card_ids)),
                ("receipt_id", Scalar::Str(receipt_id.to_owned())),
            ],
        )
    } else {
        msg(
            MessageKey::ReceiptAppliedKept,
            &[
                ("card_ids", Scalar::Str(card_ids)),
                ("kept_ids", Scalar::Str(kept_cards.join(", "))),
                ("receipt_id", Scalar::Str(receipt_id.to_owned())),
            ],
        )
    };
    build_events(
        goal_id,
        receipt_id,
        FeedbackState::Applied,
        affected_cards.to_vec(),
        message,
        Some(now + RECEIPT_BANNER_TTL_S),
    )
}

/// Build the `archived` receipt + banner events for `(goal_id, receipt_id, now)`.
#[must_use]
pub fn archived_events(goal_id: &str, receipt_id: &str, now: f64) -> FeedbackEvents {
    let message = msg(
        MessageKey::ReceiptArchived,
        &[("receipt_id", Scalar::Str(receipt_id.to_owned()))],
    );
    build_events(
        goal_id,
        receipt_id,
        FeedbackState::Archived,
        Vec::new(),
        message,
        Some(now + RECEIPT_BANNER_TTL_S),
    )
}

fn build_events(
    goal_id: &str,
    receipt_id: &str,
    state: FeedbackState,
    affected_cards: Vec<String>,
    message: MessageRef,
    expires_at: Option<f64>,
) -> FeedbackEvents {
    let receipt = Receipt {
        receipt_id: receipt_id.to_owned(),
        message: message.clone(),
    };
    let receipt_event = UxEventBody::Receipt {
        receipt_id: receipt_id.to_owned(),
        goal_id: goal_id.to_owned(),
        state: state.as_str().to_owned(),
        affected_cards,
        message: message.clone(),
    };
    let banner_event = UxEventBody::Banner {
        banner: Banner {
            banner_id: format!("receipt:{receipt_id}"),
            kind: "receipt".to_owned(),
            message,
            expires_at: expires_at.filter(|t| t.is_finite()),
        },
    };
    FeedbackEvents {
        receipt_id: receipt_id.to_owned(),
        goal_id: goal_id.to_owned(),
        state,
        receipt,
        receipt_event,
        banner_event,
    }
}

fn next_feedback_id(conn: &Connection) -> Result<String, StoreError> {
    let mut stmt = conn.prepare("SELECT id FROM feedbacks")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut max_num: u64 = 0;
    for item in rows {
        let id = item?;
        if let Ok((_, num)) = parse_id(&id, Some(Kind::Feedback)) {
            max_num = max_num.max(num);
        }
    }
    Ok(format!("F{}", max_num + 1))
}

fn lookup_feedback_state(
    conn: &Connection,
    feedback_id: &str,
) -> Result<Option<(String, String)>, StoreError> {
    let mut stmt = conn.prepare("SELECT goal_id, state FROM feedbacks WHERE id = ?1")?;
    let mut rows = stmt.query([feedback_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some((row.get(0)?, row.get(1)?)))
}

fn msg(key: MessageKey, args: &[(&str, Scalar)]) -> MessageRef {
    MessageRef {
        key,
        args: args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect::<BTreeMap<_, _>>(),
        text_args: BTreeMap::new(),
    }
}

fn strip_controls(text: &str) -> String {
    text.chars()
        .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn seed_goal_with_id(conn: &mut Connection, goal_id: &str, state: &str) {
        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT OR IGNORE INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/r', '/tmp/r', 'main', 100.0)",
                [],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: goal_id,
                    repo_id: "R1",
                    prompt: "demo",
                    state,
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(100.0),
                },
                100.0,
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn seed_goal(conn: &mut Connection, state: &str) {
        seed_goal_with_id(conn, "G1", state);
    }

    fn seed_card(conn: &mut Connection, card_id: &str, goal_id: &str, lineage_id: &str) {
        orch_store::write(conn, |tx| {
            orch_store::work::insert_lineage(tx, lineage_id, "R1", &[], &[], 100.0)?;
            let spec = serde_json::json!({});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: card_id,
                    goal_id,
                    repo_id: "R1",
                    lineage_id,
                    slug: card_id,
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "ready",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: Some(100.0),
                }],
                100.0,
            )?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn events_match_feedback_applied_and_archived_mock_scenarios_exactly() {
        let applied_doc: Value = serde_json::from_str(include_str!(
            "../../orch-mock/scenarios/feedback_applied.json"
        ))
        .unwrap();
        let applied_events_json = applied_doc["responses"][0]["events"].as_array().unwrap();
        let rec_ev = received_events("G1", "F12");
        assert_eq!(
            serde_json::to_value(&rec_ev.receipt).unwrap(),
            applied_doc["responses"][0]["response"]["receipt"]
        );
        assert_eq!(
            serde_json::to_value(&rec_ev.receipt_event).unwrap(),
            applied_events_json[0]
        );
        assert_eq!(
            serde_json::to_value(&rec_ev.banner_event).unwrap(),
            applied_events_json[1]
        );

        let app_ev = applied_events(
            "G1",
            "F12",
            &["C00016".to_owned(), "C00018".to_owned()],
            &["C00013".to_owned()],
            1_765_400_000.0,
        );
        assert_eq!(
            serde_json::to_value(&app_ev.receipt_event).unwrap(),
            applied_events_json[5]
        );
        assert_eq!(
            serde_json::to_value(&app_ev.banner_event).unwrap(),
            applied_events_json[6]
        );

        let archived_doc: Value = serde_json::from_str(include_str!(
            "../../orch-mock/scenarios/feedback_archived.json"
        ))
        .unwrap();
        let archived_events_json = archived_doc["responses"][0]["events"].as_array().unwrap();
        let arch_ev = archived_events("G1", "F13", 1_765_400_000.0);
        assert_eq!(
            serde_json::to_value(&arch_ev.receipt_event).unwrap(),
            archived_events_json[2]
        );
        assert_eq!(
            serde_json::to_value(&arch_ev.banner_event).unwrap(),
            archived_events_json[3]
        );
    }

    #[test]
    fn submit_apply_archive_enforces_monotonic_terminal_state_and_redacts_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed_goal(&mut conn, "active");
        seed_card(&mut conn, "C00002", "G1", "L2");
        seed_card(&mut conn, "C00003", "G1", "L3");

        let token = format!("ghp_{}", "a1B2".repeat(9));
        let SubmitOutcome::Accepted(ev1) = submit_feedback(
            &mut conn,
            "G1",
            &format!("Adjust color without token {token}"),
            1_000.0,
        )
        .unwrap() else {
            panic!("expected accepted");
        };
        assert_eq!(ev1.receipt_id, "F1");
        assert_eq!(ev1.state, FeedbackState::Received);

        let rows = list_goal_feedbacks(&conn, "G1").unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].text.contains(&token));

        let TransitionOutcome::Updated(applied) =
            apply_feedback(&mut conn, "F1", &["C00002".to_owned()], &[], 1_010.0).unwrap()
        else {
            panic!("expected updated");
        };
        assert_eq!(applied.state, FeedbackState::Applied);

        // Terminal feedback cannot be re-applied or archived.
        assert_eq!(
            archive_feedback(&mut conn, "F1", 1_020.0).unwrap(),
            TransitionOutcome::AlreadyTerminal
        );
        assert_eq!(
            apply_feedback(&mut conn, "F1", &["C00003".to_owned()], &[], 1_020.0).unwrap(),
            TransitionOutcome::AlreadyTerminal
        );

        // Second submission gets F2 and can be archived cleanly.
        let SubmitOutcome::Accepted(ev2) =
            submit_feedback(&mut conn, "G1", "Keep current spacing", 1_030.0).unwrap()
        else {
            panic!("expected accepted");
        };
        assert_eq!(ev2.receipt_id, "F2");
        let TransitionOutcome::Updated(archived) =
            archive_feedback(&mut conn, "F2", 1_040.0).unwrap()
        else {
            panic!("expected archived");
        };
        assert_eq!(archived.state, FeedbackState::Archived);
    }

    #[test]
    fn submit_rejects_needs_cards_without_storing_and_apply_validates_cards_and_overlap() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed_goal_with_id(&mut conn, "G1", "needs_cards");
        seed_goal_with_id(&mut conn, "G2", "active");
        seed_card(&mut conn, "C00010", "G1", "L10");
        seed_card(&mut conn, "C00011", "G1", "L11");
        seed_card(&mut conn, "C00020", "G2", "L20");

        // Submitting to `needs_cards` is rejected with GoalNotActive and persists nothing.
        assert_eq!(
            submit_feedback(&mut conn, "G1", "too early", 100.0).unwrap(),
            SubmitOutcome::GoalNotActive
        );
        assert!(list_goal_feedbacks(&conn, "G1").unwrap().is_empty());

        // Once G1 becomes active, the first accepted receipt is F1.
        orch_store::write(&mut conn, |tx| {
            tx.execute("UPDATE goals SET state = 'active' WHERE id = 'G1'", [])?;
            Ok(())
        })
        .unwrap();
        let SubmitOutcome::Accepted(ev) =
            submit_feedback(&mut conn, "G1", "adjust layout", 110.0).unwrap()
        else {
            panic!("expected accepted");
        };
        assert_eq!(ev.receipt_id, "F1");

        // Missing card, cross-goal card, duplicate card, and affected/kept overlap all fail
        // without changing F1 from `received`.
        assert_eq!(
            apply_feedback(&mut conn, "F1", &["C00999".to_owned()], &[], 120.0).unwrap(),
            TransitionOutcome::InvalidInput
        );
        assert_eq!(
            apply_feedback(&mut conn, "F1", &["C00020".to_owned()], &[], 120.0).unwrap(),
            TransitionOutcome::InvalidInput
        );
        assert_eq!(
            apply_feedback(
                &mut conn,
                "F1",
                &["C00010".to_owned()],
                &["C00010".to_owned()],
                120.0,
            )
            .unwrap(),
            TransitionOutcome::InvalidInput
        );
        assert_eq!(
            apply_feedback(
                &mut conn,
                "F1",
                &["C00010".to_owned(), "C00010".to_owned()],
                &[],
                120.0,
            )
            .unwrap(),
            TransitionOutcome::InvalidInput
        );

        let still_received = list_goal_feedbacks(&conn, "G1").unwrap();
        assert_eq!(still_received.len(), 1);
        assert_eq!(still_received[0].state, FeedbackState::Received.as_str());

        // Retrying with disjoint valid cards belonging to G1 succeeds.
        let TransitionOutcome::Updated(applied) = apply_feedback(
            &mut conn,
            "F1",
            &["C00010".to_owned()],
            &["C00011".to_owned()],
            130.0,
        )
        .unwrap() else {
            panic!("expected updated");
        };
        assert_eq!(applied.state, FeedbackState::Applied);
    }

    #[test]
    fn list_goal_feedbacks_isolates_corrupted_rows_and_rejects_non_finite_timestamps() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(tmp.path().join("v3.db")).unwrap();
        orch_store::migrate_to(&mut conn, 3).unwrap();
        assert!(list_goal_feedbacks(&conn, "G1").unwrap().is_empty());

        orch_store::migrate(&mut conn).unwrap();
        seed_goal(&mut conn, "active");
        assert!(submit_feedback(&mut conn, "G1", "hi", f64::NAN).is_err());

        submit_feedback(&mut conn, "G1", "good note", 100.0).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO feedbacks (id, goal_id, text, state, affected_cards_json, created_at) \
                 VALUES ('F2', 'G1', 'bad', 'received', '{', 110.0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let rows = list_goal_feedbacks(&conn, "G1").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "F1");
    }
}
