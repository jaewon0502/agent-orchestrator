//! Card intake, first half (`src/orch/cards.py`): reading a card file and the checks that
//! need only the card itself (§3.2 item 1): text, paths, `done_criteria` argv and the
//! runner class a card needs (§6.1, §7.1).
//!
//! Every refusal is an [`IntakeError`]: a stable [`Code`] callers match on, the card it is
//! about, and a [`Why`] that carries what the reference's Korean sentence needs. The
//! sentences themselves are not here (engine sources hold no Hangul); the parity test
//! renders them and compares them with the reference word for word.
//!
//! Differences from the reference, each a crash or a value Rust cannot hold there:
//! - An argv entry the run plan refuses (an empty entry after the runner's prefix) is
//!   [`Code::Argv`] with [`Why::Junit`]; the reference raises a bare `ValueError` out of
//!   `parse_cards`.
//! - A lone surrogate escape, and nesting the reference's recursion limit would stop, are
//!   [`Code::Json`] (see `pyjson`).
//! - An integer beyond `i64` is kept saturated (`timeout_min` and `expect` counts): every
//!   check gives the same answer on it, and a stored count that large is never reached.
//!
//! One rule is stricter on purpose: Jest and Vitest `-c` and `-u` are refused with a value
//! too (`-c=x.js`, `-cx.js`, see `short_letters`) and with two dashes (`--c`, `--u`), where
//! the reference let them through.

use std::sync::LazyLock;

use regex::Regex;

use crate::criteria::{self, Refused};
use crate::model::{Acceptance, CardKind, CardSpec, DoneCriterion, Effect, Expect, Size};
use crate::phase0::proof::valid_id;
use crate::pyjson::{self, Json, JsonError};
use crate::pystr::py_strip;
use crate::{casefold, redact};

pub const TIMEOUT_MIN: i64 = 1;
pub const TIMEOUT_MAX: i64 = 720;
/// P1a-DEFAULT: size limits of one card file.
pub const MAX_CARDS: usize = 200;
pub const TITLE_MAX: usize = 200;
pub const INSTRUCTIONS_MAX: usize = 20_000;
pub const LIST_MAX: usize = 64;
pub const ARGV_MAX: usize = 64;
pub const ARG_MAX_CHARS: usize = 1000;
pub const PATH_MAX_CHARS: usize = 400;

/// Python's `re.match(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")`: `$` also matches before a
/// final newline.
static SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9._-]{0,63}\n?\z").expect("slug pattern"));

/// A slug the reference accepts as a card's name.
#[must_use]
pub fn slug_ok(slug: &str) -> bool {
    SLUG_RE.is_match(slug)
}

/// `ids.is_id(slug)` for a text that passed [`slug_ok`]: one id letter, then decimal digits
/// worth at least 1 (cards at least five). Like the reference's `^C(\d+)$`, a final newline
/// is allowed, and any number of digits counts.
fn slug_is_id(slug: &str) -> bool {
    let text = slug.strip_suffix('\n').unwrap_or(slug);
    let mut chars = text.chars();
    let Some(letter) = chars.next() else {
        return false;
    };
    if !"RGCLAVME".contains(letter) {
        return false;
    }
    let digits = chars.as_str();
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && digits.bytes().any(|b| b != b'0')
        && (letter != 'C' || digits.len() >= 5)
}

/// Stable error codes; callers match on [`Code::as_str`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Code {
    Json,
    Shape,
    EmptyFile,
    TooMany,
    UnknownKey,
    DupKey,
    ManagerField,
    Missing,
    Type,
    Enum,
    Empty,
    Text,
    Secret,
    Slug,
    DupSlug,
    SlugTaken,
    Path,
    Timeout,
    Number,
    KindField,
    Argv,
    Runner,
    ReportFlag,
    Expect,
    Ref,
    Goal,
    Cycle,
    Overlap,
    AcceptanceOverlap,
    TestOwns,
    Protected,
    TestFile,
    UnclaimedTestIds,
    Control,
    NoAcceptance,
    NoCriteria,
    NoTestIds,
    AcceptanceCard,
    E2eMissing,
    E2eDup,
    Effect,
    Se3,
    Se4,
    ContextMissing,
    NewStdlib,
}

impl Code {
    pub const ALL: [Self; 45] = [
        Self::Json,
        Self::Shape,
        Self::EmptyFile,
        Self::TooMany,
        Self::UnknownKey,
        Self::DupKey,
        Self::ManagerField,
        Self::Missing,
        Self::Type,
        Self::Enum,
        Self::Empty,
        Self::Text,
        Self::Secret,
        Self::Slug,
        Self::DupSlug,
        Self::SlugTaken,
        Self::Path,
        Self::Timeout,
        Self::Number,
        Self::KindField,
        Self::Argv,
        Self::Runner,
        Self::ReportFlag,
        Self::Expect,
        Self::Ref,
        Self::Goal,
        Self::Cycle,
        Self::Overlap,
        Self::AcceptanceOverlap,
        Self::TestOwns,
        Self::Protected,
        Self::TestFile,
        Self::UnclaimedTestIds,
        Self::Control,
        Self::NoAcceptance,
        Self::NoCriteria,
        Self::NoTestIds,
        Self::AcceptanceCard,
        Self::E2eMissing,
        Self::E2eDup,
        Self::Effect,
        Self::Se3,
        Self::Se4,
        Self::ContextMissing,
        Self::NewStdlib,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "bad_json",
            Self::Shape => "bad_shape",
            Self::EmptyFile => "empty_file",
            Self::TooMany => "too_many_cards",
            Self::UnknownKey => "unknown_key",
            Self::DupKey => "duplicate_key",
            Self::ManagerField => "manager_field",
            Self::Missing => "missing_field",
            Self::Type => "bad_type",
            Self::Enum => "bad_enum",
            Self::Empty => "empty_text",
            Self::Text => "bad_text",
            Self::Secret => "secret_in_card",
            Self::Slug => "bad_slug",
            Self::DupSlug => "duplicate_slug",
            Self::SlugTaken => "slug_taken",
            Self::Path => "bad_path",
            Self::Timeout => "bad_timeout",
            Self::Number => "bad_number",
            Self::KindField => "kind_field",
            Self::Argv => "bad_argv",
            Self::Runner => "bad_runner",
            Self::ReportFlag => "report_flag",
            Self::Expect => "bad_expect",
            Self::Ref => "unknown_ref",
            Self::Goal => "goal_closed",
            Self::Cycle => "cycle",
            Self::Overlap => "owns_overlap",
            Self::AcceptanceOverlap => "acceptance_overlap",
            Self::TestOwns => "test_owns_mismatch",
            Self::Protected => "protected_path",
            Self::TestFile => "test_file_owned",
            Self::UnclaimedTestIds => "unclaimed_test_ids",
            Self::Control => "control_file",
            Self::NoAcceptance => "no_acceptance",
            Self::NoCriteria => "no_done_criteria",
            Self::NoTestIds => "no_test_ids",
            Self::AcceptanceCard => "bad_acceptance_card",
            Self::E2eMissing => "end_to_end_missing",
            Self::E2eDup => "end_to_end_duplicate",
            Self::Effect => "effect_not_allowed",
            Self::Se3 => "effect_se3",
            Self::Se4 => "effect_se4",
            Self::ContextMissing => "context_missing",
            Self::NewStdlib => "new_stdlib_module",
        }
    }
}

/// What is wrong with a piece of card text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextProblem {
    /// A control character (category Cc).
    Control,
    /// An invisible format character (category Cf) other than the zero-width (non-)joiner.
    Format,
}

/// Why a path is not a safe repository-relative POSIX glob or path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathProblem {
    Empty,
    TooLong,
    /// Whitespace at either end.
    Spaces,
    Absolute,
    /// A backslash, a control or a format character.
    BadChar,
    /// An empty, `.` or `..` segment.
    Segment,
    Git,
}

/// An option a card may not set in `done_criteria.argv`. Each carries the argv entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlagRefusal {
    /// pytest `-p NAME` other than `-p no:NAME`.
    Plugin,
    /// pytest `-c` or `-o`.
    PytestConfig(String),
    /// A combined pytest short option holding `p`, `c` or `o`.
    CombinedShort(String),
    /// vitest or jest `-c` or `-u` (alone, combined, with a value or with two dashes).
    ConfigOrSnapshot(String),
    /// cargo `-P` or `-Z`.
    CargoProfile(String),
    /// A JUnit, reporter or output-file option: the manager names the result path.
    ResultPath(String),
    /// Any other refused option.
    Refused(String),
}

/// The field a text, list or path check is about, as the reference names it.
pub type Field = &'static str;

/// Why one card (or the file) is refused.
#[derive(Clone, Debug, PartialEq)]
pub enum Why {
    // The file.
    /// Not JSON as the reference reads it; the detail is the reader's, in English.
    BadJson(String),
    /// A key written twice in one object.
    DuplicateKey(String),
    /// Neither an array nor `{"cards": [...]}`.
    FileShape,
    NoCards,
    TooManyCards,
    // Reading one card.
    NotAnObject,
    ManagerField(String),
    /// An unknown key, after its place (`""`, `"acceptance."`, `"done_criteria."`,
    /// `"done_criteria.expect."`).
    UnknownKey(Field, String),
    MissingKey(Field),
    NotText(Field),
    KindEnum,
    NotTextList(Field),
    SizeEnum,
    EffectEnum,
    NotBool(Field),
    Timeout,
    MilestoneType,
    Number,
    AcceptanceNotObject,
    AcceptanceCardNotText,
    CriteriaNotArray,
    CriterionNotObject,
    /// A `{"proof": …}` entry with something else, or without an id.
    ProofNotId,
    ProofOnKind(CardKind),
    /// The design has no such proof.
    UnknownProof(String),
    CriterionRunnerNotText,
    CriterionArgvNotList,
    ExpectNotObject,
    ExpectNotInt(Field),
    // Checks on one card (`validate_spec`).
    SlugShape,
    SlugLikeId,
    EmptyText(Field),
    TooLong(Field, usize),
    BadText(Field, TextProblem),
    Secret(Field),
    TooManyItems(Field),
    BadPath(Field, String, PathProblem),
    RepeatedPath(Field),
    RepeatedDependency,
    DependencyNotText,
    InputRefNotText,
    EndToEndNotTest,
    NoOwnsPaths,
    AcceptanceOnKind(CardKind),
    TestAcceptanceCard,
    BuildAcceptanceCard,
    NoAcceptancePaths,
    TestIdNotText,
    NoAcceptance,
    NoTestIds,
    NoCriteria(CardKind),
    EndToEndNeedsTests,
    TooManyCriteria,
    // One done criterion.
    UnknownRunner(String),
    ArgvEmpty,
    ArgvTooLong,
    Shell,
    /// The argv does not start with one of the runner's prefixes.
    Prefix(String),
    Flag(FlagRefusal),
    OutsidePath(String),
    /// The run plan refuses the criterion (the same check R2 makes at run time).
    Junit(Refused),
    ExpectNegative(Field),
    TestsMinZero,
    FailedNonzero,
    SkippedOnAcceptance,
    DuplicateSlug,
    // Intake (`crate::intake`): the cards against each other, the goal and the stored cards.
    /// The goal is done or cancelled.
    GoalClosed(String),
    /// More than [`MAX_CARDS`] cards handed to intake at once.
    TooManyAtOnce,
    /// A stored card of the goal has this slug.
    SlugTaken,
    DependencyMissing(String),
    DependencyCancelled(String),
    AcceptanceCardMissing(String),
    AcceptanceCardNotTest(String),
    AcceptanceCardCancelled(String),
    /// A build card named an end-to-end card as its test card.
    AcceptanceCardEndToEnd,
    /// The cards wait for each other in a ring: `[a, b, ..., a]`.
    Cycle(Vec<String>),
    /// A non-end-to-end test card that no build card names.
    TestCardUnused,
    /// A test card's own acceptance path that no build card's path reaches, while it lists
    /// test ids: (that path, its first five ids).
    OwnPathUnclaimed(String, Vec<String>),
    /// An own test id the build cards list only as parameter cases: (the id, up to three cases).
    OwnIdOnlyCases(String, Vec<String>),
    /// An own test id no build card lists.
    OwnIdUnclaimed(String),
    /// Two cards that may run at once share owns paths: (a, b, a's glob, b's glob).
    OwnsOverlap(String, String, String, String),
    /// A build or chore owns path overlaps an acceptance path: (owns glob, acceptance glob).
    OwnsAcceptance(String, String),
    /// A build card's owns path names only test files.
    OnlyTestFiles(String),
    /// A test card with no acceptance path to write.
    TestNothingToWrite,
    /// A test card's owns path outside its acceptance paths.
    TestOwnsOutside(String),
    /// A test card's acceptance path outside its owns paths.
    AcceptanceOutsideOwns(String),
    /// A test card's owns paths overlap another card's acceptance path: (owner, glob).
    OtherAcceptance(String, String),
    /// A build card's acceptance path outside its test card's owns paths: (glob, test card).
    AcceptanceOutsideTestCard(String, String),
    /// An owns path inside the orchestrator's control files.
    ControlFile(String),
    /// An owns path inside a protected file group (`crate::protected` reason).
    ProtectedFile(String, &'static str),
    /// Decision records of the project forbid every owns path: their numbers.
    ForbiddenByDecision(String),
    /// An owns path that names only import hijack files.
    HijackFile(String),
    /// An owns path that is a runner or standard library module at the root or under `src/`.
    RunnerModule(String),
    /// Two build cards of one test card share acceptance paths: (glob, other build, its glob).
    SharedTestCard(String, String, String),
    /// A context file neither main nor the cards before it have.
    ContextMissing(String),
    /// An owns path that would add a module with a standard library name.
    NewStdlib(String),
    /// No end-to-end acceptance card for the goal.
    EndToEndMissing,
    /// More than one: stored ids, then new slugs.
    EndToEndDuplicate(Vec<String>),
    Se4,
    Se3,
    /// The effect is above the goal's permission.
    EffectAboveGoal(Effect),
}

impl Why {
    /// The names and paths of the card file that the rule found, for the person who can change
    /// them. `None` when the code says all there is: what a JSON reader says of a broken file is
    /// a sentence in English, not a name in it.
    #[must_use]
    pub fn found(&self) -> Option<String> {
        Some(match self {
            Self::DuplicateKey(one)
            | Self::ManagerField(one)
            | Self::UnknownKey(_, one)
            | Self::BadPath(_, one, _)
            | Self::UnknownRunner(one)
            | Self::Prefix(one)
            | Self::OutsidePath(one)
            | Self::GoalClosed(one)
            | Self::DependencyMissing(one)
            | Self::DependencyCancelled(one)
            | Self::AcceptanceCardMissing(one)
            | Self::AcceptanceCardNotTest(one)
            | Self::AcceptanceCardCancelled(one)
            | Self::OwnIdUnclaimed(one)
            | Self::OnlyTestFiles(one)
            | Self::TestOwnsOutside(one)
            | Self::AcceptanceOutsideOwns(one)
            | Self::ControlFile(one)
            | Self::ProtectedFile(one, _)
            | Self::ForbiddenByDecision(one)
            | Self::HijackFile(one)
            | Self::RunnerModule(one)
            | Self::ContextMissing(one)
            | Self::NewStdlib(one) => one.clone(),
            Self::MissingKey(field)
            | Self::NotText(field)
            | Self::NotTextList(field)
            | Self::NotBool(field)
            | Self::EmptyText(field)
            | Self::TooLong(field, _)
            | Self::BadText(field, _)
            | Self::Secret(field)
            | Self::TooManyItems(field)
            | Self::RepeatedPath(field) => (*field).to_owned(),
            Self::OwnsAcceptance(a, b)
            | Self::OtherAcceptance(a, b)
            | Self::AcceptanceOutsideTestCard(a, b) => format!("{a}, {b}"),
            Self::OwnPathUnclaimed(name, ids) | Self::OwnIdOnlyCases(name, ids) => {
                format!("{name}: {}", ids.join(", "))
            }
            Self::SharedTestCard(glob, other, its) => format!("{glob}, {other}: {its}"),
            Self::OwnsOverlap(a, b, of_a, of_b) => format!("{a}: {of_a}, {b}: {of_b}"),
            Self::Cycle(slugs) => slugs.join(" -> "),
            Self::EndToEndDuplicate(cards) => cards.join(", "),
            _ => return None,
        })
    }
}

/// One refusal. `slug` names the card (`#n` when it has no valid slug), `None` the file.
#[derive(Clone, Debug, PartialEq)]
pub struct IntakeError {
    pub code: Code,
    pub slug: Option<String>,
    pub why: Why,
}

fn ie(code: Code, slug: Option<&str>, why: Why) -> IntakeError {
    IntakeError {
        code,
        slug: slug.map(str::to_owned),
        why,
    }
}

// ---------------------------------------------------------------------------
// done_criteria argv (§3.1)

/// argv must start with one of these, element for element (no paths, no shells).
/// P1a-DEFAULT: no uv/poetry/pnpm/yarn wrappers yet.
pub const RUNNER_PREFIXES: &[(&str, &[&[&str]])] = &[
    (
        "pytest",
        &[
            &["pytest"],
            &["py.test"],
            &["python", "-m", "pytest"],
            &["python3", "-m", "pytest"],
        ],
    ),
    ("vitest", &[&["vitest"], &["npx", "vitest"]]),
    ("jest", &[&["jest"], &["npx", "jest"]]),
    ("go", &[&["go", "test"], &["gotestsum"]]),
    ("cargo", &[&["cargo", "nextest"], &["cargo", "test"]]),
];

/// The prefixes of a runner the reference knows.
#[must_use]
pub fn runner_prefixes(runner: &str) -> Option<&'static [&'static [&'static str]]> {
    RUNNER_PREFIXES
        .iter()
        .find(|(name, _)| *name == runner)
        .map(|(_, p)| *p)
}

const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "ksh",
    "env",
    "-c",
    "/bin/sh",
    "/bin/bash",
];

/// Option names (lower case, leading dashes and `=value` removed) a card may not pass, for
/// any runner. P1a-DEFAULT: the list beyond the JUnit flags.
const REFUSED_NAMES: &[&str] = &[
    "reporter",
    "reporters",
    "outputfile",
    "output-file",
    "testresultsprocessor",
    "test-results-processor",
    "message-format",
    "profile",
    "tool-config-file",
    "config-file",
    "config",
    "result-log",
    "report-log",
    "html",
    "rootdir",
    "root",
    "override-ini",
    "passwithnotests",
    "retries",
    "reruns",
    "updatesnapshot",
    "update-snapshot",
    "snapshot-update",
    "update",
    "force-regen",
    "setupfiles",
    "setupfilesafterenv",
    "globalsetup",
    "globalteardown",
    "raw-command",
    "post-run-command",
    "watch",
    "exec",
    "toolexec",
    "overlay",
];
const REFUSED_PREFIXES: &[&str] = &[
    "junit",
    "json",
    "outputfile",
    "reporter",
    "rerun",
    "inline-snapshot",
];
/// pytest short options that take a value; a combined form like `-kfoo` is that value.
const PYTEST_VALUE_SHORT: &str = "kmrnWw";

/// The short options a Jest or Vitest single-dash word can set: everything before its first
/// `=` after the first character. The reference refused only all-letter words, so the value
/// forms `-c=x.js`, `-u=all` and `-cx.js` and clusters like `-xc=x.js`, `-t5c` and `-=c`
/// (Jest's parser reads `-c` or `-u` in each) let a card pick the config or rewrite
/// snapshots, and a build card could then pass its own criteria without the tests it may not
/// edit.
fn short_letters(body: &str) -> &str {
    let end = body
        .char_indices()
        .skip(1)
        .find(|&(_, c)| c == '=')
        .map_or(body.len(), |(i, _)| i);
    &body[..end]
}

fn flag_name(arg: &str) -> String {
    let bare = arg.trim_start_matches('-');
    bare.split('=').next().unwrap_or("").to_lowercase()
}

/// Why `argv[index]` is an option the card may not set, or `None`.
#[must_use]
pub fn refused_flag(runner: &str, argv: &[String], index: usize) -> Option<FlagRefusal> {
    let arg = argv[index].as_str();
    if !arg.starts_with('-') || arg == "-" || arg == "--" {
        return None;
    }
    let single = !arg.starts_with("--");
    let body = &arg[1..];
    if runner == "pytest" && single {
        if let Some(rest) = body.strip_prefix('p') {
            let value = if rest.is_empty() {
                argv.get(index + 1).map_or("", String::as_str)
            } else {
                rest
            };
            return (!value.starts_with("no:")).then_some(FlagRefusal::Plugin);
        }
        let first = body.chars().next();
        if matches!(first, Some('c' | 'o')) {
            return Some(FlagRefusal::PytestConfig(arg.to_owned()));
        }
        if first.is_some_and(|c| PYTEST_VALUE_SHORT.contains(c)) {
            return None;
        }
        if body.contains(['p', 'c', 'o']) {
            return Some(FlagRefusal::CombinedShort(arg.to_owned()));
        }
        return None;
    }
    // Both parsers also read the short names with two dashes: `--c=x.js`, `--c x.js`, `--u`.
    if matches!(runner, "vitest" | "jest")
        && if single {
            short_letters(body).contains(['c', 'u'])
        } else {
            matches!(flag_name(arg).as_str(), "c" | "u")
        }
    {
        return Some(FlagRefusal::ConfigOrSnapshot(arg.to_owned()));
    }
    if runner == "cargo" && single && matches!(body.chars().next(), Some('P' | 'Z')) {
        return Some(FlagRefusal::CargoProfile(arg.to_owned()));
    }
    let name = flag_name(arg);
    if runner != "go" && single && name.chars().count() <= 1 {
        return None;
    }
    if REFUSED_NAMES.contains(&name.as_str())
        || REFUSED_PREFIXES.iter().any(|p| name.starts_with(p))
    {
        let result = name.starts_with("junit")
            || matches!(
                name.as_str(),
                "reporter" | "reporters" | "outputfile" | "message-format"
            );
        return Some(if result {
            FlagRefusal::ResultPath(arg.to_owned())
        } else {
            FlagRefusal::Refused(arg.to_owned())
        });
    }
    None
}

fn value_part(arg: &str) -> &str {
    if arg.starts_with('-')
        && let Some((_, v)) = arg.split_once('=')
    {
        return v;
    }
    arg
}

// ---------------------------------------------------------------------------
// Text and paths

static CONTROL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\p{Cc}\z").expect("Cc"));
static FORMAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\p{Cf}\z").expect("Cf"));

fn in_class(re: &Regex, c: char) -> bool {
    let mut buf = [0u8; 4];
    re.is_match(c.encode_utf8(&mut buf))
}

/// The first control or format character's problem. Zero-width (non-)joiners stay allowed
/// (emoji, some scripts); with `multiline`, so do `\n`, `\t` and `\r`. P1a-DEFAULT.
#[must_use]
pub fn text_problem(text: &str, multiline: bool) -> Option<TextProblem> {
    for c in text.chars() {
        if multiline && matches!(c, '\n' | '\t' | '\r') {
            continue;
        }
        if in_class(&CONTROL, c) {
            return Some(TextProblem::Control);
        }
        if c != '\u{200c}' && c != '\u{200d}' && in_class(&FORMAT, c) {
            return Some(TextProblem::Format);
        }
    }
    None
}

static DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[A-Za-z]:").expect("drive"));

/// Why `path` is not a safe repository-relative POSIX glob or path, or `None`.
#[must_use]
pub fn path_problem(path: &str) -> Option<PathProblem> {
    if py_strip(path).is_empty() {
        return Some(PathProblem::Empty);
    }
    if path.chars().count() > PATH_MAX_CHARS {
        return Some(PathProblem::TooLong);
    }
    if path != py_strip(path) {
        return Some(PathProblem::Spaces);
    }
    if path.starts_with(['/', '~']) || DRIVE.is_match(path) {
        return Some(PathProblem::Absolute);
    }
    if path.contains('\\') || text_problem(path, false).is_some() {
        return Some(PathProblem::BadChar);
    }
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    let segs: Vec<&str> = trimmed.split('/').collect();
    if segs.iter().any(|s| matches!(*s, "" | "." | "..")) {
        return Some(PathProblem::Segment);
    }
    if segs.iter().any(|s| casefold::casefold(s) == ".git") {
        return Some(PathProblem::Git);
    }
    None
}

/// `dir/` means everything under it.
#[must_use]
pub fn norm_glob(glob: &str) -> String {
    if glob.ends_with('/') {
        format!("{glob}**")
    } else {
        glob.to_owned()
    }
}

fn has_repeat(items: &[String]) -> bool {
    items
        .iter()
        .enumerate()
        .any(|(i, a)| items[..i].contains(a))
}

// ---------------------------------------------------------------------------
// Spec validation (§3.2 item 1; also run on specs built in code)

/// Everything that can be judged from the card alone.
#[must_use]
pub fn validate_spec(spec: &CardSpec) -> Vec<IntakeError> {
    let mut errs = Vec::new();
    let slug = spec.slug.as_str();
    let mut err = |code: Code, why: Why| errs.push(ie(code, Some(slug), why));

    if !slug_ok(slug) {
        err(Code::Slug, Why::SlugShape);
    } else if slug_is_id(slug) {
        err(Code::Slug, Why::SlugLikeId);
    }
    for (name, value, limit, multi) in [
        ("title", spec.title.as_str(), TITLE_MAX, false),
        (
            "instructions",
            spec.instructions.as_str(),
            INSTRUCTIONS_MAX,
            true,
        ),
    ] {
        if py_strip(value).is_empty() {
            err(Code::Empty, Why::EmptyText(name));
            continue;
        }
        if value.chars().count() > limit {
            err(Code::Text, Why::TooLong(name, limit));
        }
        if let Some(p) = text_problem(value, multi) {
            err(Code::Text, Why::BadText(name, p));
        }
        if !redact::find(value).is_empty() {
            err(Code::Secret, Why::Secret(name));
        }
    }
    if !(TIMEOUT_MIN..=TIMEOUT_MAX).contains(&spec.timeout_min) {
        err(Code::Timeout, Why::Timeout);
    }
    if let Some(gb) = spec.artifact_out_est_gb
        && (!gb.is_finite() || gb < 0.0)
    {
        err(Code::Number, Why::Number);
    }
    for (name, paths) in [
        ("owns_paths", &spec.owns_paths),
        ("context_files", &spec.context_files),
    ] {
        if paths.len() > LIST_MAX {
            err(Code::Shape, Why::TooManyItems(name));
        }
        for p in paths {
            if let Some(problem) = path_problem(p) {
                err(Code::Path, Why::BadPath(name, p.clone(), problem));
            }
        }
        if has_repeat(paths) {
            err(Code::Shape, Why::RepeatedPath(name));
        }
    }
    if has_repeat(&spec.depends_on) {
        err(Code::Shape, Why::RepeatedDependency);
    }
    for r in &spec.depends_on {
        if r.is_empty() {
            err(Code::Type, Why::DependencyNotText);
        }
    }
    for r in &spec.input_refs {
        if py_strip(r).is_empty() || text_problem(r, false).is_some() {
            err(Code::Type, Why::InputRefNotText);
        }
    }

    let kind = spec.kind;
    if spec.end_to_end && kind != CardKind::Test {
        err(Code::KindField, Why::EndToEndNotTest);
    }
    if spec.owns_paths.is_empty() && kind != CardKind::Plan {
        err(Code::Missing, Why::NoOwnsPaths);
    }
    if let Some(acc) = &spec.acceptance {
        if matches!(kind, CardKind::Plan | CardKind::Chore) {
            err(Code::KindField, Why::AcceptanceOnKind(kind));
        }
        if kind == CardKind::Test && acc.card != spec.slug {
            err(Code::AcceptanceCard, Why::TestAcceptanceCard);
        }
        if kind == CardKind::Build && (acc.card.is_empty() || acc.card == spec.slug) {
            err(Code::AcceptanceCard, Why::BuildAcceptanceCard);
        }
        if acc.paths.is_empty() {
            err(Code::Missing, Why::NoAcceptancePaths);
        }
        for p in &acc.paths {
            if let Some(problem) = path_problem(p) {
                err(
                    Code::Path,
                    Why::BadPath("acceptance.paths", p.clone(), problem),
                );
            }
        }
        for t in &acc.test_ids {
            if py_strip(t).is_empty() || text_problem(t, false).is_some() {
                err(Code::Type, Why::TestIdNotText);
            }
        }
    }
    if kind == CardKind::Build {
        match &spec.acceptance {
            None => err(Code::NoAcceptance, Why::NoAcceptance),
            Some(acc) if acc.test_ids.is_empty() => err(Code::NoTestIds, Why::NoTestIds),
            Some(_) => {}
        }
        if spec.done_criteria.is_empty() {
            err(Code::NoCriteria, Why::NoCriteria(kind));
        }
    }
    if kind == CardKind::Test {
        // P1a-DEFAULT: test cards need done_criteria too; the red check runs them.
        if spec.done_criteria.is_empty() {
            err(Code::NoCriteria, Why::NoCriteria(kind));
        }
        let complete = spec
            .acceptance
            .as_ref()
            .is_some_and(|a| !a.paths.is_empty() && !a.test_ids.is_empty());
        if spec.end_to_end && !complete {
            err(Code::NoTestIds, Why::EndToEndNeedsTests);
        }
    }
    if spec.done_criteria.len() + spec.proofs.len() > LIST_MAX {
        err(Code::Shape, Why::TooManyCriteria);
    }
    // A test card's own result has nothing of the product, and a plan card changes none of it.
    if !spec.proofs.is_empty() && !matches!(kind, CardKind::Build | CardKind::Chore) {
        err(Code::KindField, Why::ProofOnKind(kind));
    }
    for crit in &spec.done_criteria {
        for (code, why) in criterion_problems(crit, kind) {
            err(code, why);
        }
    }
    errs
}

pub(crate) fn criterion_problems(crit: &DoneCriterion, kind: CardKind) -> Vec<(Code, Why)> {
    let mut out = Vec::new();
    let Some(prefixes) = runner_prefixes(&crit.runner) else {
        out.push((Code::Runner, Why::UnknownRunner(crit.runner.clone())));
        return out;
    };
    let argv = &crit.argv;
    if argv.is_empty() {
        out.push((Code::Argv, Why::ArgvEmpty));
        return out;
    }
    if argv.len() > ARGV_MAX
        || argv
            .iter()
            .any(|a| a.chars().count() > ARG_MAX_CHARS || a.contains('\0'))
    {
        out.push((Code::Argv, Why::ArgvTooLong));
        return out;
    }
    let exe = argv[0].rsplit('/').next().unwrap_or("");
    if SHELLS.contains(&argv[0].as_str()) || SHELLS.contains(&exe) {
        out.push((Code::Argv, Why::Shell));
        return out;
    }
    let Some(prefix) = prefixes
        .iter()
        .find(|p| argv.len() >= p.len() && p.iter().zip(argv).all(|(a, b)| *a == b))
    else {
        out.push((Code::Argv, Why::Prefix(crit.runner.clone())));
        return out;
    };
    for i in prefix.len()..argv.len() {
        if let Some(r) = refused_flag(&crit.runner, argv, i) {
            out.push((Code::ReportFlag, Why::Flag(r)));
            continue;
        }
        let value = value_part(&argv[i]);
        if value.starts_with(['/', '~']) || value.split('/').any(|s| s == "..") {
            out.push((Code::Argv, Why::OutsidePath(argv[i].clone())));
        }
    }
    // The same check R2 makes at run time, so a card is never accepted and then refused.
    match criteria::checked(crit) {
        Ok(()) => {}
        Err(r @ Refused::Invalid(_)) => out.push((Code::Argv, Why::Junit(r))),
        Err(r) => out.push((Code::Runner, Why::Junit(r))),
    }
    let exp = &crit.expect;
    for (name, v) in [
        ("tests_min", exp.tests_min),
        ("failed", exp.failed),
        ("skipped", exp.skipped),
    ] {
        if v < 0 {
            out.push((Code::Expect, Why::ExpectNegative(name)));
            return out;
        }
    }
    if exp.tests_min < 1 {
        out.push((Code::Expect, Why::TestsMinZero));
    }
    if exp.failed != 0 {
        out.push((Code::Expect, Why::FailedNonzero));
    }
    // P1a-DEFAULT: skipped > 0 only on plan and chore cards (not acceptance criteria).
    if exp.skipped != 0 && matches!(kind, CardKind::Build | CardKind::Test) {
        out.push((Code::Expect, Why::SkippedOnAcceptance));
    }
    out
}

// ---------------------------------------------------------------------------
// Parsing

const KEYS: &[&str] = &[
    "slug",
    "kind",
    "title",
    "instructions",
    "depends_on",
    "owns_paths",
    "acceptance",
    "done_criteria",
    "size_planned",
    "effect_request",
    "untrusted_inputs",
    "timeout_min",
    "context_files",
    "milestone",
    "artifact_out_est_gb",
    "input_refs",
    "end_to_end",
];
const REQUIRED: &[&str] = &["slug", "kind", "title", "instructions"];
/// Fields the manager sets (§3.1). The goal and repo come from `orch card add <goal-id>`.
const MANAGER_KEYS: &[&str] = &[
    "id",
    "card_id",
    "lineage_id",
    "lineage",
    "goal_ref",
    "goal_id",
    "repo_id",
    "size",
    "runner",
    "runner_class",
    "verdict",
    "verdict_policy",
    "judge",
    "verifier",
    "credentials",
    "credential",
    "state",
    "acceptance_ref",
    "acceptance_hashes",
    "offering",
    "route",
    "model",
];
const ACCEPTANCE_KEYS: &[&str] = &["card", "paths", "test_ids"];
const CRITERION_KEYS: &[&str] = &["runner", "argv", "expect"];
const EXPECT_KEYS: &[&str] = &["tests_min", "failed", "skipped"];

struct Collector {
    errors: Vec<IntakeError>,
}

impl Collector {
    fn add(&mut self, code: Code, label: &str, why: Why) {
        self.errors.push(ie(code, Some(label), why));
    }
}

fn check_keys(
    obj: &[(String, Json)],
    allowed: &[&str],
    place: Field,
    label: &str,
    col: &mut Collector,
) {
    for (key, _) in obj {
        if place.is_empty() && MANAGER_KEYS.contains(&key.as_str()) {
            col.add(Code::ManagerField, label, Why::ManagerField(key.clone()));
        } else if !allowed.contains(&key.as_str()) {
            col.add(Code::UnknownKey, label, Why::UnknownKey(place, key.clone()));
        }
    }
}

fn str_list(
    raw: Option<&Json>,
    name: Field,
    label: &str,
    col: &mut Collector,
) -> Option<Vec<String>> {
    match raw {
        None | Some(Json::Null) => Some(Vec::new()),
        Some(Json::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if let Json::Str(s) = item {
                    out.push(s.clone());
                } else {
                    col.add(Code::Type, label, Why::NotTextList(name));
                    return None;
                }
            }
            Some(out)
        }
        Some(_) => {
            col.add(Code::Type, label, Why::NotTextList(name));
            None
        }
    }
}

fn parse_one(obj: &Json, index: usize, col: &mut Collector) -> Option<CardSpec> {
    let mut label = format!("#{}", index + 1);
    let Json::Object(fields) = obj else {
        col.add(Code::Shape, &label, Why::NotAnObject);
        return None;
    };
    if let Some(Json::Str(s)) = obj.get("slug")
        && slug_ok(s)
    {
        label.clone_from(s);
    }
    let label = label.as_str();
    let before = col.errors.len();
    check_keys(fields, KEYS, "", label, col);
    let missing = REQUIRED.iter().any(|k| obj.get(k).is_none());
    for key in REQUIRED {
        if obj.get(key).is_none() {
            col.add(Code::Missing, label, Why::MissingKey(key));
        }
    }
    if col.errors.len() > before && missing {
        return None;
    }

    let get_str = |key: Field, col: &mut Collector| match obj.get(key) {
        Some(Json::Str(s)) => Some(s.clone()),
        _ => {
            col.add(Code::Type, label, Why::NotText(key));
            None
        }
    };
    let slug = get_str("slug", col);
    let title = get_str("title", col);
    let instructions = get_str("instructions", col);
    let kind = match obj.get("kind") {
        Some(Json::Str(s)) => crate::model::parse_kind(s),
        _ => None,
    };
    if kind.is_none() {
        col.add(Code::Enum, label, Why::KindEnum);
    }

    let mut spec = CardSpec::new("", CardKind::Plan, "", "");
    for key in ["depends_on", "owns_paths", "context_files", "input_refs"] {
        if let Some(v) = str_list(obj.get(key), key, label, col) {
            match key {
                "depends_on" => spec.depends_on = v,
                "owns_paths" => spec.owns_paths = v.iter().map(|p| norm_glob(p)).collect(),
                "context_files" => spec.context_files = v,
                _ => spec.input_refs = v,
            }
        }
    }
    if let Some(v) = obj.get("size_planned") {
        match v {
            Json::Str(s) if Size::parse(s).is_some() => {
                spec.size_planned = Size::parse(s).unwrap_or(Size::Small);
            }
            _ => col.add(Code::Enum, label, Why::SizeEnum),
        }
    }
    if let Some(v) = obj.get("effect_request") {
        match v {
            Json::Str(s) if Effect::parse(s).is_some() => {
                spec.effect_request = Effect::parse(s).unwrap_or(Effect::Se1);
            }
            _ => col.add(Code::Enum, label, Why::EffectEnum),
        }
    }
    for key in ["untrusted_inputs", "end_to_end"] {
        if let Some(v) = obj.get(key) {
            if let Json::Bool(b) = v {
                if key == "end_to_end" {
                    spec.end_to_end = *b;
                } else {
                    spec.untrusted_inputs = *b;
                }
            } else {
                col.add(Code::Type, label, Why::NotBool(key));
            }
        }
    }
    if let Some(v) = obj.get("timeout_min") {
        if let Json::Int(i) = v {
            spec.timeout_min = i.saturating_i64();
        } else {
            col.add(Code::Timeout, label, Why::Timeout);
        }
    }
    match obj.get("milestone") {
        None | Some(Json::Null) => {}
        Some(Json::Str(s)) if !py_strip(s).is_empty() => spec.milestone = Some(s.clone()),
        Some(_) => col.add(Code::Type, label, Why::MilestoneType),
    }
    match obj.get("artifact_out_est_gb") {
        None | Some(Json::Null) => {}
        Some(Json::Float(f)) => spec.artifact_out_est_gb = Some(*f),
        Some(Json::Int(i)) if i.to_f64().is_some() => spec.artifact_out_est_gb = i.to_f64(),
        Some(_) => col.add(Code::Number, label, Why::Number),
    }

    match obj.get("acceptance") {
        None | Some(Json::Null) => {}
        Some(acc @ Json::Object(acc_fields)) => {
            check_keys(acc_fields, ACCEPTANCE_KEYS, "acceptance.", label, col);
            // A test card may leave acceptance.card out (or empty); it then names itself.
            let card_ref = match acc.get("card") {
                Some(v) if v.truthy() => Some(v.clone()),
                _ if kind == Some(CardKind::Test) => slug.clone().map(Json::Str),
                _ => None,
            };
            let paths = str_list(acc.get("paths"), "acceptance.paths", label, col);
            let tids = str_list(acc.get("test_ids"), "acceptance.test_ids", label, col);
            match card_ref {
                Some(Json::Str(_)) | None => {
                    if let (Some(paths), Some(test_ids)) = (paths, tids) {
                        let card = match card_ref {
                            Some(Json::Str(s)) => s,
                            _ => String::new(),
                        };
                        spec.acceptance = Some(Acceptance {
                            card,
                            paths: paths.iter().map(|p| norm_glob(p)).collect(),
                            test_ids,
                        });
                    }
                }
                Some(_) => col.add(Code::Type, label, Why::AcceptanceCardNotText),
            }
        }
        Some(_) => col.add(Code::Type, label, Why::AcceptanceNotObject),
    }

    match obj.get("done_criteria") {
        None | Some(Json::Null) => {}
        Some(Json::Array(items)) => {
            for item in items {
                if let Json::Object(fields) = item
                    && fields.iter().any(|(k, _)| k == "proof")
                {
                    match &fields[..] {
                        [(_, Json::Str(id))] if valid_id(id) => {
                            if !spec.proofs.contains(id) {
                                spec.proofs.push(id.clone());
                            }
                        }
                        _ => col.add(Code::Type, label, Why::ProofNotId),
                    }
                } else {
                    spec.done_criteria.extend(parse_criterion(item, label, col));
                }
            }
        }
        Some(_) => col.add(Code::Type, label, Why::CriteriaNotArray),
    }

    if col.errors.len() > before {
        return None;
    }
    spec.slug = slug?;
    spec.title = title?;
    spec.instructions = instructions?;
    spec.kind = kind?;
    Some(spec)
}

fn parse_criterion(raw: &Json, label: &str, col: &mut Collector) -> Option<DoneCriterion> {
    let Json::Object(fields) = raw else {
        col.add(Code::Type, label, Why::CriterionNotObject);
        return None;
    };
    check_keys(fields, CRITERION_KEYS, "done_criteria.", label, col);
    let mut ok = true;
    let runner = match raw.get("runner") {
        Some(Json::Str(s)) => s.clone(),
        _ => {
            col.add(Code::Runner, label, Why::CriterionRunnerNotText);
            ok = false;
            String::new()
        }
    };
    let argv: Option<Vec<String>> = match raw.get("argv") {
        Some(Json::Array(items)) if !items.is_empty() => items
            .iter()
            .map(|a| match a {
                Json::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => None,
    };
    if argv.is_none() {
        col.add(Code::Argv, label, Why::CriterionArgvNotList);
        ok = false;
    }
    let mut expect = Expect {
        tests_min: 1,
        failed: 0,
        skipped: 0,
    };
    match raw.get("expect") {
        None => {}
        Some(e @ Json::Object(exp_fields)) => {
            check_keys(exp_fields, EXPECT_KEYS, "done_criteria.expect.", label, col);
            for (key, value) in exp_fields {
                if let Some(name) = EXPECT_KEYS.iter().find(|k| **k == key)
                    && !matches!(value, Json::Int(_))
                {
                    col.add(Code::Expect, label, Why::ExpectNotInt(name));
                    ok = false;
                }
            }
            if ok {
                let int = |k: &str, default: i64| match e.get(k) {
                    Some(Json::Int(i)) => i.saturating_i64(),
                    _ => default,
                };
                expect = Expect {
                    tests_min: int("tests_min", 1),
                    failed: int("failed", 0),
                    skipped: int("skipped", 0),
                };
            }
        }
        Some(_) => {
            col.add(Code::Expect, label, Why::ExpectNotObject);
            ok = false;
        }
    }
    if !ok {
        return None;
    }
    Some(DoneCriterion {
        runner,
        argv: argv?,
        expect,
    })
}

fn json_error(e: &JsonError) -> IntakeError {
    match e {
        JsonError::DuplicateKey(k) => ie(Code::DupKey, None, Why::DuplicateKey(k.clone())),
        other => ie(Code::Json, None, Why::BadJson(other.to_string())),
    }
}

/// A card file (a JSON array, or `{"cards": [...]}`) to specs.
///
/// # Errors
///
/// Every problem found (§3.2 item 1, the schema part and [`validate_spec`]). A file-level
/// problem stops the reading and comes alone.
pub fn parse_cards(text: &str) -> Result<Vec<CardSpec>, Vec<IntakeError>> {
    let data = pyjson::loads(text).map_err(|e| vec![json_error(&e)])?;
    let shape = || vec![ie(Code::Shape, None, Why::FileShape)];
    let list = match &data {
        Json::Object(p) => match p.as_slice() {
            [(k, v)] if k == "cards" => v,
            _ => return Err(shape()),
        },
        other => other,
    };
    let Json::Array(items) = list else {
        return Err(shape());
    };
    if items.is_empty() {
        return Err(vec![ie(Code::EmptyFile, None, Why::NoCards)]);
    }
    if items.len() > MAX_CARDS {
        return Err(vec![ie(Code::TooMany, None, Why::TooManyCards)]);
    }
    let mut col = Collector { errors: Vec::new() };
    let mut specs: Vec<CardSpec> = Vec::new();
    for (i, obj) in items.iter().enumerate() {
        if let Some(spec) = parse_one(obj, i, &mut col) {
            col.errors.extend(validate_spec(&spec));
            specs.push(spec);
        }
    }
    col.errors.extend(duplicate_slugs(&specs));
    if col.errors.is_empty() {
        Ok(specs)
    } else {
        Err(col.errors)
    }
}

pub fn duplicate_slugs(specs: &[CardSpec]) -> Vec<IntakeError> {
    let mut out = Vec::new();
    for (i, s) in specs.iter().enumerate() {
        if specs[..i].iter().any(|p| p.slug == s.slug) {
            out.push(ie(Code::DupSlug, Some(&s.slug), Why::DuplicateSlug));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_follow_python_dollar() {
        assert!(slug_ok("a"));
        assert!(slug_ok("abc\n"));
        assert!(!slug_ok("abc\n\n"));
        assert!(!slug_ok("-a"));
        assert!(slug_is_id("C00001\n"));
        assert!(slug_is_id(&format!("C{}", "9".repeat(40))));
        assert!(!slug_is_id("C0001"));
        assert!(!slug_is_id("G0"));
        assert!(slug_is_id("G7"));
    }

    #[test]
    fn a_lone_surrogate_is_bad_json() {
        let errs = parse_cards("[\"\\udc00\"]").unwrap_err();
        assert_eq!(errs[0].code, Code::Json);
    }

    #[test]
    fn an_empty_argv_entry_is_refused_not_a_crash() {
        let text = r#"[{"slug":"a","kind":"chore","title":"t","instructions":"i",
            "owns_paths":["x"],"done_criteria":[{"runner":"pytest","argv":["pytest",""]}]}]"#;
        let errs = parse_cards(text).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.code == Code::Argv && matches!(e.why, Why::Junit(Refused::Invalid(_))))
        );
    }

    #[test]
    fn a_proof_of_the_design_is_named_once_by_a_card_with_a_product() {
        let read = |kind: &str, criteria: &str| {
            parse_cards(&format!(
                r#"[{{"slug":"a","kind":"{kind}","title":"t","instructions":"i",
                "owns_paths":["x"],"done_criteria":[
                    {{"runner":"pytest","argv":["pytest","tests/a.py"]}},{criteria}]}}]"#
            ))
        };
        let proof = r#"{"proof":"m1-cli-1"}"#;
        let twice = format!("{proof},{proof}");
        let spec = read("chore", &twice).unwrap().remove(0);
        assert_eq!(spec.proofs, ["m1-cli-1"]);
        assert_eq!(spec.done_criteria.len(), 1);
        for (kind, criteria, why) in [
            ("plan", proof, Why::ProofOnKind(CardKind::Plan)),
            ("chore", r#"{"proof":" "}"#, Why::ProofNotId),
            ("chore", r#"{"proof":"a","argv":[]}"#, Why::ProofNotId),
        ] {
            let errs = read(kind, criteria).unwrap_err();
            assert!(errs.iter().any(|e| e.why == why), "{criteria}: {errs:?}");
        }
    }

    #[test]
    fn jest_and_vitest_config_and_snapshot_options_are_refused_in_every_form() {
        for runner in ["jest", "vitest"] {
            for arg in [
                "-c", "-u", "-cu", "-c=x.js", "-u=all", "-cx.js", "-c./x.js", "-xc=x.js", "-t5c",
                "-=c", "--c", "--c=x.js", "--u",
            ] {
                let argv = vec![runner.to_owned(), arg.to_owned()];
                assert_eq!(
                    refused_flag(runner, &argv, 1),
                    Some(FlagRefusal::ConfigOrSnapshot(arg.to_owned())),
                    "{runner} {arg}"
                );
            }
            for arg in ["-t=cache", "-i", "-w4", "--ci", "--cache"] {
                let argv = vec![runner.to_owned(), arg.to_owned()];
                assert_eq!(refused_flag(runner, &argv, 1), None, "{runner} {arg}");
            }
        }
    }
}
