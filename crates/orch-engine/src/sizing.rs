//! Size recomputed from the real diff (DESIGN §8.3, §9.3, §16.7; port of `src/orch/sizing.py`).
//!
//! `size = max(planned size, size of the actual diff)`. The plan only proposes a size; the
//! manager recomputes it from what the candidate really changed: changed files, changed
//! lines, dependency changes, public API changes and sensitive paths (auth, billing,
//! payment, migrations, CI, `.env*`, protected files). A raise is recorded in the verdict
//! and on the dashboard, so every signal comes with a reason.
//!
//! Pure functions, no I/O: the caller passes the numstat of the build change and, when it
//! has them, the old and new texts of changed `pyproject.toml` and `package.json` files.
//! Collecting those texts from a diff (`pyproject_texts` in the reference) belongs to the
//! git shell (S4).
//!
//! Planned differences from the reference (R5): reasons are [`SizeReason`] values with the
//! whole path lists (the reference names three and counts the rest), sensitive labels are
//! [`SensitiveLabel`] keys, and the raise note is a [`RaiseNote`] value.

use std::collections::BTreeMap;

use orch_contract::{CardSize, MessageKey, MessageRef, OneWayFlag, OneWayKind, Scalar, SizeRaise};

use crate::casefold::casefold;
use crate::protected::{self, parse_toml_v1_0, toml_py_eq};

/// A card's size (DESIGN §8.3), smallest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Size {
    Trivial,
    Small,
    Standard,
    Large,
}

impl Size {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trivial => "trivial",
            Self::Small => "small",
            Self::Standard => "standard",
            Self::Large => "large",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Trivial, Self::Small, Self::Standard, Self::Large]
            .into_iter()
            .find(|s| s.as_str() == text)
    }
}

/// Upper bounds (inclusive) per size; beyond `standard_*` the change is large. A size is the
/// larger of the file-count size and the line-count size. The numbers are P1a defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeThresholds {
    pub trivial_files: u64,
    pub trivial_lines: u64,
    pub small_files: u64,
    pub small_lines: u64,
    pub standard_files: u64,
    pub standard_lines: u64,
}

pub const DEFAULT_THRESHOLDS: SizeThresholds = SizeThresholds {
    trivial_files: 1,
    trivial_lines: 10,
    small_files: 3,
    small_lines: 80,
    standard_files: 10,
    standard_lines: 400,
};

/// A dependency change runs third-party code at install time: the security-heavy review.
pub const DEPENDENCY_SIZE: Size = Size::Large;
/// The public API heuristic raises to at least standard.
pub const PUBLIC_API_SIZE: Size = Size::Standard;
/// A binary file cannot be read in the diff; at least standard.
pub const BINARY_SIZE: Size = Size::Standard;
/// Sensitive paths and protected files.
pub const SENSITIVE_SIZE: Size = Size::Large;
/// §16.7: a card that takes advice from a tainted commander is judged at least standard.
pub const UNTRUSTED_INPUTS_SIZE: Size = Size::Standard;
/// A change that is hard to undo is judged at least standard (§25.5 U57).
pub const ONE_WAY_SIZE: Size = Size::Standard;

/// Dependency manifests and lock files, matched by file name anywhere (casefolded). The
/// list is a P1a default; `pyproject.toml` counts only when its dependency tables change.
pub const DEPENDENCY_NAMES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "bun.lock",
    "bun.lockb",
    "go.mod",
    "go.sum",
    "go.work",
    "go.work.sum",
    "Cargo.toml",
    "Cargo.lock",
    "Pipfile",
    "Pipfile.lock",
    "poetry.lock",
    "uv.lock",
    "pdm.lock",
    "pylock.toml",
    "setup.py",
    "Gemfile",
    "Gemfile.lock",
    "composer.json",
    "composer.lock",
];

/// Pip requirement files and lock-like names by pattern.
pub const DEPENDENCY_GLOBS: &[&str] = &[
    "**/requirements*.txt",
    "**/requirements/*.txt",
    "**/constraints*.txt",
    "**/pylock.*.toml",
    "**/*.gemspec",
];

/// Files that usually define a package's public surface. A heuristic only: the manager does
/// not parse code to find exported names.
pub const PUBLIC_API_GLOBS: &[&str] = &[
    "**/__init__.py",
    "**/*.pyi",
    "**/*.d.ts",
    "**/index.ts",
    "**/index.js",
    "**/index.mjs",
    "**/*.proto",
    "**/openapi.*",
    "**/swagger.*",
    "**/*.graphql",
];

/// CI beyond `protected::CI_GLOBS`: the whole `.github` directory is governance.
pub const EXTRA_CI_GLOBS: &[&str] = &[".github/**"];

/// The §8.3 sensitive classes of a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SensitiveClass {
    Auth,
    Billing,
    Migration,
    Ci,
    EnvFile,
}

impl SensitiveClass {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Billing => "billing",
            Self::Migration => "migration",
            Self::Ci => "ci",
            Self::EnvFile => "env_file",
        }
    }
}

const AUTH_EXACT: &[&str] = &[
    "auth", "authn", "authz", "oauth", "oauth2", "sso", "saml", "oidc",
];
const AUTH_PREFIXES: &[&str] = &["authent", "authoriz"];
const BILLING_EXACT: &[&str] = &[
    "billing", "payment", "payments", "invoice", "invoices", "checkout", "stripe",
];
const MIGRATION_EXACT: &[&str] = &["migration", "migrations", "migrate", "alembic"];

/// A path's tokens: split at every character that is not an ASCII letter or digit and at
/// each camelCase boundary (an ASCII lowercase letter or digit, then an uppercase one),
/// lowercased. `src/AuthService.ts` has `auth`; `authors.py` does not.
#[must_use]
pub fn tokens(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev: Option<char> = None;
    for c in path.chars() {
        if c.is_ascii_alphanumeric() {
            let camel = c.is_ascii_uppercase()
                && prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
            if camel && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.push(c.to_ascii_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        prev = Some(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The sensitive class of `path` (auth, billing, migration, CI, env file), else `None`.
/// Protected files are reported separately ([`protected::is_protected`]).
#[must_use]
pub fn sensitive_class(path: &str) -> Option<SensitiveClass> {
    let base = casefold(basename(path));
    if base.starts_with(".env") || base.ends_with(".env") {
        return Some(SensitiveClass::EnvFile);
    }
    if protected::matches_any(path, protected::CI_GLOBS, true)
        || protected::matches_any(path, EXTRA_CI_GLOBS, true)
    {
        return Some(SensitiveClass::Ci);
    }
    for tok in tokens(path) {
        if AUTH_EXACT.contains(&tok.as_str()) || AUTH_PREFIXES.iter().any(|p| tok.starts_with(p)) {
            return Some(SensitiveClass::Auth);
        }
        if BILLING_EXACT.contains(&tok.as_str()) {
            return Some(SensitiveClass::Billing);
        }
        if MIGRATION_EXACT.contains(&tok.as_str()) {
            return Some(SensitiveClass::Migration);
        }
    }
    None
}

/// A dependency manifest or lock file (`pyproject.toml` is decided by its tables).
#[must_use]
pub fn is_dependency_manifest(path: &str) -> bool {
    let base = casefold(basename(path));
    DEPENDENCY_NAMES.iter().any(|n| casefold(n) == base)
        || protected::matches_any(path, DEPENDENCY_GLOBS, true)
}

#[must_use]
pub fn is_public_api_path(path: &str) -> bool {
    protected::matches_any(path, PUBLIC_API_GLOBS, true)
}

// ---------------------------------------------------------------------------
// pyproject.toml

/// One part of the dependency tables, as the reference's dict holds it.
#[derive(Debug)]
enum Part {
    /// `doc.get(key)` or `tool.get(key)`: the value, or `None` when absent.
    Value(Option<toml::Value>),
    /// `{k: table.get(k) for k in keys}` when the table is a table, else `{}` (`None`).
    Sub(Option<Vec<Option<toml::Value>>>),
}

fn opt_eq(a: &Option<toml::Value>, b: &Option<toml::Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => toml_py_eq(x, y),
        _ => false,
    }
}

impl Part {
    fn py_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Value(a), Self::Value(b)) => opt_eq(a, b),
            (Self::Sub(None), Self::Sub(None)) => true,
            (Self::Sub(Some(a)), Self::Sub(Some(b))) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| opt_eq(x, y))
            }
            _ => false,
        }
    }
}

/// The dependency tables of a `pyproject.toml`: PEP 621/735 tables plus the poetry, uv, pdm
/// and hatch dependency keys; other tool tables never count. Empty for an absent file,
/// `None` when it does not parse.
fn dependency_tables(text: Option<&[u8]>) -> Option<Vec<Part>> {
    let Some(bytes) = text else {
        return Some(Vec::new());
    };
    let doc = parse_toml_v1_0(bytes)?;
    let table = |v: Option<&toml::Value>| match v {
        Some(toml::Value::Table(t)) => Some(t.clone()),
        _ => None,
    };
    let project = table(doc.get("project")).unwrap_or_default();
    let tool = table(doc.get("tool")).unwrap_or_default();
    let sub = |t: Option<toml::Table>, keys: &[&str]| {
        Part::Sub(t.map(|t| keys.iter().map(|k| t.get(*k).cloned()).collect()))
    };
    Some(vec![
        sub(Some(project), &["dependencies", "optional-dependencies"]),
        Part::Value(doc.get("dependency-groups").cloned()),
        Part::Value(doc.get("build-system").cloned()),
        sub(
            table(tool.get("poetry")),
            &["dependencies", "dev-dependencies", "group", "source"],
        ),
        Part::Value(tool.get("uv").cloned()),
        sub(table(tool.get("pdm")), &["dev-dependencies", "source"]),
        sub(table(tool.get("hatch")), &["envs"]),
    ])
}

/// True when the dependency tables differ. `None` is an absent file. A text that does not
/// parse counts as a change unless both are identical (the strict side).
#[must_use]
pub fn pyproject_dependency_change(old: Option<&[u8]>, new: Option<&[u8]>) -> bool {
    if old == new {
        return false;
    }
    match (dependency_tables(old), dependency_tables(new)) {
        (Some(a), Some(b)) => !(a.len() == b.len() && a.iter().zip(&b).all(|(x, y)| x.py_eq(y))),
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// Assessment

/// One `git diff --numstat` line: `None` counts for a binary file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumStat {
    pub path: String,
    pub added: Option<u64>,
    pub deleted: Option<u64>,
}

/// Why a path is sensitive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensitiveLabel {
    /// A protected file, with its `protected` reason key.
    Protected(&'static str),
    Class(SensitiveClass),
    /// Its change is hard to undo.
    OneWay(OneWayKind),
}

/// One signal that set or raised the size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SizeReason {
    /// The file count is above trivial.
    Files(u64),
    /// The line count is above trivial.
    Lines(u64),
    Binary(Vec<String>),
    PublicApi(Vec<String>),
    Dependency(Vec<String>),
    Sensitive(Vec<(String, SensitiveLabel)>),
}

/// Size of the actual diff and the signals behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeAssessment {
    pub size: Size,
    /// A sensitive path or protected file changed: the P2 policy runs the per-perspective
    /// review for these whatever the size says.
    pub sensitive: bool,
    pub reasons: Vec<SizeReason>,
    pub files: u64,
    pub lines: u64,
    pub binary_files: Vec<String>,
    pub dependency_paths: Vec<String>,
    pub public_api_paths: Vec<String>,
    /// In the order found.
    pub sensitive_paths: Vec<(String, SensitiveLabel)>,
}

impl SizeAssessment {
    /// With what [`crate::oneway`] found in the same change.
    #[must_use]
    pub fn with_one_way(mut self, flags: &[OneWayFlag]) -> Self {
        if self.size < ONE_WAY_SIZE && !flags.is_empty() {
            self.size = ONE_WAY_SIZE;
            let mut paths: Vec<(String, SensitiveLabel)> = Vec::new();
            for flag in flags {
                for path in &flag.paths {
                    if !paths.iter().any(|(known, _)| known == path) {
                        paths.push((path.clone(), SensitiveLabel::OneWay(flag.kind)));
                    }
                }
            }
            self.reasons.push(SizeReason::Sensitive(paths));
        }
        self
    }
}

fn size_by(count: u64, trivial: u64, small: u64, standard: u64) -> Size {
    if count <= trivial {
        Size::Trivial
    } else if count <= small {
        Size::Small
    } else if count <= standard {
        Size::Standard
    } else {
        Size::Large
    }
}

/// Old and new texts of a changed file (`None`: the side is absent).
pub type Texts = (Option<Vec<u8>>, Option<Vec<u8>>);

/// Size of the diff from its numstat.
///
/// `paths`: changed paths the numstat may not list, merged after the numstat paths.
/// `acceptance_paths`: acceptance globs, protected (§9.3). `texts`: (path, old, new) for
/// changed `pyproject.toml` and `package.json` files; one missing here counts on the strict
/// side (a dependency change, and a protected change for its test tables).
#[must_use]
pub fn actual_size<S: AsRef<str>>(
    numstat: &[NumStat],
    paths: &[S],
    acceptance_paths: &[S],
    texts: &[(String, Texts)],
    thresholds: &SizeThresholds,
) -> SizeAssessment {
    let text_of = |p: &str| texts.iter().rev().find(|(k, _)| k == p).map(|(_, t)| t);
    let mut lines: u64 = 0;
    let mut binary = Vec::new();
    let mut all_paths: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for ns in numstat {
        match (ns.added, ns.deleted) {
            (Some(a), Some(d)) => lines = lines.saturating_add(a).saturating_add(d),
            _ => binary.push(ns.path.clone()),
        }
        if seen.insert(ns.path.clone()) {
            all_paths.push(ns.path.clone());
        }
    }
    for p in paths {
        if seen.insert(p.as_ref().to_owned()) {
            all_paths.push(p.as_ref().to_owned());
        }
    }

    let mut deps = Vec::new();
    let mut api = Vec::new();
    let mut sensitive: Vec<(String, SensitiveLabel)> = Vec::new();
    let set_default = |list: &mut Vec<(String, SensitiveLabel)>, p: &str, label| {
        if !list.iter().any(|(k, _)| k == p) {
            list.push((p.to_owned(), label));
        }
    };
    for p in &all_paths {
        if let Some(reason) = protected::is_protected(p, acceptance_paths) {
            sensitive.push((p.clone(), SensitiveLabel::Protected(reason)));
        } else if let Some(cls) = sensitive_class(p) {
            sensitive.push((p.clone(), SensitiveLabel::Class(cls)));
        }
        if protected::is_pyproject(p) {
            let (dep_change, test_change) = match text_of(p) {
                Some((old, new)) => (
                    pyproject_dependency_change(old.as_deref(), new.as_deref()),
                    protected::pyproject_protected_change(old.as_deref(), new.as_deref()),
                ),
                None => (true, true), // cannot prove otherwise: the strict side
            };
            if dep_change {
                deps.push(p.clone());
            }
            if test_change {
                set_default(
                    &mut sensitive,
                    p,
                    SensitiveLabel::Protected(protected::PYPROJECT),
                );
            }
        } else if is_dependency_manifest(p) {
            deps.push(p.clone());
            // Its jest/babel keys are test config (§9.3); strict when unread.
            if protected::is_package_json(p)
                && text_of(p).is_none_or(|(old, new)| {
                    protected::package_json_protected_change(old.as_deref(), new.as_deref())
                })
            {
                set_default(
                    &mut sensitive,
                    p,
                    SensitiveLabel::Protected(protected::PACKAGE_JSON),
                );
            }
        }
        if is_public_api_path(p) {
            api.push(p.clone());
        }
    }

    let t = thresholds;
    let files = all_paths.len() as u64;
    let by_files = size_by(files, t.trivial_files, t.small_files, t.standard_files);
    let by_lines = size_by(lines, t.trivial_lines, t.small_lines, t.standard_lines);
    let mut size = by_files.max(by_lines);
    let mut reasons = Vec::new();
    if by_files > Size::Trivial {
        reasons.push(SizeReason::Files(files));
    }
    if by_lines > Size::Trivial {
        reasons.push(SizeReason::Lines(lines));
    }
    if !binary.is_empty() {
        size = size.max(BINARY_SIZE);
        reasons.push(SizeReason::Binary(binary.clone()));
    }
    if !api.is_empty() {
        size = size.max(PUBLIC_API_SIZE);
        reasons.push(SizeReason::PublicApi(api.clone()));
    }
    if !deps.is_empty() {
        size = size.max(DEPENDENCY_SIZE);
        reasons.push(SizeReason::Dependency(deps.clone()));
    }
    if !sensitive.is_empty() {
        size = size.max(SENSITIVE_SIZE);
        reasons.push(SizeReason::Sensitive(sensitive.clone()));
    }
    SizeAssessment {
        size,
        sensitive: !sensitive.is_empty(),
        reasons,
        files,
        lines,
        binary_files: binary,
        dependency_paths: deps,
        public_api_paths: api,
        sensitive_paths: sensitive,
    }
}

/// `max(planned, actual)`; at least standard for `untrusted_inputs` cards (§16.7).
#[must_use]
pub fn effective_size(planned: Size, actual: Size, untrusted_inputs: bool) -> Size {
    let size = planned.max(actual);
    if untrusted_inputs {
        size.max(UNTRUSTED_INPUTS_SIZE)
    } else {
        size
    }
}

/// Why a size went up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RaiseWhy {
    Signal(SizeReason),
    /// The card took advice from a tainted commander.
    UntrustedInputs,
}

/// The size went up from the planned one: for the verdict record and the dashboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RaiseNote {
    pub planned: Size,
    pub final_size: Size,
    pub why: Vec<RaiseWhy>,
}

impl RaiseNote {
    /// The note as the card row and the verdict record carry it (§27.3 `SizeRaise`).
    #[must_use]
    pub fn view(&self) -> SizeRaise {
        use SizeReason as R;
        let reason = |why: &RaiseWhy| {
            let (key, count) = match why {
                RaiseWhy::Signal(R::Files(n)) => (MessageKey::SizeFiles, Some(*n)),
                RaiseWhy::Signal(R::Lines(n)) => (MessageKey::SizeLines, Some(*n)),
                RaiseWhy::Signal(R::Binary(p)) => (MessageKey::SizeBinary, Some(p.len() as u64)),
                RaiseWhy::Signal(R::PublicApi(p)) => {
                    (MessageKey::SizePublicApi, Some(p.len() as u64))
                }
                RaiseWhy::Signal(R::Dependency(p)) => {
                    (MessageKey::SizeDependency, Some(p.len() as u64))
                }
                RaiseWhy::Signal(R::Sensitive(p)) => {
                    (MessageKey::SizeSensitive, Some(p.len() as u64))
                }
                RaiseWhy::UntrustedInputs => (MessageKey::SizeUntrustedInputs, None),
            };
            let count = count.map(|n| Scalar::Int(i64::try_from(n).unwrap_or(i64::MAX)));
            MessageRef {
                key,
                args: count.map(|n| ("count".to_owned(), n)).into_iter().collect(),
                text_args: BTreeMap::new(),
            }
        };
        SizeRaise {
            from: self.planned.into(),
            to: self.final_size.into(),
            reasons: self.why.iter().map(reason).collect(),
        }
    }
}

impl From<Size> for CardSize {
    fn from(size: Size) -> Self {
        match size {
            Size::Trivial => Self::Trivial,
            Size::Small => Self::Small,
            Size::Standard => Self::Standard,
            Size::Large => Self::Large,
        }
    }
}

/// The note when the size went up, else `None` (§8.3).
#[must_use]
pub fn raise_note(
    planned: Size,
    actual: &SizeAssessment,
    untrusted_inputs: bool,
) -> Option<RaiseNote> {
    let final_size = effective_size(planned, actual.size, untrusted_inputs);
    if final_size <= planned {
        return None;
    }
    let mut why: Vec<RaiseWhy> = if actual.size > planned {
        actual
            .reasons
            .iter()
            .cloned()
            .map(RaiseWhy::Signal)
            .collect()
    } else {
        Vec::new()
    };
    if untrusted_inputs && UNTRUSTED_INPUTS_SIZE > planned.max(actual.size) {
        why.push(RaiseWhy::UntrustedInputs);
    }
    Some(RaiseNote {
        planned,
        final_size,
        why,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raise_names_each_signal_once_with_its_count() {
        let paths = |n: usize| (0..n).map(|i| format!("src/{i}.py")).collect::<Vec<_>>();
        let assessment = SizeAssessment {
            size: Size::Standard,
            sensitive: false,
            reasons: vec![
                SizeReason::Lines(214),
                SizeReason::Dependency(paths(2)),
                SizeReason::PublicApi(paths(1)),
            ],
            files: 3,
            lines: 214,
            binary_files: Vec::new(),
            dependency_paths: Vec::new(),
            public_api_paths: Vec::new(),
            sensitive_paths: Vec::new(),
        };
        let view = |planned, untrusted| {
            let raise = raise_note(planned, &assessment, untrusted)?.view();
            let reasons: Vec<_> = raise
                .reasons
                .iter()
                .map(|r| (r.key.as_str(), r.args.get("count").cloned()))
                .collect();
            Some((raise.from, raise.to, reasons))
        };
        let signals = vec![
            ("size.lines", Some(Scalar::Int(214))),
            ("size.dependency", Some(Scalar::Int(2))),
            ("size.public_api", Some(Scalar::Int(1))),
        ];
        assert_eq!(
            view(Size::Trivial, false),
            Some((CardSize::Trivial, CardSize::Standard, signals.clone()))
        );
        assert_eq!(view(Size::Standard, true), None);
        let small = SizeAssessment {
            size: Size::Trivial,
            reasons: Vec::new(),
            ..assessment.clone()
        };
        let raise = raise_note(Size::Small, &small, true).unwrap().view();
        assert_eq!(raise.to, CardSize::Standard);
        assert_eq!(raise.reasons.len(), 1);
        assert_eq!(raise.reasons[0].key, MessageKey::SizeUntrustedInputs);
        assert!(raise.reasons[0].args.is_empty());
    }

    #[test]
    fn tokens_split_like_the_reference() {
        assert_eq!(
            tokens("src/AuthService.ts"),
            ["src", "auth", "service", "ts"]
        );
        assert_eq!(
            tokens("billing_api/x2Y.py"),
            ["billing", "api", "x2", "y", "py"]
        );
        assert_eq!(tokens("ABCdef/é_x"), ["abcdef", "x"]);
        assert_eq!(sensitive_class("authors.py"), None);
        assert_eq!(
            sensitive_class("a/.env.local"),
            Some(SensitiveClass::EnvFile)
        );
    }

    #[test]
    fn the_last_text_of_a_path_wins() {
        let ns = [NumStat {
            path: "pyproject.toml".into(),
            added: Some(1),
            deleted: Some(0),
        }];
        let same = b"[project]\nname = \"x\"\n".to_vec();
        let texts = vec![
            (
                "pyproject.toml".to_string(),
                (None, Some(b"x = 1\n".to_vec())),
            ),
            (
                "pyproject.toml".to_string(),
                (Some(same.clone()), Some(same)),
            ),
        ];
        let none: [&str; 0] = [];
        let got = actual_size(&ns, &none, &none, &texts, &DEFAULT_THRESHOLDS);
        assert!(got.dependency_paths.is_empty());
        assert!(!got.sensitive);
    }

    #[test]
    fn sizes_order_and_raise() {
        assert!(Size::Trivial < Size::Large);
        assert_eq!(Size::parse("small"), Some(Size::Small));
        assert_eq!(
            effective_size(Size::Trivial, Size::Small, true),
            Size::Standard
        );
    }
}
