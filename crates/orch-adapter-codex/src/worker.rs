//! The engine owns process lifetime. The standalone runner remains responsible for its own
//! login probe, directory lease and rollout validation.
mod events;

use crate::launch::{CONFIG, FIXED_ENV, GUIDANCE, Role, valid_options, worker_args};
use orch_harness::{
    AuthCheckPoint, AuthConcurrency, Capability, Event, Init, Launch, LaunchError, LaunchSpec,
    Problem, Role as WorkerRole, Stdin, WorkerAdapter, version,
};
use std::path::{Component, Path, PathBuf};

/// One-shot Codex exec for an orch-managed ChatGPT login. With S0b the caller retains the
/// spec: write its prompt verbatim to the pipe, then close stdin. There is no input stream.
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
    ],
    autoupdate_env: &[],
    workspace_rule_names: &["AGENTS.md", "AGENTS.override.md", ".codex", ".agents"],
    workspace_rule_root_names: &[],
    text_chunks: false,
};

fn role(role: WorkerRole) -> Option<Role> {
    match role {
        WorkerRole::R0 => Some(Role::ReadOnly),
        WorkerRole::R1 => Some(Role::WorkspaceWrite),
        _ => None,
    }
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
        && launch.files.is_empty()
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
    (valid_options(model, effort)
        && launch.argv.get(1..)? == worker_args(role, model, effort)
        && launch.stdin == Stdin::Pipe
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

    fn build_launch(&self, spec: &LaunchSpec) -> Result<Launch, LaunchError> {
        let invalid = || LaunchError("invalid Codex worker launch".into());
        let worker_role = role(spec.role).ok_or_else(invalid)?;
        let effort = spec.effort.as_deref().ok_or_else(invalid)?;
        let login = spec.login_home.as_deref().ok_or_else(invalid)?;
        if spec.credential.kind != Self::CREDENTIAL_KIND
            || spec.credential.value.is_some()
            || !valid_options(&spec.model, effort)
            || spec
                .prompt
                .as_deref()
                .is_none_or(|prompt| prompt.trim().is_empty())
            || spec.stream_input
            || spec.json_schema.is_some()
            || !spec.mcp_servers.is_empty()
            || spec.tools.is_some()
            || !spec.extra_settings.is_empty()
            || !spec.write_deny.is_empty()
        {
            return Err(invalid());
        }
        let mut argv = vec![path_text(&spec.exe).ok_or_else(invalid)?.to_owned()];
        argv.extend(worker_args(worker_role, &spec.model, effort));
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
        launch.stdin = Stdin::Pipe;
        launch.home_lock = Some(login.to_owned());
        launch.home_files = home_files(login);
        launch.link_guard = vec![login.to_owned(), spec.home.clone(), spec.tmpdir.clone()];
        launch.watched_files = vec![spec.exe.clone(), spec.git_config_global.clone()];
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
            || init
                .sandbox
                .as_deref()
                .is_some_and(|sandbox| Some(sandbox) != option(launch, "--sandbox"))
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

    fn encode_user_message(&self, text: &str) -> String {
        // Keep the trait's single-JSON-line invariant. Exec refuses stream_input and takes
        // the original prompt bytes; a runner must never send this encoding to exec.
        serde_json::Value::String(text.to_owned()).to_string()
    }
}
