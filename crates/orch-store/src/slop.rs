//! Where worker tokens went: a read-only summary of ended attempts (§12 cost per merged
//! card). It changes nothing and needs no lock, so `orch status` can open it read-only.
//!
//! An attempt the checks or the verifier rejected keeps its worker outcome (`succeeded`)
//! and gets a strike row, so a strike, not the outcome, marks the attempt as failed.

use rusqlite::{Connection, params};

use crate::StoreError;

/// What became of the tokens of one ended attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bucket {
    /// A clean attempt of a card that merged.
    Delivered,
    /// Struck by the checks or the verifier, or an outcome that counts as a failure (§5).
    Failed,
    /// Ended without a result and without a strike (quota, transient, superseded, ...).
    Uncounted,
    /// A clean attempt of a card that was cancelled or whose merge was reverted.
    Abandoned,
    /// A clean attempt of a card that is still open.
    Pending,
}

impl Bucket {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::Uncounted => "uncounted",
            Self::Abandoned => "abandoned",
            Self::Pending => "pending",
        }
    }

    /// Spending that has produced nothing that merged and will not.
    #[must_use]
    pub fn is_waste(self) -> bool {
        matches!(self, Self::Failed | Self::Uncounted | Self::Abandoned)
    }
}

/// Token totals of a group of attempts. `tokens` is input, output and cache writes;
/// cache reads are kept apart because they cost far less.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spend {
    pub attempts: i64,
    pub tokens: i64,
    pub cache_read: i64,
    pub usd_est: f64,
    /// Attempts with no recorded usage (counted in `attempts`, not in the totals).
    pub unmeasured: i64,
}

impl Spend {
    fn add(&mut self, row: &Row) {
        self.attempts += 1;
        if row.measured {
            self.tokens += row.tokens;
            self.cache_read += row.cache_read;
        } else {
            self.unmeasured += 1;
        }
        self.usd_est += row.usd_est;
    }
}

/// The slop report.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SlopReport {
    /// By bucket, in [`Bucket`] order; a bucket with no attempts is left out.
    pub by_bucket: Vec<(Bucket, Spend)>,
    /// By the attempt's recorded outcome, sorted by outcome text.
    pub by_outcome: Vec<(String, Spend)>,
    pub total: Spend,
    pub merged_cards: i64,
    /// Every attempt of the merged cards, failed ones included.
    pub merged_card_spend: Spend,
    /// Verifier runs recorded at or after `since` (`attempts` counts runs). This is
    /// a total, not split by bucket.
    pub judge: Spend,
}

impl SlopReport {
    /// Tokens of all attempts of merged cards per merged card.
    #[must_use]
    pub fn tokens_per_merged_card(&self) -> Option<f64> {
        #[allow(clippy::cast_precision_loss)]
        (self.merged_cards > 0)
            .then(|| self.merged_card_spend.tokens as f64 / self.merged_cards as f64)
    }

    /// Share of measured tokens in the waste buckets.
    #[must_use]
    pub fn waste_share(&self) -> Option<f64> {
        let waste: i64 = self
            .by_bucket
            .iter()
            .filter(|(b, _)| b.is_waste())
            .map(|(_, s)| s.tokens)
            .sum();
        #[allow(clippy::cast_precision_loss)]
        (self.total.tokens > 0).then(|| waste as f64 / self.total.tokens as f64)
    }
}

struct Row {
    outcome: String,
    card_state: String,
    failed: bool,
    measured: bool,
    tokens: i64,
    cache_read: i64,
    usd_est: f64,
}

impl Row {
    fn bucket(&self) -> Bucket {
        if self.failed {
            Bucket::Failed
        } else if self.outcome != "succeeded" {
            Bucket::Uncounted
        } else {
            match self.card_state.as_str() {
                "merged" => Bucket::Delivered,
                "cancelled" | "reverted" => Bucket::Abandoned,
                _ => Bucket::Pending,
            }
        }
    }
}

/// Summarize the attempts that ended and started at or after `since` (all when `None`).
///
/// # Errors
/// A database failure, or a `since` that is not a number.
pub fn report(conn: &Connection, since: Option<f64>) -> Result<SlopReport, StoreError> {
    // SQLite binds NaN as NULL, so every comparison would be false and the report would
    // say that nothing was spent. Refuse it instead of showing an empty report.
    if since.is_some_and(f64::is_nan) {
        return Err(StoreError::Invalid("since is not a number"));
    }
    // What a person undid was not delivered, whatever the state of its card says.
    let undone = if crate::user_version(conn)? >= 4 {
        "SELECT EXISTS (SELECT 1 FROM merges r WHERE r.revert_of = m.id AND r.status = 'merged') \
         FROM merges m WHERE m.card_id = c.id AND m.status = 'merged' AND m.revert_of IS NULL \
         ORDER BY m.rowid DESC LIMIT 1"
    } else {
        "0"
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT a.outcome, \
                CASE WHEN c.state = 'merged' AND ({undone}) THEN 'reverted' ELSE c.state END, \
                a.counts_as_failure = 1 OR EXISTS \
                    (SELECT 1 FROM lineage_strikes s WHERE s.attempt_id = a.id), \
                a.tokens_in IS NOT NULL OR a.tokens_out IS NOT NULL, \
                COALESCE(a.tokens_in, 0) + COALESCE(a.tokens_out, 0) \
                    + COALESCE(a.cache_write_tokens, 0), \
                COALESCE(a.cache_read_tokens, 0), COALESCE(a.usd_est, 0), c.id \
         FROM attempts a JOIN cards c ON c.id = a.card_id \
         WHERE a.ended_at IS NOT NULL AND a.started_at >= ? \
         ORDER BY a.started_at, a.id",
    ))?;
    let rows = stmt.query_map(params![since.unwrap_or(f64::NEG_INFINITY)], |r| {
        Ok((
            Row {
                outcome: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                card_state: r.get(1)?,
                failed: r.get(2)?,
                measured: r.get(3)?,
                tokens: r.get(4)?,
                cache_read: r.get(5)?,
                usd_est: r.get(6)?,
            },
            r.get::<_, String>(7)?,
        ))
    })?;
    let mut buckets = std::collections::BTreeMap::<Bucket, Spend>::new();
    let mut outcomes = std::collections::BTreeMap::<String, Spend>::new();
    let mut merged = std::collections::BTreeSet::<String>::new();
    let mut out = SlopReport::default();
    for row in rows {
        let (row, card) = row?;
        buckets.entry(row.bucket()).or_default().add(&row);
        outcomes.entry(row.outcome.clone()).or_default().add(&row);
        out.total.add(&row);
        if row.card_state == "merged" {
            merged.insert(card);
            out.merged_card_spend.add(&row);
        }
    }
    out.by_bucket = buckets.into_iter().collect();
    out.by_outcome = outcomes.into_iter().collect();
    out.merged_cards = i64::try_from(merged.len()).unwrap_or(i64::MAX);
    // A row without a role is from before there were any: a judge's then named no attempt.
    let judged = if crate::user_version(conn)? >= 4 {
        "role_tag = 'verify' OR (role_tag IS NULL AND attempt_id IS NULL)"
    } else {
        "attempt_id IS NULL"
    };
    let sql = format!(
        "SELECT COUNT(*), COALESCE(SUM(tokens_in + tokens_out + cache_write_tokens), 0), \
                COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(usd_est), 0) \
         FROM ledger WHERE ({judged}) AND ts >= ?"
    );
    out.judge = conn.query_row(&sql, params![since.unwrap_or(f64::NEG_INFINITY)], |r| {
        Ok(Spend {
            attempts: r.get(0)?,
            tokens: r.get(1)?,
            cache_read: r.get(2)?,
            usd_est: r.get(3)?,
            unmeasured: 0,
        })
    })?;
    Ok(out)
}

/// Cards of one size that have to be done before one of them can cost far too much (§12).
const COST_HISTORY: usize = 30;
/// A card that cost more than this many times the median of its size is far off (§12).
const COST_FAR_OFF: f64 = 10.0;

/// What a card cost that is far off what the done cards of its size cost, in tokens as
/// [`Spend::tokens`] counts them: of a subscription nothing else is paid, and a card can use
/// both.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FarOff {
    pub tokens: f64,
    /// The median of the done cards.
    pub usual: f64,
}

/// Whether the calls for `card` so far, its workers' and its judges', cost over ten times the
/// median of the done cards of its size (§12). `None` too while fewer than thirty are done and
/// measured.
///
/// # Errors
/// A database failure.
pub fn far_off(conn: &Connection, card: &str) -> Result<Option<FarOff>, StoreError> {
    let spent = "SELECT TOTAL(l.tokens_in + l.tokens_out + l.cache_write_tokens) AS tokens \
                 FROM cards c JOIN attempts a ON a.card_id = c.id \
                 JOIN ledger l ON l.attempt_id = a.id";
    let tokens: f64 = conn.query_row(&format!("{spent} WHERE c.id = ?1"), [card], |r| r.get(0))?;
    let mut stmt = conn.prepare(&format!(
        "{spent} WHERE c.id <> ?1 AND c.state IN ('merged', 'pinned') \
             AND json_extract(c.spec, '$.size_planned') = \
                 (SELECT json_extract(spec, '$.size_planned') FROM cards WHERE id = ?1) \
         GROUP BY c.id HAVING tokens > 0 ORDER BY tokens"
    ))?;
    let done = stmt.query_map([card], |r| r.get(0))?;
    let done: Vec<f64> = done.collect::<Result<_, _>>()?;
    if done.len() < COST_HISTORY {
        return Ok(None);
    }
    let usual = f64::midpoint(done[(done.len() - 1) / 2], done[done.len() / 2]);
    Ok((tokens > COST_FAR_OFF * usual).then_some(FarOff { tokens, usual }))
}

/// How much of what every recorded call at or after `since` read came from a prompt cache
/// (§12). `None` when no call was measured.
///
/// # Errors
/// A database failure.
pub fn cache_read_share(conn: &Connection, since: f64) -> Result<Option<f64>, StoreError> {
    Ok(conn.query_row(
        "SELECT SUM(cache_read_tokens) * 1.0 / NULLIF(SUM(COALESCE(tokens_in, 0) \
             + COALESCE(cache_read_tokens, 0) + COALESCE(cache_write_tokens, 0)), 0) \
         FROM ledger WHERE ts >= ?1",
        [since],
        |r| r.get(0),
    )?)
}
