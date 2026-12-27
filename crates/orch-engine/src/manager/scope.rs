//! What the snapshots of a running worker say about the card's paths (DESIGN.md §7.3): the
//! path rules they break (§8.1 item 1, DN-03) and the files they cannot take (DN-22). The
//! worker's thread reads both. The manager records the first while the worker runs and the
//! second with its result, or from what is left of its worktree after a restart.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use orch_store::{StoreError, Transaction, read, work, write, write::kv_set};
use serde_json::{Value, json};

use super::attempt::goal_inputs;
use super::engine::{Engine, Result, event, key};
use super::nonexec;
use super::ports::{Facts, Work};
use super::pytest_collect::{self, PytestCollect};
use super::worker_status::clean_text;
use crate::events::Level;
use crate::gitops::{Canonical, Uncollected, glob_text};
use crate::model::Card;
use crate::protected;
use crate::pystr::py_prefix;

/// Rule hits kept of one snapshot, and remembered over all of a run.
const KEPT: usize = 200;
const SEEN: usize = 2000;
/// Events each time the rules are recorded. The last one says how many more there were.
const EVENTS: usize = 10;
/// Rule hits in the handoff.
const TOLD: usize = 50;
const PATH_CHARS: usize = 300;
/// Rules that read a file's content are left to the check after the run.
const CONTENT_RULES: [&str; 3] = [
    "pyproject_test_config",
    "package_json_test_config",
    "guardrail_config",
];

type Pair = (&'static str, String);

/// The path rules broken by the snapshots of one run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    /// The last snapshot that was read.
    pub tree: String,
    /// What it breaks: the first pairs of a rule and a path, sorted, and how many there are.
    pub violations: Vec<Pair>,
    pub total: usize,
    /// Every pair that any snapshot of the run had, by its first appearance.
    pub seen: Vec<Pair>,
}

/// The rules as one run asks them. The start tree's settings are read once.
pub(super) struct Rules {
    acceptance: Vec<String>,
    collect: Option<PytestCollect>,
    pub scope: Scope,
}

impl Rules {
    pub fn new(job: &Work<'_>) -> Self {
        Self {
            acceptance: goal_inputs(job.card, job.cards).0,
            collect: None,
            scope: Scope::default(),
        }
    }

    /// Ask the rules about a snapshot. When git fails nothing is noted: the check after the
    /// run decides.
    pub fn read(&mut self, job: &Work<'_>, tree: &str) {
        if tree == self.scope.tree {
            return;
        }
        let Some(found) = self.violations(job, tree) else {
            return;
        };
        let scope = &mut self.scope;
        scope.tree = tree.into();
        scope.total = found.len();
        scope.violations = found.into_iter().take(KEPT).collect();
        for pair in &scope.violations {
            if scope.seen.len() < SEEN && !scope.seen.contains(pair) {
                scope.seen.push(pair.clone());
            }
        }
    }

    fn violations(&mut self, job: &Work<'_>, tree: &str) -> Option<BTreeSet<Pair>> {
        let spec = &job.card.spec;
        if self.collect.is_none() {
            let start = job.git.ls_tree(job.start_tree).ok()?;
            let criteria = spec.done_criteria.iter().chain(job.full_test);
            self.collect = pytest_collect::from_entries(job.git, &start, criteria).ok();
        }
        let changes = job.git.changes::<&str>(job.start_tree, tree, &[]).ok()?;
        let collect = self.collect.as_ref()?;
        let found = nonexec::check(
            job.git,
            &changes,
            spec,
            &self.acceptance,
            job.decisions,
            collect,
            None,
        )
        .ok()?;
        Some(
            found
                .into_iter()
                .filter(|(rule, _)| !CONTENT_RULES.contains(rule))
                .collect(),
        )
    }
}

/// The files under the card's paths that no snapshot of `workdir` takes: what git ignores
/// and nested repositories. None without any, or when git cannot tell.
pub(super) fn uncollected(
    git: &Canonical,
    card: &Card,
    start_tree: &str,
    workdir: &Path,
) -> Option<Uncollected> {
    let owns = &card.spec.owns_paths;
    let own = |path: &OsStr| {
        let path = glob_text(path);
        if path.ends_with('/') {
            let inside = format!("{path}**");
            owns.iter()
                .any(|g| protected::globs_may_overlap(&inside, g, false))
        } else {
            protected::matches_any(&path, owns, false)
        }
    };
    git.uncollected_default(workdir, start_tree, Some(&own))
        .ok()
        .filter(|found| found.count() > 0)
}

/// `path` as a record or a prompt may hold it.
fn shown(path: &str) -> String {
    py_prefix(&clean_text(path), PATH_CHARS).to_owned()
}

/// The reason of a run that changed nothing: what it left behind may be all it wrote.
pub(super) fn no_change(facts: &Facts) -> String {
    let Some(left) = &facts.uncollected else {
        return "no change".into();
    };
    let names: Vec<_> = left
        .paths
        .iter()
        .take(3)
        .map(|p| shown(&glob_text(p)))
        .collect();
    format!(
        "no change, but git ignores files under the card's paths and they were not collected ({}: {})",
        left.count(),
        names.join(", ")
    )
}

impl Engine<'_> {
    /// Whether no snapshot could take a file of this card (DN-22). When git cannot tell, the
    /// run's own end does.
    pub(super) fn owns_only_ignored(&self, card: &Card, start: &str) -> bool {
        let owns = &card.spec.owns_paths;
        !owns.is_empty()
            && self
                .git
                .wholly_ignored(start, owns)
                .is_ok_and(|ignored| owns.iter().all(|g| ignored.contains(g)))
    }

    /// Store and report what is known of a run, always before its end is applied, so that
    /// every handoff about this attempt finds it. A rule and a path are reported once, and a
    /// folder it left is noted for the sweep.
    pub(super) fn record_facts(
        &mut self,
        c: &Card,
        id: &str,
        offering: &str,
        facts: &Facts,
    ) -> Result<()> {
        self.keep_left_worktree(c, id)?;
        if facts.scope.is_none() && facts.uncollected.is_none() {
            return Ok(());
        }
        let now = self.now();
        write(self.conn, |tx| {
            if let Some(scope) = &facts.scope {
                broken(tx, c, id, offering, scope, now)?;
            }
            if let Some(left) = &facts.uncollected {
                let paths: Vec<_> = left.paths.iter().map(|p| shown(&glob_text(p))).collect();
                kv_set(
                    tx,
                    &key(c, "uncollected"),
                    &json!({"attempt":id, "paths":paths, "more":left.more, "bytes":left.bytes}),
                    now,
                )?;
                event(
                    tx,
                    "uncollected_files",
                    Level::Warn,
                    &[("card", &c.id), ("attempt", id), ("lineage", &c.lineage_id)],
                    json!({"count":left.count(), "bytes":left.bytes}),
                    now,
                )?;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// The handoff's facts about one attempt (§10): the rules its last snapshot broke and
    /// the files it left out.
    pub(super) fn facts_of(&self, c: &Card, id: &str) -> Result<Vec<(&'static str, Value)>> {
        let mut out = Vec::new();
        if let Some(scope) = work::attempt_scope_facts(self.conn, id)?
            && let Some(pairs) = scope["violations"].as_array().filter(|v| !v.is_empty())
        {
            let told: Vec<_> = pairs.iter().take(TOLD).collect();
            out.push(("scope_violations", json!(told)));
        }
        if let Some(left) = read::kv_get(self.conn, &key(c, "uncollected"))?
            && left["attempt"] == id
        {
            out.push((
                "uncollected_files",
                json!({"paths":left["paths"], "more":left["more"], "bytes":left["bytes"]}),
            ));
        }
        Ok(out)
    }
}

fn broken(
    tx: &Transaction<'_>,
    c: &Card,
    id: &str,
    offering: &str,
    scope: &Scope,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let pairs = |pairs: &[Pair]| -> Vec<_> {
        pairs
            .iter()
            .map(|(rule, path)| (*rule, shown(path)))
            .collect()
    };
    let before = work::attempt_scope_facts(tx, id)?.unwrap_or_default();
    let told: BTreeSet<_> = before["seen"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pair| Some((pair[0].as_str()?, pair[1].as_str()?)))
        .collect();
    let seen = pairs(&scope.seen);
    work::set_attempt_scope_facts(
        tx,
        id,
        &json!({
            "tree":scope.tree, "violations":pairs(&scope.violations),
            "violations_total":scope.total, "seen":seen, "at":now,
        }),
    )?;
    let new: Vec<_> = seen
        .iter()
        .filter(|(rule, path)| !told.contains(&(*rule, path.as_str())))
        .collect();
    let more = new.len().saturating_sub(EVENTS);
    for (i, (rule, path)) in new.into_iter().take(EVENTS).enumerate() {
        let mut payload = json!({"rule":rule, "path":path});
        if more > 0 && i == EVENTS - 1 {
            payload["more"] = json!(more);
        }
        event(
            tx,
            "scope_violation",
            Level::High,
            &[
                ("card", &c.id),
                ("attempt", id),
                ("lineage", &c.lineage_id),
                ("offering", offering),
            ],
            payload,
            now,
        )?;
    }
    Ok(())
}
