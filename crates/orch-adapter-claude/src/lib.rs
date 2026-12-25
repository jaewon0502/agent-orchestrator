//! Claude Code subscription adapter for one read-only review or one worktree turn.
//! The engine owns the process, file permissions, input lifetime and classification.

mod launch;
mod output;
mod permissions;

pub use output::signed_out;

use std::hash::{BuildHasher, RandomState};

use orch_harness::{
    AuthCheckPoint, AuthConcurrency, Capability, Event, Init, Launch, LaunchError, LaunchSpec,
    Problem, WorkerAdapter,
};
use serde_json::json;

#[derive(Clone, Copy, Debug, Default)]
pub struct ClaudeAdapter;

impl ClaudeAdapter {
    /// The OS user's existing Claude login. No secret value crosses this interface.
    pub const CREDENTIAL_KIND: &'static str = "claude_os_login";
}

const CAPABILITY: Capability = Capability {
    harness: "claude",
    auth_check_point: AuthCheckPoint::InitEvent,
    auth_concurrency: AuthConcurrency::Shared,
    credential_delivery: "os_user_login",
    serving_model_visible: true,
    limit_signals: &[
        "rate_limit_event",
        "system/api_retry",
        "assistant.error",
        "result.is_error",
    ],
    commander_tool_lock: "unsupported",
    halts_without_sandbox: None,
    cache_ttl_s: Some(3600),
    catalog_cmd: None,
    tested_versions: ">=2.1.336,<=2.1.337",
    required_flags: &[
        "-p",
        "--output-format",
        "--input-format",
        "--verbose",
        "--model",
        "--effort",
        "--permission-prompts",
        "--restricted",
        "--tools",
        "--strict-mcp-config",
        "--mcp-config",
        "--settings",
        "--setting-sources",
        "--exclude-dynamic-system-prompt-sections",
        "--safe-mode",
        "--json-schema",
    ],
    autoupdate_env: &[("DISABLE_AUTOUPDATER", "1")],
    workspace_rule_names: &[
        "CLAUDE.md",
        "CLAUDE.local.md",
        ".claude",
        "AGENTS.md",
        ".agents",
    ],
    workspace_rule_root_names: &[],
    text_chunks: false,
};

impl WorkerAdapter for ClaudeAdapter {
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

    fn parse_stdout_line(&self, line: &str) -> Vec<Event> {
        output::parse(line)
    }

    fn parse_stderr(&self, text: &str) -> Vec<Event> {
        output::stderr(text)
    }

    fn check_init(&self, init: &Init, launch: &Launch) -> Vec<Problem> {
        launch::check_init(init, launch)
    }

    fn encode_user_message(&self, text: &str) -> String {
        // A fresh correlation id in SDKUserMessage UUID form. client_composed
        // requests verbatim delivery, including initial slashes and @paths.
        let hi = RandomState::new().hash_one(());
        let lo = RandomState::new().hash_one(());
        let id = format!(
            "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
            hi >> 32,
            (hi >> 16) & 0xffff,
            hi & 0xfff,
            ((lo >> 48) & 0x3fff) | 0x8000,
            lo & 0xffff_ffff_ffff
        );
        json!({
            "type": "user", "message": {"role": "user", "content": text},
            "parent_tool_use_id": null, "uuid": id, "client_composed": true
        })
        .to_string()
    }
}
