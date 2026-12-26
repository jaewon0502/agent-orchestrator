//! What the manager writes to its log about people it kept waiting: a slow look at who
//! connected, and an action it did not start on in time. The lines hold numbers and names from
//! this program alone, never text of a person or a worker, a path or a token.

use std::io::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use orch_contract::ActionKind;

/// A look at who connected that takes longer than this is written down.
const SLOW_CHECK: Duration = Duration::from_secs(1);
/// The same kind of line is written at most this often.
const EVERY: Duration = Duration::from_secs(60);

/// Writes `line` to the log, with the time.
pub(crate) fn write(line: &str) {
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // Not `eprintln`, which panics when the disk is full.
    let _ = std::io::stderr().write_all(format!("{at} {line}\n").as_bytes());
}

/// The line about a look at who connected that took `took`, `ps` being `ps` of it.
pub(crate) fn slow_check(took: Duration, ps: Duration) -> Option<String> {
    (took > SLOW_CHECK).then(|| {
        format!(
            "human socket: the look at who connected took {:.1} s, ps {:.1} s of it",
            took.as_secs_f64(),
            ps.as_secs_f64()
        )
    })
}

/// The line about an action that the manager did not start on within `wait`, being at `part`
/// for `since`.
pub(crate) fn withdrawn(
    kind: ActionKind,
    wait: Duration,
    (part, since): (&'static str, Duration),
) -> String {
    format!(
        "human socket: {} was not started within {:.1} s: the manager was at {part} for {:.1} s",
        kind.as_str(),
        wait.as_secs_f64(),
        since.as_secs_f64()
    )
}

/// Lets one line of a kind through every [`EVERY`], and counts the others.
#[derive(Default)]
pub(crate) struct Seldom(Mutex<(Option<Instant>, u64)>);

impl Seldom {
    /// `line` when one may be written at `now`, with how many were left out before it.
    pub(crate) fn pass(&self, now: Instant, line: String) -> Option<String> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (last, left_out) = &mut *state;
        if last.is_some_and(|at| now.saturating_duration_since(at) < EVERY) {
            *left_out += 1;
            return None;
        }
        *last = Some(now);
        Some(match std::mem::take(left_out) {
            0 => line,
            n => format!("{line} ({n} more since the last such line)"),
        })
    }
}

/// Which part of its step the manager thread is at, and since when. The parts are names in
/// this program, so what is read here can be written to the log as it is.
pub(crate) struct Doing(Mutex<(&'static str, Instant)>);

impl Default for Doing {
    fn default() -> Self {
        Self(Mutex::new(("its start", Instant::now())))
    }
}

impl Doing {
    fn swap(&self, next: (&'static str, Instant)) -> (&'static str, Instant) {
        let mut at = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut at, next)
    }

    /// The manager goes on to `part`.
    pub(crate) fn enter(&self, part: &'static str) {
        self.swap((part, Instant::now()));
    }

    /// The manager is at `part` until the answer is dropped, and then again at what it was at
    /// before, since when it was.
    #[must_use]
    pub(crate) fn within(self: &Arc<Self>, part: &'static str) -> Within {
        Within {
            before: self.swap((part, Instant::now())),
            doing: Arc::clone(self),
        }
    }

    pub(crate) fn now(&self) -> (&'static str, Duration) {
        let (part, since) = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        (part, since.elapsed())
    }
}

/// See [`Doing::within`].
pub(crate) struct Within {
    doing: Arc<Doing>,
    before: (&'static str, Instant),
}

impl Drop for Within {
    fn drop(&mut self) {
        self.doing.swap(self.before);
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
            "human socket: the look at who connected took 2.6 s, ps 2.5 s of it"
        );
    }

    #[test]
    fn a_line_of_a_kind_comes_once_a_minute_and_counts_the_others() {
        let seldom = Seldom::default();
        let start = Instant::now();
        let at = |s| seldom.pass(start + Duration::from_secs(s), "slow".into());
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
    fn a_part_inside_another_gives_it_back_with_its_time() {
        let doing = Arc::new(Doing::default());
        doing.enter("a review");
        let since = doing.0.lock().unwrap().1;
        {
            let _part = doing.within("an action");
            assert_eq!(doing.now().0, "an action");
        }
        assert_eq!(*doing.0.lock().unwrap(), ("a review", since));
    }
}
