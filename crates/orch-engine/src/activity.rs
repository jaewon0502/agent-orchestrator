//! Lightweight live activity tracker for running cards (PORTING.md S5b 2-alpha, DESIGN.md §27.3).
//!
//! Maps normalized [`orch_harness::Event`] streams and engine-owned stages into bounded,
//! secret-redacted [`ActivityLine`] snapshots with idle-time detection and tool-call counting.

use std::collections::HashMap;

use orch_contract::text::strip_terminal_controls;
use orch_contract::{ActivityLine, ActivityVerb, DisplayText, MessageRef, TextOrigin};
use orch_harness::{Event, EventBody, RateStatus, ToolUse};

use crate::redact::redact;

/// Maximum UTF-8 bytes kept in [`ActivityLine::object`].
pub const MAX_OBJECT_BYTES: usize = 160;
/// Seconds without a worker event before a worker verb transitions to [`ActivityVerb::Idle`].
pub const IDLE_THRESHOLD_S: u64 = 30;

/// Classify a normalized tool invocation from any supported CLI harness (`claude`, `agy`, `codex`)
/// into a contract [`ActivityVerb`] and optional raw object string (path, pattern, or command).
#[must_use]
pub fn classify_tool_use(tool: &ToolUse) -> (ActivityVerb, Option<String>) {
    let name = tool.name.trim().to_ascii_lowercase();
    let str_field = |keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|k| {
            tool.input
                .get(*k)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    };

    if matches!(
        name.as_str(),
        "read"
            | "read_file"
            | "view_file"
            | "view_file_outline"
            | "view_code_item"
            | "glob"
            | "grep"
            | "grep_search"
            | "find_by_name"
            | "list_dir"
            | "ls"
            | "search"
    ) {
        let obj = str_field(&["file_path", "path", "pattern", "query", "target_file"]);
        return (ActivityVerb::Reading, obj);
    }

    if matches!(
        name.as_str(),
        "edit"
            | "edit_file"
            | "multi_edit"
            | "write"
            | "write_file"
            | "write_to_file"
            | "create_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "apply_patch"
            | "notebookedit"
    ) {
        let obj = str_field(&["file_path", "path", "target_file", "notebook_path"]);
        return (ActivityVerb::Editing, obj);
    }

    if matches!(
        name.as_str(),
        "bash" | "shell" | "run_command" | "exec_command" | "terminal" | "command"
    ) {
        let cmd = str_field(&["command", "cmd", "command_line"]);
        let verb = if cmd.as_deref().is_some_and(looks_like_test_command) {
            ActivityVerb::Testing
        } else {
            ActivityVerb::Running
        };
        return (verb, cmd);
    }

    (
        ActivityVerb::Running,
        (!tool.name.trim().is_empty()).then(|| tool.name.trim().to_owned()),
    )
}

fn looks_like_test_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("pytest")
        || lower.contains("cargo test")
        || lower.contains("cargo nextest")
        || lower.contains("vitest")
        || lower.contains("jest")
        || lower.contains("npm test")
        || lower.contains("npm run test")
        || lower.contains("pnpm test")
        || lower.contains("yarn test")
        || lower.contains("go test")
        || lower.contains("unittest")
        || lower.contains("playwright test")
}

/// Strip terminal control/escape sequences, redact secrets, keep the first non-empty line, and
/// bound to [`MAX_OBJECT_BYTES`] at a UTF-8 char boundary.
#[must_use]
pub fn sanitize_object(raw: &str) -> Option<DisplayText> {
    let stripped = strip_terminal_controls(raw);
    let redacted = redact(&stripped);
    let first_line = redacted
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut text = first_line.to_owned();
    let truncated = if text.len() > MAX_OBJECT_BYTES {
        let mut cut = MAX_OBJECT_BYTES;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        true
    } else {
        false
    };
    Some(DisplayText {
        text,
        origin: TextOrigin::Worker,
        tainted: true,
        truncated,
    })
}

#[derive(Clone, Debug)]
struct CardActivity {
    attempt_id: Option<String>,
    last_at: f64,
    verb: ActivityVerb,
    object: Option<DisplayText>,
    stage: Option<MessageRef>,
    tool_calls: i64,
}

/// Per-card in-memory activity tracker for projecting [`CardRow::activity`](orch_contract::CardRow::activity).
#[derive(Clone, Debug, Default)]
pub struct ActivityTracker {
    cards: HashMap<String, CardActivity>,
}

impl ActivityTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Initialize or reset tracking for a card's new worker attempt.
    pub fn start_attempt(
        &mut self,
        card_id: impl Into<String>,
        attempt_id: impl Into<String>,
        at: f64,
    ) {
        if !at.is_finite() {
            return;
        }
        self.cards.insert(
            card_id.into(),
            CardActivity {
                attempt_id: Some(attempt_id.into()),
                last_at: at,
                verb: ActivityVerb::Thinking,
                object: None,
                stage: None,
                tool_calls: 0,
            },
        );
    }

    /// Apply one normalized harness event to the tracked attempt for `card_id`.
    /// Ignores events with non-finite timestamps or mismatched `attempt_id`.
    pub fn record_harness_event(
        &mut self,
        card_id: &str,
        attempt_id: &str,
        event: &Event,
        at: f64,
    ) {
        if !at.is_finite() {
            return;
        }
        let entry = self
            .cards
            .entry(card_id.to_owned())
            .or_insert_with(|| CardActivity {
                attempt_id: Some(attempt_id.to_owned()),
                last_at: at,
                verb: ActivityVerb::Thinking,
                object: None,
                stage: None,
                tool_calls: 0,
            });
        if entry.attempt_id.as_deref() != Some(attempt_id) {
            return;
        }
        entry.last_at = at.max(entry.last_at);
        match &event.body {
            EventBody::Init(_) | EventBody::Text(_) => {
                entry.verb = ActivityVerb::Thinking;
                entry.object = None;
                entry.stage = None;
            }
            EventBody::ToolUse(tool) => {
                let (verb, raw_obj) = classify_tool_use(tool);
                entry.verb = verb;
                entry.object = raw_obj.as_deref().and_then(sanitize_object);
                entry.stage = None;
                entry.tool_calls = entry.tool_calls.saturating_add(1);
            }
            EventBody::ToolResult(_) => {
                entry.verb = ActivityVerb::Thinking;
                entry.object = None;
                entry.stage = None;
            }
            EventBody::RateLimit(rate) if rate.status == RateStatus::Rejected => {
                entry.verb = ActivityVerb::WaitingLimit;
                entry.object = None;
            }
            EventBody::ApiRetry(_) => {
                entry.verb = ActivityVerb::Retrying;
                entry.object = None;
            }
            EventBody::Compaction(_) => {
                entry.verb = ActivityVerb::Compacting;
                entry.object = None;
            }
            _ => {}
        }
    }

    /// Record an engine-owned lifecycle stage (`Checking`, `Judging`, `Merging`, `WaitingEnv`,
    /// `Proving`, `PremiseReview`) for `card_id`.
    pub fn set_engine_stage(
        &mut self,
        card_id: impl Into<String>,
        verb: ActivityVerb,
        stage: Option<MessageRef>,
        at: f64,
    ) {
        if !at.is_finite() {
            return;
        }
        let key = card_id.into();
        let entry = self.cards.entry(key).or_insert_with(|| CardActivity {
            attempt_id: None,
            last_at: at,
            verb,
            object: None,
            stage: None,
            tool_calls: 0,
        });
        entry.last_at = at.max(entry.last_at);
        entry.verb = verb;
        entry.object = None;
        entry.stage = stage;
    }

    /// Clear tracked activity when a card leaves active execution.
    pub fn finish_card(&mut self, card_id: &str) {
        self.cards.remove(card_id);
    }

    /// Project the current [`ActivityLine`] for `card_id` at `now`.
    #[must_use]
    pub fn snapshot_line(&self, card_id: &str, now: f64) -> Option<ActivityLine> {
        let entry = self.cards.get(card_id)?;
        let idle_s = if now.is_finite() {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                (now - entry.last_at).max(0.0) as u64
            }
        } else {
            0
        };
        let is_worker_verb = matches!(
            entry.verb,
            ActivityVerb::Reading
                | ActivityVerb::Editing
                | ActivityVerb::Testing
                | ActivityVerb::Running
                | ActivityVerb::Thinking
        );
        let verb = if is_worker_verb && idle_s >= IDLE_THRESHOLD_S {
            ActivityVerb::Idle
        } else {
            entry.verb
        };
        Some(ActivityLine {
            at: entry.last_at,
            verb,
            object: entry.object.clone(),
            stage: entry.stage.clone(),
            idle_s,
            tool_calls: entry.tool_calls,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_harness::{ApiRetry, Compaction, RateLimit, ToolResult};
    use serde_json::json;

    const NOW: f64 = 1_765_400_000.0;

    #[test]
    fn maps_harness_tool_uses_redacts_secrets_and_detects_idle() {
        let mut tracker = ActivityTracker::new();
        tracker.start_attempt("C00001", "A1", NOW);

        // Read tool -> Reading
        tracker.record_harness_event(
            "C00001",
            "A1",
            &Event::new(
                "claude",
                EventBody::ToolUse(ToolUse {
                    id: Some("t1".into()),
                    name: "Read".into(),
                    input: json!({"file_path": "src/api.rs"}),
                }),
            ),
            NOW + 2.0,
        );
        let line = tracker.snapshot_line("C00001", NOW + 3.0).unwrap();
        assert_eq!(line.verb, ActivityVerb::Reading);
        assert_eq!(line.object.as_ref().unwrap().text, "src/api.rs");
        assert_eq!(line.tool_calls, 1);
        assert_eq!(line.idle_s, 1);

        // Bash test command with ANSI escape + secret -> Testing with secret redacted
        tracker.record_harness_event(
            "C00001",
            "A1",
            &Event::new(
                "claude",
                EventBody::ToolUse(ToolUse {
                    id: Some("t2".into()),
                    name: "Bash".into(),
                    input: json!({"command": "\x1b[32mAPI=sk-ant-api03-AAAAAAAAAAAAAAAAAAAA cargo test -q"}),
                }),
            ),
            NOW + 5.0,
        );
        let line2 = tracker.snapshot_line("C00001", NOW + 6.0).unwrap();
        assert_eq!(line2.verb, ActivityVerb::Testing);
        assert_eq!(line2.tool_calls, 2);
        let obj = &line2.object.as_ref().unwrap().text;
        assert!(obj.contains("cargo test"));
        assert!(!obj.contains("sk-ant-api03-AAAAAAAAAAAAAAAAAAAA"));
        assert!(!obj.contains("\x1b"));

        // Mismatched attempt_id is ignored.
        tracker.record_harness_event(
            "C00001",
            "A_OTHER",
            &Event::new("claude", EventBody::ToolResult(ToolResult::default())),
            NOW + 7.0,
        );
        assert_eq!(
            tracker.snapshot_line("C00001", NOW + 8.0).unwrap().verb,
            ActivityVerb::Testing
        );

        // After IDLE_THRESHOLD_S without events, worker verb surfaces as Idle.
        let idle = tracker
            .snapshot_line("C00001", NOW + 5.0 + (IDLE_THRESHOLD_S as f64) + 2.0)
            .unwrap();
        assert_eq!(idle.verb, ActivityVerb::Idle);
        assert_eq!(idle.idle_s, IDLE_THRESHOLD_S + 2);
        assert_eq!(idle.tool_calls, 2);
    }

    #[test]
    fn tracks_rate_limit_retry_compaction_and_engine_stages() {
        let mut tracker = ActivityTracker::new();
        tracker.start_attempt("C00002", "A2", NOW);

        tracker.record_harness_event(
            "C00002",
            "A2",
            &Event::new(
                "claude",
                EventBody::RateLimit(RateLimit {
                    status: RateStatus::Rejected,
                    window: Some("five_hour".into()),
                    resets_at: None,
                    utilization: Some(1.0),
                    overage_enabled: None,
                    using_overage: None,
                }),
            ),
            NOW + 1.0,
        );
        assert_eq!(
            tracker.snapshot_line("C00002", NOW + 2.0).unwrap().verb,
            ActivityVerb::WaitingLimit
        );

        tracker.record_harness_event(
            "C00002",
            "A2",
            &Event::new("claude", EventBody::ApiRetry(ApiRetry::default())),
            NOW + 3.0,
        );
        assert_eq!(
            tracker.snapshot_line("C00002", NOW + 4.0).unwrap().verb,
            ActivityVerb::Retrying
        );

        tracker.record_harness_event(
            "C00002",
            "A2",
            &Event::new(
                "claude",
                EventBody::Compaction(Compaction {
                    trigger: Some("auto".into()),
                    pre_tokens: Some(100_000),
                }),
            ),
            NOW + 5.0,
        );
        assert_eq!(
            tracker.snapshot_line("C00002", NOW + 6.0).unwrap().verb,
            ActivityVerb::Compacting
        );

        // Engine stage (Judging) stays Judging even past IDLE_THRESHOLD_S.
        tracker.set_engine_stage("C00002", ActivityVerb::Judging, None, NOW + 10.0);
        let judging = tracker
            .snapshot_line("C00002", NOW + 10.0 + (IDLE_THRESHOLD_S as f64) + 5.0)
            .unwrap();
        assert_eq!(judging.verb, ActivityVerb::Judging);

        tracker.finish_card("C00002");
        assert!(tracker.snapshot_line("C00002", NOW + 100.0).is_none());
    }
}
