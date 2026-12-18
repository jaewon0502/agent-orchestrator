//! Parity of `orch_engine::protected` and `orch_engine::casefold` with the frozen Python
//! reference (`src/orch/protected.py`, `str.casefold`).
//!
//! The driver (`tests/parity/protected_driver.py`) builds seeded cases and prints each with
//! the reference's answer: glob matching, overlap and cover (folded and not), literal
//! prefixes, the protected list, shadow and hijack modules, shadow-probe parsing, and
//! `pyproject.toml` and `package.json` pairs. It also prints the reference's constant lists
//! and Python's case folding of every code point. Globs only the Rust lists hold are planned
//! departures ([`ADDED`], with their paths in [`PLANNED_PATHS`]).
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::casefold;
use orch_engine::protected as p;
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/protected_driver.py"))
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
});

fn s(v: &Value) -> &str {
    v.as_str().expect("a string")
}

fn b(v: &Value) -> bool {
    v.as_bool().expect("a bool")
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("a list")
        .iter()
        .map(|x| s(x).to_string())
        .collect()
}

fn cases(key: &str) -> &'static [Value] {
    REFERENCE[key].as_array().expect("cases")
}

/// Planned departures: globs only the Rust lists hold, by id, list and globs, one line of
/// reason each. Every other entry of the lists, and their order, is the reference's.
const ADDED: &[(&str, &str, &[&str])] = &[
    // Codex reads AGENTS.override.md ahead of AGENTS.md, as the next worker's instructions.
    ("GA-5", "AGENT_CONFIG_GLOBS", &["**/AGENTS.override.md"]),
    // Cargo's own config can run every test binary through a runner or change its flags.
    (
        "GA-6",
        "TEST_CONFIG_GLOBS",
        &["**/.cargo/config.toml", "**/.cargo/config"],
    ),
    // Linter and type-checker configs decide which findings fail a check.
    (
        "GA-7",
        "TEST_CONFIG_GLOBS",
        &[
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
        ],
    ),
];

fn is_added(glob: &str) -> bool {
    ADDED.iter().any(|(_, _, globs)| globs.contains(&glob))
}

/// Paths of the planned departures, with the reason the Rust list gives (the reference
/// gives none).
const PLANNED_PATHS: &[(&str, &str, &str)] = &[
    ("GA-5", "AGENTS.override.md", p::AGENT_CONFIG),
    ("GA-5", "svc/Agents.Override.md", p::AGENT_CONFIG),
    ("GA-6", ".cargo/config.toml", p::TEST_CONFIG),
    ("GA-6", "crates/x/.cargo/config", p::TEST_CONFIG),
    ("GA-7", "ruff.toml", p::TEST_CONFIG),
    ("GA-7", "src/.flake8", p::TEST_CONFIG),
    ("GA-7", "mypy.ini", p::TEST_CONFIG),
    ("GA-7", "pyrightconfig.json", p::TEST_CONFIG),
    ("GA-7", "web/eslint.config.mjs", p::TEST_CONFIG),
    ("GA-7", "web/.eslintrc.json", p::TEST_CONFIG),
    ("GA-7", "clippy.toml", p::TEST_CONFIG),
    ("GA-7", "svc/.golangci.yml", p::TEST_CONFIG),
];

#[test]
fn globs_match_the_reference() {
    for c in cases("globs") {
        let (path, a, g) = (s(&c["path"]), s(&c["a"]), s(&c["b"]));
        let what = format!("path {path:?} a {a:?} b {g:?}");
        assert_eq!(
            p::glob_match(path, a, false),
            b(&c["match"]),
            "match {what}"
        );
        assert_eq!(
            p::glob_match(path, a, true),
            b(&c["match_cf"]),
            "match_cf {what}"
        );
        assert_eq!(
            p::globs_may_overlap(a, g, false),
            b(&c["overlap"]),
            "overlap {what}"
        );
        assert_eq!(
            p::globs_may_overlap(a, g, true),
            b(&c["overlap_cf"]),
            "overlap_cf {what}"
        );
        assert_eq!(
            p::glob_covers(a, g, false),
            b(&c["covers"]),
            "covers {what}"
        );
        assert_eq!(
            p::glob_covers(a, g, true),
            b(&c["covers_cf"]),
            "covers_cf {what}"
        );
        assert_eq!(p::literal_prefix(a), s(&c["prefix"]), "prefix {what}");
        assert_eq!(p::is_literal(a), b(&c["literal"]), "literal {what}");
    }
}

#[test]
fn the_protected_list_matches_the_reference() {
    for c in cases("protected") {
        let path = s(&c["path"]);
        let acc = strings(&c["acceptance"]);
        assert_eq!(
            p::is_protected(path, &acc),
            c["protected"].as_str(),
            "{path:?} {acc:?}"
        );
        assert_eq!(p::is_control_file(path), b(&c["control"]), "{path:?}");
        assert_eq!(p::is_pyproject(path), b(&c["pyproject"]), "{path:?}");
        assert_eq!(p::is_package_json(path), b(&c["package_json"]), "{path:?}");
    }
}

#[test]
fn shadow_and_hijack_modules_match_the_reference() {
    for c in cases("shadow") {
        let path = s(&c["path"]);
        let plugins = strings(&c["plugins"]);
        let names = (!c["names"].is_null()).then(|| strings(&c["names"]));
        let names = names.as_deref();
        let what = format!("{path:?} {plugins:?} {names:?}");
        assert_eq!(
            p::is_shadow_module(path, &plugins, names),
            b(&c["shadow"]),
            "shadow {what}"
        );
        assert_eq!(p::is_stdlib_module(path), b(&c["stdlib"]), "stdlib {what}");
        assert_eq!(
            p::is_import_hijack(path, true, &plugins, names),
            b(&c["hijack"]),
            "hijack {what}"
        );
        assert_eq!(
            p::is_import_hijack(path, false, &plugins, names),
            b(&c["hijack_no_shadow"]),
            "hijack without shadow {what}"
        );
    }
}

#[test]
fn shadow_probes_parse_as_the_reference() {
    for c in cases("probes") {
        let text = s(&c["text"]);
        let ours = p::parse_shadow_probe(text);
        match &c["out"] {
            Value::String(err) => {
                assert_eq!(
                    ours.map_err(|e| e.to_string()),
                    Err(err.clone()),
                    "{text:?}"
                );
            }
            names => assert_eq!(ours.ok(), Some(strings(names)), "{text:?}"),
        }
    }
    assert_eq!(p::SHADOW_PROBE_SCRIPT, s(&REFERENCE["probe_script"]));
    assert_eq!(p::SHADOW_PROBE_DONE, s(&REFERENCE["probe_done"]));
}

fn hex(v: &Value) -> Option<Vec<u8>> {
    let h = v.as_str()?;
    Some(
        (0..h.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&h[i..i + 2], 16).expect("hex"))
            .collect(),
    )
}

#[test]
fn pyproject_and_package_json_changes_match_the_reference() {
    for c in cases("pairs") {
        let (old, new) = (hex(&c["old"]), hex(&c["new"]));
        let ours = if s(&c["kind"]) == "pyproject" {
            p::pyproject_protected_change(old.as_deref(), new.as_deref())
        } else {
            p::package_json_protected_change(old.as_deref(), new.as_deref())
        };
        let show = |x: &Option<Vec<u8>>| {
            x.as_deref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
        };
        assert_eq!(
            ours,
            b(&c["change"]),
            "{} old {:?} new {:?}",
            s(&c["kind"]),
            show(&old),
            show(&new)
        );
    }
}

/// Integers past `u64` keep every digit (#54 review): `serde_json` read them as `f64`, and
/// `2**64` and `2**64 + 1` became the same number.
#[test]
fn package_json_big_integers_compare_exactly() {
    let change =
        |a: &str, b: &str| p::package_json_protected_change(Some(a.as_bytes()), Some(b.as_bytes()));
    assert!(change(
        r#"{"jest":{"n":18446744073709551616}}"#,
        r#"{"jest":{"n":18446744073709551617}}"#
    ));
    // The same big integer, and only a key outside `jest` and `babel` edited.
    assert!(!change(
        r#"{"jest":{"n":18446744073709551616},"name":"a"}"#,
        r#"{"jest":{"n":18446744073709551616},"name":"b"}"#
    ));
    assert!(!change(
        r#"{"babel":[18446744073709551616],"name":"a"}"#,
        r#"{"babel":[1.8446744073709552e19],"name":"b"}"#
    ));
    assert!(change(
        r#"{"babel":[18446744073709551617]}"#,
        r#"{"babel":[1.8446744073709552e19]}"#
    ));
    // The reference's decoder returns one shared NaN object, so NaN stays equal.
    assert!(!change(
        r#"{"jest":{"t":NaN},"name":"a"}"#,
        r#"{"jest":{"t":NaN},"name":"b"}"#
    ));
    assert!(change(r#"{"jest":{"t":NaN}}"#, r#"{"jest":{"t":1.0}}"#));
}

#[test]
fn constants_match_the_reference() {
    let consts = &REFERENCE["consts"];
    let ours: [(&str, &[&str]); 9] = [
        ("CONTROL_GLOBS", p::CONTROL_GLOBS),
        ("TEST_CONFIG_GLOBS", p::TEST_CONFIG_GLOBS),
        ("SNAPSHOT_GLOBS", p::SNAPSHOT_GLOBS),
        ("CONTRACT_GLOBS", p::CONTRACT_GLOBS),
        ("DECISION_GLOBS", p::DECISION_GLOBS),
        ("CI_GLOBS", p::CI_GLOBS),
        ("GIT_META_GLOBS", p::GIT_META_GLOBS),
        ("AGENT_CONFIG_GLOBS", p::AGENT_CONFIG_GLOBS),
        ("RUNNER_GLOBS", p::RUNNER_GLOBS),
    ];
    for (name, list) in ours {
        let (extra, rest): (Vec<&str>, Vec<&str>) = list.iter().partition(|g| is_added(g));
        assert_eq!(strings(&consts[name]), rest, "{name}");
        let planned: Vec<&str> = ADDED
            .iter()
            .filter(|(_, l, _)| *l == name)
            .flat_map(|(_, _, globs)| globs.iter().copied())
            .collect();
        assert_eq!(extra, planned, "{name}: the planned additions");
    }
    assert_eq!(
        strings(&consts["PACKAGE_JSON_TEST_KEYS"]),
        p::PACKAGE_JSON_TEST_KEYS
    );
    assert_eq!(strings(&consts["STDLIB_312"]), p::STDLIB_312);
    assert_eq!(strings(&consts["REASONS"]), p::REASONS);
    assert_eq!(
        strings(&consts["BUILTIN_SHADOW_NAMES"]),
        p::builtin_shadow_names()
    );
    let pairs = |v: &Value| -> Vec<(String, String)> {
        v.as_array()
            .expect("pairs")
            .iter()
            .map(|x| (s(&x[0]).to_string(), s(&x[1]).to_string()))
            .collect()
    };
    let protected: Vec<(String, String)> = p::protected()
        .filter(|(g, _)| !is_added(g))
        .map(|(g, r)| (g.to_string(), r.to_string()))
        .collect();
    assert_eq!(pairs(&consts["PROTECTED"]), protected);
    let with_acc: Vec<(String, String)> = p::protected_globs(&["tests/acc/**", "x"])
        .into_iter()
        .filter(|(g, _)| !is_added(g))
        .map(|(g, r)| (g, r.to_string()))
        .collect();
    assert_eq!(pairs(&consts["PROTECTED_GLOBS_ACC"]), with_acc);
}

#[test]
fn planned_departures_protect_their_paths() {
    for (id, path, reason) in PLANNED_PATHS {
        assert_eq!(
            p::is_protected::<&str>(path, &[]),
            Some(*reason),
            "{id} {path}"
        );
    }
    // Left as the reference has them: package manifests are dependency files (sizing), not
    // protected whole; build scripts are product code; formatter and compiler configs do not
    // decide which findings fail.
    for path in [
        "Cargo.toml",
        "go.mod",
        "build.rs",
        "src/build.rs",
        "rustfmt.toml",
        ".prettierrc",
        "tsconfig.json",
    ] {
        assert_eq!(p::is_protected::<&str>(path, &[]), None, "{path}");
    }
}

/// Every code point folds as Python folds it, except one that either side's Unicode does
/// not assign yet (the table's or the python3's on PATH, which can be newer or older).
/// Case folding of an assigned character never changes, so nothing else may differ.
#[test]
fn case_folding_matches_python_for_every_code_point() {
    let folds = REFERENCE["folds"].as_object().expect("folds");
    let unassigned: Vec<(u32, u32)> = REFERENCE["unassigned"]
        .as_array()
        .expect("ranges")
        .iter()
        .map(|r| {
            let n = |i: usize| u32::try_from(r[i].as_u64().expect("cp")).expect("u32");
            (n(0), n(1))
        })
        .collect();
    let python_cn = |cp: u32| unassigned.iter().any(|(a, z)| (*a..=*z).contains(&cp));
    let table_cn = |cp: u32| {
        casefold::UNASSIGNED
            .iter()
            .any(|(a, z)| (*a..=*z).contains(&cp))
    };
    let mut checked = 0;
    for cp in 0..=0x10_ffff_u32 {
        let Some(c) = char::from_u32(cp) else {
            continue;
        };
        let python = folds.get(&cp.to_string()).map(s);
        let ours = casefold::fold_char(c);
        if python != ours {
            assert!(
                python_cn(cp) || table_cn(cp),
                "U+{cp:04X}: python {python:?}, ours {ours:?} (table {}, python {})",
                casefold::UNICODE_VERSION,
                s(&REFERENCE["unicode"])
            );
        } else {
            checked += 1;
        }
    }
    assert!(checked > 1_000_000);
}

#[test]
fn pyproject_toml_rejects_bom_and_toml_1_1_extensions_like_tomllib() {
    let base = br#"tool.pytest.ini_options = {addopts = "-q"}"#;
    let trailing_comma = br#"tool.pytest.ini_options = {addopts = "-q",}"#;
    let bom = b"\xef\xbb\xbftool.pytest.ini_options = {addopts = \"-q\"}";
    let hex_escape = br#"tool.pytest.ini_options = {addopts = "\x2dq"}"#;
    let esc_escape = br#"tool.pytest.ini_options = {addopts = "\eq"}"#;
    let inline_nl = b"tool.pytest.ini_options = {\naddopts = \"-q\"\n}";
    let no_seconds = b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nt = 12:30\n";
    // Python's datetime has no leap second and no year 0, on every supported version.
    let leap_second = b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nt = 23:59:60\n";
    let year_zero = b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nd = 0000-01-01\n";
    // The same values inside an inline table in an array.
    let nested =
        b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nw = [{t = 23:59:60}, 0000-01-01]\n";

    // Any difference where one side is rejected by Python tomllib (TOML 1.0) counts as a change.
    for rejected in [
        &trailing_comma[..],
        &bom[..],
        &hex_escape[..],
        &esc_escape[..],
        &inline_nl[..],
        &no_seconds[..],
        &leap_second[..],
        &year_zero[..],
        &nested[..],
    ] {
        assert!(
            p::pyproject_protected_change(Some(base), Some(rejected)),
            "{:?}",
            String::from_utf8_lossy(rejected)
        );
        assert!(
            p::pyproject_protected_change(Some(rejected), Some(base)),
            "reverse {:?}",
            String::from_utf8_lossy(rejected)
        );
        // Identical raw bytes remain unchanged even when unparseable.
        assert!(!p::pyproject_protected_change(
            Some(rejected),
            Some(rejected)
        ));
    }

    // Control cases: whitespace-only change and unprotected value change stay false; protected change is true.
    let ws = br#"tool.pytest.ini_options = {  addopts = "-q"  }
"#;
    let edges = b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.other]\nt = 23:59:59\nd = 0001-01-01\n";
    assert!(!p::pyproject_protected_change(Some(base), Some(edges)));
    let other_changed =
        b"tool.pytest.ini_options = {addopts = \"-q\"}\n[tool.ruff]\nline-length = 100\n";
    let value_changed = br#"tool.pytest.ini_options = {addopts = "-v"}"#;
    assert!(!p::pyproject_protected_change(Some(base), Some(base)));
    assert!(!p::pyproject_protected_change(Some(base), Some(ws)));
    assert!(!p::pyproject_protected_change(
        Some(base),
        Some(other_changed)
    ));
    assert!(p::pyproject_protected_change(
        Some(base),
        Some(value_changed)
    ));
}
