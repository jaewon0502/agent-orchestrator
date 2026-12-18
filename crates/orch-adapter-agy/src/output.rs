//! Stream-json through 1.5.25. Only CLI diagnostics classify failures.
//! A model's answer can mention any HTTP status or print a fake diagnostic.

use orch_harness::{
    ErrorEvent, ErrorKind, ErrorSource, Event, EventBody, Init, McpServer, ResultEvent, Text,
    ToolResult, ToolUse, Usage, version::is_upgrade_required,
};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

fn field(obj: &Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|k| {
        obj[*k]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

fn named(value: &Value) -> Vec<McpServer> {
    match value {
        Value::Object(values) => values
            .iter()
            .map(|(name, obj)| McpServer {
                name: name.clone(),
                status: obj
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| field(obj, &["status"])),
            })
            .collect(),
        Value::Array(values) => values
            .iter()
            .filter_map(|obj| {
                Some(McpServer {
                    name: obj
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| field(obj, &["name"]))?,
                    status: field(obj, &["status"]),
                })
            })
            .collect(),
        _ => vec![],
    }
}

fn sandbox(obj: &Value) -> Option<String> {
    if let Some(b) = obj["sandbox_available"].as_bool() {
        return Some(if b { "available" } else { "unavailable" }.into());
    }
    let state = obj
        .get("sandbox_status")
        .filter(|s| !s.is_null())
        .unwrap_or(&obj["sandbox"]);
    if state["available"] == false {
        return Some("unavailable".into());
    }
    if let Some(b) = state.as_bool().or_else(|| state["enabled"].as_bool()) {
        return Some(if b { "enabled" } else { "disabled" }.into());
    }
    if state["available"] == true {
        return Some("available".into());
    }
    let word = state.as_str()?.trim().to_ascii_lowercase();
    match word.as_str() {
        "" => None,
        "on" | "true" => Some("enabled".into()),
        "off" | "false" => Some("disabled".into()),
        "not_available" | "not-available" => Some("unavailable".into()),
        _ => Some(word),
    }
}

fn init(obj: &Value) -> Init {
    Init {
        session_id: field(obj, &["conversation_id", "session_id"]),
        cli_version: field(obj, &["version", "cli_version"]),
        model: field(obj, &["model"]),
        permission_mode: field(obj, &["permission_mode", "agent_mode", "mode"]),
        cwd: field(obj, &["cwd", "workspace"]),
        tools: named(&obj["tools"])
            .into_iter()
            .map(|entry| entry.name)
            .collect(),
        mcp_servers: named(&obj["mcp_servers"]),
        sandbox: sandbox(obj),
        ..Init::default()
    }
}

fn step(body: &Value) -> Vec<EventBody> {
    let mut events = Vec::new();
    if let Some(text) = field(body, &["text_delta", "delta", "text"]) {
        events.push(EventBody::Text(Text { text }));
    }
    let state = field(body, &["status", "state"]).map(|s| s.to_ascii_lowercase());
    let status = state.as_deref().and_then(|s| s.rsplit("status_").next());
    let error = matches!(
        status,
        Some("error" | "failed" | "canceled" | "cancelled" | "denied")
    );
    let terminal = error
        || matches!(
            status,
            Some("done" | "completed" | "complete" | "success" | "succeeded")
        );
    let tool = &body["tool_info"];
    if tool.is_object() {
        // Report the call at every state, from the first one, so the engine
        // can stop a forbidden call before it finishes. Every report of one
        // call carries the same id, and the engine counts each id once.
        let id = field(tool, &["id", "tool_call_id"]).or_else(|| {
            let n = body.get("step_index").or_else(|| body.get("step_id"))?;
            n.as_str()
                .map(str::to_owned)
                .or_else(|| n.as_i64().map(|v| v.to_string()))
        });
        events.push(EventBody::ToolUse(ToolUse {
            id: id.clone(),
            name: field(tool, &["name", "tool_name"]).unwrap_or_else(|| "unknown".into()),
            input: tool["parameters"].clone(),
        }));
        if terminal {
            let reported_error = match &tool["error"] {
                Value::Null | Value::Bool(false) => false,
                Value::String(s) => !s.is_empty(),
                Value::Object(o) => !o.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Number(n) => n.as_f64() != Some(0.),
                _ => true,
            };
            events.push(EventBody::ToolResult(ToolResult {
                tool_use_id: id,
                is_error: error || reported_error,
            }));
        }
    } else if events.is_empty() && (terminal || status.is_none() || body["step_type"].is_null()) {
        events.push(EventBody::Unknown);
    }
    events
}

fn result(obj: &Value) -> Vec<EventBody> {
    // Only an explicit successful completion can carry a trusted report.
    let status_error = obj["status"] != "SUCCESS"
        || obj.get("denied_actions").is_some_and(|v| !v.is_array())
        || obj
            .get("finished_reason")
            .is_some_and(|v| !v.is_null() && !v.is_string());
    let subtype = field(obj, &["finished_reason"]);
    let usage = obj.get("usage").filter(|u| u.is_object()).map(|u| Usage {
        input_tokens: u["input_tokens"].as_u64().unwrap_or(0),
        output_tokens: u["output_tokens"].as_u64().unwrap_or(0),
        cache_read_tokens: u["cache_read_tokens"].as_u64().unwrap_or(0),
        thinking_tokens: u["thinking_tokens"].as_u64().unwrap_or(0),
        ..Usage::default()
    });
    let structured = obj
        .get("structured_output")
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| v.clone())
        });
    let mut events = vec![EventBody::Result(ResultEvent {
        is_error: status_error || subtype.is_some(),
        subtype,
        num_turns: obj["num_turns"].as_u64(),
        usage,
        denials: obj["denied_actions"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        text: field(obj, &["result", "response", "text"]),
        structured,
        // agy does not attest which model served the turn.
        ..ResultEvent::default()
    })];
    if status_error
        && obj["error"]
            .as_str()
            .is_some_and(|text| login_error(&text.to_ascii_lowercase()))
    {
        events.push(error_body(ErrorKind::Auth, None, ErrorSource::Stream));
    }
    events
}

pub(super) fn stdout(line: &str) -> Vec<Event> {
    if line.trim().is_empty() {
        return vec![];
    }
    let raw: Value = serde_json::from_str(line).unwrap_or_else(|_| Value::String(line.into()));
    let kind = raw["type"]
        .as_str()
        .or_else(|| raw["event"].as_str())
        .unwrap_or_default();
    let bodies = match kind {
        "init" | "result" => {
            // Both the original flat shape and the recorded nested envelope.
            let mut merged = raw.clone();
            if let Some(inner) = raw[kind].as_object()
                && let Some(outer) = merged.as_object_mut()
            {
                outer.extend(inner.clone());
            }
            if kind == "init" {
                vec![EventBody::Init(init(&merged))]
            } else {
                result(&merged)
            }
        }
        "step_update" => step(
            raw.get("step_update")
                .filter(|s| s.is_object())
                .unwrap_or(&raw),
        ),
        _ => vec![EventBody::Unknown],
    };
    bodies
        .into_iter()
        .map(|b| Event::new("agy", b).with_raw(raw.clone()))
        .collect()
}

fn contains(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| text.contains(n))
}

fn login_error(text: &str) -> bool {
    contains(
        text,
        &[
            "not logged in and no controlling terminal",
            "not signed in",
            "authentication required",
            "run 'agy' to log in",
            "authentication timed out",
            "authentication failed or timed out",
            "authentication interrupted",
        ],
    )
}

pub(super) fn login_prompt(text: &str) -> bool {
    contains(
        &text.to_ascii_lowercase(),
        &[
            "authentication required",
            "please visit the url to log in",
            "run 'agy' to log in",
            "waiting for authentication",
            "accounts.google.com/o/oauth2",
        ],
    )
}

fn flatten(value: &Value, text: &mut String) {
    match value {
        Value::Object(map) => {
            for v in map.values() {
                flatten(v, text);
            }
        }
        Value::Array(values) => {
            for v in values {
                flatten(v, text);
            }
        }
        Value::String(s) => {
            text.push_str(s);
            text.push(' ');
        }
        other => {
            text.push_str(&other.to_string());
            text.push(' ');
        }
    }
}

static HTTP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:http|status|code)[ :=]*([45]\d\d)\b|\(([45]\d\d)\)").unwrap()
});
static BARE_HTTP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^\w.-])([45]\d\d)(?:$|[^\w.-])").unwrap());

fn classify(payload: &Value) -> (ErrorKind, Option<u16>) {
    use ErrorKind::*;
    let mut http = None;
    let mut grpc = None;
    for key in [
        "http_status",
        "http_code",
        "status_code",
        "httpStatus",
        "code",
        "grpc_code",
        "status",
    ] {
        match payload[key].as_u64() {
            Some(v @ 100..=599) if http.is_none() => http = Some(v as u16),
            Some(v @ 0..=16) if grpc.is_none() => grpc = Some(v),
            _ => {}
        }
    }
    let mut text = String::new();
    flatten(payload, &mut text);
    text.make_ascii_lowercase();
    if http.is_none() {
        http = HTTP
            .captures(&text)
            .or_else(|| {
                (!payload.is_object())
                    .then(|| BARE_HTTP.captures(&text))
                    .flatten()
            })
            .and_then(|c| c.get(1).or_else(|| c.get(2))?.as_str().parse().ok());
    }
    let has = |terms: &[&str]| contains(&text, terms);
    let kind = if payload.get("tasks").is_some()
        || has(&["print timeout", "print_timeout", "print-timeout"])
    {
        Timeout
    } else if has(&["credits balance", "out of credits", "ai credits"]) {
        CreditsRequired
    } else if has(&["prepaid", "spend cap", "spend-cap", "billing"]) {
        Billing
    } else if has(&[
        "exhausted your quota",
        "quota exhausted",
        "quota exceeded",
        "weekly quota",
        "usage limit",
    ]) {
        Quota
    } else if http == Some(429)
        || grpc == Some(8)
        || has(&["resource_exhausted", "rate limit", "too many requests"])
    {
        RateLimit
    } else if matches!(http, Some(401 | 403))
        || matches!(grpc, Some(7 | 16))
        || has(&[
            "unauthenticated",
            "permission_denied",
            "not logged in",
            "not signed in",
            "authentication",
            "sign in again",
        ])
    {
        Auth
    } else if http == Some(404)
        || grpc == Some(5)
        || has(&["not_found", "model not found", "unknown model"])
    {
        ModelNotFound
    } else if has(&[
        "safety",
        "content policy",
        "prohibited_content",
        "prohibited content",
        "recitation",
    ]) {
        ContentBlocked
    } else if http.is_some_and(|v| v >= 500)
        || matches!(grpc, Some(4 | 13 | 14))
        || has(&["unavailable", "internal", "deadline_exceeded"])
    {
        Server
    } else if has(&[
        "connection refused",
        "connection reset",
        "no such host",
        "dial tcp",
        "network is unreachable",
        "tls handshake",
        "i/o timeout",
    ]) {
        Network
    } else if http == Some(400)
        || matches!(grpc, Some(3 | 9))
        || has(&["invalid_argument", "failed_precondition"])
    {
        InvalidRequest
    } else {
        Unknown
    };
    (kind, http)
}

// A diagnostic may include a login URL or secret. Keep only the category.
fn error_body(kind: ErrorKind, http_status: Option<u16>, source: ErrorSource) -> EventBody {
    EventBody::Error(ErrorEvent {
        kind,
        http_status,
        source,
        message: String::new(),
    })
}

pub(super) fn stderr(text: &str) -> Vec<Event> {
    use ErrorKind::*;
    let mut timeout_seen = false;
    let mut events = Vec::new();
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let (kind, http) = if let Some((_, data)) = line.split_once("AGY_ERROR:") {
            classify(
                &serde_json::from_str(data.trim()).unwrap_or_else(|_| Value::String(data.into())),
            )
        } else if line.contains("[agy] print timeout after") {
            (Timeout, None)
        } else if is_upgrade_required(line) {
            (UpgradeRequired, None)
        } else if contains(
            &lower,
            &[
                "is unavailable (terminal sandbox unavailable)",
                "terminal sandbox is not available",
            ],
        ) {
            (Harness, None)
        } else if login_error(&lower) {
            (Auth, None)
        } else {
            continue;
        };
        if kind == Timeout && std::mem::replace(&mut timeout_seen, true) {
            continue;
        }
        events.push(Event::new(
            "agy",
            error_body(kind, http, ErrorSource::Stderr),
        ));
    }
    events
}

/// Classify only failed account probes. A bare status number does not
/// distinguish an expired login from a proxy or transport failure.
#[must_use]
pub fn usage_auth_error(text: &str) -> bool {
    static AUTH_WORDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)log(?:ged)?[ -]?in|sign(?:ed)?[ -]?in|unauthenticated|unauthori[sz]ed|authenticat")
            .unwrap()
    });
    stderr(text)
        .iter()
        .any(|event| matches!(&event.body, EventBody::Error(err) if err.kind == ErrorKind::Auth))
        || text.lines().any(|line| {
            AUTH_WORDS.is_match(line)
                && classify(&Value::String(line.trim().to_owned())).0 == ErrorKind::Auth
        })
}
