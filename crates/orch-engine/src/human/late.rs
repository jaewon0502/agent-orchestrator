//! What the manager writes to its log about people it kept waiting: a connection it did not
//! serve or served late, a slow look at who connected, and an action it did not start on or
//! answer in time. The lines hold numbers and names from
//! this program alone, never text of a person or a worker, a path or a token.

use std::collections::VecDeque;
use std::io::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use orch_contract::ActionKind;

/// A look at who connected, or a wait for a thread, longer than this is written down.
const SLOW: Duration = Duration::from_secs(1);
/// The same kind of line is written at most this often, but for one that is [`WORSE`].
const EVERY: Duration = Duration::from_secs(60);
/// A wait this much longer than the last one written down is written down at once.
const WORSE: Duration = Duration::from_millis(500);
/// A part of a step shorter than this is not remembered.
const SHORT: Duration = Duration::from_millis(50);
/// How long a part is remembered after its end: longer than an action waits to be started on.
const KEPT: Duration = Duration::from_secs(10);

/// Writes `line` to the log, with the time.
pub(crate) fn write(line: &str) {
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // Not `eprintln`, which panics when the disk is full.
    let _ = std::io::stderr().write_all(format!("{at} {line}\n").as_bytes());
}

/// The line about a look at who connected that took `took`, `table` of it for the process
/// table: `ps` and the reading of what it printed.
pub(crate) fn slow_check(took: Duration, table: Duration) -> Option<String> {
    (took > SLOW).then(|| {
        format!(
            "human socket: the look at who connected took {:.1} s, {:.1} s of it for ps and \
             reading its output",
            took.as_secs_f64(),
            table.as_secs_f64()
        )
    })
}

/// The line about a connection that waited `took` for its thread to run.
pub(crate) fn slow_start(took: Duration) -> Option<String> {
    (took > SLOW).then(|| {
        format!(
            "human socket: a connection waited {:.1} s for its thread to run",
            took.as_secs_f64()
        )
    })
}

/// The line about an action that the manager did not start on within `wait`, having been
/// longest at `part` meanwhile, for `there`.
pub(crate) fn withdrawn(
    kind: ActionKind,
    wait: Duration,
    (part, there): (&'static str, Duration),
) -> String {
    format!(
        "human socket: {} was not started within {:.1} s: the manager was longest at {part} \
         for {:.1} s",
        kind.as_str(),
        wait.as_secs_f64(),
        there.as_secs_f64()
    )
}

/// As [`withdrawn`], for an action that the manager did carry out, but answered only after
/// `took`, when its client no longer waited.
pub(crate) fn answered_late(
    kind: ActionKind,
    took: Duration,
    (part, there): (&'static str, Duration),
) -> String {
    format!(
        "human socket: {} was answered only after {:.1} s: the manager was longest at {part} \
         for {:.1} s",
        kind.as_str(),
        took.as_secs_f64(),
        there.as_secs_f64()
    )
}

/// Lets one line of a kind through every [`EVERY`], and counts the others. One about a much
/// longer wait than the last goes through at once: it is the one that explains a failure.
#[derive(Default)]
pub(crate) struct Seldom(Mutex<(Option<(Instant, Duration)>, u64)>);

impl Seldom {
    /// `line`, about a wait of `took`, when one may be written at `now`, with how many were
    /// left out before it.
    pub(crate) fn pass(&self, now: Instant, took: Duration, line: String) -> Option<String> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (last, left_out) = &mut *state;
        if last.is_some_and(|(at, longest)| {
            now.saturating_duration_since(at) < EVERY && took < longest + WORSE
        }) {
            *left_out += 1;
            return None;
        }
        *last = Some((now, took));
        Some(match std::mem::take(left_out) {
            0 => line,
            n => format!("{line} ({n} more since the last such line)"),
        })
    }
}

/// Which part of its step the manager thread is at, and which it was at in the last
/// [`KEPT`]. The parts are names in this program, so what is read here can be written to the
/// log as it is.
pub(crate) struct Doing(Mutex<Parts>);

struct Parts {
    part: &'static str,
    since: Instant,
    /// The ended parts, oldest first, each with its start and its end.
    ended: VecDeque<(&'static str, Instant, Instant)>,
}

impl Default for Doing {
    fn default() -> Self {
        Self(Mutex::new(Parts {
            part: "its start",
            since: Instant::now(),
            ended: VecDeque::new(),
        }))
    }
}

impl Doing {
    fn swap(&self, part: &'static str, now: Instant) -> &'static str {
        let mut parts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let old = |end: &Instant| now.saturating_duration_since(*end) > KEPT;
        while parts.ended.front().is_some_and(|(_, _, end)| old(end)) {
            parts.ended.pop_front();
        }
        let since = std::mem::replace(&mut parts.since, now);
        let before = std::mem::replace(&mut parts.part, part);
        if now.saturating_duration_since(since) >= SHORT {
            parts.ended.push_back((before, since, now));
        }
        before
    }

    /// The manager goes on to `part`.
    pub(crate) fn enter(&self, part: &'static str) {
        self.swap(part, Instant::now());
    }

    /// The manager is at `part` until the answer is dropped, and then again at what it was at
    /// before.
    #[must_use]
    pub(crate) fn within(self: &Arc<Self>, part: &'static str) -> Within {
        Within {
            before: self.swap(part, Instant::now()),
            doing: Arc::clone(self),
        }
    }

    /// The part the manager was longest at from `from` until `now`, and for how long in all.
    pub(crate) fn longest(&self, from: Instant, now: Instant) -> (&'static str, Duration) {
        let parts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut times = vec![(parts.part, Duration::ZERO)];
        let current = (parts.part, parts.since, now);
        for &(part, start, end) in parts.ended.iter().chain([&current]) {
            let took = end.saturating_duration_since(start.max(from));
            match times.iter_mut().find(|(name, _)| *name == part) {
                Some((_, time)) => *time += took,
                None => times.push((part, took)),
            }
        }
        times
            .into_iter()
            .max_by_key(|(_, time)| *time)
            .expect("the current part")
    }
}

/// See [`Doing::within`].
pub(crate) struct Within {
    doing: Arc<Doing>,
    before: &'static str,
}

impl Drop for Within {
    fn drop(&mut self) {
        self.doing.enter(self.before);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_slow_look_at_who_connected_is_written_down() {
        let ms = Duration::from_millis;
        assert_eq!(slow_check(ms(1_000), ms(900)), None);
        assert_eq!(
            slow_check(ms(2_640), ms(2_510)).unwrap(),
            "human socket: the look at who connected took 2.6 s, 2.5 s of it for ps and reading \
             its output"
        );
        assert_eq!(slow_start(ms(1_000)), None);
        assert_eq!(
            slow_start(ms(1_640)).unwrap(),
            "human socket: a connection waited 1.6 s for its thread to run"
        );
    }

    #[test]
    fn a_line_of_a_kind_comes_once_a_minute_and_counts_the_others() {
        let seldom = Seldom::default();
        let start = Instant::now();
        let second = Duration::from_secs(1);
        let at = |s| seldom.pass(start + s * second, second, "slow".into());
        assert_eq!(at(0).as_deref(), Some("slow"));
        assert_eq!(at(1), None);
        assert_eq!(at(59), None);
        assert_eq!(
            at(60).as_deref(),
            Some("slow (2 more since the last such line)")
        );
        assert_eq!(at(119), None);
        assert_eq!(
            at(200).as_deref(),
            Some("slow (1 more since the last such line)")
        );
        assert_eq!(at(260).as_deref(), Some("slow"));
    }

    #[test]
    fn a_line_about_a_much_longer_wait_comes_at_once() {
        let seldom = Seldom::default();
        let start = Instant::now();
        let took = |ms| seldom.pass(start, Duration::from_millis(ms), format!("{ms}"));
        assert_eq!(took(1_100).as_deref(), Some("1100"));
        assert_eq!(took(1_500), None);
        assert_eq!(
            took(3_000).as_deref(),
            Some("3000 (1 more since the last such line)")
        );
        // Measured against the longest one written, so there are only a few a minute.
        assert_eq!(took(3_000), None);
        assert_eq!(took(1_700), None);
    }

    #[test]
    fn the_longest_part_is_counted_from_when_it_is_asked_for() {
        let doing = Arc::new(Doing::default());
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        doing.swap("a review", start);
        doing.swap("an action", at(120));
        doing.swap("a review", at(121));
        doing.swap("a merge", at(122));
        // Of the review only the second after the action counts.
        assert_eq!(
            doing.longest(at(120), at(125)),
            ("a merge", Duration::from_secs(3))
        );
        assert_eq!(
            doing.longest(at(118), at(123)),
            ("a review", Duration::from_secs(3))
        );
        // Neither what ended long ago nor what was over at once is kept.
        doing.swap("the goals", at(140));
        doing.swap("the setup", at(140));
        let ended = &doing.0.lock().unwrap().ended;
        assert_eq!(ended.iter().map(|p| p.0).collect::<Vec<_>>(), ["a merge"]);
    }

    #[test]
    fn a_part_inside_another_gives_it_back() {
        let doing = Arc::new(Doing::default());
        doing.enter("a review");
        {
            let _part = doing.within("an action");
            assert_eq!(doing.0.lock().unwrap().part, "an action");
        }
        assert_eq!(doing.0.lock().unwrap().part, "a review");
    }
}
