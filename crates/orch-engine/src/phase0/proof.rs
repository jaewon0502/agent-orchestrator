//! Read-only proof bundle persistence, validation, and bounded text artifact loading
//! (`ux_query("proof")` and `ux_query("proof_text")`, DESIGN.md §25.6, §27.5, §27.10, U51).
//!
//! Artifacts are never executed when queried; files are read only as regular non-symlink paths
//! strictly inside `proof_root`, stripped of control characters, redacted for secrets, and
//! bounded to protect the human-socket wire limit.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write as _};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use orch_contract::ids::{Kind, parse_id};
use orch_contract::{
    CommandSpec, DisplayText, EnvVar, MessageKey, MessageRef, MetricValue, Milestone, MockBoundary,
    PlaybookKind, ProofArtifact, ProofBundle, ProofKind, ProofPath, ProofStep, Scalar, TextOrigin,
};
use orch_store::{Connection, StoreError, v4};

use crate::clean::{clean_text, strip_controls};
use crate::diff::valid_relative_path;
use crate::loopback::Stubs;
use crate::manager::envcache::{Cache, Project};
use crate::manager::local::child_exited;
use crate::redact::redact;
use crate::state::StatePaths;

mod http;
pub(crate) mod metric;

/// Maximum UTF-8 bytes allowed in `ProofArtifact::excerpt` (`orch-tui` `link::proof`).
pub const MAX_EXCERPT_BYTES: usize = 4096;
/// Maximum UTF-8 bytes read for full `proof_text` responses.
pub const MAX_PROOF_TEXT_BYTES: usize = 128 * 1024;
/// Number of times each CLI proof step is run to verify determinism (`proof.how.rerun`, U51).
pub const CLI_PROOF_RERUNS: i64 = 2;
/// Maximum bytes captured per stream (`stdout` / `stderr`) from one CLI proof execution.
pub const MAX_CLI_CAPTURE_BYTES: usize = 64 * 1024;
/// Maximum timeout honored for a single CLI proof command.
pub const MAX_CLI_TIMEOUT_S: u64 = 300;

/// The most requests one HTTP step makes (§27.8 `SmokeHttpCheck`).
pub(crate) const PROBES_MAX: usize = 10;

/// The port a person's own run of a server listens on. A proof uses a free one.
const PORT_TO_TRY: u16 = 8000;

/// The command of `step` for a person, who has no port to choose.
pub(crate) fn to_try(step: &ProofStep) -> Option<CommandSpec> {
    let mut run = step.command.clone()?;
    if step.kind == ProofKind::HttpCheck {
        run.env.push(EnvVar {
            name: "PORT".to_owned(),
            value: PORT_TO_TRY.to_string(),
        });
    }
    Some(run)
}

/// Where the server of an HTTP step answers when [`to_try`] is run.
pub(crate) fn address_to_try(step: &ProofStep) -> String {
    let route = step.route.as_deref().unwrap_or("/");
    format!("http://127.0.0.1:{PORT_TO_TRY}{route}")
}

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

/// The absolute path of a picture proof for `proof_open` (§27.5): a regular `png` or `jpg`
/// file reached without a symlink under `<state_root>/proofs/<goal_id>/`. Text proofs go
/// through [`load_proof_text`], and nothing an OS viewer could run is ever named.
///
/// # Errors
/// [`ProofTextError::NotText`] when the artifact is no such picture (or the id is malformed),
/// [`ProofTextError::NotFound`] when it or its file is missing, or a SQLite failure.
pub fn proof_picture(
    conn: &Connection,
    state_root: &Path,
    artifact_id: &str,
) -> Result<PathBuf, ProofTextError> {
    let Some(row_id) = parse_artifact_id(artifact_id) else {
        return Err(ProofTextError::NotText);
    };
    if orch_store::user_version(conn)? < 4 {
        return Err(ProofTextError::NotFound);
    }
    let Some(row) = load_artifact_text_row(conn, row_id)? else {
        return Err(ProofTextError::NotFound);
    };
    let picture = |file: &str| {
        Path::new(file)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| ["png", "jpg", "jpeg"].contains(&e.to_ascii_lowercase().as_str()))
    };
    let file = row.file.ok_or(ProofTextError::NotFound)?;
    if parse_enum::<ProofKind>(&row.kind) != Some(ProofKind::Screenshot) || !picture(&file) {
        return Err(ProofTextError::NotText);
    }
    if !valid_goal_proof_file(&row.goal_id, &file)
        || read_safe_proof_file(state_root, &file, 0).is_none()
    {
        return Err(ProofTextError::NotFound);
    }
    Ok(state_root.join(file))
}

/// Outcome of running a batch of CLI proof steps (`ProofKind::CliTranscript`) and storing
/// their [`ProofBundle`] in schema 4 `proof_bundles` / `proof_artifacts`.
#[derive(Clone, Debug, PartialEq)]
pub struct CliProofRunOutcome {
    pub bundle: ProofBundle,
    pub passed: bool,
}

/// Inputs for running CLI proof steps against a checked-out commit tree (`work_dir`).
#[derive(Clone, Copy, Debug)]
pub struct CliProofRunRequest<'a> {
    pub bundle_id: &'a str,
    pub goal_id: &'a str,
    pub card_id: Option<&'a str>,
    pub milestone: Milestone,
    pub sha: &'a str,
    pub playbook: PlaybookKind,
    pub state_root: &'a Path,
    pub work_dir: &'a Path,
    pub steps: &'a [ProofStep],
    /// The ids of the `steps` that only leave what a later one needs: they run in their place,
    /// and what they show is not asked.
    pub setup: &'a [String],
    /// The services the product does not call here (§24.2).
    pub mocks: &'a [MockBoundary],
    /// The scores of the metric steps.
    pub scores: &'a [metric::Score],
    pub now: f64,
}

impl CliProofRunRequest<'_> {
    /// Whether the bundle says what `step` showed.
    fn asks(&self, step: &ProofStep) -> bool {
        !self.setup.contains(&step.proof_id)
    }

    fn scored(&self, step: &ProofStep) -> bool {
        self.scores.iter().any(|of| of.proof_id == step.proof_id)
    }

    /// How many of the steps run here for what they show.
    pub(crate) fn total(&self) -> usize {
        let runs = |s: &&ProofStep| {
            self.asks(s) && (drives(s.kind) || (s.kind == ProofKind::Metric && self.scored(s)))
        };
        self.steps.iter().filter(runs).count()
    }
}

/// Errors raised when running CLI proofs and saving their bundle.
#[derive(Debug)]
pub enum CliProofError {
    Invalid(&'static str),
    Io(std::io::Error),
    Store(StoreError),
}

impl From<std::io::Error> for CliProofError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for CliProofError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

/// Execute all `ProofKind::CliTranscript` steps twice for determinism (`runs = 2`, U51), write
/// sanitized & redacted transcripts under `<state_root>/proofs/<goal_id>/`, persist the resulting
/// [`ProofBundle`] to schema 4 SQLite, and return the stored bundle with its gate pass status.
///
/// # Errors
/// Returns [`CliProofError`] on invalid inputs, schema < 4, I/O error, or SQLite error.
pub fn run_cli_proofs(
    conn: &mut Connection,
    req: &CliProofRunRequest<'_>,
) -> Result<CliProofRunOutcome, CliProofError> {
    if orch_store::user_version(conn)? < 4 {
        return Err(CliProofError::Invalid(
            "proof bundles require schema version 4",
        ));
    }

    if !req.steps.iter().any(|s| s.kind == ProofKind::CliTranscript) {
        return Err(CliProofError::Invalid("no cli_transcript steps to run"));
    }
    let mut bundle = execute_cli_proofs(req, &|| false, &|_, _| {})?;
    let issued_ids = store_bundle(conn, &bundle)?;
    for (artifact, id) in bundle.artifacts.iter_mut().zip(issued_ids) {
        artifact.artifact_id = id;
    }
    let passed = bundle_gate_passed(&bundle);
    Ok(CliProofRunOutcome { bundle, passed })
}

/// The part of [`run_cli_proofs`] that needs no database, for a thread of its own: run the
/// steps and write their transcripts. The artifacts have no stored id yet. A step this engine
/// cannot run is in the bundle as not run, which is no pass (§27.8 rule 15). Once `stopped`
/// says so the commands end, and the bundle says nothing. `told` hears how many of the steps that
/// run here are done, and of how many.
///
/// # Errors
/// Returns [`CliProofError`] on invalid inputs or an I/O error.
pub(crate) fn execute_cli_proofs(
    req: &CliProofRunRequest<'_>,
    stopped: &dyn Fn() -> bool,
    told: &dyn Fn(usize, usize),
) -> Result<ProofBundle, CliProofError> {
    if !valid_id(req.bundle_id)
        || parse_id(req.goal_id, Some(Kind::Goal)).is_err()
        || req
            .card_id
            .is_some_and(|c| parse_id(c, Some(Kind::Card)).is_err())
        || req.sha.trim().is_empty()
        || !req.now.is_finite()
    {
        return Err(CliProofError::Invalid("invalid CLI proof run metadata"));
    }
    if req.steps.is_empty() {
        return Err(CliProofError::Invalid("no proof steps to run"));
    }

    for step in req.steps {
        if !valid_id(&step.proof_id) {
            return Err(CliProofError::Invalid("invalid proof_id"));
        }
        if drives(step.kind) && step.command.is_none() {
            return Err(CliProofError::Invalid("proof step missing command"));
        }
    }
    let total = req.total();
    let done = Cell::new(0);
    let proved = || {
        done.set(done.get() + 1);
        told(done.get(), total);
    };
    told(0, total);
    let first = run_round(req, stopped, &|| {})?;
    // A step is proved by both of its runs.
    let second = run_round(req, stopped, &proved)?;

    let mut artifacts = Vec::with_capacity(req.steps.len());
    let mut used_filenames = HashSet::new();
    let run_nonce = next_proof_run_nonce();
    for (idx, step) in req.steps.iter().enumerate().filter(|(_, s)| req.asks(s)) {
        let safe_name = unique_proof_filename(
            req.bundle_id,
            run_nonce,
            &step.proof_id,
            idx,
            &mut used_filenames,
        );
        if step.kind == ProofKind::Metric {
            artifacts.extend(metric::prove(req, step, idx, &safe_name, stopped)?);
            if req.scored(step) {
                proved();
            }
            continue;
        }
        let Some(cmd) = driven_command(step) else {
            artifacts.push(not_run(req, step, idx));
            continue;
        };
        let (run1, run2) = (&first[idx], &second[idx]);
        let flaky = run1.passed != run2.passed;
        let passed = run1.passed && run2.passed;
        let last = if !run2.passed { run2 } else { run1 };
        let status = if passed { "pass" } else { "fail" }.to_owned();

        let rel_file = format!("proofs/{}/{safe_name}.txt", req.goal_id);
        let cleaned_transcript = format_cleaned_transcript(last);
        write_safe_proof_file(req.state_root, req.goal_id, &safe_name, &cleaned_transcript)?;

        let excerpt_text = build_excerpt(&cleaned_transcript);
        let display = if cmd.display.trim().is_empty() {
            crate::pasted::join(&cmd.argv)
        } else {
            cmd.display.clone()
        };

        let mut how_args = BTreeMap::new();
        how_args.insert("runs".to_owned(), Scalar::Int(CLI_PROOF_RERUNS));
        how_args.insert("sha".to_owned(), Scalar::Str(req.sha.to_owned()));

        artifacts.push(ProofArtifact {
            artifact_id: format!("pa-tmp-{}", idx + 1),
            proof_id: Some(step.proof_id.clone()),
            kind: step.kind,
            title: title(last, &display),
            path: Some(step.path),
            status,
            required: step.required,
            flaky,
            sha: req.sha.to_owned(),
            how: MessageRef {
                key: MessageKey::ProofHowRerun,
                args: how_args,
                text_args: BTreeMap::new(),
            },
            // The line a person pastes: with the environment and the input it was proved with.
            command: Some(CommandSpec {
                display: crate::pasted::line(cmd, step.stdin.as_deref()),
                ..cmd.clone()
            }),
            file: Some(rel_file),
            excerpt: Some(bounded_display_text(
                &excerpt_text,
                TextOrigin::Worker,
                MAX_EXCERPT_BYTES,
                false,
            )),
            metric: None,
        });
    }

    Ok(bundle(req, artifacts))
}

fn title(run: &CliExecution, display: &str) -> MessageRef {
    let shown = |text: &str| bounded_display_text(text, TextOrigin::Model, 240, false);
    let mut args = BTreeMap::new();
    let mut text_args = BTreeMap::from([("step".to_owned(), shown(display))]);
    let key = match &run.http {
        None => {
            args.insert("exit".to_owned(), Scalar::Int(run.exit_code));
            MessageKey::ProofTitleCliTranscript
        }
        Some(asked) => {
            args.insert("method".to_owned(), Scalar::Str(asked.method.clone()));
            text_args.insert("route".to_owned(), shown(&asked.route));
            match asked.status {
                Some(status) => {
                    args.insert("status".to_owned(), Scalar::Int(status));
                    MessageKey::ProofTitleHttpCheck
                }
                None => MessageKey::ProofTitleHttpNoResponse,
            }
        }
    };
    MessageRef {
        key,
        args,
        text_args,
    }
}

/// The kinds this engine can run.
const fn drives(kind: ProofKind) -> bool {
    matches!(kind, ProofKind::CliTranscript | ProofKind::HttpCheck)
}

fn driven_command(step: &ProofStep) -> Option<&CommandSpec> {
    step.command.as_ref().filter(|_| drives(step.kind))
}

/// Run every CLI step once, in order, in a fresh copy of the tree with a HOME and TMPDIR of
/// its own: a later step sees what an earlier one left, but no round sees another's files, so
/// two rounds that differ mean the product does. A step that is not run has an empty result;
/// each other one that the bundle asks about calls `ran`.
fn run_round(
    req: &CliProofRunRequest<'_>,
    stopped: &dyn Fn() -> bool,
    ran: &dyn Fn(),
) -> Result<Vec<CliExecution>, CliProofError> {
    let scratch = tempfile::Builder::new()
        .prefix("orch-proof-run-")
        .tempdir()?;
    let stubs = Stubs::start(req.mocks, req.work_dir)?;
    let round = Round::new(req.state_root, req.work_dir, scratch.path(), &stubs)?;
    Ok(req
        .steps
        .iter()
        .map(|step| {
            let Some(cmd) = driven_command(step) else {
                return CliExecution::default();
            };
            let result = if step.kind == ProofKind::HttpCheck {
                http::run(&round, step, cmd, stopped)
            } else {
                run_one_cli_step(
                    &round,
                    cmd,
                    step.stdin.as_deref(),
                    &step.expect,
                    MAX_CLI_TIMEOUT_S,
                    stopped,
                )
            };
            if req.asks(step) {
                ran();
            }
            result
        })
        .collect())
}

/// Whether `cmd` prints every line of `observed` again in the tree in `work_dir`, however it
/// ends, on each of two runs as those of a proof (§27.14 `Counterexample`).
///
/// # Errors
/// An I/O error while the tree is copied.
pub(crate) fn reproduces(
    (state_root, work_dir): (&Path, &Path),
    cmd: &CommandSpec,
    observed: &str,
    mocks: &[MockBoundary],
    stopped: &dyn Fn() -> bool,
) -> std::io::Result<bool> {
    let expect = orch_contract::ProofExpect {
        http: Vec::new(),
        dom: Vec::new(),
        exit_code: None,
        stdout_contains: Vec::new(),
        metric_check: None,
        limits: None,
    };
    let mut wanted = observed.lines().map(str::trim).filter(|l| !l.is_empty());
    for _ in 0..CLI_PROOF_RERUNS {
        let scratch = tempfile::Builder::new()
            .prefix("orch-proof-run-")
            .tempdir()?;
        let stubs = Stubs::start(mocks, work_dir)?;
        let round = Round::new(state_root, work_dir, scratch.path(), &stubs)?;
        let run = run_one_cli_step(&round, cmd, None, &expect, MAX_CLI_TIMEOUT_S, stopped);
        let printed = clean_text(&redact(&format!("{}\n{}", run.stdout, run.stderr)));
        if run.timed_out || !wanted.clone().all(|line| printed.contains(line)) {
            return Ok(false);
        }
    }
    Ok(wanted.next().is_some())
}

/// Copy the folder `from` to the new folder `to`: files with their modes, links as links.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (kind, source, dest) = (entry.file_type()?, entry.path(), to.join(entry.file_name()));
        if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&source)?, &dest)?;
        } else if kind.is_dir() {
            copy_tree(&source, &dest)?;
        } else if kind.is_file() {
            fs::copy(&source, &dest)?;
        }
    }
    Ok(())
}

/// The bundle of a run that could not be started: every step is in it as not run.
pub(crate) fn none_ran(req: &CliProofRunRequest<'_>) -> ProofBundle {
    let steps = req.steps.iter().enumerate();
    let artifacts = steps.map(|(idx, step)| not_run(req, step, idx)).collect();
    bundle(req, artifacts)
}

fn bundle(req: &CliProofRunRequest<'_>, artifacts: Vec<ProofArtifact>) -> ProofBundle {
    ProofBundle {
        bundle_id: req.bundle_id.to_owned(),
        goal_id: req.goal_id.to_owned(),
        milestone: req.milestone,
        card_id: req.card_id.map(str::to_owned),
        sha: req.sha.to_owned(),
        playbook: req.playbook,
        artifacts,
        unexercised_transitions: Vec::new(),
        created_at: req.now,
    }
}

fn not_run(req: &CliProofRunRequest<'_>, step: &ProofStep, idx: usize) -> ProofArtifact {
    let message = |key, args, text_args| MessageRef {
        key,
        args,
        text_args,
    };
    let name = bounded_display_text(&step.proof_id, TextOrigin::Model, 240, false);
    ProofArtifact {
        artifact_id: format!("pa-tmp-{}", idx + 1),
        proof_id: Some(step.proof_id.clone()),
        kind: step.kind,
        title: message(
            MessageKey::ProofTitleNotRun,
            BTreeMap::new(),
            BTreeMap::from([("step".to_owned(), name)]),
        ),
        path: Some(step.path),
        status: "skipped".to_owned(),
        required: step.required,
        flaky: false,
        sha: req.sha.to_owned(),
        how: message(
            MessageKey::ProofHowRerun,
            BTreeMap::from([
                ("runs".to_owned(), Scalar::Int(0)),
                ("sha".to_owned(), Scalar::Str(req.sha.to_owned())),
            ]),
            BTreeMap::new(),
        ),
        command: None,
        file: None,
        excerpt: None,
        metric: None,
    }
}

/// Whether `bundle` passes its proof gate: at least one artifact exists and every required
/// artifact passed without flakiness.
#[must_use]
pub fn bundle_gate_passed(bundle: &ProofBundle) -> bool {
    !bundle.artifacts.is_empty() && !bundle.artifacts.iter().any(missed)
}

/// Whether any proof of `bundle` was run at all.
pub(crate) fn any_ran(bundle: &ProofBundle) -> bool {
    bundle.artifacts.iter().any(|a| a.status != "skipped")
}

/// Whether `artifact` keeps its bundle from passing.
pub(crate) fn missed(artifact: &ProofArtifact) -> bool {
    artifact.required && (artifact.status != "pass" || artifact.flaky)
}

/// Whether `goal_id` has a passing M1 proof bundle ready for Screen 4/M1 preview (PORTING.md 2-alpha).
///
/// # Errors
/// Propagates SQLite database errors.
pub fn m1_preview_ready(conn: &Connection, goal_id: &str) -> Result<bool, StoreError> {
    let Some(bundle) = load_bundle(conn, ProofSelector::Goal(goal_id, Some(Milestone::M1)))? else {
        return Ok(false);
    };
    Ok(bundle_gate_passed(&bundle))
}

#[derive(Debug, Default)]
struct CliExecution {
    exit_code: i64,
    stdout: String,
    stderr: String,
    timed_out: bool,
    passed: bool,
    /// The request an HTTP step is shown by.
    http: Option<http::Asked>,
}

/// The folders one round of the steps runs in.
struct Round {
    tree: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    /// The packages the checks of this tree installed.
    project: Project,
}

impl Round {
    /// A copy of the tree in `work_dir` in the empty folder `scratch`.
    fn new(
        state_root: &Path,
        work_dir: &Path,
        scratch: &Path,
        stubs: &Stubs,
    ) -> std::io::Result<Self> {
        let round = Self {
            tree: scratch.join("tree"),
            home: scratch.join("home"),
            tmp: scratch.join("tmp"),
            project: Cache::of(&StatePaths::new(state_root))
                .project(work_dir)
                .with_stubs(stubs),
        };
        copy_tree(work_dir, &round.tree)?;
        round.project.attach(&round.tree)?;
        fs::create_dir(&round.home)?;
        fs::create_dir(&round.tmp)?;
        Ok(round)
    }
}

/// A command of the design, ready to start in the tree of the round. It leads a process group
/// of its own, which [`end`] ends.
fn command(round: &Round, cmd: &CommandSpec) -> Result<Command, String> {
    let Some(program) = cmd.argv.first().filter(|p| !p.trim().is_empty()) else {
        return Err("empty command argv".to_owned());
    };
    if cmd.argv.iter().any(|a| a.contains('\0')) {
        return Err("invalid NUL in command argv".to_owned());
    }
    let Some(cwd) = resolve_proof_cwd(&round.tree, &cmd.cwd) else {
        return Err("invalid proof cwd".to_owned());
    };
    let path_env = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    let mut proc = Command::new(round.project.program(program));
    proc.args(&cmd.argv[1..])
        .current_dir(&cwd)
        .process_group(0)
        .env_clear()
        .env("HOME", &round.home)
        .env("TMPDIR", &round.tmp)
        .env("LC_ALL", "C")
        .envs(crate::stacks::toolchain_env())
        .envs(round.project.vars(&path_env));
    for env_var in &cmd.env {
        if !env_var.name.is_empty()
            && !env_var.name.contains('=')
            && !env_var.name.contains('\0')
            && !env_var.value.contains('\0')
        {
            proc.env(&env_var.name, &env_var.value);
        }
    }
    Ok(proc)
}

/// End a command and all it started: `go run` and `npm start` are not the product themselves.
/// Watch the command with [`child_exited`], which does not reap it: once it is reaped its id can
/// be the group of another process, which this would end, so then nothing is signalled.
fn end(child: &mut Child) {
    let ours = child_exited(child.id());
    debug_assert!(ours.is_ok(), "reaped before its group was ended: {ours:?}");
    if ours.is_ok()
        && let Ok(group) = libc::pid_t::try_from(child.id())
    {
        // SAFETY: the child was started with process_group(0) and is not reaped yet, so the id
        // is not another group's.
        unsafe {
            libc::killpg(group, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// `longest` is the most seconds the command may ask for.
fn run_one_cli_step(
    round: &Round,
    cmd: &CommandSpec,
    stdin_text: Option<&str>,
    expect: &orch_contract::ProofExpect,
    longest: u64,
    stopped: &dyn Fn() -> bool,
) -> CliExecution {
    let mut proc = match command(round, cmd) {
        Ok(proc) => proc,
        Err(why) => {
            return CliExecution {
                exit_code: -1,
                stderr: why,
                ..CliExecution::default()
            };
        }
    };
    proc.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });

    let mut child = match proc.spawn() {
        Ok(c) => c,
        Err(err) => {
            return CliExecution {
                exit_code: -1,
                stderr: format!("spawn failed: {err}"),
                ..CliExecution::default()
            };
        }
    };

    let timeout = Duration::from_secs(cmd.timeout_s.clamp(1, longest));
    let deadline = Instant::now() + timeout;

    if let Some(input) = stdin_text.map(str::to_owned)
        && let Some(mut stdin_pipe) = child.stdin.take()
    {
        thread::spawn(move || {
            let _ = stdin_pipe.write_all(input.as_bytes());
        });
    } else {
        drop(child.stdin.take());
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let (out_done_tx, out_done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (err_done_tx, err_done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    {
        let buf = Arc::clone(&stdout_buf);
        thread::spawn(move || {
            read_bounded_stream_into(stdout_pipe, MAX_CLI_CAPTURE_BYTES, &buf);
            let _ = out_done_tx.send(());
        });
    }
    {
        let buf = Arc::clone(&stderr_buf);
        thread::spawn(move || {
            read_bounded_stream_into(stderr_pipe, MAX_CLI_CAPTURE_BYTES, &buf);
            let _ = err_done_tx.send(());
        });
    }

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline || stopped() {
                    timed_out = true;
                    end(&mut child);
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };

    let grace_deadline = (Instant::now() + Duration::from_millis(200)).min(deadline);
    let _ = out_done_rx.recv_timeout(grace_deadline.saturating_duration_since(Instant::now()));
    let _ = err_done_rx.recv_timeout(grace_deadline.saturating_duration_since(Instant::now()));
    let stdout_bytes = stdout_buf.lock().map(|g| g.clone()).unwrap_or_default();
    let stderr_bytes = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    let exit_code = if timed_out {
        124
    } else {
        status.and_then(|s| s.code()).map_or(-1, i64::from)
    };
    let expected_exit = expect.exit_code.unwrap_or(0);
    let passed = !timed_out
        && exit_code == expected_exit
        && expect
            .stdout_contains
            .iter()
            .all(|needle| stdout.contains(needle.as_str()));
    CliExecution {
        exit_code,
        stdout,
        stderr,
        timed_out,
        passed,
        http: None,
    }
}

fn read_bounded_stream_into(pipe: Option<impl Read>, limit: usize, out: &Mutex<Vec<u8>>) {
    let Some(mut pipe) = pipe else {
        return;
    };
    let mut buf = [0u8; 4096];
    while let Ok(n) = pipe.read(&mut buf) {
        if n == 0 {
            break;
        }
        if let Ok(mut guard) = out.lock() {
            let room = limit.saturating_sub(guard.len());
            if room > 0 {
                guard.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
}

fn resolve_proof_cwd(work_dir: &Path, rel_cwd: &str) -> Option<PathBuf> {
    let trimmed = rel_cwd.trim();
    if trimmed.is_empty() || trimmed == "." {
        return work_dir.is_dir().then(|| work_dir.to_path_buf());
    }
    if !valid_relative_path(trimmed) {
        return None;
    }
    let joined = work_dir.join(trimmed);
    let canon_root = fs::canonicalize(work_dir).ok()?;
    let canon_joined = fs::canonicalize(&joined).ok()?;
    (canon_joined.starts_with(&canon_root) && canon_joined.is_dir()).then_some(canon_joined)
}

fn next_proof_run_nonce() -> u64 {
    use std::sync::atomic::AtomicU64;
    static RUN_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    nanos ^ seq.rotate_left(17)
}

fn sanitize_stem(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn unique_proof_filename(
    bundle_id: &str,
    run_nonce: u64,
    proof_id: &str,
    idx: usize,
    used: &mut HashSet<String>,
) -> String {
    let bundle_part = sanitize_stem(bundle_id);
    let proof_part = sanitize_stem(proof_id);
    let proof_part = if proof_part.is_empty() {
        format!("proof-{}", idx + 1)
    } else {
        proof_part
    };
    let base = format!("{bundle_part}-{run_nonce:016x}-{}-{proof_part}", idx + 1);
    if used.insert(base.clone()) {
        return base;
    }
    for n in 2..=10_000usize {
        let candidate = format!("{base}-{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    format!("{base}-{}", idx + 1)
}

fn format_cleaned_transcript(exec: &CliExecution) -> String {
    let mut body = String::new();
    let clean_out = redact(&strip_controls(&exec.stdout));
    let clean_err = redact(&strip_controls(&exec.stderr));
    if !clean_out.is_empty() {
        body.push_str(&clean_out);
        if !body.ends_with('\n') {
            body.push('\n');
        }
    }
    if !clean_err.is_empty() {
        body.push_str("[stderr]\n");
        body.push_str(&clean_err);
        if !body.ends_with('\n') {
            body.push('\n');
        }
    }
    if exec.timed_out {
        body.push_str("[timeout]\n");
    }
    if exec.http.is_none() {
        body.push_str(&format!("[exit {}]\n", exec.exit_code));
    }
    body
}

/// The first lines of a transcript and its last ones, which say why a command failed and how it
/// ended.
fn build_excerpt(transcript: &str) -> String {
    let lines: Vec<&str> = transcript.lines().collect();
    if lines.len() <= 8 {
        return transcript.trim_end_matches('\n').to_owned();
    }
    let (head, tail) = (&lines[..3], &lines[lines.len() - 4..]);
    format!("{}\n...\n{}", head.join("\n"), tail.join("\n"))
}

fn write_safe_proof_file(
    state_root: &Path,
    goal_id: &str,
    filename_stem: &str,
    contents: &str,
) -> Result<(), CliProofError> {
    let proofs_root = state_root.join("proofs");
    let goal_dir = proofs_root.join(goal_id);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        if !proofs_root.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&proofs_root)?;
        }
        if !goal_dir.exists() {
            fs::DirBuilder::new().mode(0o700).create(&goal_dir)?;
        }
        if fs::symlink_metadata(&proofs_root)?.file_type().is_symlink()
            || fs::symlink_metadata(&goal_dir)?.file_type().is_symlink()
        {
            return Err(CliProofError::Invalid(
                "proof directory must not be a symlink",
            ));
        }
        let target = goal_dir.join(format!("{filename_stem}.txt"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&target)?;
        file.write_all(contents.as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(&goal_dir)?;
        let target = goal_dir.join(format!("{filename_stem}.txt"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        file.write_all(contents.as_bytes())?;
    }
    Ok(())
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
    #[test]
    fn an_excerpt_keeps_the_last_lines_that_say_why_a_command_failed() {
        let said: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        let text = super::build_excerpt(&format!("{said}[stderr]\nboom: no such file\n[exit 1]\n"));
        assert!(text.starts_with("line 1\nline 2\nline 3\n...\n"), "{text}");
        assert!(
            text.ends_with("[stderr]\nboom: no such file\n[exit 1]"),
            "{text}"
        );
        assert_eq!(super::build_excerpt("one\n[exit 0]\n"), "one\n[exit 0]");
    }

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

    #[test]
    fn run_cli_proofs_executes_twice_writes_redacted_transcripts_and_gates_m1_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let state_root = tmp.path().join("state");
        let work_dir = tmp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let mut conn = orch_store::open(tmp.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed_goal_and_card(&mut conn);
        assert!(!m1_preview_ready(&conn, "G1").unwrap());

        let secret = format!("sk-ant-api03-{}", "A1b2C3d4".repeat(4));
        let steps = vec![
            ProofStep {
                proof_id: "greet_ok".into(),
                kind: ProofKind::CliTranscript,
                path: ProofPath::Success,
                area: None,
                command: Some(CommandSpec {
                    argv: vec![
                        "sh".into(),
                        "-c".into(),
                        format!("printf 'hello demo token={secret}\\n'"),
                    ],
                    cwd: ".".into(),
                    env: Vec::new(),
                    timeout_s: 10,
                    display: "demo greet".into(),
                }),
                route: None,
                ui: Vec::new(),
                stdin: None,
                transitions: Vec::new(),
                expect: orch_contract::ProofExpect {
                    http: Vec::new(),
                    dom: Vec::new(),
                    exit_code: Some(0),
                    stdout_contains: vec!["hello demo".into()],
                    metric_check: None,
                    limits: None,
                },
                required: true,
            },
            ProofStep {
                proof_id: "bad_arg".into(),
                kind: ProofKind::CliTranscript,
                path: ProofPath::Error,
                area: None,
                command: Some(CommandSpec {
                    argv: vec![
                        "sh".into(),
                        "-c".into(),
                        "echo bad input >&2; exit 2".into(),
                    ],
                    cwd: ".".into(),
                    env: vec![orch_contract::EnvVar {
                        name: "PYTHONPATH".into(),
                        value: "src:.".into(),
                    }],
                    timeout_s: 10,
                    display: "demo bad-arg".into(),
                }),
                route: None,
                ui: Vec::new(),
                stdin: Some("no".into()),
                transitions: Vec::new(),
                expect: orch_contract::ProofExpect {
                    http: Vec::new(),
                    dom: Vec::new(),
                    exit_code: Some(2),
                    stdout_contains: Vec::new(),
                    metric_check: None,
                    limits: None,
                },
                required: false,
            },
        ];

        let outcome = run_cli_proofs(
            &mut conn,
            &CliProofRunRequest {
                bundle_id: "pb-g1-m1",
                goal_id: "G1",
                card_id: None,
                milestone: Milestone::M1,
                sha: "5d21c8a",
                playbook: PlaybookKind::Feature,
                state_root: &state_root,
                work_dir: &work_dir,
                steps: &steps,
                setup: &[],
                mocks: &[],
                scores: &[],
                now: 500.0,
            },
        )
        .unwrap();
        assert!(outcome.passed);
        assert!(valid_bundle(&outcome.bundle));
        assert!(m1_preview_ready(&conn, "G1").unwrap());
        assert_eq!(outcome.bundle.artifacts.len(), 2);
        assert_eq!(outcome.bundle.artifacts[0].status, "pass");
        assert_eq!(outcome.bundle.artifacts[1].status, "pass");
        // A person gets the command with the environment and the input it was proved with.
        let shown = outcome.bundle.artifacts[1].command.as_ref().unwrap();
        assert_eq!(
            shown.display,
            "printf 'no' | PYTHONPATH=src:. sh -c 'echo bad input >&2; exit 2'"
        );

        // Secret was redacted before writing the transcript file and loading via proof_text.
        let full_text =
            load_proof_text(&conn, &state_root, &outcome.bundle.artifacts[0].artifact_id).unwrap();
        assert_eq!(full_text.origin, TextOrigin::Worker);
        assert!(full_text.tainted);
        assert!(full_text.text.contains("hello demo"));
        assert!(!full_text.text.contains(&secret));

        // Flaky command (passes run 1, fails run 2) is detected and fails the proof gate.
        let marker = work_dir.join("flaky.flag");
        let flaky_steps = vec![ProofStep {
            proof_id: "flaky_check".into(),
            kind: ProofKind::CliTranscript,
            path: ProofPath::Success,
            area: None,
            command: Some(CommandSpec {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "if [ ! -f '{}' ]; then touch '{}'; exit 0; else exit 1; fi",
                        marker.display(),
                        marker.display()
                    ),
                ],
                cwd: ".".into(),
                env: Vec::new(),
                timeout_s: 10,
                display: "flaky demo".into(),
            }),
            route: None,
            ui: Vec::new(),
            stdin: None,
            transitions: Vec::new(),
            expect: orch_contract::ProofExpect {
                http: Vec::new(),
                dom: Vec::new(),
                exit_code: Some(0),
                stdout_contains: Vec::new(),
                metric_check: None,
                limits: None,
            },
            required: true,
        }];
        let flaky_out = run_cli_proofs(
            &mut conn,
            &CliProofRunRequest {
                bundle_id: "pb-g1-m1-flaky",
                goal_id: "G1",
                card_id: None,
                milestone: Milestone::M1,
                sha: "5d21c8a",
                playbook: PlaybookKind::Feature,
                state_root: &state_root,
                work_dir: &work_dir,
                steps: &flaky_steps,
                setup: &[],
                mocks: &[],
                scores: &[],
                now: 501.0,
            },
        )
        .unwrap();
        assert!(!flaky_out.passed);
        assert!(flaky_out.bundle.artifacts[0].flaky);
        assert_eq!(flaky_out.bundle.artifacts[0].status, "fail");
        assert!(!m1_preview_ready(&conn, "G1").unwrap());
    }

    #[test]
    fn a_round_keeps_its_steps_together_and_apart_from_the_other_round() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let work_dir = tmp.path().join("work");
        fs::create_dir_all(work_dir.join("bin")).unwrap();
        fs::write(work_dir.join("bin/run"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(work_dir.join("bin/run"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("bin/run", work_dir.join("link")).unwrap();
        let step = |id: &str, script: &str| ProofStep {
            proof_id: id.into(),
            kind: ProofKind::CliTranscript,
            path: ProofPath::Success,
            area: None,
            command: Some(CommandSpec {
                argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
                cwd: ".".into(),
                env: Vec::new(),
                timeout_s: 10,
                display: id.into(),
            }),
            route: None,
            ui: Vec::new(),
            stdin: None,
            transitions: Vec::new(),
            expect: orch_contract::ProofExpect {
                http: Vec::new(),
                dom: Vec::new(),
                exit_code: Some(0),
                stdout_contains: Vec::new(),
                metric_check: None,
                limits: None,
            },
            required: true,
        };
        // Adding refuses a note that is there; listing needs the one just added.
        let steps = [
            step(
                "add",
                "test -x bin/run && test -L link && \
                 test ! -e note && test ! -e \"$HOME/note\" && test ! -e \"$TMPDIR/note\" && \
                 touch note \"$HOME/note\" \"$TMPDIR/note\"",
            ),
            step("list", "test -e note && test -e \"$HOME/note\""),
        ];
        let bundle = execute_cli_proofs(
            &CliProofRunRequest {
                bundle_id: "pb-round",
                goal_id: "G1",
                card_id: None,
                milestone: Milestone::M1,
                sha: "5d21c8a",
                playbook: PlaybookKind::Feature,
                state_root: &tmp.path().join("state"),
                work_dir: &work_dir,
                steps: &steps,
                setup: &[],
                mocks: &[],
                scores: &[],
                now: 500.0,
            },
            &|| false,
            &|_, _| {},
        )
        .unwrap();
        assert!(bundle_gate_passed(&bundle), "{:?}", bundle.artifacts);
        // The checkout itself is only read.
        assert!(!work_dir.join("note").exists());
    }

    #[test]
    fn repeated_runs_with_same_proof_id_keep_distinct_immutable_files() {
        let tmp = tempfile::tempdir().unwrap();
        let state_root = tmp.path().join("state");
        let work_dir = tmp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed_goal_and_card(&mut conn);

        let make_step = |msg: &str| {
            vec![ProofStep {
                proof_id: "shared_id".into(),
                kind: ProofKind::CliTranscript,
                path: ProofPath::Success,
                area: None,
                command: Some(CommandSpec {
                    argv: vec!["sh".into(), "-c".into(), format!("echo {msg}")],
                    cwd: ".".into(),
                    env: Vec::new(),
                    timeout_s: 10,
                    display: "echo".into(),
                }),
                route: None,
                ui: Vec::new(),
                stdin: None,
                transitions: Vec::new(),
                expect: orch_contract::ProofExpect {
                    http: Vec::new(),
                    dom: Vec::new(),
                    exit_code: Some(0),
                    stdout_contains: vec![msg.into()],
                    metric_check: None,
                    limits: None,
                },
                required: true,
            }]
        };

        let first = run_cli_proofs(
            &mut conn,
            &CliProofRunRequest {
                bundle_id: "pb-run-1",
                goal_id: "G1",
                card_id: None,
                milestone: Milestone::M1,
                sha: "1111111",
                playbook: PlaybookKind::Feature,
                state_root: &state_root,
                work_dir: &work_dir,
                steps: &make_step("FIRST_OUTPUT"),
                setup: &[],
                mocks: &[],
                scores: &[],
                now: 100.0,
            },
        )
        .unwrap();
        let second = run_cli_proofs(
            &mut conn,
            &CliProofRunRequest {
                bundle_id: "pb-run-2",
                goal_id: "G1",
                card_id: None,
                milestone: Milestone::M1,
                sha: "2222222",
                playbook: PlaybookKind::Feature,
                state_root: &state_root,
                work_dir: &work_dir,
                steps: &make_step("SECOND_OUTPUT"),
                setup: &[],
                mocks: &[],
                scores: &[],
                now: 200.0,
            },
        )
        .unwrap();

        let id1 = &first.bundle.artifacts[0].artifact_id;
        let id2 = &second.bundle.artifacts[0].artifact_id;
        assert_ne!(id1, id2);
        assert_ne!(
            first.bundle.artifacts[0].file,
            second.bundle.artifacts[0].file
        );

        let text1 = load_proof_text(&conn, &state_root, id1).unwrap();
        let text2 = load_proof_text(&conn, &state_root, id2).unwrap();
        assert!(text1.text.contains("FIRST_OUTPUT"));
        assert!(!text1.text.contains("SECOND_OUTPUT"));
        assert!(text2.text.contains("SECOND_OUTPUT"));
        assert!(!text2.text.contains("FIRST_OUTPUT"));
    }

    #[test]
    fn large_stdin_and_pipe_inheriting_grandchild_respect_finite_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let work_dir = tmp.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();
        let round = Round {
            tree: work_dir.clone(),
            home: tmp.path().to_path_buf(),
            tmp: tmp.path().to_path_buf(),
            project: Project::default(),
        };

        // 1. Large stdin (>256 KiB) sent to a command that ignores stdin must time out promptly.
        let big_stdin = "x".repeat(512 * 1024);
        let cmd_ignore = CommandSpec {
            argv: vec!["sh".into(), "-c".into(), "sleep 5".into()],
            cwd: ".".into(),
            env: Vec::new(),
            timeout_s: 1,
            display: "sleep".into(),
        };
        let expect = orch_contract::ProofExpect {
            http: Vec::new(),
            dom: Vec::new(),
            exit_code: Some(0),
            stdout_contains: Vec::new(),
            metric_check: None,
            limits: None,
        };
        let started = Instant::now();
        let exec = run_one_cli_step(
            &round,
            &cmd_ignore,
            Some(&big_stdin),
            &expect,
            MAX_CLI_TIMEOUT_S,
            &|| false,
        );
        assert!(exec.timed_out);
        assert!(!exec.passed);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "timed-out stdin command took too long: {:?}",
            started.elapsed()
        );

        // 2. Child that spawns a background process inheriting stdout/stderr returns within
        // bounded time AND preserves already-written stdout evidence.
        let cmd_bg = CommandSpec {
            argv: vec![
                "sh".into(),
                "-c".into(),
                "echo bg_ok; (sleep 10) & exit 0".into(),
            ],
            cwd: ".".into(),
            env: Vec::new(),
            timeout_s: 2,
            display: "bg".into(),
        };
        let expect_bg = orch_contract::ProofExpect {
            http: Vec::new(),
            dom: Vec::new(),
            exit_code: Some(0),
            stdout_contains: vec!["bg_ok".into()],
            metric_check: None,
            limits: None,
        };
        let started2 = Instant::now();
        let exec2 = run_one_cli_step(
            &round,
            &cmd_bg,
            None,
            &expect_bg,
            MAX_CLI_TIMEOUT_S,
            &|| false,
        );
        assert!(!exec2.timed_out);
        assert!(
            exec2.passed,
            "expected inherited-pipe child to pass: {exec2:?}"
        );
        assert!(
            exec2.stdout.contains("bg_ok"),
            "expected stdout to preserve bg_ok, got {:?}",
            exec2.stdout
        );
        assert!(
            started2.elapsed() < Duration::from_secs(4),
            "grandchild pipe leak hung too long: {:?}",
            started2.elapsed()
        );

        // 3. Full run_cli_proofs preserves FIRST_OUTPUT in stored proof text even when a
        // background child keeps stdout open past the post-exit drain grace window.
        let state_root = tmp.path().join("state");
        let mut conn = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed_goal_and_card(&mut conn);
        let steps_bg = vec![ProofStep {
            proof_id: "bg-marker".into(),
            kind: ProofKind::CliTranscript,
            path: ProofPath::Success,
            area: None,
            command: Some(CommandSpec {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "echo FIRST_OUTPUT; (sleep 1) & exit 0".into(),
                ],
                cwd: ".".into(),
                env: Vec::new(),
                timeout_s: 10,
                display: "echo FIRST_OUTPUT; (sleep 1) & exit 0".into(),
            }),
            route: None,
            ui: Vec::new(),
            stdin: None,
            transitions: Vec::new(),
            expect: orch_contract::ProofExpect {
                http: Vec::new(),
                dom: Vec::new(),
                exit_code: Some(0),
                stdout_contains: vec!["FIRST_OUTPUT".into()],
                metric_check: None,
                limits: None,
            },
            required: true,
        }];
        let started3 = Instant::now();
        let outcome = run_cli_proofs(
            &mut conn,
            &CliProofRunRequest {
                bundle_id: "pb-bg-1",
                goal_id: "G1",
                card_id: None,
                milestone: Milestone::M1,
                sha: "3333333",
                playbook: PlaybookKind::Feature,
                state_root: &state_root,
                work_dir: &work_dir,
                steps: &steps_bg,
                setup: &[],
                mocks: &[],
                scores: &[],
                now: 300.0,
            },
        )
        .unwrap();
        assert!(
            started3.elapsed() < Duration::from_secs(4),
            "run_cli_proofs hung waiting for background grandchild: {:?}",
            started3.elapsed()
        );
        assert!(outcome.passed, "expected run_cli_proofs to pass");
        assert_eq!(outcome.bundle.artifacts.len(), 1);
        assert_eq!(outcome.bundle.artifacts[0].status, "pass");
        let text =
            load_proof_text(&conn, &state_root, &outcome.bundle.artifacts[0].artifact_id).unwrap();
        assert!(
            text.text.contains("FIRST_OUTPUT"),
            "saved proof text missing FIRST_OUTPUT: {:?}",
            text.text
        );
    }
}
