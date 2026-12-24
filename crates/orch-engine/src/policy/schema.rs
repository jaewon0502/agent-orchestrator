//! Control file checks (DESIGN §4.1, §4.2, §19.2; port of the v4 reference
//! `src/orch/control/schema.py`, PORTING.md R8).
//!
//! The person edits four TOML files and rubric markdown under the control folder; they take
//! effect only through an apply, which checks them here first. The checks are strict:
//! unknown keys, wrong types and out-of-range values are problems, every problem names the
//! file and the key, and all problems come back at once rather than the first one.
//!
//! Each TOML file is read as a [`toml::Table`] first ([`read_toml`]), and the checks on the
//! whole tree run there, before any section is read: a key that fixes a concurrency count
//! anywhere but at its one place, `[memory] max_workers` ([`WORKER_LIMIT_KEY`], §7.4), and a
//! float that is not finite. [`secret_scan`] looks at the raw text of every file. The
//! section readers ([`parse_policy`]) then check each key they know and keep the §19.2
//! default where a key is missing or has a problem.
//!
//! A problem is a [`Problem`]: the file, where in it, and a [`ProblemKind`] carrying what the
//! sentence needs. The engine holds no sentence (as PORTING.md R5 has it for events); the
//! screens word them. `tests/policy_parity.rs` words them as the reference does and compares
//! the text.
//!
//! Planned difference from the reference (PORT_DEFECTS.md P4b-18): a `nan` or an infinity
//! anywhere in a file is refused with its own problem ([`ProblemKind::NonFinite`]), and a
//! value that holds one outside any table (the float itself, or a list of them) is not read
//! further. A table is still read, so its other keys get their problems. The reference takes
//! NaN where a check is a `<=` or `<` comparison and an infinity where only a lower bound
//! applies.
//!
//! Planned difference from the reference (DESIGN §32.2): `policy.toml` takes the v5 keys
//! the screens' settings use, all optional: `[approval] default`, `[run] mode`, `[landing]
//! default`, `[quality]` (`premise_review_after`, `verify_share_target`, `arena`), `[seed]
//! guardrails`, `[ui]` `locale`, `mouse` and `autocomplete`, and `[alerts]` `desktop` and
//! `tab_title_badge`, `quota.save_order`, the v5 `[credits]` keys, `[parser]` and `[skills]`.
//! The reference refuses them as unknown keys.
//!
//! Planned difference from the reference (§7.4, owner decision 2026-12-24): `policy.toml`
//! takes `[memory] max_workers`, which the reference refuses as a concurrency key.
//!
//! Integers are the `toml` crate's `i64`: a text holding an integer outside
//! `i64::MIN..=i64::MAX` is a syntax problem, where `tomllib` reads any integer and the
//! reference takes `9223372036854775808` under a key with no upper bound. No control key
//! needs a value that large (GA-2 in `tests/policy_parity.rs`).
//!
//! The secret scan is [`redact::find`]'s, so it also finds the URL passwords and JSON web
//! tokens that port finds and the reference's `_secret_scan` misses (GA-3 and GA-4 of
//! `tests/redact_parity.rs`, which `tests/policy_parity.rs` checks in a control file).
//!
//! Two smaller differences, neither changing which bundles pass:
//! - Within a table, problems come in key order: [`toml::Table`] keeps its keys sorted,
//!   where the reference's `dict` keeps the file's order.
//! - A syntax problem carries the `toml` crate's message, not `tomllib`'s. Which texts parse
//!   is `tomllib`'s on the project's Python 3.12 (TOML 1.0, [`crate::protected`]): a text only
//!   TOML 1.1 allows is a syntax problem with no message. `tomllib` reads TOML 1.1 from
//!   Python 3.15, so the reference run there takes such a text.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use orch_contract::ids::{Kind, format_id, parse_id};
use orch_contract::{ApprovalMode, LandingTarget, RunMode};
use toml::{Table, Value};

use super::routes::{ROLE_NAMES, VENDORS};
use crate::protected::parse_toml_v1_0;
use crate::redact;

pub const POLICY: &str = "policy.toml";
pub const ROUTES: &str = "routes.toml";
pub const HOSTS: &str = "hosts.toml";
pub const ALIASES: &str = "aliases.toml";
/// The four TOML files of a control bundle, in the order they are checked.
pub const TOML_FILES: [&str; 4] = [POLICY, ROUTES, HOSTS, ALIASES];

/// The one place a person sets how many workers run at once (§7.4), in `policy.toml`.
const WORKER_LIMIT_KEY: (&str, &str) = ("memory", "max_workers");
/// The largest number it takes: beyond it a typing mistake is likelier than such a machine.
pub const MAX_WORKERS: i64 = 64;

/// Keys that fix a concurrency count, which only [`WORKER_LIMIT_KEY`] may (§7.4, §14 P1a).
pub const BANNED_CONCURRENCY_KEYS: [&str; 8] = [
    "max_workers",
    "concurrency",
    "parallel",
    "parallelism",
    "max_concurrent",
    "workers",
    "slots",
    "max_parallel",
];
/// Name parts that make any key a concurrency count, e.g. `worker_slots`, `maxConcurrent`.
const BANNED_PARTS: [&str; 6] = [
    "concurrency",
    "concurrent",
    "parallel",
    "parallelism",
    "workers",
    "slots",
];

/// Whether a key fixes a concurrency count: one of [`BANNED_CONCURRENCY_KEYS`] in any case,
/// or a name with one of the banned parts once camel case and every run of characters other
/// than ASCII letters and digits split it.
#[must_use]
pub fn is_concurrency_key(name: &str) -> bool {
    if BANNED_CONCURRENCY_KEYS.contains(&name.to_lowercase().as_str()) {
        return true;
    }
    // The reference's `([a-z0-9])([A-Z])` -> `\1_\2`, ASCII classes only. A match never
    // shares a character with the one before it, so looking at the previous character is
    // the same substitution.
    let mut split = String::with_capacity(name.len() + 4);
    let mut prev = None;
    for c in name.chars() {
        if c.is_ascii_uppercase()
            && prev.is_some_and(|p: char| p.is_ascii_lowercase() || p.is_ascii_digit())
        {
            split.push('_');
        }
        split.push(c);
        prev = Some(c);
    }
    split
        .to_lowercase()
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .any(|part| BANNED_PARTS.contains(&part))
}

/// Where in a file a problem is.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum At {
    /// The file as a whole.
    File,
    /// A table, by its dotted path (`quota`); the reference writes it `[quota]`.
    Table(String),
    /// A key, by its dotted path with list indexes (`alerts.cost_usd_thresholds[1]`).
    Key(String),
    /// A line, counted from 1.
    Line(usize),
}

/// The value types the checks ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Type {
    /// `true` or `false`.
    Bool,
    /// An integer.
    Int,
    /// A number: an integer or a float.
    Float,
    Str,
    /// An integer or the string `"auto"`.
    IntOrAuto,
    List,
    Table,
}

impl Type {
    /// Whether `value` is of this type. A boolean is never a number.
    #[must_use]
    pub fn holds(self, value: &Value) -> bool {
        match self {
            Type::Bool => value.is_bool(),
            Type::Int => value.is_integer(),
            Type::Float => value.is_integer() || value.is_float(),
            Type::Str => value.is_str(),
            Type::IntOrAuto => value.is_integer() || value.as_str() == Some("auto"),
            Type::List => value.is_array(),
            Type::Table => value.is_table(),
        }
    }
}

/// A number as the file wrote it, for a sentence that quotes the value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Number {
    Int(i64),
    Float(f64),
}

impl Number {
    fn of(value: &Value) -> Option<Number> {
        match value {
            Value::Integer(i) => Some(Number::Int(*i)),
            Value::Float(f) => Some(Number::Float(*f)),
            _ => None,
        }
    }

    /// The exact order of two numbers, as Python compares an `int` with a `float`: no
    /// rounding of a large integer. `None` only for NaN.
    #[must_use]
    pub fn cmp_exact(self, other: Number) -> Option<Ordering> {
        match (self, other) {
            (Number::Int(a), Number::Int(b)) => Some(a.cmp(&b)),
            (Number::Float(a), Number::Float(b)) => a.partial_cmp(&b),
            (Number::Int(a), Number::Float(b)) => int_float_cmp(a, b),
            (Number::Float(a), Number::Int(b)) => int_float_cmp(b, a).map(Ordering::reverse),
        }
    }

    fn as_f64(self) -> f64 {
        match self {
            // The reference's `float(v)`: the nearest float.
            #[allow(clippy::cast_precision_loss)]
            Number::Int(i) => i as f64,
            Number::Float(f) => f,
        }
    }
}

/// `i` against `f` without rounding `i`.
fn int_float_cmp(i: i64, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    // 2^63 is exact as a float; every i64 is below it and at or above -2^63.
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    if f >= TWO_63 {
        return Some(Ordering::Less);
    }
    if f < -TWO_63 {
        return Some(Ordering::Greater);
    }
    let whole = f.trunc();
    // In range and integral, so the cast is exact.
    #[allow(clippy::cast_possible_truncation)]
    let w = whole as i64;
    Some(match i.cmp(&w) {
        Ordering::Equal if f > whole => Ordering::Less,
        Ordering::Equal if f < whole => Ordering::Greater,
        o => o,
    })
}

/// What is wrong. The values are the ones the reference's sentence quotes.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ProblemKind {
    /// The text is not TOML that `tomllib` reads. `message` is the `toml` crate's, `None`
    /// for a text only TOML 1.1 allows.
    Syntax {
        message: Option<String>,
    },
    /// A key that fixes a concurrency count, at any depth.
    ConcurrencyKey,
    /// A `nan` or an infinity (PORT_DEFECTS.md P4b-18).
    NonFinite,
    /// A token pattern of [`redact`] matched: `kind` is the pattern's.
    Secret {
        kind: &'static str,
    },
    /// A key the table does not have; `allowed` is the table's keys in the order the
    /// reference lists them.
    UnknownKey {
        allowed: Vec<&'static str>,
    },
    WrongType {
        want: Type,
    },
    /// A text that is not one of `allowed`.
    NotOneOf {
        allowed: &'static [&'static str],
        got: String,
    },
    /// A number outside `lo..=hi`.
    NotBetween {
        lo: i64,
        hi: i64,
        got: Number,
    },
    /// A list whose entries are not distinct entries of `allowed`.
    NotDistinctChoices {
        allowed: &'static [&'static str],
    },
    /// A list whose entries are not distinct personal skill ids (`K…`, §27.14).
    NotDistinctSkillIds,
    /// A table that does not map some of `roles` to a non-empty text each.
    NotRoleMap {
        roles: &'static [&'static str],
    },
    /// A `parser.pins` entry naming an offering its role does not have in `routes.toml`.
    PinNotInRole {
        offering: String,
    },
    /// A whole number that is not one of `allowed`.
    NotAllowedNumber {
        allowed: &'static [i64],
        got: i64,
    },
    /// A number below `lo`, or at `lo` when `strict`.
    TooSmall {
        lo: i64,
        strict: bool,
        got: Number,
    },
    /// A threshold list with an entry that is not a number above 0.
    NotPositiveNumbers,
    /// A threshold list that does not rise strictly.
    NotRising,
    /// A keychain item name that is a URL (holds `://`).
    UrlNotKeychainItem,
    /// A key the entry must have.
    Missing,
    /// A harness that is not one of [`super::routes::HARNESSES`].
    UnknownHarness {
        got: String,
    },
    /// An alias name that is not 1 to 64 ASCII letters, digits, `_` or `-`. `got` is the
    /// name when it is a value (`routes.toml`), `None` when it is the key itself.
    BadAliasName {
        got: Option<String>,
    },
    /// A vendor the alias's harness does not serve.
    WrongVendor {
        harness: String,
        allowed: &'static [&'static str],
        got: String,
    },
    /// A model name that starts with `-` or holds white space or an unprintable character.
    BadModelName,
    /// A role every bundle names, absent.
    MissingRole,
    /// A role whose `offerings` list is empty.
    EmptyOfferings,
    /// The same offering twice in one role.
    DuplicateOffering {
        id: String,
    },
    /// A pay-per-use API route, refused until P3.
    ApiRoute {
        route: String,
        allowed: Vec<&'static str>,
    },
    /// A route that does not exist.
    UnknownRoute {
        got: String,
        allowed: Vec<&'static str>,
    },
    /// A route named with another harness than its own.
    RouteHarness {
        route: String,
        harness: &'static str,
    },
    /// An offering of a harness that must name its effort names none.
    EffortMissing {
        harness: String,
    },
    /// An effort level the harness does not take.
    UnknownEffort {
        harness: String,
        allowed: &'static [&'static str],
        got: String,
    },
    /// An alias `routes.toml` uses that `aliases.toml` does not have; `uses` are the
    /// places that name it.
    AliasMissing {
        uses: Vec<String>,
    },
    /// An alias with no model yet that `routes.toml` uses.
    AliasModelEmpty {
        harness: String,
        uses: Vec<String>,
    },
    /// A place name that is not 1 to 64 ASCII letters, digits, `_` or `-`.
    BadHostName,
    /// A place with no `kind`.
    HostKindMissing,
    /// A `kind` that is not one of [`super::hosts::HostKind`].
    UnknownHostKind {
        got: String,
    },
    /// A number that is not above 0.
    NotPositive,
    /// A number below 0.
    Negative,
    /// A Docker place with no `r2_image` (or an empty one).
    ImageMissing,
    /// An `r2_image` that is not an image reference.
    BadImage {
        got: String,
    },
    /// A remote place with no `ssh_target` (or an empty one).
    SshTargetMissing,
    /// An `ssh_target` that is not `user@host` or that the R2 runner refuses.
    BadSshTarget {
        got: String,
    },
    /// An `agy_worker_users` entry that is not a Unix user name.
    BadUnixUsers,
    /// The same name twice in `agy_worker_users`.
    DuplicateUnixUsers,
    /// A `parent` that is not another place of the file.
    BadParent {
        got: String,
    },
    /// Two or more `mac` places; `ids` are theirs, in key order.
    TwoMacs {
        ids: Vec<String>,
    },
    /// A control file the bundle must have, absent.
    FileMissing,
    /// A rubric file whose name (without `.md`) is not 1 to 64 ASCII letters, digits, `_`
    /// or `-`.
    BadRubricName,
    /// No `rubrics/default.md`, the rubric a judge falls back to.
    DefaultRubricMissing,
    /// Two aliases of the same model with different vendors: the problem is at the first,
    /// `other` is the second, `models` and `vendors` are theirs in that order.
    SameModelOtherVendor {
        other: String,
        models: [String; 2],
        vendors: [String; 2],
    },
    /// A build, test or chore offering with no verify offering of another model.
    NoCrossVerifier {
        offering: String,
        model: String,
    },
    /// The control folder is not there.
    DirMissing,
    /// A symbolic link in the control folder, or the folder itself one.
    Symlink,
    /// Where a folder must be, something else.
    NotDir,
    /// A folder or file owned by another user.
    NotOwned,
    /// A folder or file its group or other users may write.
    WritableByOthers,
    /// A file that would not open; `errno` says why.
    CannotOpen {
        errno: i32,
    },
    /// A FIFO, device or folder where a file must be.
    NotRegularFile,
    /// A file over the size limit, `max_kib` KiB.
    TooLarge {
        max_kib: u64,
    },
    /// A file that is not UTF-8 text.
    NotUtf8,
}

impl ProblemKind {
    /// A stable name for logs and for the message key a screen words it with.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            ProblemKind::Syntax { .. } => "toml_syntax",
            ProblemKind::ConcurrencyKey => "concurrency_key",
            ProblemKind::NonFinite => "non_finite",
            ProblemKind::Secret { .. } => "secret",
            ProblemKind::UnknownKey { .. } => "unknown_key",
            ProblemKind::WrongType { .. } => "wrong_type",
            ProblemKind::NotOneOf { .. } => "not_one_of",
            ProblemKind::NotBetween { .. } => "not_between",
            ProblemKind::NotAllowedNumber { .. } => "not_allowed_number",
            ProblemKind::NotDistinctChoices { .. } => "not_distinct_choices",
            ProblemKind::NotDistinctSkillIds => "not_distinct_skill_ids",
            ProblemKind::NotRoleMap { .. } => "not_role_map",
            ProblemKind::PinNotInRole { .. } => "pin_not_in_role",
            ProblemKind::TooSmall { .. } => "too_small",
            ProblemKind::NotPositiveNumbers => "not_positive_numbers",
            ProblemKind::NotRising => "not_rising",
            ProblemKind::UrlNotKeychainItem => "url_not_keychain_item",
            ProblemKind::Missing => "missing",
            ProblemKind::UnknownHarness { .. } => "unknown_harness",
            ProblemKind::BadAliasName { .. } => "bad_alias_name",
            ProblemKind::WrongVendor { .. } => "wrong_vendor",
            ProblemKind::BadModelName => "bad_model_name",
            ProblemKind::MissingRole => "missing_role",
            ProblemKind::EmptyOfferings => "empty_offerings",
            ProblemKind::DuplicateOffering { .. } => "duplicate_offering",
            ProblemKind::ApiRoute { .. } => "api_route",
            ProblemKind::UnknownRoute { .. } => "unknown_route",
            ProblemKind::EffortMissing { .. } => "effort_missing",
            ProblemKind::RouteHarness { .. } => "route_harness",
            ProblemKind::UnknownEffort { .. } => "unknown_effort",
            ProblemKind::AliasMissing { .. } => "alias_missing",
            ProblemKind::AliasModelEmpty { .. } => "alias_model_empty",
            ProblemKind::BadHostName => "bad_host_name",
            ProblemKind::HostKindMissing => "host_kind_missing",
            ProblemKind::UnknownHostKind { .. } => "unknown_host_kind",
            ProblemKind::NotPositive => "not_positive",
            ProblemKind::Negative => "negative",
            ProblemKind::ImageMissing => "image_missing",
            ProblemKind::BadImage { .. } => "bad_image",
            ProblemKind::SshTargetMissing => "ssh_target_missing",
            ProblemKind::BadSshTarget { .. } => "bad_ssh_target",
            ProblemKind::BadUnixUsers => "bad_unix_users",
            ProblemKind::DuplicateUnixUsers => "duplicate_unix_users",
            ProblemKind::BadParent { .. } => "bad_parent",
            ProblemKind::TwoMacs { .. } => "two_macs",
            ProblemKind::FileMissing => "file_missing",
            ProblemKind::BadRubricName => "bad_rubric_name",
            ProblemKind::DefaultRubricMissing => "default_rubric_missing",
            ProblemKind::SameModelOtherVendor { .. } => "same_model_other_vendor",
            ProblemKind::NoCrossVerifier { .. } => "no_cross_verifier",
            ProblemKind::DirMissing => "dir_missing",
            ProblemKind::Symlink => "symlink",
            ProblemKind::NotDir => "not_dir",
            ProblemKind::NotOwned => "not_owned",
            ProblemKind::WritableByOthers => "writable_by_others",
            ProblemKind::CannotOpen { .. } => "cannot_open",
            ProblemKind::NotRegularFile => "not_regular_file",
            ProblemKind::TooLarge { .. } => "too_large",
            ProblemKind::NotUtf8 => "not_utf8",
        }
    }
}

/// One problem of a control bundle.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    /// The file's name in the bundle (`policy.toml`, `rubrics/default.md`).
    pub file: String,
    pub at: At,
    pub kind: ProblemKind,
}

pub(super) fn push(problems: &mut Vec<Problem>, file: &str, at: At, kind: ProblemKind) {
    problems.push(Problem {
        file: file.to_string(),
        at,
        kind,
    });
}

/// Reads one control TOML file and runs the checks on its whole tree: a key that fixes a
/// concurrency count and a float that is not finite, wherever they are. `None` when the
/// text does not parse; the tree otherwise, whatever the checks found, so the section
/// readers can report the rest.
pub fn read_toml(file: &str, text: &str, problems: &mut Vec<Problem>) -> Option<Table> {
    let Some(doc) = parse_toml_v1_0(text.as_bytes()) else {
        let message = toml::from_str::<Table>(text)
            .err()
            .map(|e| e.message().to_string());
        push(problems, file, At::File, ProblemKind::Syntax { message });
        return None;
    };
    walk_table(file, &doc, "", problems);
    Some(doc)
}

fn child(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn walk_table(file: &str, table: &Table, path: &str, problems: &mut Vec<Problem>) {
    for (key, value) in table {
        let here = child(path, key);
        if is_concurrency_key(key) && !(file == POLICY && (path, key.as_str()) == WORKER_LIMIT_KEY)
        {
            push(
                problems,
                file,
                At::Key(here.clone()),
                ProblemKind::ConcurrencyKey,
            );
        }
        walk(file, value, &here, problems);
    }
}

fn walk(file: &str, value: &Value, path: &str, problems: &mut Vec<Problem>) {
    match value {
        Value::Table(t) => walk_table(file, t, path, problems),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                walk(file, item, &format!("{path}[{i}]"), problems);
            }
        }
        Value::Float(f) if !f.is_finite() => {
            push(
                problems,
                file,
                At::Key(path.to_string()),
                ProblemKind::NonFinite,
            );
        }
        _ => {}
    }
}

/// Whether `value` holds no `nan` and no infinity outside a table: [`read_toml`] reported
/// those, and a value holding one is not checked again. What a table holds is checked by
/// the reader of that table.
fn finite(value: &Value) -> bool {
    match value {
        Value::Float(f) => f.is_finite(),
        Value::Array(items) => items.iter().all(finite),
        _ => true,
    }
}

/// Whether `value` is a `ty`, reporting it at `at` when not. A value that is not
/// [`finite`] is passed over without a problem.
pub(super) fn typed(
    file: &str,
    at: At,
    value: &Value,
    ty: Type,
    problems: &mut Vec<Problem>,
) -> bool {
    if !finite(value) {
        return false;
    }
    if ty.holds(value) {
        return true;
    }
    push(problems, file, at, ProblemKind::WrongType { want: ty });
    false
}

/// Secrets never live in control files (§19.1): an apply copies the files into the
/// database. Each token-pattern match is a problem on its line (P1a-DEFAULT: a hit refuses
/// the bundle). The patterns are [`redact::find`]'s, the reference's and more (see the
/// module notes).
pub fn secret_scan(file: &str, text: &str, problems: &mut Vec<Problem>) {
    for f in redact::find(text) {
        let before = text.as_bytes().get(..f.start).unwrap_or_default();
        let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
        push(
            problems,
            file,
            At::Line(line),
            ProblemKind::Secret { kind: f.kind },
        );
    }
}

/// Every key of `table` that is not in `allowed`, but for concurrency keys, which
/// [`read_toml`] reports.
pub(super) fn unknown_keys(
    file: &str,
    path: &str,
    table: &Table,
    allowed: &[&'static str],
    problems: &mut Vec<Problem>,
) {
    for key in table.keys() {
        if allowed.contains(&key.as_str()) || is_concurrency_key(key) {
            continue;
        }
        push(
            problems,
            file,
            At::Key(child(path, key)),
            ProblemKind::UnknownKey {
                allowed: allowed.to_vec(),
            },
        );
    }
}

/// A personal skill id as the manager writes it (`K7`): one that `parse_id` takes but spells
/// otherwise (`K07`) would let two entries name one skill.
fn is_skill_id(text: &str) -> bool {
    parse_id(text, Some(Kind::Skill))
        .ok()
        .and_then(|(kind, n)| format_id(kind, n))
        .is_some_and(|id| id == text)
}

/// The check on a value of the right type, after the type.
#[derive(Clone, Copy, Debug)]
enum Check {
    None,
    OneOf(&'static [&'static str]),
    AllowedNumbers(&'static [i64]),
    Choices(&'static [&'static str]),
    SkillIds,
    RoleMap,
    Between(i64, i64),
    AtLeast(i64),
    Above(i64),
    Thresholds,
    KeychainRef,
}

impl Check {
    fn run(self, value: &Value) -> Option<ProblemKind> {
        match self {
            Check::None => None,
            Check::OneOf(allowed) => {
                let got = value.as_str()?;
                (!allowed.contains(&got)).then(|| ProblemKind::NotOneOf {
                    allowed,
                    got: got.to_string(),
                })
            }
            Check::AllowedNumbers(allowed) => {
                let got = value.as_integer()?;
                (!allowed.contains(&got)).then_some(ProblemKind::NotAllowedNumber { allowed, got })
            }
            Check::Choices(allowed) => {
                let items = value.as_array()?;
                let ok = items.iter().enumerate().all(|(i, x)| {
                    x.as_str().is_some_and(|t| allowed.contains(&t)) && !items[..i].contains(x)
                });
                (!ok).then_some(ProblemKind::NotDistinctChoices { allowed })
            }
            Check::SkillIds => {
                let items = value.as_array()?;
                let ok = items
                    .iter()
                    .enumerate()
                    .all(|(i, x)| x.as_str().is_some_and(is_skill_id) && !items[..i].contains(x));
                (!ok).then_some(ProblemKind::NotDistinctSkillIds)
            }
            Check::RoleMap => {
                let ok = value.as_table()?.iter().all(|(role, id)| {
                    ROLE_NAMES.contains(&role.as_str())
                        && id.as_str().is_some_and(|t| !t.is_empty())
                });
                (!ok).then_some(ProblemKind::NotRoleMap { roles: &ROLE_NAMES })
            }
            Check::Between(lo, hi) => {
                let got = Number::of(value)?;
                let inside = got.cmp_exact(Number::Int(lo)).is_some_and(Ordering::is_ge)
                    && got.cmp_exact(Number::Int(hi)).is_some_and(Ordering::is_le);
                (!inside).then_some(ProblemKind::NotBetween { lo, hi, got })
            }
            Check::AtLeast(lo) | Check::Above(lo) => {
                let strict = matches!(self, Check::Above(_));
                let got = Number::of(value)?;
                let order = got.cmp_exact(Number::Int(lo));
                let ok = if strict {
                    order.is_some_and(Ordering::is_gt)
                } else {
                    order.is_some_and(Ordering::is_ge)
                };
                (!ok).then_some(ProblemKind::TooSmall { lo, strict, got })
            }
            Check::Thresholds => {
                let items = value.as_array()?;
                let numbers: Option<Vec<Number>> = items
                    .iter()
                    .map(|x| {
                        Number::of(x)
                            .filter(|n| n.cmp_exact(Number::Int(0)).is_some_and(Ordering::is_gt))
                    })
                    .collect();
                let Some(numbers) = numbers else {
                    return Some(ProblemKind::NotPositiveNumbers);
                };
                let rising = numbers
                    .windows(2)
                    .all(|w| w[1].cmp_exact(w[0]).is_some_and(Ordering::is_gt));
                (!rising).then_some(ProblemKind::NotRising)
            }
            Check::KeychainRef => value
                .as_str()?
                .contains("://")
                .then_some(ProblemKind::UrlNotKeychainItem),
        }
    }
}

// ---------------------------------------------------------------------------------------
// policy.toml (§19.2). The defaults are the §19.2 values.

/// `[memory] mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemoryMode {
    #[default]
    Max,
    Normal,
}

impl MemoryMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryMode::Max => "max",
            MemoryMode::Normal => "normal",
        }
    }
}

/// `[quality] arena` (U53): whether a `prototype` design offers two candidates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArenaSetting {
    #[default]
    Ask,
    Off,
}

impl ArenaSetting {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ArenaSetting::Ask => "ask",
            ArenaSetting::Off => "off",
        }
    }
}

/// `[seed] guardrails` (U49): how strong the guardrails of the next Seed are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Guardrails {
    #[default]
    Strict,
    Light,
    Off,
}

impl Guardrails {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Guardrails::Strict => "strict",
            Guardrails::Light => "light",
            Guardrails::Off => "off",
        }
    }
}

/// `[ui] locale` (U3): `auto` reads the system language (`LANG`; English when unknown).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocaleSetting {
    #[default]
    Auto,
    Ko,
    En,
}

impl LocaleSetting {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            LocaleSetting::Auto => "auto",
            LocaleSetting::Ko => "ko",
            LocaleSetting::En => "en",
        }
    }
}

/// `[commander] soft_guard_mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SoftGuardMode {
    #[default]
    Warn,
    Reject,
}

impl SoftGuardMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SoftGuardMode::Warn => "warn",
            SoftGuardMode::Reject => "reject",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryPolicy {
    pub mode: MemoryMode,
    /// How many workers run at once, set by the person; `None` is `"auto"`, as many as the
    /// measurements take (§7.4).
    pub max_workers: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaPolicy {
    pub aimd_enabled: bool,
    pub reserve_at_90pct: bool,
    pub human_reserve_pct: i64,
    /// v5 (U17): the vendors whose limits to spend first, first first; empty is unset.
    pub save_order: Vec<String>,
}

impl Default for QuotaPolicy {
    fn default() -> Self {
        QuotaPolicy {
            aimd_enabled: true,
            reserve_at_90pct: true,
            human_reserve_pct: 0,
            save_order: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreditsPolicy {
    pub allow_claude_overage_fallback: bool,
    pub allow_google_ai_credits: bool,
    /// v5 (U11, X6): whether work may move to a paid API route.
    pub allow_api_fallback: bool,
    /// v5 (U11): the daily spend cap of the API key routes, in dollars.
    pub api_daily_cap_usd: f64,
    /// v5 (U11).
    pub api_use_when: ApiUseWhen,
}

impl Default for CreditsPolicy {
    fn default() -> Self {
        CreditsPolicy {
            allow_claude_overage_fallback: true,
            allow_google_ai_credits: false,
            allow_api_fallback: false,
            api_daily_cap_usd: 5.0,
            api_use_when: ApiUseWhen::AfterSubscription,
        }
    }
}

/// `[credits] api_use_when` (U11): when an API key route is used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ApiUseWhen {
    /// Only once the vendor's subscription limit is spent.
    #[default]
    AfterSubscription,
    /// For a vendor with no subscription.
    Always,
}

impl ApiUseWhen {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ApiUseWhen::AfterSubscription => "after_subscription",
            ApiUseWhen::Always => "always",
        }
    }
}

/// v5 `[parser]` (U6, U9).
#[derive(Clone, Debug, PartialEq)]
pub struct ParserPolicy {
    pub enabled: bool,
    /// Role to the offering id it always takes; a role not here is the parser's choice.
    pub pins: BTreeMap<String, String>,
}

impl Default for ParserPolicy {
    fn default() -> Self {
        ParserPolicy {
            enabled: true,
            pins: BTreeMap::new(),
        }
    }
}

/// v5 `[skills]` (U42).
#[derive(Clone, Debug, PartialEq)]
pub struct SkillsPolicy {
    pub auto_scan: bool,
    /// The personal skills turned off, by the id the screen's exclude action sends
    /// (`skill_set_excluded{skill_id}`, `K…`): it tells two skills of one name apart.
    pub disabled: Vec<String>,
}

impl Default for SkillsPolicy {
    fn default() -> Self {
        SkillsPolicy {
            auto_scan: true,
            disabled: Vec::new(),
        }
    }
}

/// P1a-DEFAULT: one agy login home (owner decision 2026-12-07, §6.3, §17.6).
pub const AGY_LOGIN_HOMES_DEFAULT: i64 = 1;
pub const AGY_LOGIN_HOMES_MAX: i64 = 8;

#[derive(Clone, Debug, PartialEq)]
pub struct AgyPolicy {
    /// How many orch-owned agy login homes (`agy-homes/1..n`) workers and judges use; one
    /// agy process per home at a time. Each needs one login.
    pub login_homes: i64,
}

impl Default for AgyPolicy {
    fn default() -> Self {
        AgyPolicy {
            login_homes: AGY_LOGIN_HOMES_DEFAULT,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MergeQueuePolicy {
    pub backpressure_enabled: bool,
    pub backpressure_threshold_min: i64,
}

impl Default for MergeQueuePolicy {
    fn default() -> Self {
        MergeQueuePolicy {
            backpressure_enabled: true,
            backpressure_threshold_min: 60,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacementPolicy {
    pub transfer_time_to_gib_per_min: f64,
    pub mac_large_artifact_wait_max_min: i64,
}

impl Default for PlacementPolicy {
    fn default() -> Self {
        PlacementPolicy {
            transfer_time_to_gib_per_min: 0.25,
            mac_large_artifact_wait_max_min: 30,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommanderPolicy {
    pub soft_guard_mode: SoftGuardMode,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AlertsPolicy {
    pub cost_usd_thresholds: Vec<f64>,
    pub webhook_url_keychain_ref: String,
    pub notify_on_goal_complete: bool,
    /// v5 (U25): a desktop notice too.
    pub desktop: bool,
    /// v5 (U25): a count in the terminal tab's title.
    pub tab_title_badge: bool,
}

impl Default for AlertsPolicy {
    fn default() -> Self {
        AlertsPolicy {
            cost_usd_thresholds: vec![20.0, 50.0, 100.0],
            webhook_url_keychain_ref: String::new(),
            notify_on_goal_complete: true,
            desktop: false,
            tab_title_badge: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RemoteControlPolicy {
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UiPolicy {
    pub intent_enabled: bool,
    /// v5 (U3).
    pub locale: LocaleSetting,
    /// v5 (U3): the mouse at start; `orch --mouse` and `--no-mouse` override it for one run.
    pub mouse: bool,
    /// v5 (U28).
    pub autocomplete: bool,
}

impl Default for UiPolicy {
    fn default() -> Self {
        UiPolicy {
            intent_enabled: true,
            locale: LocaleSetting::Auto,
            mouse: true,
            autocomplete: true,
        }
    }
}

/// v5 `[approval]`.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalPolicy {
    pub default: ApprovalMode,
}

impl Default for ApprovalPolicy {
    fn default() -> Self {
        ApprovalPolicy {
            default: ApprovalMode::ReviewImportant,
        }
    }
}

/// v5 `[run]`.
#[derive(Clone, Debug, PartialEq)]
pub struct RunPolicy {
    pub mode: RunMode,
}

impl Default for RunPolicy {
    fn default() -> Self {
        RunPolicy {
            mode: RunMode::Foreground,
        }
    }
}

/// v5 `[landing]`.
#[derive(Clone, Debug, PartialEq)]
pub struct LandingPolicy {
    pub default: LandingTarget,
}

impl Default for LandingPolicy {
    fn default() -> Self {
        LandingPolicy {
            default: LandingTarget::Branch,
        }
    }
}

/// `[quality] premise_review_after` takes only these (U54): `2` (the default) or `0` (off).
pub const PREMISE_REVIEW_AFTER: [i64; 2] = [0, 2];

/// v5 `[quality]` (U53, U54, U56).
#[derive(Clone, Debug, PartialEq)]
pub struct QualityPolicy {
    /// Failures in a row at one gate before the next attempt reviews the premise; 0 is off.
    pub premise_review_after: i64,
    /// The share of verification to aim at, not a cap (§26.12).
    pub verify_share_target: f64,
    pub arena: ArenaSetting,
}

impl Default for QualityPolicy {
    fn default() -> Self {
        QualityPolicy {
            premise_review_after: 2,
            verify_share_target: 0.7,
            arena: ArenaSetting::Ask,
        }
    }
}

/// v5 `[seed]` (U49).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeedPolicy {
    pub guardrails: Guardrails,
}

/// `policy.toml`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Policy {
    pub memory: MemoryPolicy,
    pub quota: QuotaPolicy,
    pub credits: CreditsPolicy,
    pub agy: AgyPolicy,
    pub merge_queue: MergeQueuePolicy,
    pub placement: PlacementPolicy,
    pub commander: CommanderPolicy,
    pub alerts: AlertsPolicy,
    pub remote_control: RemoteControlPolicy,
    pub ui: UiPolicy,
    pub approval: ApprovalPolicy,
    pub run: RunPolicy,
    pub landing: LandingPolicy,
    pub quality: QualityPolicy,
    pub seed: SeedPolicy,
    pub parser: ParserPolicy,
    pub skills: SkillsPolicy,
}

/// One key of a section: its type, the check after the type, and where a good value goes.
struct Key<T> {
    name: &'static str,
    ty: Type,
    check: Check,
    set: fn(&mut T, &Value),
}

struct Section<T: 'static> {
    name: &'static str,
    keys: &'static [Key<T>],
}

fn bool_of(v: &Value) -> bool {
    v.as_bool().unwrap_or_default()
}

fn int_of(v: &Value) -> i64 {
    v.as_integer().unwrap_or_default()
}

fn float_of(v: &Value) -> f64 {
    Number::of(v).map_or(0.0, Number::as_f64)
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn texts_of(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|items| items.iter().map(str_of).collect())
        .unwrap_or_default()
}

/// The setters run only on a value that passed its type and check.
const POLICY_SPEC: &[Section<Policy>] = &[
    Section {
        name: "memory",
        keys: &[
            Key {
                name: "mode",
                ty: Type::Str,
                check: Check::OneOf(&["max", "normal"]),
                set: |p, v| {
                    p.memory.mode = if v.as_str() == Some("normal") {
                        MemoryMode::Normal
                    } else {
                        MemoryMode::Max
                    };
                },
            },
            Key {
                name: "max_workers",
                ty: Type::IntOrAuto,
                // No number is `"auto"`, which the check passes over.
                check: Check::Between(1, MAX_WORKERS),
                set: |p, v| {
                    p.memory.max_workers = v.as_integer().and_then(|n| u32::try_from(n).ok());
                },
            },
        ],
    },
    Section {
        name: "quota",
        keys: &[
            Key {
                name: "aimd_enabled",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.quota.aimd_enabled = bool_of(v),
            },
            Key {
                name: "reserve_at_90pct",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.quota.reserve_at_90pct = bool_of(v),
            },
            Key {
                name: "human_reserve_pct",
                ty: Type::Int,
                check: Check::Between(0, 50),
                set: |p, v| p.quota.human_reserve_pct = int_of(v),
            },
            Key {
                name: "save_order",
                ty: Type::List,
                check: Check::Choices(&VENDORS),
                set: |p, v| p.quota.save_order = texts_of(v),
            },
        ],
    },
    Section {
        name: "credits",
        keys: &[
            Key {
                name: "allow_claude_overage_fallback",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.credits.allow_claude_overage_fallback = bool_of(v),
            },
            Key {
                name: "allow_google_ai_credits",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.credits.allow_google_ai_credits = bool_of(v),
            },
            Key {
                name: "allow_api_fallback",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.credits.allow_api_fallback = bool_of(v),
            },
            Key {
                name: "api_daily_cap_usd",
                ty: Type::Float,
                check: Check::Above(0),
                set: |p, v| p.credits.api_daily_cap_usd = float_of(v),
            },
            Key {
                name: "api_use_when",
                ty: Type::Str,
                check: Check::OneOf(&["after_subscription", "always"]),
                set: |p, v| {
                    p.credits.api_use_when = if v.as_str() == Some("always") {
                        ApiUseWhen::Always
                    } else {
                        ApiUseWhen::AfterSubscription
                    };
                },
            },
        ],
    },
    Section {
        name: "agy",
        keys: &[Key {
            name: "login_homes",
            ty: Type::Int,
            check: Check::Between(1, AGY_LOGIN_HOMES_MAX),
            set: |p, v| p.agy.login_homes = int_of(v),
        }],
    },
    Section {
        name: "merge_queue",
        keys: &[
            Key {
                name: "backpressure_enabled",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.merge_queue.backpressure_enabled = bool_of(v),
            },
            Key {
                name: "backpressure_threshold_min",
                ty: Type::Int,
                check: Check::AtLeast(1),
                set: |p, v| p.merge_queue.backpressure_threshold_min = int_of(v),
            },
        ],
    },
    Section {
        name: "placement",
        keys: &[
            Key {
                name: "transfer_time_to_gib_per_min",
                ty: Type::Float,
                check: Check::Above(0),
                set: |p, v| p.placement.transfer_time_to_gib_per_min = float_of(v),
            },
            Key {
                name: "mac_large_artifact_wait_max_min",
                ty: Type::Int,
                check: Check::AtLeast(0),
                set: |p, v| p.placement.mac_large_artifact_wait_max_min = int_of(v),
            },
        ],
    },
    Section {
        name: "commander",
        keys: &[Key {
            name: "soft_guard_mode",
            ty: Type::Str,
            check: Check::OneOf(&["warn", "reject"]),
            set: |p, v| {
                p.commander.soft_guard_mode = if v.as_str() == Some("reject") {
                    SoftGuardMode::Reject
                } else {
                    SoftGuardMode::Warn
                };
            },
        }],
    },
    Section {
        name: "alerts",
        keys: &[
            Key {
                name: "cost_usd_thresholds",
                ty: Type::List,
                check: Check::Thresholds,
                set: |p, v| {
                    p.alerts.cost_usd_thresholds = v
                        .as_array()
                        .map(|items| items.iter().map(float_of).collect())
                        .unwrap_or_default();
                },
            },
            Key {
                name: "webhook_url_keychain_ref",
                ty: Type::Str,
                check: Check::KeychainRef,
                set: |p, v| p.alerts.webhook_url_keychain_ref = str_of(v),
            },
            Key {
                name: "notify_on_goal_complete",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.alerts.notify_on_goal_complete = bool_of(v),
            },
            Key {
                name: "desktop",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.alerts.desktop = bool_of(v),
            },
            Key {
                name: "tab_title_badge",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.alerts.tab_title_badge = bool_of(v),
            },
        ],
    },
    Section {
        name: "remote_control",
        keys: &[Key {
            name: "enabled",
            ty: Type::Bool,
            check: Check::None,
            set: |p, v| p.remote_control.enabled = bool_of(v),
        }],
    },
    Section {
        name: "ui",
        keys: &[
            Key {
                name: "intent_enabled",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.ui.intent_enabled = bool_of(v),
            },
            Key {
                name: "locale",
                ty: Type::Str,
                check: Check::OneOf(&["auto", "ko", "en"]),
                set: |p, v| {
                    p.ui.locale = match v.as_str() {
                        Some("ko") => LocaleSetting::Ko,
                        Some("en") => LocaleSetting::En,
                        _ => LocaleSetting::Auto,
                    };
                },
            },
            Key {
                name: "mouse",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.ui.mouse = bool_of(v),
            },
            Key {
                name: "autocomplete",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.ui.autocomplete = bool_of(v),
            },
        ],
    },
    Section {
        name: "approval",
        keys: &[Key {
            name: "default",
            ty: Type::Str,
            check: Check::OneOf(&["review_important", "auto"]),
            set: |p, v| {
                p.approval.default = if v.as_str() == Some("auto") {
                    ApprovalMode::Auto
                } else {
                    ApprovalMode::ReviewImportant
                };
            },
        }],
    },
    Section {
        name: "run",
        keys: &[Key {
            name: "mode",
            ty: Type::Str,
            check: Check::OneOf(&["foreground", "unattended"]),
            set: |p, v| {
                p.run.mode = if v.as_str() == Some("unattended") {
                    RunMode::Unattended
                } else {
                    RunMode::Foreground
                };
            },
        }],
    },
    Section {
        name: "landing",
        keys: &[Key {
            name: "default",
            ty: Type::Str,
            check: Check::OneOf(&["branch", "draft_pr", "main"]),
            set: |p, v| {
                p.landing.default = match v.as_str() {
                    Some("draft_pr") => LandingTarget::DraftPr,
                    Some("main") => LandingTarget::Main,
                    _ => LandingTarget::Branch,
                };
            },
        }],
    },
    Section {
        name: "quality",
        keys: &[
            Key {
                name: "premise_review_after",
                ty: Type::Int,
                check: Check::AllowedNumbers(&PREMISE_REVIEW_AFTER),
                set: |p, v| p.quality.premise_review_after = int_of(v),
            },
            Key {
                name: "verify_share_target",
                ty: Type::Float,
                check: Check::Between(0, 1),
                set: |p, v| p.quality.verify_share_target = float_of(v),
            },
            Key {
                name: "arena",
                ty: Type::Str,
                check: Check::OneOf(&["ask", "off"]),
                set: |p, v| {
                    p.quality.arena = if v.as_str() == Some("off") {
                        ArenaSetting::Off
                    } else {
                        ArenaSetting::Ask
                    };
                },
            },
        ],
    },
    Section {
        name: "seed",
        keys: &[Key {
            name: "guardrails",
            ty: Type::Str,
            check: Check::OneOf(&["strict", "light", "off"]),
            set: |p, v| {
                p.seed.guardrails = match v.as_str() {
                    Some("light") => Guardrails::Light,
                    Some("off") => Guardrails::Off,
                    _ => Guardrails::Strict,
                };
            },
        }],
    },
    Section {
        name: "parser",
        keys: &[
            Key {
                name: "enabled",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.parser.enabled = bool_of(v),
            },
            Key {
                name: "pins",
                ty: Type::Table,
                check: Check::RoleMap,
                set: |p, v| {
                    p.parser.pins = v
                        .as_table()
                        .map(|t| t.iter().map(|(r, id)| (r.clone(), str_of(id))).collect())
                        .unwrap_or_default();
                },
            },
        ],
    },
    Section {
        name: "skills",
        keys: &[
            Key {
                name: "auto_scan",
                ty: Type::Bool,
                check: Check::None,
                set: |p, v| p.skills.auto_scan = bool_of(v),
            },
            Key {
                name: "disabled",
                ty: Type::List,
                check: Check::SkillIds,
                set: |p, v| p.skills.disabled = texts_of(v),
            },
        ],
    },
];

/// Reads the sections of `spec` from `doc` into `out`: every key of a known section is
/// checked for its type and then its check, and a good value is set. A section or key
/// that is missing keeps what `out` has.
fn read_sections<T: 'static>(
    file: &str,
    spec: &[Section<T>],
    doc: &Table,
    out: &mut T,
    problems: &mut Vec<Problem>,
) {
    let names: Vec<&'static str> = spec.iter().map(|s| s.name).collect();
    unknown_keys(file, "", doc, &names, problems);
    for section in spec {
        let Some(value) = doc.get(section.name) else {
            continue;
        };
        let at = At::Table(section.name.to_string());
        if !typed(file, at, value, Type::Table, problems) {
            continue;
        }
        let Some(table) = value.as_table() else {
            continue;
        };
        let keys: Vec<&'static str> = section.keys.iter().map(|k| k.name).collect();
        unknown_keys(file, section.name, table, &keys, problems);
        for key in section.keys {
            let Some(v) = table.get(key.name) else {
                continue;
            };
            let at = || At::Key(format!("{}.{}", section.name, key.name));
            if !typed(file, at(), v, key.ty, problems) {
                continue;
            }
            if let Some(kind) = key.check.run(v) {
                push(problems, file, at(), kind);
                continue;
            }
            (key.set)(out, v);
        }
    }
}

/// `policy.toml` from its tree ([`read_toml`]). Missing sections and keys take the §19.2
/// defaults (P1a-DEFAULT), and so does a key with a problem.
#[must_use]
pub fn parse_policy(doc: &Table, problems: &mut Vec<Problem>) -> Policy {
    let mut policy = Policy::default();
    read_sections(POLICY, POLICY_SPEC, doc, &mut policy, problems);
    policy
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> (Option<Policy>, Vec<Problem>) {
        let mut problems = Vec::new();
        let policy =
            read_toml(POLICY, text, &mut problems).map(|doc| parse_policy(&doc, &mut problems));
        (policy, problems)
    }

    fn codes(problems: &[Problem]) -> Vec<(At, &'static str)> {
        problems
            .iter()
            .map(|p| (p.at.clone(), p.kind.code()))
            .collect()
    }

    fn key(path: &str) -> At {
        At::Key(path.to_string())
    }

    #[test]
    fn an_empty_file_is_the_defaults() {
        let (policy, problems) = read("");
        assert_eq!(problems, vec![]);
        let policy = policy.unwrap();
        assert_eq!(policy, Policy::default());
        assert_eq!(policy.alerts.cost_usd_thresholds, vec![20.0, 50.0, 100.0]);
        assert_eq!(policy.agy.login_homes, 1);
        assert!(policy.quota.aimd_enabled && !policy.credits.allow_google_ai_credits);
    }

    #[test]
    fn the_v5_keys_have_their_defaults_and_take_their_values() {
        let d = Policy::default();
        assert_eq!(d.approval.default, ApprovalMode::ReviewImportant);
        assert_eq!(d.run.mode, RunMode::Foreground);
        assert_eq!(d.landing.default, LandingTarget::Branch);
        assert_eq!(
            (
                d.quality.premise_review_after,
                d.quality.verify_share_target,
                d.quality.arena
            ),
            (2, 0.7, ArenaSetting::Ask)
        );
        assert_eq!(d.seed.guardrails, Guardrails::Strict);
        assert_eq!(
            (d.ui.locale, d.ui.mouse, d.ui.autocomplete),
            (LocaleSetting::Auto, true, true)
        );
        assert!(!d.alerts.desktop && d.alerts.tab_title_badge);

        let (policy, problems) = read(
            "[approval]\ndefault = \"auto\"\n[run]\nmode = \"unattended\"\n\
             [landing]\ndefault = \"draft_pr\"\n\
             [quality]\npremise_review_after = 0\nverify_share_target = 1\narena = \"off\"\n\
             [seed]\nguardrails = \"light\"\n\
             [ui]\nlocale = \"en\"\nmouse = false\nautocomplete = false\n\
             [alerts]\ndesktop = true\ntab_title_badge = false\n",
        );
        assert_eq!(problems, vec![]);
        let p = policy.unwrap();
        assert_eq!(p.approval.default, ApprovalMode::Auto);
        assert_eq!(p.run.mode, RunMode::Unattended);
        assert_eq!(p.landing.default, LandingTarget::DraftPr);
        assert_eq!(
            (
                p.quality.premise_review_after,
                p.quality.verify_share_target,
                p.quality.arena
            ),
            (0, 1.0, ArenaSetting::Off)
        );
        assert_eq!(p.seed.guardrails, Guardrails::Light);
        assert_eq!(
            (p.ui.locale, p.ui.mouse, p.ui.autocomplete),
            (LocaleSetting::En, false, false)
        );
        assert!(p.alerts.desktop && !p.alerts.tab_title_badge);
        for (text, want) in [
            ("[landing]\ndefault = \"main\"\n", LandingTarget::Main),
            ("[landing]\ndefault = \"branch\"\n", LandingTarget::Branch),
        ] {
            assert_eq!(read(text).0.unwrap().landing.default, want);
        }
        for (text, want) in [
            ("[seed]\nguardrails = \"off\"\n", Guardrails::Off),
            ("[seed]\nguardrails = \"strict\"\n", Guardrails::Strict),
        ] {
            assert_eq!(read(text).0.unwrap().seed.guardrails, want);
        }
        assert_eq!(
            read("[ui]\nlocale = \"ko\"\n").0.unwrap().ui.locale,
            LocaleSetting::Ko
        );
        assert_eq!(
            read("[quality]\npremise_review_after = 2\nverify_share_target = 0\n")
                .0
                .unwrap()
                .quality
                .verify_share_target,
            0.0
        );
    }

    #[test]
    fn bad_v5_values_are_problems_and_keep_the_defaults() {
        let (policy, problems) = read(
            "[quality]\npremise_review_after = 1\nverify_share_target = 1.5\narena = \"on\"\n\
             [run]\nmode = \"daemon\"\n[ui]\nlocale = \"fr\"\n[seed]\nguardrails = 1\n\
             [landing]\ntarget = \"main\"\n",
        );
        assert_eq!(
            codes(&problems),
            vec![
                (key("ui.locale"), "not_one_of"),
                (key("run.mode"), "not_one_of"),
                (key("landing.target"), "unknown_key"),
                (key("quality.premise_review_after"), "not_allowed_number"),
                (key("quality.verify_share_target"), "not_between"),
                (key("quality.arena"), "not_one_of"),
                (key("seed.guardrails"), "wrong_type"),
            ]
        );
        assert_eq!(policy.unwrap(), Policy::default());
        let (_, problems) = read("[quality]\npremise_review_after = -2\n");
        assert!(matches!(
            problems[0].kind,
            ProblemKind::NotAllowedNumber {
                allowed: &[0, 2],
                got: -2
            }
        ));
    }

    #[test]
    fn the_v5_lists_and_maps_have_their_defaults_and_take_their_values() {
        let d = Policy::default();
        assert!(d.quota.save_order.is_empty());
        assert_eq!(
            (
                d.credits.allow_api_fallback,
                d.credits.api_daily_cap_usd,
                d.credits.api_use_when
            ),
            (false, 5.0, ApiUseWhen::AfterSubscription)
        );
        assert!(d.parser.enabled && d.parser.pins.is_empty());
        assert!(d.skills.auto_scan && d.skills.disabled.is_empty());

        let (policy, problems) = read(
            "[quota]\nsave_order = [\"google\", \"anthropic\"]\n\
             [credits]\nallow_api_fallback = true\napi_daily_cap_usd = 2\napi_use_when = \"always\"\n\
             [parser]\nenabled = false\npins = { plan = \"claude.claude_plan.opus.none\", verify = \"v\" }\n\
             [skills]\nauto_scan = false\ndisabled = [\"K1\", \"K2\"]\n",
        );
        assert_eq!(problems, vec![]);
        let p = policy.unwrap();
        assert_eq!(p.quota.save_order, ["google", "anthropic"]);
        assert_eq!(
            (
                p.credits.allow_api_fallback,
                p.credits.api_daily_cap_usd,
                p.credits.api_use_when
            ),
            (true, 2.0, ApiUseWhen::Always)
        );
        assert!(!p.parser.enabled);
        assert_eq!(
            p.parser.pins.into_iter().collect::<Vec<_>>(),
            [
                (
                    "plan".to_string(),
                    "claude.claude_plan.opus.none".to_string()
                ),
                ("verify".to_string(), "v".to_string())
            ]
        );
        assert!(!p.skills.auto_scan);
        assert_eq!(p.skills.disabled, ["K1", "K2"]);
        let (policy, problems) = read("[quota]\nsave_order = []\n[skills]\ndisabled = []\n");
        assert_eq!(problems, vec![]);
        assert_eq!(policy.unwrap(), Policy::default());
        assert_eq!(
            read("[credits]\napi_use_when = \"after_subscription\"\n")
                .0
                .unwrap()
                .credits
                .api_use_when,
            ApiUseWhen::AfterSubscription
        );
    }

    #[test]
    fn bad_v5_lists_and_maps_are_one_problem_each() {
        for (text, at, code) in [
            (
                "[quota]\nsave_order = [\"google\", \"google\"]\n",
                "quota.save_order",
                "not_distinct_choices",
            ),
            (
                "[quota]\nsave_order = [\"azure\"]\n",
                "quota.save_order",
                "not_distinct_choices",
            ),
            (
                "[quota]\nsave_order = [\"openai\", 1]\n",
                "quota.save_order",
                "not_distinct_choices",
            ),
            (
                "[quota]\nsave_order = \"google\"\n",
                "quota.save_order",
                "wrong_type",
            ),
            (
                "[skills]\ndisabled = [\"a\", \"b\", \"a\"]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[skills]\ndisabled = [\"\"]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[skills]\ndisabled = [1]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[skills]\ndisabled = [\"K1\", \"K1\"]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[skills]\ndisabled = [\"review\"]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[skills]\ndisabled = [\"K0\"]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[skills]\ndisabled = [\"K1\", \"K01\"]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[skills]\ndisabled = [\"k1\"]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[skills]\ndisabled = [\"C00001\"]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[skills]\ndisabled = [\"K1 \"]\n",
                "skills.disabled",
                "not_distinct_skill_ids",
            ),
            (
                "[parser]\npins = { review = \"x\" }\n",
                "parser.pins",
                "not_role_map",
            ),
            (
                "[parser]\npins = { plan = \"x\", build = \"\" }\n",
                "parser.pins",
                "not_role_map",
            ),
            (
                "[parser]\npins = { plan = 1 }\n",
                "parser.pins",
                "not_role_map",
            ),
            ("[parser]\npins = \"plan\"\n", "parser.pins", "wrong_type"),
            (
                "[credits]\napi_daily_cap_usd = 0\n",
                "credits.api_daily_cap_usd",
                "too_small",
            ),
            (
                "[credits]\napi_daily_cap_usd = -2.5\n",
                "credits.api_daily_cap_usd",
                "too_small",
            ),
            (
                "[credits]\napi_use_when = \"never\"\n",
                "credits.api_use_when",
                "not_one_of",
            ),
            ("[parser]\nmodel = \"x\"\n", "parser.model", "unknown_key"),
        ] {
            let (policy, problems) = read(text);
            assert_eq!(codes(&problems), vec![(key(at), code)], "{text}");
            assert_eq!(policy.unwrap(), Policy::default(), "{text}");
        }
        let (_, problems) = read("[parser]\npins = { plan = 1 }\n");
        assert!(matches!(
            problems[0].kind,
            ProblemKind::NotRoleMap { roles } if roles == ROLE_NAMES
        ));
        let (_, problems) = read("[quota]\nsave_order = [\"x\"]\n");
        assert!(matches!(
            problems[0].kind,
            ProblemKind::NotDistinctChoices { allowed } if allowed == VENDORS
        ));
    }

    #[test]
    fn good_values_are_set() {
        let (policy, problems) = read(
            "[memory]\nmode = \"normal\"\n[quota]\nhuman_reserve_pct = 50\n[agy]\nlogin_homes = 8\n\
             [placement]\ntransfer_time_to_gib_per_min = 2\n[commander]\nsoft_guard_mode = \"reject\"\n\
             [alerts]\ncost_usd_thresholds = [1, 2.5]\nwebhook_url_keychain_ref = \"orch-hook\"\n",
        );
        assert_eq!(problems, vec![]);
        let p = policy.unwrap();
        assert_eq!(p.memory.mode, MemoryMode::Normal);
        assert_eq!(p.quota.human_reserve_pct, 50);
        assert_eq!(p.agy.login_homes, 8);
        assert_eq!(p.placement.transfer_time_to_gib_per_min, 2.0);
        assert_eq!(p.commander.soft_guard_mode, SoftGuardMode::Reject);
        assert_eq!(p.alerts.cost_usd_thresholds, vec![1.0, 2.5]);
        assert_eq!(p.alerts.webhook_url_keychain_ref, "orch-hook");
    }

    #[test]
    fn every_problem_comes_back_and_the_key_keeps_its_default() {
        let (policy, problems) = read(
            "[quota]\nhuman_reserve_pct = 51\naimd_enabled = 1\nextra = true\n[agy]\nlogin_homes = 0\n\
             [placement]\ntransfer_time_to_gib_per_min = 0\nmac_large_artifact_wait_max_min = -1\n\
             [merge_queue]\nbackpressure_threshold_min = 0\n[memory]\nmode = \"fast\"\n\
             [alerts]\ncost_usd_thresholds = [2, 2.0]\nwebhook_url_keychain_ref = \"https://x\"\n\
             [ui]\nintent_enabled = \"yes\"\n",
        );
        let p = policy.unwrap();
        assert_eq!(p, Policy::default());
        let mut got = codes(&problems);
        got.sort();
        let mut want = vec![
            (key("quota.human_reserve_pct"), "not_between"),
            (key("quota.aimd_enabled"), "wrong_type"),
            (key("quota.extra"), "unknown_key"),
            (key("agy.login_homes"), "not_between"),
            (key("placement.transfer_time_to_gib_per_min"), "too_small"),
            (
                key("placement.mac_large_artifact_wait_max_min"),
                "too_small",
            ),
            (key("merge_queue.backpressure_threshold_min"), "too_small"),
            (key("memory.mode"), "not_one_of"),
            (key("alerts.cost_usd_thresholds"), "not_rising"),
            (
                key("alerts.webhook_url_keychain_ref"),
                "url_not_keychain_item",
            ),
            (key("ui.intent_enabled"), "wrong_type"),
        ];
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn a_section_that_is_not_a_table_and_an_unknown_section() {
        let (_, problems) = read("quota = 3\nother = 1\n");
        let mut got = codes(&problems);
        got.sort();
        assert_eq!(
            got,
            vec![
                (At::Table("quota".into()), "wrong_type"),
                (key("other"), "unknown_key")
            ]
        );
        assert_eq!(
            problems
                .iter()
                .find(|p| p.at == key("other"))
                .map(|p| &p.kind),
            Some(&ProblemKind::UnknownKey {
                allowed: POLICY_SPEC.iter().map(|s| s.name).collect()
            })
        );
    }

    #[test]
    fn concurrency_keys_are_refused_at_any_depth_and_not_as_unknown() {
        let (_, problems) = read(
            "max_workers = 3\n[quota]\nworkerSlots = 2\nx = [{ parallel = 1 }, 2]\n[ui]\nintent_enabled = { slots = 1 }\n",
        );
        let mut got = codes(&problems);
        got.sort();
        let mut want = vec![
            (key("max_workers"), "concurrency_key"),
            (key("quota.workerSlots"), "concurrency_key"),
            (key("quota.x"), "unknown_key"),
            (key("quota.x[0].parallel"), "concurrency_key"),
            (key("ui.intent_enabled.slots"), "concurrency_key"),
            (key("ui.intent_enabled"), "wrong_type"),
        ];
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn the_worker_limit_is_auto_or_a_number_and_has_one_place() {
        for (text, want) in [
            ("", None),
            ("[memory]\nmax_workers = \"auto\"\n", None),
            ("[memory]\nmax_workers = 1\n", Some(1)),
            ("[memory]\nmax_workers = 64\n", Some(64)),
        ] {
            let (policy, problems) = read(text);
            assert_eq!(codes(&problems), [], "{text}");
            assert_eq!(policy.unwrap().memory.max_workers, want, "{text}");
        }
        for (value, code) in [
            ("0", "not_between"),
            ("-1", "not_between"),
            ("65", "not_between"),
            ("4294967299", "not_between"),
            ("\"3\"", "wrong_type"),
            ("\"AUTO\"", "wrong_type"),
            ("2.0", "wrong_type"),
            ("true", "wrong_type"),
        ] {
            let (policy, problems) = read(&format!("[memory]\nmax_workers = {value}\n"));
            assert_eq!(codes(&problems), [(key("memory.max_workers"), code)]);
            assert_eq!(policy.unwrap().memory.max_workers, None, "{value}");
        }
        // The same name anywhere else, or in another file, still fixes a count.
        for text in [
            "[quota]\nmax_workers = 3\n",
            "[memory]\nMAX_WORKERS = 3\n",
            "[memory.max_workers]\nmax_workers = 3\n",
            "\"memory.max_workers\" = 3\n",
        ] {
            let (_, problems) = read(text);
            assert!(
                problems
                    .iter()
                    .any(|p| p.kind == ProblemKind::ConcurrencyKey),
                "{text}: {problems:?}"
            );
        }
        let mut problems = Vec::new();
        read_toml(HOSTS, "[memory]\nmax_workers = 3\n", &mut problems);
        assert_eq!(
            codes(&problems),
            [(key("memory.max_workers"), "concurrency_key")]
        );
    }

    #[test]
    fn concurrency_key_names() {
        for name in [
            "max_workers",
            "MAX_WORKERS",
            "Slots",
            "workerSlots",
            "maxConcurrent",
            "num-parallel",
            "a1Parallelism",
            "x__workers__",
            "concurrency_limit",
            "abcParallelX",
            "ÉSlots",
        ] {
            assert!(is_concurrency_key(name), "{name}");
        }
        for name in [
            "worker",
            "slot",
            "inconcurrent",
            "parallelx",
            "WORKERSx",
            "max_worker",
            "",
        ] {
            assert!(!is_concurrency_key(name), "{name}");
        }
        // Only a lower-case letter or digit before a capital splits a name.
        assert!(is_concurrency_key("abcWorkers"));
        assert!(!is_concurrency_key("ABCWorkers"));
    }

    #[test]
    fn non_finite_floats_are_refused() {
        // PORT_DEFECTS.md P4b-18: the reference took these (`parse_hosts` below).
        for (text, at) in [
            (
                "[placement]\ntransfer_time_to_gib_per_min = inf\n",
                "placement.transfer_time_to_gib_per_min",
            ),
            (
                "[placement]\ntransfer_time_to_gib_per_min = nan\n",
                "placement.transfer_time_to_gib_per_min",
            ),
            (
                "[alerts]\ncost_usd_thresholds = [1.0, inf]\n",
                "alerts.cost_usd_thresholds[1]",
            ),
            (
                "[alerts]\ncost_usd_thresholds = [nan]\n",
                "alerts.cost_usd_thresholds[0]",
            ),
            (
                "[quota]\nhuman_reserve_pct = -inf\n",
                "quota.human_reserve_pct",
            ),
            // The API cap is a finite amount: no infinity lifts it (§23.3 item 1).
            (
                "[credits]\napi_daily_cap_usd = inf\n",
                "credits.api_daily_cap_usd",
            ),
            (
                "[credits]\napi_daily_cap_usd = nan\n",
                "credits.api_daily_cap_usd",
            ),
        ] {
            let (policy, problems) = read(text);
            assert_eq!(codes(&problems), vec![(key(at), "non_finite")], "{text}");
            assert_eq!(policy.unwrap(), Policy::default(), "{text}");
        }
        // Anywhere in the tree, a key the readers do not know included.
        let (_, problems) = read("x = { y = [-nan] }\n[ui]\nzoom = inf\n");
        let mut got = codes(&problems);
        got.sort();
        let mut want = vec![
            (key("x"), "unknown_key"),
            (key("x.y[0]"), "non_finite"),
            (key("ui.zoom"), "unknown_key"),
            (key("ui.zoom"), "non_finite"),
        ];
        want.sort();
        assert_eq!(got, want);
        // hosts.toml: the reference took NaN behind `<= 0` and `< 0`, and infinities.
        for (text, at) in [
            ("memory_gib_hint = nan", "hosts.m.memory_gib_hint"),
            ("memory_gib_hint = inf", "hosts.m.memory_gib_hint"),
            ("usd_per_hour = nan", "hosts.m.usd_per_hour"),
            ("usd_per_hour = inf", "hosts.m.usd_per_hour"),
            ("memory_gib_hint = -inf", "hosts.m.memory_gib_hint"),
        ] {
            let text = format!("[hosts.m]\nkind = \"ssh_vm\"\nssh_target = \"vm\"\n{text}\n");
            let mut problems = Vec::new();
            let doc = read_toml(HOSTS, &text, &mut problems).expect("TOML");
            let hosts = crate::policy::hosts::parse_hosts(&doc, &mut problems);
            assert_eq!(codes(&problems), vec![(key(at), "non_finite")], "{text}");
            let m = &hosts["m"];
            assert_eq!((m.memory_gib_hint, m.usd_per_hour), (None, None), "{text}");
        }
        // A section that is not a table and not finite is reported once.
        let (_, problems) = read("quota = nan\n");
        assert_eq!(codes(&problems), vec![(key("quota"), "non_finite")]);
        // A table holding one is still read: its other problems are not hidden.
        let (_, problems) =
            read("[ui]\nintent_enabled = { a = nan }\n[quota]\nhuman_reserve_pct = 99\nx = nan\n");
        let mut got = codes(&problems);
        got.sort();
        let mut want = vec![
            (key("ui.intent_enabled.a"), "non_finite"),
            (key("ui.intent_enabled"), "wrong_type"),
            (key("quota.human_reserve_pct"), "not_between"),
            (key("quota.x"), "non_finite"),
            (key("quota.x"), "unknown_key"),
        ];
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn numbers_compare_exactly() {
        let big = Number::Int(i64::MAX);
        assert_eq!(
            big.cmp_exact(Number::Float(2f64.powi(63))),
            Some(Ordering::Less)
        );
        assert_eq!(
            Number::Int(1).cmp_exact(Number::Float(1.0)),
            Some(Ordering::Equal)
        );
        assert_eq!(
            Number::Int(1).cmp_exact(Number::Float(1.5)),
            Some(Ordering::Less)
        );
        assert_eq!(
            Number::Int(-1).cmp_exact(Number::Float(-1.5)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            Number::Float(0.5).cmp_exact(Number::Int(0)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            Number::Int(i64::MIN).cmp_exact(Number::Float(-1e300)),
            Some(Ordering::Greater)
        );
        // A float of a large integer is not the integer next to it.
        assert_eq!(
            Number::Int((1 << 53) + 1).cmp_exact(Number::Float(9_007_199_254_740_992.0)),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn thresholds() {
        let run = |text: &str| {
            let v: Value = toml::from_str::<Table>(&format!("v = {text}")).unwrap()["v"].clone();
            Check::Thresholds.run(&v).map(|k| k.code())
        };
        assert_eq!(run("[]"), None);
        assert_eq!(run("[1, 2.5, 3]"), None);
        assert_eq!(run("[0, 1]"), Some("not_positive_numbers"));
        assert_eq!(run("[true]"), Some("not_positive_numbers"));
        assert_eq!(run("[\"1\"]"), Some("not_positive_numbers"));
        assert_eq!(run("[3, 2]"), Some("not_rising"));
        assert_eq!(run("[1, 1.0]"), Some("not_rising"));
    }

    #[test]
    fn syntax() {
        let (policy, problems) = read("a = \n");
        assert!(policy.is_none());
        assert!(matches!(
            problems.as_slice(),
            [Problem {
                at: At::File,
                kind: ProblemKind::Syntax { message: Some(_) },
                ..
            }]
        ));
        // TOML 1.1 only: a newline in an inline table. `tomllib` refuses it up to Python 3.14.
        let (policy, problems) = read("x = { a = 1,\n b = 2 }\n");
        assert!(policy.is_none());
        assert_eq!(
            problems,
            vec![Problem {
                file: POLICY.into(),
                at: At::File,
                kind: ProblemKind::Syntax { message: None }
            }]
        );
    }

    #[test]
    fn secrets_are_found_on_their_line() {
        let token = format!("gh{}_{}", 'p', "a1".repeat(18));
        let text = format!("# notes\n\n[alerts]\nwebhook_url_keychain_ref = \"{token}\"\n");
        let mut problems = Vec::new();
        secret_scan(POLICY, &text, &mut problems);
        assert_eq!(
            problems,
            vec![Problem {
                file: POLICY.into(),
                at: At::Line(4),
                kind: ProblemKind::Secret {
                    kind: "github_token"
                }
            }]
        );
        let mut problems = Vec::new();
        secret_scan("rubrics/default.md", "nothing here\n", &mut problems);
        assert_eq!(problems, vec![]);
    }
}
