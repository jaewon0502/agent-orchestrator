//! Incremental parsing of one non-interactive turn. Only vendor error envelopes
//! and the diagnostic stream can affect failure classification.
use crate::{Failure, Limit, RunFailure, rollout::Rollout};
use orch_harness::ErrorKind;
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
        let usage = Self {
            input: number("input_tokens")?,
            cached_input: number("cached_input_tokens")?,
            output: number("output_tokens")?,
            reasoning_output: v
                .get("reasoning_output_tokens")
                .filter(|v| !v.is_null())
                .map(|_| number("reasoning_output_tokens"))
                .transpose()?,
        };
        // Both parsers use Codex's inclusive totals for input and output.
        if usage.cached_input > usage.input
            || usage.reasoning_output.is_some_and(|n| n > usage.output)
        {
            return Err(Failure::MalformedOutput);
        }
        Ok(usage)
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
/// Controlled runs keep the text wrapped. The original launch methods return
/// `Report<String>` for compatibility. The manager must sanitize it before display.
pub struct Report<T = String> {
    pub text: T,
    /// Per-turn counts, falling back to rollout totals only for this new, one-shot thread.
    pub usage: Option<Usage>,
    pub rollout_usage: Option<Usage>,
    pub limits: Vec<Limit>,
    /// A successful login probe alone cannot attest the billing route of a turn.
    pub rollout_reports_chatgpt: bool,
}

impl Report<UntrustedText> {
    /// Keep the original engine boundary explicit. Never format the text here.
    pub(crate) fn into_legacy(self) -> Report {
        Report {
            text: self.text.into_untrusted(),
            usage: self.usage,
            rollout_usage: self.rollout_usage,
            limits: self.limits,
            rollout_reports_chatgpt: self.rollout_reports_chatgpt,
        }
    }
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
    unclassified_error: bool,
    reconnecting: bool,
}

pub(crate) fn valid_thread_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// A status is three digits. Rust also reads "0429" and "+529" as numbers.
fn status_code(text: &str) -> Option<u16> {
    let whole = text.len() == 3 && text.bytes().all(|b| b.is_ascii_digit());
    whole.then(|| text.parse().ok())?
}

fn temporary_http_refusal(text: &str) -> Option<ErrorKind> {
    let words = text.split_ascii_whitespace();
    words
        .clone()
        .zip(words.skip(1))
        .find_map(|(label, status)| {
            if !matches!(
                label.trim_end_matches(':'),
                "http" | "http/1.1" | "http/2" | "status"
            ) {
                return None;
            }
            match status_code(status.trim_end_matches([':', ',', '.', ')', ']'])) {
                Some(429) => Some(ErrorKind::RateLimit),
                Some(529) => Some(ErrorKind::Overloaded),
                Some(500..=599) => Some(ErrorKind::Server),
                _ => None,
            }
        })
}

/// What a sentence of the CLI says about a failure. Its `error` and `turn.failed` events carry
/// nothing else, so the sentences of 0.175.0 are listed here (`codex-rs/protocol/src/error.rs`
/// and `login/src/auth/manager.rs`; for a model, the server's answers in
/// `core/tests/suite/compact.rs`). One that is not listed stays unknown.
pub(crate) fn diagnostic(message: &str) -> ErrorKind {
    let text = message.to_ascii_lowercase();
    let says = |sentences: &[&str]| sentences.iter().any(|s| text.contains(s));
    if says(&[
        "billing_error",
        "workspace is out of credits",
        "you hit your spend cap",
        "to use codex with your chatgpt plan, upgrade",
    ]) {
        ErrorKind::Billing
    } else if says(&[
        "usagelimitreached",
        "usage_limit_reached",
        "usage limit",
        "quota exceeded. check your plan",
    ]) {
        ErrorKind::Quota
    } else if says(&[
        "not logged in",
        "unauthorized",
        "authentication_error",
        "invalid_api_key",
        "refresh_token_reused",
        "access token could not be refreshed",
    ]) {
        ErrorKind::Auth
    } else if says(&[
        "model_not_found",
        "404 not found: model not found",
        "model is not supported when using codex",
    ]) {
        ErrorKind::ModelNotFound
    } else if let Some(kind) = temporary_http_refusal(&text) {
        kind
    } else if says(&[
        "rate_limit_exceeded",
        "rate limit reached",
        "rate limit exceeded",
    ]) {
        ErrorKind::RateLimit
    } else if says(&[
        "model is at capacity",
        "policy-restricted capacity is unavailable",
    ]) {
        ErrorKind::Overloaded
    } else if says(&[
        "server_error",
        "temporarily unavailable",
        "experiencing high demand",
    ]) {
        ErrorKind::Server
    } else if says(&[
        "connection reset",
        "connection failed:",
        "stream disconnected",
        "error while reading the server response:",
        "request timed out",
        "failed to refresh token:",
        "error sending request",
        "reconnecting",
    ]) {
        ErrorKind::Network
    } else {
        ErrorKind::Unknown
    }
}

fn failure(kind: ErrorKind) -> Failure {
    match kind {
        ErrorKind::Billing | ErrorKind::Quota => Failure::LimitReached,
        ErrorKind::Auth => Failure::LoginRequired,
        ErrorKind::ModelNotFound => Failure::ModelUnavailable,
        ErrorKind::RateLimit | ErrorKind::Overloaded | ErrorKind::Network | ErrorKind::Server => {
            Failure::Transient
        }
        _ => Failure::TaskFailed,
    }
}

fn classify(message: &str) -> Failure {
    failure(diagnostic(message))
}

// Limit lookback to response metadata. An arbitrary "error: ..." line can
// describe a different attempt even when no JSON retry event was emitted.
fn response_header(line: &str) -> bool {
    let Some((name, value)) = line.trim_start().split_once(':') else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let metadata = matches!(
        name.as_str(),
        "retry-after"
            | "date"
            | "server"
            | "connection"
            | "cache-control"
            | "vary"
            | "expires"
            | "via"
            | "transfer-encoding"
    ) || name.starts_with("content-")
        || name.starts_with("x-");
    metadata
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !value.trim().is_empty()
        && diagnostic(value) == ErrorKind::Unknown
}

/// Strip only the trailing response headers. The next line, even a blank
/// separator, ends the search so an older retry cannot replace the final error.
pub(crate) fn last_diagnostic(stderr: &str) -> &str {
    stderr
        .trim_end()
        .lines()
        .rev()
        .find(|line| !response_header(line))
        .unwrap_or_default()
}

pub(crate) fn stream_error(event: &Value) -> (ErrorKind, Option<u16>) {
    let error = event.get("error").unwrap_or(event);
    let field = |key: &str| error.get(key).unwrap_or(&event[key]);
    let code = match field("code").as_str().unwrap_or_default() {
        "model_not_found" => ErrorKind::ModelNotFound,
        "invalid_request_error" => ErrorKind::InvalidRequest,
        other => diagnostic(other),
    };
    let message = diagnostic(field("message").as_str().unwrap_or_default());
    let mut statuses = ["http_status", "status_code", "status", "code"]
        .into_iter()
        .map(field)
        .filter_map(|v| {
            let number = v.as_u64().and_then(|n| u16::try_from(n).ok());
            let number = number.or_else(|| status_code(v.as_str()?))?;
            (100..=599).contains(&number).then_some(number)
        });
    let status = statuses
        .clone()
        .find(|s| matches!(s, 429 | 529))
        .or_else(|| statuses.next());
    // A 429 can carry explicit quota exhaustion. Only a bare refusal is transient (§4.4).
    let kind = if failure(message) == Failure::LimitReached {
        message
    } else if code != ErrorKind::Unknown {
        code
    } else if message != ErrorKind::Unknown {
        message
    } else {
        match status {
            Some(401) => ErrorKind::Auth,
            Some(429) => ErrorKind::RateLimit,
            Some(529) => ErrorKind::Overloaded,
            Some(500..=599) => ErrorKind::Server,
            _ => ErrorKind::Unknown,
        }
    };
    (kind, status)
}

/// Whether an `error` event with this kind is a retry of the CLI's own. It goes on after a
/// "Reconnecting..." notice, so the refusal quoted there is not the end of the turn.
pub(crate) fn is_retry(event: &Value, kind: ErrorKind) -> bool {
    let notice = |m: &Value| m.as_str().is_some_and(|m| m.starts_with("Reconnecting..."));
    event["type"] == "error"
        && (failure(kind) == Failure::Transient
            || notice(&event["message"])
            || notice(&event["error"]["message"]))
}

impl Turn {
    pub fn thread_id(&self) -> Option<&str> {
        self.thread.as_deref()
    }

    #[cfg(test)]
    pub fn feed(&mut self, data: &[u8], eof: bool) -> Result<(), Failure> {
        self.feed_heard(data, eof, &mut |_| ())
    }

    /// Take the next bytes of the stream and tell `heard` each whole line it accepted.
    pub fn feed_heard(
        &mut self,
        mut data: &[u8],
        eof: bool,
        heard: &mut dyn FnMut(&str),
    ) -> Result<(), Failure> {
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
            let line = std::mem::take(&mut self.pending);
            let line = line.trim_ascii();
            if !line.is_empty() {
                let line = str::from_utf8(line).map_err(|_| Failure::MalformedOutput)?;
                let value = serde_json::from_str(line).map_err(|_| Failure::MalformedOutput)?;
                self.event(value)?;
                heard(line);
            }
        }
        Ok(())
    }

    fn event(&mut self, v: Value) -> Result<(), Failure> {
        let bad = Failure::MalformedOutput;
        match v["type"].as_str().ok_or(bad)? {
            "error" | "turn.failed" => {
                let kind = stream_error(&v).0;
                let retry = is_retry(&v, kind);
                if v["type"] == "error" && !self.completed && kind == ErrorKind::Unknown {
                    // A generic failure can precede the precise turn.failed reason.
                    // Keep it as a fallback even if a completion follows.
                    self.unclassified_error = true;
                } else if retry && !self.completed {
                    self.reconnecting = true;
                } else if self.failure.is_none() || self.failure == Some(Failure::Transient) {
                    self.failure = Some(if retry {
                        Failure::Transient
                    } else {
                        failure(kind)
                    });
                }
            }
            "thread.started" if self.thread.is_none() => {
                let id = v["thread_id"].as_str().ok_or(bad)?;
                if !valid_thread_id(id) {
                    return Err(bad);
                }
                self.thread = Some(id.into());
            }
            "turn.started" if self.thread.is_some() && !self.started => self.started = true,
            // A warning of the CLI, not work of the turn: those of its start come before
            // `turn.started`. None comes after the turn: the CLI stops reading at its end.
            "item.completed"
                if self.thread.is_some() && !self.completed && v["item"]["type"] == "error" => {}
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

    pub fn refusal(&self, reason: Failure) -> RunFailure {
        RunFailure {
            usage: self.usage,
            ..RunFailure::from(reason)
        }
    }

    pub fn finish(
        mut self,
        success: bool,
        stderr: &[u8],
        evidence: Rollout,
    ) -> Result<Report<UntrustedText>, RunFailure> {
        let failure = self.failure.or_else(|| {
            // A failed exit can supply the final reason on stderr. A retry alone
            // cannot explain an unclassified error, and a clean exit cannot clear it.
            if success && self.unclassified_error {
                return Some(Failure::TaskFailed);
            }
            let interrupted = self.reconnecting && !self.completed && !self.unclassified_error;
            if success {
                return interrupted.then_some(Failure::Transient);
            }
            let diagnostics = String::from_utf8_lossy(stderr);
            Some(match classify(last_diagnostic(&diagnostics)) {
                Failure::TaskFailed if interrupted => Failure::Transient,
                reason => reason,
            })
        });
        if let Some(reason) = failure {
            // A refusal can arrive before thread.started or turn_context. Keep
            // the refusal, but never attribute unverifiable windows to this run.
            let mut refusal = self.refusal(reason);
            if matches!(reason, Failure::LimitReached | Failure::Transient)
                && evidence.verify().is_ok()
            {
                refusal.limits = evidence.limits;
                refusal.rollout_reports_chatgpt = evidence.chatgpt;
            }
            return Err(refusal);
        }
        if !self.completed {
            return Err(self.refusal(Failure::MalformedOutput));
        }
        let text = self
            .text
            .take()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| self.refusal(Failure::MalformedOutput))?;
        evidence.verify().map_err(|reason| self.refusal(reason))?;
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
    fn each_accepted_line_is_heard_once_and_whole_however_it_arrives() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"019bd247-ad49-7000-a000-000000000001"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.started","item":{"type":"command_execution","command":"한글"}}"#,
        ];
        let input = format!("{}\r\n\n {}\n{}", lines[0], lines[1], lines[2]);
        for size in [1, 7, input.len()] {
            let mut turn = Turn::default();
            let mut heard = Vec::new();
            for bytes in input.as_bytes().chunks(size) {
                turn.feed_heard(bytes, false, &mut |line| heard.push(line.to_owned()))
                    .unwrap();
            }
            // The last line has no end yet: it can still grow.
            assert_eq!(heard, lines[..2], "{size}");
            turn.feed_heard(&[], true, &mut |line| heard.push(line.to_owned()))
                .unwrap();
            assert_eq!(heard, lines, "{size}");
        }
    }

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
    fn a_generic_error_does_not_hide_the_terminal_refusal() {
        let generic = r#"{"type":"error","message":"request failed"}"#;
        let quota = r#"{"type":"turn.failed","error":{"code":"usage_limit_reached"}}"#;
        let billing = r#"{"type":"turn.failed","error":{"code":"billing_error"}}"#;
        let model = r#"{"type":"error","code":"model_not_found"}"#;
        let auth = r#"{"type":"error","status":401}"#;
        for (first, last, expected) in [
            (generic, quota, Failure::LimitReached),
            (generic, billing, Failure::LimitReached),
            (
                generic,
                r#"{"type":"turn.failed","error":{"status":401}}"#,
                Failure::LoginRequired,
            ),
            (
                generic,
                r#"{"type":"turn.failed","error":{"status":429}}"#,
                Failure::Transient,
            ),
            (model, quota, Failure::ModelUnavailable),
            (auth, quota, Failure::LoginRequired),
            (generic, "", Failure::TaskFailed),
            (generic, r#"{"type":"turn.completed"}"#, Failure::TaskFailed),
        ] {
            let mut turn = Turn::default();
            turn.feed(format!("{BEGIN}{first}\n{last}").as_bytes(), true)
                .unwrap();
            let refusal = turn.finish(false, b"", Rollout::default()).err().unwrap();
            assert_eq!(refusal.reason, expected, "{first} / {last}");
            assert!(refusal.limits.is_empty());
        }
    }

    #[test]
    fn only_a_final_diagnostic_can_refine_a_generic_error_on_failed_exit() {
        let generic = r#"{"type":"error","message":"request failed"}"#;
        let completed = r#"{"type":"turn.completed"}"#;
        let auth = r#"{"type":"turn.failed","error":{"status":401}}"#;
        let retry = r#"{"type":"turn.failed","error":{"status":529}}"#;
        let model = r#"{"type":"error","code":"model_not_found"}"#;
        let quota = "UsageLimitReached";
        for (last, success, stderr, expected) in [
            ("", false, quota, Failure::LimitReached),
            (
                "",
                false,
                "unauthorized\nContent-Type: text/plain",
                Failure::LoginRequired,
            ),
            ("", false, "HTTP 429\nRetry-After: 60", Failure::Transient),
            (
                "",
                false,
                "UsageLimitReached\nworker exited",
                Failure::TaskFailed,
            ),
            (
                "",
                false,
                "UsageLimitReached\n\nRetry-After: 60",
                Failure::TaskFailed,
            ),
            (completed, true, quota, Failure::TaskFailed),
            (
                r#"{"type":"error","status":429}"#,
                false,
                "",
                Failure::TaskFailed,
            ),
            (auth, false, quota, Failure::LoginRequired),
            (retry, false, quota, Failure::Transient),
            (model, false, quota, Failure::ModelUnavailable),
        ] {
            let mut turn = Turn::default();
            turn.feed(format!("{BEGIN}{generic}\n{last}").as_bytes(), true)
                .unwrap();
            let refusal = turn
                .finish(success, stderr.as_bytes(), Rollout::default())
                .err()
                .unwrap();
            assert_eq!(refusal.reason, expected, "{last} / {stderr}");
            assert!(refusal.limits.is_empty());
        }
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
            (r#"{"status":"0429"}"#, Failure::TaskFailed),
            (r#"{"code":"+529"}"#, Failure::TaskFailed),
            (r#"{"message":"HTTP 0429"}"#, Failure::TaskFailed),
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
            // Since the shared `stream_error` (d4ef097) the standalone runner also reads a
            // bare status and prefers a specific vendor code over a message. Before it:
            // 503 and 401 were TaskFailed, the two coded cases LoginRequired and Transient.
            (r#"{"status":503}"#, Failure::Transient),
            (r#"{"http_status":502}"#, Failure::Transient),
            (r#"{"status":401}"#, Failure::LoginRequired),
            // DESIGN.md §5 model_unavailable: not a task failure.
            (
                r#"{"code":"model_not_found","message":"unauthorized"}"#,
                Failure::ModelUnavailable,
            ),
            (
                r#"{"code":"invalid_request_error","message":"stream disconnected"}"#,
                Failure::TaskFailed,
            ),
            // Quota in the message still wins over any code.
            (
                r#"{"code":"invalid_request_error","message":"usage limit"}"#,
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

    /// `codex exec --json` 0.175.0 explains a failure in one sentence, never with a code or a
    /// status (`ThreadErrorEvent` in its `exec_events.rs`). It prints the sentence twice: as an
    /// `error` and as the `turn.failed` after it.
    #[test]
    fn the_clis_own_sentences_tell_the_provider_the_login_and_the_model_from_the_task() {
        for (message, expected) in [
            // protocol/src/error.rs
            (
                "unexpected status 503 Service Unavailable: upstream error, request id: r1",
                Failure::Transient,
            ),
            (
                "unexpected status 502 Bad Gateway: Unknown error",
                Failure::Transient,
            ),
            (
                "exceeded retry limit, last status: 500 Internal Server Error",
                Failure::Transient,
            ),
            (
                "exceeded retry limit, last status: 429 Too Many Requests",
                Failure::Transient,
            ),
            (
                "We’re currently experiencing high demand, which may cause temporary errors.",
                Failure::Transient,
            ),
            (
                "Selected model is at capacity. Please try a different model.",
                Failure::Transient,
            ),
            (
                "Policy-restricted capacity is unavailable. Please try again later.",
                Failure::Transient,
            ),
            ("rate limit exceeded: Temporary limit.", Failure::Transient),
            ("request timed out", Failure::Transient),
            (
                "Connection failed: error sending request",
                Failure::Transient,
            ),
            (
                "Error while reading the server response: error decoding response body",
                Failure::Transient,
            ),
            (
                "Quota exceeded. Check your plan and billing details.",
                Failure::LimitReached,
            ),
            (
                "Your workspace is out of credits. Add credits to continue.",
                Failure::LimitReached,
            ),
            (
                "You hit your spend cap set in your workspace. Increase your spend cap to continue.",
                Failure::LimitReached,
            ),
            (
                "To use Codex with your ChatGPT plan, upgrade to Plus: https://chatgpt.com/explore/plus.",
                Failure::LimitReached,
            ),
            // login/src/auth/manager.rs
            (
                "Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.",
                Failure::LoginRequired,
            ),
            (
                "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.",
                Failure::LoginRequired,
            ),
            (
                "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.",
                Failure::LoginRequired,
            ),
            (
                "Your access token could not be refreshed. Please log out and sign in again.",
                Failure::LoginRequired,
            ),
            (
                "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.",
                Failure::LoginRequired,
            ),
            (
                "Failed to refresh token: 503 Service Unavailable",
                Failure::Transient,
            ),
            // The login server could not be reached: the HTTP client's own text, without a prefix.
            (
                "error sending request for url (https://auth.openai.com/oauth/token)",
                Failure::Transient,
            ),
            // The server's refusals, as core/tests/suite/compact.rs quotes them.
            (
                "unexpected status 404 Not Found: Model not found test-model, request id: r1",
                Failure::ModelUnavailable,
            ),
            (
                r#"{"detail":"The 'test-model' model is not supported when using Codex with a ChatGPT account."}"#,
                Failure::ModelUnavailable,
            ),
            // codex-api/src/error.rs: the code stands in for a missing message.
            ("model_not_found", Failure::ModelUnavailable),
            // What the task itself caused, and what this adapter does not know.
            (
                "Codex ran out of room in the model's context window. Start a new thread or clear earlier history before retrying.",
                Failure::TaskFailed,
            ),
            (
                "unexpected status 400 Bad Request: unknown parameter",
                Failure::TaskFailed,
            ),
            ("turn failed", Failure::TaskFailed),
        ] {
            let error = serde_json::json!({"type": "error", "message": message});
            let failed = serde_json::json!({"type": "turn.failed", "error": {"message": message}});
            let retry = r#"{"type":"error","message":"Reconnecting... 1/5 (request timed out)"}"#;
            for before in ["", retry] {
                let mut turn = Turn::default();
                turn.feed(
                    format!("{BEGIN}{before}\n{error}\n{failed}").as_bytes(),
                    true,
                )
                .unwrap();
                let refusal = turn.finish(false, b"", Rollout::default()).err().unwrap();
                assert_eq!(refusal.reason, expected, "{message}");
            }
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
        for message in [
            "request 429",
            "HTTP 4290",
            "HTTP 0429",
            "HTTP +529",
            "unexpected status 0503:",
            "status 1529",
            "HTTP 529abc",
            "request 503",
            "HTTP 5030",
            "status 503abc",
        ] {
            assert_eq!(classify(message), Failure::TaskFailed, "{message}");
        }
    }

    #[test]
    fn trailing_response_headers_preserve_only_the_last_diagnostic() {
        use crate::CodexAdapter;
        use orch_harness::{EventBody, WorkerAdapter};

        for (stderr, expected) in [
            (
                "HTTP 429 Too Many Requests\n  Retry-After: 60",
                ErrorKind::RateLimit,
            ),
            (
                "HTTP/1.1 429 Too Many Requests\nRetry-After: Mon, 14 Dec 2026 12:00:00 GMT",
                ErrorKind::RateLimit,
            ),
            (
                "UsageLimitReached\nHTTP/2 529\r\nretry-after: 0\r\n",
                ErrorKind::Overloaded,
            ),
            (
                "HTTP/2 429\r\nContent-Type: application/json\r\nRetry-After: 60\r\n",
                ErrorKind::RateLimit,
            ),
            (
                "HTTP 529\nRetry-After: 60\nX-Request-Id: abc",
                ErrorKind::Overloaded,
            ),
            (
                "HTTP 429\nDate: Mon, 14 Dec 2026 12:00:00 GMT\nContent-Length: 0",
                ErrorKind::RateLimit,
            ),
            (
                "HTTP 429\nHTTP/1.1 401 Unauthorized\nContent-Type: application/json\nX-Request-Id: abc",
                ErrorKind::Auth,
            ),
            (
                "HTTP 529\nunauthorized\n\nContent-Type: application/json",
                ErrorKind::Unknown,
            ),
            ("HTTP 429\n\nRetry-After: 60", ErrorKind::Unknown),
            (
                "HTTP 429\nContent-Type mismatch: expected json",
                ErrorKind::Unknown,
            ),
            ("HTTP 429\nRetry-After:", ErrorKind::Unknown),
            ("HTTP 429\nerror: worker exited", ErrorKind::Unknown),
            (
                "HTTP 529\nRetry-After: 60\nfatal: worker exited",
                ErrorKind::Unknown,
            ),
            ("HTTP 429\nRetry-After: 60\nunauthorized", ErrorKind::Auth),
            ("HTTP 429\nRetry-After: unauthorized", ErrorKind::Auth),
            (
                "HTTP 429\nworker exited\nRetry-After: 60",
                ErrorKind::Unknown,
            ),
        ] {
            assert_eq!(
                Turn::default()
                    .finish(false, stderr.as_bytes(), Rollout::default())
                    .err()
                    .map(|error| error.reason),
                Some(failure(expected)),
                "{stderr}"
            );
            let events = CodexAdapter.parse_stderr(stderr);
            if expected == ErrorKind::Unknown {
                assert!(events.is_empty(), "{stderr}");
            } else {
                assert!(
                    matches!(&events[0].body, EventBody::Error(e) if e.kind == expected),
                    "{stderr}"
                );
            }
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
    fn a_refusal_quoted_in_a_retry_notice_does_not_end_the_turn() {
        for refusal in [
            "unexpected status 401 Unauthorized: Unknown error",
            "unexpected status 404 Not Found: Model not found test-model",
        ] {
            let message = format!(r#""message":"Reconnecting... 1/5 ({refusal})""#);
            for notice in [
                format!(r#"{{"type":"error",{message}}}"#),
                format!(r#"{{"type":"error","error":{{{message}}}}}"#),
            ] {
                let mut turn = Turn::default();
                turn.feed(format!("{BEGIN}{notice}\n").as_bytes(), false)
                    .unwrap();
                assert!(turn.reconnecting, "{notice}");
                turn.feed(br#"{"type":"turn.completed"}"#, true).unwrap();
                assert_eq!(turn.failure, None, "{notice}");
            }
            // The end of the turn is not a notice, whatever it quotes.
            let mut turn = Turn::default();
            let end = format!(r#"{BEGIN}{{"type":"turn.failed","error":{{{message}}}}}"#);
            turn.feed(end.as_bytes(), true).unwrap();
            assert!(turn.failure.is_some_and(|f| f != Failure::Transient));
        }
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
    fn a_warning_of_the_cli_before_the_turn_is_heard_and_changes_nothing() {
        let (thread, started) = BEGIN.trim_end().split_once('\n').unwrap();
        // 0.175.0 prints its startup and model warnings as items of the type `error`.
        let warning = r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"Model metadata for `test-model` not found."}}"#;
        let answer = r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"done"}}"#;
        let completed = r#"{"type":"turn.completed"}"#;
        let lines = [thread, warning, started, warning, answer, completed];
        let mut turn = Turn::default();
        let mut heard = Vec::new();
        turn.feed_heard(lines.join("\n").as_bytes(), true, &mut |line| {
            heard.push(line.to_owned())
        })
        .unwrap();
        assert_eq!(heard, lines);
        assert_eq!(turn.text.as_deref(), Some("done"));
        assert!(turn.completed && !turn.unclassified_error);
        assert_eq!(turn.failure, None);

        // Nothing comes before the thread, and work still waits for the turn.
        let tool = r#"{"type":"item.started","item":{"type":"command_execution","command":"ls"}}"#;
        for early in [
            warning.to_owned(),
            format!("{thread}\n{answer}"),
            format!("{thread}\n{tool}"),
        ] {
            assert_eq!(
                Turn::default().feed(early.as_bytes(), true),
                Err(Failure::MalformedOutput),
                "{early}"
            );
        }
    }

    #[test]
    fn a_one_shot_stream_cannot_restart_or_extend_its_turn() {
        let completed = concat!(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"first"}}"#,
            "\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":12,"cached_input_tokens":0,"output_tokens":2}}"#,
            "\n"
        );
        for (before, late) in [
            (
                "",
                r#"{"type":"thread.started","thread_id":"019bd247-ad49-7000-a000-000000000002"}"#,
            ),
            ("", r#"{"type":"turn.started"}"#),
            (completed, r#"{"type":"turn.started"}"#),
            (
                completed,
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"late"}}"#,
            ),
            (
                completed,
                r#"{"type":"item.started","item":{"type":"command_execution","id":"t1","command":"ls"}}"#,
            ),
            (
                completed,
                r#"{"type":"item.completed","item":{"id":"item_9","type":"error","message":"late"}}"#,
            ),
        ] {
            let mut turn = Turn::default();
            turn.feed(format!("{BEGIN}{before}").as_bytes(), false)
                .unwrap();
            assert_eq!(
                turn.feed(late.as_bytes(), true),
                Err(Failure::MalformedOutput),
                "{before}{late}"
            );
            // The rollout follows this ID, and the report returns this text.
            assert_eq!(
                turn.thread_id(),
                Some("019bd247-ad49-7000-a000-000000000001")
            );
            let text = (!before.is_empty()).then_some("first");
            assert_eq!(turn.text.as_deref(), text, "{before}{late}");
        }
    }

    /// `Turn` (standalone runner) and `CodexAdapter::parse_stdout_line` (engine) read the
    /// same JSONL. On well-ordered streams of known types they must agree on rejection,
    /// final text, usage, terminal failure and completion. Ordering and unknown types are
    /// stateful checks only `Turn` makes. `web_search` is left out until the runner's
    /// handling lands separately (#38).
    #[test]
    fn engine_and_runner_parsers_agree_on_shared_streams() {
        use crate::CodexAdapter;
        use orch_harness::{EventBody, WorkerAdapter};
        let usage = r#"{"type":"turn.completed","usage":{"input_tokens":42,"cached_input_tokens":12,"output_tokens":10,"reasoning_output_tokens":3}}"#;
        let message = |text: &str| {
            format!(
                r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{text}"}}}}"#
            )
        };
        let streams = [
            format!("{}\n{}\n{usage}", message("first"), message("last")),
            r#"{"type":"turn.completed"}"#.to_owned(),
            r#"{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":2,"output_tokens":0}}"#.to_owned(),
            r#"{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":2,"reasoning_output_tokens":3}}"#.to_owned(),
            r#"{"type":"turn.completed","usage":{"input_tokens":-1}}"#.to_owned(),
            r#"{"type":"item.started","item":{"type":"mcp_tool_call"}}"#.to_owned(),
            r#"{"type":"item.completed","item":{"type":"agent_message","text":42}}"#.to_owned(),
            r#"{"type":"item.completed","item":{}}"#.to_owned(),
            r#"{"type":"item.started","item":{"type":"command_execution","command":"ls"}}"#
                .to_owned(),
            r#"{"type":"error","status":503}"#.to_owned() + "\n" + usage,
            r#"{"type":"error","status":401}"#.to_owned(),
            r#"{"type":"error","message":"Reconnecting... 1/5 (unexpected status 401 Unauthorized: Unknown error)"}"#.to_owned() + "\n" + usage,
            r#"{"type":"turn.failed","error":{"code":"usage_limit_reached"}}"#.to_owned(),
            r#"{"type":"turn.failed","error":{"code":"model_not_found","message":"unauthorized"}}"#
                .to_owned(),
            r#"{"type":"turn.failed","error":{"status":529}}"#.to_owned() + "\n" + usage,
        ];
        for body in streams {
            let input = format!("{BEGIN}{body}");
            let mut turn = Turn::default();
            let fed = turn.feed(input.as_bytes(), true);
            let events: Vec<_> = input
                .lines()
                .flat_map(|line| CodexAdapter.parse_stdout_line(line))
                .collect();
            let rejected = events
                .iter()
                .any(|e| matches!(&e.body, EventBody::Error(e) if e.kind == ErrorKind::Harness));
            assert_eq!(fed.is_err(), rejected, "{body}");
            if rejected {
                continue;
            }
            let text = events.iter().rev().find_map(|e| match &e.body {
                EventBody::Text(t) => Some(t.text.as_str()),
                _ => None,
            });
            assert_eq!(turn.text.as_deref(), text, "{body}");
            let counts = events.iter().find_map(|e| match &e.body {
                EventBody::Result(r) => r.usage,
                _ => None,
            });
            assert_eq!(
                turn.usage
                    .map(|u| (u.input - u.cached_input, u.cached_input, u.output)),
                counts.map(|u| (u.input_tokens, u.cache_read_tokens, u.output_tokens)),
                "{body}"
            );
            let failed = events.iter().find_map(|e| match &e.body {
                EventBody::Error(e) => Some(failure(e.kind)),
                _ => None,
            });
            assert_eq!(turn.failure, failed, "{body}");
            let completed = events
                .iter()
                .any(|e| matches!(&e.body, EventBody::Result(r) if !r.is_error));
            assert_eq!(turn.completed, completed, "{body}");
        }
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
