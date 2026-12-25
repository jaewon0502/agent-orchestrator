//! How many workers may use one account at a time after its provider refused some for now
//! (§17.6): half of them after a refusal, one more every ten minutes without another, and
//! again as many as fit after thirty. Kept in memory, so a new manager starts without a bound.

use std::collections::BTreeMap;

/// Refusals this close together are one incident, and those that follow a cut are its echo.
/// §17.6 takes the median delay of a request where that is longer; no CLI tells it.
const INCIDENT_S: f64 = 60.0;
const STEP_S: f64 = 600.0;
const FREE_S: f64 = 1800.0;

#[derive(Default)]
struct Account {
    /// The refusals of the last [`INCIDENT_S`] that were too few for a cut.
    refused: Vec<f64>,
    /// How many may run since the last cut, and when that was.
    cut: Option<(usize, f64)>,
}

impl Account {
    fn cap(&self, now: f64) -> Option<usize> {
        let (cap, at) = self.cut?;
        let quiet = now - at;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        (quiet < FREE_S).then(|| cap + (quiet / STEP_S) as usize)
    }
}

/// The accounts (`limit_owner`) that refused a worker for now.
#[derive(Default)]
pub(super) struct Pace(BTreeMap<String, Account>);

impl Pace {
    /// A run on `owner` ended because the provider refused it for now, while `running` others
    /// go on there. Fewer than a fifth of them refused is no incident and changes nothing.
    pub(super) fn refused(&mut self, owner: &str, running: usize, now: f64) {
        let account = self.0.entry(owner.to_owned()).or_default();
        if account.cut.is_some_and(|(_, at)| now < at + INCIDENT_S) {
            return;
        }
        account.refused.retain(|at| now < at + INCIDENT_S);
        account.refused.push(now);
        let all = running + account.refused.len();
        if account.refused.len() * 5 >= all {
            let before = account.cap(now).map_or(all, |cap| cap.min(all));
            account.cut = Some(((before / 2).max(1), now));
            account.refused.clear();
        }
    }

    /// Whether `owner`, with `running` workers, takes no other now.
    pub(super) fn full(&self, owner: &str, running: usize, now: f64) -> bool {
        let cap = self.0.get(owner).and_then(|account| account.cap(now));
        cap.is_some_and(|cap| running >= cap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many workers `a` takes at `now`, up to 20.
    fn room(pace: &Pace, now: f64) -> usize {
        (0..20).find(|n| pace.full("a", *n, now)).unwrap_or(20)
    }

    #[test]
    fn an_incident_halves_the_workers_once_and_quiet_time_brings_them_back() {
        let mut pace = Pace::default();
        assert_eq!(room(&pace, 0.0), 20);
        pace.refused("a", 9, 0.0);
        assert_eq!(room(&pace, 0.0), 20, "one of ten");
        pace.refused("a", 8, 5.0);
        assert_eq!(room(&pace, 5.0), 5, "two of ten");
        pace.refused("a", 7, 64.0);
        assert_eq!(room(&pace, 64.0), 5, "the same incident");
        assert_eq!(room(&pace, 604.0), 5);
        assert_eq!(room(&pace, 605.0), 6);
        assert_eq!(room(&pace, 1804.0), 7);
        assert_eq!(room(&pace, 1805.0), 20);
        assert!(!pace.full("b", 20, 5.0), "another account");
    }

    #[test]
    fn each_incident_halves_what_may_run_and_leaves_one() {
        let mut pace = Pace::default();
        pace.refused("a", 7, 0.0);
        assert_eq!(room(&pace, 0.0), 20, "one of eight");
        // Too long after the first to be one incident with it.
        pace.refused("a", 6, 60.0);
        assert_eq!(room(&pace, 60.0), 20, "one of seven");
        pace.refused("a", 3, 70.0);
        assert_eq!(room(&pace, 70.0), 2, "two of five");
        pace.refused("a", 2, 130.0);
        assert_eq!(room(&pace, 130.0), 1);
        pace.refused("a", 0, 200.0);
        assert_eq!(room(&pace, 200.0), 1);
    }
}
