//! Safe, bounded git diff views and diff statistics for `ux_query("diff")` and
//! `FailureDiagnosis.diff` (DESIGN.md §27.10).
//!
//! Every git invocation runs in an isolated environment (`env_clear()`,
//! `GIT_OPTIONAL_LOCKS=0`, `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`,
//! `-c core.hooksPath=/dev/null`, `--no-ext-diff`, `--no-textconv`) so untrusted repository
//! config, `.gitattributes` textconv drivers or polluted parent `GIT_*` variables cannot
//! execute commands. A path filter is compared here and never given to git as a pathspec.
//! Hunk output is stripped of ANSI/control sequences, redacted for secrets, tagged
//! `TextOrigin::Worker` (`tainted = true`), and capped per-file and overall so the response
//! stays well inside the human-socket wire limit.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write as _};
use std::ops::Range;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};

use orch_contract::{CardKind, DiffFile, DiffView, DisplayText, TextOrigin};
use orch_store::read::{self, CardRow};
use orch_store::{Connection, StoreError};

use crate::clean::strip_controls;
use crate::gitops::TRANSPORT_ENV;
use crate::model::parse_kind;
use crate::protected;
use crate::redact::redact;

/// Maximum files included in a [`DiffView`].
pub const MAX_FILES: usize = 64;
/// Maximum UTF-8 bytes kept in one [`DiffFile::hunks`].
pub const MAX_FILE_HUNK_BYTES: usize = 16 * 1024;
/// Maximum UTF-8 bytes kept across all [`DiffFile::hunks`] in one [`DiffView`].
pub const MAX_TOTAL_HUNK_BYTES: usize = 128 * 1024;
/// Extra raw header slack read from `git diff` before truncating one file's part of it.
const RAW_HEADER_SLACK: usize = 16 * 1024;
/// Maximum bytes read from `git` stderr for diagnostics.
const MAX_STDERR_BYTES: usize = 4 * 1024;

/// Size budgets applied while building a [`DiffView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffLimits {
    pub max_files: usize,
    pub max_file_hunk_bytes: usize,
    pub max_total_hunk_bytes: usize,
}

impl Default for DiffLimits {
    fn default() -> Self {
        Self {
            max_files: MAX_FILES,
            max_file_hunk_bytes: MAX_FILE_HUNK_BYTES,
            max_total_hunk_bytes: MAX_TOTAL_HUNK_BYTES,
        }
    }
}

/// Summary counts for a diff range or working tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStat {
    pub files_changed: usize,
    pub added: i64,
    pub removed: i64,
}

/// Why a diff could not be produced.
#[derive(Debug)]
pub enum DiffError {
    InvalidPath,
    InvalidRevision(&'static str),
    GitFailed { op: &'static str, detail: String },
    Io(io::Error),
    Store(StoreError),
}

impl fmt::Display for DiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => f.write_str("invalid relative path filter"),
            Self::InvalidRevision(msg) => f.write_str(msg),
            Self::GitFailed { op, detail } => write!(f, "git {op} failed: {detail}"),
            Self::Io(err) => err.fmt(f),
            Self::Store(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for DiffError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            _ => None,
        }
    }
}

impl From<StoreError> for DiffError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<io::Error> for DiffError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Repo-relative POSIX path validation matching `orch-tui` (`link::valid_relative_path`):
/// no control characters, no empty segments (rejecting leading/trailing `/` or `//`), and no
/// `.` or `..` traversal segments.
#[must_use]
pub fn valid_relative_path(path: &str) -> bool {
    !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Build a [`DiffView`] between commits or trees `base` and `head` inside `repo`, optionally restricted
/// to one exact repo-relative file `path`, using the default budgets.
///
/// # Errors
/// Returns [`DiffError`] when `path` is invalid, `base` or `head` does not resolve to a
/// commit or a tree in `repo`, or git fails.
pub fn diff_view(
    repo: &Path,
    base: &str,
    head: &str,
    path: Option<&str>,
) -> Result<DiffView, DiffError> {
    diff_view_with_limits(repo, base, head, path, DiffLimits::default())
}

/// Like [`diff_view`], with explicit budgets.
///
/// # Errors
/// Returns [`DiffError`] when `path` is invalid, `base` or `head` does not resolve to a
/// commit or a tree in `repo`, or git fails.
pub fn diff_view_with_limits(
    repo: &Path,
    base: &str,
    head: &str,
    path: Option<&str>,
    limits: DiffLimits,
) -> Result<DiffView, DiffError> {
    if let Some(filter) = path
        && !valid_relative_path(filter)
    {
        return Err(DiffError::InvalidPath);
    }
    let base_rev = resolve(repo, base)?;
    let head_rev = resolve(repo, head)?;

    // Always run rename detection (-M) over the full commit pair before filtering to `path`
    // so a single-path query preserves rename status, stats and hunks.
    let name_status_args = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "-M",
        "--name-status",
        "-z",
        &base_rev.full,
        &head_rev.full,
    ];
    let numstat_args = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "-M",
        "--numstat",
        "-z",
        &base_rev.full,
        &head_rev.full,
    ];

    let name_status_raw = run_git_bytes(repo, "diff --name-status", &name_status_args)?;
    let numstat_raw = run_git_bytes(repo, "diff --numstat", &numstat_args)?;

    let (parsed_status, status_skipped) = parse_name_status(&name_status_raw);
    let stats_map = parse_numstat(&numstat_raw);

    let mut view_truncated = path.is_none() && status_skipped;
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    for entry in parsed_status {
        if let Some(filter) = path
            && entry.path != filter
        {
            continue;
        }
        if !seen.insert(entry.path.clone()) {
            continue;
        }
        if selected.len() >= limits.max_files {
            view_truncated = true;
            break;
        }
        selected.push(entry);
    }

    let mut patch = Patch::start(repo, &base_rev.full, &head_rev.full)?;
    let mut remaining_total = limits.max_total_hunk_bytes;
    let mut files = Vec::with_capacity(selected.len());
    for entry in selected {
        let stat = stats_map.get(&entry.path).copied().unwrap_or(NumStatEntry {
            added: 0,
            removed: 0,
            binary: false,
        });
        let (hunks, file_truncated) =
            if stat.binary || (stat.added == 0 && stat.removed == 0 && entry.renamed) {
                (DisplayText::new("", TextOrigin::Worker), false)
            } else if remaining_total == 0 {
                view_truncated = true;
                let mut empty = DisplayText::new("", TextOrigin::Worker);
                empty.truncated = true;
                (empty, true)
            } else {
                let cap = limits.max_file_hunk_bytes.min(remaining_total);
                let (raw_bytes, raw_truncated) =
                    patch.read(&entry.sections, cap.saturating_add(RAW_HEADER_SLACK))?;
                let raw_text = String::from_utf8_lossy(&raw_bytes);
                let hunk_slice = extract_hunks(&raw_text);
                let normalized = hunk_slice.replace("\r\n", "\n").replace('\r', "\n");
                let cleaned = redact(&strip_controls(&normalized));
                let (text, cut) = truncate_utf8(&cleaned, cap);
                let truncated = cut || raw_truncated;
                if truncated {
                    view_truncated = true;
                }
                remaining_total = remaining_total.saturating_sub(text.len());
                let mut dt = DisplayText::new(text, TextOrigin::Worker);
                dt.truncated = truncated;
                (dt, truncated)
            };
        files.push(DiffFile {
            path: entry.path,
            status: entry.status.to_owned(),
            added: stat.added,
            removed: stat.removed,
            hunks,
            truncated: file_truncated,
            card_ids: None,
            card_kinds: None,
        });
    }

    Ok(DiffView {
        base_short: base_rev.short,
        head_short: head_rev.short,
        files,
        truncated: view_truncated,
    })
}

/// Name the cards of `goal_id` whose merges changed each file of `view`, and their kinds
/// (§27.10 `DiffFile`). The tests of a pinned test card reach main with the build they are for.
/// A file that none of these merges changed keeps no answer, and an undone merge counts nowhere.
/// The files of test and chore cards then come first.
///
/// # Errors
/// A database failure, or [`DiffError`] when git fails.
pub fn name_cards(
    conn: &Connection,
    repo: &Path,
    goal_id: &str,
    view: &mut DiffView,
) -> Result<(), DiffError> {
    let of_goal = read::CardFilter {
        goal_id: Some(goal_id),
        ..Default::default()
    };
    let cards = read::list_cards(conn, of_goal)?;
    let card = |id: &str| cards.iter().find(|c| c.id == id);
    let mut stmt = conn
        .prepare(
            "SELECT m.card_id, m.expected_old_sha, m.candidate_sha FROM merges m \
             JOIN cards c ON c.id = m.card_id WHERE c.goal_id = ?1 AND m.status = 'merged' \
               AND m.revert_of IS NULL AND NOT EXISTS (SELECT 1 FROM merges r \
                   WHERE r.revert_of = m.id AND r.status = 'merged') \
               AND m.expected_old_sha != '' AND m.candidate_sha NOT IN ('', m.expected_old_sha) \
             ORDER BY COALESCE(m.merged_at, m.updated_at), m.rowid",
        )
        .map_err(StoreError::from)?;
    let merges = stmt
        .query_map([goal_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .and_then(|rows| rows.collect::<Result<Vec<(String, String, String)>, _>>())
        .map_err(StoreError::from)?;
    let mut changed = changed_paths(repo, &merges)?;
    let mut by_file: HashMap<String, Vec<&CardRow>> = HashMap::new();
    for (id, _, head) in &merges {
        let Some(merged) = card(id) else { continue };
        let pinned = &merged.spec["acceptance"];
        let tests = pinned["card"].as_str().and_then(card);
        let globs: Vec<&str> = pinned["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str())
            .collect();
        for path in changed.remove(head).unwrap_or_default() {
            let by = tests
                .filter(|_| protected::matches_any(&path, &globs, true))
                .unwrap_or(merged);
            let files = by_file.entry(path).or_default();
            if !files.iter().any(|c| c.id == by.id) {
                files.push(by);
            }
        }
    }
    for file in &mut view.files {
        let Some(cards) = by_file.get(&file.path) else {
            continue;
        };
        let mut kinds = Vec::new();
        for kind in cards.iter().filter_map(|c| parse_kind(&c.kind)) {
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        let ids = cards.iter().take(DiffFile::CARDS_MAX);
        file.card_ids = Some(ids.map(|c| c.id.clone()).collect());
        file.card_kinds = Some(kinds);
    }
    // What the checks rest on is read first (§25.6). The others keep their order.
    let first = |kind: &CardKind| matches!(kind, CardKind::Test | CardKind::Chore);
    view.files
        .sort_by_key(|f| !f.card_kinds.iter().flatten().any(first));
    Ok(())
}

/// The paths each of `merges` (its card, base and head) changed, by its head. A renamed file is
/// there under both of its names. One git process compares all of them, as for [`Patch`].
fn changed_paths(
    repo: &Path,
    merges: &[(String, String, String)],
) -> Result<HashMap<String, Vec<String>>, DiffError> {
    let mut child = git_cmd(repo)
        .args(["diff-tree", "--stdin", "-r", "-z"])
        .args(["--no-ext-diff", "--no-textconv", "--no-renames"])
        .arg("--name-status")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    // A commit and the parent to compare it with.
    let pairs: String = merges
        .iter()
        .map(|(_, base, head)| format!("{head} {base}\n"))
        .collect();
    // git answers while it reads. One that ends early is told by its status.
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(pairs.as_bytes());
    });
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(DiffError::GitFailed {
            op: "diff-tree",
            detail,
        });
    }
    let mut changed: HashMap<String, Vec<String>> = HashMap::new();
    let mut paths = &mut Vec::new();
    let mut tokens = out.stdout.split(|b| *b == 0).filter(|t| !t.is_empty());
    while let Some(token) = tokens.next() {
        // The status of a file is one letter, and its path follows.
        if token.len() > 1 {
            let head = String::from_utf8_lossy(token).into_owned();
            paths = changed.entry(head).or_default();
        } else if let Some(Ok(path)) = tokens.next().map(|p| String::from_utf8(p.to_vec())) {
            paths.push(path);
        }
    }
    Ok(changed)
}

/// Summary diff statistics between commits `base` and `head`.
///
/// # Errors
/// Returns [`DiffError`] if `base` or `head` cannot be resolved or git fails.
pub fn diff_stats(repo: &Path, base: &str, head: &str) -> Result<DiffStat, DiffError> {
    let base_rev = resolve(repo, base)?;
    let head_rev = resolve(repo, head)?;
    let raw = run_git_bytes(
        repo,
        "diff --numstat",
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "--numstat",
            "-z",
            &base_rev.full,
            &head_rev.full,
        ],
    )?;
    Ok(summarize_numstat(&raw))
}

/// Summary diff statistics between commit `base` and the current working tree in `repo`.
///
/// # Errors
/// Returns [`DiffError`] if `base` cannot be resolved or git fails.
pub fn worktree_diff_stats(repo: &Path, base: &str) -> Result<DiffStat, DiffError> {
    let base_rev = resolve(repo, base)?;
    let raw = run_git_bytes(
        repo,
        "diff --numstat",
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-M",
            "--numstat",
            "-z",
            &base_rev.full,
        ],
    )?;
    Ok(summarize_numstat(&raw))
}

struct Resolved {
    full: String,
    short: String,
}

fn resolve(repo: &Path, rev: &str) -> Result<Resolved, DiffError> {
    if rev.is_empty() || rev.chars().any(char::is_control) {
        return Err(DiffError::InvalidRevision(
            "revision must be non-empty and contain no control characters",
        ));
    }
    let full_raw = ["commit", "tree"]
        .into_iter()
        .find_map(|kind| {
            let spec = format!("{rev}^{{{kind}}}");
            let args = ["rev-parse", "--verify", "--end-of-options", &spec];
            run_git_bytes(repo, "rev-parse", &args).ok()
        })
        .ok_or(DiffError::InvalidRevision(
            "revision names no commit and no tree",
        ))?;
    let full = String::from_utf8(full_raw)
        .map_err(|_| DiffError::InvalidRevision("non-utf8 commit oid"))?
        .trim()
        .to_owned();
    if full.len() < 7 || !full.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DiffError::InvalidRevision("invalid commit oid"));
    }
    let short_raw = run_git_bytes(
        repo,
        "rev-parse --short",
        &[
            "rev-parse",
            "--short=7",
            "--verify",
            "--end-of-options",
            &full,
        ],
    )?;
    let short = String::from_utf8(short_raw)
        .map_err(|_| DiffError::InvalidRevision("non-utf8 short commit oid"))?
        .trim()
        .to_owned();
    if short.is_empty() {
        return Err(DiffError::InvalidRevision("empty short commit oid"));
    }
    Ok(Resolved { full, short })
}

struct NameStatusEntry {
    status: &'static str,
    renamed: bool,
    path: String,
    /// Where the patch of the same commit pair has this entry.
    sections: Range<usize>,
}

#[derive(Clone, Copy)]
struct NumStatEntry {
    added: i64,
    removed: i64,
    binary: bool,
}

fn map_status(raw: &str) -> &'static str {
    match raw.as_bytes().first().copied() {
        Some(b'A') => "added",
        Some(b'D') => "deleted",
        Some(b'R') => "renamed",
        Some(b'C') => "copied",
        _ => "modified",
    }
}

fn parse_name_status(raw: &[u8]) -> (Vec<NameStatusEntry>, bool) {
    let mut out = Vec::new();
    let mut skipped = false;
    let mut next = 0;
    let mut tokens = raw.split(|&b| b == 0);
    while let Some(status_bytes) = tokens.next() {
        if status_bytes.is_empty() {
            break;
        }
        let Ok(status_str) = std::str::from_utf8(status_bytes) else {
            skipped = true;
            break;
        };
        let is_pair = matches!(status_str.as_bytes().first(), Some(b'R' | b'C'));
        let status = map_status(status_str);
        // git writes a file that became a symlink as one deleted and one added file.
        let parts = if status_str.starts_with('T') { 2 } else { 1 };
        let sections = next..next + parts;
        next = sections.end;
        if is_pair {
            let (Some(old_b), Some(new_b)) = (tokens.next(), tokens.next()) else {
                skipped = true;
                break;
            };
            let (Ok(old_s), Ok(new_s)) = (std::str::from_utf8(old_b), std::str::from_utf8(new_b))
            else {
                skipped = true;
                continue;
            };
            if !valid_relative_path(old_s) || !valid_relative_path(new_s) {
                skipped = true;
                continue;
            }
            out.push(NameStatusEntry {
                status,
                renamed: true,
                path: new_s.to_owned(),
                sections,
            });
        } else {
            let Some(path_b) = tokens.next() else {
                skipped = true;
                break;
            };
            let Ok(path_s) = std::str::from_utf8(path_b) else {
                skipped = true;
                continue;
            };
            if !valid_relative_path(path_s) {
                skipped = true;
                continue;
            }
            out.push(NameStatusEntry {
                status,
                renamed: false,
                path: path_s.to_owned(),
                sections,
            });
        }
    }
    (out, skipped)
}

fn parse_numstat(raw: &[u8]) -> HashMap<String, NumStatEntry> {
    let mut map = HashMap::new();
    let mut tokens = raw.split(|&b| b == 0);
    while let Some(rec) = tokens.next() {
        if rec.is_empty() {
            break;
        }
        let mut parts = rec.splitn(3, |&b| b == b'\t');
        let (Some(add_b), Some(del_b), Some(path_b)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(add_s), Ok(del_s)) = (std::str::from_utf8(add_b), std::str::from_utf8(del_b))
        else {
            continue;
        };
        let entry = if add_s == "-" && del_s == "-" {
            NumStatEntry {
                added: 0,
                removed: 0,
                binary: true,
            }
        } else {
            let added = add_s.parse::<i64>().unwrap_or(0).max(0);
            let removed = del_s.parse::<i64>().unwrap_or(0).max(0);
            NumStatEntry {
                added,
                removed,
                binary: false,
            }
        };
        let dest_bytes = if path_b.is_empty() {
            // Rename/copy record: `<add>\t<del>\t\0<old>\0<new>\0`.
            let _old = tokens.next();
            match tokens.next() {
                Some(new_b) => new_b,
                None => break,
            }
        } else {
            path_b
        };
        if let Ok(dest) = std::str::from_utf8(dest_bytes) {
            map.insert(dest.to_owned(), entry);
        }
    }
    map
}

fn summarize_numstat(raw: &[u8]) -> DiffStat {
    let map = parse_numstat(raw);
    let mut stat = DiffStat {
        files_changed: map.len(),
        added: 0,
        removed: 0,
    };
    for entry in map.values() {
        stat.added = stat.added.saturating_add(entry.added);
        stat.removed = stat.removed.saturating_add(entry.removed);
    }
    stat
}

fn extract_hunks(raw_diff: &str) -> &str {
    for (idx, line) in line_starts(raw_diff) {
        if line.starts_with("@@ ") {
            return &raw_diff[idx..];
        }
    }
    ""
}

fn line_starts(s: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0usize;
    s.split_inclusive('\n').map(move |line| {
        let start = offset;
        offset += line.len();
        (start, line)
    })
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn git_cmd(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    for key in ["PATH", "HOME", "TMPDIR", "USER", "LOGNAME"] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("LC_ALL", "C")
        .env("LANG", "C")
        .env("TZ", "UTC")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .envs(TRANSPORT_ENV.iter().copied());
    cmd.arg("-C").arg(repo).args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "diff.external=",
        "-c",
        "diff.mnemonicPrefix=false",
        "-c",
        "diff.noprefix=false",
        "-c",
        "core.quotepath=false",
    ]);
    cmd
}

fn run_git_bytes(repo: &Path, op: &'static str, args: &[&str]) -> Result<Vec<u8>, DiffError> {
    let out = git_cmd(repo).args(args).output()?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(DiffError::GitFailed { op, detail });
    }
    Ok(out.stdout)
}

/// The patch of a commit pair, read file by file in the order of `--name-status`. One git process
/// writes all of it: one for each file took longer than a screen waits for the answer.
struct Patch {
    child: Child,
    stdout: BufReader<ChildStdout>,
    stderr: Option<JoinHandle<Vec<u8>>>,
    /// The first line that no file has taken yet.
    line: Vec<u8>,
    /// How many files began up to and including `line`.
    begun: usize,
}

impl Patch {
    fn start(repo: &Path, base_sha: &str, head_sha: &str) -> Result<Self, DiffError> {
        let mut child = git_cmd(repo)
            .args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-M",
                "--submodule=short",
                "--unified=3",
                base_sha,
                head_sha,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut stderr = child.stderr.take().expect("piped stderr");
        let stderr = thread::spawn(move || {
            let mut err = Vec::new();
            let _ = (&mut stderr)
                .take(MAX_STDERR_BYTES as u64)
                .read_to_end(&mut err);
            err
        });
        Ok(Self {
            child,
            stdout,
            stderr: Some(stderr),
            line: Vec::new(),
            begun: 0,
        })
    }

    /// At most `max` bytes of `sections`, and whether there were more. Call it in their order.
    fn read(&mut self, sections: &Range<usize>, max: usize) -> Result<(Vec<u8>, bool), DiffError> {
        let mut out = Vec::new();
        let mut truncated = false;
        while self.begun <= sections.end {
            if self.begun > sections.start && !truncated {
                let kept = self.line.len().min(max - out.len());
                out.extend_from_slice(&self.line[..kept]);
                truncated = kept < self.line.len();
            }
            // One byte more than `max` shows that a line was cut.
            if !next_line(&mut self.stdout, &mut self.line, max.saturating_add(1))? {
                self.end()?;
                break;
            }
            // A line of a file's content begins with a space, `+`, `-` or `\`.
            if self.line.starts_with(b"diff --git ") {
                self.begun += 1;
            }
        }
        Ok((out, truncated))
    }

    fn end(&mut self) -> Result<(), DiffError> {
        let status = self.child.wait()?;
        let err = self.stderr.take().and_then(|reader| reader.join().ok());
        if status.success() {
            return Ok(());
        }
        let err = err.unwrap_or_default();
        let detail = String::from_utf8_lossy(&err).trim().to_owned();
        Err(DiffError::GitFailed {
            op: "diff (patch)",
            detail,
        })
    }
}

impl Drop for Patch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Read one line, however long, and keep its first `max` bytes. `false` at the end.
fn next_line(from: &mut impl BufRead, line: &mut Vec<u8>, max: usize) -> io::Result<bool> {
    line.clear();
    let mut any = false;
    loop {
        let buf = from.fill_buf()?;
        if buf.is_empty() {
            return Ok(any);
        }
        any = true;
        let end = buf.iter().position(|&b| b == b'\n');
        let used = end.map_or(buf.len(), |at| at + 1);
        line.extend_from_slice(&buf[..used.min(max - line.len())]);
        from.consume(used);
        if end.is_some() {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-b", "main"]);
        git(dir.path(), &["config", "user.name", "test"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        dir
    }

    #[test]
    fn diff_view_covers_added_modified_deleted_renamed_binary_and_literal_paths() {
        let dir = init_repo();
        let repo = dir.path();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/app.rs"), "fn main() {\n    let x = 1;\n}\n").unwrap();
        fs::write(
            repo.join("src/old.rs"),
            "pub fn helper() -> i32 {\n    let a = 1;\n    let b = 2;\n    a + b\n}\n",
        )
        .unwrap();
        fs::write(
            repo.join("src/pure_old.rs"),
            "pub const VERSION: u32 = 1;\n",
        )
        .unwrap();
        fs::write(repo.join("src/drop.txt"), "remove me\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "base"]);
        let base = git(repo, &["rev-parse", "HEAD"]);

        // Modify, rename with edit, pure rename, delete, add binary, and add a glob-metacharacter path.
        fs::write(
            repo.join("src/app.rs"),
            "fn main() {\n    let x = 2;\n    let y: Vec<i32> = vec![x];\n}\n",
        )
        .unwrap();
        fs::remove_file(repo.join("src/old.rs")).unwrap();
        fs::write(
            repo.join("src/moved.rs"),
            "pub fn helper() -> i32 {\n    let a = 1;\n    let b = 2;\n    a + b\n}\npub fn extra() -> i32 { 2 }\n",
        )
        .unwrap();
        fs::rename(repo.join("src/pure_old.rs"), repo.join("src/pure_moved.rs")).unwrap();
        fs::remove_file(repo.join("src/drop.txt")).unwrap();
        fs::write(repo.join("src/img.bin"), [0u8, 1, 2, 0, 255, 128]).unwrap();
        fs::write(repo.join("src/a[1]*.txt"), "literal path\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-m", "head"]);
        let head = git(repo, &["rev-parse", "HEAD"]);

        let view = diff_view(repo, &base, &head, None).unwrap();
        assert_eq!(view.base_short, &base[..7]);
        assert_eq!(view.head_short, &head[..7]);
        assert!(!view.truncated);

        let by_path: HashMap<&str, &DiffFile> =
            view.files.iter().map(|f| (f.path.as_str(), f)).collect();
        let app = by_path["src/app.rs"];
        assert_eq!(app.status, "modified");
        assert_eq!((app.added, app.removed), (2, 1));
        assert_eq!(app.hunks.origin, TextOrigin::Worker);
        assert!(app.hunks.tainted);
        assert!(app.hunks.text.starts_with("@@ "));
        assert!(app.hunks.text.contains("Vec<i32>"));

        let moved = by_path["src/moved.rs"];
        assert_eq!(moved.status, "renamed");
        assert_eq!((moved.added, moved.removed), (1, 0));
        assert!(moved.hunks.text.contains("+pub fn extra()"));

        let pure_moved = by_path["src/pure_moved.rs"];
        assert_eq!(pure_moved.status, "renamed");
        assert_eq!((pure_moved.added, pure_moved.removed), (0, 0));
        assert!(pure_moved.hunks.text.is_empty());

        // Single-path queries for renamed files (both pure rename and rename+edit) must
        // match the full diff entry in status, added, removed, and hunks.
        let single_moved = diff_view(repo, &base, &head, Some("src/moved.rs")).unwrap();
        assert_eq!(single_moved.files, vec![moved.clone()]);
        assert!(!single_moved.truncated);

        let single_pure = diff_view(repo, &base, &head, Some("src/pure_moved.rs")).unwrap();
        assert_eq!(single_pure.files, vec![pure_moved.clone()]);
        assert!(!single_pure.truncated);

        let dropped = by_path["src/drop.txt"];
        assert_eq!(dropped.status, "deleted");
        assert_eq!((dropped.added, dropped.removed), (0, 1));

        let bin = by_path["src/img.bin"];
        assert_eq!(bin.status, "added");
        assert_eq!((bin.added, bin.removed), (0, 0));
        assert!(bin.hunks.text.is_empty());

        // Literal path filter matches only the exact file, never expanding globs or directories.
        let filtered = diff_view(repo, &base, &head, Some("src/a[1]*.txt")).unwrap();
        assert_eq!(filtered.files.len(), 1);
        assert_eq!(filtered.files[0].path, "src/a[1]*.txt");

        let dir_only = diff_view(repo, &base, &head, Some("src")).unwrap();
        assert!(dir_only.files.is_empty());

        // diff_stats matches total counts.
        let stats = diff_stats(repo, &base, &head).unwrap();
        assert_eq!(stats.files_changed, 6);
        assert_eq!(stats.added, 4);
        assert_eq!(stats.removed, 2);
    }

    #[test]
    fn diff_view_redacts_secrets_strips_ansi_ignores_ext_diff_and_truncates() {
        let dir = init_repo();
        let repo = dir.path();
        fs::write(repo.join(".gitattributes"), "*.txt diff=evil\n").unwrap();
        fs::write(repo.join("a.txt"), "init\n").unwrap();
        fs::write(repo.join("b.txt"), "init\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "base"]);
        let base = git(repo, &["rev-parse", "HEAD"]);

        // Configure hostile external diff and textconv in repo config + .gitattributes: must be ignored.
        let sentinel = repo.join("ext-diff-ran");
        let textconv_sentinel = repo.join("textconv-ran");
        git(
            repo,
            &[
                "config",
                "diff.external",
                &format!("touch {}", sentinel.display()),
            ],
        );
        git(
            repo,
            &[
                "config",
                "diff.evil.textconv",
                &format!("touch {} && cat", textconv_sentinel.display()),
            ],
        );

        let fake_secret = format!("sk-ant-api03-{}", "A".repeat(40));
        fs::write(
            repo.join("a.txt"),
            format!(
                "\x1b[31mred\x1b[0m\ntoken={fake_secret}\n{}\n",
                "x".repeat(500)
            ),
        )
        .unwrap();
        fs::write(repo.join("b.txt"), format!("{}\n", "y".repeat(500))).unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "head"]);
        let head = git(repo, &["rev-parse", "HEAD"]);

        let view = diff_view_with_limits(
            repo,
            &base,
            &head,
            None,
            DiffLimits {
                max_files: 10,
                max_file_hunk_bytes: 200,
                max_total_hunk_bytes: 250,
            },
        )
        .unwrap();
        assert!(!sentinel.exists(), "diff.external must never execute");
        assert!(
            !textconv_sentinel.exists(),
            "diff.<driver>.textconv must never execute"
        );
        assert!(view.truncated);
        assert_eq!(view.files.len(), 2);
        assert!(!view.files[0].hunks.text.contains(&fake_secret));
        assert!(!view.files[0].hunks.text.contains('\x1b'));
        assert!(view.files[0].hunks.text.len() <= 200);
        assert!(view.files[0].truncated);
        assert!(view.files[0].hunks.truncated);
        assert!(view.files[1].hunks.text.len() <= 50);
        assert!(view.files[1].truncated);

        // Max files limit truncates cleanly.
        let capped = diff_view_with_limits(
            repo,
            &base,
            &head,
            None,
            DiffLimits {
                max_files: 1,
                ..DiffLimits::default()
            },
        )
        .unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.files.len(), 1);
    }

    /// Each file has its own hunks, whatever git writes between them, and how long git takes
    /// changes nothing: the same commits always give the same view.
    #[test]
    fn a_view_of_many_files_is_whole_however_slow_git_is() {
        const NAME: &str = "diff::tests::a_view_of_many_files_is_whole_however_slow_git_is";
        const REPO: &str = "ORCH_TEST_DIFF_REPO";
        if let Ok(repo) = std::env::var(REPO) {
            let view = diff_view(Path::new(&repo), "HEAD~1", "HEAD", None).unwrap();
            assert_eq!(view.files.len(), 62);
            for file in &view.files {
                assert!(!file.truncated, "{}", file.path);
                let text = &file.hunks.text;
                assert!(text.contains(&format!("+new {}\n", file.path)), "{text}");
                assert_eq!(text.matches("+new ").count(), 1, "{text}");
            }
            return;
        }
        let dir = init_repo();
        let repo = dir.path();
        let write = |word: &str| {
            for n in 0..60 {
                let name = format!("f{n:02}");
                fs::write(repo.join(&name), format!("{word} {name}\n")).unwrap();
            }
        };
        write("old");
        fs::write(repo.join("a"), "a file\n").unwrap();
        fs::write(repo.join("before"), "one\ntwo\nthree\nfour\n").unwrap();
        fs::write(repo.join("b\nb"), "no name to show\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "base"]);
        write("new");
        // Two parts of the patch for one file, one of a file that is left out, and a rename.
        fs::remove_file(repo.join("a")).unwrap();
        std::os::unix::fs::symlink("new a\n", repo.join("a")).unwrap();
        fs::write(repo.join("b\nb"), "new b\n").unwrap();
        fs::remove_file(repo.join("before")).unwrap();
        fs::write(repo.join("c"), "one\ntwo\nthree\nfour\nnew c\n").unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-m", "head"]);

        let bin = tempfile::tempdir().unwrap();
        let slow = bin.path().join("git");
        let script = "#!/bin/sh\nsleep 0.04\nPATH=${PATH#*:}\nexec git \"$@\"\n";
        fs::write(&slow, script).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&slow, mode).unwrap();
        let path = std::env::var("PATH").unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env("PATH", format!("{}:{path}", bin.path().display()))
            .env(REPO, repo)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
    }

    #[test]
    fn diff_view_rejects_bad_paths_and_revisions_and_tracks_worktree_stats() {
        let dir = init_repo();
        let repo = dir.path();
        fs::write(repo.join("f.txt"), "one\ntwo\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "base"]);
        let base = git(repo, &["rev-parse", "HEAD"]);

        for bad in [
            "",
            "/abs",
            "../escape",
            "a/../b",
            "a/./b",
            "a//b",
            "a\nb",
            "a\0b",
        ] {
            assert!(matches!(
                diff_view(repo, &base, &base, Some(bad)),
                Err(DiffError::InvalidPath)
            ));
        }
        for bad_rev in ["", "--output=/tmp/evil", "deadbeefdeadbeef", "HEAD\n"] {
            assert!(matches!(
                diff_view(repo, bad_rev, &base, None),
                Err(DiffError::InvalidRevision(_))
            ));
        }

        fs::write(repo.join("f.txt"), "one\nchanged\nthree\n").unwrap();
        let wt = worktree_diff_stats(repo, &base).unwrap();
        assert_eq!(
            wt,
            DiffStat {
                files_changed: 1,
                added: 2,
                removed: 1,
            }
        );
    }

    #[test]
    fn a_canonical_config_cannot_make_a_read_run_a_program() {
        use crate::gitops::lure::{Lure, bare};
        for lure in Lure::ALL {
            let l = bare(lure);
            l.check_site(
                || {
                    let head = resolve(&l.repo, "refs/remotes/origin/HEAD");
                    assert!(head.is_err(), "{lure:?}");
                },
                || {
                    let mut cmd = git_cmd(&l.repo);
                    cmd.args(["rev-parse", "--verify", "refs/remotes/origin/HEAD^{commit}"]);
                    cmd
                },
            );
        }
    }

    #[test]
    fn a_goal_of_many_merges_names_the_cards_of_its_files_without_a_git_process_for_each() {
        let dir = init_repo();
        let repo = dir.path();
        let commit = |n: usize| {
            fs::write(repo.join("all.txt"), format!("{n}\n")).unwrap();
            fs::write(repo.join(format!("{n} \u{e9}.txt")), "x\n").unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-m", "work"]);
            git(repo, &["rev-parse", "HEAD"])
        };
        const MERGES: usize = 30;
        let shas: Vec<String> = (0..=MERGES).map(commit).collect();
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        db.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let merge = |n: usize, base: &str, head: &str| {
            let n = i64::try_from(n).unwrap();
            db.execute(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 created_at, updated_at) VALUES ('C' || ?1, 'G1', 'R1', 'L1', ?1, 'build', '{}', \
                 'merged', ?1, ?1)",
                [n],
            )
            .unwrap();
            db.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, expected_old_sha, \
                 candidate_sha, enqueued_at, updated_at, merged_at) \
                 VALUES ('M' || ?1, 'R1', 'C' || ?1, 'merged', ?2, ?3, ?1, ?1, ?1)",
                (n, base, head),
            )
            .unwrap();
        };
        for n in 1..=MERGES {
            merge(n, &shas[n - 1], &shas[n]);
        }
        // Its work was in main already: it changed nothing, and its head is another card's.
        merge(MERGES + 1, &shas[MERGES], &shas[MERGES]);

        let mut view = diff_view(repo, &shas[0], &shas[MERGES], None).unwrap();
        let one_each = std::time::Instant::now();
        for sha in &shas[1..] {
            run_git_bytes(repo, "rev-parse", &["rev-parse", sha]).unwrap();
        }
        let one_each = one_each.elapsed();
        let named = std::time::Instant::now();
        name_cards(&db, repo, "G1", &mut view).unwrap();
        let named = named.elapsed();
        assert!(named < one_each, "{named:?} is not below {one_each:?}");

        let of = |path: &str| {
            let file = view.files.iter().find(|f| f.path == path).unwrap();
            file.card_ids.clone().unwrap()
        };
        assert_eq!(of("7 \u{e9}.txt"), ["C7"]);
        assert_eq!(of("30 \u{e9}.txt"), ["C30"]);
        let first: Vec<String> = (1..=DiffFile::CARDS_MAX).map(|n| format!("C{n}")).collect();
        assert_eq!(of("all.txt"), first);
    }

    #[test]
    fn the_files_of_test_and_chore_cards_come_first() {
        let dir = init_repo();
        let repo = dir.path();
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        db.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let head = |path: &str| {
            fs::write(repo.join(path), "x\n").unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-m", "work"]);
            git(repo, &["rev-parse", "HEAD"])
        };
        let first = head("start.txt");
        let mut base = first.clone();
        let cards = [
            ("a.rs", "build"),
            ("b.rs", "plan"),
            ("c.toml", "chore"),
            ("d.rs", "build"),
            ("e_test.rs", "test"),
        ];
        for (n, (path, kind)) in (1..).zip(cards) {
            let sha = head(path);
            db.execute(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 created_at, updated_at) VALUES ('C' || ?1, 'G1', 'R1', 'L1', ?1, ?2, '{}', \
                 'merged', ?1, ?1)",
                (n, kind),
            )
            .unwrap();
            db.execute(
                "INSERT INTO merges (id, repo_id, card_id, status, expected_old_sha, \
                 candidate_sha, enqueued_at, updated_at, merged_at) \
                 VALUES ('M' || ?1, 'R1', 'C' || ?1, 'merged', ?2, ?3, ?1, ?1, ?1)",
                (n, &base, &sha),
            )
            .unwrap();
            base = sha;
        }
        let mut view = diff_view(repo, &first, &base, None).unwrap();
        name_cards(&db, repo, "G1", &mut view).unwrap();
        let paths: Vec<&str> = view.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["c.toml", "e_test.rs", "a.rs", "b.rs", "d.rs"]);
    }
}
