//! CLI version ranges and `--help` reading (Python reference `src/orch/adapters/base.py`,
//! DESIGN.md §4.7). Lookarounds of the reference patterns are checked in code here, since the
//! `regex` crate has none (crates/orch-engine/PORTING.md R7).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;

/// A parsed `X.Y.Z` version.
pub type Version = (u64, u64, u64);

static VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([0-9]+)\.([0-9]+)\.([0-9]+)").unwrap());
static CLAUSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(>=|<=|==|>|<)\s*([0-9]+(?:\.[0-9]+){0,2})\s*$").unwrap());

/// First `X.Y.Z` in `text`, e.g. "2.1.336 (Claude Code)" -> (2, 1, 336). Digits are ASCII; a
/// part too large for `u64` gives `None`.
pub fn parse_version(text: &str) -> Option<Version> {
    let c = VERSION_RE.captures(text)?;
    Some((c[1].parse().ok()?, c[2].parse().ok()?, c[3].parse().ok()?))
}

/// Canonical `X.Y.Z` of a version.
pub fn version_text(v: Version) -> String {
    format!("{}.{}.{}", v.0, v.1, v.2)
}

/// A spec clause the range reader does not understand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadVersionSpec(pub String);

impl std::fmt::Display for BadVersionSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bad version clause: {:?}", self.0)
    }
}

impl std::error::Error for BadVersionSpec {}

fn pad(bound: &str) -> Option<Version> {
    let mut parts = bound.split('.').map(|p| p.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next().unwrap_or(Some(0))?,
        parts.next().unwrap_or(Some(0))?,
    ))
}

/// Check `version` against a comma-separated spec such as ">=1.5.24,<1.6". `None` is never in
/// range.
pub fn version_in_range(version: Option<Version>, spec: &str) -> Result<bool, BadVersionSpec> {
    let Some(v) = version else {
        return Ok(false);
    };
    for clause in spec.split(',').map(str::trim).filter(|c| !c.is_empty()) {
        let c = CLAUSE_RE
            .captures(clause)
            .ok_or_else(|| BadVersionSpec(clause.to_string()))?;
        let bound = pad(&c[2]).ok_or_else(|| BadVersionSpec(clause.to_string()))?;
        let ok = match &c[1] {
            ">=" => v >= bound,
            "<=" => v <= bound,
            "==" => v == bound,
            ">" => v > bound,
            _ => v < bound,
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// True when `version` is inside `spec` (`Capability::tested_versions`) or, as canonical
/// `X.Y.Z`, among `allowed` (versions orch followed after its free checks).
pub fn version_allowed<'a>(
    version: Option<Version>,
    spec: &str,
    allowed: impl IntoIterator<Item = &'a str>,
) -> Result<bool, BadVersionSpec> {
    let Some(v) = version else {
        return Ok(false);
    };
    if version_in_range(Some(v), spec)? {
        return Ok(true);
    }
    let text = version_text(v);
    Ok(allowed
        .into_iter()
        .any(|a| parse_version(a).map(version_text).as_deref() == Some(text.as_str())))
}

// ------------------------------------------------------------------------------ forced upgrade

const CLI_NAME: &str =
    r"(?:claude(?: code)?|agy|antigravity|the cli|the client|the app|your (?:cli|client|app))";

static UPGRADE_NOTICE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:available|new version)\b").unwrap());
static UPGRADE_REFUSAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)^.*?(?:(?:please|you must|you need to|must)\s+(?:upgrade|update)(?:\s+{CLI_NAME})?\s+to\s+continue\b|\b(?:this|your|cli|client|claude code|claude|agy|antigravity)(?: (?:cli|client|app))?(?: version)?(?: v?\d[\w.\-]*)? (?:is )?no longer supported|\b(?:upgrade|update) required\b[^.]*?\brun\s+[`'"]?(?:claude|agy) (?:update|upgrade)\b)"#
    ))
    .unwrap()
});

/// Whether a CLI stderr text refuses to run because the vendor no longer accepts its version
/// (a forced upgrade, §4.7; the reference's `UPGRADE_REQUIRED_RE.search`). Only a refusal of
/// this CLI counts: an "available" notice, a settings update or another tool's minimum version
/// does not. As in the reference, the notice exclusion reads the first line only.
pub fn is_upgrade_required(text: &str) -> bool {
    let first = text.split('\n').next().unwrap_or("");
    !UPGRADE_NOTICE_RE.is_match(first) && UPGRADE_REFUSAL_RE.is_match(text)
}

// ------------------------------------------------------------------------------ --help reading

static FLAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(--[a-zA-Z][\w-]*|-[a-zA-Z])\b").unwrap());
static OPTION_LINE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^( *)--?[a-zA-Z]").unwrap());
static INLINE_DESC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^( *)\S.*?( {2,})\S").unwrap());
static COLUMN_GAP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" {2,}").unwrap());
static COMMANDS_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:commands|available (?:sub-?)?commands|subcommands)\s*:\s*$").unwrap()
});
static COMMAND_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]*$").unwrap());

/// Without any inline description, option lines may be indented this much more than the
/// least indented one (GNU puts long-only options at 6, short ones at 2).
const NO_DESC_INDENT_SLACK: usize = 5;

/// Python `str.splitlines()`: the line breaks it knows, `\r\n` counted once.
pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let is_break = matches!(
            c,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if is_break {
            out.push(&text[start..i]);
            let mut next = i + c.len_utf8();
            if c == '\r' && chars.peek().map(|&(_, n)| n) == Some('\n') {
                chars.next();
                next += 1;
            }
            start = next;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// Python `str.isspace()` for one character: Unicode whitespace plus the separators
/// U+001C to U+001F.
pub(crate) fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// Python `str.expandtabs(8)` (lines hold no line breaks here).
fn expand_tabs(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut col = 0usize;
    for c in line.chars() {
        if c == '\t' {
            let n = 8 - col % 8;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push(c);
            col += 1;
        }
    }
    out
}

fn char_col(s: &str, byte: usize) -> usize {
    s[..byte].chars().count()
}

/// The reference's `_FLAG_RE.findall`: flags not preceded by a word character or `-`.
fn find_flags(text: &str, found: &mut BTreeSet<String>) {
    let mut at = 0;
    while let Some(m) = FLAG_RE.find_at(text, at) {
        let prev = text[..m.start()].chars().next_back();
        if prev.is_some_and(|p| p == '-' || p.is_alphanumeric() || p == '_' || is_word_mark(p)) {
            // Lookbehind failed here: try again one character further, like the backtracking
            // engine would.
            at = m.start() + text[m.start()..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        found.insert(m.as_str().to_string());
        at = m.end();
    }
}

/// Characters `\w` matches besides letters, digits and `_` (combining marks and connector
/// punctuation), so the code-side lookbehind agrees with the reference's `[\w-]`.
fn is_word_mark(c: char) -> bool {
    let mut buf = [0u8; 4];
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\w$").unwrap());
    WORD.is_match(c.encode_utf8(&mut buf))
}

/// Flags a CLI's `--help` lists in its option column (§4.7 detection).
///
/// Strict: only lines whose first non-space character is `-` count, and only the text before
/// the first run of 2+ spaces. Description lines are told apart by indentation: a dash-led line
/// at the usual description column or beyond is a continuation, not an option. `loose`: every
/// `--flag` or `-f` token anywhere in the text.
pub fn flags_from_help(help_text: &str, loose: bool) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    if loose {
        find_flags(help_text, &mut found);
        return found;
    }
    let lines: Vec<String> = split_lines(help_text)
        .into_iter()
        .map(|l| expand_tabs(l).trim_end_matches(py_space).to_string())
        .collect();
    let option_lines: Vec<(usize, &str)> = lines
        .iter()
        .filter_map(|l| OPTION_LINE_RE.captures(l).map(|c| (c[1].len(), l.as_str())))
        .collect();
    if option_lines.is_empty() {
        return found;
    }
    let mut desc_cols: BTreeMap<usize, usize> = BTreeMap::new();
    for (_, l) in &option_lines {
        if let Some(c) = INLINE_DESC_RE.captures(l) {
            *desc_cols
                .entry(char_col(l, c.get(2).unwrap().end()))
                .or_default() += 1;
        }
    }
    let limit = if desc_cols.is_empty() {
        option_lines.iter().map(|&(i, _)| i).min().unwrap() + NO_DESC_INDENT_SLACK
    } else {
        // Most common column; on a tie the leftmost one (stricter).
        desc_cols
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
            .map(|(&col, _)| col)
            .unwrap()
    };
    for (indent, line) in option_lines {
        if indent >= limit {
            continue;
        }
        let stripped = line.trim_matches(py_space);
        let column = COLUMN_GAP_RE.splitn(stripped, 2).next().unwrap_or("");
        find_flags(column, &mut found);
    }
    found
}

/// Sub-command names a `--help` lists under a "Commands:" style header. Only lines at the
/// section's least indent count; `plugin|plugins` yields both names.
pub fn commands_from_help(help_text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let lines: Vec<String> = split_lines(help_text)
        .into_iter()
        .map(|l| expand_tabs(l).trim_end_matches(py_space).to_string())
        .collect();
    let starts_space = |l: &str| l.chars().next().is_some_and(py_space);
    let mut i = 0;
    while i < lines.len() {
        if !COMMANDS_HEADER_RE.is_match(lines[i].trim_matches(py_space)) || starts_space(&lines[i])
        {
            i += 1;
            continue;
        }
        let mut block: Vec<(usize, &str)> = Vec::new();
        i += 1;
        while i < lines.len() && (lines[i].is_empty() || starts_space(&lines[i])) {
            let l = &lines[i];
            let stripped = l.trim_matches(py_space);
            if !stripped.is_empty() {
                let indent = l.chars().count() - l.trim_start_matches(py_space).chars().count();
                block.push((indent, stripped));
            }
            i += 1;
        }
        let Some(indent) = block.iter().map(|&(n, _)| n).min() else {
            continue;
        };
        for (n, text) in block {
            if n != indent {
                continue;
            }
            let first = text.split(py_space).find(|w| !w.is_empty()).unwrap_or("");
            for name in first.split('|') {
                if COMMAND_NAME_RE.is_match(name) {
                    found.insert(name.to_string());
                }
            }
        }
    }
    found
}
