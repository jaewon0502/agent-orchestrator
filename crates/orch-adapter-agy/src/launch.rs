//! A pinned, stream-only launch. All user text goes to stdin. Role and
//! managed directories determine the entire command and settings file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::{AgyAdapter, CAPABILITY, EFFORTS, Launch, LaunchError, home};
use orch_harness::{Credential, Init, LaunchSpec, Problem, Role, Stdin, paths, version};
use serde_json::{Value, json};

const LOCKDOWN: &[&str] = &[
    "command(*)",
    "write_file(*)",
    "read_url(*)",
    "execute_url(*)",
];
const PRIVATE: &[&str] = &["ORCH_CONTROL_DIR", "ORCH_STATE_DIR"];

impl AgyAdapter {
    pub const CREDENTIAL_KIND: &'static str = "agy_os_login";
}

fn invalid() -> LaunchError {
    LaunchError("invalid agy subscription launch".into())
}

fn path(p: &Path) -> Result<&str, LaunchError> {
    if !p.is_absolute() || p.parent().is_none() || paths::abspath(p) != p {
        return Err(invalid());
    }
    p.to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or_else(invalid)
}

fn add_rules(rules: &mut Vec<String>, dir: &Path, writes: bool) -> Result<(), LaunchError> {
    let name = path(dir)?;
    for tool in ["read_file", "write_file"] {
        if tool == "write_file" && !writes {
            continue;
        }
        rules.push(format!("{tool}({name})"));
        rules.push(format!("{tool}({name}/**)"));
    }
    Ok(())
}

fn settings(spec: &LaunchSpec, protected: &[PathBuf]) -> Result<Value, LaunchError> {
    let worker = spec.role == Role::R1;
    let mut deny = if worker {
        vec![]
    } else {
        LOCKDOWN.iter().map(|s| (*s).to_owned()).collect()
    };
    for dir in protected {
        add_rules(&mut deny, dir, worker)?;
    }
    let mut allow = Vec::new();
    for own in [&spec.workdir, &spec.tmpdir] {
        if protected.iter().any(|p| own.starts_with(p)) {
            add_rules(&mut allow, own, worker)?;
        }
    }
    let mut obj = json!({
        "useG1Credits": false,
        "enableTerminalSandbox": true,
        "permissions": {"deny":deny,"allow":allow},
        "toolPermission": if worker {"proceed-in-sandbox"} else {"request-review"},
    });
    if !worker {
        obj["agentMode"] = json!("");
    }
    Ok(obj)
}

pub(super) fn build(spec: &LaunchSpec) -> Result<Launch, LaunchError> {
    let mut protected: Vec<PathBuf> = PRIVATE
        .iter()
        .filter_map(|k| spec.source_env.get(*k))
        .map(PathBuf::from)
        .collect();
    if let Some(home) = spec.source_env.get("HOME").map(Path::new) {
        path(home)?;
        // The login directory is distinct from the person's own profile.
        if let Some(seat) = &spec.login_home
            && paths::realpath(home) == paths::realpath(seat)
        {
            return Err(invalid());
        }
        if !spec.source_env.contains_key("ORCH_CONTROL_DIR") {
            protected.push(home.join(".config/agent-orchestrator"));
        }
        if !spec.source_env.contains_key("ORCH_STATE_DIR") {
            protected.push(home.join(".local/state/agent-orchestrator"));
        }
        protected.extend(paths::home_secret_paths(home, &[".gemini"], &[]));
    }
    protected.push(spec.state_dir.clone());
    protected.push(spec.login_home.clone().ok_or_else(invalid)?);
    compose(spec, protected)
}

fn compose(spec: &LaunchSpec, protected: Vec<PathBuf>) -> Result<Launch, LaunchError> {
    if !matches!(spec.role, Role::R0 | Role::R1)
        || spec.credential.kind != AgyAdapter::CREDENTIAL_KIND
        || spec.credential.value.is_some()
        || !spec.stream_input
        || spec.prompt.is_some()
        || spec.tools.is_some()
        || !spec.mcp_servers.is_empty()
        || !spec.extra_settings.is_empty()
        || spec.allow_google_ai_credits
        || spec.model.is_empty()
        || spec.model.starts_with('-')
        || spec
            .model
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        || spec
            .effort
            .as_deref()
            .is_some_and(|e| !EFFORTS.contains(&e))
    {
        return Err(invalid());
    }
    let seat = spec.login_home.as_deref().ok_or_else(invalid)?;
    path(&spec.workdir)?;
    let cwd = paths::realpath(&spec.workdir);
    let profile = paths::realpath(seat);
    if !protected.contains(&spec.state_dir)
        || !protected.iter().any(|p| p == seat)
        || profile.starts_with(&cwd)
        || cwd.starts_with(&profile)
    {
        return Err(invalid());
    }
    for p in [
        &spec.exe,
        &spec.state_dir,
        &spec.tmpdir,
        &spec.git_config_global,
    ] {
        path(p)?;
        let real = paths::realpath(p);
        if real.starts_with(&cwd)
            || cwd.starts_with(&real)
            || real.starts_with(&profile)
            || profile.starts_with(&real)
        {
            return Err(invalid());
        }
    }

    let file = spec.state_dir.join("agy-settings.json");
    let log = spec.state_dir.join("agy.log");
    let mut args = vec![
        path(&spec.exe)?,
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--disable-slash-commands",
        "--settings",
        path(&file)?,
        "--log-file",
        path(&log)?,
    ];
    if spec.role == Role::R1 {
        args.extend(["--mode", "accept-edits"]);
    }
    args.extend(["--model", &spec.model]);
    if let Some(effort) = &spec.effort {
        args.extend(["--effort", effort]);
    }
    // agy requires the terminal sandbox for unattended commands in R1.
    args.push("--sandbox");
    let schema;
    if let Some(text) = &spec.json_schema {
        let value: Value = serde_json::from_str(text).map_err(|_| invalid())?;
        if !value.is_object() {
            return Err(invalid());
        }
        schema = value.to_string();
        args.extend(["--json-schema", &schema]);
    }
    let mut env: BTreeMap<String, String> = BTreeMap::from([
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("HOME".into(), path(seat)?.into()),
        ("TMPDIR".into(), path(&spec.tmpdir)?.into()),
        (
            "GIT_CONFIG_GLOBAL".into(),
            path(&spec.git_config_global)?.into(),
        ),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
    ]);
    for key in ["PATH", "LANG", "LC_ALL", "LC_CTYPE"] {
        if let Some(value) = spec
            .source_env
            .get(key)
            .filter(|v| !v.is_empty() && !v.contains('\0'))
        {
            env.insert(key.into(), value.clone());
        }
    }
    for &(k, v) in CAPABILITY.autoupdate_env {
        env.insert(k.into(), v.into());
    }
    let mut launch = Launch::new(
        args.into_iter().map(str::to_owned).collect(),
        env,
        &spec.workdir,
    );
    launch.stdin = Stdin::Pipe;
    launch.role = Some(spec.role);
    launch.home_lock = Some(seat.into());
    (launch.home_files, launch.home_scrub) = home::layout(seat);
    launch
        .files
        .insert(file.clone(), settings(spec, &protected)?.to_string());
    launch.watched_files.push(file);
    launch.link_guard = protected;
    launch
        .allowed_cli_versions
        .clone_from(&spec.allowed_cli_versions);
    Ok(launch)
}

fn option<'a>(launch: &'a Launch, name: &str) -> Option<&'a str> {
    let i = launch.argv.iter().position(|s| s == name)?;
    launch.argv.get(i + 1).map(String::as_str)
}

// Recreate the complete legal shape. Extra arguments, repeated flags,
// credit switches and injected environment keys can never be ignored.
fn expected(launch: &Launch) -> Option<Launch> {
    let mut spec = LaunchSpec::new(
        launch.role?,
        launch.argv.first()?,
        &launch.cwd,
        option(launch, "--model")?,
        Credential {
            kind: AgyAdapter::CREDENTIAL_KIND.into(),
            value: None,
        },
    );
    spec.effort = option(launch, "--effort").map(str::to_owned);
    spec.json_schema = option(launch, "--json-schema").map(str::to_owned);
    spec.stream_input = true;
    spec.state_dir = Path::new(option(launch, "--settings")?)
        .parent()?
        .to_owned();
    spec.git_config_global = launch.env.get("GIT_CONFIG_GLOBAL")?.into();
    spec.tmpdir = launch.env.get("TMPDIR")?.into();
    spec.login_home.clone_from(&launch.home_lock);
    spec.source_env.clone_from(&launch.env);
    spec.allowed_cli_versions
        .clone_from(&launch.allowed_cli_versions);
    compose(&spec, launch.link_guard.clone()).ok()
}

fn problem(code: &str) -> Problem {
    Problem::new(code, "")
}

// agy puts a nested AGENTS.md or GEMINI.md into the model once the model
// opens that folder, so the judge or worker could follow guidance nobody
// reviewed. Look at every depth, with the same names orch hides from
// workdirs and snapshots. Links are not followed. A folder that cannot be
// listed may hold one. None: the workdir itself cannot be listed.
fn rules_present(cwd: &Path) -> Option<bool> {
    cwd.read_dir().ok()?;
    let mut dirs = vec![(cwd.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = dirs.pop() {
        let Ok(entries) = dir.read_dir() else {
            return Some(true);
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return Some(true);
            };
            let rel = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if paths::is_workspace_rule_path(&CAPABILITY, &rel) {
                return Some(true);
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => dirs.push((entry.path(), format!("{rel}/"))),
                Ok(_) => {}
                Err(_) => return Some(true),
            }
        }
    }
    Some(false)
}

pub(super) fn precheck(launch: &Launch) -> Vec<Problem> {
    let mut problems = vec![];
    if expected(launch).as_ref() != Some(launch) {
        problems.push(problem("invalid_agy_launch"));
    }
    match rules_present(&launch.cwd) {
        Some(true) => problems.push(problem("workspace_rules_present")),
        Some(false) => {}
        None => problems.push(problem("workspace_unavailable")),
    }
    problems
}

fn norm_mode(s: &str) -> String {
    let mut lower = s.trim().to_ascii_lowercase().replace('_', "-");
    for prefix in ["agent-mode-", "cli-agent-mode-", "mode-"] {
        if let Some(v) = lower.strip_prefix(prefix) {
            lower = v.to_owned();
        }
    }
    match lower.as_str() {
        "acceptedits" | "accept-edit" => "accept-edits".into(),
        _ => lower,
    }
}

fn norm_model(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .split(|c: char| c.is_whitespace() || c == '_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

pub(super) fn check_init(init: &Init, launch: &Launch) -> Vec<Problem> {
    let mut problems = vec![];
    let mode = norm_mode(init.permission_mode.as_deref().unwrap_or_default());
    let valid_mode = match launch.role {
        Some(Role::R1) => matches!(mode.as_str(), "accept-edits" | "proceed-in-sandbox"),
        Some(Role::R0) => matches!(mode.as_str(), "request-review" | "default" | "plan"),
        _ => false,
    };
    if mode.is_empty() {
        problems.push(problem("init_permission_mode_missing"));
    } else if !valid_mode {
        problems.push(problem("permission_mode_mismatch"));
    }
    // Fail closed: a session that does not say which model, folder and tools
    // it has may not be the one orch launched.
    if !init
        .model
        .as_deref()
        .zip(option(launch, "--model"))
        .is_some_and(|(got, want)| norm_model(got) == norm_model(want))
    {
        problems.push(problem("model_mismatch"));
    }
    if !init.mcp_servers.is_empty() {
        problems.push(problem("mcp_not_allowed"));
    }
    // agy lists its whole built-in catalog whatever the deny rules say, so
    // there is no smaller set to compare. The deny rules hold the lock.
    if init.tools.is_empty() {
        problems.push(problem("tools_mismatch"));
    }
    // agy 1.5.25 does not report the sandbox in init. Without it, the mode
    // check above and the stderr diagnostic catch the fallback. A reported
    // state must say the sandbox is on.
    if launch.role == Some(Role::R1)
        && init
            .sandbox
            .as_deref()
            .is_some_and(|s| !matches!(s, "enabled" | "available"))
    {
        problems.push(problem("sandbox_unavailable"));
    }
    if !init
        .cwd
        .as_deref()
        .map(|cwd| Path::new(cwd.strip_prefix("file://").unwrap_or(cwd)))
        .is_some_and(|cwd| {
            cwd.is_absolute() && paths::realpath(cwd) == paths::realpath(&launch.cwd)
        })
    {
        problems.push(problem("cwd_mismatch"));
    }
    // agy 1.5.25 does not report its version in init. The pinned copy was
    // verified before the launch. A reported version must parse and be one
    // orch tested or followed.
    if let Some(v) = init.cli_version.as_deref()
        && !version::version_allowed(
            version::parse_version(v),
            CAPABILITY.tested_versions,
            launch.allowed_cli_versions.iter().map(String::as_str),
        )
        .unwrap_or(false)
    {
        problems.push(problem("cli_version_untested"));
    }
    problems
}
