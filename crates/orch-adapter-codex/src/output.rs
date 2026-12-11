//! Incremental parsing of one non-interactive turn. Only vendor error envelopes
//! and the diagnostic stream can affect failure classification.
use crate::{Failure, Limit, rollout::Rollout};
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

/// The text is untrusted. It has no Debug implementation and must be redacted by the
/// manager before display. Codex does not attest the serving model in this stream.
pub struct Report {
    pub text: String,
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

fn classify(message: &str) -> Failure {
    let text = message.to_ascii_lowercase();
    if [
        "usagelimitreached",
        "usage_limit_reached",
        "usage limit",
        "rate_limit_exceeded",
        "rate limit reached",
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
        "server_error",
        "temporarily unavailable",
        "connection reset",
        "stream disconnected",
        "reconnecting",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Failure::Transient
    } else {
        Failure::TaskFailed
    }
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
                let error = v.get("error").unwrap_or(&v);
                let reason = error
                    .get("code")
                    .and_then(Value::as_str)
                    .map(classify)
                    .filter(|r| *r != Failure::TaskFailed)
                    .unwrap_or_else(|| classify(error["message"].as_str().unwrap_or_default()));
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
                    "mcp_tool_call" => return Err(Failure::Drift),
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
    ) -> Result<Report, Failure> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if self.reconnecting && !self.completed {
            return Err(Failure::Transient);
        }
        if !success {
            return Err(classify(&String::from_utf8_lossy(stderr)));
        }
        if !self.completed {
            return Err(Failure::MalformedOutput);
        }
        let text = self
            .text
            .filter(|s| !s.trim().is_empty())
            .ok_or(Failure::MalformedOutput)?;
        evidence.verify()?;
        Ok(Report {
            text,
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
        let mut turn = Turn::default();
        turn.feed(BEGIN.as_bytes(), false).unwrap();
        turn.feed(
            br#"{"type":"turn.failed","error":{"code":"rate_limit_exceeded"}}
{"type":"turn.completed"}"#,
            true,
        )
        .unwrap();
        assert_eq!(
            turn.finish(true, b"", Rollout::default()).err(),
            Some(Failure::LimitReached)
        );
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
    fn unexpected_mcp_calls_are_rejected() {
        let mut turn = Turn::default();
        turn.feed(BEGIN.as_bytes(), false).unwrap();
        assert_eq!(
            turn.feed(
                br#"{"type":"item.started","item":{"type":"mcp_tool_call"}}"#,
                true
            ),
            Err(Failure::Drift)
        );
    }
}
