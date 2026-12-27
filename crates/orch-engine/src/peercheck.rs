//! Who is at the other end of the human socket, and where it sits in the process tree
//! (Python reference `src/orch/peercheck.py`, DESIGN.md §2.1).
//!
//! Two questions about a connected peer:
//!
//! - who it is: pid and effective uid (`SO_PEERCRED` on Linux; `LOCAL_PEERTOKEN`,
//!   cross-checked with `LOCAL_PEERPID` and `LOCAL_PEERCRED`, on macOS);
//! - where it sits: one `ps` snapshot, the peer's ancestry, and whether an agent CLI, an
//!   agent host app (a desktop app whose terminal panel an AI can type into) or a
//!   manager-spawned process group is above it.
//!
//! Every check is an aid: a process can reparent itself to pid 1. Every failure to read the
//! peer fails closed (deny).
//!
//! Planned differences from the reference (refactor rule R7 and the regex engine):
//!
//! - `_HOST_APP_EXEC_RE` used a lookbehind and a backreference; here the path is taken apart
//!   in code ([`host_app_exec`]).
//! - `ps` fields are read with ASCII digits, and a number too large for `i64` makes its line
//!   unreadable (skipped) where Python kept a big integer.
//! - A peer on a terminal whose foreground group `ps` cannot tell is read-only
//!   (`terminal_foreground_unknown`) where the reference let it operate.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;

/// One row of the process table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcRow {
    pub pid: i64,
    pub ppid: i64,
    pub pgid: i64,
    /// Effective uid.
    pub uid: i64,
    /// Controlling terminal, `None` when there is none.
    pub tty: Option<String>,
    /// Kernel short name of the executable (`ucomm`).
    pub comm: String,
    /// Full command line; the process can rewrite it.
    pub args: String,
    /// Foreground process group of the controlling terminal; `None` when unknown or no tty.
    pub tpgid: Option<i64>,
}

/// The process table, by pid.
pub type ProcTable = BTreeMap<i64, ProcRow>;

/// `ps` could not be run or gave nothing usable. Callers deny.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessTableError(pub String);

impl fmt::Display for ProcessTableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "process table: {}", self.0)
    }
}

impl std::error::Error for ProcessTableError {}

impl ProcessTableError {
    /// `ps` ran out of time: asked again, it may well answer.
    #[must_use]
    pub fn timed_out(&self) -> bool {
        self.0.starts_with(TIMED_OUT)
    }
}

/// Connect-time identity of a socket peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerIdentity {
    pub pid: i64,
    /// Effective uid.
    pub uid: i64,
    /// macOS `p_idversion`, which changes when a pid is reused. `None` on Linux.
    pub pidversion: Option<i64>,
}

/// What a peer may do on the human socket. Ordered most restrictive first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PeerLevel {
    Deny,
    /// No controlling terminal: the status summary only.
    ReadOnly,
    /// A terminal inside an agent host app: status, the board and `stop` only.
    StopOnly,
    Operate,
}

impl PeerLevel {
    /// The reference's value (`orch.peercheck.PeerLevel`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::ReadOnly => "readonly",
            Self::StopOnly => "stop_only",
            Self::Operate => "operate",
        }
    }
}

/// The level of a peer, every reason behind it, and the agent that set it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerVerdict {
    pub level: PeerLevel,
    pub reasons: Vec<String>,
    /// The agent CLI (under deny) or agent host app (otherwise) nearest the peer.
    pub agent: Option<String>,
}

impl PeerVerdict {
    #[must_use]
    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            level: PeerLevel::Deny,
            reasons: vec![reason.into()],
            agent: None,
        }
    }

    /// The short code of the reason behind the level ([`primary_reason`]).
    #[must_use]
    pub fn code(&self) -> &str {
        primary_reason(self.level, &self.reasons)
    }
}

/// The short code of the reason behind `level`: an agent CLI first under deny, an agent host
/// app first under stop-only, otherwise the first reason's code. `""` with no reason.
#[must_use]
pub fn primary_reason(level: PeerLevel, reasons: &[String]) -> &str {
    let code = |r: &str| -> usize { r.find(':').unwrap_or(r.len()) };
    let codes: Vec<&str> = reasons.iter().map(|r| &r[..code(r)]).collect();
    if level == PeerLevel::Deny && codes.contains(&"agent_cli_ancestor") {
        return "agent_cli_ancestor";
    }
    if level == PeerLevel::StopOnly && codes.contains(&"agent_host_app") {
        return "agent_host_app";
    }
    codes.first().copied().unwrap_or("")
}

// ------------------------------------------------------------------ Python text helpers

/// Python's `str.isspace` (what `\s`, `split()` and `strip()` use): Unicode White_Space
/// plus the four information separators U+001C to U+001F, which Rust leaves out.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn py_split(s: &str) -> Vec<&str> {
    s.split(py_space).filter(|w| !w.is_empty()).collect()
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_space)
}

/// `posixpath.normpath`.
fn py_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else {
        usize::from(path.starts_with('/'))
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial == 0 && parts.is_empty()) || parts.last() == Some(&"..") {
            parts.push(comp);
        } else if !parts.is_empty() {
            parts.pop();
        }
    }
    let out = format!("{}{}", "/".repeat(initial), parts.join("/"));
    if out.is_empty() { ".".into() } else { out }
}

// ------------------------------------------------------------------ process table

/// One `ps` call that works on macOS (BSD ps) and Linux (procps-ng). `pid` is printed a
/// second time after `ucomm` (which may hold spaces) as a separator before `args`.
pub const PS_ARGV: [&str; 5] = [
    "ps",
    "-A",
    "-ww",
    "-o",
    "pid=,ppid=,pgid=,tpgid=,uid=,tty=,ucomm=,pid=,args=",
];
/// `ps` runs with this PATH, so a planted `ps` earlier in the person's PATH is not run.
pub const PS_PATH: &str = "/bin:/usr/bin";
/// How long `ps` may take, but in the human socket's peer check ([`PEER_PS_LIMIT`]).
pub const PS_TIMEOUT_S: u64 = 5;
/// How long `ps` may take while a connection to the human socket waits to be greeted: a second
/// less than the client of an action waits. That second is for the rest of the look, such as
/// reading what `ps` printed, which has no limit of its own. Elsewhere a missing table ends
/// a worker's turn or keeps the person out, and nobody waits on a clock: those keep
/// [`PS_TIMEOUT_S`].
pub const PEER_PS_LIMIT: Duration = Duration::from_secs(3);
/// How the error of a `ps` that ran out of time starts.
const TIMED_OUT: &str = "ps timed out";

const NO_TTY: [&str; 4] = ["?", "??", "-", ""];

static HEAD_RE: LazyLock<Regex> = LazyLock::new(|| {
    let s = r"[\s\x1c-\x1f]";
    let n = r"[^\s\x1c-\x1f]";
    Regex::new(&format!(
        r"^{s}*([0-9]+){s}+([0-9]+){s}+([0-9]+){s}+(-?[0-9]+){s}+([0-9]+){s}+({n}+){s}(.*)$"
    ))
    .expect("static regex")
});

/// Splits `rest` (`ucomm`, the pid again, then `args`) as `^(.*?)\s+{pid}(?:\s(.*))?$`.
fn split_tail(rest: &str, pid: &str) -> Option<(String, String)> {
    for (i, _) in rest.char_indices() {
        let after = &rest[i..];
        let stripped = after.trim_start_matches(py_space);
        if stripped.len() == after.len() {
            continue; // `\s+` needs at least one
        }
        let Some(tail) = stripped.strip_prefix(pid) else {
            continue;
        };
        let mut chars = tail.chars();
        match chars.next() {
            None => return Some((py_strip(&rest[..i]).into(), String::new())),
            Some(c) if py_space(c) => {
                return Some((py_strip(&rest[..i]).into(), py_strip(chars.as_str()).into()));
            }
            Some(_) => {}
        }
    }
    None
}

/// Parses the output of [`PS_ARGV`]. Lines that do not fit are skipped; a pid seen twice
/// means a forged row got in and is an error. Splits on `\n` only.
pub fn parse_ps(text: &str) -> Result<ProcTable, ProcessTableError> {
    let mut table = ProcTable::new();
    for line in text.split('\n') {
        let Some(m) = HEAD_RE.captures(line) else {
            continue;
        };
        let num = |i: usize| m[i].parse::<i64>().ok();
        let (Some(pid), Some(ppid), Some(pgid), Some(tpgid), Some(uid)) =
            (num(1), num(2), num(3), num(4), num(5))
        else {
            continue;
        };
        if table.contains_key(&pid) {
            return Err(ProcessTableError(format!(
                "pid {pid} appears twice in ps output"
            )));
        }
        let tty = (!NO_TTY.contains(&&m[6])).then(|| m[6].to_string());
        let Some((comm, args)) = split_tail(&m[7], &pid.to_string()) else {
            continue;
        };
        let tpgid = (tty.is_some() && tpgid > 0).then_some(tpgid);
        table.insert(
            pid,
            ProcRow {
                pid,
                ppid,
                pgid,
                uid,
                tty,
                comm,
                args,
                tpgid,
            },
        );
    }
    Ok(table)
}

/// Snapshots every process with one `ps` call.
pub fn process_table() -> Result<ProcTable, ProcessTableError> {
    process_table_within(Duration::from_secs(PS_TIMEOUT_S))
}

/// [`process_table`], giving `ps` up after `limit`.
pub fn process_table_within(limit: Duration) -> Result<ProcTable, ProcessTableError> {
    let table = parse_ps(&run_ps_within(&PS_ARGV, limit)?)?;
    if table.is_empty() {
        return Err(ProcessTableError("ps printed no parsable rows".into()));
    }
    Ok(table)
}

/// The output of one bounded `ps` call: `argv` is its absolute path and its arguments.
pub(crate) fn run_ps(argv: &[&str]) -> Result<String, ProcessTableError> {
    run_ps_within(argv, Duration::from_secs(PS_TIMEOUT_S))
}

/// [`run_ps`], giving it up after `limit`.
pub(crate) fn run_ps_within(argv: &[&str], limit: Duration) -> Result<String, ProcessTableError> {
    use std::process::{Command, Stdio};
    // Starting it counts too: on a busy machine that alone can take long.
    let deadline = Instant::now() + limit;
    let mut child = Command::new(argv[0])
        .args(&argv[1..])
        .env_clear()
        .env("PATH", PS_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ProcessTableError(format!("ps could not run: {e}")))?;
    let mut stdout = child.stdout.take().expect("piped");
    // Bound ps output so a pathological process table cannot exhaust manager memory.
    const MAX_PS_BYTES: u64 = 16 * 1024 * 1024;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(&mut stdout, MAX_PS_BYTES + 1),
            &mut buf,
        )
        .map(|_| buf)
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(ProcessTableError(format!("{TIMED_OUT} after {limit:?}")));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(ProcessTableError(format!("ps wait: {e}")));
            }
        }
    };
    let out = reader
        .join()
        .map_err(|_| ProcessTableError("ps reader panicked".into()))?
        .map_err(|e| ProcessTableError(format!("ps output: {e}")))?;
    if out.len() as u64 > MAX_PS_BYTES {
        return Err(ProcessTableError("ps output exceeded 16 MiB limit".into()));
    }
    if !status.success() {
        return Err(ProcessTableError(format!(
            "ps exited {}",
            status.code().unwrap_or(-1)
        )));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// `pid`'s own row, then its parent, and so on up to pid 1. Stops at a pid missing from the
/// table or a cycle; empty when `pid` itself is missing.
#[must_use]
pub fn ancestry(pid: i64, table: &ProcTable) -> Vec<&ProcRow> {
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut cur = pid;
    while let Some(row) = table.get(&cur) {
        if !seen.insert(cur) {
            break;
        }
        chain.push(row);
        if row.pid <= 1 {
            break;
        }
        cur = row.ppid;
    }
    chain
}

fn reaches_root(chain: &[&ProcRow]) -> bool {
    chain.last().is_some_and(|r| r.pid <= 1 || r.ppid <= 0)
}

// ------------------------------------------------------------------ agent detection

/// Agent names. A CLI of these names above the peer denies the human socket; an installed
/// desktop app of these names ([`agent_host_app`]) limits it to status and stop.
pub const AGENT_CLI_NAMES: [&str; 5] = ["claude", "agy", "gemini", "codex", "opencode"];
const AGENT_PACKAGE_MARKERS: [&str; 4] = [
    "@anthropic-ai/claude-code",
    "@google/gemini-cli",
    "@openai/codex",
    "opencode-ai",
];
/// Agent host apps: only the Claude desktop app.
pub const HOST_APP_NAMES: [&str; 1] = ["Claude"];
const HOST_APP_ROOTS: [&str; 2] = ["/Applications/", "/System/Applications/"];
const OPTS_WITH_VALUE: [&str; 6] = [
    "-r",
    "--require",
    "--import",
    "--loader",
    "--experimental-loader",
    "-C",
];
const INLINE_CODE_OPTS: [&str; 5] = ["-e", "--eval", "-p", "--print", "-c"];
const MAX_PATH_WORDS: usize = 12;

static INTERPRETER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(node|nodejs|bun|deno|python[0-9.]*|pypy[0-9.]*)$").expect("static regex")
});
static SCRIPT_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.(js|mjs|cjs|ts|mts|py|exe)$").expect("static regex"));

fn is_agent_name(name: &str) -> bool {
    AGENT_CLI_NAMES.contains(&name)
}

/// Lower-case basename without a script suffix or a login-shell dash.
fn base(word: &str) -> String {
    let w = word.trim_end_matches('/');
    let name = w.rsplit('/').next().unwrap_or(w).trim_start_matches('-');
    let lower = name.to_lowercase();
    SCRIPT_SUFFIX_RE.replace(&lower, "").into_owned()
}

/// `words[start]` and, for a path, its joins with the following words (`ps` joins argv with
/// spaces). A following word joins only when it starts with neither `-` nor `/`.
fn path_candidates(words: &[&str], start: usize) -> Vec<String> {
    let Some(first) = words.get(start) else {
        return Vec::new();
    };
    let mut out = vec![(*first).to_string()];
    if !["/", "~", "./", "../"].iter().any(|p| first.starts_with(p)) {
        return out;
    }
    let end = (start + MAX_PATH_WORDS).min(words.len());
    for next in &words[(start + 1).min(end)..end] {
        if next.starts_with('-') || next.starts_with('/') {
            break;
        }
        let joined = format!("{} {next}", out.last().expect("non-empty"));
        out.push(joined);
    }
    out
}

/// Index of an interpreter's script argument (`words[0]` is the interpreter).
fn script_index(words: &[&str]) -> Option<usize> {
    let mut i = 1;
    if i < words.len()
        && ["bun", "deno"].contains(&base(words[0]).as_str())
        && ["run", "x"].contains(&words[i])
    {
        i += 1;
    }
    while i < words.len() {
        let w = words[i];
        if INLINE_CODE_OPTS.contains(&w) {
            return None;
        }
        if OPTS_WITH_VALUE.contains(&w) {
            i += 2;
            continue;
        }
        if w.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(i);
    }
    None
}

/// The agent name `row` matches, CLI or host app alike, case-insensitively.
#[must_use]
pub fn agent_name(row: &ProcRow) -> Option<String> {
    let comm = base(&row.comm);
    if is_agent_name(&comm) {
        return Some(comm);
    }
    let words = py_split(&row.args);
    for cand in path_candidates(&words, 0) {
        let b = base(&cand);
        if is_agent_name(&b) {
            return Some(b);
        }
    }
    let first = words.first().map(|w| base(w)).unwrap_or_default();
    let first_interp = INTERPRETER_RE.is_match(&first);
    if !(INTERPRETER_RE.is_match(&comm) || first_interp) {
        return None;
    }
    if first_interp && let Some(idx) = script_index(&words) {
        for cand in path_candidates(&words, idx) {
            let b = base(&cand);
            if is_agent_name(&b) {
                return Some(b);
            }
        }
    }
    let lowered = row.args.to_lowercase();
    AGENT_PACKAGE_MARKERS
        .iter()
        .find(|m| lowered.contains(*m))
        .map(|m| (*m).to_string())
}

/// True when `words[start..]` (an app's arguments) name a script or an agent CLI path.
fn runs_agent_script(words: &[&str], start: usize) -> bool {
    for i in start..words.len() {
        let w = words[i];
        if w.starts_with('-') {
            continue;
        }
        if SCRIPT_SUFFIX_RE.is_match(&w.to_lowercase()) {
            return true;
        }
        if !(w.starts_with('/') || w.starts_with('~')) {
            continue;
        }
        for cand in path_candidates(words, i) {
            if is_agent_name(&base(&cand)) || SCRIPT_SUFFIX_RE.is_match(&cand.to_lowercase()) {
                return true;
            }
        }
    }
    false
}

/// `cand` below an Applications root (or the manager user's own `~/Applications`), else
/// `None`. A path that `normpath` would change is no installed app.
fn installed_rest<'a>(cand: &'a str, own_home: Option<&str>) -> Option<&'a str> {
    if py_normpath(cand) != cand {
        return None;
    }
    for root in HOST_APP_ROOTS {
        if let Some(rest) = cand.strip_prefix(root) {
            return Some(rest);
        }
    }
    let home = own_home?;
    cand.strip_prefix(home)?.strip_prefix("/Applications/")
}

/// `<App> Helper` optionally followed by ` (<kind>)`, `<kind>` without `/`, `(` or `)`.
fn is_helper(s: &str, app: &str) -> bool {
    let Some(rest) = s.strip_prefix(app).and_then(|r| r.strip_prefix(" Helper")) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let Some(kind) = rest.strip_prefix(" (").and_then(|r| r.strip_suffix(')')) else {
        return false;
    };
    !kind.is_empty() && !kind.contains(['/', '(', ')'])
}

/// The app name when `rest` (a path below an Applications root) is an app's main
/// executable `<App>.app/Contents/MacOS/<App>` or a helper's
/// `<App>.app/Contents/Frameworks/<App> Helper[ (<kind>)].app/Contents/MacOS/<App> Helper[
/// (<kind>)]`, after any folders not named `*.app`. The reference's
/// `_HOST_APP_EXEC_RE.fullmatch`, taken apart in code (R7).
fn host_app_exec(rest: &str) -> Option<&str> {
    let segs: Vec<&str> = rest.split('/').collect();
    // Folders first: non-empty, not ending in ".app". The first segment ending in ".app" is
    // the bundle; one that is only ".app" leaves no name and matches nothing.
    let k = segs.iter().position(|s| s.ends_with(".app"))?;
    if segs[..k].iter().any(|s| s.is_empty()) {
        return None;
    }
    let app = segs[k].strip_suffix(".app")?;
    if app.is_empty() || segs.get(k + 1) != Some(&"Contents") {
        return None;
    }
    match &segs[k + 2..] {
        ["MacOS", exe] if *exe == app => Some(app),
        ["Frameworks", bundle, "Contents", "MacOS", exe] => {
            let helper = bundle.strip_suffix(".app")?;
            (is_helper(helper, app) && is_helper(exe, app)).then_some(app)
        }
        _ => None,
    }
}

/// Name of the host app whose main or helper executable `row` runs, else `None`.
fn host_app_bundle(row: &ProcRow, own_home: Option<&str>) -> Option<String> {
    if row.comm.is_empty() || INTERPRETER_RE.is_match(&base(&row.comm)) {
        return None;
    }
    let lowered = row.args.to_lowercase();
    if AGENT_PACKAGE_MARKERS.iter().any(|m| lowered.contains(m)) {
        return None;
    }
    let words = py_split(&row.args);
    for (k, cand) in path_candidates(&words, 0).iter().enumerate() {
        let Some(app) = installed_rest(cand, own_home).and_then(host_app_exec) else {
            continue;
        };
        let exe_name: String = cand
            .rsplit('/')
            .next()
            .unwrap_or(cand)
            .chars()
            .take(16)
            .collect();
        if !HOST_APP_NAMES.contains(&app) || exe_name != row.comm {
            continue;
        }
        if words[1..=k]
            .iter()
            .any(|w| SCRIPT_SUFFIX_RE.is_match(&w.to_lowercase()))
        {
            return None;
        }
        if runs_agent_script(&words, k + 1) {
            return None;
        }
        return Some(app.to_string());
    }
    None
}

/// The app name when `row` is an agent host app (the Claude desktop app's main or helper
/// executable, installed), else `None`.
#[must_use]
pub fn agent_host_app(row: &ProcRow, own_home: Option<&str>) -> Option<String> {
    agent_name(row)?;
    host_app_bundle(row, own_home)
}

/// The agent CLI name `row` matches, or `None`. An agent host app is no CLI.
#[must_use]
pub fn agent_cli_name(row: &ProcRow, own_home: Option<&str>) -> Option<String> {
    let name = agent_name(row)?;
    host_app_bundle(row, own_home).is_none().then_some(name)
}

/// The agent CLI nearest `pid` in its ancestry (`pid` itself included), else `None`.
#[must_use]
pub fn agent_cli_above(pid: i64, table: &ProcTable, own_home: Option<&str>) -> Option<String> {
    ancestry(pid, table)
        .into_iter()
        .find_map(|r| agent_cli_name(r, own_home))
}

// ------------------------------------------------------------------ verdicts

/// What the human-socket check needs besides the peer and the table.
#[derive(Clone, Debug, Default)]
pub struct HumanCheck {
    /// The manager's uid.
    pub my_uid: i64,
    /// The process groups the manager started (workers, judges, commander).
    pub manager_spawned_pgids: BTreeSet<i64>,
    /// The manager's own pid.
    pub manager_pid: i64,
    /// A peer outside (or not known to be in) its terminal's foreground group is read-only.
    pub require_foreground: bool,
    /// The manager user's home (from the password database), for `~/Applications`.
    pub own_home: Option<String>,
}

impl HumanCheck {
    /// The check for the manager running in this process: its uid, pid and home, and
    /// operate only from a terminal's foreground group. No spawned groups yet.
    #[must_use]
    pub fn this_manager() -> Self {
        Self {
            // SAFETY: getuid has no preconditions.
            my_uid: i64::from(unsafe { libc::getuid() }),
            manager_spawned_pgids: BTreeSet::new(),
            manager_pid: i64::from(std::process::id()),
            require_foreground: true,
            own_home: own_home(),
        }
    }
}

/// The verdict for a connection on the human socket (DESIGN.md §2.1, §18.1).
///
/// deny: another uid; the peer or an ancestor is an agent CLI, sits in a manager-spawned
/// process group, or is the manager. readonly: no controlling terminal, not (or not known to
/// be) the terminal's foreground group, or an ancestry cut before pid 1. stop-only: an agent
/// host app in the chain and no agent CLI. operate: none of these. Several at once: the most
/// restrictive.
#[must_use]
pub fn check_human_peer(ident: &PeerIdentity, table: &ProcTable, ck: &HumanCheck) -> PeerVerdict {
    let own_home = ck.own_home.as_deref();
    let mut deny = Vec::new();
    let mut readonly = Vec::new();
    let mut stop_only = Vec::new();
    let mut cli: Option<String> = None;
    let mut host: Option<String> = None;
    if ident.uid != ck.my_uid {
        deny.push(format!(
            "uid_mismatch:peer={},manager={}",
            ident.uid, ck.my_uid
        ));
    }
    let Some(row) = table.get(&ident.pid) else {
        deny.push(format!("peer_not_in_table:pid={}", ident.pid));
        return PeerVerdict {
            level: PeerLevel::Deny,
            reasons: deny,
            agent: None,
        };
    };
    if row.uid != ident.uid {
        deny.push(format!(
            "uid_changed:pid={},socket={},ps={}",
            row.pid, ident.uid, row.uid
        ));
    }
    let chain = ancestry(ident.pid, table);
    for r in &chain {
        if let Some(name) = agent_name(r) {
            if let Some(app) = host_app_bundle(r, own_home) {
                stop_only.push(format!("agent_host_app:pid={},name={app}", r.pid));
                host.get_or_insert(app);
            } else {
                deny.push(format!("agent_cli_ancestor:pid={},name={name}", r.pid));
                cli.get_or_insert(name);
            }
        }
        if ck.manager_spawned_pgids.contains(&r.pgid) {
            deny.push(format!(
                "manager_spawned_pgid:pid={},pgid={}",
                r.pid, r.pgid
            ));
        }
        if r.pid == ck.manager_pid {
            deny.push(format!("manager_descendant:pid={}", r.pid));
        }
    }
    if !deny.is_empty() {
        return PeerVerdict {
            level: PeerLevel::Deny,
            reasons: deny,
            agent: cli,
        };
    }
    if row.tty.is_none() {
        readonly.push("no_controlling_tty".to_string());
    } else if ck.require_foreground {
        match row.tpgid {
            // Fail closed: operate needs the peer to be its terminal's foreground group (the
            // person at it), and a group `ps` cannot tell does not show that, so the peer is
            // read-only like one with no terminal. The reference let it operate.
            None => readonly.push(format!("terminal_foreground_unknown:pgid={}", row.pgid)),
            Some(tpgid) if tpgid != row.pgid => readonly.push(format!(
                "not_terminal_foreground:pgid={},tpgid={tpgid}",
                row.pgid
            )),
            Some(_) => {}
        }
    }
    if !reaches_root(&chain) {
        let last = chain.last().expect("the peer's own row");
        readonly.push(format!(
            "ancestry_incomplete:stopped_at={},ppid={}",
            last.pid, last.ppid
        ));
    }
    let level = match (readonly.is_empty(), stop_only.is_empty()) {
        (false, _) => PeerLevel::ReadOnly,
        (true, false) => PeerLevel::StopOnly,
        (true, true) => PeerLevel::Operate,
    };
    readonly.extend(stop_only);
    PeerVerdict {
        level,
        reasons: readonly,
        agent: host,
    }
}

/// The verdict for a connection on the commander socket (DESIGN.md §2.1, §16.9): operate only
/// when the peer runs as the manager's uid inside the current lease's process group, whose
/// leader (pid == pgid) is still alive. Everything else is deny. Complements, never replaces,
/// the per-generation lease token.
#[must_use]
pub fn check_commander_peer(
    ident: &PeerIdentity,
    table: &ProcTable,
    lease_pgid: Option<i64>,
    my_uid: i64,
) -> PeerVerdict {
    let mut reasons = Vec::new();
    if ident.uid != my_uid {
        reasons.push(format!("uid_mismatch:peer={},manager={my_uid}", ident.uid));
    }
    if lease_pgid.is_none_or(|g| g <= 1) {
        reasons.push("no_active_lease".to_string());
    }
    match table.get(&ident.pid) {
        None => reasons.push(format!("peer_not_in_table:pid={}", ident.pid)),
        Some(row) => {
            if row.uid != ident.uid {
                reasons.push(format!(
                    "uid_changed:pid={},socket={},ps={}",
                    row.pid, ident.uid, row.uid
                ));
            }
            if let Some(lease) = lease_pgid
                && row.pgid != lease
            {
                reasons.push(format!("not_in_lease_pgid:pgid={},lease={lease}", row.pgid));
            }
        }
    }
    if let Some(lease) = lease_pgid
        && lease > 1
        && !table.contains_key(&lease)
    {
        reasons.push(format!("lease_leader_missing:pgid={lease}"));
    }
    if reasons.is_empty() {
        PeerVerdict {
            level: PeerLevel::Operate,
            reasons,
            agent: None,
        }
    } else {
        PeerVerdict {
            level: PeerLevel::Deny,
            reasons,
            agent: None,
        }
    }
}

/// The verdict when the peer's identity could not be read: deny (fail closed).
#[must_use]
pub fn identity_unavailable(err: &std::io::Error) -> PeerVerdict {
    PeerVerdict::deny(format!("peer_identity_unavailable:{err}"))
}

/// True when `a` and `b` name the same process, not just the same pid. macOS compares the pid
/// version too; with no version on either side (Linux) only the pid is compared; a mix of
/// known and unknown versions is false.
#[must_use]
pub fn same_process(a: &PeerIdentity, b: &PeerIdentity) -> bool {
    if a.pid != b.pid {
        return false;
    }
    match (a.pidversion, b.pidversion) {
        (None, None) => true,
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

// ------------------------------------------------------------------ peer identity

/// Who connected on `fd` (an `AF_UNIX` stream socket). Linux: `SO_PEERCRED`. macOS: the audit
/// token, cross-checked with `LOCAL_PEERPID` and `LOCAL_PEERCRED`.
pub fn peer_identity(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<PeerIdentity> {
    sys::peer_identity(fd)
}

/// The manager user's home folder from the password database (not `$HOME`), without a
/// trailing slash; `None` when it cannot be read.
#[must_use]
pub fn own_home() -> Option<String> {
    sys::own_home()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys {
    use std::ffi::CStr;
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd};

    use super::PeerIdentity;

    fn bad(why: String) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, why)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn peer_identity(fd: BorrowedFd<'_>) -> io::Result<PeerIdentity> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>())
            .map_err(|_| bad("ucred size".into()))?;
        // SAFETY: `cred` is a valid, writable `ucred` and `len` its size.
        let rc = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &raw mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if len as usize != std::mem::size_of::<libc::ucred>() {
            return Err(bad(format!("SO_PEERCRED returned {len} bytes")));
        }
        if cred.pid <= 0 {
            return Err(bad(format!("bad peer pid {}", cred.pid)));
        }
        Ok(PeerIdentity {
            pid: i64::from(cred.pid),
            uid: i64::from(cred.uid),
            pidversion: None,
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn peer_identity(fd: BorrowedFd<'_>) -> io::Result<PeerIdentity> {
        const SOL_LOCAL: libc::c_int = 0;
        const LOCAL_PEERCRED: libc::c_int = 0x001;
        const LOCAL_PEERPID: libc::c_int = 0x002;
        const LOCAL_PEERTOKEN: libc::c_int = 0x006;

        /// The option's value and how many bytes the kernel wrote.
        fn get<T: Copy>(fd: libc::c_int, opt: libc::c_int, mut v: T) -> io::Result<(T, usize)> {
            let want = std::mem::size_of::<T>();
            let mut len = libc::socklen_t::try_from(want).map_err(|_| bad("size".into()))?;
            // SAFETY: `v` is a valid, writable `T` and `len` its size.
            let rc =
                unsafe { libc::getsockopt(fd, SOL_LOCAL, opt, (&raw mut v).cast(), &raw mut len) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((v, len as usize))
        }
        let raw = fd.as_raw_fd();
        let (token, n) = get(raw, LOCAL_PEERTOKEN, [0u32; 8])?;
        if n != 32 {
            return Err(bad(format!("LOCAL_PEERTOKEN returned {n} bytes, want 32")));
        }
        let (pid, n) = get::<libc::pid_t>(raw, LOCAL_PEERPID, 0)?;
        if n != 4 {
            return Err(bad(format!("LOCAL_PEERPID returned {n} bytes")));
        }
        let (xucred, n) = get(raw, LOCAL_PEERCRED, [0u8; 76])?;
        if n < 8 {
            return Err(bad(format!("LOCAL_PEERCRED returned {n} bytes")));
        }
        let version = u32::from_ne_bytes(xucred[0..4].try_into().expect("4 bytes"));
        let cred_uid = u32::from_ne_bytes(xucred[4..8].try_into().expect("4 bytes"));
        if version != 0 {
            return Err(bad(format!("unexpected xucred version {version}")));
        }
        // audit_token_t val[]: auid, euid, egid, ruid, rgid, pid, asid, pidversion.
        let (euid, tpid, pidversion) = (token[1], token[5], token[7]);
        if i64::from(pid) != i64::from(tpid) || cred_uid != euid {
            return Err(bad(format!(
                "peer credentials disagree: token pid={tpid} euid={euid}, PEERPID={pid}, \
                 PEERCRED uid={cred_uid}"
            )));
        }
        if pid <= 0 {
            return Err(bad(format!("bad peer pid {pid}")));
        }
        Ok(PeerIdentity {
            pid: i64::from(pid),
            uid: i64::from(euid),
            pidversion: Some(i64::from(pidversion)),
        })
    }

    pub(super) fn own_home() -> Option<String> {
        let mut buf = vec![0u8; 4096];
        // SAFETY: an all-zero `passwd` is a valid value to be overwritten.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut out: *mut libc::passwd = std::ptr::null_mut();
        loop {
            // SAFETY: `pw`, `buf` and `out` are valid for the call; `buf.len()` is its size.
            let rc = unsafe {
                libc::getpwuid_r(
                    libc::getuid(),
                    &raw mut pw,
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    &raw mut out,
                )
            };
            if rc == libc::ERANGE && buf.len() < 1 << 20 {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            if rc != 0 || out.is_null() || pw.pw_dir.is_null() {
                return None;
            }
            break;
        }
        // SAFETY: `pw_dir` points into `buf`, NUL-terminated, while `buf` lives.
        let dir = unsafe { CStr::from_ptr(pw.pw_dir) }.to_str().ok()?;
        let dir = dir.trim_end_matches('/');
        (!dir.is_empty()).then(|| dir.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normpath_matches_posixpath() {
        for (p, want) in [
            ("", "."),
            ("/", "/"),
            ("//", "//"),
            ("///", "/"),
            ("//x/../y", "//y"),
            ("/a/./b/../c/", "/a/c"),
            ("a/../../b", "../b"),
            ("/../a", "/a"),
            ("/Applications//Claude.app", "/Applications/Claude.app"),
        ] {
            assert_eq!(py_normpath(p), want, "{p:?}");
        }
    }

    #[test]
    fn live_peer_identity_is_this_process() {
        use std::os::fd::AsFd;
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let id = peer_identity(a.as_fd()).unwrap();
        assert_eq!(id.pid, i64::from(std::process::id()));
        // SAFETY: geteuid has no preconditions.
        assert_eq!(id.uid, i64::from(unsafe { libc::geteuid() }));
        assert!(same_process(&id, &id));
    }

    #[test]
    fn this_manager_checks_for_this_process_with_the_foreground_rule() {
        let ck = HumanCheck::this_manager();
        // SAFETY: getuid has no preconditions.
        assert_eq!(ck.my_uid, i64::from(unsafe { libc::getuid() }));
        assert_eq!(ck.manager_pid, i64::from(std::process::id()));
        assert!(ck.require_foreground);
        assert!(ck.manager_spawned_pgids.is_empty());
        assert_eq!(ck.own_home, own_home());
    }

    #[test]
    fn live_process_table_holds_this_process_and_its_ancestry() {
        let table = process_table().unwrap();
        let me = i64::from(std::process::id());
        let row = &table[&me];
        // SAFETY: geteuid has no preconditions.
        assert_eq!(row.uid, i64::from(unsafe { libc::geteuid() }));
        assert_eq!(ancestry(me, &table)[0].pid, me);
    }

    #[test]
    fn only_a_ps_out_of_time_says_so() {
        let late = run_ps_within(&["/bin/sleep", "30"], Duration::from_millis(50)).unwrap_err();
        assert!(late.timed_out(), "{late}");
        assert_eq!(late.0, "ps timed out after 50ms");
        let failed = run_ps_within(&["/bin/no-such-ps"], PEER_PS_LIMIT).unwrap_err();
        assert!(!failed.timed_out(), "{failed}");
    }

    #[test]
    fn same_process_needs_matching_versions() {
        let id = |pid, pidversion| PeerIdentity {
            pid,
            uid: 501,
            pidversion,
        };
        assert!(same_process(&id(1, Some(7)), &id(1, Some(7))));
        assert!(!same_process(&id(1, Some(7)), &id(1, Some(8))));
        assert!(!same_process(&id(1, Some(7)), &id(1, None)));
        assert!(!same_process(&id(1, None), &id(2, None)));
    }

    #[test]
    fn a_terminal_with_an_unknown_foreground_group_is_read_only() {
        let row = |pid, ppid, tty: Option<&str>, tpgid| ProcRow {
            pid,
            ppid,
            pgid: pid,
            uid: 501,
            tty: tty.map(str::to_string),
            comm: "python3".into(),
            args: "python3 orch".into(),
            tpgid,
        };
        let table: ProcTable = [row(1, 0, None, None), row(4130, 1, Some("ttys001"), None)]
            .into_iter()
            .map(|r| (r.pid, r))
            .collect();
        let ident = PeerIdentity {
            pid: 4130,
            uid: 501,
            pidversion: None,
        };
        let mut ck = HumanCheck {
            my_uid: 501,
            manager_pid: 900,
            require_foreground: true,
            ..HumanCheck::default()
        };
        let v = check_human_peer(&ident, &table, &ck);
        assert_eq!(v.level, PeerLevel::ReadOnly);
        assert_eq!(v.reasons, ["terminal_foreground_unknown:pgid=4130"]);
        assert_eq!(v.code(), "terminal_foreground_unknown");
        ck.require_foreground = false;
        assert_eq!(
            check_human_peer(&ident, &table, &ck).level,
            PeerLevel::Operate
        );
    }

    #[test]
    fn helper_names() {
        assert!(is_helper("Claude Helper", "Claude"));
        assert!(is_helper("Claude Helper (GPU)", "Claude"));
        assert!(!is_helper("Claude Helper ()", "Claude"));
        assert!(!is_helper("Claude Helper (a(b)", "Claude"));
        assert!(!is_helper("Claude Helperx", "Claude"));
    }
}
