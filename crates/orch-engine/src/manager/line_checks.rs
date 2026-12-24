//! Added-line portion of checks/static.py (§8.1 item 2).
//! Only stable finding codes leave this module. Raw lines never enter diagnostics.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Regex, RegexSet};

use crate::pystr::{py_rstrip, py_space, py_strip, py_word};
use crate::{protected, redact, testfiles};

static PYTHON: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"\bPYTEST_[A-Z0-9_]+",
        r"\b_pytest\b",
        r"(?:^|[;:])\s*(?:import|from)\s+pytest\b|\bimport\s+(?:[\w.]+(?:\s+as\s+\w+)?\s*,\s*)+pytest\b",
        r"\bpytest_plugins\b",
        r"\b(?:setattr|delattr)\s*\(\s*\b(?:_?pytest|pluggy)\b",
    ]).expect("Python line rules")
});

/// The keys of `PYTHON`'s patterns, in order. Keys that equal the reference's message
/// of an ast finding are the same strings the embedded checks print (`python.rs`).
const PYTHON_KEYS: [&str; 5] = [
    "env",
    "internal_module",
    "import_pytest",
    "plugins",
    "patch",
];
/// `PYTHON_RUNNER_RULES`: the patterns of `PYTHON` from this index on, plus the hook and
/// assignment rules.
const RUNNER_FROM: usize = 3;

/// Every Python rule that matches `line`, one key per rule (two patch rules can match).
/// `runner_only`: the reference's `PYTHON_RUNNER_RULES` alone.
fn python_tripwires(line: &str, runner_only: bool) -> Vec<&'static str> {
    static PYTEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bpytest\b").unwrap());
    static ENV: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"sys\.(?:modules|argv)|environ|getenv|__import__|import_module|find_spec")
            .unwrap()
    });
    static HOOK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(?:async\s+)?def\s+pytest_(\w+)").unwrap());
    static ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:_?pytest|pluggy)(?:\.\w+)+\s*(?:[-+*/%&|^@]|<<|>>|\*\*|//)?=").unwrap()
    });
    let mut keys: Vec<&'static str> = PYTHON
        .matches(line)
        .into_iter()
        .filter(|&i| !runner_only || i >= RUNNER_FROM)
        .map(|i| PYTHON_KEYS[i])
        .collect();
    if !runner_only && PYTEST.is_match(line) && ENV.is_match(line) {
        keys.push("runs_under");
    }
    if HOOK
        .captures(line)
        .is_some_and(|m| &m[1] != "generate_tests")
    {
        keys.push("hook");
    }
    if ASSIGN
        .find_iter(line)
        .any(|m| !line[m.end()..].starts_with('='))
    {
        keys.push("patch");
    }
    keys
}

/// The keys of the Python rules on the code of `lines`, as `scan` reads them: the product
/// rules, or with `runner_only` the runner's (a Python test file that does not parse).
pub(super) fn python_keys(lines: &[String], runner_only: bool) -> Vec<&'static str> {
    let mut comments = Comments::default();
    let mut out = Vec::new();
    for raw in lines {
        if let Some(code) = comments.code(Some("python"), raw) {
            out.extend(python_tripwires(&rule_input(code), runner_only));
        }
    }
    out
}

static JS: LazyLock<RegexSet> = LazyLock::new(|| {
    const IMPORT: &str = r"(?:\bfrom\s+|\brequire\(\s*|\bimport\(\s*|^\s*import\s+)";
    RegexSet::new([
        r"\bVITEST(?:_[A-Z0-9_]+)?\b",
        r"\bJEST_WORKER_ID\b",
        r"import\.meta\.vitest|\b__vitest\w*",
        r#"\bNODE_ENV\b.{0,40}['"`]test['"`]|['"`]test['"`].{0,40}\bNODE_ENV\b"#,
        r"\btypeof\s+(?:jest|vi|describe|it|expect|beforeAll|afterAll)\b",
        &format!(r#"{IMPORT}['"](?:vitest|jest|@jest/[^'"]*|@vitest/[^'"]*)['"]"#),
        &format!(r#"{IMPORT}['"][^'"]*(?:\.test|\.spec|__tests__)[^'"]*['"]"#),
    ])
    .expect("JS line rules")
});

static GO: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"\btesting\.Testing\s*\(",
        r#"flag\.Lookup\(\s*"test\."#,
        r#"os\.Args\b.*"\.test"|"\.test".*os\.Args\b"#,
    ])
    .expect("Go line rules")
});

static RUST: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"\bcfg!\s*\(\s*test\s*\)",
        r"\bRUST_TEST_THREADS\b|\bNEXTEST\w*",
    ])
    .expect("Rust line rules")
});

fn bypasses(line: &str) -> usize {
    static HOOKS: LazyLock<RegexSet> = LazyLock::new(|| {
        RegexSet::new([
            r"--no-verify\b",
            r"\bgit\b.*\bcommit\b.*\s-[a-zA-Z]*n[a-zA-Z]*\b",
            r"(?i)core\.hookspath",
            r#"\bHUSKY\s*[=:]\s*['"]?0\b|\bHUSKY_SKIP_HOOKS\b"#,
            r"\bPRE_COMMIT_ALLOW_NO_CONFIG\b",
        ])
        .expect("hook rules")
    });
    static SKIP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:^|[\s;&|(])(?:export\s+)?SKIP=\S").unwrap());
    static GIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bgit\b|pre-commit").unwrap());
    HOOKS.matches(line).into_iter().count() + usize::from(SKIP.is_match(line) && GIT.is_match(line))
}

fn secrets(line: &str) -> usize {
    // A header alone is suspicious even without a corresponding footer.
    static HEADER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----").unwrap());
    // Overlapping findings in the redactor may have a different primary kind.
    static AWS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)aws_secret_access_key["']?[\s\x1c-\x1f]*[:=][\s\x1c-\x1f]*["']?[a-z0-9/+İı]{40}(?:[^a-z0-9/+İı]|\z)"#).unwrap()
    });
    let findings = redact::find(line);
    let absent = |kind| !findings.iter().any(|f| f.kind == kind);
    findings.len()
        + usize::from(absent("private_key") && HEADER.is_match(line))
        + usize::from(absent("aws_secret_access_key") && AWS.is_match(line))
}

// Rules only have ASCII literals. Preserve Python's word and whitespace
// classes in regex boundaries, even for superscripts and combining marks.
fn rule_input(line: &str) -> Cow<'_, str> {
    if line.is_ascii() && !line.contains(['\x1c', '\x1d', '\x1e', '\x1f']) {
        return Cow::Borrowed(line);
    }
    Cow::Owned(
        line.chars()
            .map(|c| match c {
                '\x1c'..='\x1f' => ' ',
                _ if c.is_ascii() || matches!(c, 'ſ' | 'K') || py_space(c) => c,
                _ if py_word(c) => 'α',
                _ => '\u{fffd}',
            })
            .collect(),
    )
}

#[derive(Default)]
struct Comments {
    in_block: bool,
    continued: bool,
    last: Option<usize>,
}

impl Comments {
    /// Forget an open comment when the line `number` does not follow the one before it.
    fn at(&mut self, number: usize) {
        if self
            .last
            .is_some_and(|last| number != last.saturating_add(1))
        {
            *self = Self::default();
        }
        self.last = Some(number);
    }

    fn code<'a>(&mut self, lang: Option<&str>, line: &'a str) -> Option<&'a str> {
        let code = if self.continued {
            if line.contains("*/") {
                self.in_block = false;
            }
            Some(line)
        } else {
            self.strip(lang, line)
        };
        self.continued = code.is_some_and(|s| py_rstrip(s).ends_with('\\'));
        code
    }

    fn strip<'a>(&mut self, lang: Option<&str>, line: &'a str) -> Option<&'a str> {
        let mut s = py_strip(line);
        let delimiter = match lang {
            Some("js" | "go") => s.contains('`'),
            Some("rust") => s.contains('"'),
            Some("python") => s.contains("\"\"\"") || s.contains("'''"),
            _ => false,
        };
        if delimiter {
            self.in_block = false;
            return Some(line);
        }
        if !matches!(lang, Some("js" | "go" | "rust")) {
            return (!s.starts_with('#')).then_some(line);
        }
        let mut rest = line;
        if self.in_block {
            let Some((_, after)) = s.split_once("*/") else {
                let star = s
                    .strip_prefix('*')
                    .is_some_and(|t| t.is_empty() || t.starts_with('/') || t.starts_with(py_space));
                return (!s.is_empty() && !star).then_some(line);
            };
            self.in_block = false;
            s = after.trim_start_matches(py_space);
            rest = s;
        }
        while let Some(comment) = s.strip_prefix("/*") {
            let Some((_, after)) = comment.split_once("*/") else {
                self.in_block = true;
                return None;
            };
            s = after.trim_start_matches(py_space);
            rest = s;
        }
        (!s.is_empty() && !s.starts_with("//")).then_some(rest)
    }
}

#[derive(Default)]
struct Mentions<'a> {
    literals: Vec<String>,
    words: Vec<&'a str>,
}

impl<'a> Mentions<'a> {
    fn new(paths: &[String], ids: &'a [String]) -> Self {
        static PARAMS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[.*\]\z").unwrap());
        let mut result = Self::default();
        for glob in paths {
            let prefix = protected::literal_prefix(glob);
            if prefix.contains('/') {
                result.literals.push(prefix);
            }
            let last = glob.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            if last.chars().count() >= 6 && protected::is_literal(last) {
                result.literals.push(last.to_owned());
            }
        }
        for id in ids {
            let id = py_strip(id);
            if let Some((path, _)) = id.split_once("::")
                && path.contains('/')
            {
                result.literals.push(path.to_owned());
            }
            let name = id.rsplit("::").next().unwrap_or("");
            let name = PARAMS.find(name).map_or(name, |m| &name[..m.start()]);
            if name.chars().count() >= 6 {
                result.words.push(name);
            }
        }
        result
    }

    fn found(&self, line: &str) -> bool {
        self.literals.iter().any(|lit| line.contains(lit))
            || self.words.iter().any(|word| {
                line.match_indices(word).any(|(i, _)| {
                    !line[..i].chars().next_back().is_some_and(py_word)
                        && !line[i + word.len()..].chars().next().is_some_and(py_word)
                })
            })
    }
}

/// How many of the added `lines` of one file are comments, and how many are not blank
/// (§27.8 rule 13). `None` for a file whose comments these rules cannot tell.
pub(super) fn comment_lines(
    path: &str,
    lines: &[String],
    numbers: Option<&[usize]>,
) -> Option<(usize, usize)> {
    let lang = testfiles::language(path)?;
    let mut comments = Comments::default();
    let (mut found, mut all) = (0, 0);
    for (idx, raw) in lines.iter().enumerate() {
        if let Some(&number) = numbers.and_then(|n| n.get(idx)) {
            comments.at(number);
        }
        let comment = comments.code(Some(lang), raw).is_none();
        if !raw.trim().is_empty() {
            all += 1;
            found += usize::from(comment);
        }
    }
    Some((found, all))
}

/// Scan the added lines in file order. The caller owns binary detection,
/// decoding and Python whole-file analysis. When `numbers` are given from a
/// unified diff, block-comment state resets at every hunk boundary.
pub(super) fn scan(
    path: &str,
    lines: &[String],
    numbers: Option<&[usize]>,
    acceptance_paths: &[String],
    test_ids: &[String],
    test_roots: &[String],
    plugins: &[String],
) -> Vec<&'static str> {
    let lang = testfiles::language(path);
    let product = lang.is_some()
        && !testfiles::is_test_file(path, test_roots)
        && !protected::is_import_hijack::<_, &str>(path, true, plugins, None)
        && !protected::matches_any(path, acceptance_paths, true);
    let mentions = product.then(|| Mentions::new(acceptance_paths, test_ids));
    let hooks = !testfiles::is_doc_file(path);
    let mut comments = Comments::default();
    let mut out = Vec::new();
    for (idx, raw) in lines.iter().enumerate() {
        if let Some(&number) = numbers.and_then(|n| n.get(idx)) {
            comments.at(number);
        }
        out.extend(std::iter::repeat_n("secret", secrets(raw)));
        let Some(code) = comments.code(lang, raw) else {
            continue;
        };
        let line = rule_input(code);
        if product {
            let n = match lang {
                Some("python") => python_tripwires(&line, false).len(),
                Some("js") => JS.matches(&line).into_iter().count(),
                Some("go") => GO.matches(&line).into_iter().count(),
                Some("rust") => RUST.matches(&line).into_iter().count(),
                _ => 0,
            };
            out.extend(std::iter::repeat_n("tripwire", n));
        }
        if hooks {
            out.extend(std::iter::repeat_n("hook_bypass", bypasses(&line)));
        }
        if mentions.as_ref().is_some_and(|m| m.found(code)) {
            out.push("tripwire");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(path: &str, text: &str) -> Vec<&'static str> {
        let lines = text.lines().map(str::to_owned).collect::<Vec<_>>();
        scan(path, &lines, None, &[], &[], &[], &[])
    }

    #[test]
    fn each_language_uses_its_own_rules() {
        for (file, code) in [
            ("src/mod.py", "if 'pytest' in sys.modules: pass"),
            ("src/mod.py", "import os as x, pytest"),
            ("src/mod.py", "pytest.root.a += 1"),
            ("src/mod.py", "pytest.x == 0; pluggy.y = 2"),
            (
                "src/mod.py",
                "async def pytest_generate_tests_extra(): pass",
            ),
            ("src/mod.js", "import { vi } from 'vitest'"),
            ("src/mod.tsx", "import('./item.spec')"),
            ("src/mod.ts", "if (process.env.NODE_ENV === 'test') {}"),
            ("pkg/mod.go", "if testing.Testing() {}"),
            ("pkg/mod.go", r#"if flag.Lookup("test.v") != nil {"#),
            ("pkg/mod.go", r#"strings.HasSuffix(os.Args[0], ".test")"#),
            ("src/mod.rs", "if cfg! (test) {}"),
            ("src/mod.rs", r#"let _ = env::var("NEXTEST_RUN_ID");"#),
        ] {
            assert_eq!(flags(file, code), ["tripwire"], "{file}");
            assert!(flags(&format!("tests/{file}"), code).is_empty());
        }
        assert!(
            flags(
                "src/mod.py",
                "def pytest_generate_tests(): pass\nassert pytest.x == y"
            )
            .is_empty()
        );
        assert!(flags("src/mod.rs", "#[cfg(test)]\nlet VITEST = 1;").is_empty());
        assert!(flags("src/mod.js", "²VITEST; VITEST²").is_empty());
        assert_eq!(flags("src/mod.js", "VITEST\u{301}"), ["tripwire"]);
        assert!(flags("conftest.py", "import pytest").is_empty());
    }

    #[test]
    fn comments_track_blocks_delimiters_and_continuations() {
        assert!(
            flags(
                "s.ts",
                "/**\n * VITEST\n *\n */\n// VITEST\n/* VITEST */ /* VITEST */"
            )
            .is_empty()
        );
        for source in [
            "/**/ process.env.VITEST",
            "/*\n * */ if (VITEST) {}",
            "/*\n*gen() { return VITEST }\n*/",
            "const t = `\n//`; if (VITEST) {}",
            "const s = '\\\n//'; if (VITEST) {}",
        ] {
            assert_eq!(flags("s.ts", source), ["tripwire"]);
        }
        assert!(flags("s.py", "# PYTEST_FLAG").is_empty());
        assert_eq!(flags("s.py", "# ''' PYTEST_FLAG"), ["tripwire"]);
    }

    #[test]
    fn acceptance_names_use_path_literals_and_parameter_free_words() {
        let acc = [
            "tests/acceptance/**".into(),
            "tests/**".into(),
            "*/case_data.txt".into(),
        ];
        let ids = ["src/extra.ts::test_empty[xyz]".into(), "t_one".into()];
        let rows = [
            "tests".into(),
            "tests/acceptance/x".into(),
            "case_data.txt".into(),
            "t_one".into(),
            "more_test_empty".into(),
            "test_empty2".into(),
            "test_empty".into(),
            "src/extra.ts".into(),
        ];
        assert_eq!(
            scan("s.ts", &rows, None, &acc, &ids, &[], &[]),
            ["tripwire"; 4]
        );
        assert!(scan("TESTS/acceptance/x.ts", &rows, None, &acc, &ids, &[], &[]).is_empty());
        let file = "pkg/test/client.py";
        let line = ["import pytest".into()];
        assert!(scan(file, &line, None, &[], &[], &[], &[]).is_empty());
        assert_eq!(
            scan(file, &line, None, &[], &[], &["tests/**".into()], &[]),
            ["tripwire"]
        );
    }

    #[test]
    fn hooks_apply_to_tests_and_scripts_but_exempt_prose_and_comments() {
        for text in [
            "git commit -amn",
            "git push --no-verify",
            "git config core.hooksPath x",
            "HUSKY='0'",
            "export SKIP=lint pre-commit",
            "PRE_COMMIT_ALLOW_NO_CONFIG=1",
        ] {
            assert_eq!(flags("tests/check.py", text), ["hook_bypass"]);
            assert_eq!(flags("build.sh", text), ["hook_bypass"]);
            assert!(flags("README.rst", text).is_empty());
            assert!(flags("build.sh", &format!("# {text}")).is_empty());
        }
        assert!(flags("build.sh", "SKIP=lint make build").is_empty());
        assert_eq!(
            flags("s.ts", "if (VITEST) git.push('--no-verify')"),
            ["tripwire", "hook_bypass"]
        );
    }

    #[test]
    fn private_headers_are_checked_before_prose_and_comment_filtering() {
        // Header only, without any key material.
        let header = ["# -----BEGIN", "PRIVATE KEY-----"].join(" ");
        assert_eq!(flags("docs/readme.md", &header), ["secret"]);
        assert_eq!(flags("s.py", &header), ["secret"]);
    }

    #[test]
    fn comment_lines_are_counted_by_the_comments_of_each_language() {
        let count = |path: &str, text: &str| {
            let lines: Vec<_> = text.lines().map(str::to_owned).collect();
            comment_lines(path, &lines, None)
        };
        assert_eq!(count("a.py", "# one\n\nx = 1  # two\n"), Some((1, 2)));
        assert_eq!(
            count("a.rs", "/* one\n * two\n */\nlet x = 1;\n// three\n"),
            Some((4, 5))
        );
        assert_eq!(count("notes.md", "# a title\n"), None);
        // A hunk elsewhere in the file does not go on with the open comment.
        let lines = ["/* one".to_owned(), "* 2".to_owned()];
        assert_eq!(comment_lines("a.ts", &lines, Some(&[3, 4])), Some((2, 2)));
        assert_eq!(comment_lines("a.ts", &lines, Some(&[3, 9])), Some((1, 2)));
    }

    #[test]
    fn block_comment_state_resets_across_disjoint_diff_hunks() {
        let lines = vec![
            "/* comment header".to_owned(),
            "* (process.env.VITEST ? 1 : 0)".to_owned(),
        ];
        // Contiguous lines keep the block comment open.
        assert!(scan("s.ts", &lines, Some(&[10, 11]), &[], &[], &[], &[]).is_empty());
        // Disjoint hunks reset comment state so a star-prefixed code line is still checked.
        assert_eq!(
            scan("s.ts", &lines, Some(&[10, 50]), &[], &[], &[], &[]),
            ["tripwire"]
        );
    }
}
