//! Parity with the frozen Python reference (`src/orch/adapters/base.py`).
//!
//! Captured answers from `parity/driver.py` cover this crate's
//! helpers: version ranges, forced-upgrade lines, `--help` reading (the recorded help
//! captures under `tests/fixtures` and made-up ones), workspace rule paths and the home path
//! lists. Every answer must agree.
//!
//! `realpath` follows Python 3.13 and later. Python 3.12, which CI also runs, resolves the
//! rest of a path after a link loop differently (`loop//x`, `loop/../link`), so a loop case
//! here must be one both versions answer alike, such as a loop link with a plain name after
//! it.

use std::path::{Path, PathBuf};

use orch_harness::launch::{AuthCheckPoint, AuthConcurrency, Capability};
use orch_harness::paths::{
    SECRET_HOME_PATHS, TOOLCHAIN_HOME_PATHS, home_secret_paths, home_toolchain_paths,
    is_workspace_rule_path,
};
use orch_harness::version::{
    commands_from_help, flags_from_help, is_upgrade_required, parse_version, version_allowed,
    version_in_range,
};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn reference(cases: &[Value], root: &Path, captured: &str) -> Vec<Value> {
    let answers: Vec<_> = captured
        .lines()
        .map(|line| serde_json::from_str::<(String, Value)>(line).expect("frozen answer"))
        .collect();
    assert_eq!(answers.len(), cases.len(), "one answer per input");
    cases
        .iter()
        .zip(answers)
        .map(|(case, (op, mut value))| {
            assert_eq!(case["op"], op, "case order changed");
            if matches!(op.as_str(), "secret_paths" | "toolchain_paths") {
                for path in value.as_array_mut().expect("list of paths") {
                    let relative = path
                        .as_str()
                        .unwrap()
                        .strip_prefix("@TMP@/")
                        .expect("fixture root");
                    *path = json!(root.join(relative));
                }
            }
            value
        })
        .collect()
}

fn leak(v: &[String]) -> &'static [&'static str] {
    Box::leak(
        v.iter()
            .map(|s| &*Box::leak(s.clone().into_boxed_str()))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    )
}

fn cap(names: &[String], roots: &[String]) -> Capability {
    Capability {
        harness: "test",
        auth_check_point: AuthCheckPoint::InitEvent,
        auth_concurrency: AuthConcurrency::Unknown,
        credential_delivery: "",
        serving_model_visible: false,
        limit_signals: &[],
        commander_tool_lock: "",
        halts_without_sandbox: None,
        cache_ttl_s: None,
        catalog_cmd: None,
        tested_versions: "",
        required_flags: &[],
        autoupdate_env: &[],
        workspace_rule_names: leak(names),
        workspace_rule_root_names: leak(roots),
        text_chunks: false,
    }
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

fn ver(v: &Value) -> Option<(u64, u64, u64)> {
    v.as_array().map(|a| {
        (
            a[0].as_u64().unwrap(),
            a[1].as_u64().unwrap(),
            a[2].as_u64().unwrap(),
        )
    })
}

fn paths(v: Vec<PathBuf>) -> Value {
    json!(
        v.iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    )
}

fn ours(c: &Value) -> Value {
    let s = |k: &str| c[k].as_str().unwrap();
    match s("op") {
        "lists" => json!({"secret": SECRET_HOME_PATHS, "toolchain": TOOLCHAIN_HOME_PATHS}),
        "parse_version" => json!(parse_version(s("text")).map(|(a, b, c)| vec![a, b, c])),
        "version_in_range" => match version_in_range(ver(&c["version"]), s("spec")) {
            Ok(b) => json!(b),
            Err(_) => json!("error"),
        },
        "version_allowed" => {
            let allowed = strs(&c["allowed"]);
            match version_allowed(
                ver(&c["version"]),
                s("spec"),
                allowed.iter().map(String::as_str),
            ) {
                Ok(b) => json!(b),
                Err(_) => json!("error"),
            }
        }
        "upgrade_required" => json!(is_upgrade_required(s("text"))),
        "flags" => json!(flags_from_help(s("text"), c["loose"].as_bool().unwrap())),
        "commands" => json!(commands_from_help(s("text"))),
        "rule_path" => json!(is_workspace_rule_path(
            &cap(&strs(&c["names"]), &strs(&c["roots"])),
            s("path")
        )),
        "secret_paths" => {
            let skip = strs(&c["skip"]);
            let skip: Vec<&str> = skip.iter().map(String::as_str).collect();
            let extra: Vec<PathBuf> = strs(&c["extra"]).into_iter().map(PathBuf::from).collect();
            paths(home_secret_paths(Path::new(s("home")), &skip, &extra))
        }
        "toolchain_paths" => {
            let denied: Vec<PathBuf> = strs(&c["denied"]).into_iter().map(PathBuf::from).collect();
            paths(home_toolchain_paths(
                Path::new(s("home")),
                s("path_env"),
                &denied,
            ))
        }
        op => panic!("unknown op {op}"),
    }
}

fn help_texts() -> Vec<String> {
    let mut out = Vec::new();
    for dir in ["tests/fixtures/agy", "tests/fixtures/claude"] {
        let mut names: Vec<PathBuf> = std::fs::read_dir(repo_root().join(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().contains("help"))
            .collect();
        names.sort();
        for p in names {
            out.push(std::fs::read_to_string(p).unwrap());
        }
    }
    assert!(out.len() >= 3, "the recorded --help captures are missing");
    out.extend(
        [
            "Usage: x [options]\n\nOptions:\n  -p, --print            print\n  --tools <tools...>     tools\n                         --permission-prompt-tool) or \"none\"\n  -h, --help             help\n",
            "Options:\n  -a\n      --all-long\n  -b, --bee\n          --deep\n",
            "Options:\n\t-x, --ex\tthing\n  --why  because --not-this\n  foo-bar --no\n",
            "Commands:\n  plugin|plugins   manage\n  mcp              servers\n      wrapped line\n  Bad              no\n\nOther:\n  zzz  nope\n",
            "Available subcommands:\n  doctor  check\n  update  update\n",
            "  Commands:\n  notheader  x\n",
            "Options:\r\n  --crlf  yes\r\n  -z, --zed  z\u{2028}  --after-sep  y\n",
            "Options:\n  --ünï  x\n  -é  y\n  x--y  z\n  ---triple  t\n",
            "",
        ]
        .map(String::from),
    );
    out
}

fn cases() -> Vec<Value> {
    let mut c = vec![json!({"op": "lists"})];
    for t in [
        "2.1.336 (Claude Code)",
        "agy 1.5.24",
        "v10.20.30-beta",
        "1.2",
        "",
        "0.0.0",
    ] {
        c.push(json!({"op": "parse_version", "text": t}));
    }
    let versions = [
        json!(null),
        json!([1, 5, 24]),
        json!([1, 6, 0]),
        json!([2, 1, 336]),
        json!([0, 9, 9]),
    ];
    for spec in [
        ">=1.5.24,<1.6",
        "==2.1.336",
        ">2,<=2.1.336",
        "",
        " >= 1 , < 3 ",
        "~1.5",
        ">=1.5.24.1",
        "<1.6,,",
        ">=a",
    ] {
        for v in &versions {
            c.push(json!({"op": "version_in_range", "version": v, "spec": spec}));
            c.push(json!({"op": "version_allowed", "version": v, "spec": spec, "allowed": ["2.1.336", "v0.9.9 build", "junk"]}));
        }
    }
    for t in [
        "This version of agy is no longer supported. Please update to the latest version.",
        "Please update agy to continue",
        "Claude Code 2.1.337 is no longer supported. Please update to continue.",
        "Update required: run claude update",
        "Update required: run `agy upgrade` now",
        "You must upgrade the CLI to continue",
        "Please update your settings.json to continue",
        "A new version of agy is available. Please update to continue.",
        "Claude Code update required to use Opus 5 models",
        "error: upgrade required for this flag",
        "warning: something\nPlease update agy to continue",
        "Your client v1.2.3 no longer supported",
        "CLAUDE CODE IS NO LONGER SUPPORTED",
        "Node 16 is no longer supported",
        "update available\nthis cli is no longer supported",
        "please   upgrade\nto continue",
        "Update required. run claude update",
        "",
    ] {
        c.push(json!({"op": "upgrade_required", "text": t}));
    }
    for h in help_texts() {
        c.push(json!({"op": "flags", "text": h, "loose": false}));
        c.push(json!({"op": "flags", "text": h, "loose": true}));
        c.push(json!({"op": "commands", "text": h}));
    }
    let names = json!(["CLAUDE.md", ".claude"]);
    let roots = json!([".mcp.json", "AGENTS.md"]);
    for p in [
        "CLAUDE.md",
        "docs/claude.md",
        "a/.Claude/settings.json",
        ".mcp.json",
        "sub/.mcp.json",
        "agents.md",
        "x/AGENTS.md",
        "",
        "/",
        "//CLAUDE.md//",
        "src/main.rs",
    ] {
        c.push(json!({"op": "rule_path", "path": p, "names": names, "roots": roots}));
    }
    c
}

/// A home with real dirs and links, for the path helpers.
fn home_cases(tmp: &Path) -> Vec<Value> {
    let home = tmp.join("home");
    for d in [
        ".local/bin",
        ".cargo/bin",
        ".rustup/toolchains",
        "go/bin",
        "tools/bin",
        "secret/bin",
        "real_ssh",
    ] {
        std::fs::create_dir_all(home.join(d)).unwrap();
    }
    let link = |to: &Path, at: &str| std::os::unix::fs::symlink(to, home.join(at)).unwrap();
    link(&home.join("real_ssh"), ".ssh");
    link(&home.join("tools"), ".pyenv");
    // Links whose targets do not exist: absolute with a missing parent, relative, a chain and
    // a loop.
    link(&tmp.join("vault/aws"), ".aws");
    link(Path::new("../kube-later"), ".kube");
    link(Path::new("docker-link"), ".docker");
    link(Path::new("missing-docker"), "docker-link");
    link(Path::new(".netrc"), ".netrc");
    let h = home.to_string_lossy().into_owned();
    let mut c = vec![
        json!({"op": "secret_paths", "home": h, "skip": [], "extra": []}),
        json!({"op": "secret_paths", "home": format!("{h}/./x/.."), "skip": [".claude", ".ssh"], "extra": [format!("{h}/id_ed25519"), format!("{h}/.ssh/key")]}),
        json!({"op": "secret_paths", "home": h, "skip": [], "extra": [format!("{h}/.aws/credentials"), format!("{h}/.kube/../x"), format!("{h}/.netrc/y")]}),
    ];
    let path_env = format!(
        "{h}/tools/bin:/usr/bin::relative/bin:{h}/secret/bin:{h}:{h}/missing:{h}/.local/bin"
    );
    for denied in [
        json!([]),
        json!([format!("{h}/secret")]),
        json!([format!("{h}/.cargo")]),
        json!([h]),
    ] {
        c.push(json!({"op": "toolchain_paths", "home": h, "path_env": path_env, "denied": denied}));
    }
    c
}

fn all_cases(root: &Path) -> Vec<Value> {
    let mut all = cases();
    let direct = root.join("direct");
    let alias = root.join("alias");
    std::fs::create_dir(root.join("target")).unwrap();
    std::os::unix::fs::symlink(root.join("target"), &alias).unwrap();
    all.extend(home_cases(&direct));
    all.extend(home_cases(&alias));
    all
}

#[test]
fn helpers_agree_with_the_reference() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().canonicalize().unwrap();
    let all = all_cases(&real);
    let want = reference(&all, &real, include_str!("parity/answers.jsonl"));
    let mut bad = Vec::new();
    for (c, w) in all.iter().zip(&want) {
        let got = ours(c);
        if &got != w {
            bad.push(format!("{c}\n  reference: {w}\n  rust:      {got}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} of {} cases differ:\n{}",
        bad.len(),
        all.len(),
        bad.join("\n")
    );
}

/// A secret link whose target is made only later: the link and its target are both listed
/// before the target exists, the same as after, as in the reference.
#[test]
fn a_secret_link_lists_its_target_before_the_target_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let target = root.join("vault/aws");
    std::os::unix::fs::symlink(&target, home.join(".aws")).unwrap();
    let case =
        json!({"op": "secret_paths", "home": home.to_string_lossy(), "skip": [], "extra": []});
    // The reference returns the same paths before and after the target exists.
    let want = reference(
        std::slice::from_ref(&case),
        &root,
        include_str!("parity/dangling.jsonl"),
    );
    let before = ours(&case);
    assert_eq!(before, want[0]);
    std::fs::create_dir_all(&target).unwrap();
    let after = ours(&case);
    assert_eq!(after, want[0]);
    assert_eq!(before, after);
    let listed = strs(&before);
    let link = home.join(".aws").to_string_lossy().into_owned();
    let real = target
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        listed.contains(&link) && listed.contains(&real),
        "{listed:?}"
    );
}

/// The one planned difference: a version part too large for `u64` is no version here, while
/// Python's integers have no limit. No CLI prints such a version.
#[test]
fn oversized_version_parts_are_no_version() {
    assert_eq!(parse_version("x 99999999999999999999.1.1 1.2.3"), None);
}
