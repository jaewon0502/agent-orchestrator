//! The commands of DESIGN.md §19.3 for scripts, tests and a terminal without the screen. They
//! show what the screens show and send what the screens send, by the same client and with the
//! same confirmation: one that needs a person's word gets it at a terminal or not at all.
//! Text of the manager is drawn as [`DisplayText`] leaves it, which no terminal acts on.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{ClientError, intent};
use orch_contract::ids::{Kind, parse_id};
use orch_contract::{
    ActionParams, CardState, DisplayText, EventPage, EventRow, GoalRow, RawLogPage, Snapshot,
    TodoItem, TodoKind,
};
use orch_engine::manager::install;
use orch_engine::uxview::peek::valid_raw_log_page;
use serde_json::{Value, json};

use crate::entry::{agreed, worded};
use crate::light::{self, Msg, Reply, exit_code, line, locale, plain, say, why};

/// The first words of the commands of §19.3 that this file or a later version runs. Another form
/// of one is a mistake, never a goal: a sentence that starts with one goes in quotes.
const WORDS: [&str; 22] = [
    "approve",
    "artifact",
    "card",
    "decision",
    "events",
    "goal",
    "host",
    "inbox",
    "init",
    "log",
    "offering",
    "policy",
    "reject",
    "resolve-unknown",
    "say",
    "start",
    "tmux",
    "top",
    "undo",
    "unhold",
    "veto",
    "watch",
];

/// What `--level` takes: that level and those above it.
const LEVELS: [&str; 2] = ["warn", "high"];

/// How often `orch events -f` looks for new events, as the screens do.
const EVERY: Duration = Duration::from_secs(2);

/// How long a manager gets to read changed control files. One with nothing to do looks at them
/// every second.
const LOOKS: Duration = Duration::from_secs(5);

/// Whether `args` are a command of [`WORDS`] or a mistake in one. What reads as an action that a
/// sentence can name, as `orch unhold L42` does, stays a sentence (§18.1).
pub(crate) fn takes(args: &[OsString]) -> bool {
    let words: Vec<_> = args.iter().map(|w| w.to_str().unwrap_or("")).collect();
    WORDS.contains(&words[0]) && intent::read(&words.join(" ")).is_none()
}

pub(crate) fn run(words: &[OsString]) -> Reply {
    let words: Vec<_> = words.iter().map(|w| w.to_str().unwrap_or("")).collect();
    let is = |kind, id| parse_id(id, Some(kind)).is_ok();
    match words[..] {
        ["goal", "list"] => goals(false),
        ["goal", "list", "--json"] => goals(true),
        ["goal", "show", id] if is(Kind::Goal, id) => goal(id, false),
        ["goal", "show", id, "--json"] if is(Kind::Goal, id) => goal(id, true),
        ["goal", "cancel", id] if is(Kind::Goal, id) => {
            send(ActionParams::GoalCancel { goal_id: id.into() })
        }
        ["offering", "enable", id] if !id.is_empty() => send(ActionParams::OfferingEnable {
            offering_id: id.into(),
        }),
        ["offering", "disable", id] if !id.is_empty() => send(ActionParams::OfferingDisable {
            offering_id: id.into(),
        }),
        ["events", ref options @ ..] => events(options).unwrap_or_else(|| mistaken("events")),
        ["log", "attempt", id] if is(Kind::Attempt, id) => log(id),
        ["policy", "diff"] => diff(),
        ["policy", "apply"] => apply(),
        _ => mistaken(words[0]),
    }
}

fn mistaken(word: &str) -> Reply {
    Reply::err(2, line(locale(), Msg::ScriptForm, &[("word", word)]))
}

fn send(params: ActionParams) -> Reply {
    light::act(params, None, agreed)
}

/// The answer to a command that shows something and got nothing.
fn unread(error: &ClientError) -> Reply {
    let l = locale();
    let said = match error {
        // Without a terminal of a person only the snapshot is shown (§2.1).
        ClientError::Protocol(_) => line(l, Msg::ReadAtTerminal, &[]),
        error => line(l, Msg::ReadFailed, &[("why", &say(l, why(error), &[]))]),
    };
    Reply::err(exit_code(error), said)
}

fn board() -> Result<Snapshot, Reply> {
    orch_client::state_root()
        .and_then(|root| orch_client::query(&root, "snapshot", &json!({})))
        .map_err(|e| unread(&e))
}

/// `text`, on one line.
fn short(text: &DisplayText) -> String {
    let more = if text.truncated { "\u{2026}" } else { "" };
    text.text.replace('\n', " ") + more
}

/// The contract's name of a state or a level.
fn wire(name: Value) -> String {
    name.as_str().unwrap_or("?").to_owned()
}

fn goal_row(goal: &GoalRow) -> String {
    let [merged, total] = [goal.cards_merged, goal.cards_total].map(|n| n.to_string());
    let args = [
        ("goal", plain(&goal.goal_id)),
        ("phase", goal.phase.as_str()),
        ("merged", &merged),
        ("total", &total),
        ("title", &short(&goal.title)),
    ];
    line(locale(), Msg::GoalRow, &args)
}

fn goals(json: bool) -> Reply {
    let view = match board() {
        Ok(view) => view,
        Err(reply) => return reply,
    };
    if json {
        let doc = json!({
            "contract_version": view.contract_version, "at": view.at, "goals": view.goals,
        });
        return Reply::out(0, format!("{doc}\n"));
    }
    let count = view.goals.len().to_string();
    let head = line(locale(), Msg::SummaryGoals, &[("count", &count)]);
    Reply::out(
        0,
        head + &view.goals.iter().map(goal_row).collect::<String>(),
    )
}

fn goal(id: &str, json: bool) -> Reply {
    let mut view = match board() {
        Ok(view) => view,
        Err(reply) => return reply,
    };
    let Some(goal) = view.goals.iter().find(|g| g.goal_id == id) else {
        return Reply::err(1, line(locale(), Msg::GoalUnknown, &[("goal", id)]));
    };
    view.cards.retain(|c| c.goal_id == id);
    if json {
        let doc = json!({
            "contract_version": view.contract_version, "at": view.at, "goal": goal,
            "cards": view.cards,
        });
        return Reply::out(0, format!("{doc}\n"));
    }
    let mut out = goal_row(goal);
    for card in &view.cards {
        let (id, state) = (plain(&card.card_id), wire(json!(card.state)));
        out += &format!("  {id} {state}  {}\n", short(&card.title));
    }
    // The snapshot has no cancelled card, and of the merged ones only the latest.
    let shown = |merged: bool| {
        let cards = view.cards.iter();
        let count = cards.filter(|c| (c.state == CardState::Merged) == merged);
        i64::try_from(count.count()).unwrap_or(i64::MAX)
    };
    let merged = goal.cards_merged - shown(true);
    let cancelled = goal.cards_total - goal.cards_merged - shown(false);
    if merged + cancelled > 0 {
        let [merged, cancelled] = [merged, cancelled].map(|n| n.to_string());
        let args = [("merged", &*merged), ("cancelled", &*cancelled)];
        out += &line(locale(), Msg::GoalLeftOut, &args);
    }
    Reply::out(0, out)
}

/// The events after `last`, or the newest page without it, oldest first. `ask` gets the page
/// before a place in the log.
fn newer(
    last: Option<i64>,
    ask: impl Fn(Option<i64>) -> Result<EventPage, ClientError>,
) -> Result<Vec<EventRow>, ClientError> {
    let EventPage {
        mut rows,
        mut before,
    } = ask(None)?;
    let Some(last) = last else {
        return Ok(rows);
    };
    while before.is_some() && rows.first().is_some_and(|row| row.n > last) {
        let page = ask(before)?;
        rows.splice(0..0, page.rows);
        before = page.before;
    }
    rows.retain(|row| row.n > last);
    Ok(rows)
}

/// Whether `page` is one before the place `before` in the log, and names a place before itself for
/// the next one (§27.10). Another page would come twice, or be asked for without end.
fn follows(page: &EventPage, before: Option<i64>) -> bool {
    let (first, last) = (page.rows.first(), page.rows.last());
    page.rows.is_sorted_by(|a, b| a.n < b.n)
        && before.is_none_or(|before| last.is_none_or(|row| row.n < before))
        && page
            .before
            .is_none_or(|next| first.is_some_and(|row| next <= row.n))
}

/// `orch events [-f] [--level warn|high] [--json]`. `None` for any other form.
fn events(options: &[&str]) -> Option<Reply> {
    let (mut follow, mut json, mut args) = (false, false, json!({}));
    let mut options = options.iter();
    while let Some(option) = options.next() {
        match *option {
            "-f" => follow = true,
            "--json" => json = true,
            "--level" => args["level"] = json!(options.next().filter(|l| LEVELS.contains(l))?),
            _ => return None,
        }
    }
    let ask = |before: Option<i64>| {
        let mut args = args.clone();
        if let Some(before) = before {
            args["before"] = json!(before);
        }
        let page: EventPage = orch_client::state_root()
            .and_then(|root| orch_client::query(&root, "events", &args))?;
        if follows(&page, before) {
            Ok(page)
        } else {
            Err(ClientError::Protocol("another event page".into()))
        }
    };
    let mut last = None;
    loop {
        let rows = match newer(last, ask) {
            Ok(rows) => {
                last = rows.last().map(|row| row.n).or(last).or(Some(0));
                rows
            }
            Err(e) if follow && e.is_busy() => Vec::new(),
            Err(e) => return Some(unread(&e)),
        };
        let shown = if json { event_json } else { event_row };
        let out: String = rows.iter().map(shown).collect();
        if !follow {
            return Some(Reply::out(0, out));
        }
        let mut to = std::io::stdout();
        if to.write_all(out.as_bytes()).is_err() || to.flush().is_err() || left(&to) {
            return Some(Reply::out(0, String::new()));
        }
        thread::sleep(EVERY);
    }
}

/// Whether nobody reads `to` any more, which a write of nothing does not tell.
fn left(to: &std::io::Stdout) -> bool {
    let mut pipe = libc::pollfd {
        fd: to.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one pollfd that lives over the call.
    unsafe { libc::poll(&raw mut pipe, 1, 0) };
    pipe.revents & (libc::POLLHUP | libc::POLLERR) != 0
}

fn event_json(row: &EventRow) -> String {
    json!(row).to_string() + "\n"
}

fn event_row(row: &EventRow) -> String {
    // The text names a card and what is below it, never the goal.
    let goal = row.targets.iter().find(|t| t.kind == Kind::Goal);
    let goal = goal.map_or_else(String::new, |t| format!("{} ", t.id));
    let (at, level, kind) = (clock(row.at), wire(json!(row.level)), plain(&row.kind));
    format!("{at}  {level}  {kind}  {goal}{}\n", short(&row.text))
}

/// `at` on this machine's clock.
fn clock(at: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let t = at.floor() as libc::time_t;
    // SAFETY: `tm` is a plain C struct that `localtime_r` fills; an all-zero one is valid.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live locals; `localtime_r` keeps neither.
    unsafe { libc::localtime_r(&raw const t, &raw mut tm) };
    let (month, day) = (tm.tm_mon + 1, tm.tm_mday);
    let (hour, min, sec) = (tm.tm_hour, tm.tm_min, tm.tm_sec);
    format!("{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}")
}

/// `orch log attempt <id>`: every page the manager still has. Nothing is printed when one is not
/// the page of this attempt that was asked for, as the screens do (§27.10).
fn log(attempt: &str) -> Reply {
    let mut out = String::new();
    let mut page = 0;
    loop {
        let args = json!({"attempt_id": attempt, "page": page});
        let log: Result<RawLogPage, _> =
            orch_client::state_root().and_then(|root| orch_client::query(&root, "raw_log", &args));
        let log = match log {
            Ok(log)
                if log.attempt_id == attempt && log.page == page && valid_raw_log_page(&log) =>
            {
                log
            }
            Ok(_) => return unread(&ClientError::Protocol("another log page".into())),
            Err(ClientError::UnknownQuery(_)) => {
                let args = [("attempt", attempt)];
                return Reply::err(1, line(locale(), Msg::LogGone, &args));
            }
            Err(e) => return unread(&e),
        };
        for text in &log.lines {
            out += &(short(text) + "\n");
        }
        page += 1;
        if page >= log.pages {
            return Reply::out(0, out);
        }
    }
}

/// The row of the changed control files that wait for the person (§27.4), if any, once it tells of
/// the files as they are now.
fn waiting() -> Result<Option<TodoItem>, Reply> {
    let deadline = Instant::now() + LOOKS;
    loop {
        let mut rows = board()?.todo.decide_now.into_iter();
        let row = rows.find(|r| r.kind == TodoKind::ControlApply);
        let behind = crate::place()
            .is_ok_and(|at| !install::shows_control(&at.paths, &at.control, row.as_ref()));
        if !behind {
            return Ok(row);
        }
        if Instant::now() >= deadline {
            return Err(Reply::err(1, line(locale(), Msg::PolicyUnread, &[])));
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// That row with what the files change, whole if it can be read. `Err` says that nothing waits, or
/// why the files cannot be applied.
fn changed() -> Result<(TodoItem, DisplayText), Reply> {
    let l = locale();
    let Some(row) = waiting()? else {
        return Err(Reply::out(0, line(l, Msg::PolicySame, &[])));
    };
    if let Some(problems) = &row.violations {
        let mut said = worded(&row.title) + "\n";
        for problem in problems {
            said += &format!("  {}", worded(&problem.message));
            // Empty for the whole file, else a key or "line 5".
            let field = problem.field_path.replace(char::is_control, "");
            if !field.is_empty() {
                said += &format!(" \u{b7} {field}");
            }
            said.push('\n');
        }
        return Err(Reply::err(1, said));
    }
    let Some(mut changes) = row.detail.clone() else {
        return Err(Reply::err(1, line(l, Msg::PolicyNoPlan, &[])));
    };
    if changes.truncated
        && let (Ok(at), Some(plan)) = (crate::place(), &row.control_apply)
        && let Some(whole) = install::control_changes(&at.paths, &at.control, &plan.plan_hash)
    {
        changes = whole;
    }
    Ok((row, changes))
}

fn diff() -> Reply {
    let (_, changes) = match changed() {
        Ok(found) => found,
        Err(reply) => return reply,
    };
    let more = if changes.truncated { "\u{2026}" } else { "" };
    Reply::out(0, format!("{}{more}\n", changes.text))
}

fn apply() -> Reply {
    let (row, changes) = match changed() {
        Ok(found) => found,
        Err(reply) => return reply,
    };
    // A manager of another version sends no hash: its changes are only shown (§27.4).
    let Some(plan) = &row.control_apply else {
        return Reply::err(1, line(locale(), Msg::PolicyNoPlan, &[]));
    };
    // The hash names all of the changes, so a yes to some of them is none (§27.4).
    if changes.truncated {
        return Reply::err(1, line(locale(), Msg::PolicyCut, &[]));
    }
    let plan_hash = plan.plan_hash.clone();
    light::act(
        ActionParams::ControlApply { plan_hash },
        Some(&row),
        |asked| agreed(&format!("{}\n{asked}", changes.text)),
    )
}
