//! Normalize Claude's stream-json. Only vendor error envelopes and known
//! diagnostics classify errors. Never echo a raw diagnostic into an event.

use std::sync::LazyLock;

use orch_harness::{
    ApiRetry, Compaction, ErrorEvent, ErrorKind, ErrorSource, Event, EventBody, Init, McpServer,
    RateLimit, RateStatus, ResultEvent, Text, ToolResult, ToolUse, Usage, version,
};
use regex::Regex;
use serde_json::Value;

use super::CAPABILITY;

fn error(kind: ErrorKind) -> EventBody {
    EventBody::Error(ErrorEvent {
        kind,
        source: ErrorSource::Stream,
        message: String::new(),
        http_status: None,
    })
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn count(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        let n = v.as_f64()?;
        (v.is_f64() && (0.0..u64::MAX as f64).contains(&n) && n.fract() == 0.).then_some(n as u64)
    })
}

/// Whether what `claude auth status` printed says that nobody is logged in. The command ends
/// with an error for that, and for any other trouble too, which says nothing of the login.
#[must_use]
pub fn signed_out(status: &str) -> bool {
    serde_json::from_str::<Value>(status)
        .is_ok_and(|v| v["loggedIn"] == false || v["authMethod"] == "none")
}

pub(super) fn parse(line: &str) -> Vec<Event> {
    let line = line.trim();
    if line.is_empty() {
        return Vec::new();
    }
    let Ok(obj) = serde_json::from_str::<Value>(line) else {
        return vec![Event::new(CAPABILITY.harness, EventBody::Unknown)];
    };
    let events = match obj["type"].as_str() {
        Some("system") => vec![system(&obj)],
        Some("assistant") => assistant(&obj),
        Some("user") => return user(&obj),
        Some("result") => result(&obj),
        Some("rate_limit_event") => limit(&obj["rate_limit_info"]),
        _ => vec![EventBody::Unknown],
    };
    // A frame may contain many blocks. Keep one parsed body per block
    // without cloning the entire prompt or transcript into every event.
    events
        .into_iter()
        .map(|body| Event::new(CAPABILITY.harness, body))
        .collect()
}

fn system(obj: &Value) -> EventBody {
    match obj["subtype"].as_str() {
        Some("init") => {
            let mut servers = Vec::new();
            if obj.get("mcp_servers").is_some_and(|v| !v.is_array())
                || list(&obj["tools"]).iter().any(|t| !t.is_string())
            {
                return error(ErrorKind::Harness);
            }
            for server in list(&obj["mcp_servers"]) {
                let Some(name) = text(&server["name"]).filter(|n| !n.is_empty()) else {
                    return error(ErrorKind::Harness);
                };
                servers.push(McpServer {
                    name,
                    status: text(&server["status"]),
                });
            }
            EventBody::Init(Init {
                session_id: text(&obj["session_id"]),
                cli_version: text(&obj["claude_code_version"]),
                model: text(&obj["model"]),
                permission_mode: text(&obj["permissionMode"]),
                tools: list(&obj["tools"]).iter().filter_map(text).collect(),
                mcp_servers: servers,
                auth_source: text(&obj["apiKeySource"]),
                cwd: text(&obj["cwd"]),
                slash_commands: list(&obj["slash_commands"])
                    .iter()
                    .filter_map(text)
                    .collect(),
                sandbox: obj["sandbox_enabled"]
                    .as_bool()
                    .map(|b| if b { "enabled" } else { "disabled" }.into()),
            })
        }
        Some("api_retry") => {
            let status = count(&obj["error_status"]).and_then(|n| n.try_into().ok());
            let mut kind = api_error(obj["error"].as_str());
            if kind == ErrorKind::Unknown {
                kind = match status {
                    Some(429) => ErrorKind::RateLimit,
                    Some(529) => ErrorKind::Overloaded,
                    Some(500..600) => ErrorKind::Server,
                    None if obj.get("no_response").is_some() => ErrorKind::Network,
                    _ => ErrorKind::Unknown,
                };
            }
            EventBody::ApiRetry(ApiRetry {
                attempt: count(&obj["attempt"]),
                max_retries: count(&obj["max_retries"]),
                delay_ms: count(&obj["retry_delay_ms"]),
                http_status: status,
                error_kind: kind,
            })
        }
        Some("compact_boundary") => EventBody::Compaction(Compaction {
            trigger: text(&obj["compact_metadata"]["trigger"]),
            pre_tokens: count(&obj["compact_metadata"]["pre_tokens"]),
        }),
        Some("model_refusal_no_fallback") => error(ErrorKind::ContentBlocked),
        Some("informational") if obj["tag"] == "settings_not_in_effect" => {
            error(ErrorKind::Harness)
        }
        _ => EventBody::Unknown,
    }
}

fn api_error(name: Option<&str>) -> ErrorKind {
    match name {
        Some(
            "authentication_failed"
            | "oauth_org_not_allowed"
            | "account_on_hold"
            | "cloud_credential_error",
        ) => ErrorKind::Auth,
        Some("billing_error") => ErrorKind::Billing,
        Some("rate_limit") => ErrorKind::RateLimit,
        Some("overloaded") => ErrorKind::Overloaded,
        Some("invalid_request") => ErrorKind::InvalidRequest,
        Some("model_not_found") => ErrorKind::ModelNotFound,
        Some("server_error") => ErrorKind::Server,
        _ => ErrorKind::Unknown,
    }
}

fn assistant(obj: &Value) -> Vec<EventBody> {
    let message = &obj["message"];
    let content = &message["content"];
    if let Some(name) = obj["error"].as_str().filter(|s| !s.is_empty()) {
        let mut kind = api_error(Some(name));
        if matches!(name, "billing_error" | "rate_limit" | "unknown") {
            let words = content
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    list(content)
                        .iter()
                        .filter(|b| b["type"] == "text")
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .to_lowercase()
                .replace('’', "'");
            if [
                "spend limit",
                "usage limit",
                "shared budget",
                "credit balance",
            ]
            .iter()
            .any(|s| words.contains(s))
            {
                kind = ErrorKind::Billing;
            } else if words.lines().any(|s| {
                s.split_once("you've hit your ")
                    .is_some_and(|(_, tail)| tail.contains("limit"))
            }) {
                kind = ErrorKind::Quota;
            }
        }
        return vec![error(kind)];
    }
    let mut events = Vec::new();
    if let Some(text) = text(content) {
        events.push(EventBody::Text(Text { text }));
    }
    for block in list(content) {
        events.push(match block["type"].as_str() {
            Some("text") if block["text"].is_string() => EventBody::Text(Text {
                text: text(&block["text"]).unwrap_or_default(),
            }),
            Some("tool_use" | "server_tool_use") => {
                let Some(name) = text(&block["name"]).filter(|n| !n.is_empty()) else {
                    return vec![error(ErrorKind::Harness)];
                };
                EventBody::ToolUse(ToolUse {
                    id: text(&block["id"]),
                    name,
                    input: block["input"].clone(),
                })
            }
            Some("thinking" | "redacted_thinking") => continue,
            _ => EventBody::Unknown,
        });
    }
    if message["stop_reason"] == "refusal" {
        events.push(error(ErrorKind::ContentBlocked));
    }
    events
}

fn user(obj: &Value) -> Vec<Event> {
    let mut events = list(&obj["message"]["content"])
        .iter()
        .filter(|b| b["type"] == "tool_result")
        .map(|b| {
            let is_error = b["is_error"] == true;
            let event = Event::new(
                CAPABILITY.harness,
                EventBody::ToolResult(ToolResult {
                    tool_use_id: text(&b["tool_use_id"]),
                    is_error,
                }),
            );
            // Only the text of an error tells one failure from another (DESIGN.md §7.3).
            if is_error {
                event.with_raw(b.clone())
            } else {
                event
            }
        })
        .collect::<Vec<_>>();
    if events.is_empty() {
        events.push(Event::new(CAPABILITY.harness, EventBody::Unknown));
    }
    events
}

fn usage(obj: &Value) -> Option<Usage> {
    let mut total: Option<Usage> = None;
    if let Some(models) = obj["modelUsage"].as_object() {
        for row in models.values().filter(|r| r.is_object()) {
            let u = total.get_or_insert_default();
            for (field, target) in [
                ("inputTokens", &mut u.input_tokens),
                ("outputTokens", &mut u.output_tokens),
                ("cacheReadInputTokens", &mut u.cache_read_tokens),
                ("cacheCreationInputTokens", &mut u.cache_write_tokens),
            ] {
                *target = target.saturating_add(count(&row[field]).unwrap_or_default());
            }
        }
    }
    let api = obj.get("usage").filter(|v| v.is_object());
    total.or_else(|| {
        let v = api?;
        Some(Usage {
            input_tokens: count(&v["input_tokens"]).unwrap_or_default(),
            output_tokens: count(&v["output_tokens"]).unwrap_or_default(),
            cache_read_tokens: count(&v["cache_read_input_tokens"]).unwrap_or_default(),
            cache_write_tokens: count(&v["cache_creation_input_tokens"]).unwrap_or_default(),
            ..Usage::default()
        })
    })
}

fn result(obj: &Value) -> Vec<EventBody> {
    let mut events = Vec::new();
    if obj["startup_failure_reason"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
    {
        events.push(error(ErrorKind::Harness));
    }
    let subtype = text(&obj["subtype"]);
    let result = text(&obj["result"]).or_else(|| {
        let errors: Vec<_> = list(&obj["errors"])
            .iter()
            .filter_map(Value::as_str)
            .collect();
        (!errors.is_empty()).then(|| errors.join("; "))
    });
    events.push(EventBody::Result(ResultEvent {
        is_error: obj["is_error"] != false
            || subtype.as_deref() != Some("success")
            || obj.get("permission_denials").is_some_and(|v| !v.is_array()),
        subtype,
        num_turns: count(&obj["num_turns"]),
        usage: usage(obj),
        served_models: obj["modelUsage"]
            .as_object()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default(),
        cost_usd: obj["total_cost_usd"].as_f64(),
        denials: list(&obj["permission_denials"]).to_vec(),
        text: result,
        structured: obj
            .get("structured_output")
            .filter(|v| !v.is_null())
            .cloned(),
    }));
    events
}

fn limit(v: &Value) -> Vec<EventBody> {
    let window = text(&v["rateLimitType"]);
    let nested = v["unifiedWindows"].as_object().and_then(|windows| {
        window.as_deref().and_then(|w| windows.get(w)).or_else(|| {
            (windows.len() == 1)
                .then(|| windows.values().next())
                .flatten()
        })
    });
    let field = |key: &str| v.get(key).or_else(|| nested?.get(key));
    let mut events = vec![EventBody::RateLimit(RateLimit {
        status: match v["status"].as_str() {
            Some("allowed") => RateStatus::Allowed,
            Some("allowed_warning") => RateStatus::Warning,
            Some("rejected") => RateStatus::Rejected,
            _ => RateStatus::Unknown,
        },
        window,
        resets_at: field("resetsAt").and_then(epoch_seconds),
        utilization: field("utilization")
            .and_then(Value::as_f64)
            .filter(|n| *n >= 0.)
            .map(|n| if n > 1. { n / 100. } else { n }),
        overage_enabled: v["overageEnabled"].as_bool(),
        using_overage: v["isUsingOverage"].as_bool(),
    })];
    if v["errorCode"] == "credits_required" {
        events.push(error(ErrorKind::CreditsRequired));
    }
    events
}

// Vendor resetsAt is normally seconds, sometimes milliseconds or an ISO
// timestamp. Parse explicit UTC offsets without consulting the host timezone.
fn epoch_seconds(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return (n > 0.).then_some(if n > 1e11 { n / 1000. } else { n });
    }
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^([0-9]{4})-([0-9]{2})-([0-9]{2})[T ]([0-9]{2}):([0-9]{2}):([0-9]{2}(?:\.[0-9]+)?)(Z|([+-])([0-9]{2}):?([0-9]{2}))$"
    ).unwrap()
    });
    let fields = ISO.captures(v.as_str()?)?;
    let number = |i: usize| fields.get(i)?.as_str().parse::<i64>().ok();
    let (y, m, d, hour, minute) = (number(1)?, number(2)?, number(3)?, number(4)?, number(5)?);
    let second = fields[6].parse::<f64>().ok()?;
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if y == 0
        || !(1..=12).contains(&m)
        || !(1..=days[m as usize - 1]).contains(&d)
        || hour >= 24
        || minute >= 60
        || second >= 60.
    {
        return None;
    }
    let shift = if &fields[7] == "Z" {
        0
    } else {
        let (h, min) = (number(9)?, number(10)?);
        if h >= 24 || min >= 60 {
            return None;
        }
        (h * 60 + min) * if &fields[8] == "-" { -1 } else { 1 }
    };
    let years = |n: i64| 365 * n + n / 4 - n / 100 + n / 400;
    let day = years(y - 1) - years(1969) + days[..m as usize - 1].iter().sum::<i64>() + d - 1;
    Some(((day * 1440 + hour * 60 + minute - shift) * 60) as f64 + second)
}

type Rule = (Regex, ErrorKind, Option<u16>);
static STDERR_RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    use ErrorKind::*;
    [
        (r"failed to authenticate|oauth token revoked|oauth access token has expired|not logged in|please run /login|invalid api key|login expired|could not resolve authentication method|authentication required|your account is on hold|organization has been disabled", Auth, None),
        (r"credit balance (?:is )?too low|spend limit|shared budget|usage credits required|you['’]ve hit your .*?usage limit", Billing, None),
        (r"you['’]ve hit your .*?limit", Quota, None),
        (r"server is temporarily limiting requests", RateLimit, None),
        (r"request rejected \(429\)", RateLimit, Some(429)),
        (r"\b529\b.*overloaded|overloaded.*\b529\b", Overloaded, Some(529)),
        (r"api error: 5\d\d|server error mid-response", Server, None),
        (r"unable to connect to (?:api|anthropic services)|econnrefused|enotfound|request timed out|socket is closed|no response from api|connection lost mid-response", Network, None),
        (r"is not a recognized model id|there['’]s an issue with the selected model|\bmodel\b.{0,80}\bnot found", ModelNotFound, None),
        (r"can['’]t help with this|safeguards flagged|usage policy", ContentBlocked, None),
        (r"unknown option|option '[^']+' argument missing|permission mode forced to", Harness, None),
    ].into_iter().map(|(re, kind, code)| (Regex::new(&format!("(?i){re}")).unwrap(),kind,code)).collect()
});

pub(super) fn stderr(text: &str) -> Vec<Event> {
    static STATUS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)api error: ([0-9]{3})").unwrap());
    text.lines()
        .filter_map(|line| {
            let (mut kind, code) = if version::is_upgrade_required(line) {
                (ErrorKind::UpgradeRequired, None)
            } else {
                let (_, kind, code) = STDERR_RULES
                    .iter()
                    .find(|(pattern, _, _)| pattern.is_match(line))?;
                (*kind, *code)
            };
            let status = code.or_else(|| STATUS.captures(line)?[1].parse().ok());
            if kind == ErrorKind::Server && status == Some(529) {
                kind = ErrorKind::Overloaded;
            }
            Some(Event::new(
                CAPABILITY.harness,
                EventBody::Error(ErrorEvent {
                    kind,
                    source: ErrorSource::Stderr,
                    http_status: status,
                    message: String::new(),
                }),
            ))
        })
        .collect()
}
