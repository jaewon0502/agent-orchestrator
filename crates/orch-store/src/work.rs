//! Write queries of the P1a manager loop (S5a): repos, goals, cards and their holds,
//! lineages and strikes, attempts, verdicts and the merge queue (ports of
//! `store.repo.insert_repo` ... `list_queued_merges` in the Python reference
//! `src/orch/store/repo.py`), with the few reads that go with them.
//!
//! As in [`crate::write`], each write takes the caller's `BEGIN IMMEDIATE` transaction, so
//! a state change and the rows that go with it commit together (PORTING.md R6). Values are
//! the raw texts the database holds: states, kinds and outcomes are strings, and a card
//! spec is the canonical JSON the engine made. Typing them is the engine's job.
//!
//! The reference raises `KeyError` where a row must exist; here that is
//! [`StoreError::NotFound`].

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::canon::dumps;
use crate::error::StoreError;
use crate::read::{self, CardRow, LineageRow, json, placeholders, query, query_one};
use crate::write::{IdKind, format_id, next_number};

/// Card states a hold leaves alone (`model.TERMINAL_CARD_STATES`).
pub const TERMINAL_CARD_STATES: &[&str] = &["merged", "cancelled"];

fn next_id(tx: &Transaction<'_>, kind: IdKind) -> Result<String, StoreError> {
    format_id(kind, next_number(tx, kind)?)
}

/// The next id of `kind` (`store.next_id`), for ids card intake issues.
///
/// # Errors
/// A database failure.
pub fn issue_id(tx: &Transaction<'_>, kind: IdKind) -> Result<String, StoreError> {
    next_id(tx, kind)
}

fn require(changed: usize, what: &'static str, key: &str) -> Result<(), StoreError> {
    if changed == 0 {
        Err(StoreError::NotFound {
            what,
            key: key.to_string(),
        })
    } else {
        Ok(())
    }
}

fn texts(items: &[String]) -> String {
    dumps(&Value::Array(
        items.iter().map(|s| Value::String(s.clone())).collect(),
    ))
}

/// Order-keeping union (`list(dict.fromkeys([*a, *b]))`).
fn union(a: &[String], b: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(a.len() + b.len());
    for s in a.iter().chain(b) {
        if !out.contains(s) {
            out.push(s.clone());
        }
    }
    out
}

// ------------------------------------------------------------------------------------- repos

/// One `repos` row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRow {
    pub id: String,
    pub source_path: String,
    pub canonical_path: String,
    pub default_branch: String,
    pub remote_url: Option<String>,
    pub public: Option<bool>,
}

fn repo(row: &Row<'_>) -> Result<RepoRow, StoreError> {
    Ok(RepoRow {
        id: row.get("id")?,
        source_path: row.get("source_path")?,
        canonical_path: row.get("canonical_path")?,
        default_branch: row.get("default_branch")?,
        remote_url: row.get("remote_url")?,
        public: row.get::<_, Option<i64>>("public")?.map(|v| v != 0),
    })
}

/// # Errors
/// A database failure, such as a repo id or source path already stored.
pub fn insert_repo(tx: &Transaction<'_>, r: &RepoRow, now: f64) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO repos(id, source_path, canonical_path, default_branch, remote_url, public, \
         created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![
            r.id,
            r.source_path,
            r.canonical_path,
            r.default_branch,
            r.remote_url,
            r.public.map(i64::from),
            now
        ],
    )?;
    Ok(())
}

/// # Errors
/// A database failure.
pub fn get_repo(conn: &rusqlite::Connection, repo_id: &str) -> Result<Option<RepoRow>, StoreError> {
    query_one(conn, "SELECT * FROM repos WHERE id = ?", &[&repo_id], repo)
}

/// Repos in insertion order.
///
/// # Errors
/// A database failure.
pub fn list_repos(conn: &rusqlite::Connection) -> Result<Vec<RepoRow>, StoreError> {
    query(conn, "SELECT * FROM repos ORDER BY rowid", &[], repo)
}

// ------------------------------------------------------------------------------------- goals

/// A goal to store.
#[derive(Clone, Debug)]
pub struct NewGoal<'a> {
    pub id: &'a str,
    pub repo_id: &'a str,
    pub prompt: &'a str,
    /// `GoalState` text.
    pub state: &'a str,
    pub milestone: Option<&'a str>,
    /// `Effect` texts.
    pub allowed_effects: &'a [String],
    /// `None` (or 0, as the reference's `goal.created_at or t`): `now`.
    pub created_at: Option<f64>,
}

fn phase_for_state(state: &str) -> &'static str {
    match state {
        "needs_cards" => "intake",
        "done" => "done",
        "cancelled" => "cancelled",
        _ => "running",
    }
}

/// # Errors
/// A database failure.
pub fn insert_goal(tx: &Transaction<'_>, g: &NewGoal<'_>, now: f64) -> Result<(), StoreError> {
    if crate::db::user_version(tx)? >= 4 {
        tx.execute(
            "INSERT INTO goals(id, repo_id, prompt, state, phase, milestone, allowed_effects, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                g.id,
                g.repo_id,
                g.prompt,
                g.state,
                phase_for_state(g.state),
                g.milestone,
                texts(g.allowed_effects),
                or_now(g.created_at, now),
                now
            ],
        )?;
    } else {
        tx.execute(
            "INSERT INTO goals(id, repo_id, prompt, state, milestone, allowed_effects, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                g.id,
                g.repo_id,
                g.prompt,
                g.state,
                g.milestone,
                texts(g.allowed_effects),
                or_now(g.created_at, now),
                now
            ],
        )?;
    }
    Ok(())
}

fn or_now(t: Option<f64>, now: f64) -> f64 {
    match t {
        Some(t) if t != 0.0 => t,
        _ => now,
    }
}

/// # Errors
/// [`StoreError::NotFound`] for a missing goal; a database failure.
pub fn set_goal_state(
    tx: &Transaction<'_>,
    goal_id: &str,
    state: &str,
    now: f64,
) -> Result<(), StoreError> {
    let n = if crate::db::user_version(tx)? >= 4 {
        tx.execute(
            "UPDATE goals SET state = ?, phase = ?, updated_at = ? WHERE id = ?",
            params![state, phase_for_state(state), now, goal_id],
        )?
    } else {
        tx.execute(
            "UPDATE goals SET state = ?, updated_at = ? WHERE id = ?",
            params![state, now, goal_id],
        )?
    };
    require(n, "goal", goal_id)
}

// ------------------------------------------------------------------------------------- cards

/// A card to store.
#[derive(Clone, Debug)]
pub struct NewCard<'a> {
    pub id: &'a str,
    pub goal_id: &'a str,
    pub repo_id: &'a str,
    pub lineage_id: &'a str,
    pub slug: &'a str,
    /// `CardKind` text.
    pub kind: &'a str,
    /// The whole spec as the engine serialises it; stored as canonical JSON.
    pub spec: &'a Value,
    /// Card ids this card waits for (`spec.depends_on`).
    pub depends_on: &'a [String],
    /// `CardState` text.
    pub state: &'a str,
    pub acceptance_ref: Option<&'a str>,
    pub acceptance_hashes: &'a [(String, String)],
    pub hold_reason: Option<&'a str>,
    pub hold_kind: Option<&'a str>,
    pub created_at: Option<f64>,
}

/// Insert cards and their `card_deps` rows. A dependency may point at a card of the same
/// batch or at a stored card; anything else fails the foreign key, and the caller's
/// transaction rolls the whole batch back.
///
/// # Errors
/// A database failure.
pub fn insert_cards(
    tx: &Transaction<'_>,
    cards: &[NewCard<'_>],
    now: f64,
) -> Result<(), StoreError> {
    for c in cards {
        let hashes = Value::Array(
            c.acceptance_hashes
                .iter()
                .map(|(p, h)| {
                    Value::Array(vec![Value::String(p.clone()), Value::String(h.clone())])
                })
                .collect(),
        );
        tx.execute(
            "INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             acceptance_ref, acceptance_hashes, hold_reason, created_at, updated_at, hold_kind) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                c.id,
                c.goal_id,
                c.repo_id,
                c.lineage_id,
                c.slug,
                c.kind,
                dumps(c.spec),
                c.state,
                c.acceptance_ref,
                dumps(&hashes),
                c.hold_reason,
                or_now(c.created_at, now),
                now,
                c.hold_kind
            ],
        )?;
    }
    for c in cards {
        for dep in c.depends_on {
            tx.execute(
                "INSERT INTO card_deps(card_id, depends_on) VALUES (?, ?)",
                params![c.id, dep],
            )?;
        }
    }
    Ok(())
}

/// Set a card's state. With `expect` it is a compare-and-set: `false` when the current
/// state is none of `expect`. Without it a missing card is [`StoreError::NotFound`].
///
/// # Errors
/// As above; a database failure.
pub fn set_card_state(
    tx: &Transaction<'_>,
    card_id: &str,
    state: &str,
    expect: Option<&[&str]>,
    now: f64,
) -> Result<bool, StoreError> {
    let mut sql = String::from("UPDATE cards SET state = ?, updated_at = ? WHERE id = ?");
    let mut args: Vec<&dyn rusqlite::ToSql> = vec![&state, &now, &card_id];
    if let Some(exp) = expect {
        sql.push_str(" AND state IN ");
        sql.push_str(&placeholders(exp.len()));
        args.extend(exp.iter().map(|s| s as &dyn rusqlite::ToSql));
    }
    let n = tx.execute(&sql, rusqlite::params_from_iter(args))?;
    if expect.is_none() {
        require(n, "card", card_id)?;
    }
    Ok(n == 1)
}

/// Record the pinned acceptance ref and the sha256 of each pinned file (sorted by path).
///
/// # Errors
/// [`StoreError::NotFound`] for a missing card; a database failure.
pub fn set_acceptance(
    tx: &Transaction<'_>,
    card_id: &str,
    acceptance_ref: &str,
    hashes: &[(String, String)],
    now: f64,
) -> Result<(), StoreError> {
    let mut sorted = hashes.to_vec();
    sorted.sort();
    let value = Value::Array(
        sorted
            .into_iter()
            .map(|(p, h)| Value::Array(vec![Value::String(p), Value::String(h)]))
            .collect(),
    );
    let n = tx.execute(
        "UPDATE cards SET acceptance_ref = ?, acceptance_hashes = ?, updated_at = ? WHERE id = ?",
        params![acceptance_ref, dumps(&value), now, card_id],
    )?;
    require(n, "card", card_id)
}

/// What a card-problem hold was decided on (`model.HoldFingerprint`). Unholding is refused
/// while none of it changed, unless forced (owner decision 2026-12-07).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldFingerprint {
    /// sha256 of the stored card spec JSON (the card file).
    pub spec_sha256: String,
    /// Tree of the canonical main at hold time.
    pub base_tree: Option<String>,
    /// Hash of the applied control snapshot.
    pub policy_hash: Option<String>,
    /// Pinned acceptance commit the card runs with, if any.
    pub acceptance_ref: Option<String>,
    /// (host id, image id) of the applied R2 places: sorted, each once.
    pub r2_images: Vec<(String, String)>,
}

impl HoldFingerprint {
    /// A fingerprint with its image pairs sorted and deduplicated, as the reference keeps
    /// them, so one read back equals one built in any order.
    #[must_use]
    pub fn new(
        spec_sha256: String,
        base_tree: Option<String>,
        policy_hash: Option<String>,
        acceptance_ref: Option<String>,
        mut r2_images: Vec<(String, String)>,
    ) -> Self {
        r2_images.sort();
        r2_images.dedup();
        Self {
            spec_sha256,
            base_tree,
            policy_hash,
            acceptance_ref,
            r2_images,
        }
    }

    /// The stored fingerprint JSON read back; `None` when missing or malformed.
    #[must_use]
    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let spec = obj.get("spec_sha256")?.as_str()?.to_string();
        let text = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_string);
        let mut images = Vec::new();
        for pair in obj
            .get("r2_images")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let p = pair.as_array()?;
            if p.len() != 2 {
                return None;
            }
            images.push((p[0].as_str()?.to_string(), p[1].as_str()?.to_string()));
        }
        Some(Self::new(
            spec,
            text("base_tree"),
            text("policy_hash"),
            text("acceptance_ref"),
            images,
        ))
    }

    /// Names of the fields that differ in `now` (empty: nothing changed).
    #[must_use]
    pub fn changed(&self, now: &Self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.spec_sha256 != now.spec_sha256 {
            out.push("spec_sha256");
        }
        if self.base_tree != now.base_tree {
            out.push("base_tree");
        }
        if self.policy_hash != now.policy_hash {
            out.push("policy_hash");
        }
        if self.acceptance_ref != now.acceptance_ref {
            out.push("acceptance_ref");
        }
        if self.r2_images != now.r2_images {
            out.push("r2_images");
        }
        out
    }
}

/// What goes with a hold (schema 3 columns). A new hold replaces all three.
#[derive(Clone, Debug, Default)]
pub struct Hold<'a> {
    /// `HoldKind` text; `None` keeps the behaviour from before hold kinds.
    pub kind: Option<&'a str>,
    /// What a card-problem hold was decided on.
    pub fingerprint: Option<&'a HoldFingerprint>,
    /// Manager facts shown with the hold (a JSON object).
    pub facts: Option<&'a Value>,
}

/// Hold a card. Merged and cancelled cards stay as they are (`false`).
///
/// # Errors
/// A database failure.
pub fn hold_card(
    tx: &Transaction<'_>,
    card_id: &str,
    reason: &str,
    hold: &Hold<'_>,
    now: f64,
) -> Result<bool, StoreError> {
    let sql = format!(
        "UPDATE cards SET state = ?, hold_reason = ?, hold_kind = ?, hold_fingerprint = ?, \
         hold_facts = ?, updated_at = ? WHERE id = ? AND state NOT IN {}",
        placeholders(TERMINAL_CARD_STATES.len())
    );
    let fp = hold
        .fingerprint
        .map(|f| dumps(&serde_json::to_value(f).expect("a fingerprint serializes")));
    let facts = hold.facts.map(dumps);
    let mut args: Vec<&dyn rusqlite::ToSql> =
        vec![&"held", &reason, &hold.kind, &fp, &facts, &now, &card_id];
    args.extend(
        TERMINAL_CARD_STATES
            .iter()
            .map(|s| s as &dyn rusqlite::ToSql),
    );
    Ok(tx.execute(&sql, rusqlite::params_from_iter(args))? == 1)
}

/// Release a held card (`false` when it is not held). Without `to_state` a card whose
/// acceptance tests are pinned goes back to `pinned` (its pin cannot change), any other to
/// `waiting`. The hold reason, kind, fingerprint and facts go too.
///
/// # Errors
/// A database failure.
pub fn unhold_card(
    tx: &Transaction<'_>,
    card_id: &str,
    to_state: Option<&str>,
    now: f64,
) -> Result<bool, StoreError> {
    const CLEARED: &str =
        "hold_reason = NULL, hold_kind = NULL, hold_fingerprint = NULL, hold_facts = NULL";
    let n = match to_state {
        None => tx.execute(
            &format!(
                "UPDATE cards SET state = CASE WHEN acceptance_ref IS NOT NULL THEN ? ELSE ? END, \
                 {CLEARED}, updated_at = ? WHERE id = ? AND state = ?"
            ),
            params!["pinned", "waiting", now, card_id, "held"],
        )?,
        Some(state) => tx.execute(
            &format!(
                "UPDATE cards SET state = ?, {CLEARED}, updated_at = ? WHERE id = ? AND state = ?"
            ),
            params![state, now, card_id, "held"],
        )?,
    };
    Ok(n == 1)
}

/// The card's row read inside the caller's transaction.
///
/// # Errors
/// A database failure.
pub fn card(tx: &Transaction<'_>, card_id: &str) -> Result<Option<CardRow>, StoreError> {
    read::get_card(tx, card_id)
}

// ---------------------------------------------------------------------------------- lineages

/// Create a lineage and return its id ("L1", ...).
///
/// # Errors
/// A database failure.
pub fn create_lineage(
    tx: &Transaction<'_>,
    repo_id: &str,
    owns_paths: &[String],
    test_ids: &[String],
    now: f64,
) -> Result<String, StoreError> {
    let id = next_id(tx, IdKind::Lineage)?;
    tx.execute(
        "INSERT INTO lineages(id, repo_id, owns_paths, test_ids, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
        params![id, repo_id, texts(owns_paths), texts(test_ids), now, now],
    )?;
    Ok(id)
}

/// A lineage with an id card intake issued (`manager.repos.insert_lineage`);
/// [`create_lineage`] issues its own.
///
/// # Errors
/// [`StoreError::Invalid`] for an id that is not a lineage id; a database failure.
pub fn insert_lineage(
    tx: &Transaction<'_>,
    lineage_id: &str,
    repo_id: &str,
    owns_paths: &[String],
    test_ids: &[String],
    now: f64,
) -> Result<(), StoreError> {
    let ok = lineage_id
        .strip_prefix('L')
        .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()) && n.bytes().any(|b| b != b'0'));
    if !ok {
        return Err(StoreError::Invalid("not a lineage id"));
    }
    tx.execute(
        "INSERT INTO lineages(id, repo_id, owns_paths, test_ids, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
        params![
            lineage_id,
            repo_id,
            texts(owns_paths),
            texts(test_ids),
            now,
            now
        ],
    )?;
    Ok(())
}

/// Add the paths and test ids of a card attached to a lineage (union, order kept).
///
/// # Errors
/// [`StoreError::NotFound`] for a missing lineage; a database failure.
pub fn extend_lineage(
    tx: &Transaction<'_>,
    lineage_id: &str,
    owns_paths: &[String],
    test_ids: &[String],
    now: f64,
) -> Result<LineageRow, StoreError> {
    let cur = read::get_lineage(tx, lineage_id)?.ok_or_else(|| StoreError::NotFound {
        what: "lineage",
        key: lineage_id.to_string(),
    })?;
    tx.execute(
        "UPDATE lineages SET owns_paths = ?, test_ids = ?, updated_at = ? WHERE id = ?",
        params![
            texts(&union(&cur.owns_paths, owns_paths)),
            texts(&union(&cur.test_ids, test_ids)),
            now,
            lineage_id
        ],
    )?;
    read::get_lineage(tx, lineage_id)?.ok_or(StoreError::Invalid("lineage vanished"))
}

fn bump(tx: &Transaction<'_>, lineage_id: &str, column: &str, now: f64) -> Result<i64, StoreError> {
    let n = tx.execute(
        &format!("UPDATE lineages SET {column} = {column} + 1, updated_at = ? WHERE id = ?"),
        params![now, lineage_id],
    )?;
    require(n, "lineage", lineage_id)?;
    Ok(tx.query_row(
        &format!("SELECT {column} FROM lineages WHERE id = ?"),
        [lineage_id],
        |r| r.get(0),
    )?)
}

fn zero(tx: &Transaction<'_>, lineage_id: &str, column: &str, now: f64) -> Result<(), StoreError> {
    let n = tx.execute(
        &format!("UPDATE lineages SET {column} = 0, updated_at = ? WHERE id = ?"),
        params![now, lineage_id],
    )?;
    require(n, "lineage", lineage_id)
}

/// One counted failure of a lineage (`lineage_strikes`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StrikeRow {
    pub id: i64,
    pub lineage_id: String,
    /// `None` on a strike counted before schema 3.
    pub card_id: Option<String>,
    pub test_ids: Vec<String>,
    pub attempt_id: Option<String>,
    pub verdict_id: Option<String>,
    pub reason: Option<String>,
    pub created_at: f64,
    pub cleared_at: Option<f64>,
}

/// Who got a strike.
#[derive(Clone, Debug, Default)]
pub struct Strike<'a> {
    pub card_id: Option<&'a str>,
    pub test_ids: &'a [String],
    pub attempt_id: Option<&'a str>,
    pub verdict_id: Option<&'a str>,
    pub reason: Option<&'a str>,
}

/// Count one failure that counts and return the new streak.
///
/// # Errors
/// [`StoreError::NotFound`] for a missing lineage; a database failure.
pub fn add_strike(
    tx: &Transaction<'_>,
    lineage_id: &str,
    s: &Strike<'_>,
    now: f64,
) -> Result<i64, StoreError> {
    let n = bump(tx, lineage_id, "strikes", now)?;
    tx.execute(
        "INSERT INTO lineage_strikes(lineage_id, card_id, test_ids, attempt_id, verdict_id, reason, \
         created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![
            lineage_id,
            s.card_id,
            texts(s.test_ids),
            s.attempt_id,
            s.verdict_id,
            s.reason,
            now
        ],
    )?;
    Ok(n)
}

fn clear_strike_rows(tx: &Transaction<'_>, lineage_id: &str, now: f64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE lineage_strikes SET cleared_at = ? WHERE lineage_id = ? AND cleared_at IS NULL",
        params![now, lineage_id],
    )?;
    Ok(())
}

/// Restart the streak: the counter goes to 0 and every open strike row is cleared.
///
/// # Errors
/// [`StoreError::NotFound`] for a missing lineage; a database failure.
pub fn reset_strikes(tx: &Transaction<'_>, lineage_id: &str, now: f64) -> Result<(), StoreError> {
    zero(tx, lineage_id, "strikes", now)?;
    clear_strike_rows(tx, lineage_id, now)
}

/// Clear the given open strike rows and set the counter to the rows still open; returns
/// the rows cleared.
///
/// # Errors
/// A database failure.
pub fn clear_strikes(
    tx: &Transaction<'_>,
    lineage_id: &str,
    strike_ids: &[i64],
    now: f64,
) -> Result<usize, StoreError> {
    let mut ids = strike_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(0);
    }
    let sql = format!(
        "UPDATE lineage_strikes SET cleared_at = ? WHERE lineage_id = ? AND cleared_at IS NULL \
         AND id IN {}",
        placeholders(ids.len())
    );
    let mut args: Vec<&dyn rusqlite::ToSql> = vec![&now, &lineage_id];
    args.extend(ids.iter().map(|i| i as &dyn rusqlite::ToSql));
    let cleared = tx.execute(&sql, rusqlite::params_from_iter(args))?;
    let left: i64 = tx.query_row(
        "SELECT count(*) FROM lineage_strikes WHERE lineage_id = ? AND cleared_at IS NULL",
        [lineage_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE lineages SET strikes = ?, updated_at = ? WHERE id = ?",
        params![left, now, lineage_id],
    )?;
    Ok(cleared)
}

/// The strikes of the current streak, oldest first.
///
/// # Errors
/// A database failure or a malformed `test_ids` column.
pub fn open_strikes(
    conn: &rusqlite::Connection,
    lineage_id: &str,
) -> Result<Vec<StrikeRow>, StoreError> {
    query(
        conn,
        "SELECT * FROM lineage_strikes WHERE lineage_id = ? AND cleared_at IS NULL ORDER BY id",
        &[&lineage_id],
        |row| {
            let id: i64 = row.get("id")?;
            let tests: String = row.get("test_ids")?;
            Ok(StrikeRow {
                test_ids: json(&tests, "lineage_strikes", "test_ids", &id.to_string())?,
                lineage_id: row.get("lineage_id")?,
                card_id: row.get("card_id")?,
                attempt_id: row.get("attempt_id")?,
                verdict_id: row.get("verdict_id")?,
                reason: row.get("reason")?,
                created_at: row.get("created_at")?,
                cleared_at: row.get("cleared_at")?,
                id,
            })
        },
    )
}

/// # Errors
/// [`StoreError::NotFound`] for a missing lineage; a database failure.
pub fn add_superseded(tx: &Transaction<'_>, lineage_id: &str, now: f64) -> Result<i64, StoreError> {
    bump(tx, lineage_id, "superseded_streak", now)
}

/// # Errors
/// [`StoreError::NotFound`] for a missing lineage; a database failure.
pub fn reset_superseded(
    tx: &Transaction<'_>,
    lineage_id: &str,
    now: f64,
) -> Result<(), StoreError> {
    zero(tx, lineage_id, "superseded_streak", now)
}

/// # Errors
/// [`StoreError::NotFound`] for a missing lineage; a database failure.
pub fn hold_lineage(
    tx: &Transaction<'_>,
    lineage_id: &str,
    reason: &str,
    now: f64,
) -> Result<(), StoreError> {
    let n = tx.execute(
        "UPDATE lineages SET held = 1, hold_reason = ?, updated_at = ? WHERE id = ?",
        params![reason, now, lineage_id],
    )?;
    require(n, "lineage", lineage_id)
}

/// Release a lineage: the failure counter and the superseded streak restart.
///
/// # Errors
/// [`StoreError::NotFound`] for a missing lineage; a database failure.
pub fn unhold_lineage(tx: &Transaction<'_>, lineage_id: &str, now: f64) -> Result<(), StoreError> {
    let n = tx.execute(
        "UPDATE lineages SET held = 0, hold_reason = NULL, strikes = 0, superseded_streak = 0, \
         updated_at = ? WHERE id = ?",
        params![now, lineage_id],
    )?;
    require(n, "lineage", lineage_id)?;
    clear_strike_rows(tx, lineage_id, now)
}

// ---------------------------------------------------------------------------------- attempts

/// An attempt to store (started; the outcome comes with [`finish_attempt`]).
#[derive(Clone, Debug)]
pub struct NewAttempt<'a> {
    pub id: &'a str,
    pub card_id: &'a str,
    pub lineage_id: &'a str,
    /// `RoleName` text.
    pub role: &'a str,
    pub offering_id: &'a str,
    pub host_id: &'a str,
    pub base_sha: &'a str,
    pub start_tree: &'a str,
    pub started_at: f64,
    pub pgid: Option<i64>,
}

/// # Errors
/// A database failure.
pub fn insert_attempt(tx: &Transaction<'_>, a: &NewAttempt<'_>) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO attempts(id, card_id, lineage_id, role, offering_id, host_id, base_sha, \
         start_tree, started_at, ended_at, outcome, reason, result_tree, pgid, counts_as_failure, \
         content_id, size_actual) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, NULL, ?, 0, \
         NULL, NULL)",
        params![
            a.id,
            a.card_id,
            a.lineage_id,
            a.role,
            a.offering_id,
            a.host_id,
            a.base_sha,
            a.start_tree,
            a.started_at,
            a.pgid
        ],
    )?;
    Ok(())
}

/// # Errors
/// [`StoreError::NotFound`] for a missing attempt; a database failure.
pub fn set_attempt_pgid(
    tx: &Transaction<'_>,
    attempt_id: &str,
    pgid: i64,
) -> Result<(), StoreError> {
    let n = tx.execute(
        "UPDATE attempts SET pgid = ? WHERE id = ?",
        params![pgid, attempt_id],
    )?;
    require(n, "attempt", attempt_id)
}

/// Usage totals of one attempt.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage<'a> {
    pub served_model: Option<&'a str>,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub usd_est: Option<f64>,
}

/// How an attempt ended.
#[derive(Clone, Debug)]
pub struct Finish<'a> {
    /// `Outcome` text.
    pub outcome: &'a str,
    pub reason: Option<&'a str>,
    pub result_tree: Option<&'a str>,
    pub counts_as_failure: bool,
    /// `None` when the attempt's usage was not measured: its usage columns stay NULL (the
    /// reference writes zeros), so the slop report counts it as unmeasured, not as free.
    pub usage: Option<Usage<'a>>,
    pub ended_at: f64,
}

/// Close a running attempt with exactly one outcome; `false` when it already ended (the
/// watchdog and the collector cannot both finish it).
///
/// # Errors
/// A database failure.
pub fn finish_attempt(
    tx: &Transaction<'_>,
    attempt_id: &str,
    f: &Finish<'_>,
) -> Result<bool, StoreError> {
    let u = f.usage.as_ref();
    Ok(tx.execute(
        "UPDATE attempts SET ended_at = ?, outcome = ?, reason = ?, result_tree = ?, \
         counts_as_failure = ?, served_model = ?, tokens_in = ?, tokens_out = ?, \
         cache_read_tokens = ?, cache_write_tokens = ?, usd_est = ? \
         WHERE id = ? AND ended_at IS NULL",
        params![
            f.ended_at,
            f.outcome,
            f.reason,
            f.result_tree,
            i64::from(f.counts_as_failure),
            u.and_then(|u| u.served_model),
            u.map(|u| u.tokens_in),
            u.map(|u| u.tokens_out),
            u.map(|u| u.cache_read_tokens),
            u.map(|u| u.cache_write_tokens),
            u.and_then(|u| u.usd_est),
            attempt_id
        ],
    )? == 1)
}

/// One model call in the §12 ledger: a worker turn, a judge run on `attempt_id` (told
/// apart by the role it is tagged with), or a planning turn, which has no attempt.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LedgerRow<'a> {
    pub attempt_id: Option<&'a str>,
    pub offering_id: &'a str,
    pub usage: Usage<'a>,
    pub duration_s: Option<f64>,
}

/// Append a ledger row, which says whether bought credits paid for the call and how far it moved
/// the limits of its account (§12); returns its id.
///
/// # Errors
/// A database failure.
pub fn ledger_append(
    tx: &Transaction<'_>,
    row: &LedgerRow<'_>,
    ts: f64,
) -> Result<i64, StoreError> {
    let u = &row.usage;
    tx.execute(
        "INSERT INTO ledger(ts, attempt_id, offering_id, served_model, tokens_in, tokens_out, \
         cache_read_tokens, cache_write_tokens, usd_est, duration_s) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            ts,
            row.attempt_id,
            row.offering_id,
            u.served_model,
            u.tokens_in,
            u.tokens_out,
            u.cache_read_tokens,
            u.cache_write_tokens,
            u.usd_est,
            row.duration_s
        ],
    )?;
    let id = tx.last_insert_rowid();
    if crate::user_version(tx)? >= 5 {
        let paid = crate::routes::spends_credits(tx, row.offering_id, ts)?;
        tx.execute(
            "UPDATE ledger SET paid = ?1 WHERE id = ?2",
            params![paid, id],
        )?;
    }
    if crate::user_version(tx)? >= 6 {
        crate::quota::record_moved(tx, id)?;
    }
    Ok(id)
}

/// Record the attempt's `content_id` (an empty id is stored as NULL).
///
/// # Errors
/// [`StoreError::NotFound`] for a missing attempt; a database failure.
pub fn set_attempt_content_id(
    tx: &Transaction<'_>,
    attempt_id: &str,
    content_id: Option<&str>,
) -> Result<(), StoreError> {
    let n = tx.execute(
        "UPDATE attempts SET content_id = ? WHERE id = ?",
        params![content_id.filter(|c| !c.is_empty()), attempt_id],
    )?;
    require(n, "attempt", attempt_id)
}

/// Record the attempt's actual size (`Size` text).
///
/// # Errors
/// [`StoreError::NotFound`] for a missing attempt; a database failure.
pub fn set_attempt_size(
    tx: &Transaction<'_>,
    attempt_id: &str,
    size: Option<&str>,
) -> Result<(), StoreError> {
    let n = tx.execute(
        "UPDATE attempts SET size_actual = ? WHERE id = ?",
        params![size, attempt_id],
    )?;
    require(n, "attempt", attempt_id)
}

// -------------------------------------------------------------------------- DN-12 evidence

/// Record the same-seat usage probe for a worker that ended with a 429.
///
/// # Errors
/// A missing attempt or a database failure.
pub fn set_attempt_agy_429(
    tx: &Transaction<'_>,
    attempt_id: &str,
    quota_left: Option<bool>,
) -> Result<(), StoreError> {
    let n = tx.execute(
        "UPDATE attempts SET agy_429_quota_left = ? WHERE id = ?",
        params![quota_left, attempt_id],
    )?;
    require(n, "attempt", attempt_id)
}

const JUDGE_AGY_429: &str = "judge_agy_429_quota_left";

/// Count positive probes on this card across both roles, including judge
/// refusals that produced no verdict. Exclude the worker being classified.
///
/// # Errors
/// A database failure.
pub fn agy_429_quota_left_count(
    conn: &crate::Connection,
    card_id: &str,
    before_attempt: Option<&str>,
) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT (SELECT count(*) FROM attempts \
         WHERE card_id = ?1 AND agy_429_quota_left = 1 AND id IS NOT ?2) + \
         (SELECT count(*) FROM judge_problems WHERE card_id = ?1 AND code = ?3)",
        params![card_id, before_attempt, JUDGE_AGY_429],
        |row| row.get(0),
    )?)
}

/// Record a positive quota probe for a judge run, never a verdict.
///
/// # Errors
/// A database failure.
pub fn record_judge_agy_429(
    tx: &Transaction<'_>,
    card_id: &str,
    attempt_id: &str,
    candidate_sha: Option<&str>,
    offering_id: &str,
    outcome: &str,
    now: f64,
) -> Result<(), StoreError> {
    let problem = JudgeProblem {
        card_id,
        attempt_id,
        candidate_sha,
        offering_id,
        verdict_id: None,
        code: JUDGE_AGY_429,
        detail: outcome,
    };
    record_judge_problem(tx, &problem, now)
}

/// What a rule found in one judge run (§8.6), by its problem code.
#[derive(Clone, Debug)]
pub struct JudgeProblem<'a> {
    pub card_id: &'a str,
    pub attempt_id: &'a str,
    /// The merge candidate it judged, or `None` for the attempt's own result.
    pub candidate_sha: Option<&'a str>,
    pub offering_id: &'a str,
    pub verdict_id: Option<&'a str>,
    pub code: &'a str,
    pub detail: &'a str,
}

/// # Errors
/// A database failure.
pub fn record_judge_problem(
    tx: &Transaction<'_>,
    p: &JudgeProblem<'_>,
    now: f64,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO judge_problems(card_id, attempt_id, candidate_sha, offering_id, \
         verdict_id, code, detail, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            p.card_id,
            p.attempt_id,
            p.candidate_sha,
            p.offering_id,
            p.verdict_id,
            p.code,
            p.detail,
            now
        ],
    )?;
    Ok(())
}

/// How often judges had the problem `code` with one candidate of an attempt.
///
/// # Errors
/// A database failure.
pub fn count_judge_problems(
    conn: &rusqlite::Connection,
    card_id: &str,
    attempt_id: &str,
    candidate_sha: Option<&str>,
    code: &str,
) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM judge_problems \
         WHERE card_id = ? AND attempt_id = ? AND candidate_sha IS ? AND code = ?",
        params![card_id, attempt_id, candidate_sha, code],
        |row| row.get(0),
    )?)
}

// ---------------------------------------------------------------------------------- verdicts

/// A §8.5 verdict to store.
#[derive(Clone, Debug)]
pub struct NewVerdict<'a> {
    pub card_id: &'a str,
    pub attempt_id: &'a str,
    pub head_sha: &'a str,
    pub patch_id: &'a str,
    pub diff_sha256: &'a str,
    pub verifier_offering: &'a str,
    pub served_model: Option<&'a str>,
    /// `Diversity` text.
    pub diversity: &'a str,
    pub rubric_version: &'a str,
    /// `VerdictValue` text.
    pub verdict: &'a str,
    /// The `Finding` objects.
    pub findings: &'a [Value],
    pub repro_tests: &'a [String],
    pub cost_usd: Option<f64>,
    pub content_id: Option<&'a str>,
}

/// One `verdicts` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VerdictRow {
    pub id: String,
    pub card_id: String,
    pub attempt_id: String,
    pub head_sha: String,
    pub patch_id: String,
    pub diff_sha256: String,
    pub verifier_offering: String,
    pub served_model: Option<String>,
    pub diversity: String,
    pub rubric_version: String,
    pub verdict: String,
    pub findings: Vec<Value>,
    pub repro_tests: Vec<String>,
    pub cost_usd: Option<f64>,
    pub created_at: f64,
    pub content_id: Option<String>,
}

fn verdict(row: &Row<'_>) -> Result<VerdictRow, StoreError> {
    let id: String = row.get("id")?;
    let findings: String = row.get("findings")?;
    let repro: String = row.get("repro_tests")?;
    Ok(VerdictRow {
        findings: json(&findings, "verdicts", "findings", &id)?,
        repro_tests: json(&repro, "verdicts", "repro_tests", &id)?,
        card_id: row.get("card_id")?,
        attempt_id: row.get("attempt_id")?,
        head_sha: row.get("head_sha")?,
        patch_id: row.get("patch_id")?,
        diff_sha256: row.get("diff_sha256")?,
        verifier_offering: row.get("verifier_offering")?,
        served_model: row.get("served_model")?,
        diversity: row.get("diversity")?,
        rubric_version: row.get("rubric_version")?,
        verdict: row.get("verdict")?,
        cost_usd: row.get("cost_usd")?,
        created_at: row.get("created_at")?,
        content_id: read::opt_col(row, "content_id")?,
        id,
    })
}

/// Store a verdict and return its id ("V1", ...).
///
/// # Errors
/// A database failure.
pub fn insert_verdict(
    tx: &Transaction<'_>,
    v: &NewVerdict<'_>,
    now: f64,
) -> Result<String, StoreError> {
    let id = next_id(tx, IdKind::Verdict)?;
    tx.execute(
        "INSERT INTO verdicts(id, card_id, attempt_id, head_sha, patch_id, diff_sha256, \
         verifier_offering, served_model, diversity, rubric_version, verdict, findings, repro_tests, \
         cost_usd, created_at, content_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            id,
            v.card_id,
            v.attempt_id,
            v.head_sha,
            v.patch_id,
            v.diff_sha256,
            v.verifier_offering,
            v.served_model,
            v.diversity,
            v.rubric_version,
            v.verdict,
            dumps(&Value::Array(v.findings.to_vec())),
            texts(v.repro_tests),
            v.cost_usd,
            now,
            v.content_id.filter(|c| !c.is_empty())
        ],
    )?;
    Ok(id)
}

/// # Errors
/// A database failure or a malformed JSON column.
pub fn get_verdict(
    conn: &rusqlite::Connection,
    verdict_id: &str,
) -> Result<Option<VerdictRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM verdicts WHERE id = ?",
        &[&verdict_id],
        verdict,
    )
}

/// Same change (§8.5, §9.1 item 3): a row with a content id matches on it alone; a row
/// from before schema 2, or a caller without a content id, matches on `patch_id`.
const SAME_CHANGE: &str =
    "(content_id = ? OR ((content_id IS NULL OR ? IS NULL) AND patch_id = ?))";

/// The card's verdicts on this change, oldest first.
///
/// # Errors
/// A database failure or a malformed JSON column.
pub fn verdicts_by_patch_id(
    conn: &rusqlite::Connection,
    card_id: &str,
    patch_id: &str,
    content_id: Option<&str>,
) -> Result<Vec<VerdictRow>, StoreError> {
    let cid = content_id.filter(|c| !c.is_empty());
    query(
        conn,
        &format!("SELECT * FROM verdicts WHERE card_id = ? AND {SAME_CHANGE} ORDER BY rowid"),
        &[&card_id, &cid, &cid, &patch_id],
        verdict,
    )
}

/// How far the judge of the card's last PASS was from its builder (§8.4), or `None`.
///
/// # Errors
/// A database failure.
pub fn last_pass_diversity(
    conn: &rusqlite::Connection,
    card_id: &str,
) -> Result<Option<String>, StoreError> {
    let sql = "SELECT diversity FROM verdicts WHERE card_id = ? AND verdict = 'PASS' \
               ORDER BY rowid DESC LIMIT 1";
    Ok(query(conn, sql, &[&card_id], |row| Ok(row.get(0)?))?.pop())
}

/// FAIL verdicts on this change for the card or any card of its lineage.
///
/// # Errors
/// A database failure or a malformed JSON column.
pub fn lineage_fails_by_patch_id(
    conn: &rusqlite::Connection,
    card_id: &str,
    patch_id: &str,
    content_id: Option<&str>,
) -> Result<Vec<VerdictRow>, StoreError> {
    let cid = content_id.filter(|c| !c.is_empty());
    query(
        conn,
        &format!(
            "SELECT * FROM verdicts WHERE {SAME_CHANGE} AND verdict = ? AND (card_id = ? OR card_id IN \
             (SELECT id FROM cards WHERE lineage_id = (SELECT lineage_id FROM cards WHERE id = ?))) \
             ORDER BY rowid"
        ),
        &[&cid, &cid, &patch_id, &"FAIL", &card_id, &card_id],
        verdict,
    )
}

/// The latest PASS for this change, or `None`. A FAIL on the same change for any card of
/// the lineage wins; with `merge_eligible` a same-model-fresh PASS does not count (§8.4).
///
/// # Errors
/// A database failure or a malformed JSON column.
pub fn find_pass_by_patch_id(
    conn: &rusqlite::Connection,
    card_id: &str,
    patch_id: &str,
    merge_eligible: bool,
    content_id: Option<&str>,
) -> Result<Option<VerdictRow>, StoreError> {
    if !lineage_fails_by_patch_id(conn, card_id, patch_id, content_id)?.is_empty() {
        return Ok(None);
    }
    let records = verdicts_by_patch_id(conn, card_id, patch_id, content_id)?;
    Ok(records
        .into_iter()
        .rev()
        .find(|r| r.verdict == "PASS" && !(merge_eligible && r.diversity == "same_model_fresh")))
}

/// The card's newest verdict.
///
/// # Errors
/// A database failure or a malformed JSON column.
pub fn latest_verdict_for_card(
    conn: &rusqlite::Connection,
    card_id: &str,
) -> Result<Option<VerdictRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM verdicts WHERE card_id = ? ORDER BY rowid DESC LIMIT 1",
        &[&card_id],
        verdict,
    )
}

// ---------------------------------------------------------------------------- merge queue

/// One `merges` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MergeRow {
    pub id: String,
    pub repo_id: String,
    pub card_id: String,
    /// `MergeStatus` text.
    pub status: String,
    pub candidate_sha: Option<String>,
    pub expected_old_sha: Option<String>,
    pub patch_id: Option<String>,
    pub reason: Option<String>,
    pub enqueued_at: f64,
    pub updated_at: f64,
    pub merged_at: Option<f64>,
}

fn merge(row: &Row<'_>) -> Result<MergeRow, StoreError> {
    Ok(MergeRow {
        id: row.get("id")?,
        repo_id: row.get("repo_id")?,
        card_id: row.get("card_id")?,
        status: row.get("status")?,
        candidate_sha: row.get("candidate_sha")?,
        expected_old_sha: row.get("expected_old_sha")?,
        patch_id: row.get("patch_id")?,
        reason: row.get("reason")?,
        enqueued_at: row.get("enqueued_at")?,
        updated_at: row.get("updated_at")?,
        merged_at: row.get("merged_at")?,
    })
}

/// Queue a card for merging and return the merge id ("M1", ...).
///
/// # Errors
/// A database failure.
pub fn enqueue_merge(
    tx: &Transaction<'_>,
    repo_id: &str,
    card_id: &str,
    patch_id: Option<&str>,
    now: f64,
) -> Result<String, StoreError> {
    let id = next_id(tx, IdKind::Merge)?;
    tx.execute(
        "INSERT INTO merges(id, repo_id, card_id, status, patch_id, enqueued_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![id, repo_id, card_id, "queued", patch_id, now, now],
    )?;
    Ok(id)
}

/// Count the time in the queue of a card's waiting merge from now.
///
/// # Errors
/// A database failure.
pub fn restart_queued_merge(
    tx: &Transaction<'_>,
    card_id: &str,
    now: f64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE merges SET enqueued_at = ?1, updated_at = ?1 WHERE card_id = ?2 AND status = 'queued'",
        params![now, card_id],
    )?;
    Ok(())
}

/// The patch id a card was last queued with.
///
/// # Errors
/// A database failure.
pub fn last_patch_id(
    conn: &rusqlite::Connection,
    card_id: &str,
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT patch_id FROM merges WHERE card_id = ? AND patch_id IS NOT NULL \
             ORDER BY rowid DESC LIMIT 1",
            [card_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// # Errors
/// A database failure.
pub fn get_merge(
    conn: &rusqlite::Connection,
    merge_id: &str,
) -> Result<Option<MergeRow>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM merges WHERE id = ?",
        &[&merge_id],
        merge,
    )
}

/// Build commits of one goal in merge order. An already-in-main close has
/// no commit to undo for an end-to-end red check.
///
/// # Errors
/// A database failure.
pub fn goal_build_merges(
    conn: &rusqlite::Connection,
    goal: &str,
) -> Result<Vec<MergeRow>, StoreError> {
    query(
        conn,
        "SELECT m.* FROM merges m JOIN cards c ON c.id=m.card_id \
         WHERE c.goal_id=? AND c.kind='build' AND m.status='merged' \
         AND m.candidate_sha IS NOT NULL AND m.expected_old_sha IS NOT NULL \
         ORDER BY m.merged_at, m.rowid",
        &[&goal],
        merge,
    )
}

/// When the card's change first reached main, or `None`.
///
/// # Errors
/// A database failure.
pub fn card_merged_at(
    conn: &rusqlite::Connection,
    card_id: &str,
) -> Result<Option<f64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT MIN(merged_at) FROM merges WHERE card_id = ? AND status = ?",
            params![card_id, "merged"],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// Where a merge row moves.
#[derive(Clone, Debug, Default)]
pub struct MergeMove<'a> {
    /// `MergeStatus` text.
    pub status: &'a str,
    /// `None` keeps the stored SHA.
    pub candidate_sha: Option<&'a str>,
    pub expected_old_sha: Option<&'a str>,
    /// `None` keeps the stored reason.
    pub reason: Option<&'a str>,
    /// The merge ends without a commit of its own: the SHAs of an earlier try go.
    pub no_commit: bool,
}

/// Move a merge row. `committing` needs both SHAs: it is the record committed before the
/// compare-and-swap `update-ref` (§2.1).
///
/// # Errors
/// [`StoreError::NotFound`] for a missing merge; [`StoreError::Invalid`] for `committing`
/// without both SHAs; a database failure.
pub fn set_merge_status(
    tx: &Transaction<'_>,
    merge_id: &str,
    m: &MergeMove<'_>,
    now: f64,
) -> Result<MergeRow, StoreError> {
    let cur = get_merge(tx, merge_id)?.ok_or_else(|| StoreError::NotFound {
        what: "merge",
        key: merge_id.to_string(),
    })?;
    let kept = |new: Option<&str>, stored: Option<String>| {
        new.map(str::to_string).or(stored.filter(|_| !m.no_commit))
    };
    let cand = kept(m.candidate_sha, cur.candidate_sha);
    let old = kept(m.expected_old_sha, cur.expected_old_sha);
    let empty = |s: &Option<String>| s.as_deref().is_none_or(str::is_empty);
    if m.status == "committing" && (empty(&cand) || empty(&old)) {
        return Err(StoreError::Invalid(
            "committing needs candidate_sha and expected_old_sha (§2.1)",
        ));
    }
    let merged_at = if m.status == "merged" {
        Some(now)
    } else {
        cur.merged_at
    };
    tx.execute(
        "UPDATE merges SET status = ?, candidate_sha = ?, expected_old_sha = ?, \
         reason = COALESCE(?, reason), updated_at = ?, merged_at = ? WHERE id = ?",
        params![m.status, cand, old, m.reason, now, merged_at, merge_id],
    )?;
    get_merge(tx, merge_id)?.ok_or(StoreError::Invalid("merge vanished"))
}

/// Rows left in `committing`: what crash recovery settles (§2.1).
///
/// # Errors
/// A database failure.
pub fn get_committing(
    conn: &rusqlite::Connection,
    repo_id: Option<&str>,
) -> Result<Vec<MergeRow>, StoreError> {
    match repo_id {
        None => query(
            conn,
            "SELECT * FROM merges WHERE status = ? ORDER BY rowid",
            &[&"committing"],
            merge,
        ),
        Some(r) => query(
            conn,
            "SELECT * FROM merges WHERE status = ? AND repo_id = ? ORDER BY rowid",
            &[&"committing", &r],
            merge,
        ),
    }
}

/// The repo's queue in arrival order (§9.1 one queue per repo).
///
/// # Errors
/// A database failure.
pub fn list_queued_merges(
    conn: &rusqlite::Connection,
    repo_id: &str,
) -> Result<Vec<MergeRow>, StoreError> {
    query(
        conn,
        "SELECT * FROM merges WHERE repo_id = ? AND status = ? ORDER BY enqueued_at, rowid",
        &[&repo_id, &"queued"],
        merge,
    )
}

// ------------------------------------------------------------------------- card retries

/// Retry state that survives a manager restart (DN-07). Deadlines use the manager clock.
#[derive(Default, Debug, Clone, PartialEq)]
pub struct CardRetry {
    pub blocked_vendors: BTreeSet<String>,
    pub avoid: BTreeSet<String>,
    pub not_before: f64,
    pub judge_excluded: BTreeMap<String, f64>,
}

fn card_retry(row: &Row<'_>) -> Result<CardRetry, StoreError> {
    let id: String = row.get("card_id")?;
    let text = |name| row.get::<_, String>(name);
    Ok(CardRetry {
        blocked_vendors: json(
            &text("blocked_vendors")?,
            "card_retry",
            "blocked_vendors",
            &id,
        )?,
        avoid: json(&text("avoid")?, "card_retry", "avoid", &id)?,
        not_before: row.get("not_before")?,
        judge_excluded: json(
            &text("judge_excluded")?,
            "card_retry",
            "judge_excluded",
            &id,
        )?,
    })
}

/// # Errors
/// A database failure or unreadable retry state.
pub fn get_card_retry(
    conn: &rusqlite::Connection,
    card_id: &str,
) -> Result<Option<CardRetry>, StoreError> {
    query_one(
        conn,
        "SELECT * FROM card_retry WHERE card_id = ?",
        &[&card_id],
        card_retry,
    )
}

/// Replace the card's retry state, deleting the row when no restrictions remain.
///
/// # Errors
/// A database failure.
pub fn save_card_retry(
    tx: &Transaction<'_>,
    card_id: &str,
    retry: &CardRetry,
    now: f64,
) -> Result<(), StoreError> {
    if retry == &CardRetry::default() {
        tx.execute("DELETE FROM card_retry WHERE card_id = ?", [card_id])?;
        return Ok(());
    }
    tx.execute(
        "INSERT INTO card_retry(card_id, blocked_vendors, avoid, not_before, judge_excluded, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(card_id) DO UPDATE SET \
         blocked_vendors = excluded.blocked_vendors, avoid = excluded.avoid, \
         not_before = excluded.not_before, judge_excluded = excluded.judge_excluded, \
         updated_at = excluded.updated_at",
        params![
            card_id,
            dumps(&serde_json::json!(retry.blocked_vendors)),
            dumps(&serde_json::json!(retry.avoid)),
            retry.not_before,
            dumps(&serde_json::json!(retry.judge_excluded)),
            now
        ],
    )?;
    Ok(())
}

/// Retry rows of one repository in insertion order.
///
/// # Errors
/// A database failure or unreadable retry state.
pub fn list_card_retries(
    conn: &rusqlite::Connection,
    repo_id: &str,
) -> Result<Vec<(String, CardRetry)>, StoreError> {
    query(
        conn,
        "SELECT r.* FROM card_retry r JOIN cards c ON c.id = r.card_id \
         WHERE c.repo_id = ? ORDER BY r.rowid",
        &[&repo_id],
        |row| Ok((row.get("card_id")?, card_retry(row)?)),
    )
}

// -------------------------------------------------------------------------- manager inputs

/// The applied control snapshot's part of a card-problem hold (DN-02).
///
/// # Errors
/// A database failure.
pub fn policy_hash(conn: &rusqlite::Connection) -> Result<Option<String>, StoreError> {
    query_one(
        conn,
        "SELECT hash FROM policy_snapshots ORDER BY id DESC LIMIT 1",
        &[],
        |r| Ok(r.get(0)?),
    )
}

/// Images observed at the enabled check places, falling back to the configured tags.
/// Empty for installations using only the local runner.
///
/// # Errors
/// A database failure or malformed host configuration.
pub fn check_images(conn: &rusqlite::Connection) -> Result<Vec<(String, String)>, StoreError> {
    query(
        conn,
        "SELECT h.id, p.image_id, h.config FROM hosts h LEFT JOIN r2_places p ON p.host_id=h.id \
         WHERE h.enabled AND h.in_config AND h.kind IN ('docker_local','docker_remote') ORDER BY h.id",
        &[],
        |r| {
            let id: String = r.get(0)?;
            let image: Option<String> = r.get(1)?;
            let config: Value = json(&r.get::<_, String>(2)?, "hosts", "config", &id)?;
            Ok((
                id,
                image
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| config["r2_image"].as_str().unwrap_or_default().to_owned()),
            ))
        },
    )
}

/// Keep the worker's end mark alongside the attempt. In particular, a successful
/// CLI exit with a blocked report must survive until checks finish (DN-17).
///
/// # Errors
/// A missing attempt or a database failure.
pub fn set_attempt_end_mark(
    tx: &Transaction<'_>,
    attempt_id: &str,
    mark: &Value,
) -> Result<(), StoreError> {
    let n = tx.execute(
        "UPDATE attempts SET end_mark=? WHERE id=?",
        params![dumps(mark), attempt_id],
    )?;
    require(n, "attempt", attempt_id)
}

/// Keep what the snapshots of an attempt showed about the path rules (DN-03).
///
/// # Errors
/// A missing attempt or a database failure.
pub fn set_attempt_scope_facts(
    tx: &Transaction<'_>,
    attempt_id: &str,
    facts: &Value,
) -> Result<(), StoreError> {
    let n = tx.execute(
        "UPDATE attempts SET scope_facts=? WHERE id=?",
        params![dumps(facts), attempt_id],
    )?;
    require(n, "attempt", attempt_id)
}

/// # Errors
/// A database failure or unreadable facts.
pub fn attempt_scope_facts(
    conn: &rusqlite::Connection,
    attempt_id: &str,
) -> Result<Option<Value>, StoreError> {
    let facts: Option<String> = conn
        .query_row(
            "SELECT scope_facts FROM attempts WHERE id=?",
            [attempt_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    facts
        .map(|s| json(&s, "attempts", "scope_facts", attempt_id))
        .transpose()
}

/// # Errors
/// A database failure or unreadable end mark.
pub fn attempt_end_mark(
    conn: &rusqlite::Connection,
    attempt_id: &str,
) -> Result<Option<Value>, StoreError> {
    let mark: Option<String> = conn
        .query_row(
            "SELECT end_mark FROM attempts WHERE id=?",
            [attempt_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    mark.map(|s| json(&s, "attempts", "end_mark", attempt_id))
        .transpose()
}

/// A completed, reproducible check. Infrastructure errors and card problems
/// have no result to reuse (store.repo.put_check_result, DN-13).
pub struct CheckRecord<'a> {
    pub repo_id: &'a str,
    pub purpose: &'a str,
    pub from_tree: &'a str,
    pub tree: &'a str,
    pub config_key: &'a str,
    pub outcome: &'a str,
    pub report: &'a Value,
    pub card_id: Option<&'a str>,
    pub attempt_id: Option<&'a str>,
    pub checked_at: f64,
}

/// Refresh the evidence for the same inputs without changing its row id.
///
/// # Errors
/// A database failure.
pub fn put_check_result(tx: &Transaction<'_>, r: &CheckRecord<'_>) -> Result<i64, StoreError> {
    Ok(tx.query_row(
        "INSERT INTO check_results(repo_id, purpose, from_tree, tree, config_key, outcome, report,
             card_id, attempt_id, checked_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(repo_id, purpose, from_tree, tree, config_key) DO UPDATE SET
             outcome = excluded.outcome, report = excluded.report, card_id = excluded.card_id,
             attempt_id = excluded.attempt_id, checked_at = excluded.checked_at RETURNING id",
        params![
            r.repo_id,
            r.purpose,
            r.from_tree,
            r.tree,
            r.config_key,
            r.outcome,
            dumps(r.report),
            r.card_id,
            r.attempt_id,
            r.checked_at
        ],
        |row| row.get(0),
    )?)
}

/// Delete the results of `repo` checked before `before`, except the baselines of the tree
/// `main`, which count as long as main stays there. Returns how many went.
///
/// # Errors
/// A database failure.
pub fn prune_check_results(
    tx: &Transaction<'_>,
    repo: &str,
    main: Option<&str>,
    before: f64,
) -> Result<usize, StoreError> {
    Ok(tx.execute(
        "DELETE FROM check_results WHERE repo_id = ?1 AND checked_at < ?2
             AND NOT (purpose = 'baseline' AND tree IS ?3)",
        params![repo, before, main],
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_checks_go_but_not_the_baselines_of_main() -> Result<(), StoreError> {
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::migrate(&mut db)?;
        crate::write(&mut db, |tx| {
            tx.execute_batch(
                "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at)
                     VALUES ('R1', 'src', 'r.git', 'main', 1), ('R2', 'src2', 'r2.git', 'main', 1);",
            )?;
            for (repo_id, purpose, tree, checked_at) in [
                ("R1", "attempt", "main", 9.0),
                ("R1", "attempt", "late", 10.0),
                ("R1", "baseline", "main", 9.0),
                ("R1", "baseline", "old", 9.0),
                ("R2", "attempt", "other", 9.0),
            ] {
                let row = CheckRecord {
                    repo_id,
                    purpose,
                    from_tree: "",
                    tree,
                    config_key: "ck1:one",
                    outcome: "pass",
                    report: &Value::Null,
                    card_id: None,
                    attempt_id: None,
                    checked_at,
                };
                put_check_result(tx, &row)?;
            }
            assert_eq!(prune_check_results(tx, "R1", Some("main"), 10.0)?, 2);
            let mut left =
                tx.prepare("SELECT purpose || ':' || tree FROM check_results ORDER BY 1")?;
            let left: Vec<String> = left
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            assert_eq!(left, ["attempt:late", "attempt:other", "baseline:main"]);
            // Without a main nothing old is kept.
            assert_eq!(prune_check_results(tx, "R1", None, 10.0)?, 1);
            Ok(())
        })
    }

    #[test]
    fn checks_replace_only_the_exact_input_key() -> Result<(), StoreError> {
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::migrate(&mut db)?;
        crate::write(&mut db, |tx| {
            tx.execute_batch(
                "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at)
                     VALUES ('R1', 'src', 'r.git', 'main', 1);",
            )?;
            let mut row = CheckRecord {
                repo_id: "R1",
                purpose: "attempt",
                from_tree: "base",
                tree: "candidate",
                config_key: "ck1:first",
                outcome: "pass",
                report: &serde_json::json!({"stage": "done"}),
                card_id: Some("C00001"),
                attempt_id: Some("A1"),
                checked_at: 1.,
            };
            let first = put_check_result(tx, &row)?;
            row.outcome = "fail";
            row.attempt_id = Some("A2");
            row.checked_at = 2.;
            let report = serde_json::json!({"stage": "nonexec", "failures": 2});
            row.report = &report;
            assert_eq!(put_check_result(tx, &row)?, first);
            for other in [
                CheckRecord {
                    from_tree: "other",
                    ..row
                },
                CheckRecord {
                    tree: "other",
                    ..row
                },
                CheckRecord {
                    config_key: "ck1:second",
                    ..row
                },
                CheckRecord {
                    purpose: "recheck",
                    ..row
                },
            ] {
                assert_ne!(put_check_result(tx, &other)?, first);
            }
            let changed: bool = tx.query_row(
                "SELECT outcome='fail' AND attempt_id='A2' AND checked_at=2 AND report=?
                 FROM check_results WHERE id=?",
                (dumps(&report), first),
                |r| r.get(0),
            )?;
            assert!(changed);
            Ok(())
        })
    }

    #[test]
    fn retries_are_scoped_replaced_and_cleared() -> Result<(), StoreError> {
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::migrate(&mut db)?;
        crate::write(&mut db, |tx| {
            tx.execute_batch(
                "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at)
                     VALUES ('R1', 'src', 'r.git', 'main', 1);
                 INSERT INTO goals(id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                     VALUES ('G1', 'R1', 'goal', 'active', '[]', 1, 1);
                 INSERT INTO lineages(id, repo_id, owns_paths, test_ids, created_at, updated_at)
                     VALUES ('L1', 'R1', '[]', '[]', 1, 1);
                 INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
                     VALUES ('C00001', 'G1', 'R1', 'L1', 'a', 'chore', '{}', 'ready', 1, 1);",
            )?;
            let mut retry = CardRetry {
                blocked_vendors: BTreeSet::from(["z".into(), "a".into()]),
                avoid: BTreeSet::from(["first".into()]),
                not_before: 12.5,
                judge_excluded: BTreeMap::from([("second".into(), 33.0)]),
            };
            save_card_retry(tx, "C00001", &retry, 1.0)?;
            assert_eq!(
                list_card_retries(tx, "R1")?,
                [("C00001".into(), retry.clone())]
            );
            assert!(list_card_retries(tx, "R2")?.is_empty());
            retry.avoid.clear();
            retry.not_before = 0.0;
            save_card_retry(tx, "C00001", &retry, 2.0)?;
            assert_eq!(get_card_retry(tx, "C00001")?, Some(retry));
            save_card_retry(tx, "C00001", &CardRetry::default(), 3.0)?;
            assert_eq!(get_card_retry(tx, "C00001")?, None);
            Ok(())
        })
    }

    #[test]
    fn union_keeps_the_first_place_of_each_item() {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(
            union(&s(&["a", "b"]), &s(&["b", "c", "a", "d"])),
            s(&["a", "b", "c", "d"])
        );
    }

    #[test]
    fn a_zero_creation_time_means_now() {
        assert!((or_now(Some(0.0), 5.0) - 5.0).abs() < f64::EPSILON);
        assert!((or_now(None, 5.0) - 5.0).abs() < f64::EPSILON);
        assert!((or_now(Some(2.0), 5.0) - 2.0).abs() < f64::EPSILON);
    }
}
