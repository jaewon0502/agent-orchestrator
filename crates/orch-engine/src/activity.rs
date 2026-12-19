//! Lightweight live activity tracker for running cards (PORTING.md S5b 2-alpha, DESIGN.md §27.3).
//!
//! Maps normalized [`orch_harness::Event`] streams and engine-owned stages into bounded,
//! secret-redacted [`ActivityLine`] snapshots with idle-time detection and tool-call counting.

use std::collections::HashMap;

use orch_contract::text::strip_terminal_controls;
use orch_contract::{ActivityLine, ActivityVerb, DisplayText, MessageRef, TextOrigin};
use orch_harness::{Event, EventBody, RateStatus, ToolUse};

use crate::redact::redact;

/// Maximum UTF-8 bytes kept in non-command [`ActivityLine::object`] values (e.g. file paths).
pub const MAX_OBJECT_BYTES: usize = 160;
/// Maximum Unicode scalar values kept in shell command [`ActivityLine::object`] values (DESIGN.md §26.2).
pub const MAX_COMMAND_CHARS: usize = 40;
/// Seconds without a worker event before a worker verb transitions to [`ActivityVerb::Idle`]
/// (strictly greater than 60 s per DESIGN.md §26.2).
pub const IDLE_THRESHOLD_S: u64 = 60;

/// Classify a normalized tool invocation from any supported CLI harness (`claude`, `agy`, `codex`)
/// into a contract [`ActivityVerb`] and optional raw object string (path, pattern, or command).
#[must_use]
pub fn classify_tool_use(tool: &ToolUse) -> (ActivityVerb, Option<String>) {
    let name = tool.name.trim().to_ascii_lowercase();
    let str_field = |keys: &[&str]| -> Option<String> {
        if let Some(s) = tool.input.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        keys.iter().find_map(|k| {
            tool.input
                .get(*k)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    };

    let extract_change_path = |val: &serde_json::Value| -> Option<String> {
        let from_arr = |arr: &[serde_json::Value]| -> Option<String> {
            arr.iter().find_map(|entry| match entry {
                serde_json::Value::String(s) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                }
                serde_json::Value::Object(map) => ["path", "file_path", "target_file", "file"]
                    .iter()
                    .find_map(|k| {
                        map.get(*k)
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    }),
                _ => None,
            })
        };
        if let Some(arr) = val.as_array() {
            return from_arr(arr);
        }
        if let Some(arr) = val.get("changes").and_then(serde_json::Value::as_array) {
            return from_arr(arr);
        }
        None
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
            | "file_change"
    ) {
        let obj = extract_change_path(&tool.input)
            .or_else(|| str_field(&["file_path", "path", "target_file", "notebook_path"]));
        return (ActivityVerb::Editing, obj);
    }

    if matches!(
        name.as_str(),
        "bash"
            | "shell"
            | "run_command"
            | "exec_command"
            | "command_execution"
            | "terminal"
            | "command"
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
    let clean = strip_terminal_controls(cmd);
    let Some(first_line) = clean.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return false;
    };
    split_shell_segments(first_line)
        .into_iter()
        .any(|segment| segment_matches_test_runner(&segment))
}

fn split_shell_segments(line: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                cur.push(ch);
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else {
                if ch == q {
                    quote = None;
                }
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                cur.push(ch);
            }
            ';' => {
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                }
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                }
            }
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        segments.push(cur);
    }
    segments
}

fn tokenize_argv(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut chars = segment.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn is_env_assignment(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key.chars().enumerate().all(|(i, c)| {
            c == '_' || (i == 0 && c.is_ascii_alphabetic()) || (i > 0 && c.is_ascii_alphanumeric())
        })
}

fn segment_matches_test_runner(segment: &str) -> bool {
    let tokens = tokenize_argv(segment);
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if is_env_assignment(tok) || tok == "env" {
            idx += 1;
            continue;
        }
        break;
    }
    let rest = &tokens[idx..];
    if rest.is_empty() {
        return false;
    }
    let bin = rest[0]
        .rsplit('/')
        .next()
        .unwrap_or(rest[0].as_str())
        .to_ascii_lowercase();
    let mut normalized: Vec<String> = Vec::with_capacity(rest.len());
    normalized.push(bin);
    for arg in &rest[1..] {
        normalized.push(arg.to_ascii_lowercase());
    }
    let refs: Vec<&str> = normalized.iter().map(String::as_str).collect();

    for (_, prefixes) in crate::cards::RUNNER_PREFIXES {
        for prefix in *prefixes {
            if refs.len() >= prefix.len() && &refs[..prefix.len()] == *prefix {
                return true;
            }
        }
    }

    const EXTRA_PREFIXES: &[&[&str]] = &[
        &["cargo", "test"],
        &["python", "-m", "unittest"],
        &["python3", "-m", "unittest"],
        &["npm", "test"],
        &["npm", "run", "test"],
        &["pnpm", "test"],
        &["pnpm", "run", "test"],
        &["yarn", "test"],
        &["playwright", "test"],
        &["npx", "playwright", "test"],
    ];
    EXTRA_PREFIXES
        .iter()
        .any(|prefix| refs.len() >= prefix.len() && &refs[..prefix.len()] == *prefix)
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

/// Strip terminal control/escape sequences, redact secrets, keep the first non-empty line, and
/// cap to the first [`MAX_COMMAND_CHARS`] characters (DESIGN.md §26.2).
#[must_use]
pub fn sanitize_command(raw: &str) -> Option<DisplayText> {
    let stripped = strip_terminal_controls(raw);
    let redacted = redact(&stripped);
    let first_line = redacted
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut chars = first_line.chars();
    let text: String = chars.by_ref().take(MAX_COMMAND_CHARS).collect();
    let truncated = chars.next().is_some();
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
                entry.object = raw_obj.as_deref().and_then(|raw| {
                    if matches!(verb, ActivityVerb::Testing | ActivityVerb::Running) {
                        sanitize_command(raw)
                    } else {
                        sanitize_object(raw)
                    }
                });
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
        let verb = if is_worker_verb && idle_s > IDLE_THRESHOLD_S {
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
        assert!(obj.chars().count() <= MAX_COMMAND_CHARS);
        assert!(!obj.contains("sk-ant-api03-AAAAAAAAAAAAAAAAAAAA"));
        assert!(!obj.contains('\x1b'));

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

        // Idle boundary per §26.2: strictly greater than 60s (30s and 60s stay Testing; 61s is Idle).
        let at_30 = tracker.snapshot_line("C00001", NOW + 5.0 + 30.0).unwrap();
        assert_eq!(at_30.verb, ActivityVerb::Testing);
        assert_eq!(at_30.idle_s, 30);

        let at_60 = tracker.snapshot_line("C00001", NOW + 5.0 + 60.0).unwrap();
        assert_eq!(at_60.verb, ActivityVerb::Testing);
        assert_eq!(at_60.idle_s, 60);

        let at_61 = tracker.snapshot_line("C00001", NOW + 5.0 + 61.0).unwrap();
        assert_eq!(at_61.verb, ActivityVerb::Idle);
        assert_eq!(at_61.idle_s, 61);
        assert_eq!(at_61.tool_calls, 2);
    }

    #[test]
    fn distinguishes_runner_prefix_and_caps_command_display_to_40_chars() {
        let mut tracker = ActivityTracker::new();
        tracker.start_attempt("C00003", "A3", NOW);

        // Non-runner commands mentioning "pytest" stay Running, not Testing.
        for cmd in ["echo pytest", "cat pytest.ini", "rg pytest src/"] {
            let (verb, _) = classify_tool_use(&ToolUse {
                id: None,
                name: "Bash".into(),
                input: json!({"command": cmd}),
            });
            assert_eq!(
                verb,
                ActivityVerb::Running,
                "command {cmd:?} must be Running"
            );
        }

        // Actual runner prefixes (including env prefix and chained cd) classify as Testing.
        for cmd in [
            "pytest -q tests/test_api.py",
            "python3 -m pytest -q",
            "cd sub && cargo nextest run",
            "API=sk-ant-api03-AAAAAAAAAAAAAAAAAAAA cargo test -q",
        ] {
            let (verb, _) = classify_tool_use(&ToolUse {
                id: None,
                name: "Bash".into(),
                input: json!({"command": cmd}),
            });
            assert_eq!(
                verb,
                ActivityVerb::Testing,
                "command {cmd:?} must be Testing"
            );
        }

        // Command display is redacted first, then truncated to 40 chars.
        let long_cmd =
            "pytest tests/very_long_directory_name/test_something_extremely_verbose.py -k foo";
        tracker.record_harness_event(
            "C00003",
            "A3",
            &Event::new(
                "claude",
                EventBody::ToolUse(ToolUse {
                    id: Some("t3".into()),
                    name: "Bash".into(),
                    input: json!({"command": long_cmd}),
                }),
            ),
            NOW + 1.0,
        );
        let line = tracker.snapshot_line("C00003", NOW + 2.0).unwrap();
        assert_eq!(line.verb, ActivityVerb::Testing);
        let obj = line.object.as_ref().unwrap();
        assert_eq!(obj.text.chars().count(), 40);
        assert!(obj.truncated);
    }

    #[test]
    fn handles_codex_command_execution_string_and_file_change_changes_array() {
        let mut tracker = ActivityTracker::new();
        tracker.start_attempt("C00004", "A4", NOW);

        // Codex command_execution with string input "pytest -q" -> Testing + "pytest -q".
        tracker.record_harness_event(
            "C00004",
            "A4",
            &Event::new(
                "codex",
                EventBody::ToolUse(ToolUse {
                    id: Some("cmd1".into()),
                    name: "command_execution".into(),
                    input: json!("pytest -q"),
                }),
            ),
            NOW + 1.0,
        );
        let line1 = tracker.snapshot_line("C00004", NOW + 2.0).unwrap();
        assert_eq!(line1.verb, ActivityVerb::Testing);
        assert_eq!(line1.object.as_ref().unwrap().text, "pytest -q");

        // Codex command_execution with "echo pytest" + secret -> Running + redacted command.
        tracker.record_harness_event(
            "C00004",
            "A4",
            &Event::new(
                "codex",
                EventBody::ToolUse(ToolUse {
                    id: Some("cmd2".into()),
                    name: "command_execution".into(),
                    input: json!("echo pytest sk-ant-api03-AAAAAAAAAAAAAAAAAAAA"),
                }),
            ),
            NOW + 3.0,
        );
        let line2 = tracker.snapshot_line("C00004", NOW + 4.0).unwrap();
        assert_eq!(line2.verb, ActivityVerb::Running);
        let text2 = &line2.object.as_ref().unwrap().text;
        assert!(text2.starts_with("echo pytest "));
        assert!(!text2.contains("sk-ant-api03-AAAAAAAAAAAAAAAAAAAA"));
        assert!(text2.chars().count() <= MAX_COMMAND_CHARS);

        // Codex file_change with changes array -> Editing + extracted path.
        tracker.record_harness_event(
            "C00004",
            "A4",
            &Event::new(
                "codex",
                EventBody::ToolUse(ToolUse {
                    id: Some("fc1".into()),
                    name: "file_change".into(),
                    input: json!([{"path": "src/worker/events.rs", "kind": "update"}]),
                }),
            ),
            NOW + 5.0,
        );
        let line3 = tracker.snapshot_line("C00004", NOW + 6.0).unwrap();
        assert_eq!(line3.verb, ActivityVerb::Editing);
        assert_eq!(line3.object.as_ref().unwrap().text, "src/worker/events.rs");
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
