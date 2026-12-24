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
use crate::state::StatePaths;

const PERIOD_S: f64 = 3600.0;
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
