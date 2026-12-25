//! Runs the read-only planning calls of screens 1 to 3 (DESIGN.md §25.1, §25.4) on the
//! subscription offering the manager chose. Binding, leasing and supervision are the
//! verifier's; the answer is the call's own JSON.

use orch_engine::manager::cli::Adapter;
use orch_engine::manager::planning::{self, PlanCall, PlanReply, Planner};
use orch_engine::manager::ports::WorkerFailure;
use orch_engine::manager::resident::Groups;
use orch_engine::manager::runtime;
use orch_engine::state::StatePaths;

use crate::verifier::{spent, while_watching};
use crate::workers::Bindings;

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

    fn run(&self, call: &PlanCall) -> Result<PlanReply, WorkerFailure> {
        let mut bound = self
            .bindings
            .bind(&self.paths, &call.goal_id, &call.offering)?
            .ok_or(WorkerFailure::Transient)?;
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
