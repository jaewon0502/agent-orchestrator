//! What a CLI adapter implements: the adapter trait, the launch types, the normalized event
//! types, the shared helpers adapters use (version ranges, `--help` reading, secret and
//! toolchain paths) and the harness registry. Contract lane (`c/` branches only).
//!
//! Ported from the Python reference `src/orch/types.py` and `src/orch/adapters/base.py`
//! (crates/orch-engine/PORTING.md S0b). The attempt outcome is not here: the engine's
//! `classify` chooses an `orch_contract::Outcome` from these events.

pub mod event;
pub mod launch;
pub mod paths;
pub mod version;

pub use event::{
    ApiRetry, Compaction, ErrorEvent, ErrorKind, ErrorSource, Event, EventBody, Init, McpServer,
    Problem, RateLimit, RateStatus, ResultEvent, Text, ThinkingInOutput, ToolResult, ToolUse,
    Usage,
};
pub use launch::{
    AuthCheckPoint, AuthConcurrency, Capability, Credential, Detection, Launch, LaunchError,
    LaunchSpec, Role, Stdin, WorkerAdapter,
};

/// The harness registry: every CLI orch can drive, by the name used in config, the database
/// and the contract (`offerings.harness`, `LimitRow` and the actions' `harness` field). Team A
/// owns the `claude` and `agy` adapters, Team B the `codex` one (docs/RUST_ARCHITECTURE.md §3).
pub const HARNESSES: &[&str] = &["claude", "agy", "codex"];

/// Whether `name` is a harness of the registry.
pub fn is_harness(name: &str) -> bool {
    HARNESSES.contains(&name)
}
