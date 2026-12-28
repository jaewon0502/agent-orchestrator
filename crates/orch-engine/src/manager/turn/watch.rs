//! The collector of one running worker and the rules that end a runaway turn (DESIGN.md
//! §7.3, §10, §12). The launcher tells a [`Watch`] what the CLI printed; a thread beside the
//! turn snapshots the worktree every minute and asks the rules. A rule that is hit ends the
//! turn once, through the hook the launcher gave.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use orch_harness::{Event, EventBody, ToolResult, ToolUse};
use serde_json::Value;

use crate::manager::cli::Failure;
use crate::manager::ports::WorkerFailure;

const MINUTE: Duration = Duration::from_secs(60);
/// No change of the tree, no output and no CPU use for this long is a stall.
const STALL: Duration = Duration::from_secs(600);
/// The same call this often in a row.
const REPEATS: u32 = 8;
/// The same failing call with the same error this often.
const ERRORS: u32 = 3;
/// A call without a result: this long, or 80% of the time limit when that is longer.
const TOOL_WAIT: Duration = Duration::from_secs(1800);
/// The summed %CPU of the worker's processes from which it is at work. macOS reports a
/// decaying average over up to a minute, the collector's own interval.
const BUSY_PERCENT: f64 = 10.0;
/// How deep an error text is looked for in a vendor object.
const MAX_DEPTH: usize = 8;

/// How often the collector looks at the rules and at the worktree.
#[derive(Clone, Copy)]
struct Pace {
    tick: Duration,
    every: Duration,
}

const PACE: Pace = Pace {
    tick: Duration::from_secs(1),
    every: MINUTE,
};

/// Calls after which a worker's turn is a runaway one (§7.2).
pub(super) fn call_cap(timeout: Duration) -> u64 {
    let minutes = timeout.as_nanos().div_ceil(MINUTE.as_nanos()) as u64;
    500.max(minutes * 12)
}

/// A tool name from the worker's stream as a short label that is safe to show.
fn label(name: &str) -> String {
    let label: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "_.:-".contains(*c))
        .take(64)
        .collect();
    if label.is_empty() { "?".into() } else { label }
}

fn hashed(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn call_key(tool: &ToolUse) -> u64 {
    hashed(&(&tool.name, tool.input.to_string()))
}

/// The value of `key` in the first object, outermost first, that `matches`.
fn find<'a>(
    value: &'a Value,
    depth: usize,
    pick: &dyn Fn(&'a Value) -> Option<&'a Value>,
) -> Option<&'a Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    if let Some(found) = pick(value) {
        return Some(found);
    }
    match value {
        Value::Object(fields) => fields.values().find_map(|v| find(v, depth + 1, pick)),
        Value::Array(items) => items.iter().find_map(|v| find(v, depth + 1, pick)),
        _ => None,
    }
}

/// What tells one error from another: its text with numbers and spacing folded, so that a
/// time or a count does not make the same error look new. The text is the result block of
/// this call (Claude), its `error` (agy) or the command's output (Codex). None when the event
/// does not say it: two errors that are not known are not the same one.
fn error_key(raw: Option<&Value>, id: Option<&str>) -> Option<u64> {
    let raw = raw?;
    let text = find(raw, 0, &|v| {
        id.is_some_and(|id| v["tool_use_id"] == id)
            .then(|| v.get("content"))
            .flatten()
    })
    .or_else(|| {
        find(raw, 0, &|v| {
            v.get("error")
                .filter(|e| !matches!(e, Value::Null | Value::Bool(false)) && **e != "")
        })
    })
    .or_else(|| find(raw, 0, &|v| v.get("aggregated_output")))?;
    let text = match text {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let mut folded = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        let mut digits = false;
        for c in word.chars() {
            if !c.is_ascii_digit() {
                folded.push(c);
            } else if !digits {
                folded.push('0');
            }
            digits = c.is_ascii_digit();
        }
        folded.push(' ');
    }
    Some(hashed(&folded))
}

/// How the reason of a turn that made too many calls begins.
pub(crate) const RUNAWAY: &str = "stopped as a runaway";

/// Why a turn was ended. All but a stall before the first call are the task's own failure.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Hit {
    Stall {
        minutes: u64,
    },
    NoResult {
        tool: String,
        minutes: u64,
    },
    Repeat {
        tool: String,
        times: u32,
    },
    /// [`Self::Repeat`] in a worktree that was refused for [`STALL`].
    Uncollected {
        tool: String,
        times: u32,
    },
    SameError {
        tool: String,
        times: u32,
    },
    Calls {
        cap: u64,
    },
}

impl Hit {
    fn reason(&self) -> String {
        match self {
            Self::Stall { minutes } => format!(
                "stopped as stalled: no file change, output or CPU use for {minutes} minutes"
            ),
            Self::NoResult { tool, minutes } => {
                format!(
                    "stopped as stuck: a tool call without a result for {minutes} minutes ({tool})"
                )
            }
            Self::Repeat { tool, times } => format!(
                "stopped as a loop: the same tool call {times} times in a row with no file change ({tool})"
            ),
            Self::Uncollected { tool, times } => format!(
                "stopped as a loop: the same tool call {times} times in a row in a worktree that cannot be collected ({tool})"
            ),
            Self::SameError { tool, times } => format!(
                "stopped as a loop: the same error {times} times with no file change ({tool})"
            ),
            Self::Calls { cap } => format!("{RUNAWAY}: more than {cap} tool calls"),
        }
    }
}

struct Streak {
    key: u64,
    tool: String,
    /// Calls since the tree last changed.
    len: u32,
    /// When `len` reached the limit: a snapshot taken after that must confirm the tree.
    reached: Option<Duration>,
}

/// The rule state of one turn, all times counted from its start.
struct Rules {
    tool_wait: Duration,
    cap: u64,
    tree: String,
    snapshot_at: Option<Duration>,
    /// The last event, change of the tree or CPU use.
    active: Duration,
    calls: u64,
    /// Calls by id. One call can be reported at several states (agy) and counts once.
    seen: HashSet<String>,
    pending: BTreeMap<String, (String, u64, Duration)>,
    streak: Option<Streak>,
    errors: HashMap<(u64, u64), u32>,
    error: Option<(String, u32, Duration)>,
    hit: Option<Hit>,
    /// The turn gave its result and has called no tool since.
    over: bool,
    /// The CLI stayed for [`STALL`] after that: it is ended, and its result stands.
    idle: bool,
}

impl Rules {
    fn new(tree: &str, timeout: Duration) -> Self {
        Self {
            tool_wait: TOOL_WAIT.max(timeout.mul_f64(0.8)),
            cap: call_cap(timeout),
            tree: tree.into(),
            snapshot_at: None,
            active: Duration::ZERO,
            calls: 0,
            seen: HashSet::new(),
            pending: BTreeMap::new(),
            streak: None,
            errors: HashMap::new(),
            error: None,
            hit: None,
            over: false,
            idle: false,
        }
    }

    fn hit(&mut self, hit: Hit) {
        self.hit.get_or_insert(hit);
    }

    fn ends(&self) -> bool {
        self.hit.is_some() || self.idle
    }

    fn active(&mut self, now: Duration) {
        self.active = self.active.max(now);
    }

    fn event(&mut self, event: &Event, now: Duration) {
        self.active(now);
        match &event.body {
            EventBody::ToolUse(tool) => self.call(tool, now),
            EventBody::ToolResult(done) => self.result(done, event.raw.as_ref(), now),
            // The turn is over: nothing runs any more, and nothing goes on repeating.
            EventBody::Result(_) => {
                self.pending.clear();
                self.streak = None;
                self.errors.clear();
                self.error = None;
                self.over = true;
            }
            _ => {}
        }
    }

    fn call(&mut self, tool: &ToolUse, now: Duration) {
        let id = tool.id.as_ref().filter(|id| !id.is_empty());
        if id.is_some_and(|id| !self.seen.insert(id.clone())) {
            return;
        }
        self.over = false;
        let key = call_key(tool);
        if let Some(id) = id {
            self.pending
                .insert(id.clone(), (tool.name.clone(), key, now));
        }
        self.calls += 1;
        if self.calls > self.cap {
            self.hit(Hit::Calls { cap: self.cap });
        }
        match &mut self.streak {
            Some(streak) if streak.key == key => streak.len += 1,
            streak => {
                *streak = Some(Streak {
                    key,
                    tool: tool.name.clone(),
                    len: 1,
                    reached: None,
                });
            }
        }
        if let Some(streak) = &mut self.streak
            && streak.len >= REPEATS
        {
            streak.reached.get_or_insert(now);
        }
    }

    fn result(&mut self, done: &ToolResult, raw: Option<&Value>, now: Duration) {
        let id = done.tool_use_id.as_deref();
        let call = id.and_then(|id| self.pending.remove(id));
        if !done.is_error {
            return;
        }
        let Some(error) = error_key(raw, id) else {
            return;
        };
        let (tool, call) = call.map_or_else(|| ("?".into(), 0), |(tool, key, _)| (tool, key));
        let times = self.errors.entry((call, error)).or_default();
        *times += 1;
        if *times >= ERRORS && self.error.is_none() {
            self.error = Some((tool, *times, now));
        }
    }

    /// A count reached its limit and needs a snapshot taken after that.
    fn wants_snapshot(&self) -> bool {
        let stale = |at: Duration| self.snapshot_at.is_none_or(|taken| taken < at);
        self.hit.is_none()
            && (self
                .streak
                .as_ref()
                .and_then(|s| s.reached)
                .is_some_and(stale)
                || self.error.as_ref().is_some_and(|(_, _, at)| stale(*at)))
    }

    /// The worktree could not be read from `taken` on, which is not tried again before its
    /// time. `refused` for what it holds, it says nothing about changes either: a worker may
    /// ask again and again for the end of a build whose large file is gone later. A read that
    /// succeeds settles that, so equal calls in a row end the turn only when none did for
    /// [`STALL`]. Equal errors do not, as edits may lie between them.
    fn unread(&mut self, refused: bool, taken: Duration) {
        self.snapshot_at = Some(taken);
        if refused
            && let Some(streak) = &self.streak
            && streak.reached.is_some_and(|at| at + STALL <= taken)
        {
            let (tool, times) = (label(&streak.tool), streak.len);
            self.hit(Hit::Uncollected { tool, times });
        }
    }

    /// The worktree read from `taken` on.
    fn snapshot(&mut self, tree: &str, taken: Duration) {
        self.snapshot_at = Some(taken);
        if tree != self.tree {
            // The files moved: that is progress, so every count starts again.
            self.tree = tree.into();
            self.active(taken);
            if let Some(streak) = &mut self.streak {
                (streak.len, streak.reached) = (0, None);
            }
            self.errors.clear();
            self.error = None;
            return;
        }
        if let Some(streak) = &self.streak
            && streak.reached.is_some_and(|at| at <= taken)
        {
            let (tool, times) = (label(&streak.tool), streak.len);
            self.hit(Hit::Repeat { tool, times });
        } else if let Some((tool, times, at)) = &self.error
            && *at <= taken
        {
            let (tool, times) = (label(tool), *times);
            self.hit(Hit::SameError { tool, times });
        }
    }

    fn tick(&mut self, now: Duration) {
        let waiting = self.pending.values().min_by_key(|(_, _, since)| *since);
        if let Some((tool, _, since)) = waiting
            && let waited = now.saturating_sub(*since)
            && waited >= self.tool_wait
        {
            let (tool, minutes) = (label(tool), waited.as_secs() / 60);
            self.hit(Hit::NoResult { tool, minutes });
        }
        let quiet = now.saturating_sub(self.active);
        if quiet >= STALL && self.over {
            self.idle = true;
        } else if quiet >= STALL {
            let minutes = quiet.as_secs() / 60;
            self.hit(Hit::Stall { minutes });
        }
    }
}

type Stop = Box<dyn FnOnce() + Send>;

struct State {
    rules: Rules,
    /// The leader of the turn's process group, once the CLI was spawned.
    leader: Option<u32>,
    /// Unset while no launcher tells this watch what the CLI prints.
    stop: Option<Stop>,
    /// When the turn was over.
    ended: Option<Duration>,
}

/// One worker's turn as its launcher sees it, shared with the collector beside it.
pub struct Watch {
    start: Instant,
    timeout: Duration,
    state: Mutex<State>,
    wake: Condvar,
}

impl Watch {
    /// `tree` is what the worktree holds at the start.
    pub(in crate::manager) fn new(tree: &str, timeout: Duration) -> Self {
        Self {
            start: Instant::now(),
            timeout,
            state: Mutex::new(State {
                rules: Rules::new(tree, timeout),
                leader: None,
                stop: None,
                ended: None,
            }),
            wake: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How to end the turn. Called once, when a rule is hit.
    pub fn on_hit(&self, stop: impl FnOnce() + Send + 'static) {
        self.lock().stop = Some(Box::new(stop));
    }

    /// The turn's CLI runs now and leads this process group.
    pub fn spawned(&self, leader: u32) {
        self.lock().leader = Some(leader);
    }

    /// Whether the turn's CLI ran.
    pub(in crate::manager) fn started(&self) -> bool {
        self.lock().leader.is_some()
    }

    /// The events of a line the CLI printed.
    pub fn heard(&self, events: &[Event]) {
        let now = self.start.elapsed();
        let mut state = self.lock();
        for event in events {
            state.rules.event(event, now);
        }
        if state.rules.wants_snapshot() {
            self.wake.notify_all();
        }
        end(state);
    }

    /// How the turn ended, once its rules are taken into account. A turn that a rule or
    /// the time limit ended is the task's failure when it had called a tool, else it says
    /// nothing about the task (§5). An account's or the CLI's refusal still explains it.
    pub(in crate::manager) fn judge<T>(&self, ended: Result<T, Failure>) -> Result<T, Failure> {
        let state = self.lock();
        let cut = match &ended {
            // What the CLI still said while it was being stopped is no result.
            Ok(_)
            | Err(
                Failure::Task
                | Failure::Infra(
                    WorkerFailure::Transient | WorkerFailure::Killed | WorkerFailure::Snapshot,
                ),
            ) => state.rules.hit.is_some(),
            Err(Failure::Infra(WorkerFailure::Timeout)) => true,
            Err(_) => false,
        };
        if !cut {
            ended
        } else if state.rules.calls == 0 {
            Err(Failure::Infra(WorkerFailure::Timeout))
        } else {
            Err(Failure::Task)
        }
    }

    fn late(&self, state: &State) -> bool {
        state.ended.is_some_and(|at| at >= self.timeout)
    }

    /// Whether only the time limit ended the turn.
    pub(in crate::manager) fn timed_out(&self) -> bool {
        let state = self.lock();
        state.rules.hit.is_none() && state.rules.calls <= state.rules.cap && self.late(&state)
    }

    /// Why the task failed: the rule that ended the turn, or a limit its launcher keeps.
    pub(in crate::manager) fn failure(&self) -> Option<String> {
        let state = self.lock();
        let rules = &state.rules;
        if let Some(hit) = &rules.hit {
            Some(hit.reason())
        } else if rules.calls == 0 {
            None
        } else if rules.calls > rules.cap {
            Some(Hit::Calls { cap: rules.cap }.reason())
        } else if self.late(&state) {
            Some(format!(
                "time limit of {} minutes reached after {} tool calls",
                self.timeout.as_secs() / 60,
                rules.calls
            ))
        } else {
            None
        }
    }

    /// Runs the turn with the collector beside it. `snapshot` stores the worktree and
    /// names its tree. It fails as the task's when the tree is refused as it is, else for
    /// this time only.
    pub(in crate::manager) fn during<T>(
        &self,
        snapshot: impl FnMut() -> Result<String, Failure> + Send,
        run: impl FnOnce() -> T,
    ) -> T {
        self.during_at(PACE, snapshot, run)
    }

    fn during_at<T>(
        &self,
        pace: Pace,
        mut snapshot: impl FnMut() -> Result<String, Failure> + Send,
        run: impl FnOnce() -> T,
    ) -> T {
        struct Done<'a>(&'a Watch);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.lock().ended = Some(self.0.start.elapsed());
                self.0.wake.notify_all();
            }
        }
        std::thread::scope(|scope| {
            // Without a thread the turn still has its time limit.
            let _ = std::thread::Builder::new()
                .name("orch-collector".into())
                .spawn_scoped(scope, || self.collect(pace, &mut snapshot));
            let _done = Done(self);
            run()
        })
    }

    fn collect(&self, pace: Pace, snapshot: &mut impl FnMut() -> Result<String, Failure>) {
        let mut next = pace.every;
        let mut state = self.lock();
        while state.ended.is_none() && !state.rules.ends() {
            let now = self.start.elapsed();
            if now >= next || state.rules.wants_snapshot() {
                next = now + pace.every;
                let leader = state.leader;
                drop(state);
                let busy = leader.is_some_and(busy);
                let tree = snapshot();
                state = self.lock();
                // Meanwhile the CLI ended by itself, and no rule ends it any more.
                if state.ended.is_some() {
                    break;
                }
                if busy {
                    state.rules.active(now);
                }
                match tree {
                    Ok(tree) => state.rules.snapshot(&tree, now),
                    Err(e) => state.rules.unread(matches!(e, Failure::Task), now),
                }
            }
            // Without its events a turn would always look stalled.
            if state.stop.is_some() {
                state.rules.tick(self.start.elapsed());
            }
            if state.rules.ends() {
                break;
            }
            state = self
                .wake
                .wait_timeout(state, pace.tick)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        end(state);
    }
}

/// Ends the turn of a hit rule, or a CLI that stays after its result, without holding the
/// lock while it does.
fn end(mut state: MutexGuard<'_, State>) {
    if state.ended.is_some() || !state.rules.ends() {
        return;
    }
    let stop = state.stop.take();
    drop(state);
    if let Some(stop) = stop {
        stop();
    }
}

/// Whether the worker's processes use the CPU now. Unknown counts as no.
fn busy(leader: u32) -> bool {
    let Ok(table) = crate::peercheck::run_ps(&["/bin/ps", "-A", "-o", "pid=,ppid=,pgid=,pcpu="])
    else {
        return false;
    };
    percent(&table, leader) >= BUSY_PERCENT
}

/// The summed %CPU of the leader's group and of everything started from it: a tool may run
/// in a group of its own. One whose parents in between have ended is not found.
fn percent(table: &str, leader: u32) -> f64 {
    let rows: Vec<_> = table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let mut id = || fields.next()?.parse::<u32>().ok();
            let (pid, parent, group) = (id()?, id()?, id()?);
            Some((pid, parent, group, fields.next()?.parse::<f64>().ok()?))
        })
        .collect();
    let mut ours: HashSet<u32> = rows
        .iter()
        .filter(|(pid, _, group, _)| *pid == leader || *group == leader)
        .map(|(pid, ..)| *pid)
        .collect();
    // A child may stand before its parent, so until a pass finds nothing new.
    let mut found = 0;
    while found != ours.len() {
        found = ours.len();
        for (pid, parent, ..) in &rows {
            if ours.contains(parent) {
                ours.insert(*pid);
            }
        }
    }
    rows.iter()
        .filter(|(pid, ..)| ours.contains(pid))
        .map(|(.., used)| used)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const HOUR: Duration = Duration::from_secs(3600);

    fn minutes(n: u64) -> Duration {
        MINUTE * u32::try_from(n).unwrap()
    }

    fn call(id: &str, name: &str, input: &str) -> Event {
        Event::new(
            "claude",
            EventBody::ToolUse(ToolUse {
                id: Some(id.into()),
                name: name.into(),
                input: json!({"command":input}),
            }),
        )
    }

    fn failed(id: &str, text: &str) -> Event {
        Event::new(
            "claude",
            EventBody::ToolResult(ToolResult {
                tool_use_id: Some(id.into()),
                is_error: true,
            }),
        )
        .with_raw(json!({"message":{"content":[
            {"type":"tool_result","tool_use_id":id,"is_error":true,"content":text}
        ]}}))
    }

    fn result() -> Event {
        Event::new("claude", EventBody::Result(Default::default()))
    }

    fn done(id: &str) -> Event {
        Event::new(
            "claude",
            EventBody::ToolResult(ToolResult {
                tool_use_id: Some(id.into()),
                is_error: false,
            }),
        )
    }

    #[test]
    fn ten_quiet_minutes_are_a_stall_and_output_changes_or_cpu_use_are_not() {
        let wake: [fn(&mut Rules, Duration); 3] = [
            |r, at| r.event(&Event::new("claude", EventBody::Unknown), at),
            |r, at| r.snapshot("next", at),
            |r, at| r.active(at),
        ];
        for wake in wake {
            let mut rules = Rules::new("start", HOUR);
            for minute in 1..=9 {
                rules.snapshot("start", minutes(minute));
                rules.tick(minutes(minute));
            }
            assert_eq!(rules.hit, None);
            wake(&mut rules, minutes(9));
            rules.tick(minutes(18));
            assert_eq!(rules.hit, None);
            rules.tick(minutes(19));
            assert_eq!(rules.hit, Some(Hit::Stall { minutes: 10 }));
        }
    }

    #[test]
    fn a_call_without_a_result_waits_half_an_hour_or_four_fifths_of_the_limit() {
        for (limit, wait) in [(30, 30), (60, 48)] {
            let mut rules = Rules::new("start", minutes(limit));
            rules.event(&call("a", "Bash", "sleep"), minutes(1));
            rules.active(minutes(wait));
            rules.tick(minutes(wait));
            assert_eq!(rules.hit, None, "{limit}");
            let mut answered = Rules::new("start", minutes(limit));
            answered.event(&call("a", "Bash", "sleep"), minutes(1));
            answered.event(&done("a"), minutes(wait));
            answered.tick(minutes(wait + 1));
            assert_eq!(answered.hit, None);
            rules.tick(minutes(wait + 1));
            let minutes = wait;
            let tool = "Bash".into();
            assert_eq!(rules.hit, Some(Hit::NoResult { tool, minutes }));
        }
    }

    #[test]
    fn eight_equal_calls_need_a_later_snapshot_of_the_same_tree() {
        let at = |s| Duration::from_secs(s);
        let mut rules = Rules::new("start", HOUR);
        for n in 1..=7 {
            rules.event(&call(&n.to_string(), "Bash", "make"), at(n));
        }
        // The same call again at another state is no new call.
        rules.event(&call("7", "Bash", "make"), at(7));
        assert!(!rules.wants_snapshot());
        rules.snapshot("start", at(7));
        rules.event(&call("8", "Bash", "make"), at(8));
        assert!(rules.wants_snapshot() && rules.hit.is_none());
        rules.snapshot("changed", at(8));
        assert!(!rules.wants_snapshot() && rules.hit.is_none());
        for n in 9..=16 {
            rules.event(&call(&n.to_string(), "Bash", "make"), at(n));
        }
        // Read before the eighth call: it cannot show what that call did.
        rules.snapshot("changed", at(15));
        assert!(rules.wants_snapshot() && rules.hit.is_none());
        rules.snapshot("changed", at(16));
        let hit = rules.hit.unwrap();
        assert_eq!(
            hit.reason(),
            "stopped as a loop: the same tool call 8 times in a row with no file change (Bash)"
        );
    }

    #[test]
    fn another_call_between_starts_the_row_again() {
        let mut rules = Rules::new("start", HOUR);
        for n in 0..20 {
            let input = if n % 7 == 6 { "test" } else { "make" };
            rules.event(&call(&n.to_string(), "Bash", input), Duration::ZERO);
        }
        assert!(!rules.wants_snapshot());
    }

    #[test]
    fn the_same_error_three_times_ends_a_turn_that_changed_nothing() {
        let mut rules = Rules::new("start", HOUR);
        let fail = |rules: &mut Rules, n: u64, text: &str| {
            let id = n.to_string();
            rules.event(&call(&id, "Bash", "make"), Duration::from_secs(n));
            rules.event(&failed(&id, text), Duration::from_secs(n));
        };
        fail(&mut rules, 1, "line 12: failed in 0.3s");
        fail(&mut rules, 2, "another error");
        fail(&mut rules, 3, "line 7:  failed in 11.25s");
        assert!(!rules.wants_snapshot());
        rules.snapshot("edited", Duration::from_secs(3));
        fail(&mut rules, 4, "line 1: failed in 1.0s");
        fail(&mut rules, 5, "line 1: failed in 1.0s");
        assert!(!rules.wants_snapshot());
        fail(&mut rules, 6, "line 9: failed in 2.0s");
        assert!(rules.wants_snapshot());
        rules.snapshot("edited", Duration::from_secs(6));
        let tool = "Bash".into();
        assert_eq!(rules.hit, Some(Hit::SameError { tool, times: 3 }));
    }

    #[test]
    fn an_error_is_read_from_each_vendors_object() {
        let key = |raw| error_key(Some(&raw), Some("a")).unwrap();
        let claude = |text| json!({"content":[{"tool_use_id":"b","content":"x"},{"tool_use_id":"a","content":text}]});
        assert_eq!(key(claude("boom 1")), key(claude("boom  22")));
        assert_ne!(key(claude("boom")), key(claude("bang")));
        let agy = |text| json!({"step_update":{"tool_info":{"id":"a","error":text}}});
        assert_eq!(key(agy("boom")), key(claude("boom")));
        let codex = |text| json!({"item":{"id":"a","aggregated_output":text,"exit_code":1}});
        assert_eq!(key(codex("boom")), key(claude("boom")));
    }

    #[test]
    fn more_calls_than_the_cap_are_a_runaway() {
        assert_eq!(call_cap(minutes(10)), 500);
        assert_eq!(call_cap(minutes(45)), 540);
        let mut rules = Rules::new("start", minutes(10));
        for n in 0..500 {
            rules.event(
                &call(&n.to_string(), "Read", &n.to_string()),
                Duration::ZERO,
            );
        }
        assert_eq!(rules.hit, None);
        rules.event(&call("last", "Read", "last"), Duration::ZERO);
        assert_eq!(rules.hit, Some(Hit::Calls { cap: 500 }));
    }

    #[test]
    fn nothing_waits_for_a_result_after_the_turns_own() {
        let mut rules = Rules::new("start", minutes(10));
        rules.event(&call("a", "Bash", "sleep"), Duration::ZERO);
        rules.event(&result(), Duration::ZERO);
        rules.active(minutes(40));
        rules.tick(minutes(40));
        assert_eq!(rules.hit, None);
    }

    #[test]
    fn the_collector_snapshots_on_time_and_ends_the_turn_once() {
        static STOPS: AtomicUsize = AtomicUsize::new(0);
        let watch = Watch::new("start", HOUR);
        let pace = Pace {
            tick: Duration::from_millis(5),
            every: Duration::from_millis(20),
        };
        let taken = AtomicUsize::new(0);
        let (stopped, stop) = std::sync::mpsc::channel();
        watch.on_hit(move || {
            STOPS.fetch_add(1, Ordering::Relaxed);
            stopped.send(()).unwrap();
        });
        let snapshot = || {
            taken.fetch_add(1, Ordering::Relaxed);
            Ok("start".to_owned())
        };
        watch.during_at(pace, snapshot, || {
            while taken.load(Ordering::Relaxed) < 3 {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(watch.failure().is_none() && watch.judge(Ok(())).is_ok());
            for n in 0..8 {
                watch.heard(&[call(&n.to_string(), "Bash", "make")]);
            }
            stop.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        assert_eq!(STOPS.load(Ordering::Relaxed), 1);
        assert!(matches!(watch.judge(Ok(())), Err(Failure::Task)));
        assert!(watch.failure().unwrap().contains("8 times"));
    }

    #[test]
    fn a_rule_wakes_the_collector_before_its_minute() {
        let watch = Watch::new("start", HOUR);
        let (stopped, stop) = std::sync::mpsc::channel();
        watch.on_hit(move || stopped.send(()).unwrap());
        watch.during(
            || Ok("start".to_owned()),
            || {
                for n in 0..8 {
                    watch.heard(&[call(&n.to_string(), "Bash", "make")]);
                }
                stop.recv_timeout(Duration::from_secs(10)).unwrap();
            },
        );
    }

    #[test]
    fn a_worktree_that_cannot_be_read_now_is_read_again_only_at_its_time() {
        let watch = Watch::new("start", HOUR);
        let pace = Pace {
            tick: Duration::from_millis(1),
            every: HOUR,
        };
        let reads = AtomicUsize::new(0);
        let unread = || {
            reads.fetch_add(1, Ordering::Relaxed);
            Err(Failure::Infra(WorkerFailure::Snapshot))
        };
        watch.during_at(pace, unread, || {
            for n in 0..8 {
                watch.heard(&[call(&n.to_string(), "Bash", "make")]);
            }
            while reads.load(Ordering::Relaxed) == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            // Many ticks of the collector.
            std::thread::sleep(Duration::from_millis(200));
        });
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        // Nobody knows whether the files moved.
        assert_eq!(watch.failure(), None);
    }

    #[test]
    fn equal_calls_end_the_turn_once_the_worktree_stays_refused_and_equal_errors_do_not() {
        let mut rules = Rules::new("start", HOUR);
        for n in 0..3 {
            let id = n.to_string();
            rules.event(&call(&id, "Bash", "make"), Duration::ZERO);
            rules.event(&failed(&id, "no rule"), Duration::ZERO);
        }
        assert!(rules.wants_snapshot());
        rules.unread(true, Duration::from_secs(1));
        assert!(!rules.wants_snapshot());
        assert_eq!(rules.hit, None);
        for n in 3..8 {
            let at = Duration::from_secs(2);
            rules.event(&call(&n.to_string(), "Bash", "make"), at);
        }
        assert!(rules.wants_snapshot());
        for minute in 1..=10 {
            rules.unread(true, minutes(minute));
            assert_eq!(rules.hit, None);
        }
        rules.unread(false, minutes(11));
        assert_eq!(rules.hit, None);
        rules.unread(true, minutes(12));
        let tool = "Bash".into();
        assert_eq!(rules.hit, Some(Hit::Uncollected { tool, times: 8 }));
    }

    #[test]
    fn a_worker_that_polls_a_build_goes_on_once_its_large_file_is_gone() {
        let mut rules = Rules::new("start", HOUR);
        for n in 1..=8 {
            rules.event(&call(&n.to_string(), "Bash", "tail build.log"), minutes(n));
            rules.unread(true, minutes(n));
        }
        assert_eq!(rules.hit, None);
        // The log has grown.
        rules.snapshot("built", minutes(9));
        for n in 9..16 {
            rules.event(&call(&n.to_string(), "Bash", "tail build.log"), minutes(n));
        }
        rules.unread(true, minutes(30));
        assert_eq!(rules.hit, None);
    }

    #[test]
    fn a_cut_turn_counts_against_the_task_only_after_its_first_call() {
        use WorkerFailure::{LoginRequired, Timeout, Transient};
        let infra = |reason| Err::<(), _>(Failure::Infra(reason));
        let is = |ended: Result<(), Failure>, want| matches!(ended, Err(Failure::Infra(got)) if got == want);
        let watch = Watch::new("start", HOUR);
        assert!(is(watch.judge(infra(Transient)), Transient));
        assert!(is(watch.judge(infra(Timeout)), Timeout));
        let stall = Hit::Stall { minutes: 10 };
        watch.lock().rules.hit(stall);
        assert!(is(watch.judge(infra(Transient)), Timeout));
        assert!(is(watch.judge(infra(LoginRequired)), LoginRequired));
        watch.lock().rules.calls = 1;
        for ended in [Ok(()), Err(Failure::Task), infra(Transient), infra(Timeout)] {
            assert!(matches!(watch.judge(ended), Err(Failure::Task)));
        }
        assert!(is(watch.judge(infra(LoginRequired)), LoginRequired));
        // A time limit without a rule: the same split.
        let watch = Watch::new("start", HOUR);
        watch.lock().rules.calls = 1;
        assert!(matches!(watch.judge(infra(Timeout)), Err(Failure::Task)));
    }

    #[test]
    fn only_the_time_limit_itself_says_that_a_turn_ran_out_of_time() {
        let watch = Watch::new("start", HOUR);
        watch.lock().rules.calls = 1;
        watch.lock().ended = Some(HOUR - Duration::from_secs(1));
        assert!(!watch.timed_out());
        watch.lock().ended = Some(HOUR);
        assert!(watch.timed_out());
        assert!(watch.failure().unwrap().starts_with("time limit of 60 "));
        // As many calls as the cap allows are no runaway, whatever ended the turn.
        let cap = watch.lock().rules.cap;
        watch.lock().rules.calls = cap;
        assert!(watch.timed_out());
        assert!(watch.failure().unwrap().starts_with("time limit of 60 "));
        watch.lock().ended = None;
        assert_eq!(watch.failure(), None);
        watch.lock().ended = Some(HOUR);
        watch.lock().rules.hit(Hit::Stall { minutes: 10 });
        assert!(!watch.timed_out());
    }

    #[test]
    fn a_turn_that_gave_its_result_is_not_a_loop_any_more() {
        let mut rules = Rules::new("start", HOUR);
        for n in 1..=8 {
            rules.event(&call(&n.to_string(), "Bash", "make"), Duration::ZERO);
            rules.event(&failed(&n.to_string(), "boom"), Duration::ZERO);
        }
        assert!(rules.wants_snapshot());
        rules.event(&result(), Duration::ZERO);
        assert!(!rules.wants_snapshot());
        rules.snapshot("start", Duration::from_secs(1));
        assert_eq!(rules.hit, None);
    }

    #[test]
    fn a_cli_that_stays_after_the_result_is_ended_and_the_result_stands() {
        let watch = Watch::new("start", HOUR);
        let (stopped, stop) = std::sync::mpsc::channel();
        watch.on_hit(move || stopped.send(()).unwrap());
        watch.heard(&[call("a", "Bash", "make"), result()]);
        let tick = |quiet| {
            let mut state = watch.lock();
            let now = state.rules.active + minutes(quiet);
            state.rules.tick(now);
            end(state);
        };
        tick(9);
        assert!(stop.try_recv().is_err());
        tick(10);
        assert!(stop.try_recv().is_ok());
        assert!(watch.judge(Ok(())).is_ok() && watch.failure().is_none());
        // A turn that went on after its result can stall like any other.
        let mut rules = Rules::new("start", HOUR);
        rules.event(&result(), Duration::ZERO);
        rules.event(&call("b", "Bash", "make"), Duration::ZERO);
        rules.tick(minutes(10));
        assert_eq!(rules.hit, Some(Hit::Stall { minutes: 10 }));
    }

    /// The collector was still reading the worktree when the CLI had ended by itself.
    #[test]
    fn a_snapshot_that_is_ready_after_the_turn_ends_nothing() {
        let watch = Watch::new("start", HOUR);
        let (reading, read) = std::sync::mpsc::channel();
        let snapshot = || {
            reading.send(()).unwrap();
            while watch.lock().ended.is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok("start".to_owned())
        };
        let ended = watch.during(snapshot, || {
            for n in 0..8 {
                watch.heard(&[call(&n.to_string(), "Bash", "make")]);
            }
            read.recv_timeout(Duration::from_secs(10)).unwrap();
            Ok(())
        });
        assert!(watch.judge(ended).is_ok());
        assert_eq!(watch.failure(), None);
    }

    #[test]
    fn errors_whose_text_is_not_known_are_not_the_same_error() {
        let mut rules = Rules::new("start", HOUR);
        for n in 1..=5 {
            let id = n.to_string();
            rules.event(&call(&id, "Bash", "make"), Duration::ZERO);
            let mut failed = failed(&id, "");
            failed.raw = None;
            rules.event(&failed, Duration::ZERO);
        }
        assert!(!rules.wants_snapshot());
        // An error that is known to say nothing is one.
        for n in 6..=7 {
            let id = n.to_string();
            rules.event(&call(&id, "Bash", "test"), Duration::ZERO);
            rules.event(&failed(&id, ""), Duration::ZERO);
        }
        assert!(!rules.wants_snapshot());
        rules.event(&call("8", "Bash", "test"), Duration::ZERO);
        rules.event(&failed("8", ""), Duration::ZERO);
        assert!(rules.wants_snapshot());
    }

    #[test]
    fn cpu_use_is_the_sum_of_the_workers_group_and_of_all_it_started() {
        // pid, parent, group, %CPU. A child may stand before its parent.
        let table = " 32 31 31 3.0\n 10 1 10 4.5\n 11 10 10 7.0\nbad\n 77 1 77 99.0\n \
                     31 11 31 20.0\n 12 1 10 0.5\n 40 12 40 1.0\n";
        assert_eq!(percent(table, 10), 36.0);
        assert_eq!(percent(table, 31), 23.0);
        assert_eq!(percent(table, 99), 0.0);
    }

    /// A shell with job control gives a tool a group of its own, and the CLI only waits.
    #[test]
    fn a_tool_in_a_group_of_its_own_counts_as_the_workers() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        let mut shell = std::process::Command::new("/bin/bash")
            .args(["-c", "set -m; while :; do :; done & echo $!; wait"])
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(shell.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let tool: libc::pid_t = line.trim().parse().unwrap();
        // SAFETY: getpgid and kill take ids of processes this test started and still holds.
        let own_group = unsafe { libc::getpgid(tool) } == tool;
        let until = Instant::now() + Duration::from_secs(30);
        let mut seen = false;
        while !seen && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(200));
            seen = busy(shell.id());
        }
        unsafe { libc::kill(tool, libc::SIGKILL) };
        shell.wait().unwrap();
        assert!(own_group && seen);
    }
}
