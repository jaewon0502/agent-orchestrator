//! Read-only proof bundle persistence, validation, and bounded text artifact loading
//! (`ux_query("proof")` and `ux_query("proof_text")`, DESIGN.md §25.6, §27.5, §27.10, U51).
//!
//! Artifacts are never executed when queried; files are read only as regular non-symlink paths
//! strictly inside `proof_root`, stripped of control characters, redacted for secrets, and
//! bounded to protect the human-socket wire limit.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use orch_contract::ids::{Kind, parse_id};
use orch_contract::{
    CommandSpec, DisplayText, MessageRef, MetricValue, Milestone, PlaybookKind, ProofArtifact,
    ProofBundle, ProofKind, ProofPath, TextOrigin,
};
use orch_store::{Connection, StoreError, v4};

use crate::clean::strip_controls;
use crate::diff::valid_relative_path;
use crate::redact::redact;

/// Maximum UTF-8 bytes allowed in `ProofArtifact::excerpt` (`orch-tui` `link::proof`).
pub const MAX_EXCERPT_BYTES: usize = 4096;
/// Maximum UTF-8 bytes read for full `proof_text` responses.
pub const MAX_PROOF_TEXT_BYTES: usize = 128 * 1024;

/// Target selector for `ux_query("proof", ...)` (matches `orch-tui` `link::proof::ProofTarget`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofSelector<'a> {
    Bundle(&'a str),
    Goal(&'a str, Option<Milestone>),
    Card(&'a str),
}

/// Outcome error when loading `proof_text` for one artifact.
#[derive(Debug)]
pub enum ProofTextError {
    /// Artifact ID is malformed or not a text-readable proof kind (e.g., screenshot/metric).
    NotText,
    /// Artifact does not exist or its backing file cannot be safely read.
    NotFound,
    /// SQLite database failure.
    Store(StoreError),
}

impl From<StoreError> for ProofTextError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

/// Whether `kind` is permitted for `ux_query("proof_text")` (`orch-tui` `link::proof`).
#[must_use]
pub const fn is_text_proof_kind(kind: ProofKind) -> bool {
    matches!(
        kind,
        ProofKind::StateChart
            | ProofKind::CliTranscript
            | ProofKind::HttpCheck
            | ProofKind::DomCheck
    )
}

/// Format an integer `proof_artifacts.id` as a canonical `artifact_id` (`pa-<id>`).
#[must_use]
pub fn format_artifact_id(row_id: i64) -> String {
    format!("pa-{row_id}")
}

/// Parse a canonical `artifact_id` (`pa-<positive i64>`, no leading zero) back into its SQLite row id.
#[must_use]
pub fn parse_artifact_id(artifact_id: &str) -> Option<i64> {
    let digits = artifact_id.strip_prefix("pa-")?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id: i64 = digits.parse().ok()?;
    (id > 0).then_some(id)
}

/// Validate that `id` is non-empty after trimming and contains no control characters
/// (`orch-tui` `link::proof::valid_id`).
#[must_use]
pub fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.chars().any(char::is_control)
}

/// Validate that a proof artifact `file` path stays strictly inside `proofs/<goal_id>/...`
/// relative to the state root (DESIGN.md §27.10, §32.1).
#[must_use]
pub fn valid_goal_proof_file(goal_id: &str, file: &str) -> bool {
    if !valid_relative_path(file) || parse_id(goal_id, Some(Kind::Goal)).is_err() {
        return false;
    }
    let Some(rest) = file.strip_prefix("proofs/") else {
        return false;
    };
    let Some(after_goal) = rest.strip_prefix(goal_id) else {
        return false;
    };
    after_goal
        .strip_prefix('/')
        .is_some_and(|leaf| !leaf.is_empty())
}

/// Validate that `bundle` satisfies every contract invariant enforced by `orch-tui`
/// (`link::proof::valid_bundle`) and that any artifact `file` is scoped to `proofs/<goal_id>/...`.
#[must_use]
pub fn valid_bundle(bundle: &ProofBundle) -> bool {
    let mut seen = HashSet::new();
    bundle.created_at.is_finite()
        && valid_id(&bundle.bundle_id)
        && parse_id(&bundle.goal_id, Some(Kind::Goal)).is_ok()
        && bundle
            .card_id
            .as_ref()
            .is_none_or(|id| parse_id(id, Some(Kind::Card)).is_ok())
        && valid_id(&bundle.sha)
        && bundle.artifacts.iter().all(|a| {
            valid_id(&a.artifact_id)
                && seen.insert(&a.artifact_id)
                && a.sha == bundle.sha
                && matches!(a.status.as_str(), "pass" | "fail" | "skipped")
                && a.file
                    .as_deref()
                    .is_none_or(|file| valid_goal_proof_file(&bundle.goal_id, file))
                && a.excerpt.as_ref().is_none_or(|excerpt| {
                    excerpt.origin == TextOrigin::Worker
                        && excerpt.tainted
                        && excerpt.text.len() <= MAX_EXCERPT_BYTES
                })
        })
}

/// Persist an immutable [`ProofBundle`] and its artifacts in schema 4 `proof_bundles` /
/// `proof_artifacts`, returning the generated `artifact_id`s in insertion order.
///
/// # Errors
/// Returns [`StoreError`] on schema < 4, invalid bundle invariants, or SQLite failure.
pub fn store_bundle(
    conn: &mut Connection,
    bundle: &ProofBundle,
) -> Result<Vec<String>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Err(StoreError::Invalid(
            "proof_bundles requires schema version 4",
        ));
    }
    if !valid_bundle(bundle) {
        return Err(StoreError::Invalid("invalid proof bundle"));
    }
    let mut artifacts = Vec::with_capacity(bundle.artifacts.len());
    for a in &bundle.artifacts {
        let title = serde_json::to_value(&a.title)
            .map_err(|_| StoreError::Invalid("invalid artifact title"))?;
        let how = serde_json::to_value(&a.how)
            .map_err(|_| StoreError::Invalid("invalid artifact how"))?;
        let command = a
            .command
            .as_ref()
            .map(|c| serde_json::to_value(c).map_err(|_| StoreError::Invalid("invalid command")))
            .transpose()?;
        let metric = a
            .metric
            .as_ref()
            .map(|m| serde_json::to_value(m).map_err(|_| StoreError::Invalid("invalid metric")))
            .transpose()?;
        artifacts.push(v4::NewProofArtifact {
            proof_id: a.proof_id.clone(),
            kind: a.kind.as_str().to_owned(),
            proof_path: a.path.map(|p| p.as_str().to_owned()),
            title,
            how,
            command,
            required: a.required,
            status: a.status.clone(),
            flaky: a.flaky,
            sha: a.sha.clone(),
            file: a.file.clone(),
            excerpt: a.excerpt.as_ref().map(|e| e.text.clone()),
            metric,
            created_at: bundle.created_at,
        });
    }
    let new_bundle = v4::NewProofBundle {
        id: bundle.bundle_id.clone(),
        goal_id: bundle.goal_id.clone(),
        card_id: bundle.card_id.clone(),
        milestone: bundle.milestone.as_str().to_owned(),
        sha: bundle.sha.clone(),
        playbook: bundle.playbook.as_str().to_owned(),
        unexercised: bundle.unexercised_transitions.clone(),
        created_at: bundle.created_at,
        artifacts,
    };
    let ids = orch_store::write(conn, |tx| v4::insert_proof_bundle(tx, &new_bundle))?;
    Ok(ids.into_iter().map(format_artifact_id).collect())
}

/// Load a validated [`ProofBundle`] matching `selector` from schema 4 `proof_bundles`.
///
/// For [`ProofSelector::Goal`], only goal-level bundles (`card_id IS NULL`) are eligible,
/// matching `orch-tui`'s `link::proof` invariant. Corrupted JSON rows are isolated as
/// `Ok(None)` instead of failing the query. Returns `Ok(None)` on schema 1–3 databases.
///
/// # Errors
/// Propagates SQLite database errors.
pub fn load_bundle(
    conn: &Connection,
    selector: ProofSelector<'_>,
) -> Result<Option<ProofBundle>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    let header_rows: Vec<RawBundleHeader> = match selector {
        ProofSelector::Bundle(bundle_id) => {
            if !valid_id(bundle_id) {
                return Ok(None);
            }
            let mut stmt = conn.prepare(
                "SELECT id, goal_id, card_id, milestone, sha, playbook, unexercised_json, created_at \
                 FROM proof_bundles WHERE id = ?1",
            )?;
            let mut out = Vec::new();
            for item in stmt.query_map([bundle_id], |row| {
                Ok(RawBundleHeader {
                    id: row.get(0)?,
                    goal_id: row.get(1)?,
                    card_id: row.get(2)?,
                    milestone: row.get(3)?,
                    sha: row.get(4)?,
                    playbook: row.get(5)?,
                    unexercised_json: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })? {
                out.push(item?);
            }
            out
        }
        ProofSelector::Goal(goal_id, Some(milestone)) => {
            if parse_id(goal_id, Some(Kind::Goal)).is_err() {
                return Ok(None);
            }
            let mut stmt = conn.prepare(
                "SELECT id, goal_id, card_id, milestone, sha, playbook, unexercised_json, created_at \
                 FROM proof_bundles \
                 WHERE goal_id = ?1 AND card_id IS NULL AND milestone = ?2 \
                 ORDER BY created_at DESC, rowid DESC",
            )?;
            let mut out = Vec::new();
            for item in stmt.query_map((goal_id, milestone.as_str()), |row| {
                Ok(RawBundleHeader {
                    id: row.get(0)?,
                    goal_id: row.get(1)?,
                    card_id: row.get(2)?,
                    milestone: row.get(3)?,
                    sha: row.get(4)?,
                    playbook: row.get(5)?,
                    unexercised_json: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })? {
                out.push(item?);
            }
            out
        }
        ProofSelector::Goal(goal_id, None) => {
            if parse_id(goal_id, Some(Kind::Goal)).is_err() {
                return Ok(None);
            }
            let mut stmt = conn.prepare(
                "SELECT id, goal_id, card_id, milestone, sha, playbook, unexercised_json, created_at \
                 FROM proof_bundles \
                 WHERE goal_id = ?1 AND card_id IS NULL \
                 ORDER BY created_at DESC, rowid DESC",
            )?;
            let mut out = Vec::new();
            for item in stmt.query_map([goal_id], |row| {
                Ok(RawBundleHeader {
                    id: row.get(0)?,
                    goal_id: row.get(1)?,
                    card_id: row.get(2)?,
                    milestone: row.get(3)?,
                    sha: row.get(4)?,
                    playbook: row.get(5)?,
                    unexercised_json: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })? {
                out.push(item?);
            }
            out
        }
        ProofSelector::Card(card_id) => {
            if parse_id(card_id, Some(Kind::Card)).is_err() {
                return Ok(None);
            }
            let mut stmt = conn.prepare(
                "SELECT id, goal_id, card_id, milestone, sha, playbook, unexercised_json, created_at \
                 FROM proof_bundles \
                 WHERE card_id = ?1 \
                 ORDER BY created_at DESC, rowid DESC",
            )?;
            let mut out = Vec::new();
            for item in stmt.query_map([card_id], |row| {
                Ok(RawBundleHeader {
                    id: row.get(0)?,
                    goal_id: row.get(1)?,
                    card_id: row.get(2)?,
                    milestone: row.get(3)?,
                    sha: row.get(4)?,
                    playbook: row.get(5)?,
                    unexercised_json: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })? {
                out.push(item?);
            }
            out
        }
    };

    for header in header_rows {
        let Some(bundle) = decode_bundle(conn, header)? else {
            continue;
        };
        if valid_bundle(&bundle) {
            return Ok(Some(bundle));
        }
    }
    Ok(None)
}

/// Load the full text of one text-readable proof artifact (`ux_query("proof_text")`).
///
/// `state_root` is the engine state directory; each artifact's `file` must use the contract
/// state-root-relative path `proofs/<goal_id>/...` (§27.10, §32.1) matching its bundle's
/// `goal_id`. Rejects non-text kinds (`Screenshot`, `Metric`, `LimitCheck`) with
/// [`ProofTextError::NotText`].
///
/// When `file` is present, reads only a regular non-symlink file inside `state_root` bounded to
/// [`MAX_PROOF_TEXT_BYTES`] (`TextOrigin::Engine` for `StateChart`, `TextOrigin::Worker`
/// otherwise). When `file` is `None` and the stored worker `excerpt` is returned instead,
/// `TextOrigin::Worker` (`tainted = true`) is always preserved even for `StateChart`.
///
/// # Errors
/// Returns [`ProofTextError`] on non-text kind, missing/unsafe file, or SQLite failure.
pub fn load_proof_text(
    conn: &Connection,
    state_root: &Path,
    artifact_id: &str,
) -> Result<DisplayText, ProofTextError> {
    let Some(row_id) = parse_artifact_id(artifact_id) else {
        return Err(ProofTextError::NotText);
    };
    if orch_store::user_version(conn)? < 4 {
        return Err(ProofTextError::NotFound);
    }
    let Some(row) = load_artifact_text_row(conn, row_id)? else {
        return Err(ProofTextError::NotFound);
    };

    let Some(kind) = parse_enum::<ProofKind>(&row.kind) else {
        return Err(ProofTextError::NotText);
    };
    if !is_text_proof_kind(kind) {
        return Err(ProofTextError::NotText);
    }

    if let Some(rel) = row.file {
        if !valid_goal_proof_file(&row.goal_id, &rel) {
            return Err(ProofTextError::NotFound);
        }
        let origin = if kind == ProofKind::StateChart {
            TextOrigin::Engine
        } else {
            TextOrigin::Worker
        };
        let Some((raw_bytes, was_truncated)) =
            read_safe_proof_file(state_root, &rel, MAX_PROOF_TEXT_BYTES)
        else {
            return Err(ProofTextError::NotFound);
        };
        let lossy = String::from_utf8_lossy(&raw_bytes);
        return Ok(bounded_display_text(
            &lossy,
            origin,
            MAX_PROOF_TEXT_BYTES,
            was_truncated,
        ));
    }
    let Some(text) = row.excerpt else {
        return Err(ProofTextError::NotFound);
    };
    // Stored excerpts are always worker-origin tainted text; never promote an excerpt to Engine.
    Ok(bounded_display_text(
        &text,
        TextOrigin::Worker,
        MAX_PROOF_TEXT_BYTES,
        false,
    ))
}

struct ArtifactTextRow {
    goal_id: String,
    kind: String,
    file: Option<String>,
    excerpt: Option<String>,
}

fn load_artifact_text_row(
    conn: &Connection,
    row_id: i64,
) -> Result<Option<ArtifactTextRow>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT b.goal_id, a.kind, a.file, a.excerpt \
         FROM proof_artifacts a \
         JOIN proof_bundles b ON b.id = a.bundle_id \
         WHERE a.id = ?1",
    )?;
    let mut rows = stmt.query([row_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(ArtifactTextRow {
        goal_id: row.get(0)?,
        kind: row.get(1)?,
        file: row.get(2)?,
        excerpt: row.get(3)?,
    }))
}

struct RawBundleHeader {
    id: String,
    goal_id: String,
    card_id: Option<String>,
    milestone: String,
    sha: String,
    playbook: String,
    unexercised_json: String,
    created_at: f64,
}

fn decode_bundle(
    conn: &Connection,
    header: RawBundleHeader,
) -> Result<Option<ProofBundle>, StoreError> {
    let Some(milestone) = parse_enum::<Milestone>(&header.milestone) else {
        return Ok(None);
    };
    let Some(playbook) = parse_enum::<PlaybookKind>(&header.playbook) else {
        return Ok(None);
    };
    let Ok(unexercised_transitions) = serde_json::from_str::<Vec<String>>(&header.unexercised_json)
    else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT id, proof_id, kind, proof_path, title_json, how_json, command_json, \
                required, status, flaky, sha, file, excerpt, metric_json \
         FROM proof_artifacts WHERE bundle_id = ?1 ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([&header.id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, i64>(9)?,
            row.get::<_, String>(10)?,
            row.get::<_, Option<String>>(11)?,
            row.get::<_, Option<String>>(12)?,
            row.get::<_, Option<String>>(13)?,
        ))
    })?;
    let mut artifacts = Vec::new();
    for item in rows {
        let (
            row_id,
            proof_id,
            kind_raw,
            path_raw,
            title_json,
            how_json,
            command_json,
            required,
            status,
            flaky,
            sha,
            file,
            excerpt_raw,
            metric_json,
        ) = item?;
        if row_id <= 0 {
            return Ok(None);
        }
        let Some(kind) = parse_enum::<ProofKind>(&kind_raw) else {
            return Ok(None);
        };
        let path = match path_raw {
            None => None,
            Some(raw) => match parse_enum::<ProofPath>(&raw) {
                Some(p) => Some(p),
                None => return Ok(None),
            },
        };
        let Ok(title) = serde_json::from_str::<MessageRef>(&title_json) else {
            return Ok(None);
        };
        let Ok(how) = serde_json::from_str::<MessageRef>(&how_json) else {
            return Ok(None);
        };
        let command = match command_json {
            None => None,
            Some(raw) => match serde_json::from_str::<CommandSpec>(&raw) {
                Ok(c) => Some(c),
                Err(_) => return Ok(None),
            },
        };
        let metric = match metric_json {
            None => None,
            Some(raw) => match serde_json::from_str::<MetricValue>(&raw) {
                Ok(m) => Some(m),
                Err(_) => return Ok(None),
            },
        };
        let excerpt = excerpt_raw
            .map(|text| bounded_display_text(&text, TextOrigin::Worker, MAX_EXCERPT_BYTES, false));
        artifacts.push(ProofArtifact {
            artifact_id: format_artifact_id(row_id),
            proof_id,
            kind,
            title,
            path,
            status,
            required: required != 0,
            flaky: flaky != 0,
            sha,
            how,
            command,
            file,
            excerpt,
            metric,
        });
    }
    Ok(Some(ProofBundle {
        bundle_id: header.id,
        goal_id: header.goal_id,
        milestone,
        card_id: header.card_id,
        sha: header.sha,
        playbook,
        artifacts,
        unexercised_transitions,
        created_at: header.created_at,
    }))
}

fn read_safe_proof_file(proof_root: &Path, rel: &str, max_bytes: usize) -> Option<(Vec<u8>, bool)> {
    if !valid_relative_path(rel) {
        return None;
    }
    let root_meta = fs::symlink_metadata(proof_root).ok()?;
    if !root_meta.is_dir() {
        return None;
    }
    // Walk every intermediate path component with `symlink_metadata` so no symlink segment can
    // escape `proof_root`.
    let mut cur = PathBuf::from(proof_root);
    let segments: Vec<&str> = rel.split('/').collect();
    for (idx, seg) in segments.iter().enumerate() {
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur).ok()?;
        let is_last = idx + 1 == segments.len();
        if is_last {
            if !meta.is_file() {
                return None;
            }
        } else if !meta.is_dir() {
            return None;
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(&cur).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let cap = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut buf = Vec::new();
    file.take(cap.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    Some((buf, truncated))
}

fn bounded_display_text(
    raw: &str,
    origin: TextOrigin,
    max_bytes: usize,
    already_truncated: bool,
) -> DisplayText {
    let cleaned = redact(&strip_controls(raw));
    let mut end = cleaned.len().min(max_bytes);
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = already_truncated || end < cleaned.len();
    let mut dt = DisplayText::new(&cleaned[..end], origin);
    dt.truncated = truncated;
    dt
}

fn parse_enum<T: serde::de::DeserializeOwned>(raw: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).ok()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use orch_contract::MessageKey;

    use super::*;

    fn plain_msg(key: MessageKey) -> MessageRef {
        MessageRef {
            key,
            args: BTreeMap::new(),
            text_args: BTreeMap::new(),
        }
    }

    fn seed_goal_and_card(conn: &mut Connection) {
        orch_store::write(conn, |tx| {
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
            orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], 100.0)?;
            let spec = serde_json::json!({});
            orch_store::work::insert_cards(
                tx,
                &[orch_store::work::NewCard {
                    id: "C00001",
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: "card-1",
                    kind: "build",
                    spec: &spec,
                    depends_on: &[],
                    state: "merged",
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

    fn sample_bundle(
        bundle_id: &str,
        card_id: Option<&str>,
        milestone: Milestone,
        created_at: f64,
    ) -> ProofBundle {
        ProofBundle {
            bundle_id: bundle_id.to_owned(),
            goal_id: "G1".to_owned(),
            milestone,
            card_id: card_id.map(str::to_owned),
            sha: "abcdef1234567890".to_owned(),
            playbook: PlaybookKind::Feature,
            artifacts: vec![
                ProofArtifact {
                    artifact_id: "pa-temp-1".to_owned(),
                    proof_id: Some("p-chart".to_owned()),
                    kind: ProofKind::StateChart,
                    title: plain_msg(MessageKey::ViewProof),
                    path: Some(ProofPath::Persistence),
                    status: "pass".to_owned(),
                    required: true,
                    flaky: false,
                    sha: "abcdef1234567890".to_owned(),
                    how: plain_msg(MessageKey::ViewProof),
                    command: None,
                    file: Some("proofs/G1/state_chart.txt".to_owned()),
                    excerpt: Some(DisplayText::new("S0 -> S1", TextOrigin::Worker)),
                    metric: None,
                },
                ProofArtifact {
                    artifact_id: "pa-temp-2".to_owned(),
                    proof_id: Some("p-shot".to_owned()),
                    kind: ProofKind::Screenshot,
                    title: plain_msg(MessageKey::ViewProof),
                    path: Some(ProofPath::Success),
                    status: "pass".to_owned(),
                    required: true,
                    flaky: false,
                    sha: "abcdef1234567890".to_owned(),
                    how: plain_msg(MessageKey::ViewProof),
                    command: None,
                    file: Some("proofs/G1/home.png".to_owned()),
                    excerpt: None,
                    metric: None,
                },
            ],
            unexercised_transitions: vec!["S1->S2".to_owned()],
            created_at,
        }
    }

    #[test]
    fn store_and_load_bundle_respects_goal_card_isolation_and_milestone_filters() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed_goal_and_card(&mut conn);

        let goal_m1 = sample_bundle("pb-goal-m1", None, Milestone::M1, 200.0);
        let card_c1 = sample_bundle("pb-card-c1", Some("C00001"), Milestone::M1, 300.0);
        let goal_m3 = sample_bundle("pb-goal-m3", None, Milestone::M3, 250.0);

        let ids_m1 = store_bundle(&mut conn, &goal_m1).unwrap();
        assert_eq!(ids_m1.len(), 2);
        store_bundle(&mut conn, &card_c1).unwrap();
        store_bundle(&mut conn, &goal_m3).unwrap();

        // Goal query ignores newer card-scoped bundle (pb-card-c1 @ 300.0) and returns pb-goal-m3.
        let latest_goal = load_bundle(&conn, ProofSelector::Goal("G1", None))
            .unwrap()
            .expect("goal bundle");
        assert_eq!(latest_goal.bundle_id, "pb-goal-m3");
        assert!(latest_goal.card_id.is_none());
        assert!(valid_bundle(&latest_goal));

        // Milestone filter returns M1 goal bundle, not M3 or card bundle.
        let m1_only = load_bundle(&conn, ProofSelector::Goal("G1", Some(Milestone::M1)))
            .unwrap()
            .expect("m1 goal bundle");
        assert_eq!(m1_only.bundle_id, "pb-goal-m1");

        // Card query returns pb-card-c1.
        let card_loaded = load_bundle(&conn, ProofSelector::Card("C00001"))
            .unwrap()
            .expect("card bundle");
        assert_eq!(card_loaded.bundle_id, "pb-card-c1");
        assert_eq!(card_loaded.card_id.as_deref(), Some("C00001"));

        // Direct bundle lookup.
        let by_id = load_bundle(&conn, ProofSelector::Bundle("pb-goal-m1"))
            .unwrap()
            .expect("bundle by id");
        assert_eq!(by_id.artifacts[0].artifact_id, ids_m1[0]);
    }

    #[test]
    fn load_proof_text_enforces_goal_scoped_contract_paths_taint_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let state_root = tmp.path().join("state");
        fs::create_dir_all(state_root.join("proofs/G1")).unwrap();
        fs::create_dir_all(state_root.join("proofs/G2")).unwrap();
        let token = format!("ghp_{}", "a1B2".repeat(9));
        fs::write(
            state_root.join("proofs/G1/state_chart.txt"),
            format!("\x1b[32mSTATE\x1b[0m: {token}\n"),
        )
        .unwrap();
        fs::write(state_root.join("proofs/G2/secret.txt"), "other goal data\n").unwrap();

        let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed_goal_and_card(&mut conn);

        let ids = store_bundle(
            &mut conn,
            &sample_bundle("pb-1", None, Milestone::M1, 200.0),
        )
        .unwrap();

        // Contract state-root-relative path (`proofs/G1/state_chart.txt`) loads with Engine
        // origin, stripped ANSI, and redacted secret.
        let chart = load_proof_text(&conn, &state_root, &ids[0]).unwrap();
        assert_eq!(chart.origin, TextOrigin::Engine);
        assert!(!chart.tainted);
        assert!(chart.text.contains("STATE:"));
        assert!(!chart.text.contains(&token));
        assert!(!chart.text.contains('\x1b'));

        // Screenshot is rejected as NotText.
        assert!(matches!(
            load_proof_text(&conn, &state_root, &ids[1]),
            Err(ProofTextError::NotText)
        ));

        // Cross-goal file path (`proofs/G2/...` inside a G1 bundle) is rejected both on store
        // and on load_proof_text if directly present in SQLite.
        let mut cross_goal = sample_bundle("pb-cross", None, Milestone::M1, 210.0);
        cross_goal.artifacts[0].file = Some("proofs/G2/secret.txt".to_owned());
        assert!(!valid_bundle(&cross_goal));
        assert!(store_bundle(&mut conn, &cross_goal).is_err());

        let mut injected_id = 0_i64;
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO proof_artifacts (bundle_id, kind, title_json, how_json, required, status, flaky, sha, file, created_at) \
                 VALUES ('pb-1', 'state_chart', '{}', '{}', 1, 'pass', 0, 'abcdef1234567890', 'proofs/G2/secret.txt', 220.0)",
                [],
            )?;
            injected_id = tx.last_insert_rowid();
            Ok(())
        })
        .unwrap();
        assert!(matches!(
            load_proof_text(&conn, &state_root, &format_artifact_id(injected_id)),
            Err(ProofTextError::NotFound)
        ));

        // StateChart with `file = None` and worker excerpt keeps `TextOrigin::Worker` (`tainted = true`).
        let mut excerpt_only = sample_bundle("pb-excerpt", None, Milestone::M2, 230.0);
        excerpt_only.artifacts.truncate(1);
        excerpt_only.artifacts[0].file = None;
        let excerpt_ids = store_bundle(&mut conn, &excerpt_only).unwrap();
        let fallback = load_proof_text(&conn, &state_root, &excerpt_ids[0]).unwrap();
        assert_eq!(fallback.origin, TextOrigin::Worker);
        assert!(fallback.tainted);
        assert_eq!(fallback.text, "S0 -> S1");

        // Replacing backing file with a symlink fails closed as NotFound.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = tmp.path().join("outside.txt");
            fs::write(&outside, "secret outside").unwrap();
            fs::remove_file(state_root.join("proofs/G1/state_chart.txt")).unwrap();
            symlink(&outside, state_root.join("proofs/G1/state_chart.txt")).unwrap();
            assert!(matches!(
                load_proof_text(&conn, &state_root, &ids[0]),
                Err(ProofTextError::NotFound)
            ));
        }
    }

    #[test]
    fn load_bundle_isolates_corrupted_rows_and_degrades_on_schema_3() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(tmp.path().join("v3.db")).unwrap();
        orch_store::migrate_to(&mut conn, 3).unwrap();
        assert!(
            load_bundle(&conn, ProofSelector::Goal("G1", None))
                .unwrap()
                .is_none()
        );

        orch_store::migrate(&mut conn).unwrap();
        seed_goal_and_card(&mut conn);
        store_bundle(
            &mut conn,
            &sample_bundle("pb-good", None, Milestone::M1, 200.0),
        )
        .unwrap();
        // Insert a newer corrupted bundle header (`unexercised_json = '{'`); load_bundle must skip it.
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO proof_bundles (id, goal_id, card_id, milestone, sha, playbook, unexercised_json, created_at) \
                 VALUES ('pb-bad', 'G1', NULL, 'M1', 'abcdef1234567890', 'feature', '{', 300.0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let loaded = load_bundle(&conn, ProofSelector::Goal("G1", None))
            .unwrap()
            .expect("falls back to valid older bundle");
        assert_eq!(loaded.bundle_id, "pb-good");
    }
}
