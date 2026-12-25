//! R0/R1 subscription launches (DESIGN §§6.3, 7.2). Credentials stay
//! with the existing account. Only the manager's two files supply settings.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use orch_harness::{
    Credential, Init, Launch, LaunchError, LaunchSpec, Problem, Role, Stdin, paths, version,
};
use serde_json::Value;

use super::{CAPABILITY, ClaudeAdapter, permissions};

const READ_ONLY: &[&str] = &["Read", "Glob", "Grep"];
const WORKER: &[&str] = &["Bash", "Read", "Edit", "Write", "Glob", "Grep"];
const SOURCES: &[&str] = &["none", "oauth"];
const PASSTHROUGH: &[&str] = &["PATH", "LANG", "LC_ALL", "LC_CTYPE"];
/// The manager's control directory and state root at their default places.
const CONTROL: (&str, &str) = ("ORCH_CONTROL_DIR", ".config/agent-orchestrator");
const STATE: (&str, &str) = ("ORCH_STATE_DIR", ".local/state/agent-orchestrator");
/// The login's keychain directory, named by the engine when the login is a keychain item
/// (macOS). It has linked the directory under the turn's HOME.
const KEYCHAINS: &str = "ORCH_LOGIN_KEYCHAINS";
const FIXED: &[(&str, &str)] = &[
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("PYTHONDONTWRITEBYTECODE", "1"),
    ("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1"),
    ("ENABLE_CLAUDEAI_MCP_SERVERS", "false"),
    ("CLAUDE_CODE_STARTUP_FAILURE_RESULTS", "1"),
    ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
    ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
    // A command left in the background holds the CLI open after its result.
    ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1"),
];

fn invalid() -> LaunchError {
    LaunchError("invalid Claude subscription launch".into())
}

fn path(p: &Path) -> Result<&str, LaunchError> {
    p.to_str()
        .filter(|s| {
            p.is_absolute()
                && p.parent().is_some()
                && !p.components().any(|c| c == Component::ParentDir)
                && !s.chars().any(char::is_control)
        })
        .ok_or_else(invalid)
}

// A manager root from the engine's own environment, else its default in the
// login home. The variable itself is never passed on to the child.
fn manager_root(
    spec: &LaunchSpec,
    login: &Path,
    (key, default): (&str, &str),
) -> Result<PathBuf, LaunchError> {
    match spec.source_env.get(key) {
        Some(value) => Ok(paths::abspath(Path::new(path(Path::new(value))?))),
        None => Ok(login.join(default)),
    }
}

fn tool_list(role: Role) -> Result<&'static [&'static str], LaunchError> {
    match role {
        Role::R0 => Ok(READ_ONLY),
        Role::R1 => Ok(WORKER),
        _ => Err(invalid()),
    }
}

fn names(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

pub(super) fn build(spec: &LaunchSpec) -> Result<Launch, LaunchError> {
    let tools = tool_list(spec.role)?;
    if spec.credential.kind != ClaudeAdapter::CREDENTIAL_KIND
        || spec.credential.value.is_some()
        || !spec.stream_input
        || spec.prompt.is_some()
        || !spec.mcp_servers.is_empty()
        || !spec.extra_settings.is_empty()
        || spec.tools.is_some()
        || (spec.role != Role::R1 && !spec.write_deny.is_empty())
        || spec.model.trim().is_empty()
        || spec.model.starts_with('-')
        || spec
            .model
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        || spec
            .effort
            .as_deref()
            .is_some_and(|value| !matches!(value, "low" | "medium" | "high" | "xhigh" | "max"))
    {
        return Err(invalid());
    }
    let login = spec.login_home.as_deref().ok_or_else(invalid)?;
    path(login)?;
    path(&spec.workdir)?;
    let config = login.join(".claude");
    let root = paths::realpath(&spec.workdir);
    for item in [
        &spec.exe,
        &spec.home,
        &spec.tmpdir,
        &spec.git_config_global,
        &spec.state_dir,
        &config,
    ] {
        path(item)?;
        let resolved = paths::realpath(item);
        if item.starts_with(&spec.workdir)
            || resolved.starts_with(&root)
            || root.starts_with(&resolved)
        {
            return Err(invalid());
        }
    }
    let settings = spec.state_dir.join("claude-settings.json");
    let mcp = spec.state_dir.join("claude-mcp.json");
    let mut args = vec![
        path(&spec.exe)?,
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--model",
        &spec.model,
    ];
    if let Some(effort) = spec.effort.as_deref() {
        args.extend(["--effort", effort]);
    }
    args.extend(["--permission-prompts", "none"]);
    if spec.role == Role::R0 {
        args.push("--restricted");
    }
    let tools_arg = tools.join(",");
    args.extend([
        "--tools",
        &tools_arg,
        "--strict-mcp-config",
        "--mcp-config",
        path(&mcp)?,
        "--settings",
        path(&settings)?,
        "--setting-sources",
        "",
        "--no-session-persistence",
        "--exclude-dynamic-system-prompt-sections",
        "--safe-mode",
    ]);
    let schema;
    if let Some(text) = &spec.json_schema {
        let parsed: Value = serde_json::from_str(text).map_err(|_| invalid())?;
        if !parsed.is_object() {
            return Err(invalid());
        }
        schema = parsed.to_string();
        args.extend(["--json-schema", &schema]);
    }
    let argv = args.into_iter().map(str::to_owned).collect();
    let mut env = BTreeMap::from([
        (
            "PATH".to_owned(),
            "/usr/bin:/bin:/usr/sbin:/sbin".to_owned(),
        ),
        ("HOME".to_owned(), path(&spec.home)?.to_owned()),
        ("TMPDIR".to_owned(), path(&spec.tmpdir)?.to_owned()),
        (
            "GIT_CONFIG_GLOBAL".to_owned(),
            path(&spec.git_config_global)?.to_owned(),
        ),
    ]);
    // HOME stays disposable. The CLI finds a keychain login by the user, under HOME, and only
    // while no config directory is named; a login kept in a file is in Claude's own directory.
    let keychains = spec.source_env.contains_key(KEYCHAINS);
    if !keychains {
        env.insert("CLAUDE_CONFIG_DIR".to_owned(), path(&config)?.to_owned());
    }
    for &key in PASSTHROUGH.iter().chain(keychains.then_some(&"USER")) {
        if let Some(value) = spec
            .source_env
            .get(key)
            .filter(|s| !s.is_empty() && !s.contains('\0'))
        {
            env.insert(key.to_owned(), value.clone());
        }
    }
    for &(key, value) in FIXED.iter().chain(CAPABILITY.autoupdate_env) {
        env.insert(key.to_owned(), value.to_owned());
    }
    let control = manager_root(spec, login, CONTROL)?;
    let root = manager_root(spec, login, STATE)?;
    let body = permissions::settings(
        spec.role,
        &spec.workdir,
        &[
            spec.state_dir.clone(),
            login.join("Library/Keychains"),
            spec.home.join("Library/Keychains"),
        ],
        login,
        &[control.clone(), login.join(CONTROL.1)],
        &[root.clone(), login.join(STATE.1)],
        &spec.write_deny,
    )?;
    let mut launch = Launch::new(argv, env, &spec.workdir);
    launch.stdin = Stdin::Pipe;
    launch.role = Some(spec.role);
    launch.files.insert(settings.clone(), body.to_string());
    launch
        .files
        .insert(mcp.clone(), r#"{"mcpServers":{}}"#.to_owned());
    launch.watched_files = vec![settings, mcp];
    launch.expected_tools = Some(names(tools));
    launch.expected_auth_sources = Some(names(SOURCES));
    launch
        .allowed_cli_versions
        .clone_from(&spec.allowed_cli_versions);
    launch.write_deny.clone_from(&spec.write_deny);
    // Precheck rebuilds the rules from these, without the engine's environment.
    launch.link_guard = vec![control, root];
    if keychains {
        launch.link_guard.push(login.to_owned());
    }
    Ok(launch)
}

/// The account a launch logs in as: named by the config directory, or, for a keychain login,
/// kept beside the manager's roots.
fn login(launch: &Launch) -> Option<&Path> {
    if let [_, _, login] = launch.link_guard.as_slice() {
        return Some(login);
    }
    let config = launch.env.get("CLAUDE_CONFIG_DIR")?;
    Path::new(config).parent()
}

fn option<'a>(launch: &'a Launch, name: &str) -> Option<&'a str> {
    let i = launch.argv.iter().position(|arg| arg == name)?;
    launch.argv.get(i + 1).map(String::as_str)
}

// Rebuild the only legal shape from the role and variable inputs. Matching
// the whole argv also rejects duplicate flags and trailing prompt arguments.
fn expected(launch: &Launch) -> Option<Launch> {
    let role = launch.role?;
    let mut spec = LaunchSpec::new(
        role,
        launch.argv.first()?,
        &launch.cwd,
        option(launch, "--model")?,
        Credential {
            kind: ClaudeAdapter::CREDENTIAL_KIND.into(),
            value: None,
        },
    );
    spec.home = launch.env.get("HOME")?.into();
    spec.tmpdir = launch.env.get("TMPDIR")?.into();
    spec.git_config_global = launch.env.get("GIT_CONFIG_GLOBAL")?.into();
    spec.login_home = Some(login(launch)?.to_owned());
    spec.state_dir = PathBuf::from(option(launch, "--settings")?)
        .parent()?
        .to_owned();
    spec.effort = option(launch, "--effort").map(str::to_owned);
    spec.stream_input = true;
    spec.json_schema = option(launch, "--json-schema").map(str::to_owned);
    spec.source_env.clone_from(&launch.env);
    if let [control, root, login @ ..] = launch.link_guard.as_slice() {
        if let [login] = login {
            spec.source_env
                .insert(KEYCHAINS.into(), login.to_str()?.into());
        }
        for ((key, _), dir) in [(CONTROL, control), (STATE, root)] {
            spec.source_env.insert(key.into(), dir.to_str()?.into());
        }
    }
    spec.write_deny.clone_from(&launch.write_deny);
    spec.allowed_cli_versions
        .clone_from(&launch.allowed_cli_versions);
    build(&spec).ok()
}

fn problem(code: &str) -> Problem {
    Problem::new(code, "")
}

// Use the reference problem codes for diagnostics, without recording the
// offending values. The canonical launch comparison also catches new flags.
fn argv_problems(launch: &Launch, want: &Launch) -> Vec<Problem> {
    let mut errors = Vec::new();
    for arg in &launch.argv {
        match arg.split('=').next().unwrap_or_default() {
            "--bare" => errors.push(problem("flag_bare")),
            "--resume" | "-r" | "--continue" | "-c" | "--fork-session" | "--from-pr"
            | "--teleport" => errors.push(problem("flag_resume")),
            "--dangerously-skip-permissions" | "--allow-dangerously-skip-permissions" => {
                errors.push(problem("flag_bypass_permissions"));
            }
            _ => {}
        }
    }
    let has = |name: &str| launch.argv.iter().any(|s| s == name);
    if !has("-p") && !has("--print") {
        errors.push(problem("flag_print_missing"));
    }
    if !has("--strict-mcp-config") {
        errors.push(problem("flag_strict_mcp_missing"));
    }
    if !has("--no-session-persistence") {
        errors.push(problem("flag_no_session_persistence_missing"));
    }
    if let Some(mode) = option(launch, "--permission-mode") {
        if mode == "bypassPermissions" {
            errors.push(problem("flag_bypass_permissions"));
        }
        errors.push(problem("role_mode_mismatch"));
    }
    if launch.role == Some(Role::R0) {
        if !has("--restricted") {
            errors.push(problem("flag_restricted_missing"));
        }
        if option(launch, "--tools") != option(want, "--tools") {
            errors.push(problem("r0_tools_not_read_only"));
        }
    }
    if errors.is_empty() {
        errors.push(problem("forbidden_flag"));
    }
    errors
}

pub(super) fn precheck(launch: &Launch) -> Vec<Problem> {
    let Some(login) = login(launch) else {
        return vec![problem("config_dir_missing")];
    };
    if paths::realpath(&login.join(".claude")).starts_with(paths::realpath(&launch.cwd)) {
        return vec![problem("config_dir_inside_workdir")];
    }
    for flag in ["--settings", "--mcp-config"] {
        let Some(file) = option(launch, flag) else {
            return vec![problem("flag_missing")];
        };
        if !launch.files.contains_key(Path::new(file)) {
            return vec![problem("file_not_managed")];
        }
    }
    let Some(want) = expected(launch) else {
        return vec![problem("invalid_launch")];
    };
    if *launch == want {
        return Vec::new();
    }
    let mut errors = Vec::new();
    if launch.argv != want.argv {
        errors.extend(argv_problems(launch, &want));
    }
    if launch.env != want.env {
        let differs = |key: &str| launch.env.get(key) != want.env.get(key);
        let code = if differs("CLAUDE_CODE_RETRY_WATCHDOG") {
            "env_retry_watchdog"
        } else if differs("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB") {
            "env_scrub_off"
        } else if differs("DISABLE_AUTOUPDATER") {
            "autoupdater_enabled"
        } else if differs("CLAUDE_CODE_DISABLE_CLAUDE_MDS")
            || differs("CLAUDE_CODE_DISABLE_AUTO_MEMORY")
        {
            "env_instructions_on"
        } else {
            "env_forbidden_key"
        };
        errors.push(problem(code));
    }
    if launch.files != want.files {
        let settings = &want.watched_files[0];
        let got = launch
            .files
            .get(settings)
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let code = match got {
            Some(v) if v.get("apiKeyHelper").is_some() => "settings_api_key_helper",
            Some(v) if v.get("env").is_some() => "settings_env_block",
            Some(v) if v["permissions"]["defaultMode"] != "default" => "role_mode_mismatch",
            Some(v) => {
                let expected =
                    serde_json::from_str::<Value>(&want.files[settings]).unwrap_or_default();
                let perms = &v["permissions"];
                if perms["allow"] != expected["permissions"]["allow"] {
                    "role_allow_rule"
                } else if perms["deny"] != expected["permissions"]["deny"]
                    && !launch.write_deny.is_empty()
                {
                    "write_deny_missing"
                } else if v == expected {
                    "mcp_config_mismatch"
                } else {
                    "settings_invalid"
                }
            }
            None => "settings_invalid",
        };
        errors.push(problem(code));
    }
    if errors.is_empty() {
        errors.push(problem("invalid_launch"));
    }
    errors
}

pub(super) fn check_init(init: &Init, launch: &Launch) -> Vec<Problem> {
    let mut errors = Vec::new();
    let Ok(tools) = launch.role.ok_or_else(invalid).and_then(tool_list) else {
        return vec![problem("invalid_launch")];
    };
    let mut got: BTreeSet<_> = init.tools.iter().map(String::as_str).collect();
    if option(launch, "--json-schema").is_some() {
        got.remove("StructuredOutput");
    }
    if got != tools.iter().copied().collect() {
        errors.push(problem("tools_mismatch"));
    }
    if !init.mcp_servers.is_empty() {
        errors.push(problem("mcp_not_allowed"));
    }
    if !init
        .auth_source
        .as_deref()
        .is_some_and(|s| SOURCES.contains(&s))
    {
        errors.push(problem("auth_source_mismatch"));
    }
    if init.permission_mode.as_deref() != Some("default") {
        errors.push(problem("permission_mode_mismatch"));
    }
    if !init.cwd.as_deref().map(Path::new).is_some_and(|cwd| {
        cwd.is_absolute()
            && (cwd == launch.cwd || paths::realpath(cwd) == paths::realpath(&launch.cwd))
    }) {
        errors.push(problem("cwd_mismatch"));
    }
    match init.cli_version.as_deref().filter(|v| !v.is_empty()) {
        None => errors.push(problem("cli_version_missing")),
        Some(v)
            if !version::version_allowed(
                version::parse_version(v),
                CAPABILITY.tested_versions,
                launch.allowed_cli_versions.iter().map(String::as_str),
            )
            .unwrap_or(false) =>
        {
            errors.push(problem("cli_version_untested"))
        }
        _ => {}
    }
    errors
}
