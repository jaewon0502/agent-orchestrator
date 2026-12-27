//! Phase 0 Screen 0–3 session state machine and playbook auto-selection
//! (DESIGN.md §25.1–§25.4, §27.7, U12, U53).
//!
//! Persists session state durably in schema 4 `goals` and `phase0_sessions`, stores redacted
//! attachment bodies at `<state_root>/attachments/<goal_id>/<sha256>` with mode `0600`, and
//! materializes approved `PlanPreview` cards (promoting preview model pins from `pins_json`)
//! atomically on launch.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::LazyLock;

use orch_contract::ids::{Kind, parse_canonical_id};
use orch_contract::{
    Answer, AnswerChoice, ApprovalMode, AttachmentIn, AttachmentRef, Blueprint, DisplayText,
    FailureMenu, FolderInfo, FolderKind, GoalPhase, LimitSafety, MessageKey, MessageRef,
    Phase0Session, PlanPreview, PlaybookGuess, PlaybookKind, PrepareProgress, Question, StepStatus,
    TextOrigin,
};
use orch_store::v4::{self, GoalV4Update, Phase0SessionRow};
use orch_store::work::issue_id;
use orch_store::write::{IdKind, kv_set};
use orch_store::{Connection, StoreError, Transaction, read};
use regex::Regex;
use serde_json::Value;

use crate::clean::strip_controls;
use crate::hex;
use crate::intake::{self, Base, IntakeInput, IntakeResult, LineageInfo};
use crate::manager::codec::{Unreadable, card_from_row, goal_from_row};
use crate::model::{Card, CardSpec, Effect};
use crate::redact::redact;

use super::blueprint::{BlueprintError, reopen};
use super::drive;
use super::plan_cards::{self, DepsFault};

/// Maximum UTF-8 bytes allowed for the Screen 0 prompt text.
pub const MAX_INPUT_BYTES: usize = 64 * 1024;
/// Maximum UTF-8 bytes allowed for a single attachment body (§26.10).
pub const MAX_ATTACHMENT_BYTES: usize = 256 * 1024;
/// Maximum attachments accepted on one Phase 0 session.
pub const MAX_ATTACHMENTS: usize = 8;

/// Auto-selected playbook and the contract reason key derived from input/repo signals (§25.1).
#[derive(Clone, Debug, PartialEq)]
pub struct PlaybookSelection {
    pub playbook: PlaybookKind,
    pub reason: MessageRef,
}

/// Where the first guess of a goal is kept: its reason is found in the texts of the person,
/// which a snapshot does not read again.
fn guess_key(goal_id: &str) -> String {
    format!("goal:{goal_id}:playbook_guess")
}

/// How to launch a goal from Screen 3 (`launching`, §25.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    /// Materialize cards as `ready` and move goal phase to `running`.
    Now,
    /// Stop after Seed without creating build cards (`state = "done"`, `phase = "seed_only"`).
    SeedOnly,
}

/// Outcome of launching a Phase 0 goal from Screen 3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchOutcome {
    pub goal_id: String,
    pub phase: GoalPhase,
    pub created_card_ids: Vec<String>,
    pub promoted_pins: usize,
}

/// Request payload for starting a new Phase 0 session (`ActionParams::Phase0Start`).
#[derive(Clone, Debug)]
pub struct StartSessionRequest<'a> {
    pub repo_id: &'a str,
    pub text: &'a str,
    pub attachments: &'a [AttachmentIn],
    pub folder: FolderInfo,
    pub approval_mode: ApprovalMode,
    pub has_failing_tests: bool,
}

/// Errors returned by Phase 0 session operations.
#[derive(Debug)]
pub enum SessionError {
    Invalid(&'static str),
    FolderRefused,
    WrongPhase,
    NotFound,
    PlanHasViolations,
    Store(StoreError),
    Io(std::io::Error),
}

impl From<StoreError> for SessionError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<std::io::Error> for SessionError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

fn plain_msg(key: MessageKey) -> MessageRef {
    MessageRef {
        key,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    }
}

fn words_msg(key: MessageKey, matched: &[&str]) -> MessageRef {
    let mut text_args = BTreeMap::new();
    text_args.insert(
        "words".to_owned(),
        DisplayText::new(matched.join(", "), TextOrigin::Human),
    );
    MessageRef {
        key,
        args: BTreeMap::new(),
        text_args,
    }
}

/// The Korean signal words and patterns, by the kind of their line in `playbook_words.txt`, which
/// says what each kind is for.
struct Korean {
    words: Vec<(&'static str, &'static str)>,
    patterns: Vec<(&'static str, Regex)>,
}

static KOREAN: LazyLock<Korean> = LazyLock::new(|| {
    let (mut words, mut patterns) = (Vec::new(), Vec::new());
    let mut parts: Vec<(String, String)> = Vec::new();
    let lines = include_str!("playbook_words.txt").lines();
    for line in lines.filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (kind, rest) = line.split_once(' ').expect("a kind and its text");
        if ["bugfix", "prototype"].contains(&kind) {
            words.push((kind, rest));
            continue;
        }
        let fill = |text: &str| {
            let one = |text: String, (name, part): &(String, String)| text.replace(name, part);
            parts.iter().fold(text.to_owned(), one)
        };
        if kind == "part" {
            let (name, part) = rest.split_once(' ').expect("a name and its pattern");
            let part = (format!("<{name}>"), format!("(?:{})", fill(part)));
            parts.push(part);
        } else {
            patterns.push((kind, Regex::new(&fill(rest)).expect("a pattern")));
        }
    }
    Korean { words, patterns }
});

impl Korean {
    fn patterns(&self, kind: &str) -> impl Iterator<Item = &Regex> {
        let of = self.patterns.iter().filter(move |(k, _)| *k == kind);
        of.map(|(_, pattern)| pattern)
    }

    fn says(&self, kind: &str, text: &str) -> bool {
        self.patterns(kind).any(|pattern| pattern.is_match(text))
    }
}

/// The Korean words with which a person says in `text` that something is broken. What a program
/// is to do about an error is no complaint, and one who also asks for something new has not said
/// which of the two the goal is: no word then, and the plan decides.
fn complaints(text: &str) -> Vec<&str> {
    let k = &*KOREAN;
    let new = |at: usize| !k.says("how", &text[..at]) && !k.says("tests", &text[..at]);
    if k.patterns("make")
        .any(|make| make.find_iter(text).any(|m| new(m.start())))
    {
        return Vec::new();
    }
    let mut found = Vec::new();
    for sentence in text.split(['.', '!', '?', '\n']).map(str::trim) {
        // Only what comes after the last case, as in "when I save", is told as it is.
        let ends = k.patterns("case").flat_map(|case| case.find_iter(sentence));
        let ends = ends.map(|m| m.end());
        let told = ends.filter(|end| !k.says("wish", &sentence[*end..])).last();
        let bare = k.patterns("bare").filter(|_| told.is_none());
        for pattern in k.patterns("said").chain(bare) {
            for said in pattern.captures_iter(&sentence[told.unwrap_or(0)..]) {
                let word = said.get(1).map_or("", |m| m.as_str());
                if !found.contains(&word) {
                    found.push(word);
                }
            }
        }
    }
    found
}

/// The signal words for `playbook` in a lower case text. An English one stands by itself or
/// with a common ending, so that `demo` is not found in "democracy"; a Korean one takes any
/// particle.
fn collect_matches<'a>(text: &str, english: &[&'a str], playbook: PlaybookKind) -> Vec<&'a str> {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let stands = |word: &str| {
        text.match_indices(word).any(|(at, _)| {
            let after = &text[at + word.len()..];
            let ending = &after[..after.find(|c| !part(c)).unwrap_or(after.len())];
            !text[..at].ends_with(part) && ["", "s", "es", "ed", "ing"].contains(&ending)
        })
    };
    let english = english.iter().filter(|w| stands(w));
    let korean = KOREAN
        .words
        .iter()
        .filter(|(kind, word)| *kind == playbook.as_str() && text.contains(word))
        .map(|(_, word)| -> &'a str { word });
    english.copied().chain(korean).collect()
}

/// The texts of a session's attachments, in order. `None` for one that cannot be read.
pub(crate) fn attachment_texts(state_root: &Path, session: &Phase0Session) -> Vec<Option<String>> {
    let dir = state_root.join("attachments").join(&session.goal_id);
    let texts = session.attachments.iter();
    texts
        .map(|a| fs::read_to_string(dir.join(&a.sha256)).ok())
        .collect()
}

fn looks_like_stack_trace(text: &str) -> bool {
    text.contains("Traceback (most recent call last)")
        || text.contains("panicked at ")
        || text.contains("thread '") && text.contains("' panicked at")
        || text.contains("Exception in thread ")
        || text.contains("NullPointerException")
        || text.contains("TypeError:")
        || text.contains("ReferenceError:")
        || (text.contains("Error:") && text.contains("\n    at "))
}

/// Choose a playbook from Screen 0 input, attachment text, and folder/repo state (DESIGN.md §25.1,
/// U53).
///
/// Empty folders never select `bugfix` or `gardening` because there is no existing code to repair
/// or clean up.
#[must_use]
pub fn select_playbook(
    input_text: &str,
    attachment_texts: &[&str],
    folder_kind: FolderKind,
    has_failing_tests: bool,
) -> PlaybookSelection {
    let mut combined = String::from(input_text);
    for att in attachment_texts {
        combined.push('\n');
        combined.push_str(att);
    }
    let lower = combined.to_lowercase();
    let allow_existing_only = folder_kind != FolderKind::Empty;

    // 1. Bugfix signals (existing repo/folder only).
    if allow_existing_only {
        if looks_like_stack_trace(&combined) {
            return PlaybookSelection {
                playbook: PlaybookKind::Bugfix,
                reason: plain_msg(MessageKey::PlaybookSignalStackTrace),
            };
        }
        if has_failing_tests {
            return PlaybookSelection {
                playbook: PlaybookKind::Bugfix,
                reason: plain_msg(MessageKey::PlaybookSignalFailingTest),
            };
        }
        let mut error_words = collect_matches(
            &lower,
            &[
                "bugfix",
                "bug",
                "broken",
                "crash",
                "regression",
                "failing",
                "error",
                "fix",
            ],
            PlaybookKind::Bugfix,
        );
        // Not in the attachments: a document of what a program has to do speaks of errors too.
        error_words.extend(complaints(input_text));
        if !error_words.is_empty() {
            return PlaybookSelection {
                playbook: PlaybookKind::Bugfix,
                reason: words_msg(MessageKey::PlaybookSignalErrorWords, &error_words),
            };
        }
    }

    // 2. Prototype signals (short deadline / hackathon / demo).
    let hurry_words = collect_matches(
        &lower,
        &[
            "hackathon",
            "prototype",
            "demo",
            "mvp",
            "poc",
            "quick",
            "weekend",
        ],
        PlaybookKind::Prototype,
    );
    if !hurry_words.is_empty() {
        return PlaybookSelection {
            playbook: PlaybookKind::Prototype,
            reason: words_msg(MessageKey::PlaybookSignalHurryWords, &hurry_words),
        };
    }

    // `hillclimb` and `gardening` have no backend yet: the person may still choose them.
    PlaybookSelection {
        playbook: PlaybookKind::Feature,
        reason: plain_msg(MessageKey::PlaybookSignalNone),
    }
}

/// Validate a batch of reverse-questions against DESIGN.md §25.1: unique non-empty IDs,
/// exactly 3 options numbered `1, 2, 3`, and exactly one `recommended = true` option.
#[must_use]
pub fn valid_questions(questions: &[Question]) -> bool {
    let mut ids = HashSet::new();
    questions.iter().all(|q| {
        let id = q.question_id.trim();
        if id.is_empty() || id != q.question_id || q.prompt.text.trim().is_empty() {
            return false;
        }
        if !ids.insert(id) || q.options.len() != 3 {
            return false;
        }
        let nums_ok = q
            .options
            .iter()
            .enumerate()
            .all(|(idx, opt)| opt.n == (idx as i64) + 1 && !opt.text.text.trim().is_empty());
        let rec_count = q.options.iter().filter(|o| o.recommended).count();
        nums_ok && rec_count == 1
    })
}

fn ensure_private_dir(path: &Path) -> Result<(), SessionError> {
    if path.exists() {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(SessionError::Invalid(
                "attachment directory is not a regular directory",
            ));
        }
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)?;
    Ok(())
}

fn write_attachment_file(
    state_root: &Path,
    goal_id: &str,
    name: &str,
    raw_text: &str,
) -> Result<AttachmentRef, SessionError> {
    let clean_name = strip_controls(name).trim().to_owned();
    if clean_name.is_empty() || clean_name.contains('/') || clean_name.contains('\\') {
        return Err(SessionError::Invalid("invalid attachment name"));
    }
    if raw_text.len() > MAX_ATTACHMENT_BYTES {
        return Err(SessionError::Invalid("attachment exceeds byte limit"));
    }
    let sanitized = redact(&strip_controls(raw_text));
    let digest = hex::sha256(sanitized.as_bytes());

    let dir = state_root.join("attachments").join(goal_id);
    ensure_private_dir(&dir)?;
    let dest = dir.join(&digest);
    if !dest.exists() {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&dest) {
            Ok(mut file) => {
                file.write_all(sanitized.as_bytes())?;
                file.sync_all()?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(SessionError::Io(err)),
        }
    }
    Ok(AttachmentRef {
        name: clean_name,
        bytes: i64::try_from(sanitized.len()).unwrap_or(i64::MAX),
        sha256: digest,
    })
}

fn next_unique_goal_id(tx: &orch_store::Transaction<'_>) -> Result<String, StoreError> {
    loop {
        let id = issue_id(tx, IdKind::Goal)?;
        let exists = tx
            .prepare("SELECT 1 FROM goals WHERE id = ?1 LIMIT 1")?
            .query([&id])?
            .next()?
            .is_some();
        if !exists {
            return Ok(id);
        }
    }
}

/// The waiting draft of a repository ([`open_draft`]): an `intake` goal without text.
fn draft_goal(tx: &Connection, repo_id: &str) -> Result<Option<String>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT g.id FROM goals g JOIN phase0_sessions s ON s.goal_id = g.id \
         WHERE g.repo_id = ?1 AND g.state = 'active' AND g.phase = 'intake' AND g.prompt = '' \
         ORDER BY g.created_at, g.id LIMIT 1",
    )?;
    let mut rows = stmt.query([repo_id])?;
    rows.next()?
        .map(|r| r.get(0))
        .transpose()
        .map_err(Into::into)
}

/// Open screen 0 for `repo_id` before the person wrote anything (`goal_followup`, §25.6 `[3]`)
/// and return its goal. The next [`start_session`] for that repository fills this draft
/// rather than adding a goal, and asking again returns the draft already open. It keeps no
/// approval mode: it starts in the applied default, which is what the screen shows for it.
///
/// # Errors
/// Returns [`SessionError`] on a refused folder, schema < 4, or SQLite error.
pub fn open_draft(
    conn: &mut Connection,
    repo_id: &str,
    folder: &FolderInfo,
    now: f64,
) -> Result<String, SessionError> {
    if !now.is_finite() {
        return Err(SessionError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(SessionError::Invalid(
            "phase0 sessions require schema version 4",
        ));
    }
    if folder.kind == FolderKind::Refused {
        return Err(SessionError::FolderRefused);
    }
    let folder = serde_json::to_value(folder)
        .map_err(|_| SessionError::Invalid("failed to serialize folder"))?;
    Ok(orch_store::write(conn, |tx| {
        if let Some(open) = draft_goal(tx, repo_id)? {
            return Ok(open);
        }
        let goal_id = next_unique_goal_id(tx)?;
        v4::insert_goal_v4(
            tx,
            &goal_id,
            repo_id,
            "",
            "active",
            "intake",
            None,
            &default_effects(),
            &GoalV4Update {
                playbook: Some(PlaybookKind::Feature.as_str()),
                ..GoalV4Update::default()
            },
            now,
        )?;
        v4::upsert_phase0_session(
            tx,
            &Phase0SessionRow {
                goal_id: goal_id.clone(),
                questions: Vec::new(),
                attachments: Vec::new(),
                folder,
                prepare: None,
                plan: None,
                pins: BTreeMap::new(),
                failure: None,
                countdown_purpose: None,
                countdown_deadline: None,
                updated_at: now,
            },
        )?;
        Ok(goal_id)
    })?)
}

/// The text of a new goal as it is kept, when `phase0_start` may take it with `attachments`.
///
/// # Errors
/// [`SessionError::Invalid`] for an empty or oversized text or too many attachments.
pub fn start_prompt(text: &str, attachments: &[AttachmentIn]) -> Result<String, SessionError> {
    if text.trim().is_empty() || text.len() > MAX_INPUT_BYTES {
        return Err(SessionError::Invalid("invalid goal prompt"));
    }
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(SessionError::Invalid("too many attachments"));
    }
    let clean_prompt = redact(&strip_controls(text));
    if clean_prompt.trim().is_empty() {
        return Err(SessionError::Invalid("invalid goal prompt"));
    }
    Ok(clean_prompt)
}

/// Start a new Phase 0 goal session (`ActionParams::Phase0Start`), persisting sanitized
/// attachments (`0600`) under `state_root`, inserting `goals` + `phase0_sessions` in schema 4,
/// and returning `(Phase0Session, PlaybookSelection)`.
///
/// # Errors
/// Returns [`SessionError`] on invalid input, refused folder, schema < 4, I/O error, or SQLite
/// error.
pub fn start_session(
    conn: &mut Connection,
    state_root: &Path,
    req: &StartSessionRequest<'_>,
    now: f64,
) -> Result<(Phase0Session, PlaybookSelection), SessionError> {
    if !now.is_finite() {
        return Err(SessionError::Invalid("now must be finite"));
    }
    if orch_store::user_version(conn)? < 4 {
        return Err(SessionError::Invalid(
            "phase0 sessions require schema version 4",
        ));
    }
    if req.folder.kind == FolderKind::Refused {
        return Err(SessionError::FolderRefused);
    }
    let clean_prompt = start_prompt(req.text, req.attachments)?;

    let att_slices: Vec<&str> = req.attachments.iter().map(|a| a.text.as_str()).collect();
    let selection = select_playbook(
        &clean_prompt,
        &att_slices,
        req.folder.kind,
        req.has_failing_tests,
    );

    let guess = PlaybookGuess {
        playbook: selection.playbook,
        reason: selection.reason.clone(),
    };

    // Reserve goal_id first via DB transaction after validating repo exists, or write attachments
    // after allocating goal_id. To avoid orphan files if DB fails, allocate goal_id and write
    // session atomically once attachments are prepared in memory? We need goal_id for the
    // `<state_root>/attachments/<goal_id>/<sha256>` directory, so insert goal + session inside a
    // transaction only after writing attachments or issue goal_id cleanly.
    let goal_id = orch_store::write(conn, |tx| {
        let repo_exists = tx
            .prepare("SELECT 1 FROM repos WHERE id = ?1 LIMIT 1")?
            .query([req.repo_id])?
            .next()?
            .is_some();
        if !repo_exists {
            return Err(StoreError::Invalid("repo not found"));
        }
        match draft_goal(tx, req.repo_id)? {
            Some(draft) => Ok(draft),
            None => next_unique_goal_id(tx),
        }
    })?;

    let mut stored_attachments = Vec::with_capacity(req.attachments.len());
    for att in req.attachments {
        stored_attachments.push(write_attachment_file(
            state_root, &goal_id, &att.name, &att.text,
        )?);
    }

    let att_values: Vec<Value> = stored_attachments
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|_| SessionError::Invalid("failed to serialize attachments"))?;
    let folder_val = serde_json::to_value(&req.folder)
        .map_err(|_| SessionError::Invalid("failed to serialize folder"))?;

    orch_store::write(conn, |tx| {
        let filled = tx.execute(
            "UPDATE goals SET prompt = ?1, approval_mode = ?2, playbook = ?3, updated_at = ?4, \
             allowed_effects = ?6 WHERE id = ?5",
            (
                &clean_prompt,
                req.approval_mode.as_str(),
                selection.playbook.as_str(),
                now,
                &goal_id,
                serde_json::json!(default_effects()).to_string(),
            ),
        )?;
        if filled == 0 {
            v4::insert_goal_v4(
                tx,
                &goal_id,
                req.repo_id,
                &clean_prompt,
                "active",
                "intake",
                None,
                &default_effects(),
                &GoalV4Update {
                    approval_mode: Some(req.approval_mode.as_str()),
                    metric_scoring: None,
                    landing_target: None,
                    form: None,
                    model_override: None,
                    playbook: Some(selection.playbook.as_str()),
                },
                now,
            )?;
        }
        v4::upsert_phase0_session(
            tx,
            &Phase0SessionRow {
                goal_id: goal_id.clone(),
                questions: Vec::new(),
                attachments: att_values,
                folder: folder_val,
                prepare: None,
                plan: None,
                pins: BTreeMap::new(),
                failure: None,
                countdown_purpose: None,
                countdown_deadline: None,
                updated_at: now,
            },
        )?;
        let kept = serde_json::to_value(&guess)
            .map_err(|_| StoreError::Invalid("cannot encode a guess"))?;
        kv_set(tx, &guess_key(&goal_id), &kept, now)
    })?;

    let session = Phase0Session {
        goal_id,
        phase: GoalPhase::Intake,
        input_text: DisplayText::new(clean_prompt, TextOrigin::Human),
        attachments: stored_attachments,
        folder: req.folder.clone(),
        approval_mode: req.approval_mode,
        questions: Vec::new(),
        blueprint: None,
        prepare: None,
        plan: None,
        countdown_deadline: None,
        failure: None,
        playbook_guess: Some(guess),
        waiting: None,
        running: None,
    };
    Ok((session, selection))
}

/// Attach generated reverse-questions to an `intake` session, transitioning to `questioning`
/// (or directly to `blueprint` when `questions` is empty per §25.1).
///
/// # Errors
/// Returns [`SessionError`] on invalid questions, missing session, wrong phase, or SQLite error.
pub fn set_questions(
    conn: &mut Connection,
    goal_id: &str,
    questions: Vec<Question>,
    now: f64,
) -> Result<Phase0Session, SessionError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if !now.is_finite() || !valid_questions(&questions) {
        return Err(SessionError::Invalid("invalid questions"));
    }
    let next_phase = if questions.is_empty() {
        "blueprint"
    } else {
        "questioning"
    };
    let q_values: Vec<Value> = questions
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|_| SessionError::Invalid("failed to serialize questions"))?;

    orch_store::write(conn, |tx| {
        let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        if meta.phase != "intake" {
            return Err(StoreError::Invalid("wrong_phase"));
        }
        let Some(mut row) = v4::get_phase0_session(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "phase0_session",
                key: goal_id.to_owned(),
            });
        };
        row.questions = q_values;
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
        v4::set_goal_phase(tx, goal_id, next_phase, now)?;
        Ok(())
    })
    .map_err(map_store_err)?;

    load_session(conn, goal_id, None)?.ok_or(SessionError::NotFound)
}

/// Record a human answer to one question during `questioning` (`ActionParams::Phase0Answer`).
///
/// # Errors
/// Returns [`SessionError`] on invalid input, wrong phase, unknown `question_id`, or SQLite error.
pub fn answer_question(
    conn: &mut Connection,
    goal_id: &str,
    question_id: &str,
    choice: AnswerChoice,
    free_text: Option<&str>,
    now: f64,
) -> Result<Phase0Session, SessionError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if !now.is_finite() || question_id.trim().is_empty() {
        return Err(SessionError::Invalid("invalid answer parameters"));
    }
    let clean_free = match (choice, free_text) {
        (AnswerChoice::Free, Some(text)) => {
            let cleaned = redact(&strip_controls(text));
            if cleaned.trim().is_empty() {
                return Err(SessionError::Invalid("free answer requires text"));
            }
            Some(DisplayText::new(cleaned, TextOrigin::Human))
        }
        (AnswerChoice::Free, None) => {
            return Err(SessionError::Invalid("free answer requires text"));
        }
        (_, _) => None,
    };

    orch_store::write(conn, |tx| {
        let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        if meta.phase != "questioning" {
            return Err(StoreError::Invalid("wrong_phase"));
        }
        let Some(mut row) = v4::get_phase0_session(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "phase0_session",
                key: goal_id.to_owned(),
            });
        };
        let mut questions: Vec<Question> = row
            .questions
            .iter()
            .map(|v| serde_json::from_value(v.clone()))
            .collect::<Result<_, _>>()
            .map_err(|_| StoreError::Invalid("corrupt questions_json"))?;
        let Some(q) = questions.iter_mut().find(|q| q.question_id == question_id) else {
            return Err(StoreError::Invalid("unknown_question"));
        };
        q.answer = Some(Answer {
            choice,
            free_text: clean_free,
        });
        row.questions = questions
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|_| StoreError::Invalid("failed to serialize questions"))?;
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
        Ok(())
    })
    .map_err(map_store_err)?;

    load_session(conn, goal_id, None)?.ok_or(SessionError::NotFound)
}

/// Complete Screen 0 questioning (`ActionParams::Phase0QuestionsDone`), filling any unanswered
/// questions with `AnswerChoice::AiDecide` (U12) and transitioning to `blueprint`.
///
/// # Errors
/// Returns [`SessionError`] on missing session, wrong phase, or SQLite error.
pub fn finish_questions(
    conn: &mut Connection,
    goal_id: &str,
    now: f64,
) -> Result<Phase0Session, SessionError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if !now.is_finite() {
        return Err(SessionError::Invalid("now must be finite"));
    }
    orch_store::write(conn, |tx| {
        let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        if meta.phase != "questioning" {
            return Err(StoreError::Invalid("wrong_phase"));
        }
        let Some(mut row) = v4::get_phase0_session(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "phase0_session",
                key: goal_id.to_owned(),
            });
        };
        let mut questions: Vec<Question> = row
            .questions
            .iter()
            .map(|v| serde_json::from_value(v.clone()))
            .collect::<Result<_, _>>()
            .map_err(|_| StoreError::Invalid("corrupt questions_json"))?;
        for q in &mut questions {
            if q.answer.is_none() {
                q.answer = Some(Answer {
                    choice: AnswerChoice::AiDecide,
                    free_text: None,
                });
            }
        }
        row.questions = questions
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|_| StoreError::Invalid("failed to serialize questions"))?;
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
        v4::set_goal_phase(tx, goal_id, "blueprint", now)?;
        Ok(())
    })
    .map_err(map_store_err)?;

    load_session(conn, goal_id, None)?.ok_or(SessionError::NotFound)
}

/// Cancel a Phase 0 goal session (`Phase0Cancel`, `BlueprintCancel`, `PrepareCancel`).
///
/// # Errors
/// Returns [`SessionError`] on invalid `goal_id`, non-Phase-0 phase, or SQLite error.
pub fn cancel_session(conn: &mut Connection, goal_id: &str, now: f64) -> Result<(), SessionError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if !now.is_finite() {
        return Err(SessionError::Invalid("now must be finite"));
    }
    orch_store::write(conn, |tx| {
        let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        if !matches!(
            meta.phase.as_str(),
            "intake"
                | "questioning"
                | "blueprint"
                | "preparing"
                | "prep_failed"
                | "planning"
                | "launching"
        ) {
            return Err(StoreError::Invalid("wrong_phase"));
        }
        tx.execute(
            "UPDATE goals SET state = 'cancelled', phase = 'cancelled', updated_at = ?1 \
             WHERE id = ?2",
            (now, goal_id),
        )?;
        if let Some(mut row) = v4::get_phase0_session(tx, goal_id)? {
            row.countdown_purpose = None;
            row.countdown_deadline = None;
            row.failure = None;
            row.updated_at = now;
            v4::upsert_phase0_session(tx, &row)?;
        }
        Ok(())
    })
    .map_err(map_store_err)?;
    Ok(())
}

/// Update Screen 2 preparation progress (`PrepareProgress`) and optional `FailureMenu`, moving
/// goal phase to `prep_failed` on failure or `planning` once every step is `Ok`/`Skipped`.
///
/// # Errors
/// Returns [`SessionError`] on invalid inputs, wrong phase, or SQLite error.
pub fn update_prepare(
    conn: &mut Connection,
    goal_id: &str,
    progress: &PrepareProgress,
    failure: Option<&FailureMenu>,
    now: f64,
) -> Result<Phase0Session, SessionError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if !now.is_finite() {
        return Err(SessionError::Invalid("now must be finite"));
    }
    let any_failed = failure.is_some()
        || progress
            .steps
            .iter()
            .any(|(_, st)| *st == StepStatus::Failed);
    let all_done = !progress.steps.is_empty()
        && progress
            .steps
            .iter()
            .all(|(_, st)| matches!(st, StepStatus::Ok | StepStatus::Skipped));
    let next_phase = if any_failed {
        "prep_failed"
    } else if all_done {
        "planning"
    } else {
        "preparing"
    };
    let prep_val = serde_json::to_value(progress)
        .map_err(|_| SessionError::Invalid("failed to serialize prepare progress"))?;
    let fail_val = failure
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| SessionError::Invalid("failed to serialize failure menu"))?;

    orch_store::write(conn, |tx| {
        let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        if !matches!(meta.phase.as_str(), "preparing" | "prep_failed") {
            return Err(StoreError::Invalid("wrong_phase"));
        }
        let Some(mut row) = v4::get_phase0_session(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "phase0_session",
                key: goal_id.to_owned(),
            });
        };
        row.prepare = Some(prep_val);
        row.failure = fail_val;
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
        v4::set_goal_phase(tx, goal_id, next_phase, now)?;
        Ok(())
    })
    .map_err(map_store_err)?;

    load_session(conn, goal_id, None)?.ok_or(SessionError::NotFound)
}

/// Retry preparation from `prep_failed` (`ActionParams::PrepareRetry`), clearing the failure menu
/// and resetting failed steps to `Pending`.
///
/// # Errors
/// Returns [`SessionError`] on missing session, wrong phase, or SQLite error.
pub fn prepare_retry(
    conn: &mut Connection,
    goal_id: &str,
    now: f64,
) -> Result<Phase0Session, SessionError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if !now.is_finite() {
        return Err(SessionError::Invalid("now must be finite"));
    }
    orch_store::write(conn, |tx| {
        let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        if meta.phase != "prep_failed" {
            return Err(StoreError::Invalid("wrong_phase"));
        }
        let Some(mut row) = v4::get_phase0_session(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "phase0_session",
                key: goal_id.to_owned(),
            });
        };
        if let Some(prep_val) = &row.prepare
            && let Ok(mut prep) = serde_json::from_value::<PrepareProgress>(prep_val.clone())
        {
            for (_, st) in &mut prep.steps {
                if *st == StepStatus::Failed {
                    *st = StepStatus::Pending;
                }
            }
            prep.failed_detail = None;
            row.prepare = Some(
                serde_json::to_value(&prep)
                    .map_err(|_| StoreError::Invalid("failed to serialize prepare"))?,
            );
        }
        row.failure = None;
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
        v4::set_goal_phase(tx, goal_id, "preparing", now)?;
        Ok(())
    })
    .map_err(map_store_err)?;

    load_session(conn, goal_id, None)?.ok_or(SessionError::NotFound)
}

/// Return to Screen 1 (`blueprint`) from `prep_failed` or `planning`
/// (`ActionParams::PrepareBackToBlueprint`).
///
/// # Errors
/// Returns [`SessionError`] on missing session, wrong phase, or SQLite error.
pub fn prepare_back_to_blueprint(
    conn: &mut Connection,
    goal_id: &str,
    now: f64,
) -> Result<Phase0Session, SessionError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if !now.is_finite() {
        return Err(SessionError::Invalid("now must be finite"));
    }
    orch_store::write(conn, |tx| {
        let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        if !matches!(meta.phase.as_str(), "prep_failed" | "planning") {
            return Err(StoreError::Invalid("wrong_phase"));
        }
        let Some(mut row) = v4::get_phase0_session(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "phase0_session",
                key: goal_id.to_owned(),
            });
        };
        row.prepare = None;
        row.plan = None;
        row.failure = None;
        row.countdown_purpose = None;
        row.countdown_deadline = None;
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
        tx.execute("DELETE FROM kv WHERE key = ?1", [&plan_bp_kv_key(goal_id)])?;
        drop_plan_specs(tx, goal_id)?;
        reopen(tx, goal_id, now).map_err(|err| match err {
            BlueprintError::Store(err) => err,
            BlueprintError::Invalid(why) => StoreError::Invalid(why),
        })?;
        v4::set_goal_phase(tx, goal_id, "blueprint", now)?;
        Ok(())
    })
    .map_err(map_store_err)?;

    load_session(conn, goal_id, None)?.ok_or(SessionError::NotFound)
}

/// Store a Screen 3 [`PlanPreview`] (pruning stale preview pins in `pins_json`), automatically
/// pausing any countdown when `plan.limit_safety == LimitSafety::MaySpillApi` (§27.14), and
/// advancing `planning -> launching` when `failure.is_none() && plan.violations.is_empty()`.
/// After a stop of the countdown (`launch_hold`) every plan waits for the person.
///
/// # Errors
/// Returns [`SessionError`] on invalid inputs, wrong phase, or SQLite error.
pub fn set_plan_preview(
    conn: &mut Connection,
    goal_id: &str,
    plan: &PlanPreview,
    failure: Option<&FailureMenu>,
    countdown_deadline: Option<f64>,
    now: f64,
) -> Result<Phase0Session, SessionError> {
    set_plan_preview_with_specs(conn, goal_id, plan, None, failure, countdown_deadline, now)
}

/// [`set_plan_preview`] with the full card file the preview was made from (§3.1), kept until
/// the launch: the preview has no instructions, acceptance tests or done criteria, and cards
/// made from it alone could not be checked. Without `specs` an older card file is dropped.
///
/// # Errors
/// As [`set_plan_preview`], and when the specs are not the preview's cards.
pub fn set_plan_preview_with_specs(
    conn: &mut Connection,
    goal_id: &str,
    plan: &PlanPreview,
    specs: Option<&[CardSpec]>,
    failure: Option<&FailureMenu>,
    countdown_deadline: Option<f64>,
    now: f64,
) -> Result<Phase0Session, SessionError> {
    if specs.is_some_and(|s| !same_cards(plan, s)) {
        return Err(SessionError::Invalid("card file does not match the plan"));
    }
    let specs_val =
        specs.map(|s| Value::Array(s.iter().map(crate::manager::codec::spec_to_value).collect()));
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if !now.is_finite() || countdown_deadline.is_some_and(|d| !d.is_finite()) {
        return Err(SessionError::Invalid("timestamps must be finite"));
    }
    let effective_deadline = if plan.limit_safety == LimitSafety::MaySpillApi {
        None
    } else {
        countdown_deadline
    };
    let next_phase = if failure.is_none() && plan.violations.is_empty() {
        "launching"
    } else {
        "planning"
    };
    let plan_val = serde_json::to_value(plan)
        .map_err(|_| SessionError::Invalid("failed to serialize plan preview"))?;
    let fail_val = failure
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| SessionError::Invalid("failed to serialize failure menu"))?;
    let kept_slugs: Vec<&str> = plan.cards.iter().map(|c| c.slug.as_str()).collect();

    orch_store::write(conn, |tx| {
        let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        if !matches!(meta.phase.as_str(), "planning" | "launching") {
            return Err(StoreError::Invalid("wrong_phase"));
        }
        let Some(mut row) = v4::get_phase0_session(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "phase0_session",
                key: goal_id.to_owned(),
            });
        };
        row.plan = Some(plan_val);
        row.failure = fail_val;
        if !launch_stopped(&row) {
            row.countdown_purpose = effective_deadline.map(|_| "launch".to_owned());
            row.countdown_deadline = effective_deadline;
        }
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
        let plan_bp_val = match latest_confirmed_blueprint_row(tx, goal_id)? {
            Some(bp) => serde_json::json!({
                "version": bp.version,
                "hash": bp.hash,
            }),
            None => Value::Null,
        };
        kv_set(tx, &plan_bp_kv_key(goal_id), &plan_bp_val, now)?;
        match &specs_val {
            Some(cards) => kv_set(tx, &plan_cards_kv_key(goal_id), cards, now)?,
            None => drop_plan_specs(tx, goal_id)?,
        }
        v4::prune_phase0_pins_for_replan(tx, goal_id, &kept_slugs, now)?;
        v4::set_goal_phase(tx, goal_id, next_phase, now)?;
        Ok(())
    })
    .map_err(map_store_err)?;

    load_session(conn, goal_id, None)?.ok_or(SessionError::NotFound)
}

/// Whether the countdown of screen 3 was stopped: a purpose without a deadline.
pub(crate) fn launch_stopped(row: &v4::Phase0SessionRow) -> bool {
    row.countdown_purpose.as_deref() == Some("launch") && row.countdown_deadline.is_none()
}

/// Launch a goal from Screen 3 (`LaunchNow` or `LaunchSeedOnly`).
///
/// For `LaunchNow`, atomically creates `lineages` and `cards` rows from `PlanPreview.cards`,
/// promotes preview offering pins via `v4::promote_phase0_pins_to_cards`, clears the countdown,
/// and moves the goal phase to `running`.
///
/// # Errors
/// Returns [`SessionError`] on wrong phase, plan violations, missing plan, or SQLite error.
pub fn launch_goal(
    conn: &mut Connection,
    goal_id: &str,
    mode: LaunchMode,
    now: f64,
) -> Result<LaunchOutcome, SessionError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if !now.is_finite() {
        return Err(SessionError::Invalid("now must be finite"));
    }

    orch_store::write(conn, |tx| {
        let Some(goal) = read::get_goal(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        let Some(meta) = v4::get_goal_v4_meta(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "goal",
                key: goal_id.to_owned(),
            });
        };
        if meta.phase != "launching" {
            return Err(StoreError::Invalid("wrong_phase"));
        }
        let Some(mut row) = v4::get_phase0_session(tx, goal_id)? else {
            return Err(StoreError::NotFound {
                what: "phase0_session",
                key: goal_id.to_owned(),
            });
        };
        if mode == LaunchMode::SeedOnly {
            row.countdown_purpose = None;
            row.countdown_deadline = None;
            row.updated_at = now;
            v4::upsert_phase0_session(tx, &row)?;
            tx.execute(
                "UPDATE goals SET state = 'done', phase = 'seed_only', updated_at = ?1 \
                 WHERE id = ?2",
                (now, goal_id),
            )?;
            return Ok(LaunchOutcome {
                goal_id: goal_id.to_owned(),
                phase: GoalPhase::SeedOnly,
                created_card_ids: Vec::new(),
                promoted_pins: 0,
            });
        }

        let Some(plan_val) = &row.plan else {
            return Err(StoreError::Invalid("missing_plan"));
        };
        let plan: PlanPreview = serde_json::from_value(plan_val.clone())
            .map_err(|_| StoreError::Invalid("corrupt plan_json"))?;
        if !plan.violations.is_empty() {
            return Err(StoreError::Invalid("plan_violations"));
        }
        plan_cards::check_deps(&plan.cards, |_| false).map_err(|fault| {
            StoreError::Invalid(match fault {
                DepsFault::DuplicateSlug => "duplicate plan card slug",
                DepsFault::OnItself => "plan card cannot depend on itself",
                DepsFault::Unknown => "plan card depends_on references unknown slug",
                DepsFault::Cycle => "plan card depends_on contains a cycle",
            })
        })?;
        let zone_owns = match resolve_confirmed_zone_owns(tx, goal_id, &plan.cards, true)? {
            Ok(map) => map,
            Err(reason) => return Err(StoreError::Invalid(reason)),
        };

        let issued_cards = match load_plan_specs(tx, goal_id)? {
            Some(specs) => launch_specs(tx, &goal, &plan, &specs, now)?,
            None => launch_preview(tx, &goal, &plan, &zone_owns, now)?,
        };
        plan_cards::mark(tx, &plan.cards, &issued_cards)?;
        crate::manager::premise::fix_setting(tx, goal_id, now)?;

        let promoted_pins = v4::promote_phase0_pins_to_cards(tx, goal_id, now)?;
        row.countdown_purpose = None;
        row.countdown_deadline = None;
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
        v4::set_goal_phase(tx, goal_id, "running", now)?;

        Ok(LaunchOutcome {
            goal_id: goal_id.to_owned(),
            phase: GoalPhase::Running,
            created_card_ids: issued_cards,
            promoted_pins,
        })
    })
    .map_err(map_store_err)
}

/// Cards of a plan stored without its card file: titles for instructions, zone paths, and no
/// acceptance tests.
fn launch_preview(
    tx: &Transaction<'_>,
    goal: &read::GoalRow,
    plan: &PlanPreview,
    zone_owns: &HashMap<String, Vec<String>>,
    now: f64,
) -> Result<Vec<String>, StoreError> {
    let mut issued_cards = Vec::with_capacity(plan.cards.len());
    for pc in &plan.cards {
        issued_cards.push(match &pc.card_id {
            Some(existing) if parse_canonical_id(existing, Some(Kind::Card)).is_ok() => {
                existing.clone()
            }
            _ => plan_cards::new_card_id(tx)?,
        });
    }
    let place = plan_cards::Place {
        goal_id: &goal.id,
        repo_id: &goal.repo_id,
        zone_owns,
    };
    plan_cards::insert(tx, &place, &plan.cards, &issued_cards, |_| None, now)?;
    Ok(issued_cards)
}

/// Cards of a plan stored with its card file. They go through the same intake as `orch add`
/// (§3.2), once more against the cards and lineages of this moment, so acceptance cards,
/// lineages and waiting states follow one rule. Any refusal rolls the launch back.
fn launch_specs(
    tx: &Transaction<'_>,
    goal: &read::GoalRow,
    plan: &PlanPreview,
    specs: &[CardSpec],
    now: f64,
) -> Result<Vec<String>, StoreError> {
    if !same_cards(plan, specs) {
        return Err(StoreError::Invalid("card file does not match the plan"));
    }
    let result = take_in(tx, goal, specs, None, now)?;
    let by_slug: HashMap<&str, &str> = result
        .cards
        .iter()
        .map(|a| (a.card.spec.slug.as_str(), a.card.id.as_str()))
        .collect();
    let ids: Vec<String> = plan
        .cards
        .iter()
        .map(|pc| by_slug[pc.slug.as_str()].to_owned())
        .collect();
    drop_plan_specs(tx, &goal.id)?;
    Ok(ids)
}

/// Store the cards of `plan`, which take the place of a card of `lineage`, and return their ids
/// in its order. They stay in that lineage, so that its failures go on counting (§5).
pub(crate) fn take_replan(
    tx: &Transaction<'_>,
    goal_id: &str,
    plan: &PlanPreview,
    specs: &[CardSpec],
    lineage: &str,
    now: f64,
) -> Result<Vec<String>, StoreError> {
    let goal = read::get_goal(tx, goal_id)?.ok_or(StoreError::Invalid("missing_goal"))?;
    let result = take_in(tx, &goal, specs, Some(lineage), now)?;
    let ids: Vec<String> = result.cards.into_iter().map(|a| a.card.id).collect();
    plan_cards::mark(tx, &plan.cards, &ids)?;
    Ok(ids)
}

/// Store `specs` as cards of `goal`, all or none. `lineage` is the one they continue, if any.
fn take_in(
    tx: &Transaction<'_>,
    goal: &read::GoalRow,
    specs: &[CardSpec],
    lineage: Option<&str>,
    now: f64,
) -> Result<intake::IntakeResult, StoreError> {
    let mut failure = None;
    // The planner checked the paths against the seed tree. The start tree is checked again
    // before each card runs (DN-14).
    let mut result = run_intake(tx, goal, specs, &[], None, now, &mut |kind| {
        let id = if kind == Kind::Card {
            plan_cards::new_card_id(tx)
        } else {
            plan_cards::new_lineage_id(tx)
        };
        id.unwrap_or_else(|err| {
            failure = Some(err);
            String::new()
        })
    })?;
    if let Some(err) = failure {
        return Err(err);
    }
    if !result.ok() {
        return Err(StoreError::Invalid("plan cards refused at intake"));
    }
    if let Some(lineage) = lineage {
        result.new_lineages.clear();
        for accepted in &mut result.cards {
            lineage.clone_into(&mut accepted.card.lineage_id);
            accepted.new_lineage = false;
        }
    }
    crate::manager::engine::insert_batch(tx, &result, &goal.repo_id, now)?;
    Ok(result)
}

/// Add cards to one milestone of a goal that runs. A goal whose cards were all done is open
/// again.
///
/// # Errors
/// Returns [`SessionError`] when the goal does not run, or intake refuses a card.
pub(crate) fn add_cards(
    conn: &mut Connection,
    goal_id: &str,
    specs: &[CardSpec],
    milestone: orch_contract::Milestone,
    now: f64,
) -> Result<(), SessionError> {
    orch_store::write(conn, |tx| {
        let meta = v4::get_goal_v4_meta(tx, goal_id)?.filter(|m| m.phase == "running");
        let Some(meta) = meta else {
            return Err(StoreError::Invalid("wrong_phase"));
        };
        if read::get_goal(tx, goal_id)?.is_some_and(|g| g.state == "done") {
            orch_store::work::set_goal_state(tx, goal_id, "active", now)?;
            v4::set_goal_phase(tx, goal_id, "running", now)?;
        }
        let goal = read::get_goal(tx, goal_id)?.ok_or(StoreError::Invalid("missing_goal"))?;
        for added in take_in(tx, &goal, specs, None, now)?.cards {
            tx.execute(
                "UPDATE cards SET milestone = ?1, playbook = ?2 WHERE id = ?3",
                (milestone.as_str(), &meta.playbook, &added.card.id),
            )?;
        }
        Ok(())
    })
    .map_err(map_store_err)
}

/// The cards and lineages of the goal's repository, for intake.
pub(crate) fn stored(
    conn: &Connection,
    goal: &read::GoalRow,
) -> Result<(Vec<Card>, Vec<LineageInfo>), StoreError> {
    let cards = read::list_cards(
        conn,
        read::CardFilter {
            repo_id: Some(&goal.repo_id),
            ..read::CardFilter::default()
        },
    )?
    .iter()
    .map(card_from_row)
    .collect::<Result<Vec<_>, _>>()
    .map_err(unreadable)?;
    let lineages = read::list_lineages(conn, &goal.repo_id, None)?
        .into_iter()
        .map(|l| LineageInfo {
            id: l.id,
            owns_paths: l.owns_paths,
            test_ids: l.test_ids,
            held: l.held,
        })
        .collect();
    Ok((cards, lineages))
}

fn unreadable(_: Unreadable) -> StoreError {
    StoreError::Invalid("unreadable goal or card")
}

/// `specs` against the goal and the cards and lineages stored now (§3.2 items 1-5), as if the
/// cards `replaced` were gone.
fn run_intake(
    conn: &Connection,
    goal: &read::GoalRow,
    specs: &[CardSpec],
    replaced: &[String],
    base: Option<&Base>,
    now: f64,
    issue: &mut dyn intake::IssueId,
) -> Result<intake::IntakeResult, StoreError> {
    let (mut cards, lineages) = stored(conn, goal)?;
    for card in cards.iter_mut().filter(|c| replaced.contains(&c.id)) {
        card.state = orch_contract::CardState::Cancelled;
    }
    let input = IntakeInput {
        goal: &goal_from_row(goal).map_err(unreadable)?,
        existing_cards: &cards,
        lineages: &lineages,
        now,
        base,
        // A plan launches once. Whatever comes after it is a repair ([`add_cards`]).
        repair: cards.iter().any(|c| c.goal_id == goal.id),
    };
    Ok(intake::intake(specs, &input, issue))
}

/// What intake would say of `specs` if the goal launched now, or if they took the place of the
/// cards `replaced`. Nothing is stored and no id is issued: those of the accepted cards name
/// nothing.
///
/// # Errors
/// Returns [`SessionError`] on a missing goal or SQLite error.
pub(crate) fn try_intake(
    conn: &Connection,
    goal_id: &str,
    specs: &[CardSpec],
    replaced: &[String],
    base: Option<&Base>,
    now: f64,
) -> Result<IntakeResult, SessionError> {
    let mut goal = read::get_goal(conn, goal_id)?.ok_or(SessionError::NotFound)?;
    // Repair cards open a finished goal again ([`add_cards`]).
    if goal.state == "done"
        && v4::get_goal_v4_meta(conn, goal_id)?.is_some_and(|m| m.phase == "running")
    {
        "active".clone_into(&mut goal.state);
    }
    // Far above any stored id, so that a trial id names nothing.
    let mut next = 1_i64 << 60;
    run_intake(conn, &goal, specs, replaced, base, now, &mut |kind| {
        next += 1;
        let letter = if kind == Kind::Card { 'C' } else { 'L' };
        format!("{letter}{next}")
    })
    .map_err(map_store_err)
}

/// Whether `specs` are the cards of `plan`: the same slugs, each once, with the same kind and
/// dependencies.
fn same_cards(plan: &PlanPreview, specs: &[CardSpec]) -> bool {
    let by_slug: HashMap<&str, &CardSpec> = specs.iter().map(|s| (s.slug.as_str(), s)).collect();
    by_slug.len() == specs.len()
        && plan.cards.len() == specs.len()
        && plan.cards.iter().all(|pc| {
            by_slug
                .get(pc.slug.as_str())
                .is_some_and(|s| s.kind == pc.kind && s.depends_on == pc.depends_on)
        })
}

fn plan_cards_kv_key(goal_id: &str) -> String {
    format!("phase0:cards:{goal_id}")
}

pub(super) fn drop_plan_specs(tx: &Transaction<'_>, goal_id: &str) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM kv WHERE key = ?1",
        [&plan_cards_kv_key(goal_id)],
    )?;
    Ok(())
}

pub(crate) fn load_plan_specs(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<Vec<CardSpec>>, StoreError> {
    specs_from(read::kv_get(conn, &plan_cards_kv_key(goal_id))?)
}

/// The cards of a stored card file.
pub(crate) fn specs_from(stored: Option<Value>) -> Result<Option<Vec<CardSpec>>, StoreError> {
    let Some(stored) = stored else {
        return Ok(None);
    };
    let corrupt = StoreError::Invalid("corrupt plan card file");
    let Value::Array(cards) = stored else {
        return Err(corrupt);
    };
    cards
        .iter()
        .map(crate::manager::codec::spec_from_value)
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
        .map_err(|_| corrupt)
}

/// Load a [`Phase0Session`] for `goal_id`, attaching an optional pre-loaded `blueprint`.
///
/// # Errors
/// Returns [`SessionError`] on invalid `goal_id` or SQLite error.
pub fn load_session(
    conn: &Connection,
    goal_id: &str,
    blueprint: Option<Blueprint>,
) -> Result<Option<Phase0Session>, SessionError> {
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| SessionError::Invalid("invalid goal_id"))?;
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    let Some(goal) = read::get_goal(conn, goal_id)? else {
        return Ok(None);
    };
    let Some(meta) = v4::get_goal_v4_meta(conn, goal_id)? else {
        return Ok(None);
    };
    let Some(row) = v4::get_phase0_session(conn, goal_id)? else {
        return Ok(None);
    };
    let Some(mut session) = assemble_session(&goal.prompt, &meta, &row, blueprint) else {
        return Ok(None);
    };
    if session.blueprint.is_none() {
        session.playbook_guess = read::kv_get(conn, &guess_key(goal_id))?
            .and_then(|kept| serde_json::from_value(kept).ok());
    }
    session.waiting = drive::waiting(conn, goal_id, session.phase)?.map(|wait| wait.shown());
    if session.phase == GoalPhase::Blueprint && drive::empty_form(conn, goal_id)?.is_some() {
        session.failure = Some(drive::design_menu());
    }
    Ok(Some(session))
}

/// List all active Phase 0 sessions (`phase IN ('intake', 'questioning', 'blueprint', 'preparing',
/// 'prep_failed', 'planning', 'launching')`) for `Snapshot.phase0` projection.
///
/// # Errors
/// Propagates SQLite errors.
pub fn list_active_sessions(
    conn: &Connection,
    mut load_bp: impl FnMut(&str) -> Option<Blueprint>,
) -> Result<Vec<Phase0Session>, SessionError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    let goal_ids: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT g.id FROM goals g \
                 JOIN phase0_sessions s ON s.goal_id = g.id \
                 WHERE g.state = 'active' \
                   AND g.phase IN ('intake', 'questioning', 'blueprint', 'preparing', \
                                   'prep_failed', 'planning', 'launching') \
                 ORDER BY g.created_at ASC, g.id ASC",
            )
            .map_err(StoreError::Sqlite)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(StoreError::Sqlite)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::Sqlite)?
    };
    let mut out = Vec::with_capacity(goal_ids.len());
    for gid in goal_ids {
        let bp = load_bp(&gid);
        if let Some(session) = load_session(conn, &gid, bp)? {
            out.push(session);
        }
    }
    Ok(out)
}

fn assemble_session(
    prompt: &str,
    meta: &v4::GoalV4Meta,
    row: &Phase0SessionRow,
    blueprint: Option<Blueprint>,
) -> Option<Phase0Session> {
    let phase: GoalPhase = serde_json::from_value(Value::String(meta.phase.clone())).ok()?;
    let approval_mode: ApprovalMode = meta
        .approval_mode
        .as_deref()
        .and_then(|s| serde_json::from_value(Value::String(s.to_owned())).ok())
        .unwrap_or(ApprovalMode::ReviewImportant);
    let folder: FolderInfo = serde_json::from_value(row.folder.clone()).ok()?;
    let attachments: Vec<AttachmentRef> = row
        .attachments
        .iter()
        .map(|v| serde_json::from_value(v.clone()))
        .collect::<Result<_, _>>()
        .ok()?;
    let questions: Vec<Question> = row
        .questions
        .iter()
        .map(|v| serde_json::from_value(v.clone()))
        .collect::<Result<_, _>>()
        .ok()?;
    let prepare: Option<PrepareProgress> = row
        .prepare
        .as_ref()
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .ok()?;
    let plan: Option<PlanPreview> = row
        .plan
        .as_ref()
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .ok()?;
    let failure: Option<FailureMenu> = row
        .failure
        .as_ref()
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .ok()?;
    Some(Phase0Session {
        goal_id: row.goal_id.clone(),
        phase,
        input_text: DisplayText::new(prompt, TextOrigin::Human),
        attachments,
        folder,
        approval_mode,
        questions,
        blueprint,
        prepare,
        plan,
        countdown_deadline: row.countdown_deadline,
        failure,
        playbook_guess: None,
        waiting: None,
        running: None,
    })
}

/// What a goal of Screen 0 allows its cards, as a goal made any other way
/// ([`crate::model::Goal::new`]). With an empty list intake refuses every card that writes.
fn default_effects() -> Vec<String> {
    [Effect::Se0, Effect::Se1, Effect::Se2]
        .iter()
        .map(|e| e.as_str().to_owned())
        .collect()
}

pub(super) fn map_store_err(err: StoreError) -> SessionError {
    match err {
        StoreError::NotFound { .. } => SessionError::NotFound,
        StoreError::Invalid("wrong_phase") => SessionError::WrongPhase,
        StoreError::Invalid("plan_violations") => SessionError::PlanHasViolations,
        StoreError::Invalid("unknown_question") => SessionError::Invalid("unknown question_id"),
        StoreError::Invalid("missing_plan") => SessionError::Invalid("missing plan preview"),
        StoreError::Invalid(msg) => SessionError::Invalid(msg),
        other => SessionError::Store(other),
    }
}

pub(crate) fn is_valid_zone_id(zone_id: &str) -> bool {
    !zone_id.trim().is_empty()
        && zone_id.trim() == zone_id
        && !zone_id.chars().any(char::is_control)
}

pub(super) fn plan_bp_kv_key(goal_id: &str) -> String {
    format!("phase0:plan_bp:{goal_id}")
}

struct ConfirmedBlueprintRow {
    version: i64,
    hash: String,
    contracts_json: String,
}

fn latest_confirmed_blueprint_row(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<ConfirmedBlueprintRow>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT version, hash, contracts_json FROM blueprints \
         WHERE goal_id = ?1 \
           AND confirmed_at IS NOT NULL \
           AND confirmed_by IS NOT NULL \
           AND TRIM(confirmed_by) != '' \
         ORDER BY version DESC LIMIT 1",
    )?;
    let mut rows = stmt.query([goal_id])?;
    match rows.next()? {
        Some(row) => Ok(Some(ConfirmedBlueprintRow {
            version: row.get(0)?,
            hash: row.get(1)?,
            contracts_json: row.get(2)?,
        })),
        None => Ok(None),
    }
}

/// The version of the confirmed design that the goal's plan was made from. A plan stored without
/// it goes by the latest confirmed one, as its launch does.
pub(crate) fn plan_design_version(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<i64>, StoreError> {
    let recorded = read::kv_get(conn, &plan_bp_kv_key(goal_id))?;
    if let Some(version) = recorded.and_then(|r| r["version"].as_i64()) {
        return Ok(Some(version));
    }
    Ok(latest_confirmed_blueprint_row(conn, goal_id)?.map(|bp| bp.version))
}

/// Resolve `zone_id -> owns_paths` strictly from the goal's confirmed blueprint, rejecting
/// unconfirmed-only blueprints, mismatched plan/blueprint refs, duplicate or invalid blueprint
/// `zone_id`s, and unknown or invalid `PlanCard.zone_id`s while preserving normal zoneless cards.
pub(crate) fn resolve_confirmed_zone_owns(
    tx: &Transaction<'_>,
    goal_id: &str,
    plan_cards: &[orch_contract::PlanCard],
    require_plan_bp_match: bool,
) -> Result<Result<HashMap<String, Vec<String>>, &'static str>, StoreError> {
    let confirmed = latest_confirmed_blueprint_row(tx, goal_id)?;

    if require_plan_bp_match && let Some(recorded) = read::kv_get(tx, &plan_bp_kv_key(goal_id))? {
        match recorded {
            Value::Null => {
                if confirmed.is_some() {
                    return Ok(Err(
                        "plan preview does not match the latest confirmed blueprint",
                    ));
                }
            }
            Value::Object(map) => {
                let Some(expected_version) = map.get("version").and_then(Value::as_i64) else {
                    return Ok(Err("corrupt plan blueprint reference"));
                };
                let Some(expected_hash) = map.get("hash").and_then(Value::as_str) else {
                    return Ok(Err("corrupt plan blueprint reference"));
                };
                let Some(bp) = confirmed.as_ref() else {
                    return Ok(Err("plan preview references missing confirmed blueprint"));
                };
                if bp.version != expected_version || bp.hash != expected_hash {
                    return Ok(Err(
                        "plan preview does not match the latest confirmed blueprint",
                    ));
                }
            }
            _ => {
                return Ok(Err("corrupt plan blueprint reference"));
            }
        }
    }

    let has_zoned_cards = plan_cards.iter().any(|pc| pc.zone_id.is_some());

    let mut zone_owns: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(bp) = confirmed {
        let Ok(contracts) = serde_json::from_str::<Value>(&bp.contracts_json) else {
            return Ok(Err("corrupt confirmed blueprint contracts_json"));
        };
        let Some(work_val) = contracts.get("work") else {
            return Ok(Err("confirmed blueprint missing contracts.work"));
        };
        let Ok(work) = serde_json::from_value::<orch_contract::WorkPlan>(work_val.clone()) else {
            return Ok(Err("corrupt confirmed blueprint contracts.work"));
        };
        for zone in work.zones {
            if !is_valid_zone_id(&zone.zone_id) {
                return Ok(Err("confirmed blueprint contains invalid zone_id"));
            }
            if zone_owns.insert(zone.zone_id, zone.owns_paths).is_some() {
                return Ok(Err("confirmed blueprint contains duplicate zone_id"));
            }
        }
    } else if has_zoned_cards {
        return Ok(Err("confirmed blueprint required for zoned plan cards"));
    }

    for pc in plan_cards {
        if let Some(zone_id) = pc.zone_id.as_deref() {
            if !is_valid_zone_id(zone_id) {
                return Ok(Err("plan card has invalid zone_id"));
            }
            if !zone_owns.contains_key(zone_id) {
                return Ok(Err("plan card references unknown zone_id"));
            }
        }
    }

    Ok(Ok(zone_owns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{
        CardKind, EstimateTier, EtaEstimate, Milestone, PlanCard, PrepareStep, QuestionOption,
        QuestionTopic,
    };

    const NOW: f64 = 1_765_400_000.0;

    fn sample_folder(kind: FolderKind) -> FolderInfo {
        FolderInfo {
            path_display: "~/demo".into(),
            kind,
            default_branch: (kind == FolderKind::Git).then(|| "main".into()),
            dirty_files: None,
            manifests: Vec::new(),
            languages: Vec::new(),
        }
    }

    fn setup_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/src', '/tmp/can', 'main', ?1)",
                [NOW - 100.0],
            )?;
            Ok(())
        })
        .unwrap();
        (dir, conn)
    }

    fn sample_question(id: &str) -> Question {
        Question {
            question_id: id.into(),
            topic: QuestionTopic::Scope,
            prompt: DisplayText::new("Which storage format?", TextOrigin::Model),
            options: vec![
                QuestionOption {
                    n: 1,
                    text: DisplayText::new("SQLite", TextOrigin::Model),
                    recommended: true,
                },
                QuestionOption {
                    n: 2,
                    text: DisplayText::new("JSON file", TextOrigin::Model),
                    recommended: false,
                },
                QuestionOption {
                    n: 3,
                    text: DisplayText::new("In-memory", TextOrigin::Model),
                    recommended: false,
                },
            ],
            answer: None,
        }
    }

    fn sample_eta(stage: &str) -> EtaEstimate {
        EtaEstimate {
            stage: stage.into(),
            elapsed_s: 0,
            min_s: None,
            max_s: None,
            tier: Some(EstimateTier::Short),
            provisional: true,
            overrun_reason: None,
            from_history: false,
        }
    }

    #[test]
    fn playbook_auto_selection_respects_signals_and_empty_folder_rule() {
        let pick = |text: &str, attached: &[&str], folder| {
            let picked = select_playbook(text, attached, folder, false);
            (picked.playbook, picked.reason)
        };
        // Stack trace on Git repo -> Bugfix, but nothing is broken in an empty folder.
        let trace = ["Traceback (most recent call last):\n  File \"app.py\""];
        let (kind, reason) = pick("fix this crash", &trace, FolderKind::Git);
        assert_eq!(kind, PlaybookKind::Bugfix);
        assert_eq!(reason.key, MessageKey::PlaybookSignalStackTrace);
        let empty = pick("fix this crash", &trace, FolderKind::Empty);
        assert_eq!(empty.0, PlaybookKind::Feature);

        let words = |reason: MessageRef| {
            let shown = reason.text_args.get("words").map(|w| w.text.clone());
            (reason.key, shown.unwrap_or_default())
        };
        let hurry = MessageKey::PlaybookSignalHurryWords;
        let broken = MessageKey::PlaybookSignalErrorWords;
        for (text, kind, key, shown) in [
            (
                "weekend hackathon demo map app",
                PlaybookKind::Prototype,
                hurry,
                "hackathon, demo, weekend",
            ),
            (
                "해커톤에 낼 지도 앱, 빨리",
                PlaybookKind::Prototype,
                hurry,
                "해커톤, 빨리",
            ),
            (
                "일단 돌아가게만 해 줘",
                PlaybookKind::Prototype,
                hurry,
                "일단 돌아가게",
            ),
            ("로그인이 안 돼요", PlaybookKind::Bugfix, broken, "안 돼요"),
            (
                "화면이 깨져요. 에러도 나요",
                PlaybookKind::Bugfix,
                broken,
                "깨져, 에러",
            ),
            (
                "The page crashes after two errors",
                PlaybookKind::Bugfix,
                broken,
                "crash, error",
            ),
        ] {
            let (picked, reason) = pick(text, &[], FolderKind::Git);
            assert_eq!(picked, kind, "{text}");
            assert_eq!(words(reason), (key, shown.to_owned()), "{text}");
        }

        // What a person says of something that is broken, in the words they read as the reason.
        let trial =
            "할인 금액이 가끔 1원씩 틀리고, 빈 장바구니에서 오류가 나. 고치고 시험도 넣어줘.";
        for (text, shown) in [
            (trial, "오류, 틀리고"),
            ("저장 버튼에 버그가 있어", "버그"),
            ("이거 버그인 것 같아요. 확인해 주세요", "버그"),
            ("합계가 틀려요. 고쳐 주세요", "틀려요"),
            ("날짜를 바꾸면 합계가 틀리게 나와요", "틀리게 나와요"),
            ("날짜가 잘못 나와", "잘못 나와"),
            ("할인이 잘못 적용돼요", "잘못 적용돼요"),
            ("새로 만든 화면에서 오류 나요", "오류"),
            ("버그 신고 페이지가 안 열려. 고쳐줘", "안 열려"),
            ("알림이 동작하지 않아", "동작하지 않아"),
            // An error page that comes up is no page to build.
            ("에러 메시지가 나와요", "에러"),
            ("에러 화면이 떠요", "에러"),
            ("버튼을 누르면 에러 페이지로 넘어가요", "에러"),
            ("결제할 때 '오류가 발생했습니다'라고 나와요", "오류"),
            // What happens in a case, and not the case.
            ("저장할 때 에러가 나요", "에러"),
            ("저장 시 에러 발생", "에러"),
            ("에러가 나면 앱이 멈춰요", "멈춰요"),
            ("에러가 나요 저장하면", "에러"),
            ("로그인 에러", "에러"),
            // How it is to work is no wish for something new, and neither is one more test.
            ("로그인하면 에러 나요. 제대로 되게 만들어 주세요", "에러"),
            ("로그인 에러가 나. 에러 안 나게 만들어줘", "에러"),
            ("오류가 안 나게 만들어줘", "오류"),
            ("오류가 나지 않도록 해 주세요", "오류"),
            ("버그를 고치고 테스트를 추가해줘", "버그"),
            ("버그를 고치고 테스트 코드를 추가해줘", "버그"),
            ("버그 고치고 단위테스트를 추가해줘", "버그"),
            // A wish to repair it.
            ("에러가 뜨는 문제를 해결해줘", "에러"),
            ("오류 나는 부분 수정해줘", "오류"),
            ("이 버그 좀 고쳐주면 좋겠어", "버그"),
            ("오류를 고쳐 주시면 감사하겠습니다", "오류"),
            ("버그 수정", "버그"),
        ] {
            let (picked, reason) = pick(text, &[], FolderKind::Git);
            assert_eq!(picked, PlaybookKind::Bugfix, "{text}");
            assert_eq!(words(reason), (broken, shown.to_owned()), "{text}");
        }
        // The same words name things to build, say what a program is to do in a case, and stand
        // beside a wish for something new. None of it says that something is broken.
        for text in [
            "오류 처리 화면을 만들어줘",
            "오류 처리 화면이 필요해",
            "버그 추적 앱을 만들어줘",
            "에러 페이지를 만들어 주세요",
            "버그 신고 버튼을 메뉴에 넣어줘",
            "버그 목록을 CSV로 내려받게 해줘",
            "에러 로그를 파일에 남겨줘",
            "오류나 경고를 보여줘",
            "디버그 모드를 켜고 끌 수 있게 해줘",
            "틀린 문제를 다시 보여 주는 앱",
            "답이 틀리면 다시 묻는 퀴즈",
            "맞춤법을 고쳐 주는 도구",
            "맞춤법 오류를 고쳐 주는 도구",
            "글 고쳐 쓰기 기능을 추가해줘",
            "잘못 보낸 메시지를 취소하는 기능",
            "잘못된 비밀번호면 안내해 줘",
            "오류가 나면 알려 주는 봇을 만들어줘",
            "버그 없이 빠르게 돌게 해줘",
            "버그를 고치고 새 화면도 만들어줘",
            "비밀번호가 틀리면 오류를 보여줘",
            "비밀번호가 틀렸다고 알려줘",
            "비밀번호를 틀리게 입력하면 계정을 잠가줘",
            "답이 틀렸을 때 해설을 보여줘",
            "로그인 실패 시 오류를 보여줘",
            "로그인 실패 시 오류",
            "오류 발생 시 알림을 보내줘",
            "오류가 나면 관리자에게 메일을 보내줘",
            "오류가 나도 화면이 멈추지 않게 해줘",
            "오류가 났는지 매일 확인해서 알려줘",
            "오류가 있는 줄을 빨갛게 표시해줘",
            "저장할 때 에러가 나면 다시 시도하게 해줘",
            "입력이 비어 있으면 \"오류가 발생했습니다\"라고 보여줘",
            // An edit, as long as nothing says that it was wrong.
            "버튼 색을 파란색으로 고쳐줘",
            "README 문구를 고쳐줘",
            "오류 문구를 고쳐줘",
        ] {
            let (picked, reason) = pick(text, &[], FolderKind::Git);
            assert_eq!(picked, PlaybookKind::Feature, "{text}");
            assert_eq!(reason.key, MessageKey::PlaybookSignalNone, "{text}");
        }
        // A document that is attached describes; only the person's own words complain.
        let rules = ["입력이 틀려도 오류가 나지 않는다"];
        let (picked, _) = pick("이 문서대로 해줘", &rules, FolderKind::Git);
        assert_eq!(picked, PlaybookKind::Feature);

        // A word inside another word says nothing, and nothing is chosen that has no backend.
        for text in [
            "add user profile settings",
            "A debugger for democracy fixtures",
            "refactor dead code",
            "optimize the accuracy",
        ] {
            let (picked, reason) = pick(text, &[], FolderKind::Git);
            assert_eq!(picked, PlaybookKind::Feature, "{text}");
            assert_eq!(reason.key, MessageKey::PlaybookSignalNone);
        }
    }

    #[test]
    fn a_blueprint_opened_again_after_its_confirmation_can_be_confirmed_again() {
        let (dir, mut conn) = setup_db();
        let req = StartSessionRequest {
            repo_id: "R1",
            text: "Add a login page",
            attachments: &[],
            folder: sample_folder(FolderKind::Git),
            approval_mode: ApprovalMode::ReviewImportant,
            has_failing_tests: false,
        };
        let (started, _) = start_session(&mut conn, dir.path(), &req, NOW).unwrap();
        let goal = started.goal_id;
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &goal,
                1,
                "sha256:bp-1",
                vec![("z1", vec!["src/**"])],
                Some(NOW + 1.0),
            )?;
            v4::set_goal_phase(tx, &goal, "prep_failed", NOW + 2.0)
        })
        .unwrap();

        let session = prepare_back_to_blueprint(&mut conn, &goal, NOW + 3.0).unwrap();
        assert_eq!(session.phase, GoalPhase::Blueprint);
        let open = v4::latest_blueprint(&conn, &goal).unwrap().unwrap();
        assert_eq!((open.version, open.confirmed_at), (2, None));
        assert_eq!(open.hash, "sha256:bp-1", "the content is the same");
        // The version that was confirmed stays as it was.
        let first = v4::get_blueprint(&conn, &goal, 1).unwrap().unwrap();
        assert_eq!(first.confirmed_at, Some(NOW + 1.0));

        // Going back again from an open version makes no other.
        orch_store::write(&mut conn, |tx| {
            v4::set_goal_phase(tx, &goal, "prep_failed", NOW + 4.0)
        })
        .unwrap();
        prepare_back_to_blueprint(&mut conn, &goal, NOW + 5.0).unwrap();
        let open = v4::latest_blueprint(&conn, &goal).unwrap().unwrap();
        assert_eq!(open.version, 2);
    }

    #[test]
    fn screen0_to_screen3_session_lifecycle_redacts_attachments_and_promotes_pins_on_launch() {
        let (dir, mut conn) = setup_db();
        let req = StartSessionRequest {
            repo_id: "R1",
            text: "Build a quick hackathon CLI demo",
            attachments: &[AttachmentIn {
                name: "spec.md".into(),
                text: "API key sk-ant-api03-AAAAAAAAAAAAAAAAAAAA\nCLI spec".into(),
            }],
            folder: sample_folder(FolderKind::Empty),
            approval_mode: ApprovalMode::ReviewImportant,
            has_failing_tests: false,
        };
        let (started, selection) = start_session(&mut conn, dir.path(), &req, NOW).unwrap();
        assert_eq!(started.phase, GoalPhase::Intake);
        assert_eq!(selection.playbook, PlaybookKind::Prototype);
        assert_eq!(started.attachments.len(), 1);

        // Attachment file exists on disk with secrets redacted and 0600 permissions.
        let att_path = dir
            .path()
            .join("attachments")
            .join(&started.goal_id)
            .join(&started.attachments[0].sha256);
        let stored_body = fs::read_to_string(&att_path).unwrap();
        assert!(!stored_body.contains("sk-ant-api03-AAAAAAAAAAAAAAAAAAAA"));
        assert!(stored_body.contains("CLI spec"));

        // Set 2 questions -> phase moves to Questioning.
        let q_sess = set_questions(
            &mut conn,
            &started.goal_id,
            vec![sample_question("q1"), sample_question("q2")],
            NOW + 1.0,
        )
        .unwrap();
        assert_eq!(q_sess.phase, GoalPhase::Questioning);
        let guess = q_sess.playbook_guess.expect("the first guess");
        assert_eq!(
            (guess.playbook, guess.reason),
            (selection.playbook, selection.reason)
        );

        // Answer only q1, then finish_questions -> q2 auto-filled with AiDecide, phase -> Blueprint.
        let ans_sess = answer_question(
            &mut conn,
            &started.goal_id,
            "q1",
            AnswerChoice::Opt1,
            None,
            NOW + 2.0,
        )
        .unwrap();
        assert_eq!(
            ans_sess.questions[0].answer.as_ref().map(|a| a.choice),
            Some(AnswerChoice::Opt1)
        );
        let bp_sess = finish_questions(&mut conn, &started.goal_id, NOW + 3.0).unwrap();
        assert_eq!(bp_sess.phase, GoalPhase::Blueprint);
        assert_eq!(
            bp_sess.questions[1].answer.as_ref().map(|a| a.choice),
            Some(AnswerChoice::AiDecide)
        );

        // Move through Preparing -> PrepFailed -> Retry -> Planning.
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &started.goal_id,
                1,
                "sha256:bp-lifecycle-v1",
                vec![("z1", vec!["src/**"])],
                Some(NOW + 3.5),
            )?;
            v4::set_goal_phase(tx, &started.goal_id, "preparing", NOW + 4.0)
        })
        .unwrap();
        let failed = update_prepare(
            &mut conn,
            &started.goal_id,
            &PrepareProgress {
                steps: vec![
                    (PrepareStep::Canonical, StepStatus::Ok),
                    (PrepareStep::Environment, StepStatus::Failed),
                ],
                failed_detail: None,
                log_tail: Vec::new(),
                skipped_detail: None,
                suites_left_out: None,
            },
            None,
            NOW + 5.0,
        )
        .unwrap();
        assert_eq!(failed.phase, GoalPhase::PrepFailed);
        let retried = prepare_retry(&mut conn, &started.goal_id, NOW + 6.0).unwrap();
        assert_eq!(retried.phase, GoalPhase::Preparing);
        let planning = update_prepare(
            &mut conn,
            &started.goal_id,
            &PrepareProgress {
                steps: vec![
                    (PrepareStep::Canonical, StepStatus::Ok),
                    (PrepareStep::Environment, StepStatus::Ok),
                ],
                failed_detail: None,
                log_tail: Vec::new(),
                skipped_detail: None,
                suites_left_out: None,
            },
            None,
            NOW + 7.0,
        )
        .unwrap();
        assert_eq!(planning.phase, GoalPhase::Planning);

        // Pin a preview card offering before set_plan_preview; stale pin gets pruned.
        orch_store::write(&mut conn, |tx| {
            v4::set_phase0_pin(
                tx,
                &started.goal_id,
                "core-cli",
                Some("claude-sonnet"),
                NOW + 7.5,
            )?;
            v4::set_phase0_pin(
                tx,
                &started.goal_id,
                "removed-slug",
                Some("gemini-pro"),
                NOW + 7.5,
            )
        })
        .unwrap();

        let plan = PlanPreview {
            cards: vec![
                PlanCard {
                    card_id: None,
                    slug: "core-cli".into(),
                    title: DisplayText::new("Core CLI", TextOrigin::Model),
                    kind: CardKind::Build,
                    milestone: Milestone::M1,
                    zone_id: Some("z1".into()),
                    depends_on: Vec::new(),
                    playbook: PlaybookKind::Prototype,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
                PlanCard {
                    card_id: None,
                    slug: "cli-tests".into(),
                    title: DisplayText::new("CLI tests", TextOrigin::Model),
                    kind: CardKind::Test,
                    milestone: Milestone::M1,
                    zone_id: Some("z1".into()),
                    depends_on: vec!["core-cli".into()],
                    playbook: PlaybookKind::Prototype,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
            ],
            review_rounds: 1,
            violations: Vec::new(),
            m1_eta: sample_eta("m1"),
            total_eta: sample_eta("total"),
            limit_safety: LimitSafety::MaySpillApi,
            one_way: None,
        };
        // MaySpillApi automatically pauses countdown even when a deadline is passed.
        let launching = set_plan_preview(
            &mut conn,
            &started.goal_id,
            &plan,
            None,
            Some(NOW + 30.0),
            NOW + 8.0,
        )
        .unwrap();
        assert_eq!(launching.phase, GoalPhase::Launching);
        assert_eq!(launching.countdown_deadline, None);

        // Active sessions list includes this launching session.
        let active = list_active_sessions(&conn, |_| None).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].goal_id, started.goal_id);

        // LaunchNow materializes cards with resolved depends_on + promoted pinned_offering!
        let launched =
            launch_goal(&mut conn, &started.goal_id, LaunchMode::Now, NOW + 9.0).unwrap();
        assert_eq!(launched.phase, GoalPhase::Running);
        assert_eq!(launched.created_card_ids.len(), 2);
        assert_eq!(launched.promoted_pins, 1);

        let pinned: Option<String> = conn
            .query_row(
                "SELECT pinned_offering FROM cards WHERE goal_id = ?1 AND slug = 'core-cli'",
                [&started.goal_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pinned.as_deref(), Some("claude-sonnet"));

        let deps = read::card_dependencies(&conn, &launched.created_card_ids[1]).unwrap();
        assert_eq!(deps, vec![launched.created_card_ids[0].clone()]);

        // Both launched cards decode cleanly through manager::codec::card_from_row with preserved deps.
        for cid in &launched.created_card_ids {
            let row = read::get_card(&conn, cid).unwrap().unwrap();
            let decoded = crate::manager::codec::card_from_row(&row)
                .unwrap_or_else(|e| panic!("card {cid} must decode via card_from_row: {e}"));
            assert_eq!(decoded.id, *cid);
        }
        let first_row = read::get_card(&conn, &launched.created_card_ids[0])
            .unwrap()
            .unwrap();
        let second_row = read::get_card(&conn, &launched.created_card_ids[1])
            .unwrap()
            .unwrap();
        assert_eq!(first_row.state, "ready");
        assert_eq!(second_row.state, "waiting");
        let mut first_card = crate::manager::codec::card_from_row(&first_row).unwrap();
        let second_card = crate::manager::codec::card_from_row(&second_row).unwrap();
        assert_eq!(
            second_card.spec.depends_on,
            vec![launched.created_card_ids[0].clone()]
        );
        assert!(
            !crate::manager::rules::deps_ready(
                &second_card,
                &[first_card.clone(), second_card.clone()]
            ),
            "dependent card must remain blocked before prerequisite merges"
        );
        first_card.state = crate::model::CardState::Merged;
        assert!(
            crate::manager::rules::deps_ready(&second_card, &[first_card, second_card.clone()]),
            "dependent card must become schedulable once prerequisite card ID merges"
        );

        // Active Phase 0 sessions list is now empty because goal moved to Running.
        assert!(list_active_sessions(&conn, |_| None).unwrap().is_empty());
    }

    /// The card file of a small plan: one build card, its test card and the end-to-end card.
    fn plan_with_specs() -> (PlanPreview, Vec<CardSpec>) {
        use crate::model::{Acceptance, DoneCriterion, Expect};
        let criterion = |path: &str| DoneCriterion {
            runner: "pytest".into(),
            argv: vec!["python".into(), "-m".into(), "pytest".into(), path.into()],
            expect: Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        };
        let card = |slug: &str, kind, owns: &str, deps: &[&str], test: &str, accept: &str| {
            let mut s = CardSpec::new(slug, kind, slug, &format!("Do the work of {slug}."));
            s.owns_paths = vec![owns.into()];
            s.depends_on = deps.iter().map(|d| (*d).to_owned()).collect();
            s.acceptance = Some(Acceptance {
                card: accept.into(),
                paths: vec![test.into()],
                test_ids: vec![format!("{test}::test_it")],
            });
            s.done_criteria = vec![criterion(test)];
            s
        };
        let (core_t, e2e_t) = ("tests/test_core.py", "tests/test_e2e.py");
        let mut e2e = card("e2e", CardKind::Test, e2e_t, &["core"], e2e_t, "e2e");
        e2e.end_to_end = true;
        let specs = vec![
            card(
                "core-tests",
                CardKind::Test,
                core_t,
                &[],
                core_t,
                "core-tests",
            ),
            card(
                "core",
                CardKind::Build,
                "src/app/**",
                &[],
                core_t,
                "core-tests",
            ),
            e2e,
        ];
        let cards = specs
            .iter()
            .map(|s| PlanCard {
                card_id: None,
                slug: s.slug.clone(),
                title: DisplayText::new(&s.title, TextOrigin::Model),
                kind: s.kind,
                milestone: Milestone::M1,
                zone_id: Some("z1".into()),
                depends_on: s.depends_on.clone(),
                playbook: PlaybookKind::Feature,
                arena: false,
                requirement_ids: None,
                difficulty: None,
                route: None,
                model: None,
                skills: None,
                notes: None,
            })
            .collect();
        let plan = PlanPreview {
            cards,
            review_rounds: 1,
            violations: Vec::new(),
            m1_eta: sample_eta("m1"),
            total_eta: sample_eta("total"),
            limit_safety: LimitSafety::Ok,
            one_way: None,
        };
        (plan, specs)
    }

    fn planning_goal(dir: &Path, conn: &mut Connection) -> String {
        let (started, _) = start_session(
            conn,
            dir,
            &StartSessionRequest {
                repo_id: "R1",
                text: "build cli",
                attachments: &[],
                folder: sample_folder(FolderKind::Git),
                approval_mode: ApprovalMode::ReviewImportant,
                has_failing_tests: false,
            },
            NOW,
        )
        .unwrap();
        orch_store::write(conn, |tx| {
            insert_test_blueprint(
                tx,
                &started.goal_id,
                1,
                "sha256:bp-specs",
                vec![("z1", vec!["src/**"])],
                Some(NOW + 0.25),
            )?;
            v4::set_goal_phase(tx, &started.goal_id, "planning", NOW + 0.5)
        })
        .unwrap();
        started.goal_id
    }

    #[test]
    fn launch_uses_the_card_file_the_plan_was_made_from() {
        let (dir, mut conn) = setup_db();
        let goal = planning_goal(dir.path(), &mut conn);
        let (plan, specs) = plan_with_specs();
        set_plan_preview_with_specs(&mut conn, &goal, &plan, Some(&specs), None, None, NOW + 1.0)
            .unwrap();
        let out = launch_goal(&mut conn, &goal, LaunchMode::Now, NOW + 2.0).unwrap();
        let cards: Vec<_> = out
            .created_card_ids
            .iter()
            .map(|id| {
                let row = read::get_card(&conn, id).unwrap().unwrap();
                crate::manager::codec::card_from_row(&row).unwrap()
            })
            .collect();
        let slugs: Vec<_> = cards.iter().map(|c| c.spec.slug.as_str()).collect();
        assert_eq!(slugs, ["core-tests", "core", "e2e"]);
        let core = &cards[1];
        assert_eq!(core.spec.instructions, "Do the work of core.");
        assert_eq!(core.spec.owns_paths, ["src/app/**"]);
        assert_eq!(core.spec.acceptance.as_ref().unwrap().card, cards[0].id);
        assert_eq!(cards[0].spec.acceptance.as_ref().unwrap().card, cards[0].id);
        assert!(cards[2].spec.end_to_end);
        assert_eq!(cards[2].spec.depends_on, std::slice::from_ref(&core.id));
        // The build card waits for its tests, although it names no dependency.
        assert!(!crate::manager::rules::deps_ready(core, &cards));
        let zone: String = conn
            .query_row("SELECT zone_id FROM cards WHERE id = ?1", [&core.id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(zone, "z1");
        assert!(load_plan_specs(&conn, &goal).unwrap().is_none());
    }

    #[test]
    fn a_card_file_intake_refuses_launches_nothing() {
        let (dir, mut conn) = setup_db();
        let goal = planning_goal(dir.path(), &mut conn);
        let (plan, mut specs) = plan_with_specs();
        specs[1].acceptance = None;
        set_plan_preview_with_specs(&mut conn, &goal, &plan, Some(&specs), None, None, NOW + 1.0)
            .unwrap();
        assert!(launch_goal(&mut conn, &goal, LaunchMode::Now, NOW + 2.0).is_err());
        let filter = read::CardFilter {
            goal_id: Some(&goal),
            ..read::CardFilter::default()
        };
        assert!(read::list_cards(&conn, filter).unwrap().is_empty());
        let meta = v4::get_goal_v4_meta(&conn, &goal).unwrap().unwrap();
        assert_eq!(meta.phase, "launching");
        // Another card file than the preview's is refused before it is stored.
        specs.pop();
        assert!(
            set_plan_preview_with_specs(
                &mut conn,
                &goal,
                &plan,
                Some(&specs),
                None,
                None,
                NOW + 3.0
            )
            .is_err()
        );
    }

    #[test]
    fn launch_goal_rejects_unknown_depends_on_slug_before_creating_cards() {
        let (dir, mut conn) = setup_db();
        let (started, _) = start_session(
            &mut conn,
            dir.path(),
            &StartSessionRequest {
                repo_id: "R1",
                text: "build cli",
                attachments: &[],
                folder: sample_folder(FolderKind::Git),
                approval_mode: ApprovalMode::ReviewImportant,
                has_failing_tests: false,
            },
            NOW,
        )
        .unwrap();
        let bad_plan = PlanPreview {
            cards: vec![PlanCard {
                card_id: None,
                slug: "cli-tests".into(),
                title: DisplayText::new("CLI tests", TextOrigin::Model),
                kind: CardKind::Test,
                milestone: Milestone::M1,
                zone_id: Some("z1".into()),
                depends_on: vec!["nonexistent-slug".into()],
                playbook: PlaybookKind::Feature,
                arena: false,
                requirement_ids: None,
                difficulty: None,
                route: None,
                model: None,
                skills: None,
                notes: None,
            }],
            review_rounds: 1,
            violations: Vec::new(),
            m1_eta: sample_eta("m1"),
            total_eta: sample_eta("total"),
            limit_safety: LimitSafety::MaySpillApi,
            one_way: None,
        };
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &started.goal_id,
                1,
                "sha256:bp-deps-v1",
                vec![("z1", vec!["src/**"])],
                Some(NOW + 0.25),
            )?;
            v4::set_goal_phase(tx, &started.goal_id, "planning", NOW + 0.5)
        })
        .unwrap();
        set_plan_preview(
            &mut conn,
            &started.goal_id,
            &bad_plan,
            None,
            None,
            NOW + 1.0,
        )
        .unwrap();
        let err = launch_goal(&mut conn, &started.goal_id, LaunchMode::Now, NOW + 2.0);
        assert!(err.is_err());
        let cards = read::list_cards(
            &conn,
            read::CardFilter {
                goal_id: Some(&started.goal_id),
                ..read::CardFilter::default()
            },
        )
        .unwrap();
        assert!(
            cards.is_empty(),
            "invalid depends_on must create zero cards"
        );
    }

    #[test]
    fn launch_goal_rejects_dependency_cycles_and_accepts_later_prerequisites() {
        let (dir, mut conn) = setup_db();
        let (started, _) = start_session(
            &mut conn,
            dir.path(),
            &StartSessionRequest {
                repo_id: "R1",
                text: "build cli",
                attachments: &[],
                folder: sample_folder(FolderKind::Git),
                approval_mode: ApprovalMode::ReviewImportant,
                has_failing_tests: false,
            },
            NOW,
        )
        .unwrap();
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &started.goal_id,
                1,
                "sha256:bp-cycle-v1",
                vec![("z1", vec!["src/**"])],
                Some(NOW + 0.25),
            )?;
            v4::set_goal_phase(tx, &started.goal_id, "planning", NOW + 0.5)
        })
        .unwrap();

        // 1. Two-card mutual dependency cycle (cli-tests -> other -> cli-tests) must fail
        // with 0 issued cards and preserve goal phase = launching.
        let cyclic_plan = PlanPreview {
            cards: vec![
                PlanCard {
                    card_id: None,
                    slug: "cli-tests".into(),
                    title: DisplayText::new("CLI tests", TextOrigin::Model),
                    kind: CardKind::Test,
                    milestone: Milestone::M1,
                    zone_id: Some("z1".into()),
                    depends_on: vec!["other".into()],
                    playbook: PlaybookKind::Feature,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
                PlanCard {
                    card_id: None,
                    slug: "other".into(),
                    title: DisplayText::new("Other", TextOrigin::Model),
                    kind: CardKind::Build,
                    milestone: Milestone::M1,
                    zone_id: Some("z1".into()),
                    depends_on: vec!["cli-tests".into()],
                    playbook: PlaybookKind::Feature,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
            ],
            review_rounds: 1,
            violations: Vec::new(),
            m1_eta: sample_eta("m1"),
            total_eta: sample_eta("total"),
            limit_safety: LimitSafety::MaySpillApi,
            one_way: None,
        };
        set_plan_preview(
            &mut conn,
            &started.goal_id,
            &cyclic_plan,
            None,
            None,
            NOW + 1.0,
        )
        .unwrap();
        assert!(launch_goal(&mut conn, &started.goal_id, LaunchMode::Now, NOW + 2.0).is_err());
        let cards_after_cycle = read::list_cards(
            &conn,
            read::CardFilter {
                goal_id: Some(&started.goal_id),
                ..read::CardFilter::default()
            },
        )
        .unwrap();
        assert!(cards_after_cycle.is_empty(), "cycle must issue zero cards");
        let phase_after_cycle: String = conn
            .query_row(
                "SELECT phase FROM goals WHERE id = ?1",
                [&started.goal_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phase_after_cycle, "launching");

        // 2. Valid acyclic plan where prerequisite appears LATER in plan.cards launches cleanly.
        let reverse_order_plan = PlanPreview {
            cards: vec![
                PlanCard {
                    card_id: None,
                    slug: "cli-tests".into(),
                    title: DisplayText::new("CLI tests", TextOrigin::Model),
                    kind: CardKind::Test,
                    milestone: Milestone::M1,
                    zone_id: Some("z1".into()),
                    depends_on: vec!["core-cli".into()],
                    playbook: PlaybookKind::Feature,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
                PlanCard {
                    card_id: None,
                    slug: "core-cli".into(),
                    title: DisplayText::new("Core CLI", TextOrigin::Model),
                    kind: CardKind::Build,
                    milestone: Milestone::M1,
                    zone_id: Some("z1".into()),
                    depends_on: Vec::new(),
                    playbook: PlaybookKind::Feature,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
            ],
            review_rounds: 1,
            violations: Vec::new(),
            m1_eta: sample_eta("m1"),
            total_eta: sample_eta("total"),
            limit_safety: LimitSafety::MaySpillApi,
            one_way: None,
        };
        set_plan_preview(
            &mut conn,
            &started.goal_id,
            &reverse_order_plan,
            None,
            None,
            NOW + 3.0,
        )
        .unwrap();
        let launched =
            launch_goal(&mut conn, &started.goal_id, LaunchMode::Now, NOW + 4.0).unwrap();
        assert_eq!(launched.phase, GoalPhase::Running);
        assert_eq!(launched.created_card_ids.len(), 2);
        let test_deps = read::card_dependencies(&conn, &launched.created_card_ids[0]).unwrap();
        assert_eq!(test_deps, vec![launched.created_card_ids[1].clone()]);
    }

    #[test]
    fn refused_folder_is_rejected_and_cancel_transitions_phase_to_cancelled() {
        let (dir, mut conn) = setup_db();
        let bad_req = StartSessionRequest {
            repo_id: "R1",
            text: "demo",
            attachments: &[],
            folder: sample_folder(FolderKind::Refused),
            approval_mode: ApprovalMode::ReviewImportant,
            has_failing_tests: false,
        };
        assert!(matches!(
            start_session(&mut conn, dir.path(), &bad_req, NOW),
            Err(SessionError::FolderRefused)
        ));

        let ok_req = StartSessionRequest {
            folder: sample_folder(FolderKind::Git),
            ..bad_req
        };
        let (sess, _) = start_session(&mut conn, dir.path(), &ok_req, NOW).unwrap();
        cancel_session(&mut conn, &sess.goal_id, NOW + 1.0).unwrap();
        let goal = read::get_goal(&conn, &sess.goal_id).unwrap().unwrap();
        assert_eq!(goal.state, "cancelled");
        assert!(list_active_sessions(&conn, |_| None).unwrap().is_empty());
    }

    #[test]
    fn launch_goal_propagates_blueprint_zone_owns_paths_to_lineage_and_card_spec() {
        let (dir, mut conn) = setup_db();
        let req = StartSessionRequest {
            repo_id: "R1",
            text: "Build hello module",
            attachments: &[],
            folder: sample_folder(FolderKind::Git),
            approval_mode: ApprovalMode::ReviewImportant,
            has_failing_tests: false,
        };
        let (started, _) = start_session(&mut conn, dir.path(), &req, NOW).unwrap();
        orch_store::write(&mut conn, |tx| {
            let work_plan = orch_contract::WorkPlan {
                zones: vec![orch_contract::WorkZone {
                    zone_id: "z1".to_owned(),
                    name: DisplayText::new("Core", TextOrigin::Model),
                    owns_paths: vec!["src/**".to_owned(), "README.md".to_owned()],
                }],
                milestones: Vec::new(),
                landing: orch_contract::LandingPlan {
                    target: orch_contract::LandingTarget::Branch,
                    branch: "orch/G1".to_owned(),
                    remote: None,
                    auto_apply: false,
                    available: vec![orch_contract::LandingTarget::Branch],
                    remote_public: None,
                },
                limits: orch_contract::LimitPlan {
                    preset: orch_contract::LimitPreset::Reserve20,
                    human_reserve_pct: 20,
                    allow_api_fallback: false,
                    time_box_min: None,
                },
            };
            let contracts = serde_json::json!({
                "work": serde_json::to_value(&work_plan).unwrap()
            });
            v4::insert_blueprint(
                tx,
                &v4::BlueprintRow {
                    goal_id: started.goal_id.clone(),
                    version: 1,
                    hash: "sha256:bp-test".to_owned(),
                    form: "cli".to_owned(),
                    form_label: None,
                    approval_mode: "review_important".to_owned(),
                    summary: serde_json::json!({}),
                    contracts,
                    skeleton: Vec::new(),
                    field_origins: BTreeMap::new(),
                    quality: serde_json::json!({}),
                    violations: Vec::new(),
                    applied_skills: Vec::new(),
                    origin: "ai".to_owned(),
                    made_by: None,
                    confirmed_at: Some(NOW + 0.5),
                    confirmed_by: Some("human".to_owned()),
                    created_at: NOW + 0.5,
                },
            )?;
            v4::set_goal_phase(tx, &started.goal_id, "planning", NOW + 1.0)
        })
        .unwrap();

        let plan = PlanPreview {
            cards: vec![
                PlanCard {
                    card_id: None,
                    slug: "zoned".into(),
                    title: DisplayText::new("Zoned card", TextOrigin::Model),
                    kind: CardKind::Chore,
                    milestone: Milestone::M1,
                    zone_id: Some("z1".into()),
                    depends_on: Vec::new(),
                    playbook: PlaybookKind::Feature,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
                PlanCard {
                    card_id: None,
                    slug: "unzoned".into(),
                    title: DisplayText::new("Unzoned card", TextOrigin::Model),
                    kind: CardKind::Chore,
                    milestone: Milestone::M1,
                    zone_id: None,
                    depends_on: Vec::new(),
                    playbook: PlaybookKind::Feature,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
            ],
            review_rounds: 1,
            violations: Vec::new(),
            m1_eta: sample_eta("m1"),
            total_eta: sample_eta("total"),
            limit_safety: LimitSafety::Ok,
            one_way: None,
        };
        set_plan_preview(&mut conn, &started.goal_id, &plan, None, None, NOW + 2.0).unwrap();
        let launched =
            launch_goal(&mut conn, &started.goal_id, LaunchMode::Now, NOW + 3.0).unwrap();
        assert_eq!(launched.created_card_ids.len(), 2);

        let zoned_card = read::get_card(&conn, &launched.created_card_ids[0])
            .unwrap()
            .unwrap();
        let zoned_spec = crate::manager::codec::spec_from_value(&zoned_card.spec).unwrap();
        assert_eq!(zoned_spec.owns_paths, vec!["src/**", "README.md"]);
        let zoned_lineage = read::get_lineage(&conn, &zoned_card.lineage_id)
            .unwrap()
            .unwrap();
        assert_eq!(zoned_lineage.owns_paths, vec!["src/**", "README.md"]);

        let unzoned_card = read::get_card(&conn, &launched.created_card_ids[1])
            .unwrap()
            .unwrap();
        let unzoned_spec = crate::manager::codec::spec_from_value(&unzoned_card.spec).unwrap();
        assert!(unzoned_spec.owns_paths.is_empty());
        let unzoned_lineage = read::get_lineage(&conn, &unzoned_card.lineage_id)
            .unwrap()
            .unwrap();
        assert!(unzoned_lineage.owns_paths.is_empty());
    }

    fn insert_test_blueprint(
        tx: &Transaction<'_>,
        goal_id: &str,
        version: i64,
        hash: &str,
        zones: Vec<(&str, Vec<&str>)>,
        confirmed_at: Option<f64>,
    ) -> Result<(), StoreError> {
        let work_plan = orch_contract::WorkPlan {
            zones: zones
                .into_iter()
                .map(|(zone_id, paths)| orch_contract::WorkZone {
                    zone_id: zone_id.to_owned(),
                    name: DisplayText::new(zone_id, TextOrigin::Model),
                    owns_paths: paths.into_iter().map(str::to_owned).collect(),
                })
                .collect(),
            milestones: Vec::new(),
            landing: orch_contract::LandingPlan {
                target: orch_contract::LandingTarget::Branch,
                branch: format!("orch/{goal_id}"),
                remote: None,
                auto_apply: false,
                available: vec![orch_contract::LandingTarget::Branch],
                remote_public: None,
            },
            limits: orch_contract::LimitPlan {
                preset: orch_contract::LimitPreset::Reserve20,
                human_reserve_pct: 20,
                allow_api_fallback: false,
                time_box_min: None,
            },
        };
        let contracts = serde_json::json!({
            "work": serde_json::to_value(&work_plan).unwrap()
        });
        v4::insert_blueprint(
            tx,
            &v4::BlueprintRow {
                goal_id: goal_id.to_owned(),
                version,
                hash: hash.to_owned(),
                form: "cli".to_owned(),
                form_label: None,
                approval_mode: "review_important".to_owned(),
                summary: serde_json::json!({}),
                contracts,
                skeleton: Vec::new(),
                field_origins: BTreeMap::new(),
                quality: serde_json::json!({}),
                violations: Vec::new(),
                applied_skills: Vec::new(),
                origin: "ai".to_owned(),
                made_by: None,
                confirmed_at,
                confirmed_by: confirmed_at.map(|_| "human".to_owned()),
                created_at: confirmed_at.unwrap_or(NOW + 0.5),
            },
        )
    }

    fn sample_single_card_plan(slug: &str, zone_id: Option<&str>) -> PlanPreview {
        PlanPreview {
            cards: vec![PlanCard {
                card_id: None,
                slug: slug.to_owned(),
                title: DisplayText::new(slug, TextOrigin::Model),
                kind: CardKind::Chore,
                milestone: Milestone::M1,
                zone_id: zone_id.map(str::to_owned),
                depends_on: Vec::new(),
                playbook: PlaybookKind::Feature,
                arena: false,
                requirement_ids: None,
                difficulty: None,
                route: None,
                model: None,
                skills: None,
                notes: None,
            }],
            review_rounds: 1,
            violations: Vec::new(),
            m1_eta: sample_eta("m1"),
            total_eta: sample_eta("total"),
            limit_safety: LimitSafety::Ok,
            one_way: None,
        }
    }

    #[test]
    fn launch_goal_uses_confirmed_blueprint_ignoring_later_unconfirmed_version() {
        let (dir, mut conn) = setup_db();
        let (started, _) = start_session(
            &mut conn,
            dir.path(),
            &StartSessionRequest {
                repo_id: "R1",
                text: "Confirmed blueprint precedence",
                attachments: &[],
                folder: sample_folder(FolderKind::Git),
                approval_mode: ApprovalMode::ReviewImportant,
                has_failing_tests: false,
            },
            NOW,
        )
        .unwrap();
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &started.goal_id,
                1,
                "sha256:bp-v1",
                vec![("z1", vec!["src/**"])],
                Some(NOW + 0.5),
            )?;
            v4::set_goal_phase(tx, &started.goal_id, "planning", NOW + 1.0)
        })
        .unwrap();

        let plan = sample_single_card_plan("core", Some("z1"));
        set_plan_preview(&mut conn, &started.goal_id, &plan, None, None, NOW + 2.0).unwrap();

        // Save an UNCONFIRMED v2 changing z1 to docs/**; launch_goal must still apply v1's src/**.
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &started.goal_id,
                2,
                "sha256:bp-v2-unconfirmed",
                vec![("z1", vec!["docs/**"])],
                None,
            )
        })
        .unwrap();

        let launched =
            launch_goal(&mut conn, &started.goal_id, LaunchMode::Now, NOW + 3.0).unwrap();
        assert_eq!(launched.created_card_ids.len(), 1);
        let card = read::get_card(&conn, &launched.created_card_ids[0])
            .unwrap()
            .unwrap();
        let spec = crate::manager::codec::spec_from_value(&card.spec).unwrap();
        assert_eq!(spec.owns_paths, vec!["src/**"]);
        let lineage = read::get_lineage(&conn, &card.lineage_id).unwrap().unwrap();
        assert_eq!(lineage.owns_paths, vec!["src/**"]);
    }

    #[test]
    fn launch_goal_rejects_unconfirmed_only_or_superseded_confirmed_blueprint() {
        let (dir, mut conn) = setup_db();
        let (g_unconf, _) = start_session(
            &mut conn,
            dir.path(),
            &StartSessionRequest {
                repo_id: "R1",
                text: "Unconfirmed only",
                attachments: &[],
                folder: sample_folder(FolderKind::Git),
                approval_mode: ApprovalMode::ReviewImportant,
                has_failing_tests: false,
            },
            NOW,
        )
        .unwrap();
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &g_unconf.goal_id,
                1,
                "sha256:bp-unconf-only",
                vec![("z1", vec!["src/**"])],
                None,
            )?;
            v4::set_goal_phase(tx, &g_unconf.goal_id, "planning", NOW + 1.0)
        })
        .unwrap();
        set_plan_preview(
            &mut conn,
            &g_unconf.goal_id,
            &sample_single_card_plan("core", Some("z1")),
            None,
            None,
            NOW + 2.0,
        )
        .unwrap();
        assert!(launch_goal(&mut conn, &g_unconf.goal_id, LaunchMode::Now, NOW + 3.0).is_err());
        assert!(
            read::list_cards(
                &conn,
                read::CardFilter {
                    goal_id: Some(&g_unconf.goal_id),
                    ..read::CardFilter::default()
                },
            )
            .unwrap()
            .is_empty()
        );

        // Superseding confirmed v2 after set_plan_preview must also abort launch with 0 cards.
        let (g_sup, _) = start_session(
            &mut conn,
            dir.path(),
            &StartSessionRequest {
                repo_id: "R1",
                text: "Superseded blueprint",
                attachments: &[],
                folder: sample_folder(FolderKind::Git),
                approval_mode: ApprovalMode::ReviewImportant,
                has_failing_tests: false,
            },
            NOW + 10.0,
        )
        .unwrap();
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &g_sup.goal_id,
                1,
                "sha256:bp-sup-v1",
                vec![("z1", vec!["src/**"])],
                Some(NOW + 10.5),
            )?;
            v4::set_goal_phase(tx, &g_sup.goal_id, "planning", NOW + 11.0)
        })
        .unwrap();
        set_plan_preview(
            &mut conn,
            &g_sup.goal_id,
            &sample_single_card_plan("core", Some("z1")),
            None,
            None,
            NOW + 12.0,
        )
        .unwrap();
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &g_sup.goal_id,
                2,
                "sha256:bp-sup-v2",
                vec![("z1", vec!["docs/**"])],
                Some(NOW + 12.5),
            )
        })
        .unwrap();
        assert!(launch_goal(&mut conn, &g_sup.goal_id, LaunchMode::Now, NOW + 13.0).is_err());
        assert!(
            read::list_cards(
                &conn,
                read::CardFilter {
                    goal_id: Some(&g_sup.goal_id),
                    ..read::CardFilter::default()
                },
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn launch_goal_rejects_duplicate_and_unknown_zone_ids_before_creating_cards() {
        let (dir, mut conn) = setup_db();

        // 1. Stored confirmed blueprint with duplicate `z1` must abort with 0 cards.
        let (g_dup, _) = start_session(
            &mut conn,
            dir.path(),
            &StartSessionRequest {
                repo_id: "R1",
                text: "Duplicate zone",
                attachments: &[],
                folder: sample_folder(FolderKind::Git),
                approval_mode: ApprovalMode::ReviewImportant,
                has_failing_tests: false,
            },
            NOW,
        )
        .unwrap();
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &g_dup.goal_id,
                1,
                "sha256:bp-dup-z1",
                vec![("z1", vec!["src/**"]), ("z1", vec!["docs/**"])],
                Some(NOW + 0.5),
            )?;
            v4::set_goal_phase(tx, &g_dup.goal_id, "planning", NOW + 1.0)
        })
        .unwrap();
        set_plan_preview(
            &mut conn,
            &g_dup.goal_id,
            &sample_single_card_plan("core", Some("z1")),
            None,
            None,
            NOW + 2.0,
        )
        .unwrap();
        assert!(launch_goal(&mut conn, &g_dup.goal_id, LaunchMode::Now, NOW + 3.0).is_err());
        assert!(
            read::list_cards(
                &conn,
                read::CardFilter {
                    goal_id: Some(&g_dup.goal_id),
                    ..read::CardFilter::default()
                },
            )
            .unwrap()
            .is_empty()
        );

        // 2. Plan card referencing unknown zone `z9` must abort with 0 cards.
        let (g_unk, _) = start_session(
            &mut conn,
            dir.path(),
            &StartSessionRequest {
                repo_id: "R1",
                text: "Unknown zone",
                attachments: &[],
                folder: sample_folder(FolderKind::Git),
                approval_mode: ApprovalMode::ReviewImportant,
                has_failing_tests: false,
            },
            NOW + 10.0,
        )
        .unwrap();
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &g_unk.goal_id,
                1,
                "sha256:bp-known-z1",
                vec![("z1", vec!["src/**"])],
                Some(NOW + 10.5),
            )?;
            v4::set_goal_phase(tx, &g_unk.goal_id, "planning", NOW + 11.0)
        })
        .unwrap();
        set_plan_preview(
            &mut conn,
            &g_unk.goal_id,
            &sample_single_card_plan("core", Some("z9")),
            None,
            None,
            NOW + 12.0,
        )
        .unwrap();
        assert!(launch_goal(&mut conn, &g_unk.goal_id, LaunchMode::Now, NOW + 13.0).is_err());
        assert!(
            read::list_cards(
                &conn,
                read::CardFilter {
                    goal_id: Some(&g_unk.goal_id),
                    ..read::CardFilter::default()
                },
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn launch_goal_separates_zone_named_slug_prefix_from_zoneless_card_slug() {
        let (dir, mut conn) = setup_db();
        let (started, _) = start_session(
            &mut conn,
            dir.path(),
            &StartSessionRequest {
                repo_id: "R1",
                text: "Lineage key collision test",
                attachments: &[],
                folder: sample_folder(FolderKind::Git),
                approval_mode: ApprovalMode::ReviewImportant,
                has_failing_tests: false,
            },
            NOW,
        )
        .unwrap();
        orch_store::write(&mut conn, |tx| {
            insert_test_blueprint(
                tx,
                &started.goal_id,
                1,
                "sha256:bp-slug-prefix",
                vec![("slug:free", vec!["src/**"])],
                Some(NOW + 0.5),
            )?;
            v4::set_goal_phase(tx, &started.goal_id, "planning", NOW + 1.0)
        })
        .unwrap();

        let plan = PlanPreview {
            cards: vec![
                PlanCard {
                    card_id: None,
                    slug: "zoned".into(),
                    title: DisplayText::new("Zoned", TextOrigin::Model),
                    kind: CardKind::Chore,
                    milestone: Milestone::M1,
                    zone_id: Some("slug:free".into()),
                    depends_on: Vec::new(),
                    playbook: PlaybookKind::Feature,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
                PlanCard {
                    card_id: None,
                    slug: "free".into(),
                    title: DisplayText::new("Free", TextOrigin::Model),
                    kind: CardKind::Chore,
                    milestone: Milestone::M1,
                    zone_id: None,
                    depends_on: Vec::new(),
                    playbook: PlaybookKind::Feature,
                    arena: false,
                    requirement_ids: None,
                    difficulty: None,
                    route: None,
                    model: None,
                    skills: None,
                    notes: None,
                },
            ],
            review_rounds: 1,
            violations: Vec::new(),
            m1_eta: sample_eta("m1"),
            total_eta: sample_eta("total"),
            limit_safety: LimitSafety::Ok,
            one_way: None,
        };
        set_plan_preview(&mut conn, &started.goal_id, &plan, None, None, NOW + 2.0).unwrap();
        let launched =
            launch_goal(&mut conn, &started.goal_id, LaunchMode::Now, NOW + 3.0).unwrap();
        assert_eq!(launched.created_card_ids.len(), 2);

        let zoned_card = read::get_card(&conn, &launched.created_card_ids[0])
            .unwrap()
            .unwrap();
        let free_card = read::get_card(&conn, &launched.created_card_ids[1])
            .unwrap()
            .unwrap();
        assert_ne!(
            zoned_card.lineage_id, free_card.lineage_id,
            "zone_id 'slug:free' and unzoned slug 'free' must not share a lineage"
        );
        let zoned_lineage = read::get_lineage(&conn, &zoned_card.lineage_id)
            .unwrap()
            .unwrap();
        let free_lineage = read::get_lineage(&conn, &free_card.lineage_id)
            .unwrap()
            .unwrap();
        assert_eq!(zoned_lineage.owns_paths, vec!["src/**"]);
        assert!(free_lineage.owns_paths.is_empty());
        assert_eq!(
            crate::manager::codec::spec_from_value(&zoned_card.spec)
                .unwrap()
                .owns_paths,
            vec!["src/**"]
        );
        assert!(
            crate::manager::codec::spec_from_value(&free_card.spec)
                .unwrap()
                .owns_paths
                .is_empty()
        );
    }
}
