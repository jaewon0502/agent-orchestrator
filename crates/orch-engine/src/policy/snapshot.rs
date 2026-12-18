//! Control folders, bundle hashes and diffs for `orch policy diff|apply` (DESIGN §19.3;
//! port of the v4 reference `src/orch/control/snapshot.py`).
//!
//! [`read_bundle`] reads the four TOML files and `rubrics/*.md` of a control folder under the
//! reference's file rules: no symbolic link anywhere, every folder and file read owned by the
//! current user and not writable by its group or others, files regular, UTF-8 and at most
//! [`MAX_FILE_BYTES`]. Problems are reported and nothing is chmod-ed: the person fixes them.
//! Other entries are listed as ignored. An error the reference lets out (a path through a
//! file, a folder it may not list) is an [`io::Error`] here.
//!
//! [`prepare_apply`] is apply's all-or-nothing first step: the bundle is read and checked
//! whole ([`parse_control`], [`apply_problems`]), with every problem, before anything reaches
//! the database, and is hashed and diffed against the last applied snapshot.
//!
//! The diff is the reference's to the byte: Python's `difflib.unified_diff` with three lines
//! of context, over `difflib.SequenceMatcher` with no junk function and `autojunk` on. Both
//! are ported here without a crate (PORTING.md §5), so a diff a person read before applying
//! is the one the reference would have shown.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs::{self, DirEntry, Metadata, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};

use orch_contract::text::is_terminal_safe;
use sha2::{Digest, Sha256};

use super::control::{ControlConfig, RUBRIC_DIR, apply_problems, parse_control};
use super::schema::{At, Problem, ProblemKind, TOML_FILES, push};
use crate::pystr::py_lines_keepends;

/// A bundle: file name (`policy.toml`, `rubrics/default.md`, ...) to its text.
pub type Files = BTreeMap<String, String>;

/// A control file larger than this is refused (P1a-DEFAULT).
pub const MAX_FILE_BYTES: u64 = 1 << 20;

/// A control folder as read from disk.
#[derive(Clone, Debug, PartialEq)]
pub struct Bundle {
    /// The TOML files and `rubrics/*.md` read, by name relative to the folder.
    pub files: Files,
    /// Other entries, not applied (`commander.toml`, editor backups, `.DS_Store`), in name
    /// order; a folder ends in `/`.
    pub ignored: Vec<String>,
    /// File problems, in name order; none when the folder could be read.
    pub problems: Vec<Problem>,
}

/// An apply checked and ready to be recorded.
#[derive(Clone, Debug, PartialEq)]
pub struct ApplyPlan {
    pub config: ControlConfig,
    pub files: Files,
    /// [`bundle_hash`] of `files`.
    pub hash: String,
    /// [`diff`] from the last applied snapshot; empty when no line differs.
    pub diff_text: String,
    /// [`review_diff`] from the last applied snapshot: what a person confirming this plan is
    /// shown, never empty when the plan is `changed`.
    pub review_text: String,
    /// No snapshot was applied yet, or its hash differs.
    pub changed: bool,
    pub ignored: Vec<String>,
}

/// Why [`prepare_apply`] gave no plan.
#[derive(Debug)]
pub enum ApplyError {
    /// File or schema problems: nothing may be applied.
    Refused(Vec<Problem>),
    /// An error the reference does not catch.
    Io(io::Error),
}

impl From<io::Error> for ApplyError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Reads a control folder with the file rules, for the current user. A missing TOML file is
/// no problem here; [`parse_control`] reports it.
///
/// # Errors
///
/// What the reference lets out: the folder's path cannot be looked up (other than a missing
/// folder), or a folder cannot be listed.
pub fn read_bundle(dir: &Path) -> io::Result<Bundle> {
    // SAFETY: getuid has no preconditions.
    read_bundle_owned_by(dir, unsafe { libc::getuid() })
}

/// [`read_bundle`] with `owner` as the user every folder and file must belong to.
///
/// The folder is looked up, listed and named by its path as `pathlib.Path` writes it
/// ([`py_path`]), so `link/` or `link/.` is the link itself and `file/` the file.
///
/// # Errors
///
/// As [`read_bundle`].
pub fn read_bundle_owned_by(dir: &Path, owner: u32) -> io::Result<Bundle> {
    let mut bundle = Bundle {
        files: Files::new(),
        ignored: Vec::new(),
        problems: Vec::new(),
    };
    let dir = py_path(dir);
    if !check_dir(&dir, &dir.to_string_lossy(), owner, &mut bundle.problems)? {
        return Ok(bundle);
    }
    for (name, entry) in entries(&dir)? {
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            push(&mut bundle.problems, &name, At::File, ProblemKind::Symlink);
        } else if TOML_FILES.contains(&name.as_str()) {
            if let Some(text) = read_file(&entry.path(), &name, owner, &mut bundle.problems)? {
                bundle.files.insert(name, text);
            }
        } else if name == RUBRIC_DIR {
            read_rubrics(&dir.join(RUBRIC_DIR), owner, &mut bundle)?;
        } else {
            bundle.ignored.push(entry_name(name, kind.is_dir()));
        }
    }
    Ok(bundle)
}

fn read_rubrics(rdir: &Path, owner: u32, bundle: &mut Bundle) -> io::Result<()> {
    if !check_dir(rdir, RUBRIC_DIR, owner, &mut bundle.problems)? {
        return Ok(());
    }
    for (name, entry) in entries(rdir)? {
        let rel = format!("{RUBRIC_DIR}/{name}");
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            push(&mut bundle.problems, &rel, At::File, ProblemKind::Symlink);
        } else if name.ends_with(".md") && !name.starts_with('.') {
            if let Some(text) = read_file(&entry.path(), &rel, owner, &mut bundle.problems)? {
                bundle.files.insert(rel, text);
            }
        } else {
            bundle.ignored.push(entry_name(rel, kind.is_dir()));
        }
    }
    Ok(())
}

fn entry_name(name: String, dir: bool) -> String {
    if dir { format!("{name}/") } else { name }
}

/// A folder's entries in name order. A name that is not UTF-8 is written lossily (the
/// reference keeps it with surrogate escapes); the entry's path still opens it.
fn entries(dir: &Path) -> io::Result<Vec<(String, DirEntry)>> {
    let mut out = fs::read_dir(dir)?
        .map(|e| e.map(|e| (e.file_name(), e)))
        .collect::<io::Result<Vec<_>>>()?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out
        .into_iter()
        .map(|(name, e)| (name.to_string_lossy().into_owned(), e))
        .collect())
}

/// A folder that is there, not a link, the owner's and not writable by others.
fn check_dir(
    path: &Path,
    label: &str,
    owner: u32,
    problems: &mut Vec<Problem>,
) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            push(problems, label, At::File, ProblemKind::DirMissing);
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        push(problems, label, At::File, ProblemKind::Symlink);
        return Ok(false);
    }
    if !meta.is_dir() {
        push(problems, label, At::File, ProblemKind::NotDir);
        return Ok(false);
    }
    Ok(owner_and_mode(label, &meta, owner, problems))
}

fn owner_and_mode(label: &str, meta: &Metadata, owner: u32, problems: &mut Vec<Problem>) -> bool {
    let mut ok = true;
    if meta.uid() != owner {
        push(problems, label, At::File, ProblemKind::NotOwned);
        ok = false;
    }
    if meta.mode() & 0o022 != 0 {
        push(problems, label, At::File, ProblemKind::WritableByOthers);
        ok = false;
    }
    ok
}

/// One file's text, or a problem. Opened without following a link (one swapped in after
/// the listing fails here) and without blocking (a FIFO does not hang).
fn read_file(
    path: &Path,
    label: &str,
    owner: u32,
    problems: &mut Vec<Problem>,
) -> io::Result<Option<String>> {
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(e) => {
            let kind = match e.raw_os_error() {
                Some(libc::ELOOP) => ProblemKind::Symlink,
                errno => ProblemKind::CannotOpen {
                    errno: errno.unwrap_or(0),
                },
            };
            push(problems, label, At::File, kind);
            return Ok(None);
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        push(problems, label, At::File, ProblemKind::NotRegularFile);
        return Ok(None);
    }
    if !owner_and_mode(label, &meta, owner, problems) {
        return Ok(None);
    }
    if meta.len() > MAX_FILE_BYTES {
        push(
            problems,
            label,
            At::File,
            ProblemKind::TooLarge {
                max_kib: MAX_FILE_BYTES / 1024,
            },
        );
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if let Ok(text) = String::from_utf8(bytes) {
        Ok(Some(text))
    } else {
        push(problems, label, At::File, ProblemKind::NotUtf8);
        Ok(None)
    }
}

/// `pathlib.Path(path)`: no `.` part but a lone one, no trailing `/`, and a leading `//` kept
/// as POSIX leaves it (three or more are one). Lexical: `..` and the names' bytes stay, and
/// no link is followed.
pub(crate) fn py_path(path: &Path) -> PathBuf {
    let parts: Vec<_> = path
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    if parts.is_empty() {
        return PathBuf::from(".");
    }
    let out: PathBuf = parts.into_iter().collect();
    let bytes = path.as_os_str().as_bytes();
    if bytes.starts_with(b"//") && !bytes.starts_with(b"///") {
        let mut two = OsString::from("/");
        two.push(out.as_os_str());
        return PathBuf::from(two);
    }
    out
}

/// Reads the folder and checks it whole: [`read_bundle`], then [`plan_apply`].
///
/// # Errors
///
/// [`ApplyError::Refused`] with every file problem, or every schema and apply problem;
/// [`ApplyError::Io`] as [`read_bundle`].
pub fn prepare_apply(dir: &Path, last: Option<&Files>) -> Result<ApplyPlan, ApplyError> {
    plan_apply(read_bundle(dir)?, last).map_err(ApplyError::Refused)
}

/// The plan for a bundle read from disk, against the files of the last applied snapshot.
///
/// # Errors
///
/// The bundle's file problems when it has any; then [`parse_control`]'s problems; then
/// [`apply_problems`] (DN-04, DN-24), which apply refuses but a snapshot still loads with.
pub fn plan_apply(bundle: Bundle, last: Option<&Files>) -> Result<ApplyPlan, Vec<Problem>> {
    if !bundle.problems.is_empty() {
        return Err(bundle.problems);
    }
    let config = parse_control(&bundle.files)?;
    let problems = apply_problems(&config);
    if !problems.is_empty() {
        return Err(problems);
    }
    let hash = bundle_hash(&bundle.files);
    Ok(ApplyPlan {
        config,
        diff_text: diff(last, &bundle.files),
        review_text: review_diff(last, &bundle.files),
        changed: last.is_none_or(|l| bundle_hash(l) != hash),
        hash,
        files: bundle.files,
        ignored: bundle.ignored,
    })
}

/// SHA-256 hex over JSON of the sorted `[name, text]` pairs, as the reference's
/// `json.dumps(..., ensure_ascii=False, separators=(",", ":"))` writes them.
#[must_use]
pub fn bundle_hash(files: &Files) -> String {
    let pairs: Vec<(&String, &String)> = files.iter().collect();
    let canon = serde_json::to_string(&pairs).expect("pairs of strings serialize");
    Sha256::digest(canon.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A unified diff per file, from the applied bundle to the current one, in name order. An
/// added or removed file is diffed against nothing (`/dev/null`). Empty when no line differs;
/// a text that differs only in its line breaks, or an empty file added, shows nothing, as in
/// the reference.
#[must_use]
pub fn diff(applied: Option<&Files>, current: &Files) -> String {
    let none = Files::new();
    let applied = applied.unwrap_or(&none);
    let names: BTreeSet<&String> = applied.keys().chain(current.keys()).collect();
    let mut out = String::new();
    for name in names {
        let (a, b) = (applied.get(name), current.get(name));
        if a == b {
            continue;
        }
        unified_diff(
            &lines(a.map_or("", String::as_str)),
            &lines(b.map_or("", String::as_str)),
            &side(a, "applied", name),
            &side(b, "current", name),
            &mut out,
        );
    }
    out
}

/// [`diff`] as a person confirming an apply reads it (DESIGN.md §27.4): every file whose text
/// changed, line by line as written. A line break is a line's end only at `\n`, a last line
/// without one is marked as `git diff` marks it, and each line is written as [`written`]
/// writes it, so two lines that differ also look different on a screen. So a text that
/// differs only in its line breaks, or in a character a screen changes or drops, and an empty
/// file added or removed, which [`diff`] leaves out or shows alike, still name their file and
/// what changed. Not empty when any file differs, and terminal-safe, so a screen draws it as
/// it is.
#[must_use]
pub fn review_diff(applied: Option<&Files>, current: &Files) -> String {
    let none = Files::new();
    let applied = applied.unwrap_or(&none);
    let names: BTreeSet<&String> = applied.keys().chain(current.keys()).collect();
    let mut out = String::new();
    for name in names {
        let (a, b) = (applied.get(name), current.get(name));
        if a == b {
            continue;
        }
        out.push_str(&format!(
            "--- {}\n+++ {}\n",
            side(a, "applied", name),
            side(b, "current", name)
        ));
        let (a, b) = (
            written_lines(a.map_or("", String::as_str)),
            written_lines(b.map_or("", String::as_str)),
        );
        hunks(
            &a,
            &b,
            &grouped_opcodes(&Matcher::new(&a, &b).opcodes()),
            &mut out,
        );
    }
    out
}

/// `name` under `dir`, or `/dev/null` for a side without the file.
fn side(text: Option<&String>, dir: &str, name: &str) -> String {
    text.map_or_else(|| "/dev/null".to_string(), |_| format!("{dir}/{name}"))
}

/// The lines of `text` split at `\n` only, each [`written`] and ending in `\n`; a last line
/// without one is followed by `git diff`'s marker.
fn written_lines(text: &str) -> Vec<String> {
    text.split_inclusive('\n')
        .map(|line| {
            let (body, ended) = line
                .strip_suffix('\n')
                .map_or((line, false), |body| (body, true));
            let mut shown = written(body);
            shown.push('\n');
            if !ended {
                shown.push_str("\\ No newline at end of file\n");
            }
            shown
        })
        .collect()
}

/// A line as a screen can show it apart from any other: a backslash doubled, and as an escape
/// (`\t`, `\r`, `\u{..}`) each character a screen would change or drop
/// ([`is_terminal_safe`]: a tab, a control or format character, a line separator), each
/// space other than U+0020, and, in a line that is not in NFC, every character beyond ASCII,
/// so that a composed and a decomposed spelling differ too. The result is terminal-safe.
fn written(line: &str) -> String {
    let nfc = unicode_normalization::is_nfc(line);
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if !is_terminal_safe(c.encode_utf8(&mut [0; 4]))
                || c.is_whitespace() && c != ' '
                || !nfc && !c.is_ascii() =>
            {
                out.push_str(&format!("\\u{{{:x}}}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out
}

/// `str.splitlines(keepends=True)`, each line ending in `\n` (one is added where missing).
fn lines(text: &str) -> Vec<String> {
    py_lines_keepends(text)
        .into_iter()
        .map(|line| {
            if line.ends_with('\n') {
                line.to_string()
            } else {
                format!("{line}\n")
            }
        })
        .collect()
}

/// Lines of context around a change (`difflib`'s default `n`).
const CONTEXT: usize = 3;

/// `difflib.unified_diff(a, b, fromfile, tofile)`, appended to `out`.
fn unified_diff(a: &[String], b: &[String], from: &str, to: &str, out: &mut String) {
    let groups = grouped_opcodes(&Matcher::new(a, b).opcodes());
    if groups.is_empty() {
        return;
    }
    out.push_str(&format!("--- {from}\n+++ {to}\n"));
    hunks(a, b, &groups, out);
}

/// The hunks of a unified diff of `a` to `b`, one per group of [`grouped_opcodes`].
fn hunks(a: &[String], b: &[String], groups: &[Vec<Op>], out: &mut String) {
    for group in groups {
        let (first, last) = (group[0], group[group.len() - 1]);
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            range(first.a.0, last.a.1),
            range(first.b.0, last.b.1)
        ));
        for op in group {
            if op.tag == Tag::Equal {
                for line in &a[op.a.0..op.a.1] {
                    out.push(' ');
                    out.push_str(line);
                }
                continue;
            }
            if matches!(op.tag, Tag::Replace | Tag::Delete) {
                for line in &a[op.a.0..op.a.1] {
                    out.push('-');
                    out.push_str(line);
                }
            }
            if matches!(op.tag, Tag::Replace | Tag::Insert) {
                for line in &b[op.b.0..op.b.1] {
                    out.push('+');
                    out.push_str(line);
                }
            }
        }
    }
}

/// `difflib._format_range_unified`: `start,length` counted from one, `start` alone for one
/// line, and an empty range starting at the line before it.
fn range(start: usize, stop: usize) -> String {
    let length = stop - start;
    match length {
        1 => format!("{}", start + 1),
        0 => format!("{start},0"),
        _ => format!("{},{length}", start + 1),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tag {
    Equal,
    Replace,
    Delete,
    Insert,
}

/// One `difflib` opcode: the tag and the ranges of `a` and `b` it covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Op {
    tag: Tag,
    a: (usize, usize),
    b: (usize, usize),
}

/// `SequenceMatcher(None, a, b)` over lines.
struct Matcher<'a> {
    a: &'a [String],
    b: &'a [String],
    /// Where each line of `b` is, without the popular lines.
    b2j: HashMap<&'a str, Vec<usize>>,
}

impl<'a> Matcher<'a> {
    fn new(a: &'a [String], b: &'a [String]) -> Self {
        let mut b2j: HashMap<&str, Vec<usize>> = HashMap::new();
        for (j, line) in b.iter().enumerate() {
            b2j.entry(line.as_str()).or_default().push(j);
        }
        // autojunk: in a `b` of 200 lines or more, a line found more than `n / 100 + 1`
        // times is popular and left out of the index. It can still lengthen a match.
        if b.len() >= 200 {
            let ntest = b.len() / 100 + 1;
            b2j.retain(|_, at| at.len() <= ntest);
        }
        Self { a, b, b2j }
    }

    /// `find_longest_match`: the longest matching block in `a[alo..ahi]` and `b[blo..bhi]`,
    /// the earliest in `a` and then in `b` among the longest, as `(i, j, size)`.
    fn longest_match(
        &self,
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0);
        // j2len[j]: the length of the match ending with a[i - 1] and b[j].
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut next = HashMap::new();
            for &j in self
                .b2j
                .get(self.a[i].as_str())
                .map_or(&[][..], Vec::as_slice)
            {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j
                    .checked_sub(1)
                    .and_then(|p| j2len.get(&p))
                    .map_or(0, |k| *k)
                    + 1;
                next.insert(j, k);
                if k > bestsize {
                    (besti, bestj, bestsize) = (i + 1 - k, j + 1 - k, k);
                }
            }
            j2len = next;
        }
        // With no junk function every line is "not junk", popular ones included, so the
        // match grows over equal lines on both sides; difflib's junk passes do nothing.
        while besti > alo && bestj > blo && self.a[besti - 1] == self.b[bestj - 1] {
            (besti, bestj, bestsize) = (besti - 1, bestj - 1, bestsize + 1);
        }
        while besti + bestsize < ahi
            && bestj + bestsize < bhi
            && self.a[besti + bestsize] == self.b[bestj + bestsize]
        {
            bestsize += 1;
        }
        (besti, bestj, bestsize)
    }

    /// `get_matching_blocks`, ending with `(len(a), len(b), 0)`.
    fn matching_blocks(&self) -> Vec<(usize, usize, usize)> {
        let (la, lb) = (self.a.len(), self.b.len());
        let mut queue = vec![(0, la, 0, lb)];
        let mut blocks = Vec::new();
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.longest_match(alo, ahi, blo, bhi);
            if k > 0 {
                blocks.push((i, j, k));
                if alo < i && blo < j {
                    queue.push((alo, i, blo, j));
                }
                if i + k < ahi && j + k < bhi {
                    queue.push((i + k, ahi, j + k, bhi));
                }
            }
        }
        blocks.sort_unstable();
        // With no junk function a longest match takes in every equal line beside it, so no
        // two blocks touch, and difflib's joining of adjacent blocks has nothing to do.
        debug_assert!(
            blocks
                .windows(2)
                .all(|w| w[0].0 + w[0].2 != w[1].0 || w[0].1 + w[0].2 != w[1].1)
        );
        blocks.push((la, lb, 0));
        blocks
    }

    /// `get_opcodes`.
    fn opcodes(&self) -> Vec<Op> {
        let (mut i, mut j) = (0, 0);
        let mut ops = Vec::new();
        for (ai, bj, size) in self.matching_blocks() {
            let tag = match (i < ai, j < bj) {
                (true, true) => Some(Tag::Replace),
                (true, false) => Some(Tag::Delete),
                (false, true) => Some(Tag::Insert),
                (false, false) => None,
            };
            if let Some(tag) = tag {
                ops.push(Op {
                    tag,
                    a: (i, ai),
                    b: (j, bj),
                });
            }
            (i, j) = (ai + size, bj + size);
            if size > 0 {
                ops.push(Op {
                    tag: Tag::Equal,
                    a: (ai, i),
                    b: (bj, j),
                });
            }
        }
        ops
    }
}

/// `get_grouped_opcodes(3)`: hunks with up to three lines of context, a run of more than six
/// equal lines splitting two hunks; none when nothing changed.
fn grouped_opcodes(ops: &[Op]) -> Vec<Vec<Op>> {
    let mut codes = ops.to_vec();
    if codes.is_empty() {
        codes.push(Op {
            tag: Tag::Equal,
            a: (0, 1),
            b: (0, 1),
        });
    }
    let n = CONTEXT;
    if let Some(first) = codes.first_mut().filter(|op| op.tag == Tag::Equal) {
        first.a.0 = first.a.0.max(first.a.1.saturating_sub(n));
        first.b.0 = first.b.0.max(first.b.1.saturating_sub(n));
    }
    if let Some(last) = codes.last_mut().filter(|op| op.tag == Tag::Equal) {
        last.a.1 = last.a.1.min(last.a.0 + n);
        last.b.1 = last.b.1.min(last.b.0 + n);
    }
    let mut groups = Vec::new();
    let mut group = Vec::new();
    for mut op in codes {
        if op.tag == Tag::Equal && op.a.1 - op.a.0 > 2 * n {
            group.push(Op {
                tag: Tag::Equal,
                a: (op.a.0, op.a.1.min(op.a.0 + n)),
                b: (op.b.0, op.b.1.min(op.b.0 + n)),
            });
            groups.push(std::mem::take(&mut group));
            op.a.0 = op.a.0.max(op.a.1 - n);
            op.b.0 = op.b.0.max(op.b.1 - n);
        }
        group.push(op);
    }
    if !(group.is_empty() || group.len() == 1 && group[0].tag == Tag::Equal) {
        groups.push(group);
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(pairs: &[(&str, &str)]) -> Files {
        pairs
            .iter()
            .map(|(n, t)| ((*n).to_string(), (*t).to_string()))
            .collect()
    }

    fn one(name: &str, a: &str, b: &str) -> String {
        diff(Some(&files(&[(name, a)])), &files(&[(name, b)]))
    }

    // Expected texts are the reference's output for the same bundles.
    #[test]
    fn diffs_are_the_references() {
        assert_eq!(
            one("policy.toml", "a\nb\nc\n", "a\nx\nc\n"),
            "--- applied/policy.toml\n+++ current/policy.toml\n@@ -1,3 +1,3 @@\n a\n-b\n+x\n c\n"
        );
        let numbered = |marked: &[usize]| -> String {
            (1..=20)
                .map(|i| {
                    if marked.contains(&i) {
                        format!("{i}!\n")
                    } else {
                        format!("{i}\n")
                    }
                })
                .collect()
        };
        assert_eq!(
            one("r.md", &numbered(&[]), &numbered(&[2, 10, 19])),
            "--- applied/r.md\n+++ current/r.md\n@@ -1,5 +1,5 @@\n 1\n-2\n+2!\n 3\n 4\n 5\n\
             @@ -7,7 +7,7 @@\n 7\n 8\n 9\n-10\n+10!\n 11\n 12\n 13\n\
             @@ -16,5 +16,5 @@\n 16\n 17\n 18\n-19\n+19!\n 20\n"
        );
        assert_eq!(
            diff(
                Some(&files(&[("gone.md", "old\n"), ("same.md", "s\n")])),
                &files(&[("same.md", "s\n"), ("new.md", "n1\nn2"), ("empty.md", "")])
            ),
            "--- applied/gone.md\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n\
             --- /dev/null\n+++ current/new.md\n@@ -0,0 +1,2 @@\n+n1\n+n2\n"
        );
        assert_eq!(
            diff(None, &files(&[("policy.toml", "x = 1\r\ny = 2")])),
            "--- /dev/null\n+++ current/policy.toml\n@@ -0,0 +1,2 @@\n+x = 1\r\n+y = 2\n"
        );
        // Only the line breaks differ, and every line ends in "\n" once split.
        assert_eq!(one("p", "a\rb\x0bc", "a\r\nb\x0bc\n"), "");
        assert_eq!(diff(None, &Files::new()), "");
    }

    fn review(name: &str, a: &str, b: &str) -> String {
        review_diff(Some(&files(&[(name, a)])), &files(&[(name, b)]))
    }

    #[test]
    fn a_review_shows_every_changed_file_as_written() {
        // Lines that end in a line break: the reference's text.
        let (a, b) = ("a\nΩ 日 b\nc\n", "a\nΩ 日 x\nc\n");
        assert_eq!(review("p.toml", a, b), one("p.toml", a, b));
        // A last line without a line break is marked as `git diff` marks it, kept as context.
        assert_eq!(one("r.md", "x\n", "x"), "");
        assert_eq!(
            review("r.md", "x\n", "x"),
            "--- applied/r.md\n+++ current/r.md\n@@ -1 +1 @@\n-x\n+x\n\\ No newline at end of file\n"
        );
        assert_eq!(
            review("r.md", "a\nb\nc", "a\nx\nc"),
            "--- applied/r.md\n+++ current/r.md\n@@ -1,3 +1,3 @@\n a\n-b\n+x\n c\n\\ No newline at end of file\n"
        );
        // A carriage return the reference ends a line at, alone or before `\n`, written as
        // its escape.
        assert_eq!(one("r.md", "a\rb\n", "a\r\nb\n"), "");
        assert_eq!(
            review("r.md", "a\rb\n", "a\r\nb\n"),
            "--- applied/r.md\n+++ current/r.md\n@@ -1 +1,2 @@\n-a\\rb\n+a\\r\n+b\n"
        );
        assert_eq!(
            review("r.md", "a\u{b}\n", "a\u{c}\n"),
            "--- applied/r.md\n+++ current/r.md\n@@ -1 +1 @@\n-a\\u{b}\n+a\\u{c}\n"
        );
        // A backslash is doubled, so it never reads as an escape.
        assert_eq!(
            review("r.md", "x\\r\n", "x\r\n"),
            "--- applied/r.md\n+++ current/r.md\n@@ -1 +1 @@\n-x\\\\r\n+x\\r\n"
        );
        assert_eq!(written("\\u{1b}"), "\\\\u{1b}");
        assert_eq!(written("\u{1b}"), "\\u{1b}");
        // What a screen would turn into a space or drop, and spaces other than U+0020.
        assert_eq!(written("a\tb"), "a\\tb");
        assert_eq!(written("a\u{200b}b"), "a\\u{200b}b");
        assert_eq!(written("a\u{2028}b"), "a\\u{2028}b");
        assert_eq!(written("a\u{a0}b\u{3000}c d"), "a\\u{a0}b\\u{3000}c d");
        // A line not in NFC shows every character beyond ASCII; one in NFC shows them as they are.
        assert_eq!(written("caf\u{e9} Ω日"), "caf\u{e9} Ω日");
        assert_eq!(written("cafe\u{301} Ω日"), "cafe\\u{301} \\u{3a9}\\u{65e5}");
        // An empty file added or removed: its name, with no line.
        let none = Files::new();
        let empty = files(&[("e.md", "")]);
        assert_eq!(diff(Some(&none), &empty), "");
        assert_eq!(
            review_diff(Some(&none), &empty),
            "--- /dev/null\n+++ current/e.md\n"
        );
        assert_eq!(
            review_diff(Some(&empty), &none),
            "--- applied/e.md\n+++ /dev/null\n"
        );
        assert_eq!(review_diff(Some(&empty), &empty), "");
    }

    #[test]
    fn popular_lines_do_not_anchor_a_match_in_200_lines() {
        // a: "}" `count` times; b: `unique` other lines, then "}" `count` times.
        let removed = |unique: usize, count: usize| {
            let closing = vec!["}\n".to_string(); count];
            let mut b: Vec<String> = (0..unique).map(|i| format!("u{i}\n")).collect();
            b.extend(closing.clone());
            let mut out = String::new();
            unified_diff(&closing, &b, "f", "t", &mut out);
            let minus = out
                .lines()
                .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                .count();
            (out.lines().nth(2).map(str::to_string), minus)
        };
        // Four times in 200 lines, more than 200 / 100 + 1: not indexed, all replaced.
        assert_eq!(removed(196, 4), (Some("@@ -1,4 +1,200 @@".into()), 4));
        // Three times in 200 lines: still indexed, so all three match.
        assert_eq!(removed(197, 3), (Some("@@ -1,3 +1,200 @@".into()), 0));
        // Four times in 199 lines: no autojunk below 200 lines.
        assert_eq!(removed(195, 4), (Some("@@ -1,3 +1,198 @@".into()), 0));
    }

    #[test]
    fn folder_names_are_written_as_pathlib_writes_them() {
        for (path, want) in [
            ("./x//y/", "x/y"),
            (".", "."),
            ("", "."),
            ("./", "."),
            ("/", "/"),
            ("/a/b/", "/a/b"),
            ("a/../b", "a/../b"),
            ("a/./b/.", "a/b"),
            ("//a/b/", "//a/b"),
            ("///a/b/", "/a/b"),
            ("//", "//"),
            ("//.", "//"),
            ("///", "/"),
        ] {
            assert_eq!(py_path(Path::new(path)).to_string_lossy(), want, "{path:?}");
        }
    }

    #[test]
    fn a_bundle_with_file_problems_is_refused_as_it_is() {
        let problems = vec![Problem {
            file: "policy.toml".into(),
            at: At::File,
            kind: ProblemKind::NotUtf8,
        }];
        let bundle = Bundle {
            files: files(&[("rubrics/default.md", "x")]),
            ignored: vec!["notes/".into()],
            problems: problems.clone(),
        };
        assert_eq!(plan_apply(bundle, None), Err(problems));
    }

    #[test]
    fn a_link_swapped_in_after_the_listing_is_still_refused() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().expect("a temporary folder");
        let owner = fs::metadata(dir.path()).expect("stat").uid();
        fs::write(dir.path().join("real"), "x = 1\n").expect("write");
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("policy.toml"))
            .expect("symlink");
        let mut problems = Vec::new();
        let read = read_file(
            &dir.path().join("policy.toml"),
            "policy.toml",
            owner,
            &mut problems,
        );
        assert_eq!(read.expect("no error"), None);
        assert_eq!(
            problems,
            vec![Problem {
                file: "policy.toml".into(),
                at: At::File,
                kind: ProblemKind::Symlink,
            }]
        );
    }

    #[test]
    fn a_rubric_whose_name_is_not_utf8_is_still_read() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().expect("a temporary folder");
        fs::create_dir(dir.path().join(RUBRIC_DIR)).expect("mkdir");
        let name = OsStr::from_bytes(b"\xff.md");
        // APFS refuses such a name; Linux takes it.
        if fs::write(dir.path().join(RUBRIC_DIR).join(name), "x\n").is_err() {
            return;
        }
        let bundle = read_bundle(dir.path()).expect("read");
        assert_eq!(bundle.problems, []);
        assert_eq!(bundle.files, files(&[("rubrics/\u{fffd}.md", "x\n")]));
    }

    #[test]
    fn hashes_are_the_references() {
        assert_eq!(
            bundle_hash(&files(&[("a.md", "\"\\\x01\x7f\u{AC12}\n\t"), ("b", "")])),
            "a44d9113350b8ef3ceb1624f4115a3dc468707531ea2188bfd37b993c736368a"
        );
        assert_eq!(
            bundle_hash(&Files::new()),
            "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
        );
    }
}
