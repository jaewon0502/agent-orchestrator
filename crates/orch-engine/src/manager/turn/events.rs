//! Normalize a single stream-json turn without retaining raw CLI diagnostics.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind::NotFound;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::{Duration, SystemTime};

use orch_contract::{Ecosystem, PackageChange};
use orch_harness::{
    ErrorKind, EventBody, Launch, RateStatus, ResultEvent, Role, ToolResult, ToolUse, WorkerAdapter,
};
use serde_json::{Value, json};

use super::deadline::NOT_STARTED;
use super::watch::call_cap;
use super::{Drift, Failure, LoginRequired, Response, Timeout, Transient, WorkerFailure};
use crate::gitops::glob_text;
use crate::manager::blind::FINDING_KINDS;
use crate::manager::cli::Usage;
use crate::manager::live;
use crate::manager::ports::ModelWindow;
use crate::manager::worker_status::{BLOCKED_REASONS, PREMISE_BROKEN, parse_worker_status};
use crate::problem_codes::MCP_NOT_CONNECTED;
use crate::router::same_model;

// Match the worker report and the verdicts blind::run accepts.
pub(super) fn schema(role: Role) -> String {
    let string = json!({"type":"string"});
    if role == Role::R1 {
        json!({
            "type":"object","additionalProperties":false,"required":["status","claims"],
            "properties":{
                "status":{"type":"string","enum":["done","blocked",PREMISE_BROKEN]},
                "blocked_reason":{"type":"string","enum":BLOCKED_REASONS},
                "missing_dependency":{"type":"object","additionalProperties":false,
                    "required":["ecosystem","name","change","reason"],
                    "properties":{
                        "ecosystem":{"type":"string","enum":Ecosystem::ALL},
                        "name":string,"version_spec":string,
                        "change":{"type":"string","enum":PackageChange::ALL},
                        "reason":string}},
                PREMISE_BROKEN:{"type":"object","additionalProperties":false,
                    "required":["premise","evidence","proposal","weakens_acceptance"],
                    "properties":{
                        "premise":string,"evidence":string,"proposal":string,
                        "counterexample":{"type":"object","additionalProperties":false,
                            "required":["argv","observed","required"],
                            "properties":{"argv":{"type":"array","items":string},
                                "observed":string,"required":string}},
                        "weakens_acceptance":{"type":"boolean"}}},
                "claims":{"type":"object","additionalProperties":false,
                    "required":["done","remaining","caution","ruled_out"],
                    "properties":{"done":string,"remaining":string,"caution":string,
                        "ruled_out":{"type":"array","items":string}}}
            }
        })
    } else {
        let text = |max| json!({"type":"string","minLength":1,"maxLength":max});
        json!({
            "type":"object","additionalProperties":false,"required":["verdict","findings","repro_tests"],
            "properties":{
                "verdict":{"type":"string","enum":["PASS","PASS_CONDITIONAL","FAIL"]},
                "findings":{"type":"array","maxItems":100,"items":{
                    "type":"object","additionalProperties":false,"required":["text","severity"],
                    "properties":{"text":text(4000),"path":text(1000),
                        "kind":{"type":"string","enum":FINDING_KINDS},
                        "severity":{"type":"string","enum":["high","medium","low"]}}}},
                "repro_tests":{"type":"array","maxItems":20,"items":text(20000)}
            }
        })
    }.to_string()
}

// A glob or a missing file may have no canonical path. Resolve the longest
// existing prefix, rejecting dangling links and unreadable ancestors. Let
// the OS process ".." after following symlinks, never normalize it first.
fn contained(root: &Path, item: &str) -> bool {
    let Ok(base) = root.canonicalize() else {
        return false;
    };
    for path in root.join(item).ancestors() {
        match path.canonicalize() {
            Ok(real) => return real.starts_with(base),
            Err(e)
                if e.kind() == NotFound
                    && path.file_name().is_some()
                    && path.symlink_metadata().is_err_and(|e| e.kind() == NotFound) => {}
            Err(_) => return false,
        }
    }
    false
}

// Strict percent decoding. None for a malformed escape or non-UTF-8 bytes.
fn decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' {
            out.push(b);
            continue;
        }
        let digits = [bytes.next()?, bytes.next()?];
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        out.push(u8::from_str_radix(std::str::from_utf8(&digits).ok()?, 16).ok()?);
    }
    String::from_utf8(out).ok()
}

// Every way a read-only tool may resolve a path argument: as written and
// percent-decoded. A file URI names a local path only with an empty host.
// None marks an unrecognised form, which never counts as allowed.
fn forms(raw: &str) -> Option<Vec<String>> {
    let uri = raw.strip_prefix("file://");
    let path = match uri {
        Some(rest) if rest.starts_with('/') => rest,
        Some(_) => return None,
        None => raw,
    };
    let decoded = decode(path);
    if uri.is_some() && decoded.is_none() {
        return None;
    }
    let mut forms = vec![path.to_owned()];
    forms.extend(decoded.filter(|d| d != path));
    forms
        .iter()
        .all(|p| {
            !(p.starts_with('~')
                || p.contains("://")
                || p.contains('\0')
                || p.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")))
        })
        .then_some(forms)
}

// Brace alternatives as a glob tool expands them (bash and brace-expansion
// rules), nested ones included. An unmatched brace stays literal while later
// groups still expand. Escapes, sequences such as {a..z}, long patterns and
// too many alternatives are unrecognised and fail closed.
fn alternatives(glob: &str, out: &mut Vec<String>) -> bool {
    if !glob.contains('{') {
        out.push(glob.to_owned());
        return out.len() <= 256;
    }
    !glob.contains('\\')
        && glob.len() <= 4096
        && glob.matches('{').count() <= 64
        && expand(glob, 0, out)
}

fn expand(glob: &str, from: usize, out: &mut Vec<String>) -> bool {
    let Some(open) = glob[from..].find('{').map(|i| from + i) else {
        out.push(glob.to_owned());
        return out.len() <= 256;
    };
    let (mut depth, mut start, mut parts) = (0, open + 1, Vec::new());
    for (i, c) in glob[open..].char_indices() {
        let i = open + i;
        match c {
            '{' => depth += 1,
            ',' if depth == 1 => {
                parts.push(&glob[start..i]);
                start = i + 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let last = &glob[start..i];
                    if parts.is_empty() && last.contains("..") {
                        return false;
                    }
                    parts.push(last);
                    let (head, tail) = (&glob[..open], &glob[i + 1..]);
                    return parts
                        .iter()
                        .all(|part| expand(&format!("{head}{part}{tail}"), open, out));
                }
            }
            _ => {}
        }
    }
    expand(glob, open + 1, out)
}

// Argument names that mark a path, matched as substrings so that matching
// errs towards "path" (judge._PATH_KEY_PARTS).
fn path_key(key: &str) -> bool {
    [
        "path", "dir", "file", "folder", "cwd", "root", "uri", "target",
    ]
    .iter()
    .any(|p| key.contains(p))
}

// File patterns a search tool expands like paths: Claude Glob `pattern` and
// Grep `glob`, agy find_by_name `Pattern` and grep_search `Includes`. A
// Grep `pattern` is a regular expression over contents and names no file.
fn glob_key(tool: &str, key: &str) -> bool {
    matches!(
        (tool, key),
        ("Glob" | "find_by_name", "pattern") | ("Grep", "glob") | ("grep_search", "includes")
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Arg {
    Other,
    Path,
    Glob,
}

// Blind judging: a judge argument counts only when every form a tool may
// resolve stays in the snapshot. A form that leaves it (`..`, a link, an
// absolute path, a decoded escape, a brace alternative) is a read outside
// the allowed scope. A form with no single local meaning (a URI host,
// another scheme, `~`, an escaped or sequence brace) is an unrecognised
// read. Both fail closed.
fn inside(root: &Path, tool: &str, obj: &Value, arg: Arg) -> bool {
    match obj {
        Value::String(s) if arg != Arg::Other && !s.is_empty() => {
            let Some(forms) = forms(s) else {
                return false;
            };
            let mut items = Vec::new();
            if arg == Arg::Glob {
                if !forms.iter().all(|f| alternatives(f, &mut items)) {
                    return false;
                }
            } else {
                items = forms;
            }
            items.iter().all(|item| contained(root, item))
        }
        // Fields of an object under a path argument stay path arguments.
        Value::Object(fields) => fields.iter().all(|(k, v)| {
            let key = k.to_ascii_lowercase();
            let arg = if glob_key(tool, &key) {
                Arg::Glob
            } else if path_key(&key) {
                Arg::Path
            } else {
                arg
            };
            inside(root, tool, v, arg)
        }),
        Value::Array(items) => items.iter().all(|v| inside(root, tool, v, arg)),
        _ => true,
    }
}

// DN-26 (judge.FILE_READ_TOOLS, FILE_GREP_TOOLS): calls that read the file
// their path argument names. A grep over a directory reads no single file.
const READS: [&str; 5] = ["Read", "view_file", "read_file", "Grep", "grep_search"];

// The id that ties a tool call to its result, as judge.files_read keys
// both: only a non-empty string (`if e.tool_use_id`, `if ev.id`,
// judge.py:1132, 1140). An empty id (Claude "", agy step_index "") is no
// id; a blank one and agy's step 0 ("0") still are.
fn call_id(id: Option<&String>) -> Option<&String> {
    id.filter(|id| !id.is_empty())
}

// DN-26 (judge.files_read): repository paths of the snapshot entries that
// the path arguments name. An ambiguous form proves no read.
fn named(root: &Path, obj: &Value, path: bool, out: &mut BTreeSet<String>) {
    match obj {
        Value::String(s) if path => {
            if let Some([item]) = forms(s).as_deref()
                && let (Ok(base), Ok(real)) = (root.canonicalize(), root.join(item).canonicalize())
                && let Ok(rel) = real.strip_prefix(base)
                && !rel.as_os_str().is_empty()
            {
                out.insert(glob_text(rel.as_os_str()).into_owned());
            }
        }
        Value::Object(fields) => {
            for (k, v) in fields {
                named(root, v, path_key(&k.to_ascii_lowercase()), out);
            }
        }
        Value::Array(items) => items.iter().for_each(|v| named(root, v, path, out)),
        _ => {}
    }
}

fn read_only(launch: &Launch, t: &ToolUse) -> bool {
    if launch.expected_tools.is_some() && t.name == "StructuredOutput" {
        return true;
    }
    let permitted = match &launch.expected_tools {
        Some(tools) => tools.contains(&t.name),
        None => matches!(
            t.name.as_str(),
            "view_file"
                | "view_file_outline"
                | "view_code_item"
                | "view_content_chunk"
                | "list_dir"
                | "list_directory"
                | "grep_search"
                | "find_by_name"
                | "codebase_search"
                | "read_file"
        ),
    };
    // An input that is not an object has no recognised arguments.
    permitted && t.input.is_object() && inside(&launch.cwd, &t.name, &t.input, Arg::Other)
}

// A Value parser keeps only the last occurrence of a repeated key. Check
// the original frame as well as a string-encoded report before trusting it.
fn unambiguous(line: &str, agy: bool) -> Result<(), WorkerFailure> {
    use crate::pyjson::{Json, loads};
    let frame = loads(line).map_err(|_| Transient)?;
    let mut body = &frame;
    if agy && let Some(nested @ Json::Object(_)) = frame.get("result") {
        for key in [
            "status",
            "finished_reason",
            "denied_actions",
            "structured_output",
        ] {
            if frame.get(key).is_some() && nested.get(key).is_some() {
                return Err(Transient);
            }
        }
        if nested.get("structured_output").is_some() {
            body = nested;
        }
    }
    if let Some(Json::Str(text)) = body.get("structured_output")
        && !matches!(loads(text), Ok(Json::Object(_)))
    {
        return Err(Transient);
    }
    Ok(())
}

fn string_has_registered_secret(text: &str, live: &crate::redact::Redactor, depth: usize) -> bool {
    if live.has_registered(&crate::clean::strip_controls(text)) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    let trimmed = text.trim();
    if trimmed.starts_with(['{', '[', '"'])
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
    {
        return value_has_registered_secret(&parsed, live, depth - 1);
    }
    false
}

fn value_has_registered_secret(
    value: &Value,
    live: &crate::redact::Redactor,
    depth: usize,
) -> bool {
    match value {
        Value::String(s) => string_has_registered_secret(s, live, depth),
        Value::Array(items) => items
            .iter()
            .any(|v| value_has_registered_secret(v, live, depth)),
        Value::Object(map) => map.iter().any(|(k, v)| {
            string_has_registered_secret(k, live, depth)
                || value_has_registered_secret(v, live, depth)
        }),
        _ => false,
    }
}

pub(super) fn contains_registered_secret(text: &str, live: &crate::redact::Redactor) -> bool {
    live.has_secrets() && string_has_registered_secret(text, live, 3)
}

/// The counts of a result, with the served model that answers for `model`.
fn usage(result: &ResultEvent, model: &str, past_limit: Option<WorkerFailure>) -> Usage {
    let u = result.usage.unwrap_or_default();
    let served = &result.served_models;
    let cost = result.cost_usd.filter(|usd| (0.0..1e9).contains(usd));
    Usage {
        served_model: served
            .iter()
            .find(|m| m.as_str() == model)
            .or_else(|| served.iter().find(|m| same_model(m, model)))
            .or_else(|| served.first())
            .cloned(),
        input: u.input_tokens,
        output: u.output_tokens,
        cache_read: u.cache_read_tokens,
        cache_write: u.cache_write_tokens,
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        usd_micros: cost.map(|usd| (usd * 1e6).round() as u64),
        past_limit: past_limit.map(Box::new),
    }
}

/// By a SIGKILL, which the turn's own deadline process passes on.
fn killed(status: ExitStatus) -> bool {
    status.signal() == Some(libc::SIGKILL) || status.code() == Some(128 + libc::SIGKILL)
}

/// By any signal, seen here or passed on.
pub(super) fn signalled(status: ExitStatus) -> bool {
    matches!(status.code(), None | Some(129..=159))
}

/// Whether one run of this CLI may take another turn after its result. A Claude worker's does
/// when a command that it left in the background ends: the same session starts again, with an
/// init and a result of its own.
fn goes_on(harness: &str, launch: &Launch) -> bool {
    harness == "claude" && launch.role == Some(Role::R1)
}

/// Whether the CLI calls its turn a success.
fn succeeded(result: &ResultEvent) -> bool {
    !result.is_error && matches!(result.subtype.as_deref(), None | Some("success"))
}

/// Whether the result carries a worker's report.
fn reports(result: &ResultEvent) -> bool {
    let report = result.structured.as_ref();
    report.is_some_and(|report| parse_worker_status(report).is_some())
}

#[derive(Default)]
pub(super) struct Stream {
    pub initialized: bool,
    /// The session of the accepted init.
    session: Option<String>,
    result: Option<ResultEvent>,
    /// A tool was called after the result: the run is at work again.
    resumed: bool,
    /// A later turn failed before it called a tool, and the answer before it stands.
    failed_later: bool,
    upgrade: bool,
    auth: bool,
    unavailable: bool,
    billing: bool,
    limit: Option<WorkerFailure>,
    /// The limit it goes on past, on bought credits.
    past_limit: Option<WorkerFailure>,
    blocked: bool,
    rate: bool,
    transient: bool,
    timed_out: bool,
    tools: u64,
    // The tool name and DN-26 read paths each call id first came with.
    tool_ids: BTreeMap<String, (String, BTreeSet<String>)>,
    tool_limit: u64,
    // DN-26: paths of R0 read calls until their results arrive.
    pending: BTreeMap<String, BTreeSet<String>>,
    // Whether each such call then came back with an error.
    resolved: BTreeMap<String, bool>,
    reads: BTreeSet<String>,
}

impl Stream {
    pub fn new(role: Role, timeout: Duration) -> Self {
        // attempt.tool_call_cap and judge.JUDGE_MAX_TOOL_CALLS (§7.2).
        Self {
            tool_limit: if role == Role::R0 {
                200
            } else {
                call_cap(timeout)
            },
            ..Self::default()
        }
    }

    fn refusal(&self) -> Option<WorkerFailure> {
        self.auth
            .then_some(LoginRequired)
            .or(self.unavailable.then_some(WorkerFailure::ModelUnavailable))
            .or(self.limit)
            .or(self.billing.then_some(WorkerFailure::BillingBlocked))
            .or(self.blocked.then_some(WorkerFailure::PolicyBlock))
    }

    /// What the CLI reported it used, if it came to its result.
    pub fn spent(&self, model: &str) -> Option<Usage> {
        let result = self.result.as_ref()?;
        result.usage?;
        Some(usage(result, model, self.past_limit)).filter(|u| u.ledger().is_some())
    }

    /// Whether the CLI gave its answer and does nothing for this turn any more. What ends the
    /// CLI after that says nothing about the work.
    pub fn delivered(&self) -> bool {
        let answer = |r: &ResultEvent| succeeded(r) && r.structured.is_some();
        !self.resumed && self.result.as_ref().is_some_and(answer)
    }

    /// Whether this exit tells of what came after a delivered answer: of the signal that
    /// ended the CLI, or of a later turn that failed.
    pub fn delivered_before(&self, exit: ExitStatus) -> bool {
        self.delivered() && (self.failed_later || signalled(exit))
    }

    /// A line of a CLI that is being stopped. Of its result only what the turn used counts.
    pub fn late(
        &mut self,
        adapter: &impl WorkerAdapter,
        line: &str,
        live: &crate::redact::Redactor,
    ) {
        if contains_registered_secret(line, live) {
            return;
        }
        for event in adapter.parse_stdout_line(line) {
            if let EventBody::Result(late) = event.body
                && late.usage.is_some()
            {
                let result = self.result.get_or_insert_with(|| ResultEvent {
                    is_error: true,
                    ..Default::default()
                });
                result.usage = late.usage;
                result.served_models = late.served_models;
            }
        }
    }

    pub fn failure(&self, error: WorkerFailure) -> Failure {
        // Printing past a cap is a runaway turn, whatever it had done. An account
        // refusal it had already reported still explains it.
        if error == WorkerFailure::OutputCap {
            return self.refusal().map_or(Failure::Task, Failure::Infra);
        }
        // The process supervisor interrupts both deadlines and runaway
        // turns with SIGINT. Neither a pre-init timeout nor a zero-tool
        // timeout counts as a task failure.
        if error == Timeout {
            if let Some(reason) = self.refusal() {
                return Failure::Infra(reason);
            }
            if self.tools != 0 {
                return Failure::Task;
            }
        }
        Failure::Infra(error)
    }

    pub fn finish_error(
        mut self,
        adapter: &impl WorkerAdapter,
        error: WorkerFailure,
        stderr: &str,
        headroom: impl FnOnce() -> Option<bool>,
    ) -> Failure {
        // A turn cut for its time or its output may still have been refused by its account.
        if matches!(error, Timeout | WorkerFailure::OutputCap) {
            if adapter.login_prompt(stderr) {
                self.auth = true;
            }
            for event in adapter.parse_stderr(stderr) {
                if let Err(e) = self.signal(event.body) {
                    return Failure::Infra(e);
                }
            }
            if let Some(reason) = self.refusal() {
                return Failure::Infra(reason);
            }
            if adapter.harness() == "agy" && self.rate {
                return Failure::Infra(match headroom() {
                    Some(true) => WorkerFailure::AgyQuotaLeft,
                    Some(false) => WorkerFailure::LimitReached,
                    None => Transient,
                });
            }
        }
        self.failure(error)
    }

    fn tool(&mut self, launch: &Launch, tool: &ToolUse) -> Result<(), WorkerFailure> {
        if !self.initialized || (launch.role == Some(Role::R0) && !read_only(launch, tool)) {
            return Err(Drift);
        }
        let reads = launch.role == Some(Role::R0) && READS.contains(&tool.name.as_str());
        let mut paths = BTreeSet::new();
        if reads {
            named(&launch.cwd, &tool.input, false, &mut paths);
        }
        // A CLI may report one call at several states (agy: when it starts
        // and when it ends), each time with the same name and arguments.
        // Check every report, count each call id once. An id that comes back
        // with another tool or other read paths names no single call: fail
        // the turn rather than pick one report's reads (judge.files_read
        // would take the reads of every report).
        let id = call_id(tool.id.as_ref());
        if let Some(id) = id {
            match self.tool_ids.get(id) {
                Some((name, seen)) if *name == tool.name && *seen == paths => return Ok(()),
                Some(_) => return Err(Drift),
                None => {
                    self.tool_ids
                        .insert(id.clone(), (tool.name.clone(), paths.clone()));
                }
            }
        }
        self.tools += 1;
        if self.tools > self.tool_limit {
            return Err(Timeout);
        }
        if reads && let Some(id) = id {
            self.pending.insert(id.clone(), paths);
        }
        Ok(())
    }

    // Only a call that came back without an error read its file. A read
    // call that comes back once with and once without an error has no
    // single outcome: fail the turn rather than pick one (judge.files_read
    // would take the last).
    fn done(&mut self, result: ToolResult) -> Result<(), WorkerFailure> {
        let Some(id) = call_id(result.tool_use_id.as_ref()) else {
            return Ok(());
        };
        if let Some(paths) = self.pending.remove(id) {
            if !result.is_error {
                self.reads.extend(paths);
            }
            self.resolved.insert(id.clone(), result.is_error);
        } else if self
            .resolved
            .get(id)
            .is_some_and(|seen| *seen != result.is_error)
        {
            return Err(Drift);
        }
        Ok(())
    }

    pub fn line(
        &mut self,
        adapter: &impl WorkerAdapter,
        launch: &Launch,
        line: &str,
        live: &crate::redact::Redactor,
    ) -> Result<(), WorkerFailure> {
        if contains_registered_secret(line, live) {
            return Err(WorkerFailure::SensitiveOutput);
        }
        for event in adapter.parse_stdout_line(line) {
            let over = self.result.is_some();
            let again = over && self.initialized && goes_on(adapter.harness(), launch);
            match event.body {
                EventBody::Init(init) => {
                    let expected = if again {
                        init.session_id == self.session
                    } else {
                        !self.initialized && !over
                    };
                    if !expected {
                        return Err(Drift);
                    }
                    // A server that did not come up is the run's own trouble.
                    let problems = adapter.check_init(&init, launch);
                    if problems.iter().any(|p| p.code != MCP_NOT_CONNECTED) {
                        return Err(WorkerFailure::WrongVersion);
                    }
                    if !problems.is_empty() {
                        return Err(Drift);
                    }
                    self.initialized = true;
                    self.session = init.session_id;
                }
                EventBody::ToolUse(_) if over && !again => return Err(Drift),
                EventBody::ToolUse(tool) => {
                    self.resumed = over;
                    self.tool(launch, &tool)?;
                }
                EventBody::ToolResult(done) => self.done(done)?,
                EventBody::Result(mut result) => {
                    if live.has_secrets()
                        && result
                            .structured
                            .as_ref()
                            .is_some_and(|v| value_has_registered_secret(v, live, 2))
                    {
                        return Err(WorkerFailure::SensitiveOutput);
                    }
                    if result.structured.is_some() {
                        unambiguous(line, adapter.harness() == "agy")?;
                    }
                    // The last report counts: it is about the files as the run leaves them.
                    // A later turn that only says a few words takes nothing back, nor does
                    // one that failed before it could change a file.
                    let delivered = self.delivered();
                    self.failed_later = false;
                    if let Some(earlier) = self.result.take()
                        && again
                    {
                        if delivered && !succeeded(&result) {
                            self.failed_later = true;
                            if result.usage.is_none() {
                                (result.usage, result.served_models) =
                                    (earlier.usage, earlier.served_models);
                            }
                            result = ResultEvent {
                                usage: result.usage,
                                served_models: result.served_models,
                                ..earlier
                            };
                        } else if !reports(&result) {
                            result.structured = earlier.structured;
                        }
                    }
                    self.result = Some(result);
                    self.resumed = false;
                    if over && !again {
                        return Err(Drift);
                    }
                }
                event => self.signal(event)?,
            }
        }
        Ok(())
    }

    /// Every exhausted window must reset before a retry, so keep the latest valid reset
    /// seen. A window without one adds none. The whole account's limit covers one model's.
    fn exhausted(&mut self, window: Option<ModelWindow>, reset: Option<i64>) {
        use WorkerFailure::{LimitReached, LimitUntil, ModelLimit};
        self.limit = Some(match (self.limit, window) {
            (Some(account @ LimitUntil(_)), Some(_)) => account,
            (Some(ModelLimit(seen, until)), Some(window)) if seen == window => {
                ModelLimit(window, until.max(reset))
            }
            (_, Some(window)) => ModelLimit(window, reset),
            (Some(LimitUntil(seen)), None) => LimitUntil(reset.map_or(seen, |t| seen.max(t))),
            (_, None) => reset.map_or(LimitReached, LimitUntil),
        });
    }

    fn signal(&mut self, event: EventBody) -> Result<(), WorkerFailure> {
        match event {
            EventBody::RateLimit(rate) => {
                let now = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64();
                self.past_limit = self.past_limit.or_else(|| live::past_plan(&rate, now));
                if rate.status == RateStatus::Rejected
                    || (rate.utilization.is_some_and(|u| u >= 1.)
                        && rate.using_overage != Some(true))
                {
                    let reset = live::reset(rate.resets_at, now);
                    self.exhausted(rate.window.as_deref().and_then(ModelWindow::new), reset);
                }
            }
            EventBody::Error(error) => match error.kind {
                ErrorKind::Harness => return Err(WorkerFailure::WrongVersion),
                ErrorKind::Auth => self.auth = true,
                ErrorKind::ModelNotFound => self.unavailable = true,
                ErrorKind::Billing => self.billing = true,
                ErrorKind::UpgradeRequired => self.upgrade = true,
                ErrorKind::ContentBlocked => self.blocked = true,
                ErrorKind::Quota | ErrorKind::CreditsRequired => {
                    self.limit.get_or_insert(WorkerFailure::LimitReached);
                }
                ErrorKind::Timeout => self.timed_out = true,
                _ => {
                    self.rate |=
                        error.kind == ErrorKind::RateLimit || error.http_status == Some(429);
                    self.transient |= matches!(
                        error.kind,
                        ErrorKind::Server | ErrorKind::Network | ErrorKind::Overloaded
                    ) || error.http_status == Some(529);
                }
            },
            _ => {}
        }
        Ok(())
    }

    pub fn finish(
        mut self,
        adapter: &impl WorkerAdapter,
        launch: &Launch,
        model: &str,
        status: ExitStatus,
        stderr: &str,
        headroom: impl FnOnce() -> Option<bool>,
    ) -> Result<Response, Failure> {
        if adapter.login_prompt(stderr) {
            self.auth = true;
        }
        for event in adapter.parse_stderr(stderr) {
            self.signal(event.body).map_err(Failure::Infra)?;
        }
        self.classify(adapter.harness() == "agy", launch, model, status, headroom)
    }

    fn classify(
        mut self,
        agy: bool,
        launch: &Launch,
        model: &str,
        status: ExitStatus,
        headroom: impl FnOnce() -> Option<bool>,
    ) -> Result<Response, Failure> {
        let success = status.success();
        let missing = self.result.is_none();
        let subtype = self.result.as_ref().and_then(|r| r.subtype.as_deref());
        let runaway = matches!(subtype, Some("error_max_turns" | "error_max_budget_usd"));
        let ok = self.result.as_ref().is_some_and(succeeded);
        self.timed_out |= subtype == Some("print_timeout");
        if self.upgrade && !ok {
            return Err(Failure::Infra(WorkerFailure::UpgradeRequired));
        }
        if success && !self.initialized {
            return Err(Failure::Infra(Drift));
        }
        // Only a clean exit can make notices informational. On failure,
        // classify account evidence before tool denials or a runaway.
        if success && let Some(result) = self.result.take() {
            if !result.denials.is_empty() && (agy || launch.role == Some(Role::R0)) {
                return Err(Failure::Task);
            }
            if ok {
                // No free-form fallback. A report must be the final structured
                // answer, not an intermediate tool message or model prose.
                let usage = usage(&result, model, self.past_limit);
                let report = result.structured.ok_or(Failure::Task)?;
                if launch.role == Some(Role::R1) && parse_worker_status(&report).is_none() {
                    return Err(Failure::Task);
                }
                let message = match report {
                    Value::String(s) => s,
                    obj => obj.to_string(),
                };
                if usage.ledger().is_none() {
                    return Err(Failure::Infra(Drift));
                }
                return Ok(Response {
                    message,
                    usage,
                    files_read: std::mem::take(&mut self.reads),
                });
            }
        }
        Err(Failure::Infra(if let Some(reason) = self.refusal() {
            reason
        } else if agy && self.rate {
            match headroom() {
                Some(true) => WorkerFailure::AgyQuotaLeft,
                Some(false) => WorkerFailure::LimitReached,
                None => Transient,
            }
        } else if self.timed_out {
            return Err(self.failure(Timeout));
        } else if runaway {
            return Err(Failure::Task);
        } else if !self.initialized && status.code() == Some(NOT_STARTED.into()) {
            WorkerFailure::NotStarted
        } else if !self.rate && !self.transient && killed(status) {
            WorkerFailure::Killed
        } else if self.rate || self.transient || signalled(status) {
            Transient
        } else if !self.initialized || (success && missing) {
            Drift
        } else {
            Transient
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use WorkerFailure::{
        AgyQuotaLeft, LimitReached, LimitUntil, ModelLimit, OutputCap, PolicyBlock,
    };
    use orch_harness::{ApiRetry, ErrorEvent, ErrorSource, RateLimit};
    use std::fs;
    use std::os::unix::fs::symlink;

    fn launch(role: Role) -> Launch {
        let mut launch = Launch::new(Vec::new(), Default::default(), ".");
        launch.role = Some(role);
        launch
    }

    fn stream() -> Stream {
        let mut events = Stream::new(Role::R1, Duration::from_secs(600));
        events.initialized = true;
        events
    }

    fn error(kind: ErrorKind, http_status: Option<u16>) -> EventBody {
        EventBody::Error(ErrorEvent {
            kind,
            source: ErrorSource::Stderr,
            http_status,
            message: String::new(),
        })
    }

    fn classify(s: Stream, exit: i32) -> Result<Response, Failure> {
        s.classify(
            true,
            &launch(Role::R1),
            "model",
            ExitStatus::from_raw(exit << 8),
            || panic!("unexpected quota probe"),
        )
    }

    #[test]
    fn pre_init_vendor_outage_and_external_signals_do_not_disable_the_harness() {
        for body in [
            error(ErrorKind::Network, None),
            error(ErrorKind::Server, None),
            error(ErrorKind::Overloaded, None),
            error(ErrorKind::Unknown, Some(529)),
        ] {
            let mut s = Stream::default();
            s.signal(body).unwrap();
            assert!(matches!(classify(s, 1), Err(Failure::Infra(Transient))));
        }
        // The vendor asks for another version of the CLI: no other run of this one helps.
        let mut s = Stream::default();
        s.signal(error(ErrorKind::UpgradeRequired, None)).unwrap();
        assert!(matches!(
            classify(s, 1),
            Err(Failure::Infra(WorkerFailure::UpgradeRequired))
        ));
        assert!(matches!(
            classify(Stream::default(), 143),
            Err(Failure::Infra(Transient))
        ));
        assert!(matches!(
            classify(Stream::default(), 137),
            Err(Failure::Infra(WorkerFailure::Killed))
        ));
        // The turn's own deadline process could not start the CLI. A CLI that ran does not
        // end with that status, and once it began it is no such end.
        assert!(matches!(
            classify(Stream::default(), 125),
            Err(Failure::Infra(WorkerFailure::NotStarted))
        ));
        assert!(matches!(
            classify(stream(), 125),
            Err(Failure::Infra(Transient))
        ));
        // What the vendor said before explains the end better.
        let mut s = Stream::default();
        s.signal(error(ErrorKind::Overloaded, None)).unwrap();
        assert!(matches!(classify(s, 137), Err(Failure::Infra(Transient))));
        assert!(matches!(
            classify(Stream::default(), 1),
            Err(Failure::Infra(Drift))
        ));
    }

    #[test]
    fn a_result_tells_what_the_turn_used_however_it_is_classified() {
        let mut s = stream();
        assert!(s.spent("model").is_none());
        s.result = Some(ResultEvent {
            is_error: true,
            ..ResultEvent::default()
        });
        assert!(s.spent("model").is_none());
        let result = s.result.as_mut().unwrap();
        result.served_models = vec!["helper".into(), "model".into()];
        result.usage = Some(orch_harness::Usage {
            input_tokens: 7,
            output_tokens: 4,
            cache_read_tokens: 5,
            ..Default::default()
        });
        let used = s.spent("model").unwrap();
        assert_eq!((used.input, used.output, used.cache_read), (7, 4, 5));
        assert_eq!(used.served_model.as_deref(), Some("model"));
        assert_eq!(used.past_limit, None);
        // Bought credits, which the turn goes on with past its plan (§12).
        s.signal(EventBody::RateLimit(RateLimit {
            status: RateStatus::Allowed,
            utilization: None,
            using_overage: Some(true),
            resets_at: Some(42.),
            window: Some("seven_day".into()),
            overage_enabled: None,
        }))
        .unwrap();
        let used = s.spent("model").unwrap();
        assert_eq!(used.past_limit, Some(Box::new(LimitUntil(42))));
        // Counts the ledger cannot hold are not known.
        let result = s.result.as_mut().unwrap();
        result.usage.as_mut().unwrap().input_tokens = u64::MAX;
        assert!(s.spent("model").is_none());
    }

    #[test]
    fn account_and_policy_evidence_outrank_denials_on_a_failed_exit() {
        for (events, expected) in [
            (vec![ErrorKind::ContentBlocked], PolicyBlock),
            (vec![ErrorKind::Billing], WorkerFailure::BillingBlocked),
            (
                vec![ErrorKind::ModelNotFound],
                WorkerFailure::ModelUnavailable,
            ),
            (vec![ErrorKind::Billing, ErrorKind::Quota], LimitReached),
            (
                vec![ErrorKind::ContentBlocked, ErrorKind::Quota],
                LimitReached,
            ),
            (vec![ErrorKind::Auth, ErrorKind::Quota], LoginRequired),
            (vec![ErrorKind::CreditsRequired], LimitReached),
            (
                vec![ErrorKind::UpgradeRequired],
                WorkerFailure::UpgradeRequired,
            ),
        ] {
            let mut s = stream();
            s.result = Some(ResultEvent {
                denials: vec![json!({})],
                is_error: true,
                subtype: Some("error_max_turns".into()),
                ..ResultEvent::default()
            });
            for kind in events {
                s.signal(error(kind, Some(429))).unwrap();
            }
            assert!(matches!(classify(s, 3), Err(Failure::Infra(reason)) if reason == expected));
        }
    }

    #[test]
    fn a_clean_structured_success_wins_over_notices() {
        let mut s = stream();
        for kind in [
            ErrorKind::Auth,
            ErrorKind::UpgradeRequired,
            ErrorKind::RateLimit,
        ] {
            s.signal(error(kind, None)).unwrap();
        }
        s.result = Some(ResultEvent {
            structured: Some(json!({
                "status":"done", "claims":{"done":"","remaining":"","caution":"","ruled_out":[]}
            })),
            ..ResultEvent::default()
        });
        assert!(classify(s, 0).is_ok());
    }

    #[test]
    fn only_an_ending_429_needs_the_agy_probe() {
        let mut s = stream();
        s.signal(EventBody::ApiRetry(ApiRetry {
            http_status: Some(429),
            error_kind: ErrorKind::RateLimit,
            ..Default::default()
        }))
        .unwrap();
        assert!(matches!(classify(s, 3), Err(Failure::Infra(Transient))));
        for (remaining, expected) in [
            (Some(false), LimitReached),
            (Some(true), AgyQuotaLeft),
            (None, Transient),
        ] {
            for body in [
                error(ErrorKind::RateLimit, None),
                error(ErrorKind::Unknown, Some(429)),
            ] {
                let mut s = stream();
                s.signal(body).unwrap();
                let outcome = s.classify(
                    true,
                    &launch(Role::R1),
                    "model",
                    ExitStatus::from_raw(3 << 8),
                    || remaining,
                );
                assert!(matches!(outcome, Err(Failure::Infra(reason)) if reason == expected));
            }
        }
    }

    #[test]
    fn rejected_or_uncovered_full_windows_exhaust_quota() {
        for (status, utilization, overage, expected) in [
            (RateStatus::Warning, 0.99, false, Transient),
            (RateStatus::Allowed, 1., true, Transient),
            (RateStatus::Warning, 1., false, LimitUntil(42)),
            (RateStatus::Rejected, 0.2, true, LimitUntil(42)),
        ] {
            let mut s = stream();
            s.signal(EventBody::RateLimit(RateLimit {
                status,
                utilization: Some(utilization),
                using_overage: Some(overage),
                resets_at: Some(41.5),
                window: None,
                overage_enabled: None,
            }))
            .unwrap();
            assert!(matches!(classify(s, 1), Err(Failure::Infra(reason)) if reason == expected));
        }
    }

    fn read(input: Value) -> ToolUse {
        ToolUse {
            id: None,
            name: "read_file".into(),
            input,
        }
    }

    #[test]
    fn tool_caps_count_started_minutes_for_workers_and_stay_fixed_for_verifiers() {
        for (role, timeout, calls) in [
            (Role::R1, Duration::from_secs(60), 500),
            (Role::R1, Duration::from_secs(3600), 720),
            (
                Role::R1,
                Duration::from_secs(3600) + Duration::from_nanos(1),
                732,
            ),
            (Role::R0, Duration::from_secs(3600), 200),
        ] {
            let mut s = Stream::new(role, timeout);
            s.initialized = true;
            let launch = launch(role);
            let tool = read(json!({}));
            for _ in 0..calls {
                assert_eq!(s.tool(&launch, &tool), Ok(()));
            }
            let reason = s.tool(&launch, &tool).unwrap_err();
            assert!(matches!(s.failure(reason), Failure::Task));
        }
    }

    #[test]
    fn printing_past_a_cap_is_a_task_failure_unless_the_account_was_refused() {
        let mut s = Stream::new(Role::R1, Duration::from_secs(600));
        assert!(matches!(s.failure(WorkerFailure::OutputCap), Failure::Task));
        s.auth = true;
        assert!(matches!(
            s.failure(WorkerFailure::OutputCap),
            Failure::Infra(LoginRequired)
        ));
    }

    #[test]
    fn a_call_reported_at_each_state_counts_once_and_is_checked_each_time() {
        let mut s = Stream::new(Role::R0, Duration::from_secs(600));
        s.initialized = true;
        let launch = launch(Role::R0);
        let call = ToolUse {
            id: Some("2".into()),
            ..read(json!({}))
        };
        for _ in 0..=200 {
            assert_eq!(s.tool(&launch, &call), Ok(()));
        }
        assert_eq!(s.tools, 1);
        let moved = ToolUse {
            input: json!({"path":"../outside"}),
            ..call.clone()
        };
        assert_eq!(s.tool(&launch, &moved), Err(Drift));
    }

    #[test]
    fn cli_and_manager_deadlines_share_the_tool_activity_rule() {
        for active in [false, true] {
            let mut s = stream();
            if active {
                s.tool(&launch(Role::R1), &read(json!({}))).unwrap();
            }
            let manager = s.failure(Timeout);
            s.signal(error(ErrorKind::Timeout, None)).unwrap();
            let cli = classify(s, 3);
            if active {
                assert!(matches!(
                    (manager, cli),
                    (Failure::Task, Err(Failure::Task))
                ));
            } else {
                assert!(matches!(
                    (manager, cli),
                    (Failure::Infra(Timeout), Err(Failure::Infra(Timeout)))
                ));
            }
        }
    }

    #[test]
    fn judge_reads_resolve_links_before_traversal_and_glob_checks() {
        let dir = tempfile::tempdir().unwrap();
        let mut launch = launch(Role::R0);
        launch.cwd = dir.path().join("snapshot");
        fs::create_dir(&launch.cwd).unwrap();
        fs::create_dir(dir.path().join("outside")).unwrap();
        symlink("../outside", launch.cwd.join("escape")).unwrap();
        symlink("../missing", launch.cwd.join("dangling")).unwrap();
        symlink(".", launch.cwd.join("local")).unwrap();
        for item in [
            "escape",
            "escape/item",
            "escape/../other",
            "dangling/a",
            "../outside",
        ] {
            assert!(!read_only(
                &launch,
                &read(json!({"TargetDirectories":[item]}))
            ));
        }
        assert!(read_only(&launch, &read(json!({"path":"local/missing"}))));
        launch.expected_tools = Some(["Glob".into()].into());
        let glob = |pattern: &str| ToolUse {
            name: "Glob".into(),
            ..read(json!({"pattern":pattern}))
        };
        assert!(read_only(&launch, &glob("local/**/*.rs")));
        assert!(!read_only(&launch, &glob("escape/**/*.rs")));
    }

    #[test]
    fn judge_paths_fail_closed_on_hosts_escapes_braces_search_patterns_and_bare_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let mut launch = launch(Role::R0);
        launch.cwd = dir.path().join("snapshot");
        fs::create_dir(&launch.cwd).unwrap();
        fs::create_dir(dir.path().join("outside")).unwrap();
        fs::write(launch.cwd.join("notes.txt"), "x").unwrap();
        let root = launch.cwd.to_str().unwrap().to_owned();
        let outside = dir.path().join("outside").to_str().unwrap().to_owned();
        let call = |name: &str, input: Value| ToolUse {
            id: None,
            name: name.into(),
            input,
        };
        launch.expected_tools = None;
        for path in [
            format!("file://localhost{outside}/x"),
            format!("file://host{outside}"),
            format!("file:{outside}"),
            "%2e%2e/outside/x".to_owned(),
            format!("file://{root}/%2e%2e/outside"),
            format!("file://{root}/bad%zz"),
        ] {
            assert!(!read_only(&launch, &read(json!({"Path": path}))), "{path}");
        }
        for (name, input) in [
            (
                "find_by_name",
                json!({"SearchDirectory": root, "Pattern": "../outside/*"}),
            ),
            (
                "find_by_name",
                json!({"SearchDirectory": root, "Pattern": format!("{outside}/*")}),
            ),
            (
                "grep_search",
                json!({"SearchPath": root, "Query": "x", "Includes": [outside]}),
            ),
            ("read_file", json!(format!("{outside}/x"))),
            ("read_file", json!([format!("{outside}/x")])),
            ("read_file", Value::Null),
            (
                "read_file",
                json!({"Path": {"name": format!("{outside}/x")}}),
            ),
        ] {
            assert!(!read_only(&launch, &call(name, input.clone())), "{input}");
        }
        for path in [
            format!("file://{root}/notes.txt"),
            "a%20b.txt".to_owned(),
            "100%.txt".to_owned(),
        ] {
            assert!(read_only(&launch, &read(json!({"Path": path}))), "{path}");
        }
        assert!(read_only(
            &launch,
            &call(
                "find_by_name",
                json!({"SearchDirectory": root, "Pattern": "*.{rs,md}"})
            )
        ));
        launch.expected_tools = Some(["Glob".into(), "Grep".into()].into());
        // Outside the scope after expansion, then unrecognised forms: an
        // escape, a sequence and too many alternatives.
        for pattern in [
            "{../outside,local}/*",
            "src/{a,{b,../../outside}}/*",
            &format!("{{src,{outside}}}/*.rs"),
            "{q/.{.,y}/.{.,y}/outside/*",
            "\\{a,b}/*",
            ".{-..0}/outside/*",
            &"{a,b}".repeat(9),
        ] {
            assert!(
                !read_only(&launch, &call("Glob", json!({"pattern": pattern}))),
                "{pattern}"
            );
            let grep = json!({"pattern": "x", "path": ".", "glob": pattern});
            assert!(!read_only(&launch, &call("Grep", grep)), "{pattern}");
        }
        for pattern in ["**/*.{rs,toml}", "local/{a,b}/*.rs", "src/{a"] {
            assert!(
                read_only(&launch, &call("Glob", json!({"pattern": pattern}))),
                "{pattern}"
            );
        }
        // A Grep pattern is a regular expression over contents, not a path.
        let grep = json!({"pattern": "https://|^/etc|\\.\\./", "path": "."});
        assert!(read_only(&launch, &call("Grep", grep)));
    }

    #[test]
    fn judge_reads_reach_the_response_only_for_named_files_that_came_back_clean() {
        let dir = tempfile::tempdir().unwrap();
        let mut launch = launch(Role::R0);
        launch.cwd = dir.path().join("snapshot");
        fs::create_dir_all(launch.cwd.join("docs")).unwrap();
        for name in ["a", "b", "c", "d", "e", "f", "g"] {
            fs::write(launch.cwd.join(format!("docs/{name}.txt")), name).unwrap();
        }
        launch.expected_tools = Some(
            ["Read", "read_file", "find_by_name", "grep_search"]
                .map(String::from)
                .into(),
        );
        let mut s = Stream::new(Role::R0, Duration::from_secs(600));
        s.initialized = true;
        let abs = |name: &str| launch.cwd.join(name).to_str().unwrap().to_owned();
        for (id, name, input, error) in [
            (
                Some("1"),
                "Read",
                json!({"file_path": abs("docs/a.txt")}),
                Some(false),
            ),
            (
                Some("2"),
                "read_file",
                json!({"Path": format!("file://{}", abs("docs/b.txt"))}),
                Some(false),
            ),
            (
                Some("3"),
                "Read",
                json!({"file_path": "docs/c.txt"}),
                Some(true),
            ),
            (Some("4"), "Read", json!({"file_path": "docs/d.txt"}), None),
            (
                Some("5"),
                "find_by_name",
                json!({"Pattern": "docs/e.txt"}),
                Some(false),
            ),
            (
                None,
                "Read",
                json!({"file_path": "docs/f.txt"}),
                Some(false),
            ),
            (
                Some("7"),
                "grep_search",
                json!({"SearchPath": "docs/g.txt", "Query": "g"}),
                Some(false),
            ),
        ] {
            let tool = ToolUse {
                id: id.map(Into::into),
                name: name.into(),
                input,
            };
            s.tool(&launch, &tool).unwrap();
            if let Some(is_error) = error {
                s.done(ToolResult {
                    tool_use_id: id.map(Into::into),
                    is_error,
                })
                .unwrap();
            }
        }
        s.result = Some(ResultEvent {
            structured: Some(json!({"verdict":"PASS","findings":[],"repro_tests":[]})),
            ..ResultEvent::default()
        });
        let response = s
            .classify(false, &launch, "model", ExitStatus::from_raw(0), || None)
            .ok()
            .unwrap();
        assert_eq!(
            response.files_read,
            ["docs/a.txt", "docs/b.txt", "docs/g.txt"]
                .map(String::from)
                .into()
        );
    }

    // Feed calls and results to a judge turn as the turn loop does: an error
    // ends the turn through `failure`, otherwise a clean PASS ends it.
    fn judged(launch: &Launch, events: &[EventBody]) -> Result<(u64, BTreeSet<String>), Failure> {
        let mut s = Stream::new(Role::R0, Duration::from_secs(600));
        s.initialized = true;
        for event in events {
            match event {
                EventBody::ToolUse(call) => s.tool(launch, call).map_err(|e| s.failure(e))?,
                EventBody::ToolResult(done) => s.done(done.clone()).map_err(|e| s.failure(e))?,
                _ => unreachable!(),
            }
        }
        let tools = s.tools;
        s.result = Some(ResultEvent {
            structured: Some(json!({"verdict":"PASS","findings":[],"repro_tests":[]})),
            ..ResultEvent::default()
        });
        let response = s.classify(false, launch, "model", ExitStatus::from_raw(0), || None)?;
        Ok((tools, response.files_read))
    }

    #[test]
    fn a_call_id_that_names_another_tool_or_file_fails_the_turn_and_a_repeat_counts_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut launch = launch(Role::R0);
        launch.cwd = dir.path().join("snapshot");
        fs::create_dir_all(launch.cwd.join("docs")).unwrap();
        for name in ["a", "b"] {
            fs::write(launch.cwd.join(format!("docs/{name}.txt")), name).unwrap();
        }
        launch.expected_tools = Some(["Read", "Grep", "read_file"].map(String::from).into());
        let abs = |name: &str| launch.cwd.join(name).to_str().unwrap().to_owned();
        let call = |name: &str, input: Value| {
            EventBody::ToolUse(ToolUse {
                id: Some("2".into()),
                name: name.into(),
                input,
            })
        };
        let ok = EventBody::ToolResult(ToolResult {
            tool_use_id: Some("2".into()),
            is_error: false,
        });
        let a = call("Read", json!({"file_path": abs("docs/a.txt")}));
        let b = call("Read", json!({"file_path": abs("docs/b.txt")}));
        let grep = call("Grep", json!({"pattern": "a", "path": "docs/a.txt"}));
        // Both files are in the snapshot. Another file, another tool on the
        // same file, or another file after the result: no one call is named.
        for events in [
            [a.clone(), b.clone(), ok.clone()],
            [a.clone(), grep, ok.clone()],
            [a.clone(), ok.clone(), b],
        ] {
            let outcome = judged(&launch, &events);
            assert!(
                matches!(outcome, Err(Failure::Infra(Drift))),
                "{:?}",
                outcome.ok()
            );
        }
        // agy reports a call when it starts and when it ends, with the same
        // name and arguments (recorded agy-r0-plan-json-schema). An identical
        // Claude repeat, even after the result, is the same call.
        let agy = call("read_file", json!({"Path": abs("docs/a.txt")}));
        for events in [
            vec![agy.clone(), agy, ok.clone()],
            vec![a.clone(), ok.clone()],
            vec![a.clone(), a.clone(), ok, a],
        ] {
            let (tools, read) = judged(&launch, &events).ok().unwrap();
            assert_eq!((tools, read), (1, ["docs/a.txt".to_owned()].into()));
        }
    }

    #[test]
    fn a_read_call_whose_results_disagree_fails_the_turn_and_a_repeated_result_counts_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut launch = launch(Role::R0);
        launch.cwd = dir.path().join("snapshot");
        fs::create_dir_all(launch.cwd.join("docs")).unwrap();
        fs::write(launch.cwd.join("docs/a.txt"), "a").unwrap();
        launch.expected_tools = Some(["Read".to_owned()].into());
        let a = EventBody::ToolUse(ToolUse {
            id: Some("2".into()),
            name: "Read".into(),
            input: json!({"file_path": launch.cwd.join("docs/a.txt").to_str().unwrap()}),
        });
        let done = |is_error| {
            EventBody::ToolResult(ToolResult {
                tool_use_id: Some("2".into()),
                is_error,
            })
        };
        let (ok, err) = (done(false), done(true));
        // judge.files_read takes the last result of an id. Here a call that
        // came back both ways fails the turn; a repeated result is one result.
        let outcomes = [
            vec![a.clone(), ok.clone(), err.clone()],
            vec![a.clone(), err.clone(), a.clone(), ok.clone()],
            vec![a.clone(), ok.clone(), ok],
            vec![a, err.clone(), err],
        ]
        .map(|events| match judged(&launch, &events) {
            Ok(read) => Ok(read),
            Err(Failure::Infra(e)) => Err(Some(e)),
            Err(_) => Err(None),
        });
        let read = |paths: &[&str]| Ok((1, paths.iter().map(|p| p.to_string()).collect()));
        assert_eq!(
            outcomes,
            [
                Err(Some(Drift)),
                Err(Some(Drift)),
                read(&["docs/a.txt"]),
                read(&[])
            ]
        );
    }

    #[test]
    fn an_empty_call_id_counts_like_a_missing_one_and_step_zero_is_an_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut launch = launch(Role::R0);
        launch.cwd = dir.path().join("snapshot");
        fs::create_dir_all(launch.cwd.join("docs")).unwrap();
        for name in ["a", "b"] {
            fs::write(launch.cwd.join(format!("docs/{name}.txt")), name).unwrap();
        }
        launch.expected_tools = Some(["Read", "read_file"].map(String::from).into());
        let abs = |name: &str| launch.cwd.join(name).to_str().unwrap().to_owned();
        // Claude's Read and agy's read_file as recorded, under one call id.
        let call = |id: Option<&str>, name: &str, file: &str| {
            let key = if name == "Read" { "file_path" } else { "Path" };
            EventBody::ToolUse(ToolUse {
                id: id.map(Into::into),
                name: name.into(),
                input: json!({key: abs(file)}),
            })
        };
        let done = |id: Option<&str>, is_error| {
            EventBody::ToolResult(ToolResult {
                tool_use_id: id.map(Into::into),
                is_error,
            })
        };
        let turns = |id: Option<&str>| {
            [
                // Claude: tool_use.id and the result's tool_use_id.
                vec![call(id, "Read", "docs/a.txt"), done(id, false)],
                // agy: step_index, reported when the step starts and at DONE.
                vec![
                    call(id, "read_file", "docs/a.txt"),
                    call(id, "read_file", "docs/a.txt"),
                    done(id, false),
                ],
                // Two calls on two files, and two outcomes, under one id.
                vec![
                    call(id, "Read", "docs/a.txt"),
                    done(id, false),
                    call(id, "Read", "docs/b.txt"),
                    done(id, true),
                ],
            ]
            .map(|events| match judged(&launch, &events) {
                Ok(read) => Ok(read),
                Err(Failure::Infra(e)) => Err(Some(e)),
                Err(Failure::Task | Failure::Spent(..)) => Err(None),
            })
        };
        // judge.files_read keys a call and a result only by a truthy id
        // (judge.py:1132, 1140): an empty one names no call, so nothing is
        // read, each report counts and no two calls collide.
        let empty = turns(Some(""));
        assert_eq!(empty, turns(None));
        let unread = |tools| Ok((tools, BTreeSet::new()));
        assert_eq!(empty, [unread(1), unread(2), unread(2)]);
        // agy's first step (step_index 0) and any other non-empty string,
        // blank or not, is an id: its clean result reads the file once.
        for id in ["0", " "] {
            for events in [
                vec![call(Some(id), "Read", "docs/a.txt"), done(Some(id), false)],
                vec![
                    call(Some(id), "read_file", "docs/a.txt"),
                    call(Some(id), "read_file", "docs/a.txt"),
                    done(Some(id), false),
                ],
            ] {
                let read = judged(&launch, &events).ok();
                assert_eq!(read, Some((1, ["docs/a.txt".to_owned()].into())), "{id:?}");
            }
        }
        // A result under an empty id resolves no call that has one.
        let events = [call(Some("0"), "Read", "docs/a.txt"), done(Some(""), false)];
        assert_eq!(judged(&launch, &events).ok(), Some((1, BTreeSet::new())));
    }

    #[test]
    fn an_empty_result_id_resolves_no_call_even_one_pending_under_it() {
        // Each side drops an empty id on its own, as judge.files_read's two
        // filters do (judge.py:1132, 1140), so a call that got past the
        // first still reads nothing.
        let mut s = Stream::new(Role::R0, Duration::from_secs(600));
        s.initialized = true;
        s.pending
            .insert(String::new(), ["docs/a.txt".to_owned()].into());
        let empty = ToolResult {
            tool_use_id: Some(String::new()),
            is_error: false,
        };
        assert_eq!(s.done(empty), Ok(()));
        assert!(s.reads.is_empty() && s.resolved.is_empty());
    }

    #[test]
    fn exhausted_windows_keep_the_latest_plausible_reset() {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let month = now + 31. * 24. * 3600.;
        for (resets, expected) in [
            (vec![Some(100.), Some(50.)], LimitUntil(100)),
            (vec![Some(100.), None], LimitUntil(100)),
            (vec![None, Some(70.)], LimitUntil(70)),
            (vec![Some(1e12)], LimitReached),
            (vec![Some(100.), Some(1e12)], LimitUntil(100)),
            (vec![Some(month)], LimitUntil(month.ceil() as i64)),
        ] {
            let mut s = stream();
            for resets_at in resets.iter().copied() {
                s.signal(EventBody::RateLimit(RateLimit {
                    status: RateStatus::Rejected,
                    utilization: None,
                    using_overage: None,
                    resets_at,
                    window: None,
                    overage_enabled: None,
                }))
                .unwrap();
            }
            assert!(
                matches!(classify(s, 1), Err(Failure::Infra(reason)) if reason == expected),
                "{resets:?}"
            );
        }
    }

    #[test]
    fn a_full_window_of_one_model_is_told_from_the_account() {
        let window = |name| ModelWindow::new(name).unwrap();
        for (seen, expected) in [
            (
                vec![(Some("seven_day_opus"), Some(100.))],
                ModelLimit(window("seven_day_opus"), Some(100)),
            ),
            (
                vec![
                    (Some("seven_day_opus"), Some(100.)),
                    (Some("seven_day_opus"), None),
                ],
                ModelLimit(window("seven_day_opus"), Some(100)),
            ),
            (vec![(Some("seven_day"), Some(100.))], LimitUntil(100)),
            (vec![(Some("Seven day!"), Some(100.))], LimitUntil(100)),
            (
                vec![
                    (Some("five_hour"), Some(50.)),
                    (Some("seven_day_opus"), Some(100.)),
                ],
                LimitUntil(50),
            ),
            (
                vec![
                    (Some("seven_day_opus"), Some(100.)),
                    (Some("five_hour"), Some(50.)),
                ],
                LimitUntil(50),
            ),
        ] {
            let mut s = stream();
            // The CLI's error text names no window and hides none.
            s.signal(error(ErrorKind::Quota, None)).unwrap();
            for (window, resets_at) in &seen {
                s.signal(EventBody::RateLimit(RateLimit {
                    status: RateStatus::Rejected,
                    utilization: None,
                    using_overage: None,
                    resets_at: *resets_at,
                    window: window.map(str::to_owned),
                    overage_enabled: None,
                }))
                .unwrap();
            }
            assert!(
                matches!(classify(s, 1), Err(Failure::Infra(reason)) if reason == expected),
                "{seen:?}"
            );
        }
    }

    struct StubAdapter {
        harness: &'static str,
        stderr_events: Vec<ErrorKind>,
        login_text: Option<&'static str>,
    }

    impl WorkerAdapter for StubAdapter {
        fn capability(&self) -> &'static orch_harness::Capability {
            unreachable!()
        }

        fn harness(&self) -> &'static str {
            self.harness
        }

        fn encode_user_message(&self, _: &str) -> String {
            String::new()
        }

        fn build_launch(
            &self,
            _: &orch_harness::LaunchSpec,
        ) -> Result<Launch, orch_harness::LaunchError> {
            unreachable!()
        }

        fn precheck(&self, _: &Launch) -> Vec<orch_harness::Problem> {
            Vec::new()
        }

        fn parse_stdout_line(&self, line: &str) -> Vec<orch_harness::Event> {
            let line: Value = serde_json::from_str(line).unwrap_or_default();
            let body = match line["type"].as_str() {
                Some("init") => EventBody::Init(orch_harness::Init {
                    session_id: line["session"].as_str().map(str::to_owned),
                    ..Default::default()
                }),
                Some("tool") => EventBody::ToolUse(read(json!({}))),
                Some("result") => EventBody::Result(ResultEvent {
                    structured: line.get("structured_output").cloned(),
                    is_error: line["is_error"] == true,
                    usage: Some(orch_harness::Usage {
                        input_tokens: line["used"].as_u64().unwrap_or_default(),
                        ..Default::default()
                    }),
                    ..ResultEvent::default()
                }),
                _ => return Vec::new(),
            };
            vec![orch_harness::Event::new(self.harness, body)]
        }

        fn parse_stderr(&self, stderr: &str) -> Vec<orch_harness::Event> {
            if stderr.is_empty() {
                return Vec::new();
            }
            self.stderr_events
                .iter()
                .map(|&kind| orch_harness::Event {
                    harness: self.harness.to_owned(),
                    raw: None,
                    body: EventBody::Error(ErrorEvent {
                        kind,
                        source: ErrorSource::Stderr,
                        http_status: (kind == ErrorKind::RateLimit).then_some(429),
                        message: String::new(),
                    }),
                })
                .collect()
        }

        fn login_prompt(&self, text: &str) -> bool {
            self.login_text.is_some_and(|needle| text.contains(needle))
        }

        fn check_init(&self, _: &orch_harness::Init, _: &Launch) -> Vec<orch_harness::Problem> {
            Vec::new()
        }
    }

    /// The lines of a run, as the engine takes them, up to the first refusal.
    fn run_of(
        harness: &'static str,
        role: Role,
        lines: &[Value],
    ) -> (Stream, Result<(), WorkerFailure>) {
        let adapter = StubAdapter {
            harness,
            stderr_events: Vec::new(),
            login_text: None,
        };
        let launch = launch(role);
        let none = crate::redact::Redactor::new([], []).unwrap();
        let mut s = Stream::new(role, Duration::from_secs(600));
        let ended = lines
            .iter()
            .try_for_each(|line| s.line(&adapter, &launch, &line.to_string(), &none));
        (s, ended)
    }

    fn answer(used: u64, done: Option<&str>) -> Value {
        let mut line = json!({"type":"result","used":used});
        if let Some(done) = done {
            line["structured_output"] = json!({"status":"done",
                "claims":{"done":done,"remaining":"","caution":"","ruled_out":[]}});
        }
        line
    }

    /// The order a real run printed its lines in when a command in the background ended after
    /// the first result (Claude Code 2.1.353).
    #[test]
    fn a_claude_worker_may_go_on_after_its_result_and_its_last_report_counts() {
        let init = json!({"type":"init","session":"a"});
        let tool = json!({"type":"tool"});
        let run = |last: Value| {
            let first = answer(4, Some("first"));
            let lines = [
                init.clone(),
                tool.clone(),
                first,
                init.clone(),
                tool.clone(),
                last,
            ];
            let (s, ended) = run_of("claude", Role::R1, &lines);
            assert_eq!(ended, Ok(()));
            classify(s, 0)
        };
        for (last, report) in [(Some("last"), "last"), (None, "first")] {
            let response = run(answer(8, last)).ok().unwrap();
            assert!(response.message.contains(report), "{}", response.message);
            // The CLI counts over all turns of the run.
            assert_eq!(response.usage.input, 8);
        }
        let mut failed = answer(8, None);
        failed["is_error"] = json!(true);
        assert!(run(failed).is_err());
    }

    #[test]
    fn a_later_turn_that_failed_before_it_called_a_tool_takes_no_report_back() {
        let init = json!({"type":"init","session":"a"});
        let mut failed = answer(8, None);
        failed["is_error"] = json!(true);
        let [clean, error] = [0, 1].map(|code| ExitStatus::from_raw(code << 8));
        for (tool, kept) in [(false, true), (true, false)] {
            let mut lines = vec![init.clone(), answer(4, Some("first")), init.clone()];
            lines.extend(tool.then(|| json!({"type":"tool"})));
            lines.push(failed.clone());
            let (s, ended) = run_of("claude", Role::R1, &lines);
            assert_eq!(ended, Ok(()));
            // The CLI ends with the error of its last turn.
            assert_eq!(s.delivered_before(error), kept);
            let response = classify(s, 0);
            assert_eq!(response.is_ok(), kept);
            if let Ok(response) = response {
                assert!(response.message.contains("first"), "{}", response.message);
                assert_eq!(response.usage.input, 8);
            }
        }
        // Without a later turn an error stays the CLI's own.
        let (s, _) = run_of("claude", Role::R1, &[init, answer(4, Some("first"))]);
        assert!(s.delivered() && !s.delivered_before(clean) && !s.delivered_before(error));
    }

    #[test]
    fn an_answer_is_delivered_until_the_run_calls_a_tool_again() {
        let init = json!({"type":"init","session":"a"});
        let tool = json!({"type":"tool"});
        let first = answer(4, Some("first"));
        let mut failed = answer(4, None);
        failed["is_error"] = json!(true);
        for (delivered, lines) in [
            (false, vec![&init, &tool]),
            (true, vec![&init, &tool, &first]),
            (true, vec![&init, &first, &init]),
            (false, vec![&init, &first, &init, &tool]),
            (true, vec![&init, &first, &init, &tool, &first]),
            (true, vec![&init, &first, &init, &failed]),
            (false, vec![&init, &first, &init, &tool, &failed]),
        ] {
            let lines: Vec<_> = lines.into_iter().cloned().collect();
            let (s, ended) = run_of("claude", Role::R1, &lines);
            assert_eq!((ended, s.delivered()), (Ok(()), delivered), "{lines:?}");
        }
    }

    #[test]
    fn the_result_of_an_interrupted_turn_says_what_it_used_and_nothing_else() {
        let none = crate::redact::Redactor::new([], []).unwrap();
        let init = json!({"type":"init"});
        let tool = json!({"type":"tool"});
        let first = answer(4, Some("first"));
        for (delivered, lines) in [
            (false, vec![init.clone(), tool.clone()]),
            (true, vec![init, tool, first]),
        ] {
            let (mut s, ended) = run_of("agy", Role::R1, &lines);
            assert_eq!(ended, Ok(()));
            let adapter = StubAdapter {
                harness: "agy",
                stderr_events: Vec::new(),
                login_text: None,
            };
            s.late(&adapter, &answer(10112, Some("late")).to_string(), &none);
            assert_eq!(s.spent("model").unwrap().input, 10112);
            assert_eq!(s.delivered(), delivered);
            assert!(matches!(s.failure(Timeout), Failure::Task));
        }
    }

    #[test]
    fn only_the_same_session_of_a_claude_worker_goes_on_after_a_result() {
        let init = json!({"type":"init","session":"a"});
        let other = json!({"type":"init","session":"b"});
        let tool = json!({"type":"tool"});
        let first = answer(4, Some("first"));
        for (harness, role, lines) in [
            ("claude", Role::R1, vec![&init, &init]),
            ("claude", Role::R1, vec![&init, &first, &other]),
            ("claude", Role::R0, vec![&init, &first, &init]),
            ("claude", Role::R0, vec![&init, &first, &first]),
            ("agy", Role::R1, vec![&init, &first, &init]),
            ("agy", Role::R1, vec![&init, &first, &tool]),
            ("agy", Role::R1, vec![&init, &first, &first]),
        ] {
            let lines: Vec<_> = lines.into_iter().cloned().collect();
            let (_, ended) = run_of(harness, role, &lines);
            assert_eq!(ended, Err(Drift), "{harness} {role:?} {lines:?}");
        }
    }

    #[test]
    fn live_stdout_allows_unregistered_example_tokens_and_blocks_registered_secrets() {
        let adapter = StubAdapter {
            harness: "claude",
            stderr_events: Vec::new(),
            login_text: None,
        };
        let launch = launch(Role::R1);
        let example = format!("sk-ant-api03-{}", "A1b2C3d4".repeat(4));
        let repo_line =
            format!(r#"{{"type":"assistant","text":"example {example} AKIAABCDEFGHIJKLMNOP"}}"#);

        // Pattern-only example strings from repository files do not kill the turn.
        let empty = crate::redact::Redactor::new([], []).unwrap();
        let mut s = stream();
        assert_eq!(s.line(&adapter, &launch, &repo_line, &empty), Ok(()));

        // Even with an active registered secret, an unrelated example token is allowed.
        let live = crate::redact::Redactor::new(["registered-live-secret-9999"], []).unwrap();
        assert_eq!(s.line(&adapter, &launch, &repo_line, &live), Ok(()));

        // Plain, ANSI-wrapped, JSON-escaped, and nested JSON-escaped registered secrets all abort.
        let leaked = r#"{"type":"assistant","text":"leaked registered-live-secret-9999"}"#;
        assert_eq!(
            s.line(&adapter, &launch, leaked, &live),
            Err(WorkerFailure::SensitiveOutput)
        );
        let json_escaped =
            r#"{"type":"assistant","text":"leaked registered-live-\u0073ecret-9999"}"#;
        assert_eq!(
            s.line(&adapter, &launch, json_escaped, &live),
            Err(WorkerFailure::SensitiveOutput)
        );
        let nested_escaped = r#"{"type":"result","structured_output":"{\"verdict\":\"FAIL\",\"findings\":[{\"text\":\"registered-live-\\u0073ecret-9999\"}]}"}"#;
        assert_eq!(
            s.line(&adapter, &launch, nested_escaped, &live),
            Err(WorkerFailure::SensitiveOutput)
        );
        let ansi_leaked = "prefix \x1b[31mregistered-live-secret-9999\x1b[0m suffix";
        assert_eq!(
            s.line(&adapter, &launch, ansi_leaked, &live),
            Err(WorkerFailure::SensitiveOutput)
        );

        // Storage/display redaction still masks the pattern-matched example token.
        assert!(
            crate::redact::redact(&repo_line).contains("[REDACTED:anthropic_api_key]")
                && crate::redact::redact(&repo_line).contains("[REDACTED:aws_access_key_id]")
        );
    }

    #[test]
    fn timeout_stderr_classifies_account_refusals_even_after_tool_calls() {
        let cases = [
            (vec![ErrorKind::Quota], None, None, LimitReached),
            (
                vec![ErrorKind::Billing],
                None,
                None,
                WorkerFailure::BillingBlocked,
            ),
            (vec![ErrorKind::RateLimit], None, Some(true), AgyQuotaLeft),
            (vec![ErrorKind::RateLimit], None, Some(false), LimitReached),
            (
                Vec::new(),
                Some("waiting for authentication"),
                None,
                LoginRequired,
            ),
            (
                vec![ErrorKind::Harness],
                None,
                None,
                WorkerFailure::WrongVersion,
            ),
            (
                vec![ErrorKind::Harness],
                Some("waiting for authentication"),
                None,
                WorkerFailure::WrongVersion,
            ),
        ];
        // A turn cut for its output was as refused by its account as one cut for its time.
        for (cut, (stderr_events, login_text, headroom, expected)) in [Timeout, OutputCap]
            .iter()
            .flat_map(|cut| cases.iter().map(move |case| (*cut, case.clone())))
        {
            let adapter = StubAdapter {
                harness: "agy",
                stderr_events,
                login_text,
            };
            let mut s = stream();
            s.tool(&launch(Role::R1), &read(json!({}))).unwrap();
            let stderr = login_text.unwrap_or("AGY_ERROR");
            let result = s.finish_error(&adapter, cut, stderr, || headroom);
            assert!(
                matches!(result, Failure::Infra(reason) if reason == expected),
                "{cut:?}: expected {expected:?}"
            );
        }
        // Without account or login evidence on stderr, post-tool timeout remains Failure::Task.
        let adapter = StubAdapter {
            harness: "agy",
            stderr_events: Vec::new(),
            login_text: Some("waiting for authentication"),
        };
        for cut in [Timeout, OutputCap] {
            let mut s = stream();
            s.tool(&launch(Role::R1), &read(json!({}))).unwrap();
            assert!(matches!(
                s.finish_error(&adapter, cut, "ordinary timeout", || None),
                Failure::Task
            ));
        }
    }
}
