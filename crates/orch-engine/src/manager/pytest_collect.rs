//! Read pytest collection settings from a git tree, as in pipeline.py.
//! All configs count. A criterion naming a directory searches it using every
//! config's patterns. Never run pytest or load its plugins to obtain these facts.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;

use serde::{Deserialize, Serialize};

use super::python::functions::takes_unknown_names;
use crate::gitops::{Canonical, CanonicalError, EXEC_MODE, FILE_MODE, TreeEntry, glob_text};
use crate::junit::PYTEST;
use crate::model::DoneCriterion;
use crate::pystr::{py_space, py_split, py_strip};

const MAX_PYPROJECT_BYTES: u64 = 1024 * 1024;
const DEFAULT_DOCTEST: &str = "test*.txt";
const INI_FILES: &[&str] = &["pytest.ini", ".pytest.ini", "tox.ini", "setup.cfg"];
const TOML_FILES: &[&str] = &["pytest.toml", ".pytest.toml", "pyproject.toml"];

#[rustfmt::skip]
const VALUE_OPTIONS: &[&str] = &[
    "-k", "-m", "-o", "-p", "-c", "-W", "-r", "--override-ini", "--deselect", "--ignore",
    "--ignore-glob", "--rootdir", "--confcutdir", "--basetemp", "--maxfail", "--tb",
    "--durations", "--import-mode", "--log-level", "--log-file", "--doctest-glob",
];

/// The settings that say which functions of a test file are tests.
const NAMES: &[&str] = &["python_functions", "python_classes"];
/// How the name of every hook of pytest begins, and that of its list of plugins.
const HOOK: &[u8] = b"pytest_";

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PytestCollect {
    pub test_globs: Vec<String>,
    /// A text file matching one of these still needs a doctest example to count.
    pub doctest_globs: Vec<String>,
    pub imports_product: Vec<String>,
    pub plugins: Vec<String>,
    /// Empty when the whole tree may be searched.
    pub test_roots: Vec<String>,
    pub stops_early: bool,
    /// The settings or a plugin can make a function a test whose name does not say so.
    #[serde(skip)]
    pub own_names: bool,
}

impl PytestCollect {
    fn search(&mut self, root: &str, patterns: &Patterns) {
        let under = if root.is_empty() {
            "**".to_owned()
        } else {
            format!("{root}/**")
        };
        self.test_globs
            .extend(patterns.python.iter().map(|p| format!("{under}/{p}")));
        self.doctest_globs
            .extend(patterns.docs.iter().map(|p| format!("{under}/{p}")));
        if patterns.imports_product {
            self.imports_product.push(under);
        }
    }
}

/// Read the start tree, including the card and full-test criteria supplied by the caller.
///
/// # Errors
/// A git failure listing the tree or reading a configuration blob.
pub fn pytest_collect(
    git: &Canonical,
    tree: &str,
    criteria: &[DoneCriterion],
) -> Result<PytestCollect, CanonicalError> {
    from_entries(git, &git.ls_tree(tree)?, criteria)
}

pub(super) fn from_entries<'a>(
    git: &Canonical,
    entries: &BTreeMap<OsString, TreeEntry>,
    criteria: impl IntoIterator<Item = &'a DoneCriterion>,
) -> Result<PytestCollect, CanonicalError> {
    let mut result = PytestCollect::default();
    let mut root_config = false;
    let mut searched = BTreeSet::new();
    let mut all = Patterns::default();
    for (path, entry) in entries {
        let path = glob_text(path);
        let (here, name) = path.rsplit_once('/').unwrap_or(("", &path));
        if !matches!(entry.mode.as_str(), FILE_MODE | EXEC_MODE) {
            continue;
        }
        if name == "conftest.py" && !result.own_names {
            // A hook or a plugin, its own or one it takes in, can do what the settings do.
            git.blob_bytes(&[&entry.oid], MAX_PYPROJECT_BYTES, |_, data| {
                result.own_names = data.is_none_or(|data| {
                    data.windows(HOOK.len()).any(|w| w == HOOK) || takes_unknown_names(data)
                });
                Ok(())
            })?;
        }
        if !(INI_FILES.contains(&name) || TOML_FILES.contains(&name)) {
            continue;
        }
        let blob = git.blob_text(&entry.oid, MAX_PYPROJECT_BYTES)?;
        if blob.truncated || blob.binary {
            result.own_names = true;
            continue;
        }
        let Some(config) = Config::read(name, &blob.text) else {
            result.own_names |= NAMES.iter().any(|key| blob.text.contains(key));
            continue;
        };
        root_config |= here.is_empty();
        let mut roots: BTreeSet<_> = config
            .testpaths
            .iter()
            .map(|p| search_root(here, p))
            .collect();
        if roots.is_empty() {
            roots.insert(here.to_owned());
        }
        for root in &roots {
            result.search(root, &config.patterns);
        }
        searched.extend(roots);
        all.python.extend(config.patterns.python);
        all.docs.extend(config.patterns.docs);
        all.imports_product |= config.patterns.imports_product;
        result.own_names |= config.own_names || !config.plugins.is_empty();
        result.plugins.extend(config.plugins);
        result.stops_early |= config.stops_early;
    }
    if !root_config {
        result.doctest_globs.push(format!("**/{DEFAULT_DOCTEST}"));
        all.docs.insert(DEFAULT_DOCTEST.into());
    }

    let mut picks_config = false;
    let mut extra = BTreeSet::new();
    for c in criteria.into_iter().filter(|c| c.runner == PYTEST) {
        result.plugins.extend(plugins(&c.argv));
        picks_config |= c.argv.iter().any(|arg| picks_own_config(arg));
        result.own_names |=
            picks_config || (c.argv.iter()).any(|arg| NAMES.iter().any(|key| arg.contains(key)));
        for arg in path_args(&c.argv) {
            let path = arg.split("::").next().unwrap_or("");
            let norm = path
                .strip_prefix("./")
                .unwrap_or(path)
                .trim_end_matches('/');
            if matches!(norm, "" | ".") && !path.is_empty() {
                extra.insert(String::new());
            } else if !norm.is_empty() && is_directory(entries, norm) {
                extra.insert(norm.to_owned());
            }
        }
    }
    for root in &extra {
        result.search(root, &all);
    }
    searched.extend(extra);
    if root_config && !searched.contains("") && !picks_config {
        result.test_roots = searched.into_iter().map(|r| format!("{r}/**")).collect();
    }
    for values in [
        &mut result.test_globs,
        &mut result.doctest_globs,
        &mut result.imports_product,
        &mut result.plugins,
    ] {
        values.sort_unstable();
        values.dedup();
    }
    Ok(result)
}

// The first path at or after the directory prefix is enough in a sorted tree.
pub(super) fn is_directory(entries: &BTreeMap<OsString, TreeEntry>, name: &str) -> bool {
    let prefix = format!("{name}/");
    entries
        .range(OsString::from(&prefix)..)
        .next()
        .is_some_and(|(p, _)| glob_text(p).starts_with(&prefix))
}

pub(crate) fn path_args(argv: &[String]) -> impl Iterator<Item = &str> {
    argv.iter().enumerate().filter_map(|(i, arg)| {
        (!arg.starts_with('-') && (i == 0 || !VALUE_OPTIONS.contains(&argv[i - 1].as_str())))
            .then_some(arg.as_str())
    })
}

fn picks_own_config(arg: &str) -> bool {
    arg.starts_with("-c")
        || matches!(
            arg,
            "--config-file" | "--rootdir" | "--pyargs" | "--inifile"
        )
        || ["--config-file=", "--rootdir=", "--inifile="]
            .iter()
            .any(|s| arg.starts_with(s))
}

fn search_root(here: &str, path: &str) -> String {
    let path = py_strip(path).replace('\\', "/");
    let parts: Vec<_> = path
        .split('/')
        .filter(|p| !matches!(*p, "" | "."))
        .collect();
    if path.starts_with('/') || parts.contains(&"..") {
        return String::new();
    }
    std::iter::once(here)
        .filter(|s| !s.is_empty())
        .chain(parts)
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Default)]
struct Patterns {
    python: BTreeSet<String>,
    docs: BTreeSet<String>,
    imports_product: bool,
}

#[derive(Default)]
struct Config {
    patterns: Patterns,
    testpaths: Vec<String>,
    plugins: Vec<String>,
    doctest_modules: bool,
    doctest_off: bool,
    stops_early: bool,
    own_names: bool,
}

impl Config {
    fn read(name: &str, text: &str) -> Option<Self> {
        let mut config = Self::default();
        if INI_FILES.contains(&name) {
            config.read_table(&ini_table(name, text)?)?;
        } else {
            let data = crate::protected::parse_toml_v1_0(text.as_bytes())?;
            let table = if name == "pyproject.toml" {
                Some(data.get("tool")?.get("pytest")?.as_table()?)
            } else {
                data.get("pytest").and_then(toml::Value::as_table)
            };
            if let Some(table) = table {
                config.read_table(table)?;
                if let Some(ini) = table.get("ini_options").and_then(toml::Value::as_table) {
                    config.read_table(ini)?;
                }
            }
        }
        if config.doctest_off {
            config.patterns.docs.clear();
        } else {
            config.patterns.imports_product |= config.doctest_modules;
            if config.patterns.docs.is_empty() {
                config.patterns.docs.insert(DEFAULT_DOCTEST.into());
            }
        }
        Some(config)
    }

    fn read_table(&mut self, table: &toml::Table) -> Option<()> {
        let mut files = words(table.get("python_files"), false)?;
        let mut paths = words(table.get("testpaths"), false)?;
        let opts = words(table.get("addopts"), true)?;
        self.own_names |= NAMES.iter().any(|key| table.contains_key(*key));
        self.plugins.extend(plugins(&opts));
        self.stops_early = stops_early(&opts, self.stops_early);
        for (i, opt) in opts.iter().enumerate() {
            let next = opts.get(i + 1).map_or("", String::as_str);
            self.doctest_modules |= opt == "--doctest-modules";
            self.doctest_off |= (opt == "-p" && next == "no:doctest") || opt == "-pno:doctest";
            if let Some(glob) = option_value(opt, "--doctest-glob", next) {
                if let Some(p) = pattern(glob) {
                    self.patterns.docs.insert(p);
                }
                continue;
            }
            let over = option_value(opt, "--override-ini", next).or_else(|| {
                if opt == "-o" {
                    Some(next)
                } else {
                    opt.strip_prefix("-o")
                }
            });
            if let Some((key, value)) = over.and_then(|v| v.split_once('=')) {
                let values = py_split(value).map(str::to_owned);
                match py_strip(key) {
                    "python_files" => files.extend(values),
                    "testpaths" => paths.extend(values),
                    key => self.own_names |= NAMES.contains(&key),
                }
            }
        }
        for p in files.iter().filter_map(|s| pattern(s)) {
            // A pattern matching arbitrary modules makes them imports, not tests.
            if any_module(&p) {
                self.patterns.imports_product = true;
            } else {
                self.patterns.python.insert(p);
            }
        }
        self.testpaths
            .extend(paths.into_iter().filter(|p| !py_strip(p).is_empty()));
        Some(())
    }
}

fn pattern(value: &str) -> Option<String> {
    let p = py_strip(value);
    (!p.is_empty() && !p.starts_with('/')).then(|| p.to_owned())
}

fn option_value<'a>(arg: &'a str, name: &str, next: &'a str) -> Option<&'a str> {
    if arg == name {
        Some(next)
    } else {
        arg.strip_prefix(name)?.strip_prefix('=')
    }
}

fn plugins(args: &[String]) -> impl Iterator<Item = String> {
    args.iter().enumerate().filter_map(|(i, arg)| {
        let value = if arg == "-p" {
            args.get(i + 1)?.as_str()
        } else {
            let v = arg.strip_prefix("-p")?;
            v.strip_prefix('=').unwrap_or(v)
        };
        (!value.is_empty() && !value.starts_with("no:")).then(|| value.to_owned())
    })
}

pub(super) fn stops_early(args: &[String], mut stops: bool) -> bool {
    let args = &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())];
    for (i, arg) in args.iter().enumerate() {
        let next = args.get(i + 1).map_or("", String::as_str);
        if let Some(value) = option_value(arg, "--maxfail", next) {
            stops = py_strip(value) != "0";
        } else if arg == "--exitfirst" {
            stops = true;
        } else if let Some(group) = arg.strip_prefix('-').filter(|s| !s.starts_with('-')) {
            stops |= group
                .chars()
                .take_while(|c| !"kmrnWwpco".contains(*c))
                .any(|c| c == 'x');
        }
    }
    stops
}

// ConfigParser(interpolation=None, strict=False). Option names are case
// insensitive, repeated settings replace earlier ones and indentation continues
// the preceding setting. Unrelated sections still have to parse.
fn ini_table(name: &str, text: &str) -> Option<toml::Table> {
    let mut sections: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    let mut section = None;
    let mut last: Option<(usize, String)> = None;
    for raw in text.split('\n') {
        let line = py_strip(raw);
        if line.starts_with(['#', ';']) {
            continue;
        }
        let indent = raw.chars().take_while(|c| py_space(*c)).count();
        if let Some((previous, key)) = &last
            && (line.is_empty() || indent > *previous)
        {
            let value = sections.get_mut(section?)?.get_mut(key)?;
            value.push('\n');
            value.push_str(line);
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if let Some((header, _)) = line.strip_prefix('[').and_then(|s| s.rsplit_once(']'))
            && !header.is_empty()
        {
            sections.entry(header).or_default();
            section = Some(header);
            last = None;
            continue;
        }
        let (key, value) = line.split_once(['=', ':'])?;
        let key = py_strip(key).to_lowercase();
        if key.is_empty() {
            return None;
        }
        sections
            .get_mut(section?)?
            .insert(key.clone(), py_strip(value).to_owned());
        last = Some((indent, key));
    }
    let wanted = if name == "setup.cfg" {
        "tool:pytest"
    } else {
        "pytest"
    };
    let Some(values) = sections.remove(wanted) else {
        return matches!(name, "pytest.ini" | ".pytest.ini").then(toml::Table::new);
    };
    let mut merged = sections.remove("DEFAULT").unwrap_or_default();
    merged.extend(values);
    Some(
        merged
            .into_iter()
            .map(|(k, v)| (k, toml::Value::String(v)))
            .collect(),
    )
}

fn words(value: Option<&toml::Value>, args: bool) -> Option<Vec<String>> {
    Some(match value {
        Some(toml::Value::String(s)) if args => split_args(s)?,
        Some(toml::Value::String(s)) => py_split(s).map(str::to_owned).collect(),
        Some(toml::Value::Array(items)) => items
            .iter()
            .filter_map(toml::Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    })
}

// shlex.split for a string addopts. Quotes group words, no shell expansion.
fn split_args(text: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if quote.is_none() && matches!(c, ' ' | '\n' | '\t' | '\r') {
            args.extend(word.take());
            continue;
        }
        let part = word.get_or_insert_with(String::new);
        if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if c == '\\' && quote != Some('\'') {
            let next = chars.next()?;
            if quote == Some('"') && !matches!(next, '"' | '\\') {
                part.push('\\');
            }
            part.push(next);
        } else {
            part.push(c);
        }
    }
    args.extend(word);
    quote.is_none().then_some(args)
}

fn any_module(pattern: &str) -> bool {
    !pattern.contains('/')
        && ["x.py", "mod.py"]
            .iter()
            .all(|name| probe_matches(name, pattern))
}

// Python fnmatchcase also recognizes bracket classes, unlike card globs.
// The two ASCII probes are short, so track their reachable prefix lengths.
fn probe_matches(name: &str, mut pattern: &str) -> bool {
    let mut matched = vec![false; name.len() + 1];
    matched[0] = true;
    while let Some(c) = pattern.chars().next() {
        pattern = &pattern[c.len_utf8()..];
        if c == '*' {
            for i in 1..matched.len() {
                matched[i] |= matched[i - 1];
            }
            continue;
        }
        let mut class = None;
        if c == '[' {
            let after_negation = pattern.strip_prefix('!').unwrap_or(pattern);
            let rest = after_negation.strip_prefix(']').unwrap_or(after_negation);
            if let Some((_, tail)) = rest.split_once(']') {
                class = Some(&pattern[..pattern.len() - tail.len() - 1]);
                pattern = tail;
            }
        }
        for (i, byte) in name.bytes().enumerate().rev() {
            let ch = char::from(byte);
            matched[i + 1] = matched[i] && class.map_or(c == '?' || c == ch, |s| in_class(s, ch));
        }
        matched[0] = false;
    }
    matched[name.len()]
}

fn in_class(chars: &str, target: char) -> bool {
    let negated = chars.starts_with('!');
    let mut parts = chars.strip_prefix('!').unwrap_or(chars).chars();
    while let Some(first) = parts.next() {
        let end = if parts.as_str().starts_with('-') && parts.as_str().len() > 1 {
            parts.nth(1).unwrap_or(first)
        } else {
            first
        };
        if (first..=end).contains(&target) {
            return !negated;
        }
    }
    negated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitops::{CollectOpts, Git, GitOptions};

    /// Whether a `conftest.py` with this text can make any function a test.
    #[test]
    fn a_conftest_that_nobody_can_be_sure_of_may_have_its_own_names() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo.git");
        let git = Git::new(&temp.path().join("gitconfig"), GitOptions::default()).unwrap();
        let init = ["init", "--bare", "-q", repo.to_str().unwrap()];
        git.run(&init, &Default::default()).unwrap();
        let git = Canonical::new(git, &repo);
        let own_names = |text: &[u8]| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("tests")).unwrap();
            std::fs::write(dir.path().join("tests/conftest.py"), text).unwrap();
            let tree = git.collect_tree(dir.path(), &CollectOpts::default());
            let found = pytest_collect(&git, &tree.unwrap(), &[]).unwrap();
            found.own_names
        };
        for text in [
            "def pytest_configure(config):\n    pass\n",
            "pytest_plugins = ['hooks']\n",
            "from hooks import pytest_configure\n",
            "from hooks import *\n",
            "from hooks import  *\n",
            "from hooks import\t*\n",
            "from hooks import*\n",
            "from .hooks import \\\n  *\n",
            "import os; from hooks import  *\n",
            "if True:\n    pass\nelse:\n    from hooks import  *\n",
            "try:\n    import a\nexcept ImportError:\n    from hooks import  *\n",
            "try:\n    pass\nfinally:\n    from hooks import  *\n",
            "with a:\n    for b in c:\n        from hooks import  *\n",
            // Python itself, or orch, cannot read these.
            "def broken(:\n",
            "# -*- coding: cp1252 -*-\nimport os\n",
            "x = '\0'\n",
        ] {
            assert!(own_names(text.as_bytes()), "{text:?}");
        }
        assert!(own_names(b"x = '\xff'\n"));
        let long = usize::try_from(MAX_PYPROJECT_BYTES).unwrap() + 1;
        assert!(own_names(&vec![b'#'; long]));
        for text in [
            "",
            "import pytest\n\n@pytest.fixture\ndef calc():\n    return 2 * 3\n",
            "from hooks import calc\n",
            "# from hooks import *\nTEXT = 'from hooks import *'\n",
        ] {
            assert!(!own_names(text.as_bytes()), "{text:?}");
        }
    }

    #[test]
    fn toml_config_rejects_bom_toml_1_1_and_out_of_range_datetimes() {
        let rejected_pyproject = [
            "\u{feff}[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
            "tool.pytest.ini_options = {testpaths = [\"tests\"],}\n",
            "tool.pytest.ini_options = {\ntestpaths = [\"tests\"]\n}\n",
            "tool.pytest.ini_options = {addopts = \"\\x2dq\"}\n",
            "tool.pytest.ini_options = {addopts = \"\\eq\"}\n",
            "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n[tool.other]\nt = 12:30\n",
            "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n[tool.other]\nt = 23:59:60\n",
            "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n[tool.other]\nd = 0000-01-01\n",
            "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n[tool.other]\nitems = [{t = 23:59:60}]\n",
            "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n[tool.other]\nitems = [{d = 0000-01-01}]\n",
        ];
        for text in rejected_pyproject {
            assert!(
                Config::read("pyproject.toml", text).is_none(),
                "expected None for pyproject.toml: {text:?}"
            );
        }

        let rejected_pytest = [
            "\u{feff}[pytest]\ntestpaths = [\"tests\"]\n",
            "pytest = {testpaths = [\"tests\"],}\n",
            "[pytest]\ntestpaths = [\"tests\"]\n[other]\nt = 23:59:60\n",
            "[pytest]\ntestpaths = [\"tests\"]\n[other]\nd = 0000-01-01\n",
        ];
        for text in rejected_pytest {
            assert!(
                Config::read("pytest.toml", text).is_none(),
                "expected None for pytest.toml: {text:?}"
            );
        }

        let valid_pyproject = "\
[tool.pytest.ini_options]
testpaths = [\"tests\"]
addopts = \"-q\"
[tool.other]
t = 23:59:59
d = 0001-01-01
items = [{t = 23:59:59, d = 0001-01-01}]
";
        let cfg = Config::read("pyproject.toml", valid_pyproject).expect("valid TOML 1.0");
        assert_eq!(cfg.testpaths, vec!["tests"]);

        let valid_pytest = "\
[pytest]
testpaths = [\"qa\"]
[other]
t = 23:59:59
d = 0001-01-01
";
        let cfg = Config::read("pytest.toml", valid_pytest).expect("valid pytest.toml");
        assert_eq!(cfg.testpaths, vec!["qa"]);
    }
}
