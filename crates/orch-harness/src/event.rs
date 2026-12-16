//! Normalized CLI events (Python reference `src/orch/types.py`, DESIGN.md §1.6, §7.2, §16.8).
//!
//! Every adapter turns its CLI's own output into these events, so the rest of the engine never
//! reads a vendor format. The attempt outcome (`orch_contract::Outcome`) is chosen from them by
//! the engine's `classify`; this crate does not depend on `orch-contract`
//! (docs/RUST_ARCHITECTURE.md §5).

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A rate-limit signal's state as the CLI reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum RateStatus {
    #[serde(rename = "allowed")]
    Allowed,
    #[serde(rename = "allowed_warning")]
    Warning,
    #[serde(rename = "rejected")]
    Rejected,
    #[serde(rename = "unknown")]
    Unknown,
}

/// Vendor-neutral error kinds. The engine's `classify` maps them to an outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorKind {
    /// 429: transient or exhaustion, decided with other signals (§4.4).
    RateLimit,
    /// 529.
    Overloaded,
    /// An explicit usage limit was reached.
    Quota,
    /// `billing_error`.
    Billing,
    /// Plan usage used up; credits are needed to continue.
    CreditsRequired,
    Auth,
    ModelNotFound,
    /// 5xx other than 529.
    Server,
    Network,
    InvalidRequest,
    ContentBlocked,
    /// The CLI's own time limit (agy `--print-timeout`).
    Timeout,
    /// The CLI refused or misapplied the launch: a rejected or unknown flag, settings not in
    /// effect, a startup failure. Classified as harness drift (§5).
    Harness,
    /// The vendor no longer accepts this CLI version (a forced upgrade, §4.7).
    UpgradeRequired,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    pub name: String,
    /// As reported, e.g. "connected", "failed".
    #[serde(default)]
    pub status: Option<String>,
}

/// How an adapter's `Usage::thinking_tokens` relate to its `Usage::output_tokens`
/// (`WorkerAdapter::thinking_in_output`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ThinkingInOutput {
    /// `output_tokens` already holds them: `thinking_tokens` is a breakdown, never added.
    Included,
    /// `output_tokens` leaves them out: the output is the sum of the two.
    Excluded,
    /// Not confirmed for this CLI. The output is `output_tokens` alone, so reasoning is
    /// never counted twice; it may be undercounted until the adapter states otherwise.
    #[default]
    Unknown,
}

/// Token counts of one result. Callers count output with `Usage::output_total`, never by
/// adding `thinking_tokens` to `output_tokens` themselves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Usage {
    /// Input that was neither read from nor written to the cache, which the engine adds to
    /// the cache counts. An adapter whose CLI reports an inclusive total subtracts the
    /// cache counts (Codex `cached_input_tokens`); agy's stay as reported until confirmed
    /// (P0-CONFIRM in the reference).
    pub input_tokens: u64,
    /// As the CLI reports it. Whether it holds `thinking_tokens` is the adapter's
    /// `WorkerAdapter::thinking_in_output`.
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Reasoning tokens when the CLI reports a count of them (agy `thinking_tokens`, Codex
    /// `reasoning_output_tokens`), else 0.
    pub thinking_tokens: u64,
}

impl Usage {
    /// Output tokens with reasoning counted once, by the adapter's `thinking`:
    /// `output_tokens` when `Included` or `Unknown`, `output_tokens + thinking_tokens` when
    /// `Excluded`. None when the counts contradict `Included` (`thinking_tokens` above
    /// `output_tokens`) or the sum overflows; the caller takes such a report as drift.
    #[must_use]
    pub fn output_total(&self, thinking: ThinkingInOutput) -> Option<u64> {
        match thinking {
            ThinkingInOutput::Included => {
                (self.thinking_tokens <= self.output_tokens).then_some(self.output_tokens)
            }
            ThinkingInOutput::Excluded => self.output_tokens.checked_add(self.thinking_tokens),
            ThinkingInOutput::Unknown => Some(self.output_tokens),
        }
    }
}

/// One normalized event. `raw` keeps the vendor object and is ignored by `==` and left out of
/// `Debug`, as in the reference (`compare=False, repr=False`).
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub harness: String,
    #[serde(default)]
    pub raw: Option<Value>,
    pub body: EventBody,
}

impl PartialEq for Event {
    fn eq(&self, other: &Self) -> bool {
        self.harness == other.harness && self.body == other.body
    }
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The vendor object may echo anything the CLI saw, so it stays out of logs.
        f.debug_struct("Event")
            .field("harness", &self.harness)
            .field("body", &self.body)
            .finish_non_exhaustive()
    }
}

impl Event {
    pub fn new(harness: impl Into<String>, body: EventBody) -> Self {
        Self {
            harness: harness.into(),
            raw: None,
            body,
        }
    }

    #[must_use]
    pub fn with_raw(mut self, raw: Value) -> Self {
        self.raw = Some(raw);
        self
    }
}

/// The kinds of normalized event, tagged by `event` (not `kind`, which `ErrorEvent` uses for
/// its error class).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventBody {
    Init(Init),
    Text(Text),
    ToolUse(ToolUse),
    ToolResult(ToolResult),
    RateLimit(RateLimit),
    ApiRetry(ApiRetry),
    Result(ResultEvent),
    Compaction(Compaction),
    Error(ErrorEvent),
    /// A line or object the adapter does not understand. Kept, never dropped.
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Init {
    pub session_id: Option<String>,
    pub cli_version: Option<String>,
    /// Model the CLI says it will use. Not proof of the serving model (§1.7).
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    pub tools: Vec<String>,
    pub mcp_servers: Vec<McpServer>,
    /// Claude `apiKeySource`. None when the CLI does not report it (agy).
    pub auth_source: Option<String>,
    pub cwd: Option<String>,
    pub slash_commands: Vec<String>,
    /// Sandbox state as reported in init, lower case ("enabled", "unavailable", ...). None:
    /// not reported.
    pub sandbox: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Text {
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolUse {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub input: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolResult {
    pub tool_use_id: Option<String>,
    pub is_error: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    pub status: RateStatus,
    /// Provider window name as given, e.g. "five_hour", "seven_day".
    #[serde(default)]
    pub window: Option<String>,
    /// Epoch seconds.
    #[serde(default)]
    pub resets_at: Option<f64>,
    /// 0.0 to 1.0.
    #[serde(default)]
    pub utilization: Option<f64>,
    #[serde(default)]
    pub overage_enabled: Option<bool>,
    #[serde(default)]
    pub using_overage: Option<bool>,
}

/// The CLI retried by itself. Never a reason to slow down (§4.4, §17.6).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiRetry {
    pub attempt: Option<u64>,
    pub max_retries: Option<u64>,
    pub delay_ms: Option<u64>,
    pub http_status: Option<u16>,
    pub error_kind: ErrorKind,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultEvent {
    pub is_error: bool,
    /// Claude result subtype, or agy finished reason.
    #[serde(default)]
    pub subtype: Option<String>,
    #[serde(default)]
    pub num_turns: Option<u64>,
    #[serde(default)]
    pub usage: Option<Usage>,
    /// Only models the CLI reports as having served the turn. Empty: requested model, serving
    /// model not confirmed (§4.6).
    #[serde(default)]
    pub served_models: Vec<String>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// Claude `permission_denials` or agy `denied_actions`. Non-empty means the run did not
    /// complete even when the exit code is 0 (§1.9, §7.2).
    #[serde(default)]
    pub denials: Vec<Value>,
    #[serde(default)]
    pub text: Option<String>,
    /// `--json-schema` output when present.
    #[serde(default)]
    pub structured: Option<Value>,
}

/// The CLI compacted its context (§16.9).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Compaction {
    /// "auto" or "manual" as reported.
    pub trigger: Option<String>,
    pub pre_tokens: Option<u64>,
}

/// Where an error was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorSource {
    Stream,
    Stderr,
    Exit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorEvent {
    pub kind: ErrorKind,
    pub source: ErrorSource,
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub message: String,
}

/// A reason to refuse a launch or to stop a run as harness drift.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Problem {
    pub code: String,
    #[serde(default)]
    pub detail: String,
}

impl Problem {
    pub fn new(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            detail: detail.into(),
        }
    }
}
