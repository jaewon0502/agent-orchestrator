//! Protected repository files (DESIGN §9.3, §7.2 last bullet, §8.1 item 1) and path globs
//! (port of the v4 reference `orch/protected.py`; parity in `tests/protected_parity.rs`).
//!
//! 1. A small glob dialect for repo-relative POSIX paths, used by `owns_paths`,
//!    `acceptance.paths` and the protected list:
//!
//!    - `**` as a whole segment matches zero or more segments (`src/**` matches `src`,
//!      `src/a.py` and `src/a/b.py`);
//!    - `*` matches any run of characters inside one segment, `?` exactly one; `**`
//!      inside a segment (`a**b`) is the same as `*`;
//!    - every other character is literal (no `[...]` classes, no `{a,b}`);
//!    - a trailing `/` means `/**` (`src/` is `src/**`).
//!
//!    [`glob_match`] and [`globs_may_overlap`] are exact for this dialect, so the overlap
//!    test never says "no" when two cards could write the same file. [`glob_covers`] is
//!    sound but incomplete: `false` may be a missed case, so callers use it only where
//!    `false` is the stricter answer. [`glob_takes_in`] misses fewer cases.
//!
//! 2. The protected list. [`is_protected`] answers with a reason key. Protection matching
//!    is case-insensitive (Python's `casefold`, see [`crate::casefold`]): the default macOS
//!    file system is, so `Claude.md` would be read as `CLAUDE.md`.
//!
//! Differences by design: the reference's Korean texts for the reasons and for a new
//! standard-library module (`REASON_KO`, `NEW_STDLIB_MODULE_KO`) are not here; the person
//! sees them through message keys (PORTING.md R5). Comparing the protected tables of two
//! `pyproject.toml` or `package.json` versions follows Python's equality (an integer equals
//! the same float, `true` equals 1), with one strict difference: two TOML date-times are
//! equal only when they have the same form (offset, local date-time, date or time) and the
//! same value to the microsecond, where Python also equals two offset date-times that name
//! the same instant. A `package.json` is read with `pyjson::loads_plain`, so its
//! integers keep every digit (`2**64` and `2**64 + 1` differ, as in Python) and `NaN` equals
//! `NaN` as the reference's shared decoder constant does. A parse the reference accepts and
//! this one refuses (or the other way) counts as a change, the strict side: here a lone
//! surrogate escape or nesting deeper than `pyjson` allows. The test-config and agent-config
//! lists also hold globs the reference lacks (cargo's config, linter configs,
//! `AGENTS.override.md`), marked where they stand.

use std::collections::{BTreeMap, BTreeSet};

use crate::casefold::casefold;
use crate::pyjson::{self, Json};
use crate::pystr::{py_lines, py_space};

// ---------------------------------------------------------------------------
// Globs

fn segments(glob: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    let mut parts: Vec<&str> = glob.split('/').collect();
    if glob.ends_with('/') {
        // "src/" is "src/**": the split ends in "", which becomes "**".
        if let Some(last) = parts.last_mut() {
            *last = "**";
        }
    }
    for seg in parts {
        if seg == "**" && out.last() == Some(&"**") {
            continue; // a/**/**/b is a/**/b
        }
        out.push(seg);
    }
    out
}

fn has_wild(seg: &str) -> bool {
    seg.contains('*') || seg.contains('?')
}

/// `*` any run of characters, `?` exactly one, everything else literal (one segment).
fn wild_match(name: &[char], pat: &[char]) -> bool {
    let (n, m) = (name.len(), pat.len());
    // dp[j]: pat[..j] matches name[..i].
    let mut dp = vec![false; m + 1];
    dp[0] = true;
    for j in 1..=m {
        dp[j] = dp[j - 1] && pat[j - 1] == '*';
    }
    for i in 1..=n {
        let mut prev_diag = dp[0];
        dp[0] = false;
        for j in 1..=m {
            let up = dp[j];
            dp[j] = match pat[j - 1] {
                '*' => dp[j - 1] || up,
                '?' => prev_diag,
                c => prev_diag && c == name[i - 1],
            };
            prev_diag = up;
        }
    }
    dp[m]
}

fn seg_match(name: &str, seg: &str) -> bool {
    if !has_wild(seg) {
        return name == seg;
    }
    let name: Vec<char> = name.chars().collect();
    let pat: Vec<char> = seg.chars().collect();
    wild_match(&name, &pat)
}

/// A memo over two positions for the recursive walks below.
struct Memo {
    width: usize,
    cells: Vec<Option<bool>>,
}

impl Memo {
    fn new(a: usize, b: usize) -> Self {
        Self {
            width: b + 1,
            cells: vec![None; (a + 1) * (b + 1)],
        }
    }

    fn get(&self, i: usize, j: usize) -> Option<bool> {
        self.cells[i * self.width + j]
    }

    fn set(&mut self, i: usize, j: usize, v: bool) -> bool {
        self.cells[i * self.width + j] = Some(v);
        v
    }
}

fn folded<'a>(text: &'a str, fold: bool) -> std::borrow::Cow<'a, str> {
    if fold {
        std::borrow::Cow::Owned(casefold(text))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// `path` (repo-relative POSIX) matches `glob` (the dialect above).
#[must_use]
pub fn glob_match(path: &str, glob: &str, casefold: bool) -> bool {
    let (path, glob) = (folded(path, casefold), folded(glob, casefold));
    let p: Vec<&str> = path.split('/').collect();
    let g = segments(&glob);
    fn m(p: &[&str], g: &[&str], i: usize, j: usize, memo: &mut Memo) -> bool {
        if let Some(v) = memo.get(i, j) {
            return v;
        }
        let res = if j == g.len() {
            i == p.len()
        } else if g[j] == "**" {
            m(p, g, i, j + 1, memo) || (i < p.len() && m(p, g, i + 1, j, memo))
        } else {
            i < p.len() && seg_match(p[i], g[j]) && m(p, g, i + 1, j + 1, memo)
        };
        memo.set(i, j, res)
    }
    let mut memo = Memo::new(p.len(), g.len());
    m(&p, &g, 0, 0, &mut memo)
}

/// `path` matches one of `globs`.
#[must_use]
pub fn matches_any<S: AsRef<str>>(path: &str, globs: &[S], casefold: bool) -> bool {
    globs.iter().any(|g| glob_match(path, g.as_ref(), casefold))
}

/// Exact: some non-empty segment name is matched by both segment patterns.
fn seg_overlap(a: &str, b: &str) -> bool {
    if !has_wild(a) {
        return seg_match(a, b);
    }
    if !has_wild(b) {
        return seg_match(b, a);
    }
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    fn m(a: &[char], b: &[char], i: usize, j: usize, memo: &mut Memo) -> bool {
        if let Some(v) = memo.get(i, j) {
            return v;
        }
        let res = if i == a.len() && j == b.len() {
            true
        } else if i < a.len() && a[i] == '*' {
            m(a, b, i + 1, j, memo) || (j < b.len() && m(a, b, i, j + 1, memo))
        } else if j < b.len() && b[j] == '*' {
            m(a, b, i, j + 1, memo) || (i < a.len() && m(a, b, i + 1, j, memo))
        } else if i < a.len() && j < b.len() {
            (a[i] == '?' || b[j] == '?' || a[i] == b[j]) && m(a, b, i + 1, j + 1, memo)
        } else {
            false
        };
        memo.set(i, j, res)
    }
    let mut memo = Memo::new(a.len(), b.len());
    m(&a, &b, 0, 0, &mut memo)
}

/// Some path could match both globs (§3.2 item 2). Exact for the dialect, so never a
/// false "no". The reference folds case by default (on a case-insensitive disk `src/A.py`
/// and `src/a.py` are one file).
#[must_use]
pub fn globs_may_overlap(a: &str, b: &str, casefold: bool) -> bool {
    let (a, b) = (folded(a, casefold), folded(b, casefold));
    let ga = segments(&a);
    let gb = segments(&b);
    fn m(ga: &[&str], gb: &[&str], i: usize, j: usize, memo: &mut Memo) -> bool {
        if let Some(v) = memo.get(i, j) {
            return v;
        }
        let res = if i == ga.len() && j == gb.len() {
            true
        } else if i < ga.len() && ga[i] == "**" {
            m(ga, gb, i + 1, j, memo) || (j < gb.len() && m(ga, gb, i, j + 1, memo))
        } else if j < gb.len() && gb[j] == "**" {
            m(ga, gb, i, j + 1, memo) || (i < ga.len() && m(ga, gb, i + 1, j, memo))
        } else if i < ga.len() && j < gb.len() {
            seg_overlap(ga[i], gb[j]) && m(ga, gb, i + 1, j + 1, memo)
        } else {
            false
        };
        memo.set(i, j, res)
    }
    let mut memo = Memo::new(ga.len(), gb.len());
    m(&ga, &gb, 0, 0, &mut memo)
}

/// Every path matching `inner` also matches `outer`. Sound, not complete: `false` can
/// mean "not proven", which callers treat as "not covered".
#[must_use]
pub fn glob_covers(outer: &str, inner: &str, casefold: bool) -> bool {
    covers(outer, inner, casefold, |o, n| {
        o == n
            || (!o.is_empty() && o.trim_matches('*').is_empty())
            || (!has_wild(n) && seg_match(n, o))
    })
}

/// As [`glob_covers`], but it also compares two segments with wildcards: `src/*.py` takes in
/// `src/old*.py`. Intake answers as the reference does, which leaves that not proven.
#[must_use]
pub fn glob_takes_in(outer: &str, inner: &str, casefold: bool) -> bool {
    covers(outer, inner, casefold, seg_takes_in)
}

/// Sound: every name that matches `inner` matches `outer`. A wildcard of `inner` is matched as
/// a character that only a wildcard of `outer` as wide as it matches.
fn seg_takes_in(outer: &str, inner: &str) -> bool {
    let a: Vec<char> = outer.chars().collect();
    let b: Vec<char> = inner.chars().collect();
    fn m(a: &[char], b: &[char], i: usize, j: usize, memo: &mut Memo) -> bool {
        if let Some(v) = memo.get(i, j) {
            return v;
        }
        let res = if i == a.len() {
            j == b.len()
        } else if a[i] == '*' {
            m(a, b, i + 1, j, memo) || (j < b.len() && m(a, b, i, j + 1, memo))
        } else {
            j < b.len()
                && (a[i] == b[j] || (a[i] == '?' && b[j] != '*'))
                && m(a, b, i + 1, j + 1, memo)
        };
        memo.set(i, j, res)
    }
    let mut memo = Memo::new(a.len(), b.len());
    m(&a, &b, 0, 0, &mut memo)
}

/// Whether the first segment covers the second.
type SegCovers = fn(&str, &str) -> bool;

fn covers(outer: &str, inner: &str, casefold: bool, seg_ok: SegCovers) -> bool {
    let (outer, inner) = (folded(outer, casefold), folded(inner, casefold));
    let go = segments(&outer);
    let gi = segments(&inner);
    fn c(go: &[&str], gi: &[&str], seg_ok: SegCovers, i: usize, j: usize, memo: &mut Memo) -> bool {
        if let Some(v) = memo.get(i, j) {
            return v;
        }
        let res = if j == gi.len() {
            go[i..].iter().all(|s| *s == "**")
        } else if i == go.len() {
            false
        } else if go[i] == "**" {
            c(go, gi, seg_ok, i + 1, j, memo) || c(go, gi, seg_ok, i, j + 1, memo)
        } else if gi[j] == "**" {
            false
        } else {
            seg_ok(go[i], gi[j]) && c(go, gi, seg_ok, i + 1, j + 1, memo)
        };
        memo.set(i, j, res)
    }
    let mut memo = Memo::new(go.len(), gi.len());
    c(&go, &gi, seg_ok, 0, 0, &mut memo)
}

/// Leading segments of `glob` without wildcards, joined (`tests/acc/**` gives `tests/acc`).
#[must_use]
pub fn literal_prefix(glob: &str) -> String {
    segments(glob)
        .into_iter()
        .take_while(|s| *s != "**" && !has_wild(s))
        .collect::<Vec<_>>()
        .join("/")
}

/// The glob names one path.
#[must_use]
pub fn is_literal(glob: &str) -> bool {
    !segments(glob).iter().any(|s| *s == "**" || has_wild(s))
}

// ---------------------------------------------------------------------------
// Protected list (§9.3)

pub const ACCEPTANCE: &str = "acceptance";
pub const TEST_CONFIG: &str = "test_config";
pub const SNAPSHOT: &str = "snapshot";
pub const CONTRACT: &str = "contract_schema";
pub const DECISIONS: &str = "decision_records";
pub const CI: &str = "ci_config";
pub const GIT_META: &str = "git_meta";
pub const AGENT_CONFIG: &str = "agent_config";
pub const RUNNER: &str = "runner_image";
pub const CONTROL: &str = "orchestrator_control";
pub const PYPROJECT: &str = "pyproject_test_tables";
pub const PACKAGE_JSON: &str = "package_json_test_keys";

/// Every reason key, in the reference's order.
pub const REASONS: &[&str] = &[
    ACCEPTANCE,
    TEST_CONFIG,
    SNAPSHOT,
    CONTRACT,
    DECISIONS,
    CI,
    GIT_META,
    AGENT_CONFIG,
    RUNNER,
    CONTROL,
    PYPROJECT,
    PACKAGE_JSON,
];

/// Orchestrator control files (§9.3): any diff touching them fails, plan cards included. Matched by file name anywhere.
pub const CONTROL_GLOBS: &[&str] = &[
    "**/policy.toml",
    "**/routes.toml",
    "**/hosts.toml",
    "**/aliases.toml",
    "**/commander.toml",
    "**/commander_prompt.md",
];

/// Test configuration (§9.3). Names match anywhere: the runners pick the nearest config.
pub const TEST_CONFIG_GLOBS: &[&str] = &[
    "**/conftest.py",
    "**/sitecustomize.py",
    "**/usercustomize.py",
    "**/*.pth",
    "**/pytest.ini",
    "**/pytest.toml",
    "**/.pytest.toml",
    "**/.pytest.ini",
    "**/setup.cfg",
    "**/tox.ini",
    "**/.coveragerc",
    "**/jest.config.*",
    "**/vitest.config.*",
    "**/vitest.workspace.*",
    "**/.config/nextest.toml",
    "**/vite.config.*",
    "**/babel.config.*",
    "**/.babelrc",
    "**/.babelrc.*",
    // Not in the reference. Cargo's own config, read from every directory up from the
    // package, can run each test binary through a runner or change its flags.
    "**/.cargo/config.toml",
    "**/.cargo/config",
    // Not in the reference. Linter and type-checker configs decide which findings fail a
    // check, so as with test config only a plan card may loosen them. Formatter configs and
    // `tsconfig.json` (mostly build settings) stay out, and so do package manifests: they
    // are dependency files (`sizing`), and pyproject.toml and package.json are protected
    // only in their test tables.
    "**/ruff.toml",
    "**/.ruff.toml",
    "**/.flake8",
    "**/.pylintrc",
    "**/pylintrc",
    "**/mypy.ini",
    "**/.mypy.ini",
    "**/pyrightconfig.json",
    "**/.importlinter",
    "**/eslint.config.*",
    "**/.eslintrc",
    "**/.eslintrc.*",
    "**/.eslintignore",
    "**/biome.json",
    "**/biome.jsonc",
    "**/clippy.toml",
    "**/.clippy.toml",
    "**/.golangci.yml",
    "**/.golangci.yaml",
    "**/.golangci.toml",
    "**/.golangci.json",
    "**/staticcheck.conf",
];

/// Snapshots and recorded fixtures (§9.3).
pub const SNAPSHOT_GLOBS: &[&str] = &[
    "**/__snapshots__/**",
    "**/*.snap",
    "**/fixtures/recorded/**",
    "**/cassettes/**",
    "**/*.golden",
];

/// Contract schemas.
pub const CONTRACT_GLOBS: &[&str] = &["docs/contracts/**"];

/// Decision records (§10, DR-13): only plan cards write them.
pub const DECISION_GLOBS: &[&str] = &["docs/decisions/**"];

/// CI config and commit-hook managers (§9.3).
pub const CI_GLOBS: &[&str] = &[
    ".github/workflows/**",
    ".github/actions/**",
    ".gitlab-ci.yml",
    ".circleci/**",
    "azure-pipelines.yml",
    ".buildkite/**",
    "Jenkinsfile",
    ".travis.yml",
    "bitbucket-pipelines.yml",
    ".pre-commit-config.yaml",
    ".husky/**",
    "lefthook.yml",
    ".githooks/**",
];

/// `.gitattributes` and `.gitmodules` (§9.3).
pub const GIT_META_GLOBS: &[&str] = &["**/.gitattributes", ".gitmodules"];

/// Agent config files (§7.2 last bullet): the next worker reads or runs them.
pub const AGENT_CONFIG_GLOBS: &[&str] = &[
    "**/CLAUDE.md",
    "**/CLAUDE.local.md",
    "**/AGENTS.md",
    "**/GEMINI.md",
    "**/.claude/**",
    "**/.mcp.json",
    "**/.codex/**",
    "**/opencode.json",
    "**/opencode.jsonc",
    "**/.opencode/**",
    "**/.gemini/**",
    "**/.agents/**",
    "**/.agent/**",
    "_agents/**",
    "_agent/**",
    "**/.envrc",
    ".devcontainer/**",
    ".devcontainer.json",
    ".vscode/tasks.json",
    // Not in the reference: Codex reads it ahead of AGENTS.md.
    "**/AGENTS.override.md",
];

/// The runner image directory (§7.2).
pub const RUNNER_GLOBS: &[&str] = &[".orch/**"];

/// Files Python imports or runs before any test (§8.1 item 1).
const HIJACK_NAMES: &[&str] = &["conftest.py", "sitecustomize.py", "usercustomize.py"];

/// Bytecode, `.pth` and native modules (§8.1 item 1).
const HIJACK_SUFFIXES: &[&str] = &[".pth", ".pyc", ".pyo", ".pyd", ".so", ".node"];

/// Package metadata directories: pytest imports their `pytest11` entry points.
const HIJACK_DIR_SUFFIXES: &[&str] = &[".dist-info", ".egg-info"];

/// Non-standard packages pytest 9.2 imports at startup in the R2 image.
const RUNNER_MODULES: &[&str] = &[
    "_pytest",
    "iniconfig",
    "packaging",
    "pluggy",
    "py",
    "pygments",
    "pytest",
];

/// Standard modules the R2 runner imports while the tree root is on `sys.path` (measured).
const ROOT_STDLIB_SHADOWS: &[&str] = &[
    "__future__",
    "_bz2",
    "_compression",
    "_decimal",
    "_hashlib",
    "_json",
    "_lzma",
    "_missing_stdlib_info",
    "_uuid",
    "_weakrefset",
    "_winapi",
    "_wmi",
    "argparse",
    "ast",
    "base64",
    "bdb",
    "bisect",
    "bz2",
    "calendar",
    "cmd",
    "code",
    "codeop",
    "collections",
    "contextlib",
    "copy",
    "copyreg",
    "csv",
    "dataclasses",
    "datetime",
    "decimal",
    "difflib",
    "dis",
    "doctest",
    "email",
    "enum",
    "fnmatch",
    "functools",
    "getpass",
    "gettext",
    "glob",
    "hashlib",
    "heapq",
    "html",
    "importlib",
    "inspect",
    "ipaddress",
    "json",
    "keyword",
    "linecache",
    "locale",
    "logging",
    "lzma",
    "msvcrt",
    "nt",
    "numbers",
    "opcode",
    "operator",
    "pathlib",
    "pdb",
    "platform",
    "pprint",
    "quopri",
    "random",
    "re",
    "readline",
    "reprlib",
    "selectors",
    "shlex",
    "shutil",
    "signal",
    "socket",
    "string",
    "struct",
    "subprocess",
    "tempfile",
    "termios",
    "textwrap",
    "threading",
    "token",
    "tokenize",
    "tomllib",
    "traceback",
    "types",
    "typing",
    "unittest",
    "urllib",
    "uuid",
    "warnings",
    "weakref",
    "xml",
    "zipfile",
];

/// Standard modules the R2 runner imports while `src/` is on `sys.path` (measured).
const SRC_STDLIB_SHADOWS: &[&str] = &[
    "cmd", "code", "codeop", "doctest", "getpass", "pdb", "readline", "termios",
];

/// The standard library modules of the R2 image's Python 3.12.
pub const STDLIB_312: &[&str] = &[
    "__future__",
    "_abc",
    "_aix_support",
    "_ast",
    "_asyncio",
    "_bisect",
    "_blake2",
    "_bz2",
    "_codecs",
    "_codecs_cn",
    "_codecs_hk",
    "_codecs_iso2022",
    "_codecs_jp",
    "_codecs_kr",
    "_codecs_tw",
    "_collections",
    "_collections_abc",
    "_compat_pickle",
    "_compression",
    "_contextvars",
    "_crypt",
    "_csv",
    "_ctypes",
    "_curses",
    "_curses_panel",
    "_datetime",
    "_dbm",
    "_decimal",
    "_elementtree",
    "_frozen_importlib",
    "_frozen_importlib_external",
    "_functools",
    "_gdbm",
    "_hashlib",
    "_heapq",
    "_imp",
    "_io",
    "_json",
    "_locale",
    "_lsprof",
    "_lzma",
    "_markupbase",
    "_md5",
    "_msi",
    "_multibytecodec",
    "_multiprocessing",
    "_opcode",
    "_operator",
    "_osx_support",
    "_overlapped",
    "_pickle",
    "_posixshmem",
    "_posixsubprocess",
    "_py_abc",
    "_pydatetime",
    "_pydecimal",
    "_pyio",
    "_pylong",
    "_queue",
    "_random",
    "_scproxy",
    "_sha1",
    "_sha2",
    "_sha3",
    "_signal",
    "_sitebuiltins",
    "_socket",
    "_sqlite3",
    "_sre",
    "_ssl",
    "_stat",
    "_statistics",
    "_string",
    "_strptime",
    "_struct",
    "_symtable",
    "_thread",
    "_threading_local",
    "_tkinter",
    "_tokenize",
    "_tracemalloc",
    "_typing",
    "_uuid",
    "_warnings",
    "_weakref",
    "_weakrefset",
    "_winapi",
    "_wmi",
    "_zoneinfo",
    "abc",
    "aifc",
    "antigravity",
    "argparse",
    "array",
    "ast",
    "asyncio",
    "atexit",
    "audioop",
    "base64",
    "bdb",
    "binascii",
    "bisect",
    "builtins",
    "bz2",
    "cProfile",
    "calendar",
    "cgi",
    "cgitb",
    "chunk",
    "cmath",
    "cmd",
    "code",
    "codecs",
    "codeop",
    "collections",
    "colorsys",
    "compileall",
    "concurrent",
    "configparser",
    "contextlib",
    "contextvars",
    "copy",
    "copyreg",
    "crypt",
    "csv",
    "ctypes",
    "curses",
    "dataclasses",
    "datetime",
    "dbm",
    "decimal",
    "difflib",
    "dis",
    "doctest",
    "email",
    "encodings",
    "ensurepip",
    "enum",
    "errno",
    "faulthandler",
    "fcntl",
    "filecmp",
    "fileinput",
    "fnmatch",
    "fractions",
    "ftplib",
    "functools",
    "gc",
    "genericpath",
    "getopt",
    "getpass",
    "gettext",
    "glob",
    "graphlib",
    "grp",
    "gzip",
    "hashlib",
    "heapq",
    "hmac",
    "html",
    "http",
    "idlelib",
    "imaplib",
    "imghdr",
    "importlib",
    "inspect",
    "io",
    "ipaddress",
    "itertools",
    "json",
    "keyword",
    "lib2to3",
    "linecache",
    "locale",
    "logging",
    "lzma",
    "mailbox",
    "mailcap",
    "marshal",
    "math",
    "mimetypes",
    "mmap",
    "modulefinder",
    "msilib",
    "msvcrt",
    "multiprocessing",
    "netrc",
    "nis",
    "nntplib",
    "nt",
    "ntpath",
    "nturl2path",
    "numbers",
    "opcode",
    "operator",
    "optparse",
    "os",
    "ossaudiodev",
    "pathlib",
    "pdb",
    "pickle",
    "pickletools",
    "pipes",
    "pkgutil",
    "platform",
    "plistlib",
    "poplib",
    "posix",
    "posixpath",
    "pprint",
    "profile",
    "pstats",
    "pty",
    "pwd",
    "py_compile",
    "pyclbr",
    "pydoc",
    "pydoc_data",
    "pyexpat",
    "queue",
    "quopri",
    "random",
    "re",
    "readline",
    "reprlib",
    "resource",
    "rlcompleter",
    "runpy",
    "sched",
    "secrets",
    "select",
    "selectors",
    "shelve",
    "shlex",
    "shutil",
    "signal",
    "site",
    "smtplib",
    "sndhdr",
    "socket",
    "socketserver",
    "spwd",
    "sqlite3",
    "sre_compile",
    "sre_constants",
    "sre_parse",
    "ssl",
    "stat",
    "statistics",
    "string",
    "stringprep",
    "struct",
    "subprocess",
    "sunau",
    "symtable",
    "sys",
    "sysconfig",
    "syslog",
    "tabnanny",
    "tarfile",
    "telnetlib",
    "tempfile",
    "termios",
    "textwrap",
    "this",
    "threading",
    "time",
    "timeit",
    "tkinter",
    "token",
    "tokenize",
    "tomllib",
    "trace",
    "traceback",
    "tracemalloc",
    "tty",
    "turtle",
    "turtledemo",
    "types",
    "typing",
    "unicodedata",
    "unittest",
    "urllib",
    "uu",
    "uuid",
    "venv",
    "warnings",
    "wave",
    "weakref",
    "webbrowser",
    "winreg",
    "winsound",
    "wsgiref",
    "xdrlib",
    "xml",
    "xmlrpc",
    "zipapp",
    "zipfile",
    "zipimport",
    "zlib",
    "zoneinfo",
];

/// package.json keys the JS runners read as test config (§9.3).
pub const PACKAGE_JSON_TEST_KEYS: &[&str] = &["jest", "babel"];

/// The probe that measures the shadow names on an R2 image (DN-32): run once per image id.
pub const SHADOW_PROBE_SCRIPT: &str = r#"set -u
out=$1
: > "$out" || exit 3
export PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 PYTHONDONTWRITEBYTECODE=1
names=$(python3 -c 'import sys; b = set(sys.builtin_module_names)
print(" ".join(sorted(n for n in sys.stdlib_module_names if n.isidentifier() and n not in b)))') || exit 3
w=$(mktemp -d /tmp/orch-shadow.XXXXXX) || exit 3
for cfg in ini pyproject pytesttoml; do
for layout in root src; do
  for n in $names; do
    r=$w/$cfg-$layout-$n
    mkdir -p "$r/tests"
    if [ $layout = root ]; then mod=$r/$n.py; pp=.; else mkdir -p "$r/src"; mod=$r/src/$n.py; pp=src; fi
    case $cfg in
      ini) printf '[pytest]\npythonpath = %s\n' $pp > "$r/pytest.ini" ;;
      pyproject) printf '[project]\nname = "x"\n\n[tool.pytest.ini_options]\npythonpath = ["%s"]\n' $pp \
        > "$r/pyproject.toml" ;;
      pytesttoml) printf '[pytest]\npythonpath = ["%s"]\n' $pp > "$r/pytest.toml" ;;
    esac
    printf 'import os\nopen(os.environ["MARK"], "a").write("x")\n' > "$mod"
    printf 'def test_ok():\n    assert 1\n\n\ndef test_fail():\n    assert {"a": 1} == {"a": 2}\n' \
      > "$r/tests/test_x.py"
    (cd "$r" && MARK="$r.mark" timeout 60 python3 -m pytest -q -o junit_family=xunit1 -p no:cacheprovider \
      --junitxml="$r.xml" >/dev/null 2>&1 </dev/null)
    [ -f "$r.mark" ] && echo "IMPORTED $cfg $layout $n" >> "$out"
    rm -rf "$r" "$r.mark" "$r.xml"
  done
done
done
echo DONE >> "$out"
"#;

/// (glob lists, reason) in priority order; the first match is the reason reported.
const PROTECTED_GROUPS: &[(&[&str], &str)] = &[
    (CONTROL_GLOBS, CONTROL),
    (AGENT_CONFIG_GLOBS, AGENT_CONFIG),
    (TEST_CONFIG_GLOBS, TEST_CONFIG),
    (SNAPSHOT_GLOBS, SNAPSHOT),
    (CONTRACT_GLOBS, CONTRACT),
    (DECISION_GLOBS, DECISIONS),
    (CI_GLOBS, CI),
    (GIT_META_GLOBS, GIT_META),
    (RUNNER_GLOBS, RUNNER),
];

/// The protected list as (glob, reason), in priority order (`PROTECTED`).
pub fn protected() -> impl Iterator<Item = (&'static str, &'static str)> {
    PROTECTED_GROUPS
        .iter()
        .flat_map(|(globs, reason)| globs.iter().map(move |g| (*g, *reason)))
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A control file (matched case-insensitively).
#[must_use]
pub fn is_control_file(path: &str) -> bool {
    matches_any(path, CONTROL_GLOBS, true)
}

/// (under `src/`, module) a root or `src/` path defines: `json.py` and `json/__init__.py`
/// give `json`.
fn top_level_module<'a>(parts: &[&'a str]) -> Option<(bool, &'a str)> {
    let src = parts.len() > 1 && parts[0] == "src";
    let parts = if src { &parts[1..] } else { parts };
    if parts.len() == 1
        && let Some(stem) = parts[0].strip_suffix(".py")
    {
        return Some((src, stem));
    }
    if parts.len() == 2 && parts[1] == "__init__.py" {
        return Some((src, parts[0]));
    }
    None
}

/// The prefix of a measured shadow name under `src/`.
pub const SRC_SHADOW_PREFIX: &str = "src/";

/// The built-in shadow names, `name` and `src/name`, sorted (`BUILTIN_SHADOW_NAMES`).
#[must_use]
pub fn builtin_shadow_names() -> Vec<String> {
    let mut out: BTreeSet<String> = RUNNER_MODULES
        .iter()
        .chain(ROOT_STDLIB_SHADOWS)
        .map(|n| (*n).to_string())
        .collect();
    out.extend(
        RUNNER_MODULES
            .iter()
            .chain(SRC_STDLIB_SHADOWS)
            .map(|n| format!("{SRC_SHADOW_PREFIX}{n}")),
    );
    out.into_iter().collect()
}

/// (root, src) shadow names: the built-in lists plus measured `names` (DN-32), folded.
fn shadow_sets<S: AsRef<str>>(names: Option<&[S]>) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut root: BTreeSet<String> = RUNNER_MODULES
        .iter()
        .chain(ROOT_STDLIB_SHADOWS)
        .map(|n| (*n).to_string())
        .collect();
    let mut src: BTreeSet<String> = RUNNER_MODULES
        .iter()
        .chain(SRC_STDLIB_SHADOWS)
        .map(|n| (*n).to_string())
        .collect();
    for n in names.unwrap_or(&[]) {
        let n = n.as_ref();
        if !n.contains('/') {
            root.insert(casefold(n));
        }
        if n.starts_with(SRC_SHADOW_PREFIX) {
            // The prefix is ASCII, so folding keeps it as the first four characters.
            src.insert(casefold(n)[SRC_SHADOW_PREFIX.len()..].to_string());
        }
    }
    (root, src)
}

/// A root or `src/` module the R2 runner would import in place of its own, or a file on
/// the import path of a plugin the base test config names with `-p` (`plugin_modules`,
/// dotted). `shadow_names`: names measured on the R2 image in use
/// ([`parse_shadow_probe`]); they only add to the built-in lists.
#[must_use]
pub fn is_shadow_module<P: AsRef<str>, S: AsRef<str>>(
    path: &str,
    plugin_modules: &[P],
    shadow_names: Option<&[S]>,
) -> bool {
    let path = casefold(path);
    let parts: Vec<&str> = path.split('/').collect();
    let (root, src) = shadow_sets(shadow_names);
    if let Some((under_src, module)) = top_level_module(&parts)
        && (if under_src { &src } else { &root }).contains(module)
    {
        return true;
    }
    let rel: &[&str] = if parts.len() > 1 && parts[0] == "src" {
        &parts[1..]
    } else {
        &parts
    };
    for dotted in plugin_modules {
        let dotted = casefold(dotted.as_ref());
        let segs: Vec<&str> = dotted.split('.').filter(|s| !s.is_empty()).collect();
        for i in 1..=segs.len() {
            let package = rel.len() == i + 1 && rel[..i] == segs[..i] && rel[i] == "__init__.py";
            let module = rel.len() == i
                && rel[..i - 1] == segs[..i - 1]
                && rel[i - 1].strip_suffix(".py") == Some(segs[i - 1]);
            if package || module {
                return true;
            }
        }
    }
    false
}

/// A root or `src/` top-level module named like a standard module of the R2 image's
/// Python ([`STDLIB_312`]): a non-plan card may change or delete one, not add one (U2).
#[must_use]
pub fn is_stdlib_module(path: &str) -> bool {
    let path = casefold(path);
    let parts: Vec<&str> = path.split('/').collect();
    top_level_module(&parts)
        .is_some_and(|(_, module)| STDLIB_312.iter().any(|n| casefold(n) == module))
}

/// §8.1 item 1: conftest, sitecustomize, usercustomize, `*.pth`, bytecode and native
/// modules, package metadata, and (`shadow`) top-level modules that would replace one the
/// runner imports ([`is_shadow_module`]).
#[must_use]
pub fn is_import_hijack<P: AsRef<str>, S: AsRef<str>>(
    path: &str,
    shadow: bool,
    plugin_modules: &[P],
    shadow_names: Option<&[S]>,
) -> bool {
    let folded = casefold(path);
    let parts: Vec<&str> = folded.split('/').collect();
    let name = parts.last().copied().unwrap_or("");
    if HIJACK_NAMES.contains(&name) || HIJACK_SUFFIXES.iter().any(|s| name.ends_with(s)) {
        return true;
    }
    if parts
        .iter()
        .any(|p| HIJACK_DIR_SUFFIXES.iter().any(|s| p.ends_with(s)))
    {
        return true;
    }
    shadow && is_shadow_module(path, plugin_modules, shadow_names)
}

// ---------------------------------------------------------------------------
// Measuring the shadow names on an R2 image (DN-32)

/// The last line of a finished probe.
pub const SHADOW_PROBE_DONE: &str = "DONE";
const PROBE_CONFIGS: &[&str] = &["ini", "pyproject", "pytesttoml"];

/// Why a probe's output proves nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeError {
    /// The probe did not run to the end.
    Unfinished,
    /// No import at all was seen for these configs (a broken image or runner).
    NoImports(Vec<&'static str>),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unfinished => f.write_str("the probe did not finish"),
            Self::NoImports(c) => write!(f, "the probe saw no import at all ({})", c.join(", ")),
        }
    }
}

impl std::error::Error for ProbeError {}

fn probe_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 100
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// The names [`SHADOW_PROBE_SCRIPT`] measured (`name` / `src/name`, sorted).
///
/// # Errors
/// The probe did not run to the end, or saw no import at all for a config: such a run
/// proves nothing and is not stored.
pub fn parse_shadow_probe(text: &str) -> Result<Vec<String>, ProbeError> {
    let lines = py_lines(text);
    if !lines
        .iter()
        .any(|l| l.trim_matches(py_space) == SHADOW_PROBE_DONE)
    {
        return Err(ProbeError::Unfinished);
    }
    let mut names: BTreeSet<String> = BTreeSet::new();
    let mut seen_root: BTreeSet<&str> = BTreeSet::new();
    for line in lines {
        let parts: Vec<&str> = line.split(py_space).filter(|p| !p.is_empty()).collect();
        if parts.len() != 4 || parts[0] != "IMPORTED" {
            continue;
        }
        let (cfg, layout, name) = (parts[1], parts[2], parts[3]);
        let Some(cfg) = PROBE_CONFIGS.iter().find(|c| **c == cfg) else {
            continue;
        };
        if !matches!(layout, "root" | "src") || !probe_name(name) {
            continue;
        }
        if layout == "root" {
            seen_root.insert(cfg);
            names.insert(name.to_string());
        } else {
            names.insert(format!("{SRC_SHADOW_PREFIX}{name}"));
        }
    }
    let missing: Vec<&'static str> = PROBE_CONFIGS
        .iter()
        .filter(|c| !seen_root.contains(**c))
        .copied()
        .collect();
    if !missing.is_empty() {
        return Err(ProbeError::NoImports(missing));
    }
    Ok(names.into_iter().collect())
}

/// `pyproject.toml` is protected only in part: see [`pyproject_protected_change`].
#[must_use]
pub fn is_pyproject(path: &str) -> bool {
    casefold(basename(path)) == "pyproject.toml"
}

/// The reason key when `path` is a protected repo file (§9.3). `acceptance_paths` are the
/// goal's (or repo's) acceptance globs. Control files win over every other reason because
/// no card kind may change them. `pyproject.toml` is not reported here.
#[must_use]
pub fn is_protected<S: AsRef<str>>(path: &str, acceptance_paths: &[S]) -> Option<&'static str> {
    if matches_any(path, CONTROL_GLOBS, true) {
        return Some(CONTROL);
    }
    if matches_any(path, acceptance_paths, true) {
        return Some(ACCEPTANCE);
    }
    protected()
        .find(|(g, _)| glob_match(path, g, true))
        .map(|(_, reason)| reason)
}

/// The protected list as (glob, reason), acceptance globs included after the control
/// files (for intake).
#[must_use]
pub fn protected_globs<S: AsRef<str>>(acceptance_paths: &[S]) -> Vec<(String, &'static str)> {
    let control = CONTROL_GLOBS.iter().map(|g| ((*g).to_string(), CONTROL));
    let acc = acceptance_paths
        .iter()
        .map(|g| (g.as_ref().to_string(), ACCEPTANCE));
    let rest = protected()
        .skip(CONTROL_GLOBS.len())
        .map(|(g, r)| (g.to_string(), r));
    control.chain(acc).chain(rest).collect()
}

// ---------------------------------------------------------------------------
// pyproject.toml: only the test tables are protected (§9.3)

/// Python's equality of two parsed values (`1 == 1.0 == True`; NaN equals nothing).
trait PyEq {
    fn py_eq(&self, other: &Self) -> bool;
}

/// A number as Python sees it: an integer or a float.
#[derive(Clone, Copy)]
enum Num {
    Int(i128),
    Float(f64),
}

fn num_eq(a: Num, b: Num) -> bool {
    match (a, b) {
        (Num::Int(x), Num::Int(y)) => x == y,
        (Num::Float(x), Num::Float(y)) => x == y,
        (Num::Int(i), Num::Float(f)) | (Num::Float(f), Num::Int(i)) => {
            // Exact, as Python compares an int with a float.
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            let same = f.is_finite() && f.fract() == 0.0 && f.abs() < 1e38 && f as i128 == i;
            same
        }
    }
}

impl PyEq for toml::Value {
    fn py_eq(&self, other: &Self) -> bool {
        use toml::Value as V;
        let num = |v: &V| match v {
            V::Integer(i) => Some(Num::Int(i128::from(*i))),
            V::Float(f) => Some(Num::Float(*f)),
            V::Boolean(b) => Some(Num::Int(i128::from(*b))),
            _ => None,
        };
        if let (Some(a), Some(b)) = (num(self), num(other)) {
            return num_eq(a, b);
        }
        match (self, other) {
            (V::String(a), V::String(b)) => a == b,
            (V::Datetime(a), V::Datetime(b)) => datetime_eq(a, b),
            (V::Array(a), V::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.py_eq(y))
            }
            (V::Table(a), V::Table(b)) => {
                a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| v.py_eq(w)))
            }
            _ => false,
        }
    }
}

/// Same form and the same value to the microsecond (Python's datetime keeps microseconds).
fn datetime_eq(a: &toml::value::Datetime, b: &toml::value::Datetime) -> bool {
    let time = |t: &Option<toml::value::Time>| {
        t.map(|t| {
            (
                t.hour,
                t.minute,
                t.second.unwrap_or(0),
                t.nanosecond.unwrap_or(0) / 1000,
            )
        })
    };
    let date = |d: &Option<toml::value::Date>| d.map(|d| (d.year, d.month, d.day));
    let offset = |o: &Option<toml::value::Offset>| {
        o.map(|o| match o {
            toml::value::Offset::Z => 0,
            toml::value::Offset::Custom { minutes } => minutes,
        })
    };
    date(&a.date) == date(&b.date)
        && time(&a.time) == time(&b.time)
        && offset(&a.offset) == offset(&b.offset)
}

impl PyEq for Json {
    fn py_eq(&self, other: &Self) -> bool {
        self.python_eq(other)
    }
}

/// Python's `==` on two parsed TOML values (for `crate::sizing`).
pub(crate) fn toml_py_eq(a: &toml::Value, b: &toml::Value) -> bool {
    a.py_eq(b)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TomlContainer {
    InlineTable,
    Array,
}

/// Checks that `text` uses only TOML 1.0.0 syntax accepted by Python's `tomllib`
/// (rejecting UTF-8 BOM, TOML 1.1 `\xHH`/`\e` escapes, inline-table trailing commas,
/// and inline-table newlines/comments).
fn is_toml_1_0_syntax(text: &str) -> bool {
    if text.starts_with('\u{feff}') {
        return false;
    }
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut stack: Vec<TomlContainer> = Vec::new();
    while i < len {
        match bytes[i] {
            b'#' => {
                if stack.last() == Some(&TomlContainer::InlineTable) {
                    return false;
                }
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' if bytes[i..].starts_with(b"\"\"\"") => {
                i += 3;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'\\' {
                        i += 1;
                        let Some(&esc) = bytes.get(i) else {
                            return false;
                        };
                        match esc {
                            b'b' | b't' | b'n' | b'f' | b'r' | b'"' | b'\\' | b'u' | b'U' => {
                                i += 1;
                            }
                            b' ' | b'\t' | b'\r' | b'\n' => {
                                // TOML 1.0 line-ending backslash: optional spaces/tabs then newline.
                                while i < len && matches!(bytes[i], b' ' | b'\t') {
                                    i += 1;
                                }
                                if i < len && bytes[i] == b'\r' {
                                    i += 1;
                                }
                                if i >= len || bytes[i] != b'\n' {
                                    return false;
                                }
                                i += 1;
                            }
                            _ => return false,
                        }
                    } else if bytes[i..].starts_with(b"\"\"\"") {
                        let mut quotes = 0usize;
                        while i + quotes < len && bytes[i + quotes] == b'"' {
                            quotes += 1;
                        }
                        if quotes > 5 {
                            return false;
                        }
                        i += quotes;
                        closed = true;
                        break;
                    } else {
                        i += 1;
                    }
                }
                if !closed {
                    return false;
                }
            }
            b'"' => {
                i += 1;
                let mut closed = false;
                while i < len {
                    match bytes[i] {
                        b'\\' => {
                            i += 1;
                            let Some(&esc) = bytes.get(i) else {
                                return false;
                            };
                            if !matches!(
                                esc,
                                b'b' | b't' | b'n' | b'f' | b'r' | b'"' | b'\\' | b'u' | b'U'
                            ) {
                                return false;
                            }
                            i += 1;
                        }
                        b'"' => {
                            i += 1;
                            closed = true;
                            break;
                        }
                        b'\n' | b'\r' => return false,
                        _ => i += 1,
                    }
                }
                if !closed {
                    return false;
                }
            }
            b'\'' if bytes[i..].starts_with(b"'''") => {
                i += 3;
                let mut closed = false;
                while i < len {
                    if bytes[i..].starts_with(b"'''") {
                        let mut quotes = 0usize;
                        while i + quotes < len && bytes[i + quotes] == b'\'' {
                            quotes += 1;
                        }
                        if quotes > 5 {
                            return false;
                        }
                        i += quotes;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return false;
                }
            }
            b'\'' => {
                i += 1;
                let mut closed = false;
                while i < len {
                    match bytes[i] {
                        b'\'' => {
                            i += 1;
                            closed = true;
                            break;
                        }
                        b'\n' | b'\r' => return false,
                        _ => i += 1,
                    }
                }
                if !closed {
                    return false;
                }
            }
            b'{' => {
                stack.push(TomlContainer::InlineTable);
                i += 1;
            }
            b'}' => {
                if stack.pop() != Some(TomlContainer::InlineTable) {
                    return false;
                }
                i += 1;
            }
            b'[' => {
                stack.push(TomlContainer::Array);
                i += 1;
            }
            b']' => {
                if stack.pop() != Some(TomlContainer::Array) {
                    return false;
                }
                i += 1;
            }
            b',' => {
                i += 1;
                if stack.last() == Some(&TomlContainer::InlineTable) {
                    let mut j = i;
                    while j < len && matches!(bytes[j], b' ' | b'\t') {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'}') {
                        return false;
                    }
                }
            }
            b'\n' | b'\r' => {
                if stack.last() == Some(&TomlContainer::InlineTable) {
                    return false;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    stack.is_empty()
}

/// A date or time `tomllib` refuses: TOML 1.0.0 requires seconds on every time (TOML 1.1
/// made `second` optional), and on every supported Python `datetime` has no year 0 and no
/// second 60, both of which the `toml` crate reads.
fn has_time_tomllib_refuses(value: &toml::Value) -> bool {
    match value {
        toml::Value::Datetime(dt) => {
            dt.date.is_some_and(|d| d.year == 0)
                || dt.time.is_some_and(|t| t.second.is_none_or(|s| s >= 60))
        }
        toml::Value::Array(items) => items.iter().any(has_time_tomllib_refuses),
        toml::Value::Table(map) => map.values().any(has_time_tomllib_refuses),
        _ => false,
    }
}

/// Parse TOML bytes with TOML 1.0.0 strictness matching Python's `tomllib`.
pub(crate) fn parse_toml_v1_0(bytes: &[u8]) -> Option<toml::Table> {
    let text = std::str::from_utf8(bytes).ok()?;
    if !is_toml_1_0_syntax(text) {
        return None;
    }
    let table: toml::Table = toml::from_str(text).ok()?;
    if table.values().any(has_time_tomllib_refuses) {
        return None;
    }
    Some(table)
}

fn map_eq<V: PyEq>(a: &BTreeMap<String, V>, b: &BTreeMap<String, V>) -> bool {
    a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| v.py_eq(w)))
}

/// The protected parts of a `pyproject.toml` (`None` text: the file is absent), or `None`
/// when it does not parse: `[tool.pytest*]`, `[tool.coverage*]` and the `pytest11` entry
/// points (`[project.entry-points.pytest11]` and poetry's plugins table).
fn test_tables(text: Option<&[u8]>) -> Option<BTreeMap<String, toml::Value>> {
    let Some(bytes) = text else {
        return Some(BTreeMap::new());
    };
    let data = parse_toml_v1_0(bytes)?;
    let mut out = BTreeMap::new();
    if let Some(toml::Value::Table(tool)) = data.get("tool") {
        for (key, value) in tool {
            if key.starts_with("pytest") || key.starts_with("coverage") {
                out.insert(format!("tool.{key}"), value.clone());
            }
        }
        if let Some(toml::Value::Table(poetry)) = tool.get("poetry")
            && let Some(toml::Value::Table(plugins)) = poetry.get("plugins")
            && let Some(v) = plugins.get("pytest11")
        {
            out.insert("tool.poetry.plugins.pytest11".to_string(), v.clone());
        }
    }
    if let Some(toml::Value::Table(project)) = data.get("project")
        && let Some(toml::Value::Table(eps)) = project.get("entry-points")
        && let Some(v) = eps.get("pytest11")
    {
        out.insert("project.entry-points.pytest11".to_string(), v.clone());
    }
    Some(out)
}

/// The protected `pyproject.toml` tables differ between two versions. `None` is an absent
/// file. A version that does not parse counts as a change unless both texts are
/// identical: the check cannot prove the test tables are untouched.
#[must_use]
pub fn pyproject_protected_change(old: Option<&[u8]>, new: Option<&[u8]>) -> bool {
    if old == new {
        return false;
    }
    match (test_tables(old), test_tables(new)) {
        (Some(a), Some(b)) => !map_eq(&a, &b),
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// package.json: only the keys the JS runners read as test config (§9.3)

/// `package.json` is protected only in part: see [`package_json_protected_change`].
#[must_use]
pub fn is_package_json(path: &str) -> bool {
    casefold(basename(path)) == "package.json"
}

/// The protected keys of a `package.json`, or `None` when it is not a JSON object. Read as
/// the reference's `json.loads` does: integers of any size, `NaN` and the infinities, the
/// last value of a repeated key.
fn package_json_keys(text: Option<&[u8]>) -> Option<BTreeMap<String, Json>> {
    let Some(bytes) = text else {
        return Some(BTreeMap::new());
    };
    // utf-8-sig, then one more byte-order mark removed from the text.
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let data @ Json::Object(_) = pyjson::loads_plain(text).ok()? else {
        return None;
    };
    Some(
        PACKAGE_JSON_TEST_KEYS
            .iter()
            .filter_map(|k| data.get(k).map(|v| ((*k).to_string(), v.clone())))
            .collect(),
    )
}

/// The `jest` or `babel` key differs between two `package.json` versions. Same contract as
/// [`pyproject_protected_change`].
#[must_use]
pub fn package_json_protected_change(old: Option<&[u8]>, new: Option<&[u8]>) -> bool {
    if old == new {
        return false;
    }
    match (package_json_keys(old), package_json_keys(new)) {
        (Some(a), Some(b)) => !map_eq(&a, &b),
        _ => true,
    }
}
