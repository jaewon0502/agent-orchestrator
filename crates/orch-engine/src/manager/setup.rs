//! Periodic board notices. File contents and local paths never enter an event.

use std::path::Path;

use orch_store::{
    notices::{self, NewNotice},
    work, write,
};
use serde_json::json;

use super::engine::{Engine, Result, event};
use super::setup_checks::{SourceCompare, compare_source, instruction_files};
use crate::events::Level;
use crate::mergeq::MAIN_REF;
use crate::state::StatePaths;

pub(super) const PERIOD_S: f64 = 3600.0;
/// How long a stored check result is kept (§14 P1a).
pub(crate) const CHECK_RESULT_MAX_AGE_S: f64 = 14.0 * 86_400.0;
const INSTRUCTIONS: &str = "state_root_instructions";
const AHEAD: &str = "source_ahead";
const FETCH: &str = "result_fetch";

#[derive(Default)]
pub(super) struct Setup {
    paths: Option<StatePaths>,
    next_at: Option<f64>,
    source_due: bool,
}

impl Setup {
    /// Setup checks that outlive one engine, as a resident manager needs.
    pub(super) fn for_state(paths: &StatePaths) -> Self {
        Self {
            paths: Some(paths.clone()),
            ..Self::default()
        }
    }

    pub(super) fn source_due(&self) -> bool {
        self.source_due
    }
}

impl Engine<'_> {
    /// Enable instruction-file warnings for the given manager state directory.
    #[must_use]
    pub fn with_state_paths(mut self, paths: StatePaths) -> Self {
        self.setup.paths = Some(paths);
        self.setup.next_at = None;
        self
    }

    /// Request a read-only comparison on the next tick, e.g. on goal creation.
    pub fn request_source_compare(&mut self) {
        self.setup.source_due = true;
    }

    pub(super) fn setup_tick(&mut self) -> Result<bool> {
        let now = self.now();
        let mut changed = false;
        if self.setup.next_at.is_none_or(|next| now >= next) {
            if let Some(paths) = &self.setup.paths {
                let dirs = ["worktrees", "attempts", "tmp"].map(|name| paths.root.join(name));
                let found = instruction_files(&dirs);
                let text = format!(
                    "Found {} inherited instruction files. Workers may read them. Move the state directory to a location without inherited instructions.",
                    found.len()
                );
                let files: Vec<_> = found.iter().filter_map(|path| path.to_str()).collect();
                let args = json!({"files": files});
                changed |= write(self.conn, |tx| {
                    if found.is_empty() {
                        return notices::clear(tx, INSTRUCTIONS);
                    }
                    notices::set(
                        tx,
                        &NewNotice {
                            key: INSTRUCTIONS,
                            kind: INSTRUCTIONS,
                            level: "warn",
                            target_id: None,
                            text_ko: &text,
                            op: None,
                            args: Some(&args),
                        },
                        now,
                    )
                })?;
            }
            for kind in [AHEAD, FETCH] {
                let key = notices::key(kind, Some(self.repo));
                if notices::get(self.conn, &key)?.is_some() {
                    self.request_source_compare();
                    break;
                }
            }
            let main = self.git.tree_of(MAIN_REF).ok();
            write(self.conn, |tx| {
                let before = now - CHECK_RESULT_MAX_AGE_S;
                work::prune_check_results(tx, self.repo, main.as_deref(), before)
            })?;
            self.setup.next_at = Some(now + PERIOD_S);
        }
        if self.setup.source_due {
            if let Some(repo) = work::get_repo(self.conn, self.repo)? {
                let source = Path::new(&repo.source_path);
                if source.is_absolute() {
                    let result = compare_source(&self.git.git, self.repo, source, &self.git.path);
                    changed |= self.record_comparison(&result)?;
                }
            }
            self.setup.source_due = false;
        }
        Ok(changed)
    }

    fn record_comparison(&mut self, result: &SourceCompare) -> Result<bool> {
        if !result.ok {
            return Ok(false);
        }
        let (Some(src), Some(can)) = (&result.source_main, &result.canonical_main) else {
            return Ok(false);
        };
        let rows = [
            (
                AHEAD,
                !result.canonical_has_source,
                "warn",
                Level::Warn,
                format!(
                    "Source main {:.12} has commits missing from canonical main {:.12}. Review them before continuing.",
                    src, can
                ),
            ),
            (
                FETCH,
                !result.source_has_canonical,
                "info",
                Level::Info,
                format!(
                    "Canonical main {:.12} has results missing from source main {:.12}. Fetch them into the source repository.",
                    can, src
                ),
            ),
        ];
        let now = self.now();
        Ok(write(self.conn, |tx| {
            let mut changed = false;
            for (kind, show, level, event_level, text) in rows {
                let key = notices::key(kind, Some(self.repo));
                if !show {
                    changed |= notices::clear(tx, &key)?;
                } else if notices::set(
                    tx,
                    &NewNotice {
                        key: &key,
                        kind,
                        level,
                        target_id: Some(self.repo),
                        text_ko: &text,
                        op: None,
                        args: None,
                    },
                    now,
                )? {
                    changed = true;
                    event(
                        tx,
                        "source_repo",
                        event_level,
                        &[("repo", self.repo)],
                        json!({"about":kind}),
                        now,
                    )?;
                }
            }
            Ok(changed)
        })?)
    }
}

#[cfg(test)]
mod tests {
    use orch_store::work::{CheckRecord, put_check_result};
    use serde_json::Value;

    use super::*;
    use crate::manager::resident::tests::{StepClock, Test, registered};
    use crate::manager::runtime;

    #[test]
    fn check_results_go_after_two_weeks() -> Test {
        let tmp = tempfile::tempdir()?;
        let paths = registered(tmp.path())?;
        let mut db = orch_store::open(paths.db())?;
        let git = runtime::registered(&paths, &db, "R1")?;
        let now = CHECK_RESULT_MAX_AGE_S + 100.0;
        write(&mut db, |tx| {
            for (tree, checked_at) in [("old", 99.0), ("new", 101.0)] {
                let row = CheckRecord {
                    repo_id: "R1",
                    purpose: "attempt",
                    from_tree: "",
                    tree,
                    config_key: "ck1:one",
                    outcome: "pass",
                    report: &Value::Null,
                    card_id: None,
                    attempt_id: None,
                    checked_at,
                };
                put_check_result(tx, &row)?;
            }
            Ok(())
        })?;
        let clock = StepClock(std::cell::Cell::new(now));
        Engine::for_phase(&mut db, "R1", &git, &[], None, &clock).setup_tick()?;
        let left: String =
            db.query_row("SELECT group_concat(tree) FROM check_results", [], |r| {
                r.get(0)
            })?;
        assert_eq!(left, "new");
        Ok(())
    }
}
