//! `cargo run -p xtask -- check-workflows`: static checks of `.github/workflows/*.yml` that a
//! reviewer could miss and that GitHub would not report until a run goes wrong.
//!
//! - guard.yml runs on `pull_request_target` only, for PRs into main (`branches: [main]`),
//!   with the types opened, synchronize, reopened, ready_for_review and edited. Retargeting a
//!   stacked PR to main fires `edited`, so the required lane-guard is computed against main.
//! - guard.yml has no `if:` at all: a skipped job or step reports success, even under a
//!   required check's name. It has no `continue-on-error:` either: on a step it turns a
//!   failing check into a green job.
//! - guard.yml fetches the PR head by the SHA the event names
//!   (`github.event.pull_request.head.sha`), never through `refs/pull/`, so a run reports on
//!   exactly the commit it checked.
//! - guard.yml keeps the job named `lane-guard` (the ruleset's required check). No other
//!   workflow has a job of that name, and no other workflow runs on `pull_request_target`
//!   (the repository's Actions policy allows it for guard.yml only).
//! - Every `uses:` names a full 40-hex commit SHA with the release in a trailing comment
//!   (`actions/checkout@<sha> # v7.0.1`).
//! - ci.yml builds the crates without xtask (`cargo check --workspace --exclude xtask`), because
//!   xtask turns on orch-contract's schema feature and Cargo unifies features across the
//!   members it builds. It also keeps the workspace-wide clippy and test steps, the only ones
//!   that compile the contract tests and xtask tests that need that feature. None of these
//!   steps has an `if:` or a `continue-on-error:`, and neither has the lint or test job.
//! - ci.yml's test job runs the Python suite (`scripts/test_parallel.py`). The only `if:` that
//!   step may have reads the output of the `python` step before it, which runs
//!   `xtask python-suite` with no `if:` and no `continue-on-error:` (xtask/src/python_suite.rs).
//! - Every `pip install` installs `.github/requirements-ci.txt` by hash, binary wheels only
//!   (`--require-hashes --only-binary :all: -r .github/requirements-ci.txt`), and that file is
//!   current: every pin of `.github/requirements-ci.in` is in it at the same version, every
//!   package in it has a hash, and it says `--only-binary :all:` itself.
//!
//! Text-based: a small reader for the YAML the workflow files use (block maps and lists, flow
//! lists and maps on one line, block scalars, comments), so no YAML crate joins Cargo.lock. A
//! file outside that subset fails the check instead of passing unread.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The workflow directory of this repository.
pub fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.github/workflows")
}

/// The pins CI's Python tools come from, as a person edits them.
const REQUIREMENTS_IN: &str = ".github/requirements-ci.in";
/// The same pins with every dependency and its hashes, generated from [`REQUIREMENTS_IN`].
const REQUIREMENTS: &str = ".github/requirements-ci.txt";

fn read_repo_file(rel: &str) -> Result<String, String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(rel);
    std::fs::read_to_string(&path).map_err(|e| format!("cannot read {rel}: {e}"))
}

/// Read every workflow file and the CI requirements, and check them. Returns a message for the
/// user.
pub fn run() -> Result<String, String> {
    let files = read_dir(&dir())?;
    let mut problems = check(&files);
    problems.extend(check_requirements(
        &read_repo_file(REQUIREMENTS_IN)?,
        &read_repo_file(REQUIREMENTS)?,
    ));
    if problems.is_empty() {
        return Ok(format!(
            "check-workflows: {} workflow files; lane-guard trigger, fetch by SHA, action pins, CI \
             build steps and hashed pip installs hold",
            files.len()
        ));
    }
    let mut msg = String::new();
    for p in &problems {
        let _ = writeln!(msg, "check-workflows: {p}");
    }
    let _ = write!(
        msg,
        "check-workflows: {} problem(s) in .github/workflows (see xtask/src/workflows.rs)",
        problems.len()
    );
    Err(msg)
}

/// `(file name, text)` of every `*.yml` and `*.yaml` file in `dir`, sorted by name.
pub fn read_dir(dir: &Path) -> Result<Vec<(String, String)>, String> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
            .path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.ends_with(".yml") || name.ends_with(".yaml")) {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        files.push((name.to_string(), text));
    }
    files.sort();
    Ok(files)
}

/// The workflow that posts the required `lane-guard` check.
const GUARD: &str = "guard.yml";
/// The workflow with the required lint and test jobs.
const CI: &str = "ci.yml";
/// The required check's name (ruleset on main).
const REQUIRED_CHECK: &str = "lane-guard";
/// Event types guard.yml must run on. `edited` covers a base change to main.
const GUARD_TYPES: [&str; 5] = [
    "opened",
    "synchronize",
    "reopened",
    "ready_for_review",
    "edited",
];
const HEAD_SHA: &str = "github.event.pull_request.head.sha";
/// The jobs of ci.yml that post required checks (ruleset on main).
const CI_JOBS: [&str; 2] = ["lint", "test"];
/// Commands ci.yml must run, as `(job id, command, why)`. A `run:` line must be the command
/// (runs of blanks count as one), followed at most by [`HARMLESS_WORDS`]; see [`runs`].
const CI_COMMANDS: [(&str, &str, &str); 3] = [
    (
        "lint",
        "cargo clippy --workspace --all-targets --locked -- -D warnings",
        "the workspace-wide build is the only one that compiles the contract tests and xtask \
         tests that need orch-contract's schema feature",
    ),
    (
        "lint",
        "cargo check --workspace --exclude xtask --all-targets --locked",
        "xtask turns on orch-contract's schema feature and Cargo unifies features across the \
         members it builds, so only a build without xtask sees a crate that uses schema-only \
         items (and would fail `cargo build -p <crate>`)",
    ),
    (
        "test",
        "cargo test --workspace --locked",
        "the workspace-wide tests are the only ones that run the contract tests and xtask \
         tests that need orch-contract's schema feature",
    ),
];

/// The step of the test job that runs the frozen Python suite.
const PYTHON_SUITE: &str = "python scripts/test_parallel.py --pytest \"python -m pytest\"";
/// The only condition under which that step may be skipped, and the step that sets it.
const PYTHON_IF: &str = "steps.python.outputs.skip != 'true'";
const PYTHON_DECIDE: &str =
    "cargo run --quiet --locked -p xtask -- python-suite >> \"$GITHUB_OUTPUT\"";

/// Every problem in `files` (`(file name, text)`), as `<file>[ line N]: <what and why>`.
pub fn check(files: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    let (mut saw_guard, mut saw_ci) = (false, false);
    for (name, text) in files {
        saw_guard |= name == GUARD;
        saw_ci |= name == CI;
        let doc = match parse(text) {
            Ok(doc) => doc,
            Err(e) => {
                out.push(format!(
                    "{name}: {e} (check-workflows reads a YAML subset; keep the file inside it)"
                ));
                continue;
            }
        };
        check_pins(name, &doc, &mut out);
        check_pip(name, &doc, &mut out);
        if name == GUARD {
            check_guard(&doc, &mut out);
        } else {
            check_other(name, &doc, &mut out);
        }
        if name == CI {
            check_ci(&doc, &mut out);
        }
    }
    if !saw_guard {
        out.push(format!(
            "{GUARD} is missing: it posts the required '{REQUIRED_CHECK}' check"
        ));
    }
    if !saw_ci {
        out.push(format!(
            "{CI} is missing: it holds the required lint and test jobs"
        ));
    }
    out
}

/// Words a `run:` line may add after a required command. They change what cargo prints, or
/// whether the tests stop at the first failure, never what it builds, checks or runs.
const HARMLESS_WORDS: [&str; 5] = ["--quiet", "-q", "--verbose", "-v", "--no-fail-fast"];

/// Whether `line` (blanks collapsed) runs `command`: the command, then only harmless words,
/// and none at all after a command that passes words on with `--` (to clippy or the tests).
fn runs(line: &str, command: &str) -> bool {
    match line.strip_prefix(command) {
        Some("") => true,
        Some(rest) => {
            rest.starts_with(' ')
                && !command.split(' ').any(|w| w == "--")
                && rest.split_whitespace().all(|w| HARMLESS_WORDS.contains(&w))
        }
        None => false,
    }
}

fn check_ci(doc: &Node, out: &mut Vec<String>) {
    for (job_id, command, why) in CI_COMMANDS {
        let steps = doc
            .get("jobs")
            .and_then(|j| j.get(job_id))
            .and_then(|j| j.get("steps"))
            .map(Node::items)
            .unwrap_or_default();
        let step = steps.iter().find(|step| {
            step.get("run")
                .and_then(Node::text)
                .unwrap_or_default()
                .lines()
                .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
                .any(|l| runs(&l, command))
        });
        match step {
            None => out.push(format!(
                "{CI}: the {job_id} job must run `{command}`: {why}"
            )),
            Some(step) if step.get("if").is_some() => out.push(format!(
                "{CI} line {}: the step that runs `{command}` must not have an `if:`; a skipped \
                 step passes the required {job_id} job",
                step.line()
            )),
            Some(step) if step.get("continue-on-error").is_some() => out.push(format!(
                "{CI} line {}: the step that runs `{command}` must not have \
                 `continue-on-error:`; a failing step would still pass the required {job_id} job",
                step.line()
            )),
            Some(_) => {}
        }
    }
    check_python_suite(doc, out);
    let jobs = doc.get("jobs");
    for job_id in CI_JOBS {
        let job = jobs.and_then(|j| j.get(job_id));
        if let Some(node) = job.and_then(|j| j.get("if")) {
            out.push(format!(
                "{CI} line {}: the required {job_id} job must not have an `if:`; a skipped job \
                 runs none of its steps and reports success",
                node.line()
            ));
        }
        if let Some(node) = job.and_then(|j| j.get("continue-on-error")) {
            out.push(format!(
                "{CI} line {}: the required {job_id} job must not have `continue-on-error:`; \
                 it lets the run pass when the job fails",
                node.line()
            ));
        }
    }
}

/// The Python suite runs in the test job, and is skipped only on `xtask python-suite`'s word.
fn check_python_suite(doc: &Node, out: &mut Vec<String>) {
    let steps = doc
        .get("jobs")
        .and_then(|j| j.get("test"))
        .and_then(|j| j.get("steps"))
        .map(Node::items)
        .unwrap_or_default();
    let is = |step: &Node, command: &str| {
        step.get("run").and_then(Node::text).map(str::trim) == Some(command)
    };
    let Some(at) = steps.iter().position(|s| is(s, PYTHON_SUITE)) else {
        out.push(format!(
            "{CI}: the test job must have a step that runs `{PYTHON_SUITE}` and nothing else"
        ));
        return;
    };
    let suite = steps[at];
    if suite.get("continue-on-error").is_some() {
        out.push(format!(
            "{CI} line {}: no `continue-on-error:` on the Python suite step",
            suite.line()
        ));
    }
    let Some(condition) = suite.get("if") else {
        return;
    };
    if condition.text() != Some(PYTHON_IF) {
        out.push(format!(
            "{CI} line {}: the Python suite step may only have `if: {PYTHON_IF}`",
            condition.line()
        ));
    }
    let decides = steps[..at].iter().any(|s| {
        s.get("id").and_then(Node::text) == Some("python")
            && is(s, PYTHON_DECIDE)
            && s.get("if").is_none()
            && s.get("continue-on-error").is_none()
    });
    if !decides {
        out.push(format!(
            "{CI}: before the Python suite, the test job needs a step `id: python` that runs \
             `{PYTHON_DECIDE}`, without `if:` or `continue-on-error:`"
        ));
    }
}

fn check_guard(doc: &Node, out: &mut Vec<String>) {
    let on = doc.get("on");
    let events = on.map(events).unwrap_or_default();
    if events != ["pull_request_target"] {
        out.push(format!(
            "{GUARD}: `on:` must list pull_request_target and nothing else (found: {})",
            list(&events)
        ));
    }
    let trigger = on.and_then(|n| n.get("pull_request_target"));
    let branches = trigger
        .and_then(|t| t.get("branches"))
        .map(Node::strings)
        .unwrap_or_default();
    if branches != ["main"] {
        out.push(format!(
            "{GUARD}: pull_request_target needs `branches: [main]` (found: {}). The required \
             check must be computed against main; stacked PRs get the advisory job in ci.yml",
            list(&branches)
        ));
    }
    if trigger.and_then(|t| t.get("branches-ignore")).is_some() {
        out.push(format!(
            "{GUARD}: pull_request_target must not have `branches-ignore`"
        ));
    }
    let types = trigger
        .and_then(|t| t.get("types"))
        .map(Node::strings)
        .unwrap_or_default();
    for want in GUARD_TYPES {
        if !types.iter().any(|t| t == want) {
            let why = if want == "edited" {
                "; retargeting a PR to main would not rerun lane-guard"
            } else {
                ""
            };
            out.push(format!(
                "{GUARD}: pull_request_target types lack `{want}`{why}"
            ));
        }
    }
    doc.walk(&mut |key, node| {
        if key == "if" {
            out.push(format!(
                "{GUARD} line {}: no `if:` here: a skipped job or step reports success, even \
                 under the required '{REQUIRED_CHECK}' name",
                node.line()
            ));
        }
        if key == "continue-on-error" {
            out.push(format!(
                "{GUARD} line {}: no `continue-on-error:` here: a failing check would still \
                 report the required '{REQUIRED_CHECK}' as passed",
                node.line()
            ));
        }
    });
    let jobs = doc.get("jobs").map(Node::entries).unwrap_or_default();
    if !jobs
        .iter()
        .any(|(id, job)| job_name(id, job) == REQUIRED_CHECK)
    {
        out.push(format!(
            "{GUARD}: no job named '{REQUIRED_CHECK}', the ruleset's required check"
        ));
    }
    let mut fetches_by_sha = false;
    doc.walk(&mut |_, node| {
        if let Node::Str { text, line, .. } = node
            && text.contains("refs/pull/")
        {
            out.push(format!(
                "{GUARD} line {line}: fetches through refs/pull/, which can move after the event; \
                 fetch {HEAD_SHA} so the run checks the commit it reports on"
            ));
        }
    });
    for (_, job) in &jobs {
        for step in job.get("steps").map(Node::items).unwrap_or_default() {
            let run = step.get("run").and_then(Node::text).unwrap_or_default();
            if run
                .lines()
                .any(|l| l.contains("git fetch") && names(step, l, HEAD_SHA))
            {
                fetches_by_sha = true;
            }
        }
    }
    if !fetches_by_sha {
        out.push(format!(
            "{GUARD}: no step runs `git fetch` on {HEAD_SHA}; the PR head must be fetched by the \
             SHA the event names"
        ));
    }
}

/// Whether `text` (a line of a step's `run`) names `expr`, directly (`${{ expr }}`) or
/// through one of the step's `env` variables (`$VAR` or `${VAR}`).
fn names(step: &Node, text: &str, expr: &str) -> bool {
    if text.contains(expr) {
        return true;
    }
    step.get("env")
        .map(Node::entries)
        .unwrap_or_default()
        .iter()
        .any(|(var, value)| {
            value.text().is_some_and(|v| v.contains(expr))
                && (text.contains(&format!("${var}")) || text.contains(&format!("${{{var}}}")))
        })
}

fn check_other(name: &str, doc: &Node, out: &mut Vec<String>) {
    if doc
        .get("on")
        .map(events)
        .unwrap_or_default()
        .iter()
        .any(|e| e == "pull_request_target")
    {
        out.push(format!(
            "{name}: runs on pull_request_target; the repository's Actions policy allows that \
             event for {GUARD} only"
        ));
    }
    for (id, job) in doc.get("jobs").map(Node::entries).unwrap_or_default() {
        if job_name(id, job).eq_ignore_ascii_case(REQUIRED_CHECK) {
            let line = job.get("name").map_or_else(|| job.line(), Node::line);
            out.push(format!(
                "{name} line {line}: job '{id}' would post a check named '{REQUIRED_CHECK}'; \
                 only {GUARD} may, so give it another name"
            ));
        }
    }
}

fn check_pins(name: &str, doc: &Node, out: &mut Vec<String>) {
    doc.walk(&mut |key, node| {
        if key != "uses" {
            return;
        }
        let Node::Str {
            text,
            comment,
            line,
        } = node
        else {
            out.push(format!(
                "{name} line {}: `uses:` must be a single action reference",
                node.line()
            ));
            return;
        };
        if let Some(problem) = pin_problem(text, comment) {
            out.push(format!("{name} line {line}: `uses: {text}` {problem}"));
        }
    });
}

/// The one way a workflow installs Python packages.
const PIP_INSTALL: &str =
    "python -m pip install --require-hashes --only-binary \":all:\" -r .github/requirements-ci.txt";

fn check_pip(name: &str, doc: &Node, out: &mut Vec<String>) {
    doc.walk(&mut |key, node| {
        if key != "run" {
            return;
        }
        let Node::Str { text, line, .. } = node else {
            return;
        };
        for command in text.lines() {
            if let Some(problem) = pip_problem(command) {
                out.push(format!(
                    "{name} line {line}: `{}` {problem}; write `{PIP_INSTALL}`",
                    command.trim()
                ));
            }
        }
    });
}

/// Why a shell line that runs `pip install` does not install the hashed lock file, or `None`
/// (also for lines that do not install with pip).
fn pip_problem(command: &str) -> Option<&'static str> {
    let words: Vec<&str> = command
        .split_whitespace()
        .map(|w| w.trim_matches(['"', '\'']))
        .collect();
    let installs = words
        .windows(2)
        .any(|w| matches!(w[0], "pip" | "pip3") && w[1] == "install");
    if !installs {
        return None;
    }
    let has = |a: &str, b: &str| {
        words.windows(2).any(|w| w[0] == a && w[1] == b)
            || words.contains(&format!("{a}={b}").as_str())
    };
    if !words.contains(&"--require-hashes") {
        Some("installs without --require-hashes")
    } else if !has("--only-binary", ":all:") {
        Some("may build a source distribution (no --only-binary :all:)")
    } else if !has("-r", REQUIREMENTS) && !has("--requirement", REQUIREMENTS) {
        Some("installs something other than .github/requirements-ci.txt")
    } else {
        None
    }
}

/// Problems with the CI requirements: `in_text` is [`REQUIREMENTS_IN`], `txt` is
/// [`REQUIREMENTS`].
pub fn check_requirements(in_text: &str, txt: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pins = Vec::new();
    for (i, line) in in_text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        match line.split_once("==") {
            Some((name, version)) if !name.trim().is_empty() && !version.trim().is_empty() => {
                pins.push((package(name), version.trim().to_string()));
            }
            _ => out.push(format!(
                "{REQUIREMENTS_IN} line {}: `{line}` must pin one exact version (`name==x.y.z`)",
                i + 1
            )),
        }
    }
    // Packages of the generated file: `name==version [; marker] \` starts one, and the
    // `--hash=sha256:<64 hex>` lines below it belong to it.
    let mut locked: Vec<(String, String, usize)> = Vec::new();
    let mut only_binary = false;
    for line in txt.lines() {
        let t = line.trim();
        if t.split_whitespace().collect::<Vec<_>>() == ["--only-binary", ":all:"] {
            only_binary = true;
        }
        if let Some(hash) = t.strip_prefix("--hash=sha256:") {
            let hash = hash.trim_end_matches('\\').trim();
            if let Some(last) = locked.last_mut()
                && hash.len() == 64
                && is_lower_hex(hash)
            {
                last.2 += 1;
            }
            continue;
        }
        if line.starts_with([' ', '#', '-']) || t.is_empty() {
            continue;
        }
        let spec = t.split([';', ' ', '\\']).next().unwrap_or_default();
        if let Some((name, version)) = spec.split_once("==") {
            locked.push((package(name), version.to_string(), 0));
        } else {
            out.push(format!(
                "{REQUIREMENTS}: `{t}` is not an exact pin; regenerate the file with the command at \
                 its top"
            ));
        }
    }
    if !only_binary {
        out.push(format!(
            "{REQUIREMENTS}: lacks the line `--only-binary :all:`; regenerate it with \
             --emit-build-options (the command at its top)"
        ));
    }
    for (name, version, hashes) in &locked {
        if *hashes == 0 {
            out.push(format!(
                "{REQUIREMENTS}: {name}=={version} has no --hash; regenerate the file with \
                 --generate-hashes (the command at its top)"
            ));
        }
    }
    for (name, version) in &pins {
        match locked.iter().find(|(n, _, _)| n == name) {
            Some((_, v, _)) if v == version => {}
            Some((_, v, _)) => out.push(format!(
                "{REQUIREMENTS} has {name}=={v}, but {REQUIREMENTS_IN} pins {version}: regenerate \
                 it with the command at its top"
            )),
            None => out.push(format!(
                "{REQUIREMENTS} lacks {name}, which {REQUIREMENTS_IN} pins: regenerate it with the \
                 command at its top"
            )),
        }
    }
    out
}

/// A package name in its normalized form (PEP 503: case and `-_.` do not matter).
fn package(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace(['_', '.'], "-")
}

/// Why a `uses:` value (with its trailing comment) is not an acceptable pin, or `None`.
fn pin_problem(uses: &str, comment: &str) -> Option<String> {
    if uses.starts_with("./") {
        return None; // an action in this repository, pinned by the commit itself
    }
    if let Some(image) = uses.strip_prefix("docker://") {
        let digest = image.rsplit_once("@sha256:").map(|(_, d)| d);
        return match digest {
            Some(d) if d.len() == 64 && is_lower_hex(d) => None,
            _ => {
                Some("is not pinned to an image digest (`docker://<image>@sha256:<64 hex>`)".into())
            }
        };
    }
    let Some((action, sha)) = uses.rsplit_once('@') else {
        return Some("names no version: pin it to a commit SHA".into());
    };
    if action.is_empty() || sha.len() != 40 || !is_lower_hex(sha) {
        return Some(format!(
            "is not pinned to a full commit SHA: write `{action}@<40-hex commit> # <release>`, \
             the commit the release tag points to"
        ));
    }
    let release = comment.split_whitespace().next().unwrap_or_default();
    let mut chars = release.chars();
    if !(chars.next() == Some('v') && chars.next().is_some_and(|c| c.is_ascii_digit())) {
        return Some(
            "needs the release it pins in a trailing comment (`# v7.0.1`), so a person or an update \
             tool can bump it"
                .into(),
        );
    }
    None
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The check name a job posts: its `name:`, or its id when it has none.
fn job_name<'a>(id: &'a str, job: &'a Node) -> &'a str {
    job.get("name").and_then(Node::text).unwrap_or(id).trim()
}

/// The event names of an `on:` value (a string, a list, or a map of event to filters).
fn events(on: &Node) -> Vec<String> {
    match on {
        Node::Map(entries) => entries.iter().map(|(k, _)| k.clone()).collect(),
        other => other.strings(),
    }
}

fn list(items: &[String]) -> String {
    if items.is_empty() {
        "nothing".into()
    } else {
        format!("[{}]", items.join(", "))
    }
}

// --------------------------------------------------------------------------- YAML subset

/// A YAML value: a block or flow map (keys in file order), a list, or a scalar with the
/// comment that trailed it on its line (the release of a pinned action).
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Map(Vec<(String, Node)>),
    Seq(Vec<Node>),
    Str {
        text: String,
        comment: String,
        line: usize,
    },
}

impl Node {
    fn get(&self, key: &str) -> Option<&Node> {
        match self {
            Node::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn entries(&self) -> Vec<(&str, &Node)> {
        match self {
            Node::Map(entries) => entries.iter().map(|(k, v)| (k.as_str(), v)).collect(),
            _ => Vec::new(),
        }
    }

    fn items(&self) -> Vec<&Node> {
        match self {
            Node::Seq(items) => items.iter().collect(),
            _ => Vec::new(),
        }
    }

    fn text(&self) -> Option<&str> {
        match self {
            Node::Str { text, .. } => Some(text),
            _ => None,
        }
    }

    /// A list of scalars as strings; a single scalar as a one-item list.
    fn strings(&self) -> Vec<String> {
        match self {
            Node::Seq(items) => items
                .iter()
                .filter_map(|n| n.text())
                .map(String::from)
                .collect(),
            Node::Str { text, .. } => vec![text.clone()],
            Node::Map(_) => Vec::new(),
        }
    }

    /// The first line of this value (0 for an empty collection).
    fn line(&self) -> usize {
        match self {
            Node::Str { line, .. } => *line,
            Node::Map(entries) => entries.first().map_or(0, |(_, v)| v.line()),
            Node::Seq(items) => items.first().map_or(0, Node::line),
        }
    }

    /// Call `f(key, value)` once for every map entry at any depth and `f("", item)` for every
    /// list item, in file order.
    fn walk<'a>(&'a self, f: &mut dyn FnMut(&'a str, &'a Node)) {
        match self {
            Node::Map(entries) => {
                for (k, v) in entries {
                    f(k, v);
                    v.walk(f);
                }
            }
            Node::Seq(items) => {
                for item in items {
                    f("", item);
                    item.walk(f);
                }
            }
            Node::Str { .. } => {}
        }
    }
}

/// One logical line: its indentation, its text without the trailing comment, the comment, and
/// the content of the block scalar (`|`, `>-`, ...) it opens, if any.
#[derive(Debug, Clone)]
struct Line {
    no: usize,
    indent: usize,
    text: String,
    comment: String,
    block: Option<String>,
}

/// Parse a workflow file into a [`Node`]. Errors name the line.
pub fn parse(text: &str) -> Result<Node, String> {
    let lines = lines(text)?;
    if lines.is_empty() {
        return Ok(Node::Map(Vec::new()));
    }
    let mut p = Parser { lines, i: 0 };
    let indent = p.lines[0].indent;
    let node = p.node(indent)?;
    if let Some(l) = p.lines.get(p.i) {
        return Err(format!("line {}: unexpected indentation", l.no));
    }
    Ok(node)
}

fn lines(text: &str) -> Result<Vec<Line>, String> {
    let raw: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let no = i + 1;
        let l = raw[i];
        i += 1;
        let indent = l.len() - l.trim_start_matches(' ').len();
        let rest = &l[indent..];
        if rest.starts_with('\t') {
            return Err(format!("line {no}: tab indentation"));
        }
        if rest.trim().is_empty() || rest.starts_with('#') || rest.trim_end() == "---" {
            continue;
        }
        let (body, comment) = split_comment(rest);
        let body = body.trim_end();
        // Where the key of this line starts: after any `- ` list markers.
        let mut key_col = indent;
        let mut inner = body;
        while let Some(r) = inner.strip_prefix('-')
            && (r.is_empty() || r.starts_with(' '))
        {
            let r2 = r.trim_start();
            key_col += inner.len() - r2.len();
            inner = r2;
        }
        let value = match split_key(inner) {
            Some((_, v)) => v,
            None => inner,
        };
        let block = if is_block_indicator(value) {
            let mut content = Vec::new();
            while i < raw.len() {
                let c = raw[i];
                let c_indent = c.len() - c.trim_start_matches(' ').len();
                if !c.trim().is_empty() && c_indent <= key_col {
                    break;
                }
                content.push(c);
                i += 1;
            }
            while content.last().is_some_and(|c| c.trim().is_empty()) {
                content.pop();
            }
            let strip = content
                .iter()
                .filter(|c| !c.trim().is_empty())
                .map(|c| c.len() - c.trim_start_matches(' ').len())
                .min()
                .unwrap_or(0);
            let joined: Vec<&str> = content
                .iter()
                .map(|c| if c.len() >= strip { &c[strip..] } else { "" })
                .collect();
            Some(joined.join("\n"))
        } else {
            None
        };
        out.push(Line {
            no,
            indent,
            text: body.to_string(),
            comment: comment.trim().to_string(),
            block,
        });
    }
    Ok(out)
}

fn is_block_indicator(v: &str) -> bool {
    let mut chars = v.chars();
    matches!(chars.next(), Some('|' | '>'))
        && chars.all(|c| c == '-' || c == '+' || c.is_ascii_digit())
}

/// Split a line into its content and its comment. As in YAML, `#` starts a comment at the
/// line start or after whitespace, and quotes only count where a value starts (a plain scalar
/// such as `echo "a # b"` ends at ` #`).
fn split_comment(s: &str) -> (&str, &str) {
    let mut quote: Option<char> = None;
    let mut prev: Option<char> = None; // the last non-blank character outside quotes
    let mut after_blank = true;
    for (i, c) in s.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
                prev = Some(c);
                after_blank = false;
            }
            continue;
        }
        match c {
            '#' if after_blank => return (&s[..i], &s[i + 1..]),
            '"' | '\'' if matches!(prev, None | Some(':' | '-' | '[' | '{' | ',')) => {
                quote = Some(c);
            }
            _ => {}
        }
        after_blank = c == ' ' || c == '\t';
        if !after_blank {
            prev = Some(c);
        }
    }
    (s, "")
}

/// `key: value` or `key:`; `None` for a plain scalar, a quoted string or a flow collection.
fn split_key(s: &str) -> Option<(String, &str)> {
    if s.starts_with(['[', '{', '"', '\'']) {
        return None;
    }
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' && (i + 1 == bytes.len() || bytes[i + 1] == b' ') {
            let key = s[..i].trim();
            if key.is_empty() {
                return None;
            }
            return Some((key.to_string(), s[i + 1..].trim()));
        }
    }
    None
}

fn is_item(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

struct Parser {
    lines: Vec<Line>,
    i: usize,
}

impl Parser {
    fn node(&mut self, indent: usize) -> Result<Node, String> {
        if is_item(&self.lines[self.i].text) {
            self.seq(indent)
        } else if split_key(&self.lines[self.i].text).is_some() {
            self.map(indent)
        } else {
            let line = self.lines[self.i].clone();
            self.i += 1;
            scalar(&line.text, &line)
        }
    }

    fn seq(&mut self, indent: usize) -> Result<Node, String> {
        let mut items = Vec::new();
        while let Some(line) = self.lines.get(self.i) {
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(format!("line {}: unexpected indentation", line.no));
            }
            if !is_item(&line.text) {
                break;
            }
            let rest = line.text[1..].trim_start();
            let col = indent + (line.text.len() - rest.len());
            if rest.is_empty() && line.block.is_none() {
                self.i += 1;
                match self.lines.get(self.i) {
                    Some(next) if next.indent > indent => {
                        let at = next.indent;
                        items.push(self.node(at)?);
                    }
                    _ => items.push(empty(line.no)),
                }
            } else if split_key(rest).is_some() || is_item(rest) {
                // The item holds a map (or a nested list) that starts on this line: read the
                // rest of the line as the first line of that block, at the column it starts.
                let rest = rest.to_string();
                let line = &mut self.lines[self.i];
                line.indent = col;
                line.text = rest;
                items.push(self.node(col)?);
            } else {
                let line = line.clone();
                self.i += 1;
                items.push(scalar(rest, &line)?);
            }
        }
        Ok(Node::Seq(items))
    }

    fn map(&mut self, indent: usize) -> Result<Node, String> {
        let mut entries: Vec<(String, Node)> = Vec::new();
        while let Some(line) = self.lines.get(self.i) {
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(format!("line {}: unexpected indentation", line.no));
            }
            if is_item(&line.text) {
                return Err(format!(
                    "line {}: a list item where a `key:` was expected",
                    line.no
                ));
            }
            let line = line.clone();
            let Some((key, value)) = split_key(&line.text) else {
                return Err(format!("line {}: expected `key: value`", line.no));
            };
            if entries.iter().any(|(k, _)| *k == key) {
                return Err(format!("line {}: duplicate key `{key}`", line.no));
            }
            self.i += 1;
            let node = if line.block.is_some() || !value.is_empty() {
                scalar(value, &line)?
            } else {
                match self.lines.get(self.i) {
                    Some(next)
                        if next.indent > indent
                            || (next.indent == indent && is_item(&next.text)) =>
                    {
                        let at = next.indent;
                        self.node(at)?
                    }
                    _ => empty(line.no),
                }
            };
            entries.push((key, node));
        }
        Ok(Node::Map(entries))
    }
}

fn empty(line: usize) -> Node {
    Node::Str {
        text: String::new(),
        comment: String::new(),
        line,
    }
}

/// A scalar or one-line flow collection (`[a, b]`, `{ k: v }`) on `line`.
fn scalar(value: &str, line: &Line) -> Result<Node, String> {
    if let Some(block) = &line.block {
        return Ok(Node::Str {
            text: block.clone(),
            comment: line.comment.clone(),
            line: line.no,
        });
    }
    let v = value.trim();
    if let Some(inner) = v.strip_prefix('[') {
        let inner = inner
            .strip_suffix(']')
            .ok_or_else(|| format!("line {}: a flow list must close on its line", line.no))?;
        let items = split_flow(inner)
            .into_iter()
            .map(|item| scalar(item, &plain(line)))
            .collect::<Result<_, _>>()?;
        return Ok(Node::Seq(items));
    }
    if let Some(inner) = v.strip_prefix('{') {
        let inner = inner
            .strip_suffix('}')
            .ok_or_else(|| format!("line {}: a flow map must close on its line", line.no))?;
        let mut entries = Vec::new();
        for item in split_flow(inner) {
            let (k, val) = split_key(item)
                .ok_or_else(|| format!("line {}: `{item}` is not `key: value`", line.no))?;
            entries.push((k, scalar(val, &plain(line))?));
        }
        return Ok(Node::Map(entries));
    }
    Ok(Node::Str {
        text: unquote(v),
        comment: line.comment.clone(),
        line: line.no,
    })
}

/// The same line without its comment and block, for the items of a flow collection.
fn plain(line: &Line) -> Line {
    Line {
        comment: String::new(),
        block: None,
        ..line.clone()
    }
}

/// Split the inside of a flow collection at top-level commas.
fn split_flow(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut quote, mut start) = (0usize, None::<char>, 0);
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '[' | '{') => depth += 1,
            (None, ']' | '}') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = s[start..].trim();
    if !last.is_empty() {
        out.push(last);
    }
    out
}

fn unquote(v: &str) -> String {
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        v[1..v.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        v[1..v.len() - 1].replace("''", "'")
    } else {
        v.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A guard.yml and ci.yml that pass, for the tests to break one property at a time.
    const GUARD_OK: &str = r#"# header
name: guard

on:
  pull_request_target:
    branches: [main]
    types: [opened, synchronize, reopened, ready_for_review, edited]

jobs:
  lane-guard:
    name: lane-guard
    runs-on: ubuntu-latest
    steps:
      - name: Check out the base commit
        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          ref: ${{ github.event.pull_request.base.sha }}
      - name: Fetch the PR head
        env:
          HEAD_SHA: ${{ github.event.pull_request.head.sha }}
        run: |
          git fetch --no-tags origin "$HEAD_SHA"
          git update-ref refs/remotes/pr/head "$HEAD_SHA"
      - run: >-
          python3 scripts/lane_guard.py cross-imports --rev refs/remotes/pr/head
"#;

    const CI_OK: &str = r#"name: ci
on:
  pull_request:
  push:
    branches: [main]
jobs:
  lint:
    name: lint
    runs-on: ubuntu-latest
    steps:
      - uses: actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0 # v7.1.0
        with:
          python-version: "3.12"
      - run: python -m pip install --require-hashes --only-binary ":all:" -r .github/requirements-ci.txt
      - run: cargo fmt --all --check
      - run: cargo clippy --workspace --all-targets --locked -- -D warnings
      - run: cargo check --workspace --exclude xtask --all-targets --locked
  test:
    strategy:
      matrix:
        include:
          - { os: ubuntu-latest, python: "3.12" }
    steps:
      - uses: ./.github/actions/local
      - run: |
          cargo --version
          cargo test   --workspace --locked
      - id: python
        run: cargo run --quiet --locked -p xtask -- python-suite >> "$GITHUB_OUTPUT"
      - if: steps.python.outputs.skip != 'true'
        run: python scripts/test_parallel.py --pytest "python -m pytest"
  stacked:
    if: github.event_name == 'pull_request' && github.base_ref != 'main'
    name: lane-guard (stacked, advisory)
    steps:
      - run: "echo no # comment here" # but here
      - run: echo "plain # ends the scalar here"
"#;

    fn problems(guard: &str, ci: &str) -> Vec<String> {
        check(&[
            ("ci.yml".to_string(), ci.to_string()),
            ("guard.yml".to_string(), guard.to_string()),
        ])
    }

    fn assert_caught(guard: &str, ci: &str, needle: &str) {
        let p = problems(guard, ci);
        assert!(
            p.iter().any(|m| m.contains(needle)),
            "expected a problem containing {needle:?}, got {p:#?}"
        );
    }

    #[test]
    fn the_committed_workflows_pass() {
        let files = read_dir(&dir()).expect(".github/workflows is readable");
        let p = check(&files);
        assert!(p.is_empty(), "check-workflows fails: {p:#?}");
    }

    #[test]
    fn the_reference_files_pass() {
        assert_eq!(problems(GUARD_OK, CI_OK), Vec::<String>::new());
    }

    #[test]
    fn the_reader_keeps_structure_comments_and_block_scalars() {
        let doc = parse(GUARD_OK).unwrap();
        let trigger = doc.get("on").unwrap().get("pull_request_target").unwrap();
        assert_eq!(trigger.get("branches").unwrap().strings(), ["main"]);
        assert_eq!(trigger.get("types").unwrap().strings().len(), 5);
        let steps = doc
            .get("jobs")
            .unwrap()
            .get("lane-guard")
            .unwrap()
            .get("steps")
            .unwrap();
        let steps = steps.items();
        assert_eq!(steps.len(), 3);
        let Node::Str {
            text,
            comment,
            line,
        } = steps[0].get("uses").unwrap()
        else {
            panic!("uses is a scalar");
        };
        assert_eq!(
            text,
            "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
        );
        assert_eq!(comment, "v7.0.1");
        assert_eq!(*line, 15);
        assert_eq!(
            steps[1].get("run").unwrap().text().unwrap(),
            "git fetch --no-tags origin \"$HEAD_SHA\"\ngit update-ref refs/remotes/pr/head \"$HEAD_SHA\""
        );
        assert_eq!(
            steps[1]
                .get("env")
                .unwrap()
                .get("HEAD_SHA")
                .unwrap()
                .text()
                .unwrap(),
            "${{ github.event.pull_request.head.sha }}"
        );
        let ci = parse(CI_OK).unwrap();
        let include = ci
            .get("jobs")
            .unwrap()
            .get("test")
            .unwrap()
            .get("strategy")
            .unwrap();
        let row = &include
            .get("matrix")
            .unwrap()
            .get("include")
            .unwrap()
            .items()[0];
        assert_eq!(row.get("python").unwrap().text(), Some("3.12"));
        let steps = ci
            .get("jobs")
            .unwrap()
            .get("stacked")
            .unwrap()
            .get("steps")
            .unwrap();
        let echo = steps.items();
        assert_eq!(
            echo[0].get("run").unwrap().text(),
            Some("echo no # comment here")
        );
        let Node::Str { text, comment, .. } = echo[1].get("run").unwrap() else {
            panic!("run is a scalar");
        };
        assert_eq!(
            (text.as_str(), comment.as_str()),
            ("echo \"plain", "ends the scalar here\"")
        );
        assert_eq!(
            ci.get("on").unwrap().get("pull_request").unwrap().text(),
            Some("")
        );
    }

    #[test]
    fn a_file_outside_the_subset_fails_instead_of_passing_unread() {
        let multi_line_flow = GUARD_OK.replace(
            "types: [opened, synchronize, reopened, ready_for_review, edited]",
            "types: [opened, synchronize,\n      reopened, ready_for_review, edited]",
        );
        assert_caught(
            &multi_line_flow,
            CI_OK,
            "guard.yml: line 7: a flow list must close on its line",
        );
        let duplicate = GUARD_OK.replace("name: guard\n", "name: guard\nname: again\n");
        assert_caught(&duplicate, CI_OK, "duplicate key `name`");
        let tab = CI_OK.replace("  lint:", "\tlint:");
        assert_caught(GUARD_OK, &tab, "ci.yml: line 7: tab indentation");
    }

    #[test]
    fn the_guard_must_run_for_prs_into_main_only() {
        let no_filter = GUARD_OK.replace("    branches: [main]\n", "");
        assert_caught(
            &no_filter,
            CI_OK,
            "needs `branches: [main]` (found: nothing)",
        );
        let wider = GUARD_OK.replace("branches: [main]", "branches: [main, 'c/**']");
        assert_caught(&wider, CI_OK, "(found: [main, c/**])");
        let ignore = GUARD_OK.replace(
            "    branches: [main]\n",
            "    branches: [main]\n    branches-ignore: [x]\n",
        );
        assert_caught(&ignore, CI_OK, "must not have `branches-ignore`");
        let block_list = GUARD_OK.replace("branches: [main]", "branches:\n      - main");
        assert_eq!(problems(&block_list, CI_OK), Vec::<String>::new());
    }

    #[test]
    fn the_guard_must_rerun_on_edited_and_keep_the_other_types() {
        let main_today = GUARD_OK.replace(", edited]", "]");
        assert_caught(
            &main_today,
            CI_OK,
            "types lack `edited`; retargeting a PR to main would not rerun lane-guard",
        );
        let no_sync = GUARD_OK.replace("synchronize, ", "");
        assert_caught(&no_sync, CI_OK, "types lack `synchronize`");
    }

    #[test]
    fn the_guard_runs_on_pull_request_target_and_nothing_else() {
        let extra = GUARD_OK.replace("on:\n", "on:\n  pull_request:\n");
        assert_caught(
            &extra,
            CI_OK,
            "must list pull_request_target and nothing else (found: [pull_request, pull_request_target])",
        );
    }

    #[test]
    fn the_guard_has_no_if_anywhere() {
        let job_if = GUARD_OK.replace(
            "    runs-on: ubuntu-latest\n",
            "    runs-on: ubuntu-latest\n    if: github.event.action != 'edited'\n",
        );
        assert_caught(&job_if, CI_OK, "guard.yml line 13: no `if:` here");
        let step_if = GUARD_OK.replace(
            "      - name: Fetch the PR head\n",
            "      - if: always()\n        name: Fetch the PR head\n",
        );
        assert_caught(&step_if, CI_OK, "guard.yml line 18: no `if:` here");
        // A shell `if` inside a run block is not a key.
        let shell_if = GUARD_OK.replace(
            "          git update-ref",
            "          if: true; then :; fi\n          git update-ref",
        );
        assert_eq!(problems(&shell_if, CI_OK), Vec::<String>::new());
    }

    #[test]
    fn the_guard_has_no_continue_on_error_anywhere() {
        let job = GUARD_OK.replace(
            "    runs-on: ubuntu-latest\n",
            "    runs-on: ubuntu-latest\n    continue-on-error: true\n",
        );
        assert_caught(
            &job,
            CI_OK,
            "guard.yml line 13: no `continue-on-error:` here",
        );
        let step = GUARD_OK.replace(
            "      - run: >-\n",
            "      - continue-on-error: true\n        run: >-\n",
        );
        assert_caught(
            &step,
            CI_OK,
            "guard.yml line 24: no `continue-on-error:` here",
        );
        // Even `false` is refused: the key has no business in the required check.
        let off = GUARD_OK.replace(
            "    runs-on: ubuntu-latest\n",
            "    runs-on: ubuntu-latest\n    continue-on-error: false\n",
        );
        assert_caught(&off, CI_OK, "no `continue-on-error:` here");
    }

    #[test]
    fn the_guard_fetches_the_head_by_the_event_sha() {
        let main_today = GUARD_OK.replace(
            "        env:\n          HEAD_SHA: ${{ github.event.pull_request.head.sha }}\n        run: |\n          git fetch --no-tags origin \"$HEAD_SHA\"\n",
            "        run: |\n          git fetch --no-tags origin \"+refs/pull/${{ github.event.pull_request.number }}/head:refs/remotes/pr/head\"\n",
        );
        assert_ne!(main_today, GUARD_OK);
        assert_caught(
            &main_today,
            CI_OK,
            "guard.yml line 19: fetches through refs/pull/",
        );
        let once = problems(&main_today, CI_OK);
        assert_eq!(
            once.iter().filter(|m| m.contains("refs/pull/")).count(),
            1,
            "{once:#?}"
        );
        assert_caught(
            &main_today,
            CI_OK,
            "no step runs `git fetch` on github.event.pull_request.head.sha",
        );
        let direct = GUARD_OK.replace(
            "git fetch --no-tags origin \"$HEAD_SHA\"",
            "git fetch --no-tags origin \"${{ github.event.pull_request.head.sha }}\"",
        );
        assert_eq!(problems(&direct, CI_OK), Vec::<String>::new());
        let unused_env = GUARD_OK.replace(
            "git fetch --no-tags origin \"$HEAD_SHA\"",
            "git fetch --no-tags origin main",
        );
        assert_caught(&unused_env, CI_OK, "no step runs `git fetch`");
    }

    #[test]
    fn only_the_guard_posts_lane_guard_or_runs_on_pull_request_target() {
        let renamed = GUARD_OK.replace("    name: lane-guard\n", "    name: lanes\n");
        assert_caught(&renamed, CI_OK, "guard.yml: no job named 'lane-guard'");
        let id_only = GUARD_OK.replace("    name: lane-guard\n", "");
        assert_eq!(problems(&id_only, CI_OK), Vec::<String>::new());
        let impostor = CI_OK.replace("name: lane-guard (stacked, advisory)", "name: lane-guard");
        assert_caught(
            GUARD_OK,
            &impostor,
            "ci.yml line 34: job 'stacked' would post a check named 'lane-guard'",
        );
        let by_id = CI_OK.replace("  lint:\n    name: lint\n", "  lane-guard:\n");
        assert_caught(
            GUARD_OK,
            &by_id,
            "job 'lane-guard' would post a check named 'lane-guard'",
        );
        let target = CI_OK.replace("  pull_request:\n", "  pull_request_target:\n");
        assert_caught(GUARD_OK, &target, "ci.yml: runs on pull_request_target");
        let missing = check(&[("ci.yml".into(), CI_OK.into())]);
        assert!(
            missing.iter().any(|m| m.contains("guard.yml is missing")),
            "{missing:#?}"
        );
        let missing = check(&[("guard.yml".into(), GUARD_OK.into())]);
        assert!(
            missing.iter().any(|m| m.contains("ci.yml is missing")),
            "{missing:#?}"
        );
        let unreadable = problems("on: [", CI_OK);
        assert!(
            !unreadable.iter().any(|m| m.contains("missing")),
            "{unreadable:#?}"
        );
        assert!(
            unreadable.iter().any(|m| m.contains("guard.yml: line 1")),
            "{unreadable:#?}"
        );
    }

    #[test]
    fn every_action_is_pinned_to_a_commit_sha_with_its_release() {
        let tag = CI_OK.replace(
            "actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0 # v7.1.0",
            "actions/setup-python@v7",
        );
        assert_caught(
            GUARD_OK,
            &tag,
            "ci.yml line 11: `uses: actions/setup-python@v7` is not pinned to a full commit SHA",
        );
        let short = GUARD_OK.replace(
            "3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1",
            "3d3c42e # v7.0.1",
        );
        assert_caught(
            &short,
            CI_OK,
            "guard.yml line 15: `uses: actions/checkout@3d3c42e` is not pinned",
        );
        let upper = GUARD_OK.replace(
            "3d3c42e5aac5ba805825da76410c181273ba90b1",
            "3D3C42E5AAC5BA805825DA76410C181273BA90B1",
        );
        assert_caught(&upper, CI_OK, "is not pinned to a full commit SHA");
        let no_release = GUARD_OK.replace(" # v7.0.1", "");
        assert_caught(
            &no_release,
            CI_OK,
            "needs the release it pins in a trailing comment",
        );
        let no_version = CI_OK.replace("@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0", "");
        assert_caught(GUARD_OK, &no_version, "names no version");
        let docker = CI_OK.replace("./.github/actions/local", "docker://alpine:3");
        assert_caught(GUARD_OK, &docker, "is not pinned to an image digest");
        let digest = CI_OK.replace(
            "./.github/actions/local",
            &format!("docker://alpine@sha256:{}", "a".repeat(64)),
        );
        assert_eq!(problems(GUARD_OK, &digest), Vec::<String>::new());
    }

    #[test]
    fn the_required_ci_jobs_and_build_steps_have_no_if_or_continue_on_error() {
        // On the step, continue-on-error turns a failing build into a green lint job.
        let step = CI_OK.replace(
            "      - run: cargo check --workspace --exclude xtask --all-targets --locked\n",
            "      - continue-on-error: true\n        run: cargo check --workspace --exclude xtask --all-targets --locked\n",
        );
        assert_caught(
            GUARD_OK,
            &step,
            "the step that runs `cargo check --workspace --exclude xtask --all-targets --locked` must not have `continue-on-error:`",
        );
        // On the job, `if:` skips every step, and a skipped lint job reports success.
        let job_if = CI_OK.replace(
            "    name: lint\n",
            "    name: lint\n    if: github.event_name == 'push'\n",
        );
        assert_caught(
            GUARD_OK,
            &job_if,
            "ci.yml line 9: the required lint job must not have an `if:`",
        );
        let job_continue = CI_OK.replace(
            "    steps:\n      - uses: ./.github/actions/local\n",
            "    continue-on-error: true\n    steps:\n      - uses: ./.github/actions/local\n",
        );
        assert_caught(
            GUARD_OK,
            &job_continue,
            "the required test job must not have `continue-on-error:`",
        );
    }

    #[test]
    fn the_python_suite_is_skipped_only_on_the_word_of_xtask() {
        let always = CI_OK.replace(
            "      - if: steps.python.outputs.skip != 'true'\n        run:",
            "      - run:",
        );
        assert_ne!(always, CI_OK);
        assert_eq!(problems(GUARD_OK, &always), Vec::<String>::new());
        for (from, to, needle) in [
            (
                "scripts/test_parallel.py",
                "scripts/other.py",
                "must have a step that runs",
            ),
            (
                "\"python -m pytest\"\n",
                "\"python -m pytest\" tests/e2e\n",
                "must have a step that runs",
            ),
            ("skip != 'true'", "skip == 'false'", "may only have `if:"),
            (
                "steps.python.outputs.skip != 'true'",
                "github.event_name == 'push'",
                "may only have `if:",
            ),
            (
                "      - id: python\n",
                "      - id: other\n",
                "needs a step `id: python`",
            ),
            (
                "      - id: python\n",
                "      - id: python\n        if: always()\n",
                "needs a step `id: python`",
            ),
            (
                "      - id: python\n",
                "      - id: python\n        continue-on-error: true\n",
                "needs a step `id: python`",
            ),
            (
                "-- python-suite >>",
                "-- python-suite; echo skip=true >>",
                "needs a step `id: python`",
            ),
            (
                "      - if: steps.python.outputs.skip != 'true'\n",
                "      - if: steps.python.outputs.skip != 'true'\n        continue-on-error: true\n",
                "no `continue-on-error:` on the Python suite step",
            ),
        ] {
            let broken = CI_OK.replace(from, to);
            assert_ne!(broken, CI_OK, "{to}");
            assert_caught(GUARD_OK, &broken, needle);
        }
    }

    #[test]
    fn ci_builds_without_xtask_and_keeps_the_workspace_wide_steps() {
        let no_exclude = CI_OK.replace(
            "      - run: cargo check --workspace --exclude xtask --all-targets --locked\n",
            "",
        );
        assert_caught(
            GUARD_OK,
            &no_exclude,
            "ci.yml: the lint job must run `cargo check --workspace --exclude xtask --all-targets --locked`",
        );
        // Replacing the workspace-wide clippy instead of adding a step drops the schema tests.
        let replaced = CI_OK.replace(
            "cargo clippy --workspace --all-targets --locked -- -D warnings",
            "cargo clippy --workspace --exclude xtask --all-targets --locked -- -D warnings",
        );
        assert_caught(
            GUARD_OK,
            &replaced,
            "the lint job must run `cargo clippy --workspace --all-targets --locked -- -D warnings`",
        );
        let no_test = CI_OK.replace("cargo test   --workspace --locked", "cargo test -p orch");
        assert_caught(
            GUARD_OK,
            &no_test,
            "the test job must run `cargo test --workspace --locked`",
        );
        let elsewhere = no_exclude.replace(
            "      - run: |\n          cargo --version\n",
            "      - run: |\n          cargo check --workspace --exclude xtask --all-targets --locked\n",
        );
        assert_ne!(elsewhere, no_exclude);
        assert_caught(GUARD_OK, &elsewhere, "the lint job must run `cargo check");
        let skipped = CI_OK.replace(
            "      - run: cargo check --workspace --exclude xtask --all-targets --locked\n",
            "      - if: github.event_name == 'push'\n        run: cargo check --workspace --exclude xtask --all-targets --locked\n",
        );
        assert_caught(
            GUARD_OK,
            &skipped,
            "ci.yml line 17: the step that runs `cargo check --workspace --exclude xtask --all-targets --locked` must not have an `if:`",
        );
        let longer = CI_OK.replace(
            "--exclude xtask --all-targets --locked\n",
            "--exclude xtask --all-targets --locked --quiet\n",
        );
        assert_ne!(longer, CI_OK);
        assert_eq!(problems(GUARD_OK, &longer), Vec::<String>::new());
        // Words after a required command that narrow what it builds or runs fail it.
        for (from, to, job) in [
            (
                "cargo test   --workspace --locked",
                "cargo test --workspace --locked --exclude orch-contract",
                "test",
            ),
            (
                "cargo test   --workspace --locked",
                "cargo test --workspace --locked -- --skip contract",
                "test",
            ),
            (
                "cargo test   --workspace --locked",
                "cargo test --workspace --locked --lib",
                "test",
            ),
            (
                "--exclude xtask --all-targets --locked\n",
                "--exclude xtask --all-targets --locked -p orch-tui\n",
                "lint",
            ),
            ("-- -D warnings", "-- -D warnings -A clippy::all", "lint"),
            ("-- -D warnings", "-- -D warnings --quiet", "lint"),
        ] {
            let narrowed = CI_OK.replace(from, to);
            assert_ne!(narrowed, CI_OK, "{to}");
            assert_caught(GUARD_OK, &narrowed, &format!("the {job} job must run `"));
        }
        let no_fail_fast = CI_OK.replace(
            "cargo test   --workspace --locked",
            "cargo test --workspace --locked --no-fail-fast",
        );
        assert_ne!(no_fail_fast, CI_OK);
        assert_eq!(problems(GUARD_OK, &no_fail_fast), Vec::<String>::new());
    }

    #[test]
    fn the_committed_requirements_are_current() {
        let p = check_requirements(
            &read_repo_file(REQUIREMENTS_IN).unwrap(),
            &read_repo_file(REQUIREMENTS).unwrap(),
        );
        assert!(p.is_empty(), "check-workflows fails: {p:#?}");
    }

    #[test]
    fn every_pip_install_uses_the_hashed_lock_file() {
        for old in [
            "python -m pip install \"ruff==${RUFF_VERSION}\"",
            "python -m pip install \"pytest==${PYTEST_VERSION}\"",
        ] {
            let ci = CI_OK.replace(
                "python -m pip install --require-hashes --only-binary \":all:\" -r .github/requirements-ci.txt",
                old,
            );
            assert_caught(
                GUARD_OK,
                &ci,
                &format!("ci.yml line 14: `{old}` installs without --require-hashes"),
            );
        }
        let sdist = CI_OK.replace(" --only-binary \":all:\"", "");
        assert_caught(GUARD_OK, &sdist, "may build a source distribution");
        let other = CI_OK.replace(".github/requirements-ci.txt", "requirements.txt");
        assert_caught(
            GUARD_OK,
            &other,
            "installs something other than .github/requirements-ci.txt",
        );
        let in_block = CI_OK.replace(
            "          cargo --version\n",
            "          cargo --version\n          pip3 install --upgrade pip\n",
        );
        assert_caught(
            GUARD_OK,
            &in_block,
            "ci.yml line 25: `pip3 install --upgrade pip` installs without --require-hashes",
        );
        let in_guard = GUARD_OK.replace(
            "          git update-ref",
            "          python3 -m pip install requests\n          git update-ref",
        );
        assert_caught(
            &in_guard,
            CI_OK,
            "guard.yml line 21: `python3 -m pip install requests`",
        );
        for fine in [
            "pip install --require-hashes --only-binary=:all: --requirement=.github/requirements-ci.txt",
            "python3 -m pip install -r .github/requirements-ci.txt --only-binary ':all:' --require-hashes",
            "echo pip installs nothing here",
        ] {
            assert_eq!(pip_problem(fine), None, "{fine}");
        }
    }

    const IN_OK: &str = "# comment\npytest==9.2.0\nRuff==0.17.6  # the linter\n";
    const TXT_OK: &str = "# This file was autogenerated by uv via the following command:\n\
        #    uv pip compile ...\n\
        --only-binary :all:\n\
        \n\
        colorama==0.4.6 ; sys_platform == 'win32' \\\n    \
        --hash=sha256:08695f5cb7ed6e0531a20572697297273c47b8cae5a63ffc6d6ed5c201be6e44\n    \
        # via pytest\n\
        pytest==9.2.0 \\\n    \
        --hash=sha256:07acdcf88ec174f907dc01af70bf52d49b014bbab03faeeade31c96b18c2e588 \\\n    \
        --hash=sha256:97c4f3b1f3c7414aa36465e09b8220f1d03627993bd51b1282e193753c80557b\n    \
        # via -r .github/requirements-ci.in\n\
        ruff==0.17.6 \\\n    \
        --hash=sha256:0692088e6b33455572fb18465e891b443f196e98dc1986825685c77ff6f4c5ac\n    \
        # via -r .github/requirements-ci.in\n";

    #[test]
    fn the_lock_file_must_match_the_pins_and_carry_hashes() {
        assert_eq!(check_requirements(IN_OK, TXT_OK), Vec::<String>::new());
        let bumped = IN_OK.replace("pytest==9.2.0", "pytest==9.3.0");
        let p = check_requirements(&bumped, TXT_OK);
        assert!(
            p.iter().any(|m| m.contains(
                ".github/requirements-ci.txt has pytest==9.2.0, but .github/requirements-ci.in pins 9.3.0"
            )),
            "{p:#?}"
        );
        let added = format!("{IN_OK}iniconfig==2.3.1\n");
        let p = check_requirements(&added, TXT_OK);
        assert!(p.iter().any(|m| m.contains("lacks iniconfig")), "{p:#?}");
        let loose = IN_OK.replace("pytest==9.2.0", "pytest>=9");
        let p = check_requirements(&loose, TXT_OK);
        assert!(
            p.iter()
                .any(|m| m.contains("line 2: `pytest>=9` must pin one exact version")),
            "{p:#?}"
        );
        let unhashed = TXT_OK.replace(
            "    --hash=sha256:0692088e6b33455572fb18465e891b443f196e98dc1986825685c77ff6f4c5ac\n",
            "",
        );
        assert_ne!(unhashed, TXT_OK);
        let p = check_requirements(IN_OK, &unhashed);
        assert!(
            p.iter().any(|m| m.contains("ruff==0.17.6 has no --hash")),
            "{p:#?}"
        );
        let any_binary = TXT_OK.replace("--only-binary :all:\n", "");
        let p = check_requirements(IN_OK, &any_binary);
        assert!(
            p.iter()
                .any(|m| m.contains("lacks the line `--only-binary :all:`")),
            "{p:#?}"
        );
    }
}
