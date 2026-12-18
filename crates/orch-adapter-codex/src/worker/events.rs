//! Stateless translation for the engine. Only vendor error envelopes are diagnostics.
//! Thread/turn ordering and rollout evidence belong to the runner that owns the full stream.
use crate::{Failure, Usage, output};
use orch_harness::{
    ApiRetry, ErrorEvent, ErrorKind, ErrorSource, Event, EventBody, Init, ResultEvent, Text,
    ToolResult, ToolUse, version,
};
use serde_json::Value;

fn event(body: EventBody) -> Event {
    Event::new(super::CAPABILITY.harness, body)
}

fn error(kind: ErrorKind, source: ErrorSource, http_status: Option<u16>) -> Event {
    event(EventBody::Error(ErrorEvent {
        kind,
        source,
        http_status,
        message: String::new(),
    }))
}

const MAX_LINE: usize = 4 * 1024 * 1024;

fn malformed() -> Event {
    error(ErrorKind::Harness, ErrorSource::Stream, None)
}

/// The leak scan (§6.4) reads only `Event::raw`, once per object. Every non-empty line
/// therefore yields at least one event, and the first one carries the whole vendor object:
/// agent text, commands and `aggregated_output` included. One exception: a line over 4 MiB is
/// refused as malformed without a raw copy (no second large allocation), so this function
/// does not hand that line to the leak scan.
pub(super) fn stdout(line: &str) -> Vec<Event> {
    if line.trim().is_empty() {
        return Vec::new();
    }
    if line.len() > MAX_LINE {
        return vec![malformed()];
    }
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return vec![malformed().with_raw(Value::String(line.to_owned()))];
    };
    let mut events = translate(&value);
    match events.first_mut() {
        Some(first) => first.raw = Some(value),
        None => events.push(event(EventBody::Unknown).with_raw(value)),
    }
    events
}

fn translate(value: &Value) -> Vec<Event> {
    match value["type"].as_str() {
        Some("thread.started") => {
            let Some(mut fields) = value.as_object().cloned() else {
                return vec![malformed()];
            };
            fields.remove("type");
            let Some(id) = fields.remove("thread_id") else {
                return vec![malformed()];
            };
            if !id.as_str().is_some_and(output::valid_thread_id)
                || fields.insert("session_id".into(), id).is_some()
            {
                return vec![malformed()];
            }
            // A minimal thread start attests only its ID. If more facts are reported,
            // check_init must see them rather than silently assuming the requested values.
            match serde_json::from_value::<Init>(Value::Object(fields)) {
                Ok(init) => vec![event(EventBody::Init(init))],
                Err(_) => vec![malformed()],
            }
        }
        Some("turn.started") => Vec::new(),
        Some("item.started" | "item.updated" | "item.completed") => item(value),
        Some("turn.completed") => {
            let usage = match value.get("usage") {
                None | Some(Value::Null) => None,
                Some(counts) => {
                    let Ok(u) = Usage::parse(counts) else {
                        return vec![malformed()];
                    };
                    // Codex includes cached input in its total. The engine adds the two
                    // counters when estimating context and wasted work.
                    let Some(input_tokens) = u.input.checked_sub(u.cached_input) else {
                        return vec![malformed()];
                    };
                    Some(orch_harness::Usage {
                        input_tokens,
                        cache_read_tokens: u.cached_input,
                        output_tokens: u.output,
                        thinking_tokens: u.reasoning_output.unwrap_or_default(),
                        ..Default::default()
                    })
                }
            };
            vec![event(EventBody::Result(ResultEvent {
                usage,
                ..Default::default()
            }))]
        }
        Some("error" | "turn.failed") => {
            let (kind, http_status) = output::stream_error(value);
            if value["type"] == "error" && output::failure(kind) == Failure::Transient {
                return vec![event(EventBody::ApiRetry(ApiRetry {
                    error_kind: kind,
                    http_status,
                    ..Default::default()
                }))];
            }
            let mut events = vec![error(kind, ErrorSource::Stream, http_status)];
            if value["type"] == "turn.failed" {
                events.push(event(EventBody::Result(ResultEvent {
                    is_error: true,
                    ..Default::default()
                })));
            }
            events
        }
        Some(_) => vec![event(EventBody::Unknown)],
        None => vec![malformed()],
    }
}

fn item(value: &Value) -> Vec<Event> {
    let item = &value["item"];
    let Some(kind) = item["type"].as_str() else {
        return vec![malformed()];
    };
    let completed = value["type"] == "item.completed";
    let id = item["id"].as_str().map(str::to_owned);
    match kind {
        // The managed config disables both. Seeing one means the settings did not apply.
        "mcp_tool_call" | "web_search" => vec![malformed()],
        "agent_message" if completed => match item["text"].as_str() {
            Some(text) => vec![event(EventBody::Text(Text {
                text: text.to_owned(),
            }))],
            None => vec![malformed()],
        },
        "agent_message" | "reasoning" | "todo_list" => Vec::new(),
        "command_execution" | "file_change" => {
            if completed {
                // Missing or null fields carry no outcome. A reported value must be
                // a completion status or an integer zero, even on a completed item.
                let status = &item["status"];
                let code = &item["exit_code"];
                vec![event(EventBody::ToolResult(ToolResult {
                    tool_use_id: id,
                    is_error: (!status.is_null() && status != "completed")
                        || (!code.is_null() && code.as_i64() != Some(0)),
                }))]
            } else if value["type"] == "item.started" {
                let input = match kind {
                    "command_execution" => &item["command"],
                    _ => &item["changes"],
                };
                vec![event(EventBody::ToolUse(ToolUse {
                    id,
                    name: kind.to_owned(),
                    input: input.clone(),
                }))]
            } else {
                Vec::new()
            }
        }
        _ => vec![event(EventBody::Unknown)],
    }
}

pub(super) fn stderr(text: &str) -> Vec<Event> {
    // Earlier warnings may belong to a retry that succeeded. Never put the raw diagnostic
    // in an event: it can contain local paths, user input or credential material.
    let last = output::last_diagnostic(text);
    let kind = if version::is_upgrade_required(last) {
        ErrorKind::UpgradeRequired
    } else {
        output::diagnostic(last)
    };
    if kind == ErrorKind::Unknown {
        return Vec::new();
    }
    vec![error(kind, ErrorSource::Stderr, None)]
}
