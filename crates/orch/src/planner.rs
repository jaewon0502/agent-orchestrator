//! Runs the read-only planning calls of screens 1 to 3 (DESIGN.md §25.1, §25.4) on the
//! subscription offering the manager chose. Binding, leasing and supervision are the
//! verifier's; the answer is the call's own JSON.

use orch_engine::manager::cli::Adapter;
use orch_engine::manager::planning::{self, PlanCall, PlanReply, Planner};
use orch_engine::manager::ports::WorkerFailure;
use orch_engine::manager::resident::Groups;
use orch_engine::manager::runtime;
use orch_engine::router::Offering;
use orch_engine::state::StatePaths;

use crate::verifier::{spent, while_watching};
use crate::workers::{Bindings, Bound};

/// A fresh binding for each call. The manager runs it on a thread of its own.
pub struct ManagedPlanner {
    paths: StatePaths,
    bindings: Bindings,
    groups: Groups,
}

impl ManagedPlanner {
    /// `groups` are the manager's: a planning CLI is refused at the human socket as a
    /// worker is (DESIGN.md §2.1).
    #[must_use]
    pub fn new(paths: &StatePaths, groups: Groups) -> Self {
        Self::with_bindings(paths, groups, Bindings::managed())
    }

    /// As for `ManagedPool`: tests bind synthetic CLIs.
    #[must_use]
    pub fn with_bindings(paths: &StatePaths, groups: Groups, bindings: Bindings) -> Self {
        Self {
            paths: paths.clone(),
            bindings,
            groups,
        }
    }

    fn bind(&self, goal_id: &str, offering: &Offering) -> Result<Bound, WorkerFailure> {
        self.bindings
            .bind(&self.paths, goal_id, offering)?
            .ok_or(WorkerFailure::SeatBusy)
    }

    fn run(&self, call: &PlanCall) -> Result<PlanReply, WorkerFailure> {
        let mut bound = self.bind(&call.goal_id, &call.offering)?;
        let workspace = bound.workspace(&call.offering)?;
        let group = bound.group();
        group.count_in(self.groups.clone());
        // A stop, or a person who left the goal, ends the CLI (§11.2).
        let stopped = || runtime::pending_stop(&self.paths) || call.cancelled();
        let mut reply = while_watching(Some(&stopped), &group, || {
            planning::run_measured(call, &workspace, |request, schema| {
                bound.invoke_plan(request, schema)
            })
        });
        reply.usage = spent(reply.usage, &group, &reply.answer);
        Ok(reply)
    }
}

impl Planner for ManagedPlanner {
    fn plan(&mut self, call: &PlanCall) -> PlanReply {
        self.run(call).unwrap_or_else(|failure| PlanReply {
            answer: Err(failure),
            usage: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_finds_every_login_home_in_use_says_so() {
        let paths = StatePaths::new(std::env::temp_dir().join("orch-planner-without-state"));
        let bindings = Bindings {
            claude: None,
            agy: Some(|_, _, _, _| Ok(None)),
            codex: None,
        };
        let planner = ManagedPlanner::with_bindings(&paths, Groups::default(), bindings);
        let offering = Offering {
            id: Offering::make_id("agy", "google_plan", "pro", None),
            harness: "agy".into(),
            route: "google_plan".into(),
            model_alias: "pro".into(),
            model: "google-test".into(),
            effort: None,
            model_vendor: "google".into(),
            limit_owner: "google:subscription".into(),
        };
        let bound = planner.bind("G1", &offering);
        assert_eq!(bound.err(), Some(WorkerFailure::SeatBusy));
    }
}
