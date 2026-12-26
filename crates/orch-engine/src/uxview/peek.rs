//! Read-only attempt timeline (`ux_query("peek")`) and engine-cleaned raw log pages
//! (`ux_query("raw_log")`) (DESIGN.md §26.3, §27.2, §27.10).
//!
//! All worker and model text is secret-redacted (including optional registered secrets) and
//! stripped of terminal control/escape sequences before truncation so neither credentials nor
//! terminal escapes can reach a screen.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock};

use orch_contract::ids::{Kind, parse_id};
use orch_contract::text::strip_terminal_controls;
use orch_contract::{DisplayText, ModelInfo, PeekEntry, PeekView, RawLogPage, TextOrigin};
pub use orch_harness::event as harness_event;
use orch_harness::event::{ErrorKind, Event, EventBody, RateStatus, ToolUse};
use regex::{Captures, Regex};
use serde_json::Value;

use crate::redact::{self, Redactor};

/// Maximum timeline entries kept per attempt (matches `orch-tui` `HISTORY = 200`).
pub const MAX_PEEK_ENTRIES: usize = 200;
/// Lines per `raw_log` page.
pub const RAW_LOG_PAGE_LINES: usize = 80;
/// Maximum raw log lines kept per attempt (50 pages x 80 lines), preserving stable page indices.
/// One more line says that the rest was dropped.
pub const MAX_RAW_LINES: usize = RAW_LOG_PAGE_LINES * 50;
/// Maximum attempts retained in memory at once.
pub const MAX_TRACKED_ATTEMPTS: usize = 64;
/// Character cap for a single `PeekEntry.summary`.
pub const MAX_ENTRY_SUMMARY_CHARS: usize = 240;
/// Character cap for a single `RawLogPage` line.
pub const MAX_RAW_LINE_CHARS: usize = 512;
/// Maximum buffered UTF-8 bytes for an incomplete raw line before emitting a safe overflow marker
/// instead of publishing an unredacted fragment.
pub const MAX_RAW_PENDING_BYTES: usize = 16 * 1024;

/// An escape of a JSON string, at any depth of JSON inside JSON.
static ESCAPES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\\+([nrt"']|u[0-9a-fA-F]{4})"#).expect("escapes of a JSON string")
});

/// Bounded in-memory timeline and cleaned raw-log buffer for active and recent attempts.
#[derive(Debug)]
pub struct PeekStore {
    redactor: Option<Arc<Redactor>>,
    order: VecDeque<String>,
    attempts: HashMap<String, AttemptTrace>,
}

#[derive(Debug)]
struct AttemptTrace {
    card_id: String,
    model: Option<ModelInfo>,
    entries: VecDeque<PeekEntry>,
    next_index: i64,
    tool_names: HashMap<String, String>,
    raw_lines: Vec<DisplayText>,
    raw_pending: String,
    raw_pending_cr: bool,
    raw_pending_overflow: bool,
    raw_truncated: bool,
}

impl Default for PeekStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PeekStore {
    /// Create a store using the redactor in force when a line comes.
    #[must_use]
    pub fn new() -> Self {
        Self {
            redactor: None,
            order: VecDeque::new(),
            attempts: HashMap::new(),
        }
    }

    /// Create a store that also masks secrets registered on `redactor`.
    #[must_use]
    pub fn with_redactor(redactor: Arc<Redactor>) -> Self {
        Self {
            redactor: Some(redactor),
            order: VecDeque::new(),
            attempts: HashMap::new(),
        }
    }

    /// Register an attempt so subsequent events and raw output can be recorded, or update the
    /// model metadata on an already-registered `(attempt_id, card_id)` pair.
    ///
    /// Returns `false` if `attempt_id` or `card_id` is not a valid manager ID, or if `attempt_id`
    /// is already bound to a different `card_id` (preserving the existing card and its logs).
    pub fn start_attempt(
        &mut self,
        attempt_id: impl Into<String>,
        card_id: impl Into<String>,
        model: Option<ModelInfo>,
    ) -> bool {
        let attempt_id = attempt_id.into();
        let card_id = card_id.into();
        if parse_id(&attempt_id, Some(Kind::Attempt)).is_err()
            || parse_id(&card_id, Some(Kind::Card)).is_err()
        {
            return false;
        }
        if let Some(existing) = self.attempts.get_mut(&attempt_id) {
            if existing.card_id != card_id {
                return false;
            }
            if model.is_some() {
                existing.model = model;
            }
            return true;
        }
        while self.order.len() >= MAX_TRACKED_ATTEMPTS {
            if let Some(oldest) = self.order.pop_front() {
                self.attempts.remove(&oldest);
            }
        }
        self.order.push_back(attempt_id.clone());
        self.attempts.insert(
            attempt_id,
            AttemptTrace {
                card_id,
                model,
                entries: VecDeque::new(),
                next_index: 0,
                tool_names: HashMap::new(),
                raw_lines: Vec::new(),
                raw_pending: String::new(),
                raw_pending_cr: false,
                raw_pending_overflow: false,
                raw_truncated: false,
            },
        );
        true
    }

    /// Update the model metadata shown on an already-tracked attempt.
    pub fn set_model(&mut self, attempt_id: &str, model: Option<ModelInfo>) -> bool {
        let Some(trace) = self.attempts.get_mut(attempt_id) else {
            return false;
        };
        trace.model = model;
        true
    }

    /// Record one parsed adapter [`Event`] into the attempt's timeline.
    ///
    /// Ignores unknown attempts, non-finite timestamps, empty text chunks, usage that is still
    /// allowed (only an observation of the limit, §26.2), and non-error `ToolResult` / `Init` /
    /// `Result` / `Unknown` events.
    pub fn record_event(&mut self, attempt_id: &str, at: f64, event: &Event) {
        self.record_body(attempt_id, at, &event.body);
    }

    /// Record one [`EventBody`] into the attempt's timeline.
    pub fn record_body(&mut self, attempt_id: &str, at: f64, body: &EventBody) {
        if !at.is_finite() || !self.attempts.contains_key(attempt_id) {
            return;
        }
        let redactor = self.redactor.clone().unwrap_or_else(redact::current);
        let redactor_ref = &*redactor;
        let Some(trace) = self.attempts.get_mut(attempt_id) else {
            return;
        };

        match body {
            EventBody::ToolUse(tu) => {
                let clean_name = clean_inline_label(&tu.name, redactor_ref);
                if let Some(id) = &tu.id {
                    if trace.tool_names.len() >= MAX_PEEK_ENTRIES * 2 {
                        trace.tool_names.clear();
                    }
                    trace.tool_names.insert(id.clone(), clean_name.clone());
                }
                let summary_raw = summarize_tool_use(tu, redactor_ref);
                let summary = display_redacted_capped(
                    &summary_raw,
                    TextOrigin::Worker,
                    MAX_ENTRY_SUMMARY_CHARS,
                    redactor_ref,
                );
                trace.push_entry(at, "tool_use", Some(clean_name), summary, false);
            }
            EventBody::ToolResult(tr) => {
                if !tr.is_error {
                    return;
                }
                let name = tr
                    .tool_use_id
                    .as_deref()
                    .and_then(|id| trace.tool_names.get(id).cloned());
                let text = match &name {
                    Some(tool) => format!("{tool} failed"),
                    None => "tool failed".to_owned(),
                };
                let summary = display_redacted_capped(
                    &text,
                    TextOrigin::Worker,
                    MAX_ENTRY_SUMMARY_CHARS,
                    redactor_ref,
                );
                trace.push_entry(at, "tool_result", name, summary, true);
            }
            EventBody::Text(t) => {
                let cleaned = sanitize_and_redact(&t.text, redactor_ref);
                let collapsed = collapse_whitespace_line(&cleaned);
                if collapsed.is_empty() {
                    return;
                }
                let summary =
                    display_capped(&collapsed, TextOrigin::Model, MAX_ENTRY_SUMMARY_CHARS);
                trace.push_entry(at, "text", None, summary, false);
            }
            EventBody::Error(err) => {
                let kind_name = error_kind_label(err.kind);
                let cleaned = sanitize_and_redact(&err.message, redactor_ref);
                let collapsed = collapse_whitespace_line(&cleaned);
                let text = if collapsed.is_empty() {
                    match err.http_status {
                        Some(code) => format!("{kind_name} (HTTP {code})"),
                        None => kind_name.to_owned(),
                    }
                } else {
                    collapsed
                };
                let summary = display_capped(&text, TextOrigin::Worker, MAX_ENTRY_SUMMARY_CHARS);
                trace.push_entry(at, "error", Some(kind_name.to_owned()), summary, true);
            }
            EventBody::RateLimit(rl) if rl.status == RateStatus::Allowed => {}
            EventBody::RateLimit(rl) => {
                let status = rate_status_label(rl.status);
                let window = rl
                    .window
                    .as_deref()
                    .map(|w| clean_inline_label(w, redactor_ref))
                    .filter(|w| !w.is_empty());
                let text = match (&window, rl.utilization) {
                    (Some(w), Some(u)) if u.is_finite() => {
                        format!("{w}: {status} ({:.0}%)", (u * 100.0).clamp(0.0, 100.0))
                    }
                    (Some(w), _) => format!("{w}: {status}"),
                    (None, _) => status.to_owned(),
                };
                let summary = display_capped(&text, TextOrigin::Worker, MAX_ENTRY_SUMMARY_CHARS);
                trace.push_entry(at, "rate_limit", window, summary, false);
            }
            EventBody::ApiRetry(retry) => {
                let kind_name = error_kind_label(retry.error_kind);
                let text = match (retry.attempt, retry.max_retries, retry.http_status) {
                    (Some(a), Some(m), Some(code)) => {
                        format!("retry {a}/{m} ({kind_name}, HTTP {code})")
                    }
                    (Some(a), Some(m), None) => format!("retry {a}/{m} ({kind_name})"),
                    (_, _, Some(code)) => format!("retry ({kind_name}, HTTP {code})"),
                    _ => format!("retry ({kind_name})"),
                };
                let summary = display_capped(&text, TextOrigin::Worker, MAX_ENTRY_SUMMARY_CHARS);
                trace.push_entry(at, "api_retry", Some(kind_name.to_owned()), summary, false);
            }
            EventBody::Compaction(c) => {
                let trigger = c
                    .trigger
                    .as_deref()
                    .map(|t| clean_inline_label(t, redactor_ref))
                    .filter(|t| !t.is_empty());
                let text = match (&trigger, c.pre_tokens) {
                    (Some(t), Some(tok)) => format!("compaction ({t}, {tok} tokens)"),
                    (Some(t), None) => format!("compaction ({t})"),
                    (None, Some(tok)) => format!("compaction ({tok} tokens)"),
                    (None, None) => "compaction".to_owned(),
                };
                let summary = display_capped(&text, TextOrigin::Worker, MAX_ENTRY_SUMMARY_CHARS);
                trace.push_entry(at, "compaction", trigger, summary, false);
            }
            EventBody::Init(_) | EventBody::Result(_) | EventBody::Unknown | _ => {}
        }
    }

    /// Append raw stdout/stderr bytes for `attempt_id`, buffering incomplete lines across chunk
    /// boundaries so secrets split across chunks are redacted on the whole line before publishing.
    ///
    /// Complete lines terminated by `\n`, `\r\n`, or `\r` (including CRLF split across chunks) are
    /// sanitized, redacted, capped, and published immediately; trailing incomplete output stays
    /// buffered until the next newline or [`Self::finish_attempt`].
    pub fn record_raw_chunk(&mut self, attempt_id: &str, chunk: &str) {
        if chunk.is_empty() || !self.attempts.contains_key(attempt_id) {
            return;
        }
        let redactor = self.redactor.clone().unwrap_or_else(redact::current);
        let redactor_ref = &*redactor;
        let Some(trace) = self.attempts.get_mut(attempt_id) else {
            return;
        };

        let mut chars = chunk.chars().peekable();
        if trace.raw_pending_cr {
            trace.raw_pending_cr = false;
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
        }
        while let Some(c) = chars.next() {
            match c {
                '\n' => trace.flush_pending_raw(redactor_ref),
                '\r' => {
                    trace.flush_pending_raw(redactor_ref);
                    if chars.peek() == Some(&'\n') {
                        let _ = chars.next();
                    } else if chars.peek().is_none() {
                        trace.raw_pending_cr = true;
                    }
                }
                ch => {
                    if !trace.raw_pending_overflow {
                        if trace.raw_pending.len() + ch.len_utf8() > MAX_RAW_PENDING_BYTES {
                            trace.raw_pending.clear();
                            trace.raw_pending_overflow = true;
                        } else {
                            trace.raw_pending.push(ch);
                        }
                    }
                }
            }
        }
    }

    /// Flush any trailing incomplete raw log line when the attempt stream closes.
    pub fn finish_attempt(&mut self, attempt_id: &str) {
        let redactor = self.redactor.clone().unwrap_or_else(redact::current);
        let redactor_ref = &*redactor;
        let Some(trace) = self.attempts.get_mut(attempt_id) else {
            return;
        };
        trace.raw_pending_cr = false;
        if !trace.raw_pending.is_empty() || trace.raw_pending_overflow {
            trace.flush_pending_raw(redactor_ref);
        }
    }

    /// Build a [`PeekView`] for `attempt_id` starting at `since_index`.
    /// Returns `None` if `attempt_id` is unknown or `since_index < 0`.
    #[must_use]
    pub fn peek_view(&self, attempt_id: &str, since_index: i64) -> Option<PeekView> {
        if since_index < 0 {
            return None;
        }
        let trace = self.attempts.get(attempt_id)?;
        let mut entries: Vec<PeekEntry> = trace
            .entries
            .iter()
            .filter(|e| e.index >= since_index)
            .cloned()
            .collect();
        if entries.len() > MAX_PEEK_ENTRIES {
            entries = entries.split_off(entries.len() - MAX_PEEK_ENTRIES);
        }
        Some(PeekView {
            attempt_id: attempt_id.to_owned(),
            card_id: trace.card_id.clone(),
            model: trace.model.clone(),
            entries,
            next_index: trace.next_index.max(since_index),
            raw_pages: trace.raw_pages(),
        })
    }

    /// Build one [`RawLogPage`] (`0 <= page < pages`) for `attempt_id`.
    /// Returns `None` if `attempt_id` is unknown or `page` is out of bounds.
    #[must_use]
    pub fn raw_log_page(&self, attempt_id: &str, page: i64) -> Option<RawLogPage> {
        let trace = self.attempts.get(attempt_id)?;
        let pages = trace.raw_pages();
        if page < 0 || page >= pages {
            return None;
        }
        let page_idx = usize::try_from(page).ok()?;
        let start = page_idx.checked_mul(RAW_LOG_PAGE_LINES)?;
        let end = start
            .saturating_add(RAW_LOG_PAGE_LINES)
            .min(trace.raw_lines.len());
        if start >= trace.raw_lines.len() {
            return None;
        }
        Some(RawLogPage {
            attempt_id: attempt_id.to_owned(),
            page,
            pages,
            lines: trace.raw_lines[start..end].to_vec(),
        })
    }

    /// Whether `attempt_id` is currently tracked in the store.
    #[must_use]
    pub fn contains(&self, attempt_id: &str) -> bool {
        self.attempts.contains_key(attempt_id)
    }
}

impl AttemptTrace {
    fn push_entry(
        &mut self,
        at: f64,
        kind: &str,
        name: Option<String>,
        summary: DisplayText,
        is_error: bool,
    ) {
        let index = self.next_index;
        self.next_index += 1;
        if self.entries.len() >= MAX_PEEK_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(PeekEntry {
            index,
            at,
            kind: kind.to_owned(),
            name,
            summary,
            is_error,
        });
    }

    fn raw_pages(&self) -> i64 {
        let pages = self.raw_lines.len().div_ceil(RAW_LOG_PAGE_LINES);
        i64::try_from(pages).unwrap_or(i64::MAX)
    }

    /// Whether no more line is kept. The first one dropped leaves a line that says so.
    fn raw_full(&mut self) -> bool {
        let full = self.raw_lines.len() >= MAX_RAW_LINES;
        if full && !self.raw_truncated {
            self.raw_truncated = true;
            let cut = format!("[log cut: only the first {MAX_RAW_LINES} lines are kept]");
            self.raw_lines
                .push(DisplayText::new(cut, TextOrigin::Worker));
        }
        full
    }

    fn flush_pending_raw(&mut self, redactor: &Redactor) {
        let overflow = self.raw_pending_overflow;
        let line = std::mem::take(&mut self.raw_pending);
        self.raw_pending_overflow = false;
        if self.raw_full() {
            return;
        }
        if overflow {
            let mut omitted =
                DisplayText::new("[line omitted: exceeded buffer cap]", TextOrigin::Worker);
            omitted.truncated = true;
            self.raw_lines.push(omitted);
            return;
        }
        let cleaned = sanitize_and_redact(&line, redactor);
        for sub in cleaned.split('\n') {
            if self.raw_full() {
                break;
            }
            self.raw_lines
                .push(display_capped(sub, TextOrigin::Worker, MAX_RAW_LINE_CHARS));
        }
    }
}

/// Validate a [`PeekView`] against the contract invariants checked by `orch-tui` (§27.10).
#[must_use]
pub fn valid_peek_view(view: &PeekView) -> bool {
    parse_id(&view.attempt_id, Some(Kind::Attempt)).is_ok()
        && parse_id(&view.card_id, Some(Kind::Card)).is_ok()
        && view.raw_pages >= 0
        && view.next_index >= 0
        && view.entries.len() <= MAX_PEEK_ENTRIES
        && view.entries.iter().all(|e| {
            e.at.is_finite()
                && (0..=view.next_index).contains(&e.index)
                && !e.kind.trim().is_empty()
                && e.summary.tainted()
                && e.summary.origin != TextOrigin::Engine
        })
        && view.entries.windows(2).all(|w| w[0].index < w[1].index)
}

/// Validate a [`RawLogPage`] against the contract invariants checked by `orch-tui` (§27.2, §27.10).
#[must_use]
pub fn valid_raw_log_page(log: &RawLogPage) -> bool {
    parse_id(&log.attempt_id, Some(Kind::Attempt)).is_ok()
        && log.pages > 0
        && (0..log.pages).contains(&log.page)
        && log
            .lines
            .iter()
            .all(|line| line.origin == TextOrigin::Worker && line.tainted())
}

/// Strip terminal control/escape sequences and format characters first so an ANSI sequence or
/// invisible code point glued to a token cannot defeat secret boundary matching, then mask secrets.
///
/// The CLIs print JSON, also inside JSON. There the letter of a `\n` stands right before a token
/// that starts a line, and a quote has backslashes before it, so neither the token nor the field
/// is seen. The text is therefore read without its escapes too, and shown so when that finds more.
fn sanitize_and_redact(text: &str, redactor: &Redactor) -> String {
    let masked = redactor.redact(&strip_terminal_controls(text));
    if !masked.contains('\\') {
        return masked;
    }
    let read = ESCAPES.replace_all(&masked, |found: &Captures<'_>| match &found[1] {
        "n" | "r" | "t" => " ".to_owned(),
        quote @ ("\"" | "'") => quote.to_owned(),
        code => u32::from_str_radix(&code[1..], 16)
            .ok()
            .and_then(char::from_u32)
            .map_or_else(|| " ".to_owned(), String::from),
    });
    let read = strip_terminal_controls(&read);
    let found = redactor.redact(&read);
    if found == read { masked } else { found }
}

fn display_redacted_capped(
    text: &str,
    origin: TextOrigin,
    max_chars: usize,
    redactor: &Redactor,
) -> DisplayText {
    let cleaned = sanitize_and_redact(text, redactor);
    display_capped(&cleaned, origin, max_chars)
}

fn display_capped(text: &str, origin: TextOrigin, max_chars: usize) -> DisplayText {
    let safe = strip_terminal_controls(text);
    let mut chars = safe.char_indices();
    match chars.nth(max_chars) {
        None => DisplayText::new(safe.into_owned(), origin),
        Some((end, _)) => {
            let mut d = DisplayText::new(&safe[..end], origin);
            d.truncated = true;
            d
        }
    }
}

pub(super) fn clean_inline_label(raw: &str, redactor: &Redactor) -> String {
    let cleaned = sanitize_and_redact(raw, redactor);
    collapse_whitespace_line(&cleaned)
}

fn collapse_whitespace_line(s: &str) -> String {
    let mut out = String::new();
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn summarize_tool_use(tu: &ToolUse, redactor: &Redactor) -> String {
    let redacted = redactor.redact_obj(&tu.input);
    let candidate = match &redacted {
        Value::Object(map) => {
            if let Some(cmd) = map.get("command").and_then(Value::as_str) {
                cmd.to_owned()
            } else if let Some(path) = map
                .get("file_path")
                .or_else(|| map.get("path"))
                .and_then(Value::as_str)
            {
                if let Some(pattern) = map.get("pattern").and_then(Value::as_str) {
                    format!("{pattern} {path}")
                } else {
                    path.to_owned()
                }
            } else if let Some(pattern) = map
                .get("pattern")
                .or_else(|| map.get("query"))
                .or_else(|| map.get("url"))
                .or_else(|| map.get("description"))
                .and_then(Value::as_str)
            {
                pattern.to_owned()
            } else if map.is_empty() {
                tu.name.clone()
            } else {
                serde_json::to_string(&redacted).unwrap_or_else(|_| tu.name.clone())
            }
        }
        Value::String(s) if !s.trim().is_empty() => s.clone(),
        Value::Null => tu.name.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| tu.name.clone()),
    };
    let collapsed = collapse_whitespace_line(&sanitize_and_redact(&candidate, redactor));
    if collapsed.is_empty() {
        clean_inline_label(&tu.name, redactor)
    } else {
        collapsed
    }
}

fn error_kind_label(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::RateLimit => "rate_limit",
        ErrorKind::Overloaded => "overloaded",
        ErrorKind::Quota => "quota",
        ErrorKind::Billing => "billing",
        ErrorKind::CreditsRequired => "credits_required",
        ErrorKind::Auth => "auth",
        ErrorKind::ModelNotFound => "model_not_found",
        ErrorKind::Server => "server",
        ErrorKind::Network => "network",
        ErrorKind::InvalidRequest => "invalid_request",
        ErrorKind::ContentBlocked => "content_blocked",
        ErrorKind::Timeout => "timeout",
        ErrorKind::Harness => "harness",
        ErrorKind::UpgradeRequired => "upgrade_required",
        ErrorKind::Unknown => "unknown",
        _ => "error",
    }
}

fn rate_status_label(status: RateStatus) -> &'static str {
    match status {
        RateStatus::Allowed => "allowed",
        RateStatus::Warning => "allowed_warning",
        RateStatus::Rejected => "rejected",
        RateStatus::Unknown => "unknown",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_harness::event::{
        ApiRetry, Compaction, ErrorEvent, ErrorSource, Event, EventBody, RateLimit, Text,
        ToolResult, ToolUse,
    };
    use serde_json::json;

    fn ev(body: EventBody) -> Event {
        Event::new("claude", body)
    }

    #[test]
    fn a_log_that_was_cut_says_so_in_one_last_line() {
        let mut store = PeekStore::new();
        assert!(store.start_attempt("A1", "C00001", None));
        let last = |store: &PeekStore| {
            let pages = store.raw_log_page("A1", 0).unwrap().pages;
            let page = store.raw_log_page("A1", pages - 1).unwrap();
            assert!(valid_raw_log_page(&page));
            (pages, page.lines.last().unwrap().text.clone())
        };
        store.record_raw_chunk("A1", &"line\n".repeat(MAX_RAW_LINES));
        assert_eq!(last(&store), (50, "line".to_owned()));
        store.record_raw_chunk("A1", "one more\nand another\n");
        let cut = "[log cut: only the first 4000 lines are kept]";
        assert_eq!(last(&store), (51, cut.to_owned()));
        assert_eq!(store.raw_log_page("A1", 50).unwrap().lines.len(), 1);
    }

    #[test]
    fn timeline_incremental_polling_and_raw_log_pagination_hold_contract_invariants() {
        let mut store = PeekStore::new();
        assert!(!store.start_attempt("bad", "C00001", None));
        assert!(!store.start_attempt("A31", "bad", None));
        assert!(store.start_attempt("A31", "C00009", None));

        store.record_event(
            "A31",
            1_765_399_680.0,
            &ev(EventBody::ToolUse(ToolUse {
                id: Some("tu-1".into()),
                name: "Read".into(),
                input: json!({"file_path": "src/api/places.py"}),
            })),
        );
        store.record_event(
            "A31",
            1_765_399_700.0,
            &ev(EventBody::ToolUse(ToolUse {
                id: Some("tu-2".into()),
                name: "Grep".into(),
                input: json!({"pattern": "fetchPlaces", "path": "src/"}),
            })),
        );
        store.record_event(
            "A31",
            1_765_399_760.0,
            &ev(EventBody::Text(Text {
                text: "Matching response shape to tests.\n".into(),
            })),
        );
        // Neither the usage that the CLI reports at its start nor a non-error ToolResult
        // clutters the timeline.
        store.record_event(
            "A31",
            1_765_399_765.0,
            &ev(EventBody::RateLimit(RateLimit {
                status: RateStatus::Allowed,
                window: Some("seven_day".into()),
                resets_at: None,
                utilization: Some(0.13),
                overage_enabled: None,
                using_overage: None,
            })),
        );
        store.record_event(
            "A31",
            1_765_399_770.0,
            &ev(EventBody::ToolResult(ToolResult {
                tool_use_id: Some("tu-1".into()),
                is_error: false,
            })),
        );

        // First poll from 0.
        let batch1 = store.peek_view("A31", 0).unwrap();
        assert!(valid_peek_view(&batch1));
        assert_eq!(batch1.entries.len(), 3);
        assert_eq!(batch1.next_index, 3);
        assert_eq!(batch1.entries[0].summary.text(), "src/api/places.py");
        assert_eq!(batch1.entries[0].summary.origin, TextOrigin::Worker);
        assert_eq!(batch1.entries[1].summary.text(), "fetchPlaces src/");
        assert_eq!(batch1.entries[2].kind, "text");
        assert_eq!(batch1.entries[2].summary.origin, TextOrigin::Model);
        assert_eq!(batch1.raw_pages, 0);
        assert!(store.raw_log_page("A31", 0).is_none());

        // Error tool result + API retry + compaction + rate limit arrive after first poll.
        store.record_event(
            "A31",
            1_765_399_800.0,
            &ev(EventBody::ToolUse(ToolUse {
                id: Some("tu-3".into()),
                name: "Bash".into(),
                input: json!({"command": "npx vitest run tests/api"}),
            })),
        );
        store.record_event(
            "A31",
            1_765_399_802.0,
            &ev(EventBody::ToolResult(ToolResult {
                tool_use_id: Some("tu-3".into()),
                is_error: true,
            })),
        );
        store.record_event(
            "A31",
            1_765_399_810.0,
            &ev(EventBody::RateLimit(RateLimit {
                status: RateStatus::Warning,
                window: Some("five_hour".into()),
                resets_at: None,
                utilization: Some(0.85),
                overage_enabled: None,
                using_overage: None,
            })),
        );
        store.record_event(
            "A31",
            1_765_399_815.0,
            &ev(EventBody::ApiRetry(ApiRetry {
                attempt: Some(1),
                max_retries: Some(3),
                delay_ms: Some(500),
                http_status: Some(429),
                error_kind: ErrorKind::RateLimit,
            })),
        );
        store.record_event(
            "A31",
            1_765_399_820.0,
            &ev(EventBody::Compaction(Compaction {
                trigger: Some("auto".into()),
                pre_tokens: Some(120_000),
            })),
        );

        // Append 165 raw log lines -> 3 pages (80 + 80 + 5).
        let raw_chunk = (0..165).map(|i| format!("line-{i}\n")).collect::<String>();
        store.record_raw_chunk("A31", &raw_chunk);

        let batch2 = store.peek_view("A31", batch1.next_index).unwrap();
        assert!(valid_peek_view(&batch2));
        assert_eq!(batch2.entries.len(), 5);
        assert_eq!(batch2.entries[0].index, 3);
        assert_eq!(batch2.entries[1].kind, "tool_result");
        assert_eq!(batch2.entries[1].name.as_deref(), Some("Bash"));
        assert!(batch2.entries[1].is_error);
        assert_eq!(batch2.next_index, 8);
        assert_eq!(batch2.raw_pages, 3);

        let p0 = store.raw_log_page("A31", 0).unwrap();
        let p2 = store.raw_log_page("A31", 2).unwrap();
        assert!(valid_raw_log_page(&p0));
        assert!(valid_raw_log_page(&p2));
        assert_eq!(p0.lines.len(), RAW_LOG_PAGE_LINES);
        assert_eq!(p2.lines.len(), 5);
        assert_eq!(p2.lines[4].text(), "line-164");
        assert!(store.raw_log_page("A31", -1).is_none());
        assert!(store.raw_log_page("A31", 3).is_none());
        assert!(store.peek_view("A31", -1).is_none());
    }

    #[test]
    fn redacts_pattern_and_registered_secrets_and_strips_terminal_escapes() {
        let custom_secret = "my-super-secret-value-998877";
        let redactor = Arc::new(Redactor::new([custom_secret], []).unwrap());
        let mut store = PeekStore::with_redactor(redactor);
        assert!(store.start_attempt("A1", "C00001", None));

        let api_key = format!("sk-ant-api03-{}", "A1b2C3d4".repeat(4));
        store.record_event(
            "A1",
            100.0,
            &ev(EventBody::ToolUse(ToolUse {
                id: Some("tu-sec".into()),
                name: "Bash\x1b[31m".into(),
                input: json!({
                    "api_key": custom_secret,
                    "command": format!("echo \x1b[32m{api_key}\x1b[0m {custom_secret}")
                }),
            })),
        );
        store.record_event(
            "A1",
            101.0,
            &ev(EventBody::Error(ErrorEvent {
                kind: ErrorKind::Auth,
                source: ErrorSource::Stderr,
                http_status: Some(401),
                message: format!("denied for {api_key} and {custom_secret}"),
            })),
        );
        store.record_raw_chunk(
            "A1",
            &format!("\x1b[31mFAIL\x1b[0m token={api_key} custom={custom_secret}\u{202e}\n"),
        );

        let view = store.peek_view("A1", 0).unwrap();
        assert!(valid_peek_view(&view));
        for entry in &view.entries {
            assert!(!entry.summary.text().contains(&api_key));
            assert!(!entry.summary.text().contains(custom_secret));
            assert!(!entry.summary.text().contains('\x1b'));
            assert!(entry.summary.tainted());
        }
        assert_eq!(view.entries[0].name.as_deref(), Some("Bash"));

        let page = store.raw_log_page("A1", 0).unwrap();
        assert!(valid_raw_log_page(&page));
        let line = page.lines[0].text();
        assert!(!line.contains(&api_key));
        assert!(!line.contains(custom_secret));
        assert!(!line.contains('\x1b'));
        assert!(!line.contains('\u{202e}'));
        assert!(line.contains("FAIL"));
    }

    #[test]
    fn the_escapes_of_a_json_line_hide_no_secret() {
        let token = format!("ghp_{}", "aB3d".repeat(9));
        let opaque = "Zx81QmTr5pLw92Kd";
        let file = json!({"access_token": opaque, "log": format!("key:\n{token}")}).to_string();
        let lines = [
            json!({"content": format!("key:\n{token}")}),
            json!({"content": format!("a\t{token}\r\nb")}),
            json!({"content": format!("\u{1b}[32m{token}\u{1b}[0m")}),
            json!({"content": file}),
            json!({"content": json!({"content": file}).to_string()}),
        ];
        for line in lines {
            let mut store = PeekStore::new();
            assert!(store.start_attempt("A1", "C00001", None));
            store.record_raw_chunk("A1", &format!("{line}\n"));
            let page = store.raw_log_page("A1", 0).unwrap();
            assert_eq!(page.lines.len(), 1);
            let shown = page.lines[0].text();
            assert!(!shown.contains(&token), "{shown}");
            assert!(!shown.contains(opaque), "{shown}");
            assert!(shown.contains("[REDACTED:"), "{shown}");
        }
        // A line without a secret is shown as it was printed.
        let line = json!({"content": "one\n\"two\"\tthree"}).to_string();
        assert_eq!(sanitize_and_redact(&line, &redact::current()), line);
    }

    #[test]
    fn enforces_ring_bounds_and_attempt_eviction_without_breaking_cursors() {
        let mut store = PeekStore::new();
        assert!(store.start_attempt("A1", "C00001", None));
        for i in 0..250 {
            store.record_event(
                "A1",
                100.0 + f64::from(i),
                &ev(EventBody::Text(Text {
                    text: format!("step {i}"),
                })),
            );
        }
        let view = store.peek_view("A1", 0).unwrap();
        assert!(valid_peek_view(&view));
        assert_eq!(view.entries.len(), MAX_PEEK_ENTRIES);
        assert_eq!(view.entries.first().unwrap().index, 50);
        assert_eq!(view.entries.last().unwrap().index, 249);
        assert_eq!(view.next_index, 250);

        // Eviction beyond MAX_TRACKED_ATTEMPTS drops oldest attempts cleanly.
        for i in 2..=(MAX_TRACKED_ATTEMPTS + 5) {
            assert!(store.start_attempt(format!("A{i}"), "C00001", None));
        }
        assert!(!store.contains("A1"));
        assert!(store.contains(&format!("A{}", MAX_TRACKED_ATTEMPTS + 5)));
    }

    #[test]
    fn validates_peek_testing_mock_scenario_and_rejects_corrupted_views() {
        let raw = include_str!("../../../orch-mock/scenarios/peek_testing.json");
        let parsed: Value = serde_json::from_str(raw).unwrap();
        let peek: PeekView = serde_json::from_value(parsed["queries"]["peek"].clone()).unwrap();
        let log: RawLogPage = serde_json::from_value(parsed["queries"]["raw_log"].clone()).unwrap();
        assert!(valid_peek_view(&peek));
        assert!(valid_raw_log_page(&log));

        // Engine origin in PeekEntry summary is rejected.
        let mut bad_peek = peek.clone();
        bad_peek.entries[0].summary = DisplayText::new("engine", TextOrigin::Engine);
        assert!(!valid_peek_view(&bad_peek));

        // Non-Worker origin in RawLogPage is rejected.
        let mut bad_log = log.clone();
        bad_log.lines[0] = DisplayText::new("model line", TextOrigin::Model);
        assert!(!valid_raw_log_page(&bad_log));
    }

    #[test]
    fn buffers_split_chunks_crlf_trailing_newlines_overflow_and_blocks_card_rebind() {
        let secret = "split-secret-token-99887766";
        let redactor = Arc::new(Redactor::new([secret], []).unwrap());
        let mut store = PeekStore::with_redactor(redactor);
        assert!(store.start_attempt("A1", "C00001", None));

        // 1. Secret split across two chunks stays hidden until newline, then is redacted whole.
        store.record_raw_chunk("A1", "prefix=split-secret-");
        assert!(store.raw_log_page("A1", 0).is_none());
        store.record_raw_chunk("A1", "token-99887766\r");
        // Split CRLF: \n in the next chunk must not produce an extra blank line.
        store.record_raw_chunk("A1", "\nsecond-line");
        assert_eq!(store.raw_log_page("A1", 0).unwrap().lines.len(), 1);
        let first = store.raw_log_page("A1", 0).unwrap().lines[0]
            .text()
            .to_owned();
        assert!(!first.contains("split-secret-"));
        assert!(!first.contains("token-99887766"));
        assert!(first.contains("prefix="));

        // Stream end flushes the trailing line without a newline.
        store.finish_attempt("A1");
        let lines = &store.raw_log_page("A1", 0).unwrap().lines;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].text(), "second-line");

        // 2. Oversized line without newline never leaks an unredacted fragment.
        let mut big = "x".repeat(MAX_RAW_PENDING_BYTES + 32);
        big.push_str(secret);
        big.push('\n');
        store.record_raw_chunk("A1", &big);
        let after_big = &store.raw_log_page("A1", 0).unwrap().lines;
        assert_eq!(after_big.len(), 3);
        assert!(after_big[2].truncated());
        assert!(!after_big[2].text().contains(secret));

        // 3. Exact 80-line trailing-newline input occupies exactly 1 page (no extra blank line).
        assert!(store.start_attempt("A2", "C00002", None));
        store.record_raw_chunk("A2", &"alpha\n".repeat(RAW_LOG_PAGE_LINES));
        assert_eq!(store.peek_view("A2", 0).unwrap().raw_pages, 1);
        let page0 = store.raw_log_page("A2", 0).unwrap();
        assert_eq!(page0.pages, 1);
        assert_eq!(page0.lines.len(), RAW_LOG_PAGE_LINES);
        assert!(store.raw_log_page("A2", 1).is_none());

        // 4. Attempting to rebind A1 to a different card C00002 is rejected and preserves C00001.
        assert!(!store.start_attempt("A1", "C00002", None));
        let view_a1 = store.peek_view("A1", 0).unwrap();
        assert_eq!(view_a1.card_id, "C00001");
        assert_eq!(store.raw_log_page("A1", 0).unwrap().lines.len(), 3);
    }
}
