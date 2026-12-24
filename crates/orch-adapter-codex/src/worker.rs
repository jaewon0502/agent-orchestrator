//! The engine owns process lifetime. The standalone runner remains responsible for its own
//! login probe, directory lease and rollout validation.
mod events;

use crate::launch::{CONFIG, FIXED_ENV, GUIDANCE, Role, valid_options, worker_args};
use orch_harness::{
    AuthCheckPoint, AuthConcurrency, Capability, Event, Init, Launch, LaunchError, LaunchSpec,
    Problem, Role as WorkerRole, Stdin, ThinkingInOutput, WorkerAdapter, version,
};
use std::path::{Component, Path, PathBuf};

/// One-shot Codex exec for an orch-managed ChatGPT login. With `Stdin::Prompt` the
/// runner writes `LaunchSpec::prompt` verbatim to stdin (`-`) once, then closes it.
/// `build_launch` refuses `stream_input`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CodexAdapter;

impl CodexAdapter {
    /// A login provisioned by the manager, without a credential value in the launch.
    pub const CREDENTIAL_KIND: &'static str = "codex_chatgpt";
    /// Provision once in the dedicated login directory. Never overwrite user settings.
    pub const MANAGED_CONFIG: &'static str = CONFIG;
}

const CAPABILITY: Capability = Capability {
    harness: "codex",
    auth_check_point: AuthCheckPoint::PrestartOnly,
    auth_concurrency: AuthConcurrency::PerHome,
    credential_delivery: "login_home:CODEX_HOME",
    serving_model_visible: false,
    limit_signals: &["rollout.token_count", "usage_limit_reached"],
    commander_tool_lock: "unsupported",
    halts_without_sandbox: None,
    cache_ttl_s: None,
    catalog_cmd: None,
    tested_versions: "==0.175.0",
    required_flags: &[
        "--json",
        "--strict-config",
        "--color",
        "--sandbox",
        "--model",
        "--skip-git-repo-check",
        "--output-schema",
        "--disable",
    ],
    autoupdate_env: &[],
    workspace_rule_names: &["AGENTS.md", "AGENTS.override.md", ".codex", ".agents"],
    workspace_rule_root_names: &[],
    text_chunks: false,
};

/// R0 is refused: `--sandbox read-only` still gives the model a shell that reads the whole
/// file system, while §7.2 locks shell, write and web tools for R0. Which Codex settings
/// implement that lock is an open DESIGN decision.
fn role(role: WorkerRole) -> Option<Role> {
    match role {
        WorkerRole::R1 => Some(Role::WorkspaceWrite),
        _ => None,
    }
}

pub(crate) const SCHEMA_FILE: &str = "codex-output-schema.json";

/// Features turned off for every turn (`codex exec --disable <FEATURE>`, checked against the
/// source of 0.175.0). `apps` gives a ChatGPT login the MCP server `codex_apps` with the
/// account's connectors, and a Codex worker has no MCP (DESIGN.md §7.2). `memories` would keep
/// what a worker's session learned in the login home that a judge uses next. The managed
/// `config.toml` stays unchanged, so existing login homes remain valid.
const DISABLED_FEATURES: [&str; 2] = ["apps", "memories"];

/// `worker_args`, the per-invocation `--disable` flags and `--output-schema <file>`, all
/// before the stdin marker. `precheck` requires exactly this argv.
pub(crate) fn exec_args(
    role: Role,
    model: &str,
    effort: &str,
    schema: Option<&str>,
) -> Vec<String> {
    let mut args = worker_args(role, model, effort);
    let stdin_marker = args.pop();
    for feature in DISABLED_FEATURES {
        args.extend(["--disable".to_owned(), feature.to_owned()]);
    }
    if let Some(path) = schema {
        args.extend(["--output-schema".to_owned(), path.to_owned()]);
    }
    args.extend(stdin_marker);
    args
}

/// Only an inline JSON object is accepted: the adapter does no I/O, and a schema path the
/// engine owns could change after `precheck`. Normalized so `precheck` can compare it.
pub(crate) fn schema_text(text: &str) -> Option<String> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(schema @ serde_json::Value::Object(_)) => Some(schema.to_string()),
        _ => None,
    }
}

/// The user's own Codex home, by text only (no I/O). The standalone runner also resolves
/// links (`launch::is_personal_home`); the engine hands over resolved paths.
fn personal_home(login: &Path, source_env: &std::collections::BTreeMap<String, String>) -> bool {
    let home = source_env.get("HOME").map(Path::new);
    [
        home.map(Path::to_path_buf),
        home.map(|home| home.join(".codex")),
        source_env.get("CODEX_HOME").map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    .any(|path| path == login)
}

// The manager provides resolved paths. Refuse ambiguous or lossy representations in the
// transport and never use one role's directory as another role's persistent login.
fn path_text(path: &Path) -> Option<&str> {
    let text = path.to_str()?;
    (path.is_absolute()
        && path.parent().is_some()
        && !path.components().any(|c| c == Component::ParentDir)
        && !text.contains('\0'))
    .then_some(text)
}

fn separate(left: &Path, right: &Path) -> bool {
    !left.starts_with(right) && !right.starts_with(left)
}

fn home_files(login: &Path) -> Vec<PathBuf> {
    std::iter::once("config.toml")
        .chain(GUIDANCE)
        .map(|name| login.join(name))
        .collect()
}

fn valid_layout(launch: &Launch) -> bool {
    let Some(login) = &launch.home_lock else {
        return false;
    };
    let Some(exe) = launch.argv.first() else {
        return false;
    };
    let Some(home) = launch.env.get("HOME") else {
        return false;
    };
    let Some(tmp) = launch.env.get("TMPDIR") else {
        return false;
    };
    let Some(git_config) = launch.env.get("GIT_CONFIG_GLOBAL") else {
        return false;
    };
    let work = &launch.cwd;
    let protected = [
        Path::new(exe),
        Path::new(home),
        Path::new(tmp),
        Path::new(git_config),
    ];
    path_text(work).is_some()
        && path_text(login).is_some()
        && separate(login, work)
        && protected
            .iter()
            .all(|path| path_text(path).is_some() && separate(path, work) && separate(path, login))
        && launch.env.get("CODEX_HOME").map(String::as_str) == login.to_str()
        && launch.env.len() == FIXED_ENV.len() + 4
        && FIXED_ENV
            .iter()
            .all(|(name, value)| launch.env.get(*name).is_some_and(|v| v == value))
        && launch.home_files == home_files(login)
        && launch.link_guard == [login.as_path(), Path::new(home), Path::new(tmp)]
        && launch.watched_files == [Path::new(exe), Path::new(git_config)]
        && launch.home_scrub.is_empty()
        // `Launch` carries no `state_dir`, so this cannot check that the schema file sits in
        // the attempt's private state directory: the caller writing `files` must (#87).
        && match (
            option(launch, "--output-schema"),
            launch.files.iter().next(),
        ) {
            (None, None) => true,
            (Some(path), Some((file, text))) => {
                launch.files.len() == 1
                    // Byte-exact: `Path` equality ignores `.` and repeated separators.
                    && path_text(file) == Some(path)
                    && file.file_name() == Some(SCHEMA_FILE.as_ref())
                    && separate(file, work)
                    && separate(file, login)
                    && protected.iter().all(|path| separate(file, path))
                    && schema_text(text).as_deref() == Some(text.as_str())
            }
            _ => false,
        }
}

fn option<'a>(launch: &'a Launch, flag: &str) -> Option<&'a str> {
    launch
        .argv
        .windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

fn valid_command(launch: &Launch) -> Option<()> {
    let role = role(launch.role?)?;
    let model = option(launch, "--model")?;
    let effort = option(launch, "-c")?
        .strip_prefix("model_reasoning_effort=\"")?
        .strip_suffix('"')?;
    let schema = option(launch, "--output-schema");
    (valid_options(model, effort)
        && launch.argv.get(1..)? == exec_args(role, model, effort, schema)
        && launch.stdin == Stdin::Prompt
        && launch.expected_mcp.is_empty()
        && launch.expected_tools.is_none()
        && launch.expected_auth_sources.is_none()
        && launch.write_deny.is_empty())
    .then_some(())
}

impl WorkerAdapter for CodexAdapter {
    fn harness(&self) -> &'static str {
        CAPABILITY.harness
    }

    fn capability(&self) -> &Capability {
        &CAPABILITY
    }

    fn thinking_in_output(&self) -> ThinkingInOutput {
        ThinkingInOutput::Included
    }

    fn build_launch(&self, spec: &LaunchSpec) -> Result<Launch, LaunchError> {
        let invalid = || LaunchError("invalid Codex worker launch".into());
        let worker_role = role(spec.role).ok_or_else(invalid)?;
        let effort = spec.effort.as_deref().ok_or_else(invalid)?;
        let login = spec.login_home.as_deref().ok_or_else(invalid)?;
        let schema = match spec.json_schema.as_deref() {
            None => None,
            Some(text) => Some((
                spec.state_dir.join(SCHEMA_FILE),
                schema_text(text).ok_or_else(invalid)?,
            )),
        };
        let schema_path = match &schema {
            None => None,
            Some((path, _)) => Some(path_text(path).ok_or_else(invalid)?),
        };
        if spec.credential.kind != Self::CREDENTIAL_KIND
            || spec.credential.value.is_some()
            || !valid_options(&spec.model, effort)
            || personal_home(login, &spec.source_env)
            || spec
                .prompt
                .as_deref()
                .is_none_or(|prompt| prompt.trim().is_empty())
            || spec.stream_input
            || !spec.mcp_servers.is_empty()
            || spec.tools.is_some()
            || !spec.extra_settings.is_empty()
            || !spec.write_deny.is_empty()
        {
            return Err(invalid());
        }
        let mut argv = vec![path_text(&spec.exe).ok_or_else(invalid)?.to_owned()];
        argv.extend(exec_args(worker_role, &spec.model, effort, schema_path));
        let mut env =
            std::collections::BTreeMap::from(FIXED_ENV.map(|(k, v)| (k.to_owned(), v.to_owned())));
        for (name, path) in [
            ("HOME", spec.home.as_path()),
            ("TMPDIR", &spec.tmpdir),
            ("CODEX_HOME", login),
            ("GIT_CONFIG_GLOBAL", &spec.git_config_global),
        ] {
            env.insert(
                name.to_owned(),
                path_text(path).ok_or_else(invalid)?.to_owned(),
            );
        }
        let mut launch = Launch::new(argv, env, &spec.workdir);
        launch.role = Some(spec.role);
        launch.stdin = Stdin::Prompt;
        launch.home_lock = Some(login.to_owned());
        launch.home_files = home_files(login);
        launch.link_guard = vec![login.to_owned(), spec.home.clone(), spec.tmpdir.clone()];
        launch.watched_files = vec![spec.exe.clone(), spec.git_config_global.clone()];
        launch.files.extend(schema);
        launch
            .allowed_cli_versions
            .clone_from(&spec.allowed_cli_versions);
        if !valid_layout(&launch) {
            return Err(invalid());
        }
        Ok(launch)
    }

    fn precheck(&self, launch: &Launch) -> Vec<Problem> {
        let mut problems = Vec::new();
        if !valid_layout(launch) {
            problems.push(Problem::new(
                "codex_environment",
                "invalid paths, login or environment",
            ));
        }
        if valid_command(launch).is_none() {
            problems.push(Problem::new("codex_command", "invalid role or command"));
        }
        problems
    }

    fn check_home_file(&self, launch: &Launch, path: &Path, text: Option<&str>) -> Vec<Problem> {
        if launch.home_lock.as_ref().is_some_and(|dir| {
            (dir.join("config.toml") == path && text == Some(CONFIG))
                || (GUIDANCE.iter().any(|name| dir.join(name) == path) && text.is_none())
        }) {
            return Vec::new();
        }
        vec![Problem::new(
            "codex_config",
            "missing or changed managed configuration",
        )]
    }

    fn check_init(&self, init: &Init, launch: &Launch) -> Vec<Problem> {
        let mut problems = self.precheck(launch);
        if !init
            .session_id
            .as_deref()
            .is_some_and(crate::output::valid_thread_id)
            || !init.mcp_servers.is_empty()
            || !init.tools.is_empty()
            || init
                .model
                .as_deref()
                .is_some_and(|model| Some(model) != option(launch, "--model"))
            || init
                .cwd
                .as_deref()
                .is_some_and(|cwd| Path::new(cwd) != launch.cwd)
            || init
                .auth_source
                .as_deref()
                .is_some_and(|auth| auth != "chatgpt")
            // The contract reports sandbox state, not the requested mode. Codex does not
            // report it today; any state but "enabled" (or a mode string) is drift.
            || init
                .sandbox
                .as_deref()
                .is_some_and(|sandbox| sandbox != "enabled")
            || init
                .permission_mode
                .as_deref()
                .is_some_and(|mode| mode != "never")
        {
            problems.push(Problem::new(
                "codex_init",
                "unexpected Codex session settings",
            ));
        }
        if let Some(reported) = &init.cli_version
            && !version::version_allowed(
                version::parse_version(reported),
                CAPABILITY.tested_versions,
                launch.allowed_cli_versions.iter().map(String::as_str),
            )
            .unwrap_or(false)
        {
            problems.push(Problem::new("codex_version", "unverified CLI version"));
        }
        problems
    }

    fn parse_stdout_line(&self, line: &str) -> Vec<Event> {
        events::stdout(line)
    }

    fn parse_stderr(&self, text: &str) -> Vec<Event> {
        events::stderr(text)
    }

    fn login_prompt(&self, text: &str) -> bool {
        let line = text
            .trim_end()
            .lines()
            .next_back()
            .unwrap_or_default()
            .to_ascii_lowercase();
        line.contains("run `codex login`") || line.contains("please run codex login")
    }

    /// Kept only for the trait's one-JSON-line invariant. Exec has no input stream
    /// (`build_launch` refuses `stream_input`), and the one-shot prompt goes to stdin
    /// verbatim, never through this encoding.
    fn encode_user_message(&self, text: &str) -> String {
        serde_json::Value::String(text.to_owned()).to_string()
    }
}
