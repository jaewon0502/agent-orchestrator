//! What a launch is made of and the trait every CLI adapter implements (Python reference
//! `src/orch/adapters/base.py`, DESIGN.md §4.7, §7.2, §16.8).
//!
//! An adapter is pure: it builds argv, environment and files for a launch, checks them before
//! start, parses output lines into normalized events and checks the init event. Spawning and
//! killing processes belongs to the engine.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{Event, Init, Problem, ThinkingInOutput};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Role {
    /// Read-only judge or planner on a git-archive snapshot (§7.1).
    R0,
    /// Build inside an isolated worktree or clone (§7.1).
    R1,
    /// Commander session, only the orch MCP tools (§16.8).
    Commander,
}

/// The one credential a launch gets (§6.3). `Debug` never shows `value`.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    /// "claude_oauth_token", "anthropic_api_key", "agy_os_login" (no value), ...
    pub kind: String,
    pub value: Option<String>,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("kind", &self.kind)
            .field("value", &self.value.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

/// What the engine asks an adapter to launch.
#[derive(Clone, PartialEq)]
pub struct LaunchSpec {
    pub role: Role,
    /// Absolute path of the pinned CLI binary (§4.7).
    pub exe: PathBuf,
    /// Worktree (R1), snapshot (R0) or empty dir (commander).
    pub workdir: PathBuf,
    /// Per-attempt empty HOME.
    pub home: PathBuf,
    /// Per-attempt private dir for config, settings and log files, outside `workdir`.
    pub state_dir: PathBuf,
    pub tmpdir: PathBuf,
    /// Manager-owned git config without credential.helper (§7.2).
    pub git_config_global: PathBuf,
    /// Always explicit, never left to the CLI default (§7.2).
    pub model: String,
    pub credential: Credential,
    pub effort: Option<String>,
    /// One-shot prompt. `Launch::stdin` says where it goes: in argv or a file
    /// (`Stdin::Devnull`), or on stdin as is (`Stdin::Prompt`). None when `stream_input`.
    pub prompt: Option<String>,
    /// Input is stream messages on stdin (`Stdin::Pipe`), each one line from
    /// `WorkerAdapter::encode_user_message`.
    pub stream_input: bool,
    /// Schema text or file path.
    pub json_schema: Option<String>,
    /// Allowed MCP servers, name -> server config. Commander: only "orch".
    pub mcp_servers: BTreeMap<String, Value>,
    /// Overrides the role's default tool list when given.
    pub tools: Option<Vec<String>>,
    /// The manager's own environment, used only to pick allowlisted keys. Not in `Debug`.
    pub source_env: BTreeMap<String, String>,
    /// Extra manager settings merged into the settings the adapter writes.
    pub extra_settings: BTreeMap<String, Value>,
    /// policy.toml `[credits] allow_google_ai_credits` (§19.2). Only agy uses it.
    pub allow_google_ai_credits: bool,
    /// CLI versions outside `Capability::tested_versions` that orch followed after its free
    /// checks. Copied to `Launch::allowed_cli_versions`.
    pub allowed_cli_versions: BTreeSet<String>,
    /// Persistent login home for a CLI that keeps its login under HOME (agy, §6.3). `Debug`
    /// shows only whether it is set.
    pub login_home: Option<PathBuf>,
    /// R1 only (DN-33): repo-relative globs the run's file tools may not write. The post-run
    /// path checks (§8.1 item 1) stay the real enforcement.
    pub write_deny: Vec<String>,
}

impl LaunchSpec {
    /// A spec with the given essentials and every optional field empty.
    pub fn new(
        role: Role,
        exe: impl Into<PathBuf>,
        workdir: impl Into<PathBuf>,
        model: impl Into<String>,
        credential: Credential,
    ) -> Self {
        let workdir = workdir.into();
        Self {
            role,
            exe: exe.into(),
            home: workdir.clone(),
            state_dir: workdir.clone(),
            tmpdir: workdir.clone(),
            git_config_global: workdir.clone(),
            workdir,
            model: model.into(),
            credential,
            effort: None,
            prompt: None,
            stream_input: false,
            json_schema: None,
            mcp_servers: BTreeMap::new(),
            tools: None,
            source_env: BTreeMap::new(),
            extra_settings: BTreeMap::new(),
            allow_google_ai_credits: false,
            allowed_cli_versions: BTreeSet::new(),
            login_home: None,
            write_deny: Vec::new(),
        }
    }
}

impl fmt::Debug for LaunchSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaunchSpec")
            .field("role", &self.role)
            .field("exe", &self.exe)
            .field("workdir", &self.workdir)
            .field("model", &self.model)
            .field("credential", &self.credential)
            .field("effort", &self.effort)
            .field("stream_input", &self.stream_input)
            .field("tools", &self.tools)
            // Only whether it is set: the path names the person's own login.
            .field("login_home", &self.login_home.as_ref().map(|_| "<hidden>"))
            .finish_non_exhaustive()
    }
}

/// How the runner connects the child's stdin and what it writes there. The runner goes by
/// this value alone, never by `LaunchSpec::stream_input` or argv, and refuses a value it does
/// not know as harness drift instead of falling back to another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Stdin {
    /// No input: stdin is the null device and the runner writes nothing. A one-shot prompt,
    /// if any, is in argv or `Launch::files`.
    #[default]
    Devnull,
    /// Stream input, only for a spec with `stream_input`. The runner writes only lines from
    /// `WorkerAdapter::encode_user_message`, each followed by one `\n`, and never raw text or
    /// `LaunchSpec::prompt` as is.
    Pipe,
    /// A one-shot prompt on stdin, only for a spec with a `prompt` and without
    /// `stream_input`. The runner writes that prompt's bytes once, exactly as given (no
    /// encoding, no added newline), then closes stdin; `encode_user_message` is not used. A
    /// runner with no prompt for the launch refuses it as harness drift.
    Prompt,
}

/// A launch an adapter built: what to run and what to check around it.
#[derive(Clone, PartialEq, Eq)]
pub struct Launch {
    pub argv: Vec<String>,
    /// Not in `Debug`: it may hold the credential.
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    /// Files the caller writes (mode 0600) before spawning. Path -> content.
    pub files: BTreeMap<PathBuf, String>,
    pub stdin: Stdin,
    /// Exact tool set the init event must report. None: not checked.
    pub expected_tools: Option<BTreeSet<String>>,
    /// MCP servers allowed to appear in init.
    pub expected_mcp: BTreeSet<String>,
    /// Allowed values of the init auth source. None: the CLI does not report it.
    pub expected_auth_sources: Option<BTreeSet<String>>,
    /// Paths whose content hash must not change during the run (§14 P0).
    pub watched_files: Vec<PathBuf>,
    /// Files of a persistent login home the CLI may rewrite itself: checked by content with
    /// `WorkerAdapter::check_home_file` before spawning and after the run, never hashed.
    pub home_files: Vec<PathBuf>,
    /// Paths of that login home where the CLI keeps what one run leaves for the next; the
    /// runner removes them before the spawn and after the run (§6.3).
    pub home_scrub: Vec<PathBuf>,
    /// The login home whose lock the runner holds for the whole run (per_home, DN-20).
    pub home_lock: Option<PathBuf>,
    /// Dirs the run's file tools may not read; a symlink into one refuses the collected tree.
    pub link_guard: Vec<PathBuf>,
    /// Role the launch was built for. `precheck` and `check_init` take the expected locks
    /// from it, never from argv. None only for a hand-built launch.
    pub role: Option<Role>,
    /// Versions `check_init` accepts besides `Capability::tested_versions`.
    pub allowed_cli_versions: BTreeSet<String>,
    /// The `LaunchSpec::write_deny` globs this launch carries as deny rules (DN-33).
    pub write_deny: Vec<String>,
}

impl Launch {
    /// A launch of `argv` in `cwd` with every check empty.
    pub fn new(argv: Vec<String>, env: BTreeMap<String, String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            argv,
            env,
            cwd: cwd.into(),
            files: BTreeMap::new(),
            stdin: Stdin::Devnull,
            expected_tools: None,
            expected_mcp: BTreeSet::new(),
            expected_auth_sources: None,
            watched_files: Vec::new(),
            home_files: Vec::new(),
            home_scrub: Vec::new(),
            home_lock: None,
            link_guard: Vec::new(),
            role: None,
            allowed_cli_versions: BTreeSet::new(),
            write_deny: Vec::new(),
        }
    }
}

impl fmt::Debug for Launch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Launch")
            .field("argv", &self.argv)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("cwd", &self.cwd)
            .field("files", &self.files.keys().collect::<Vec<_>>())
            .field("stdin", &self.stdin)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

/// Where a CLI's login can be checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AuthCheckPoint {
    InitEvent,
    PrestartOnly,
}

/// How many processes may share one login.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AuthConcurrency {
    Shared,
    PerHome,
    Unknown,
}

/// One row of the capability table (§4.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capability {
    pub harness: &'static str,
    pub auth_check_point: AuthCheckPoint,
    pub auth_concurrency: AuthConcurrency,
    /// e.g. "env:CLAUDE_CODE_OAUTH_TOKEN", "os_user_login".
    pub credential_delivery: &'static str,
    pub serving_model_visible: bool,
    pub limit_signals: &'static [&'static str],
    pub commander_tool_lock: &'static str,
    /// Whether the CLI stops when it cannot turn on its sandbox. None: unknown.
    pub halts_without_sandbox: Option<bool>,
    pub cache_ttl_s: Option<u64>,
    pub catalog_cmd: Option<&'static [&'static str]>,
    /// Versions that passed conformance, e.g. ">=2.1.336,<2.2". Outside: refuse to start.
    pub tested_versions: &'static str,
    pub required_flags: &'static [&'static str],
    pub autoupdate_env: &'static [(&'static str, &'static str)],
    /// Workspace files the CLI feeds the model by itself at any depth (§7.2, §9.3), matched
    /// case-insensitively.
    pub workspace_rule_names: &'static [&'static str],
    /// The same, only at the top of the workdir.
    pub workspace_rule_root_names: &'static [&'static str],
    /// Text events are pieces of one streamed answer, joined with no separator.
    pub text_chunks: bool,
}

/// What detection found about an installed CLI (§4.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Detection {
    pub harness: String,
    pub exe: PathBuf,
    pub version: Option<String>,
    pub flags: BTreeSet<String>,
    pub missing_flags: Vec<String>,
    pub in_tested_range: bool,
    pub problems: Vec<Problem>,
    /// Outside `tested_versions` but in the caller's allowed set, so accepted.
    pub in_allowed_set: bool,
}

impl Detection {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Why an adapter could not build a launch from a spec (the reference raises `ValueError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchError(pub String);

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LaunchError {}

/// What every CLI adapter implements. Adapters do no I/O except reading files they are given.
pub trait WorkerAdapter: Send + Sync {
    fn harness(&self) -> &'static str;

    fn capability(&self) -> &Capability;

    /// argv, env and files for one launch. Sets `Launch::role` to `spec.role`.
    fn build_launch(&self, spec: &LaunchSpec) -> Result<Launch, LaunchError>;

    /// Problems that forbid spawning this launch (§7.2). Uses `launch.role`.
    fn precheck(&self, launch: &Launch) -> Vec<Problem>;

    /// One stdout line -> normalized events. Never fails on vendor input.
    fn parse_stdout_line(&self, line: &str) -> Vec<Event>;

    /// Known error lines of the stderr tail -> error events (§4.4: never model text).
    fn parse_stderr(&self, text: &str) -> Vec<Event>;

    /// Compare the init event with the launch. Any problem means harness drift (§7.2).
    fn check_init(&self, init: &Init, launch: &Launch) -> Vec<Problem>;

    /// One stream-json input message for `text`: exactly one line, no trailing newline. Only
    /// for `Stdin::Pipe` launches; a `Stdin::Prompt` launch takes the prompt as is.
    fn encode_user_message(&self, text: &str) -> String;

    /// Whether this adapter's `Usage::output_tokens` already hold the reasoning tokens it
    /// reports in `Usage::thinking_tokens`: a row of the capability table (§4.7), kept as a
    /// method so that adding it breaks no adapter. The default is `Unknown`; an adapter
    /// states `Included` or `Excluded` only for what its CLI was seen to report. Callers
    /// count output with `Usage::output_total`.
    fn thinking_in_output(&self) -> ThinkingInOutput {
        ThinkingInOutput::Unknown
    }

    /// Check a file of a persistent login home by content (`Launch::home_files`). `None`:
    /// the file is missing. Adapters without a login home keep the default.
    fn check_home_file(&self, _launch: &Launch, _path: &Path, _text: Option<&str>) -> Vec<Problem> {
        Vec::new()
    }

    /// Whether stderr shows the CLI waiting for an interactive login.
    fn login_prompt(&self, _stderr_text: &str) -> bool {
        false
    }
}
