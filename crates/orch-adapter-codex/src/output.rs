//! Incremental parsing of one non-interactive turn. Only vendor error envelopes
//! and the diagnostic stream can affect failure classification.
use crate::{Failure, Limit, RunFailure, rollout::Rollout};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub cached_input: u64,
    pub output: u64,
    pub reasoning_output: Option<u64>,
}

impl Usage {
    pub(crate) fn parse(v: &Value) -> Result<Self, Failure> {
        let number = |k: &str| v[k].as_u64().ok_or(Failure::MalformedOutput);
        Ok(Self {
            input: number("input_tokens")?,
            cached_input: number("cached_input_tokens")?,
            output: number("output_tokens")?,
            reasoning_output: v
                .get("reasoning_output_tokens")
                .filter(|v| !v.is_null())
                .map(|_| number("reasoning_output_tokens"))
                .transpose()?,
        })
    }
}

/// Model-written text. The adapter cannot depend on the contract's sanitizer
/// (docs/RUST_ARCHITECTURE.md §5), so this type has no `Debug` or `Display`: printing or
/// formatting it needs an explicit, greppable `as_untrusted`/`into_untrusted` call, whose
/// result must pass the manager's sanitizer before display or logging.
#[derive(Clone)]
pub struct UntrustedText(String);

impl UntrustedText {
    pub fn as_untrusted(&self) -> &str {
        &self.0
    }

    pub fn into_untrusted(self) -> String {
        self.0
    }
}

impl From<String> for UntrustedText {
    fn from(text: String) -> Self {
        Self(text)
    }
}

/// The report has no Debug implementation because its text is untrusted.
/// Codex does not attest the serving model in this stream.
pub struct Report {
    pub text: UntrustedText,
    /// Per-turn counts, falling back to rollout totals only for this new, one-shot thread.
    pub usage: Option<Usage>,
    pub rollout_usage: Option<Usage>,
    pub limits: Vec<Limit>,
    /// A successful login probe alone cannot attest the billing route of a turn.
    pub rollout_reports_chatgpt: bool,
}

#[derive(Default)]
pub(crate) struct Turn {
    pending: Vec<u8>,
    thread: Option<String>,
    started: bool,
    completed: bool,
    text: Option<String>,
    usage: Option<Usage>,
    failure: Option<Failure>,
    reconnecting: bool,
}

fn temporary_http_refusal(text: &str) -> bool {
    let words = text.split_ascii_whitespace();
    words.clone().zip(words.skip(1)).any(|(label, status)| {
        matches!(
            label.trim_end_matches(':'),
            "http" | "http/1.1" | "http/2" | "status"
        ) && matches!(
            status.trim_end_matches([':', ',', '.', ')', ']']),
            "429" | "529"
        )
    })
}

fn classify(message: &str) -> Failure {
    let text = message.to_ascii_lowercase();
    if [
        "usagelimitreached",
        "usage_limit_reached",
        "usage limit",
        "billing_error",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Failure::LimitReached
    } else if [
        "not logged in",
        "unauthorized",
        "authentication_error",
        "invalid_api_key",
        "refresh_token_reused",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Failure::LoginRequired
    } else if [
        "rate_limit_exceeded",
        "rate limit reached",
        "server_error",
        "temporarily unavailable",
        "connection reset",
        "stream disconnected",
        "reconnecting",
    ]
    .iter()
    .any(|s| text.contains(s))
        || temporary_http_refusal(&text)
    {
        Failure::Transient
    } else {
        Failure::TaskFailed
    }
}

fn classify_error(event: &Value) -> Failure {
    let error = event.get("error").unwrap_or(event);
    let field = |key: &str| error.get(key).unwrap_or(&event[key]);
    let code = classify(field("code").as_str().unwrap_or_default());
    let message = classify(field("message").as_str().unwrap_or_default());
    // A 429 can carry explicit quota exhaustion. Only a bare refusal is transient (§4.4).
    if message == Failure::LimitReached {
        return message;
    }
    if code != Failure::TaskFailed {
        return code;
    }
    if message == Failure::TaskFailed
        && ["code", "status", "status_code", "http_status"]
            .into_iter()
            .map(field)
            .any(|value| {
                matches!(value.as_u64(), Some(429 | 529))
                    || matches!(value.as_str(), Some("429" | "529"))
            })
    {
        return Failure::Transient;
    }
    message
}

impl Turn {
    pub fn thread_id(&self) -> Option<&str> {
        self.thread.as_deref()
    }

    pub fn feed(&mut self, mut data: &[u8], eof: bool) -> Result<(), Failure> {
        while !data.is_empty() || (eof && !self.pending.is_empty()) {
            let end = data.iter().position(|&c| c == b'\n');
            let n = end.unwrap_or(data.len());
            if self.pending.len() + n > 4 * 1024 * 1024 {
                return Err(Failure::OutputTooLarge);
            }
            self.pending.extend_from_slice(&data[..n]);
            if end.is_none() && !eof {
                break;
            }
            data = end.map_or(&[][..], |pos| &data[pos + 1..]);
            if !self.pending.trim_ascii().is_empty() {
                let value =
                    serde_json::from_slice(&self.pending).map_err(|_| Failure::MalformedOutput)?;
                self.event(value)?;
            }
            self.pending.clear();
        }
        Ok(())
    }

    fn event(&mut self, v: Value) -> Result<(), Failure> {
        let bad = Failure::MalformedOutput;
        match v["type"].as_str().ok_or(bad)? {
            "error" | "turn.failed" => {
                let reason = classify_error(&v);
                if v["type"] == "error" && reason == Failure::Transient && !self.completed {
                    self.reconnecting = true;
                } else if self.failure.is_none() || self.failure == Some(Failure::Transient) {
                    self.failure = Some(reason);
                }
            }
            "thread.started" if self.thread.is_none() => {
                let id = v["thread_id"].as_str().ok_or(bad)?;
                if id.len() != 36
                    || !id.bytes().enumerate().all(|(i, b)| {
                        if matches!(i, 8 | 13 | 18 | 23) {
                            b == b'-'
                        } else {
                            b.is_ascii_hexdigit()
                        }
                    })
                {
                    return Err(bad);
                }
                self.thread = Some(id.into());
            }
            "turn.started" if self.thread.is_some() && !self.started => self.started = true,
            "item.started" | "item.updated" | "item.completed"
                if self.started && !self.completed =>
            {
                let item = &v["item"];
                match item["type"].as_str().ok_or(bad)? {
                    "agent_message" if v["type"] == "item.completed" => {
                        self.text = Some(item["text"].as_str().ok_or(bad)?.into())
                    }
                    // The managed config disables both (`mcp_servers = {}`,
                    // `web_search = "disabled"`). Seeing either means it did not
                    // apply: stop and report drift (DESIGN.md §7.2).
                    "mcp_tool_call" | "web_search" => return Err(Failure::Drift),
                    _ => {}
                }
            }
            "turn.completed" if self.started && !self.completed => {
                self.completed = true;
                if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
                    self.usage = Some(Usage::parse(usage)?);
                }
            }
            _ => return Err(bad),
        }
        Ok(())
    }

    pub fn finish(
        self,
        success: bool,
        stderr: &[u8],
        evidence: Rollout,
    ) -> Result<Report, RunFailure> {
        let failure = self.failure.or_else(|| {
            let interrupted = self.reconnecting && !self.completed;
            if success {
                return interrupted.then_some(Failure::Transient);
            }
            let diagnostics = String::from_utf8_lossy(stderr);
            if !interrupted {
                return Some(classify(&diagnostics));
            }
            // The stderr tail can include diagnostics from earlier retries. Only
            // its last nonblank line can explain why the process finally exited.
            let last = diagnostics
                .trim_end()
                .lines()
                .next_back()
                .unwrap_or_default();
            Some(match classify(last) {
                Failure::TaskFailed => Failure::Transient,
                reason => reason,
            })
        });
        if let Some(reason) = failure {
            // A refusal can arrive before thread.started or turn_context. Keep
            // the refusal, but never attribute unverifiable windows to this run.
            return Err(
                if matches!(reason, Failure::LimitReached | Failure::Transient)
                    && evidence.verify().is_ok()
                {
                    RunFailure {
                        reason,
                        limits: evidence.limits,
                        rollout_reports_chatgpt: evidence.chatgpt,
                    }
                } else {
                    reason.into()
                },
            );
        }
        if !self.completed {
            return Err(Failure::MalformedOutput.into());
        }
        let text = self
            .text
            .filter(|s| !s.trim().is_empty())
            .ok_or(Failure::MalformedOutput)?;
        evidence.verify()?;
        Ok(Report {
            text: UntrustedText(text),
            usage: self.usage.or(evidence.usage),
            rollout_usage: evidence.usage,
            limits: evidence.limits,
            rollout_reports_chatgpt: evidence.chatgpt,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEGIN: &str = concat!(
        "{\"type\":\"thread.started\",\"thread_id\":\"019bd247-ad49-7000-a000-000000000001\"}\n",
        "{\"type\":\"turn.started\"}\n"
    );

    #[test]
    fn a_split_utf8_sequence_and_unterminated_last_line_are_supported() {
        let input = format!(
            "{BEGIN}{}\n{}",
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"한글"}} "#,
            r#"{"type":"turn.completed"}"#
        );
        let mut turn = Turn::default();
        for byte in input.as_bytes() {
            turn.feed(&[*byte], false).unwrap();
        }
        turn.feed(&[], true).unwrap();
        assert_eq!(turn.text.as_deref(), Some("한글"));
        assert!(turn.completed);
    }

    #[test]
    fn failure_cannot_be_overridden_by_a_later_completion() {
        for (error, reason) in [
            (r#"{"code":"rate_limit_exceeded"}"#, Failure::Transient),
            (r#"{"status":429}"#, Failure::Transient),
            (r#"{"http_status":"529"}"#, Failure::Transient),
            (r#"{"code":429}"#, Failure::Transient),
            (r#"{"code":"529"}"#, Failure::Transient),
            (r#"{"status_code":429}"#, Failure::Transient),
            (r#"{"status_code":4290}"#, Failure::TaskFailed),
            (
                r#"{"code":"usage_limit_reached","message":"HTTP 429"}"#,
                Failure::LimitReached,
            ),
            (
                r#"{"code":"rate_limit_exceeded","message":"UsageLimitReached"}"#,
                Failure::LimitReached,
            ),
            (
                r#"{"code":"billing_error","status":429}"#,
                Failure::LimitReached,
            ),
        ] {
            let mut turn = Turn::default();
            let input = format!(
                r#"{BEGIN}{{"type":"turn.failed","error":{error}}}
{{"type":"turn.completed"}}"#
            );
            turn.feed(input.as_bytes(), true).unwrap();
            assert_eq!(
                turn.finish(true, b"", Rollout::default())
                    .err()
                    .map(|e| e.reason),
                Some(reason),
                "{error}"
            );
        }
    }

    #[test]
    fn diagnostic_http_statuses_require_a_complete_status_code() {
        for message in [
            "HTTP 429 Too Many Requests",
            "HTTP 529",
            "HTTP/1.1 429 Too Many Requests",
            "unexpected status 429:",
            "rate limit reached",
        ] {
            assert_eq!(classify(message), Failure::Transient, "{message}");
        }
        for message in ["request 429", "HTTP 4290", "status 1529", "HTTP 529abc"] {
            assert_eq!(classify(message), Failure::TaskFailed, "{message}");
        }
    }

    #[test]
    fn a_retried_throttle_and_agent_text_do_not_fail_a_completed_turn() {
        let mut turn = Turn::default();
        turn.feed(BEGIN.as_bytes(), false).unwrap();
        turn.feed(
            br#"{"type":"error","code":"rate_limit_exceeded","message":"HTTP 429"}
{"type":"item.completed","item":{"type":"agent_message","text":"HTTP 529 UsageLimitReached"}}
{"type":"turn.completed"}"#,
            true,
        )
        .unwrap();
        assert!(turn.completed);
        assert_eq!(turn.failure, None);
        assert_eq!(turn.text.as_deref(), Some("HTTP 529 UsageLimitReached"));
    }

    #[test]
    fn refuses_out_of_order_or_unbounded_lines_and_path_like_ids() {
        for input in [
            r#"{"type":"turn.completed"}"#,
            r#"{"type":"thread.started","thread_id":"../../elsewhere"}"#,
            r#"{"type":"turn.started"}"#,
            "null",
            "{",
        ] {
            assert_eq!(
                Turn::default().feed(input.as_bytes(), true),
                Err(Failure::MalformedOutput)
            );
        }
        assert_eq!(
            Turn::default().feed(&vec![b'x'; 4 * 1024 * 1024 + 1], false),
            Err(Failure::OutputTooLarge)
        );
    }

    #[test]
    fn unexpected_mcp_calls_and_web_searches_are_rejected() {
        for tool in ["mcp_tool_call", "web_search"] {
            for phase in ["item.started", "item.updated", "item.completed"] {
                let mut turn = Turn::default();
                turn.feed(BEGIN.as_bytes(), false).unwrap();
                let event = format!(r#"{{"type":"{phase}","item":{{"type":"{tool}"}}}}"#);
                assert_eq!(
                    turn.feed(event.as_bytes(), true),
                    Err(Failure::Drift),
                    "{tool} {phase}"
                );
            }
        }
    }

    #[test]
    fn untrusted_text_is_only_reachable_through_explicit_accessors() {
        let text = UntrustedText::from("model output".to_owned());
        assert_eq!(text.as_untrusted(), "model output");
        assert_eq!(text.into_untrusted(), "model output");
    }
}
