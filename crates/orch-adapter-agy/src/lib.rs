//! Google subscription workers and read-only judges using the Antigravity CLI.
//! The engine owns process supervision and the exclusive seat lease. This
//! adapter never selects launch binaries, reads credentials or runs a CLI.

mod home;
mod launch;
mod output;
mod quota;

use std::path::Path;

use orch_harness::{
    AuthCheckPoint, AuthConcurrency, Capability, Event, Init, LaunchSpec, Problem, WorkerAdapter,
};
use serde_json::json;

pub use home::{finish_home, prepare_home};
pub use orch_harness::{Launch, LaunchError};
pub use output::usage_auth_error;
pub use quota::{quota_headroom, quota_windows, usage_ready};

const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

const CAPABILITY: Capability = Capability {
    harness: "agy",
    auth_check_point: AuthCheckPoint::PrestartOnly,
    auth_concurrency: AuthConcurrency::PerHome,
    credential_delivery: "os_user_login",
    serving_model_visible: false,
    limit_signals: &["agy usage", "AGY_ERROR", "exit 3"],
    commander_tool_lock: "settings_permissions_deny+dedicated_login_home",
    halts_without_sandbox: Some(false),
    cache_ttl_s: Some(300),
    catalog_cmd: Some(&["models"]),
    tested_versions: ">=1.5.24,<=1.5.25",
    required_flags: &[
        "-p",
        "--output-format",
        "--input-format",
        "--disable-slash-commands",
        "--settings",
        "--log-file",
        "--mode",
        "--model",
        "--effort",
        "--sandbox",
        "--json-schema",
    ],
    autoupdate_env: &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")],
    workspace_rule_names: &["AGENTS.md", "GEMINI.md", ".agents", ".agent"],
    workspace_rule_root_names: &["_agents", "_agent"],
    text_chunks: true,
};

/// The subscription-only adapter. Neither API keys nor credit overages are enabled.
#[derive(Clone, Copy, Default)]
pub struct AgyAdapter;

impl WorkerAdapter for AgyAdapter {
    fn harness(&self) -> &'static str {
        CAPABILITY.harness
    }

    fn capability(&self) -> &Capability {
        &CAPABILITY
    }

    fn build_launch(&self, spec: &LaunchSpec) -> Result<Launch, LaunchError> {
        launch::build(spec)
    }

    fn precheck(&self, launch: &Launch) -> Vec<Problem> {
        launch::precheck(launch)
    }

    fn check_home_file(&self, launch: &Launch, path: &Path, text: Option<&str>) -> Vec<Problem> {
        home::check(launch, path, text)
    }

    fn check_init(&self, init: &Init, launch: &Launch) -> Vec<Problem> {
        launch::check_init(init, launch)
    }

    fn parse_stdout_line(&self, line: &str) -> Vec<Event> {
        output::stdout(line)
    }

    fn parse_stderr(&self, text: &str) -> Vec<Event> {
        output::stderr(text)
    }

    fn login_prompt(&self, text: &str) -> bool {
        output::login_prompt(text)
    }

    fn encode_user_message(&self, text: &str) -> String {
        json!({"event":"user","message":{"content":text}}).to_string()
    }
}
