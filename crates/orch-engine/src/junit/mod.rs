//! JUnit XML reader for R2 results (port of `src/orch/checks/junit.py`, DESIGN §3.1 second
//! bullet, §8.1 items 3-4).
//!
//! The file is untrusted: it is written next to worker code inside the R2 container, and
//! code running in the test process can rewrite it (§3.1 v4). So the reader refuses DTDs and
//! entity declarations, any encoding other than UTF-8, and anything above a size cap, and it
//! never follows external references. What it returns is a normalized view that does not
//! depend on the runner: one entry per test id with status passed, failed, error or skipped.
//!
//! Formats: pytest (`--junitxml`; the manager injects `junit_family=xunit1` so each testcase
//! carries `file`), jest (jest-junit, with the templates `checks::criteria` injects), vitest
//! (`--reporter=junit`), gotestsum (`--junitfile`) and cargo nextest (junit profile).
//!
//! Test ids:
//! - pytest: the node id `path::Class::name[params]`, rebuilt from `file`/`classname`/`name`
//!   (`mangle_test_address` in pytest's junitxml is the inverse).
//! - everything else: `classname::name` (vitest and our jest templates put the file path in
//!   `classname`; gotestsum the package; nextest the binary).
//!
//! The XML itself is read by [`xml`], which accepts what expat accepts. Planned differences
//! from the reference:
//! - Errors are [`JunitError`] values with English text; the reference's Korean messages for
//!   the person are not carried (rule R5).
//! - A pytest suite total that `str.isdigit` accepts but `int()` refuses (a superscript
//!   digit) makes the reference raise a plain `ValueError`, which nothing catches; here it is
//!   a refused file ([`JunitError::UnreadableTotal`]).
//! - [`pytest_deselected`] saturates at `u64::MAX` where Python's integers do not.
//! - [`pytest_output_problem`] returns the outcome and the id; the reference's Korean
//!   sentence is not built.

pub mod own;
pub mod xml;
#[path = "xml_names.rs"]
mod xml_names;

/// Characters `str.isdigit` accepts and `int()` refuses (for the parity test).
pub use crate::pystr::DIGIT_NOT_DECIMAL;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::LazyLock;

use regex::Regex;
use regex::bytes::Regex as BytesRegex;

use crate::pystr::{
    decimal_number, py_decimal, py_digit, py_lines, py_rstrip, py_split, py_strip, py_word,
};
use crate::redact::redact;
use xml::Node;

/// Largest JUnit file accepted. The R2 `/out` tmpfs is larger, so the cap here is what
/// decides (the docker runner reads at most this + 1 bytes).
pub const MAX_JUNIT_BYTES: usize = 16 * 1024 * 1024;
/// Longest test id kept; longer ids are cut (they still compare equal run to run).
pub const MAX_ID_CHARS: usize = 2000;
const MESSAGE_CHARS: usize = 500;

/// Format names. [`parse_junit`]'s `runner` also accepts DoneCriterion.runner values.
pub const PYTEST: &str = "pytest";
pub const JEST: &str = "jest";
pub const VITEST: &str = "vitest";
pub const GOTESTSUM: &str = "gotestsum";
pub const NEXTEST: &str = "nextest";
pub const GENERIC: &str = "generic";
/// The runner's own words, read by [`own`]: no JUnit file is written.
pub const GO: &str = "go";
pub const CARGO: &str = "cargo";

const RUNNER_FORMAT: &[(&str, &str)] = &[
    ("pytest", PYTEST),
    ("jest", JEST),
    ("vitest", VITEST),
    ("go", GOTESTSUM),
    ("gotestsum", GOTESTSUM),
    ("cargo", NEXTEST),
    ("nextest", NEXTEST),
    ("cargo-nextest", NEXTEST),
];

const UTF8_NAMES: &[&str] = &["utf-8", "utf8", "us-ascii", "ascii"];

static ENCODING_DECL: LazyLock<BytesRegex> = LazyLock::new(|| {
    BytesRegex::new(r#"(?-u)\A<\?xml[^>]*?\bencoding\s*=\s*["']([A-Za-z0-9._-]+)["']"#)
        .expect("encoding declaration pattern")
});

/// The file was refused or could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JunitError {
    TooLarge {
        size: usize,
        max: usize,
    },
    NotUtf8,
    Dtd,
    Xml(xml::XmlError),
    /// The root element is neither `testsuites` nor `testsuite` (its tag, cleaned and cut).
    NotRoot(String),
    /// A pytest suite total disagrees with the elements it counts.
    Totals {
        attr: &'static str,
        declared: u64,
        found: usize,
    },
    /// A pytest suite total made of digits `int()` cannot read.
    UnreadableTotal {
        attr: &'static str,
    },
}

impl fmt::Display for JunitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { size, max } => {
                write!(f, "JUnit file too large ({size} bytes, limit {max})")
            }
            Self::NotUtf8 => f.write_str("JUnit file is not UTF-8"),
            Self::Dtd => f.write_str("JUnit file has a DTD or an entity declaration"),
            Self::Xml(e) => write!(f, "JUnit XML could not be read ({e})"),
            Self::NotRoot(tag) => write!(f, "JUnit root element is not a test suite ({tag})"),
            Self::Totals {
                attr,
                declared,
                found,
            } => write!(
                f,
                "JUnit totals disagree with the results ({attr}={declared}, {found} elements)"
            ),
            Self::UnreadableTotal { attr } => {
                write!(f, "JUnit total {attr} is not a decimal number")
            }
        }
    }
}

impl std::error::Error for JunitError {}

/// A test's normalized outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaseStatus {
    Passed,
    Failed,
    Error,
    Skipped,
}

impl CaseStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Error => "error",
            Self::Skipped => "skipped",
        }
    }

    /// Worst status wins when one id appears more than once.
    fn rank(self) -> u8 {
        match self {
            Self::Passed => 0,
            Self::Skipped => 1,
            Self::Error => 2,
            Self::Failed => 3,
        }
    }

    fn bad(self) -> bool {
        matches!(self, Self::Failed | Self::Error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseResult {
    pub id: String,
    pub status: CaseStatus,
    /// pytest xfail: the test failed as expected and is reported as skipped (§3.1 counts it).
    pub xfail: bool,
    /// pytest strict xfail that passed: reported as a failure, but the test body did not
    /// fail. A red check must not accept it (§3.2 item 6).
    pub xpass_strict: bool,
    /// The runner itself retried the test (nextest flakyFailure/rerunFailure). Counted as
    /// failed: the manager does its own reruns (§5 flaky tests).
    pub retried: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JunitReport {
    pub format: &'static str,
    /// Unique ids, sorted.
    pub cases: Vec<CaseResult>,
    /// Files or packages that failed to load, so their tests were never collected.
    pub collection_errors: Vec<String>,
    /// Not in JUnit at all; the caller fills it from runner output ([`pytest_deselected`]).
    pub deselected: u64,
    /// DN-18: (collection error id, module, name) of the Python import error each names
    /// ([`import_error`]), sorted. Worker-writable text: a hint for the build preview only.
    pub collection_missing: Vec<(String, String, String)>,
}

impl JunitReport {
    pub fn by_id(&self) -> HashMap<&str, &CaseResult> {
        self.cases.iter().map(|c| (c.id.as_str(), c)).collect()
    }

    fn count(&self, status: CaseStatus) -> usize {
        self.cases.iter().filter(|c| c.status == status).count()
    }

    /// Tests the runner reported (any status). Collection errors are not tests.
    pub fn collected(&self) -> usize {
        self.cases.len()
    }

    pub fn passed(&self) -> usize {
        self.count(CaseStatus::Passed)
    }

    pub fn failed(&self) -> usize {
        self.count(CaseStatus::Failed)
    }

    pub fn errors(&self) -> usize {
        self.count(CaseStatus::Error)
    }

    /// Skipped tests, xfail included.
    pub fn skipped(&self) -> usize {
        self.count(CaseStatus::Skipped)
    }

    pub fn xfail(&self) -> usize {
        self.cases.iter().filter(|c| c.xfail).count()
    }

    /// skip + xfail + deselect, the number §3.1 `expect.skipped` bounds.
    pub fn skipped_total(&self) -> u64 {
        (self.skipped() as u64).saturating_add(self.deselected)
    }

    /// The counts by name, in the reference's order.
    pub fn counts(&self) -> [(&'static str, u64); 8] {
        [
            ("collected", self.collected() as u64),
            ("passed", self.passed() as u64),
            ("failed", self.failed() as u64),
            ("errors", self.errors() as u64),
            ("skipped", self.skipped() as u64),
            ("xfail", self.xfail() as u64),
            ("deselected", self.deselected),
            ("collection_errors", self.collection_errors.len() as u64),
        ]
    }
}

/// Map a DoneCriterion.runner value to a JUnit format name (`None`: unknown).
pub fn format_for_runner(runner: &str) -> Option<&'static str> {
    let key = py_strip(runner).to_lowercase();
    RUNNER_FORMAT
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, f)| *f)
}

// ---------------------------------------------------------------------------
// Safe loading

fn check_bytes(data: &[u8], max_bytes: usize) -> Result<&str, JunitError> {
    if data.len() > max_bytes {
        return Err(JunitError::TooLarge {
            size: data.len(),
            max: max_bytes,
        });
    }
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    if data.starts_with(b"\xff\xfe")
        || data.starts_with(b"\xfe\xff")
        || data.starts_with(b"\x00\x00\xfe\xff")
    {
        return Err(JunitError::NotUtf8);
    }
    let text = std::str::from_utf8(data).map_err(|_| JunitError::NotUtf8)?;
    let lead = data.trim_ascii_start();
    if let Some(m) = ENCODING_DECL.captures(lead) {
        let name = String::from_utf8_lossy(&m[1]).to_ascii_lowercase();
        if !UTF8_NAMES.contains(&name.as_str()) {
            return Err(JunitError::NotUtf8);
        }
    }
    let upper = data.to_ascii_uppercase();
    let has = |needle: &[u8]| upper.windows(needle.len()).any(|w| w == needle);
    if has(b"<!DOCTYPE") || has(b"<!ENTITY") {
        return Err(JunitError::Dtd);
    }
    Ok(text)
}

// ---------------------------------------------------------------------------
// Normalization

/// Control, format (bidi, zero width) and line/paragraph separator characters. (Surrogates,
/// the reference's fifth category, cannot occur in a Rust string.)
static DROP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]+").expect("drop class"));

/// Drop invisible and control characters, cut to `limit` characters. `flatten` turns tabs
/// and newlines into spaces first (messages); ids just lose them.
fn clean(text: Option<&str>, limit: usize, flatten: bool) -> String {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return String::new();
    };
    let joined;
    let text = if flatten {
        joined = py_split(text).collect::<Vec<_>>().join(" ");
        joined.as_str()
    } else {
        text
    };
    let kept = DROP.replace_all(text, "");
    match kept.char_indices().nth(limit) {
        Some((i, _)) => kept[..i].to_owned(),
        None => kept.into_owned(),
    }
}

fn cut(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}

/// `root` itself when it is a `testsuite`, else every `testsuite` under it.
fn suites<'a>(root: Node<'a>) -> Vec<Node<'a>> {
    if root.tag() == "testsuite" {
        vec![root]
    } else {
        root.iter("testsuite").collect()
    }
}

fn detect(root: Node<'_>) -> &'static str {
    let mut names: BTreeSet<&str> = BTreeSet::new();
    names.insert(root.get("name").unwrap_or(""));
    names.extend(suites(root).iter().map(|s| s.get("name").unwrap_or("")));
    if names.contains("pytest tests") || names.contains("pytest") {
        return PYTEST;
    }
    if names.contains("jest tests") {
        return JEST;
    }
    if names.contains("vitest tests") {
        return VITEST;
    }
    if names.contains("nextest-run") {
        return NEXTEST;
    }
    if root
        .iter("property")
        .any(|p| p.get("name") == Some("go.version"))
    {
        return GOTESTSUM;
    }
    if root
        .iter("skipped")
        .any(|s| s.get("type").unwrap_or("").starts_with("pytest."))
    {
        return PYTEST;
    }
    GENERIC
}

fn dotted_to_path(dotted: &str) -> String {
    format!("{}.py", dotted.replace('.', "/"))
}

/// Rebuild the pytest node id (inverse of pytest's `mangle_test_address`).
fn pytest_id(classname: &str, name: &str, file: Option<&str>) -> String {
    if classname.is_empty() {
        // Module-level entry: collection error or a module skipped at collection.
        return match file {
            Some(f) => f.to_owned(),
            None => dotted_to_path(name),
        };
    }
    if let Some(file) = file {
        // pytest drops only a ".py" suffix from the dotted path; a file another collector
        // reads (a doctest `test*.txt`, a custom python_files name kept by a plugin) keeps
        // its suffix: classname "tests.helpers.testx.txt" for "tests/helpers/testx.txt"
        // (review round 4, U1: such cases must map to their file to be placed).
        let module = file.strip_suffix(".py").unwrap_or(file).replace('/', ".");
        if classname == module {
            return format!("{file}::{name}");
        }
        if let Some(rest) = classname.strip_prefix(&format!("{module}.")) {
            let mut parts = vec![file];
            parts.extend(rest.split('.'));
            parts.push(name);
            return parts.join("::");
        }
    }
    // No usable `file` (xunit2, or a test inherited from another module): trailing
    // components that start with an upper-case letter are classes (pytest's default
    // `python_classes = Test*`), the rest is the module path.
    // P1a-DEFAULT: a guess; the manager always injects junit_family=xunit1.
    let parts: Vec<&str> = classname.split('.').collect();
    let mut i = parts.len();
    while i > 1 && parts[i - 1].chars().next().is_some_and(char::is_uppercase) {
        i -= 1;
    }
    let mut out = vec![dotted_to_path(&parts[..i].join("."))];
    out.extend(parts[i..].iter().map(|p| (*p).to_owned()));
    out.push(name.to_owned());
    out.join("::")
}

fn message(el: Option<Node<'_>>) -> String {
    let Some(el) = el else {
        return String::new();
    };
    let raw = el
        .get("message")
        .filter(|m| !m.is_empty())
        .unwrap_or(el.text());
    // Masked before it is cut: what is left of a secret then may not look like one.
    clean(Some(&redact(raw)), MESSAGE_CHARS, true)
}

/// The normalized case and whether it is a collection (load) error.
fn case(fmt: &str, tc: Node<'_>) -> (CaseResult, bool) {
    let classname = clean(tc.get("classname"), MAX_ID_CHARS, false);
    let name = clean(tc.get("name"), MAX_ID_CHARS, false);
    let tid = if fmt == PYTEST {
        let file = clean(tc.get("file"), MAX_ID_CHARS, false);
        pytest_id(
            &classname,
            &name,
            Some(file.as_str()).filter(|f| !f.is_empty()),
        )
    } else if classname.is_empty() {
        name.clone()
    } else {
        format!("{classname}::{name}")
    };
    let tid = cut(&tid, MAX_ID_CHARS).to_owned();

    let failure = tc.find("failure");
    let error = tc.find("error");
    let skipped = tc.find("skipped");
    let retried = ["flakyFailure", "flakyError", "rerunFailure", "rerunError"]
        .iter()
        .any(|t| tc.find(t).is_some());
    let mut xfail = false;
    let mut xpass_strict = false;
    let mut collection = false;
    let (status, msg) = if let Some(failure) = failure {
        let msg = message(Some(failure));
        xpass_strict = fmt == PYTEST && msg.starts_with("[XPASS(strict)]");
        // vitest reports a test file that failed to load as a testcase named after the file.
        collection = fmt == VITEST && !classname.is_empty() && classname == name;
        // gotestsum reports a package that failed before its tests ran (build error, TestMain
        // exit) as a synthetic TestMain failure.
        collection = collection || (fmt == GOTESTSUM && name == "TestMain");
        (CaseStatus::Failed, msg)
    } else if let Some(error) = error {
        let msg = message(Some(error));
        // pytest: append_collect_error writes message "collection failure". jest-junit
        // (reportTestSuiteErrors) writes <error> only for a suite that failed to run.
        collection = (fmt == PYTEST && msg == "collection failure") || fmt == JEST;
        (CaseStatus::Error, msg)
    } else if retried {
        (CaseStatus::Failed, "runner retried this test".to_owned())
    } else if let Some(skipped) = skipped {
        xfail = fmt == PYTEST && skipped.get("type") == Some("pytest.xfail");
        (CaseStatus::Skipped, message(Some(skipped)))
    } else {
        (CaseStatus::Passed, String::new())
    };
    let case = CaseResult {
        id: tid,
        status,
        xfail,
        xpass_strict,
        retried,
        message: msg,
    };
    (case, collection)
}

/// Parse one JUnit file. `runner` (a DoneCriterion.runner value) picks the format; without
/// it the format is detected from suite names. `max_bytes` is [`MAX_JUNIT_BYTES`] unless a
/// caller has its own cap.
pub fn parse_junit(
    data: &[u8],
    runner: Option<&str>,
    max_bytes: usize,
) -> Result<JunitReport, JunitError> {
    let doc = xml::parse(check_bytes(data, max_bytes)?).map_err(JunitError::Xml)?;
    let root = doc.root();
    if root.tag() != "testsuites" && root.tag() != "testsuite" {
        return Err(JunitError::NotRoot(clean(Some(root.tag()), 50, false)));
    }
    let fmt = runner
        .and_then(format_for_runner)
        .unwrap_or_else(|| detect(root));
    if fmt == PYTEST {
        check_pytest_totals(root)?;
    }

    let mut merged: BTreeMap<String, CaseResult> = BTreeMap::new();
    let mut collection_errors: BTreeSet<String> = BTreeSet::new();
    let mut missing: BTreeMap<String, (String, String)> = BTreeMap::new();
    for tc in root.iter("testcase") {
        let (case, collection) = case(fmt, tc);
        if collection {
            if let Some(found) = collection_import_error(tc) {
                missing.entry(case.id.clone()).or_insert(found);
            }
            collection_errors.insert(case.id);
            continue;
        }
        match merged.get(&case.id) {
            Some(prev) if case.status.rank() <= prev.status.rank() => {}
            _ => {
                merged.insert(case.id.clone(), case);
            }
        }
    }
    Ok(JunitReport {
        format: fmt,
        cases: merged.into_values().collect(),
        collection_errors: collection_errors.into_iter().collect(),
        deselected: 0,
        collection_missing: missing
            .into_iter()
            .map(|(id, (module, name))| (id, module, name))
            .collect(),
    })
}

/// DN-18: a Python import error as pytest writes it in a failure, a setup error, an
/// `importorskip` skip or a collection error ("No module named 'x'", "cannot import name 'n'
/// from 'x'").
static IMPORT_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"No module named '([A-Za-z_][A-Za-z0-9_.]{0,200})'",
        r"|cannot import name '([^'\n]{1,200})' from '([A-Za-z_][A-Za-z0-9_.]{0,200})'",
    ))
    .expect("import error pattern")
});

/// (module, name) of the last Python import error in `text`, else `None` (DN-18). The name
/// is "" for "No module named 'module'", the missing name for "cannot import name 'name'
/// from 'module'". The last one: a collection error's traceback quotes source lines before
/// the error line.
pub fn import_error(text: &str) -> Option<(String, String)> {
    let last = IMPORT_ERROR.captures_iter(text).last()?;
    let (module, name) = match last.get(1) {
        Some(missing) => (missing.as_str(), ""),
        None => (&last[3], &last[2]),
    };
    let module = module.trim_end_matches('.');
    (!module.is_empty()).then(|| (module.to_owned(), name.to_owned()))
}

fn collection_import_error(tc: Node<'_>) -> Option<(String, String)> {
    let el = tc.find("error").or_else(|| tc.find("failure"))?;
    import_error(&format!(
        "{}\n{}",
        el.get("message").unwrap_or(""),
        el.text()
    ))
}

/// (testsuite attribute, element) pairs pytest's junitxml counts one for one: every
/// `<failure>`, `<error>` and `<skipped>` it writes adds one to the suite's total.
const PYTEST_TOTALS: &[(&str, &str)] = &[
    ("failures", "failure"),
    ("errors", "error"),
    ("skipped", "skipped"),
];

/// pytest writes the suite totals with the elements; a file whose totals and elements
/// disagree was edited after pytest wrote it (§3.1 v4: code in the test process can).
///
/// P1a-DEFAULT: pytest format only (nextest counts retries in `failures`); a total that is
/// absent or not a number is not compared; nested suites are skipped.
fn check_pytest_totals(root: Node<'_>) -> Result<(), JunitError> {
    for suite in suites(root) {
        if suite.iter("testsuite").any(|s| !s.same(&suite)) {
            continue;
        }
        for &(attr, tag) in PYTEST_TOTALS {
            let raw = py_strip(suite.get(attr).unwrap_or(""));
            if raw.is_empty() || !raw.chars().all(py_digit) {
                continue;
            }
            if !raw.chars().all(py_decimal) {
                return Err(JunitError::UnreadableTotal { attr });
            }
            let declared = decimal_number(raw).unwrap_or(u64::MAX);
            let found = suite.iter(tag).count();
            if declared != found as u64 {
                return Err(JunitError::Totals {
                    attr,
                    declared,
                    found,
                });
            }
        }
    }
    Ok(())
}

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("ansi pattern"));
/// The header of pytest's short test summary ("=== short test summary info ===").
static SHORT_SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:=+ short test summary info =+)\z").expect("summary pattern")
});
/// A line of that block: an outcome word in capitals, then the node id.
static SHORT_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:([A-Z][A-Z_]*(?:\[[^\]]*\])?(?: \([^)]*\))?) (.+))\z")
        .expect("summary line pattern")
});

/// A test pytest's short test summary names as FAILED or ERROR that the JUnit file shows as
/// passed or skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputProblem {
    /// "FAILED" or "ERROR".
    pub outcome: String,
    /// The test id, cleaned and cut to 200 characters.
    pub id: String,
}

impl fmt::Display for OutputProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pytest output shows {} for a test the JUnit file shows as passed or skipped: {}",
            self.outcome, self.id
        )
    }
}

/// A test pytest's short test summary names as FAILED or ERROR that the JUnit file shows as
/// passed or skipped.
///
/// P1a-DEFAULT (§3.1 v4): pytest prints its short test summary after the JUnit file is
/// written, so code that rewrites the file at exit (an `atexit` hook, then `os._exit(0)`)
/// still leaves the real outcome on stdout. Only lines of a block under the "short test
/// summary info" header count, and only ids that are tests of the JUnit file: an inner run's
/// output that a meta-test prints (pytester, a subprocess) names its own tests. Not seen: a
/// block pushed out of the output tail, a criterion that hides the block (`-rN`), node ids
/// printed relative to another directory than the JUnit names, and code in the test process
/// that rewrites the file while pytest writes it and ends the process before the summary
/// (review round 4, U3). That in-process residual is left to the tripwires and the judge
/// until a result channel outside the test process (§3.1, §8.1 item 3: next step).
pub fn pytest_output_problem(report: &JunitReport, output: &str) -> Option<OutputProblem> {
    let ok_ids: BTreeSet<&str> = report
        .cases
        .iter()
        .filter(|c| !c.status.bad())
        .map(|c| c.id.as_str())
        .collect();
    if ok_ids.is_empty() {
        return None;
    }
    let plain = ANSI.replace_all(output, "");
    let mut in_block = false;
    for line in py_lines(&plain) {
        if SHORT_SUMMARY.is_match(py_strip(line)) {
            in_block = true;
            continue;
        }
        let caps = if in_block {
            SHORT_LINE.captures(py_rstrip(line))
        } else {
            None
        };
        let Some(caps) = caps else {
            in_block = false;
            continue;
        };
        let outcome = &caps[1];
        if outcome != "FAILED" && outcome != "ERROR" {
            continue;
        }
        let rest = caps.get(2).map_or("", |m| m.as_str());
        // "<id> - <message>"; an id may hold " - " itself (a parameter), so try each cut.
        let cuts = std::iter::once(rest).chain(
            rest.char_indices()
                .filter(|&(i, _)| rest[i..].starts_with(" - "))
                .map(|(i, _)| &rest[..i]),
        );
        if let Some(hit) = cuts.into_iter().find(|c| ok_ids.contains(c)) {
            return Some(OutputProblem {
                outcome: outcome.to_owned(),
                id: clean(Some(hit), 200, false),
            });
        }
    }
    None
}

static DESELECTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\p{Nd}+ deselected").expect("deselected pattern"));

/// Deselected count from pytest terminal output (JUnit does not record it).
///
/// P1a-DEFAULT: read from the stdout tail ("collected 9 items / 2 deselected", "7 passed, 2
/// deselected in 0.1s"); the largest number wins. Worker code can only print a larger
/// number, which makes its own check stricter. The reference's pattern is
/// `\b(\d+) deselected\b`; its word boundaries are checked by hand (rule R7 keeps
/// lookaround out of patterns, and Python's `\w` is not the `regex` crate's).
pub fn pytest_deselected(output: &str) -> u64 {
    let mut best = 0;
    for m in DESELECTED.find_iter(output) {
        let before = output[..m.start()].chars().next_back();
        let after = output[m.end()..].chars().next();
        if before.is_some_and(py_word) || after.is_some_and(py_word) {
            continue;
        }
        let digits = &m.as_str()[..m.as_str().len() - " deselected".len()];
        best = best.max(decimal_number(digits).unwrap_or(0));
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(doc: &str, runner: Option<&str>) -> Result<JunitReport, JunitError> {
        parse_junit(doc.as_bytes(), runner, MAX_JUNIT_BYTES)
    }

    #[test]
    fn pytest_ids_and_statuses() {
        let doc = r#"<testsuites><testsuite name="pytest" failures="1" errors="1" skipped="1">
            <testcase classname="tests.test_a" name="test_ok" file="tests/test_a.py"/>
            <testcase classname="tests.test_a.TestK" name="test_f" file="tests/test_a.py">
              <failure message="[XPASS(strict)] boom"/></testcase>
            <testcase classname="" name="tests.test_b" file="tests/test_b.py">
              <error message="collection failure">No module named 'foo.bar'</error></testcase>
            <testcase classname="pkg.mod.TestC" name="test_x">
              <skipped type="pytest.xfail" message="x"/></testcase>
        </testsuite></testsuites>"#;
        let r = parse(doc, None).expect("parses");
        assert_eq!(r.format, PYTEST);
        let ids: Vec<_> = r.cases.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "pkg/mod.py::TestC::test_x",
                "tests/test_a.py::TestK::test_f",
                "tests/test_a.py::test_ok"
            ]
        );
        assert!(r.cases[0].xfail && r.cases[1].xpass_strict);
        assert_eq!(r.collection_errors, ["tests/test_b.py"]);
        assert_eq!(
            r.collection_missing,
            [("tests/test_b.py".into(), "foo.bar".into(), String::new())]
        );
    }

    #[test]
    fn refusals() {
        assert_eq!(parse("<a/>", None), Err(JunitError::NotRoot("a".into())));
        assert_eq!(
            parse("<!DOCTYPE x><testsuite/>", None),
            Err(JunitError::Dtd)
        );
        assert_eq!(
            parse("<?xml version='1.0' encoding='latin1'?><testsuite/>", None),
            Err(JunitError::NotUtf8)
        );
        let totals = r#"<testsuite name="pytest" failures="2"><testcase name="a"><failure/></testcase></testsuite>"#;
        assert!(matches!(
            parse(totals, None),
            Err(JunitError::Totals {
                declared: 2,
                found: 1,
                ..
            })
        ));
        let odd = r#"<testsuite name="pytest" failures="&#xb2;"/>"#;
        assert_eq!(
            parse(odd, None),
            Err(JunitError::UnreadableTotal { attr: "failures" })
        );
        assert!(matches!(
            parse_junit(b"<testsuite/>", None, 5),
            Err(JunitError::TooLarge { size: 12, max: 5 })
        ));
    }

    #[test]
    fn output_checks() {
        let doc = r#"<testsuite name="pytest"><testcase classname="t" name="a" file="t.py"/></testsuite>"#;
        let r = parse(doc, None).expect("parses");
        let out = "x\n=== short test summary info ===\nFAILED t.py::a - boom\n";
        assert_eq!(
            pytest_output_problem(&r, out).map(|p| p.id),
            Some("t.py::a".into())
        );
        assert_eq!(pytest_output_problem(&r, "FAILED t.py::a - boom"), None);
        assert_eq!(
            pytest_deselected("collected 9 items / 2 deselected\n7 passed, 12 deselected"),
            12
        );
        assert_eq!(pytest_deselected("x2 deselected 3 deselectedx"), 0);
        assert_eq!(
            import_error("No module named 'a.b.'\ncannot import name 'n' from 'm'"),
            Some(("m".into(), "n".into()))
        );
    }
}
