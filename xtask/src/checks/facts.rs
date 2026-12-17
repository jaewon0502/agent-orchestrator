//! Facts used by the offline P0 cases (dev/facts.py and classify.py §5).
//! No process handles or provider queries. The quota answer is part of the case.

use orch_contract::Outcome::{self, *};

/// Observations from a synthetic process. A PID of zero is a simulated spawn.
#[derive(Default)]
pub(super) struct Run {
    pub pid: Option<u32>,
    pub exit: Option<i32>,
    pub stop: Option<&'static str>,
    pub killed_by_manager: bool,
    pub timed_out: bool,
    pub tool_calls: usize,
    pub pressure_fraction: f64,
    pub problem: Option<&'static str>,
    pub initialized: bool,
    pub result_ok: Option<bool>,
    pub denied: bool,
    pub stderr_error: bool,
    pub auth: bool,
    pub billing: bool,
    pub exhausted: bool,
    pub window: Option<&'static str>,
    pub rate_limited: bool,
}

#[derive(Debug, PartialEq)]
pub(super) struct Decision {
    pub outcome: Outcome,
    pub slow_down: bool,
    pub retry_same_content: bool,
}

impl Run {
    /// No attempt exists for a pre-spawn failure. Early returns follow the
    /// reference precedence for the signals present in these fixtures.
    pub fn classify(
        &self,
        agy: bool,
        quota_left: Option<bool>,
        repeated: bool,
    ) -> Option<Decision> {
        self.pid?;
        if matches!(
            self.stop,
            Some("launch_files" | "precheck" | "spawn_failed")
        ) {
            return None;
        }
        let timeout = self.timed_out
            || (self.stop == Some("init_timeout") && self.problem != Some("init_timeout"));
        let clean = self.exit == Some(0) && !self.killed_by_manager && !timeout;
        let mut slow_down = false;
        let mut retry_same_content = false;
        let outcome = if self.problem.is_some()
            || (agy && self.exit == Some(2) && !self.stderr_error)
            || (clean && !self.initialized)
        {
            HarnessDrift
        } else if clean && agy && self.denied {
            TaskFail
        } else if clean && self.result_ok == Some(true) {
            Succeeded
        } else if self.auth {
            AuthInvalid
        } else if self.exhausted {
            QuotaExhausted
        } else if self.billing {
            BillingBlocked
        } else if agy && self.rate_limited && quota_left.is_some() {
            match (quota_left, repeated) {
                (Some(false), _) => QuotaExhausted,
                (Some(true), true) => PolicyBlock,
                _ => {
                    slow_down = true;
                    retry_same_content = true;
                    Transient
                }
            }
        } else if timeout {
            if self.tool_calls == 0 || self.pressure_fraction > 0.25 {
                TimeoutInfra
            } else {
                TaskFail
            }
        } else if self.killed_by_manager {
            if self.stop == Some("max_tool_calls") {
                TaskFail
            } else {
                Superseded
            }
        } else if self.rate_limited {
            slow_down = true;
            Transient
        } else if !self.initialized || (clean && self.result_ok.is_none()) {
            HarnessDrift
        } else {
            Transient
        };
        Some(Decision {
            outcome,
            slow_down,
            retry_same_content,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_outcome_before_spawn_even_if_the_launcher_recorded_a_problem() {
        let mut run = Run {
            problem: Some("forbidden_flag"),
            ..Run::default()
        };
        assert_eq!(run.classify(false, None, false), None);
        run.pid = Some(0);
        for reason in ["launch_files", "precheck", "spawn_failed"] {
            run.stop = Some(reason);
            assert_eq!(run.classify(false, None, false), None);
        }
        run.stop = None;
        assert_eq!(
            run.classify(false, None, false).unwrap().outcome,
            HarnessDrift
        );
    }

    #[test]
    fn silent_init_hangs_and_manager_stops_are_distinct_from_drift() {
        let mut run = Run {
            pid: Some(0),
            killed_by_manager: true,
            stop: Some("init_timeout"),
            ..Run::default()
        };
        let outcome = |r: &Run| r.classify(false, None, false).unwrap().outcome;
        assert_eq!(outcome(&run), TimeoutInfra);
        run.problem = Some("init_timeout");
        assert_eq!(outcome(&run), HarnessDrift);
        run.problem = None;
        run.stop = Some("max_tool_calls");
        assert_eq!(outcome(&run), TaskFail);
        run.stop = Some("external");
        assert_eq!(outcome(&run), Superseded);
        run.timed_out = true;
        run.tool_calls = 1;
        run.pressure_fraction = 0.25;
        assert_eq!(outcome(&run), TaskFail);
        run.pressure_fraction = 0.26;
        assert_eq!(outcome(&run), TimeoutInfra);
    }

    #[test]
    fn quota_evidence_precedes_timeout_but_an_auth_error_wins() {
        let mut run = Run {
            pid: Some(0),
            initialized: true,
            rate_limited: true,
            timed_out: true,
            ..Run::default()
        };
        let outcome = |r: &Run, quota| r.classify(true, quota, true).unwrap().outcome;
        assert_eq!(outcome(&run, None), TimeoutInfra);
        assert_eq!(outcome(&run, Some(false)), QuotaExhausted);
        assert_eq!(outcome(&run, Some(true)), PolicyBlock);
        run.auth = true;
        assert_eq!(outcome(&run, Some(true)), AuthInvalid);
    }

    #[test]
    fn only_unexplained_agy_exit_two_is_a_harness_refusal() {
        let mut run = Run {
            pid: Some(0),
            initialized: true,
            exit: Some(2),
            ..Run::default()
        };
        assert_eq!(
            run.classify(true, None, false).unwrap().outcome,
            HarnessDrift
        );
        assert_eq!(run.classify(false, None, false).unwrap().outcome, Transient);
        run.stderr_error = true;
        run.auth = true;
        assert_eq!(
            run.classify(true, None, false).unwrap().outcome,
            AuthInvalid
        );
    }
}
