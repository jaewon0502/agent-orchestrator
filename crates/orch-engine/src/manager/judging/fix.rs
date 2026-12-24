//! The one fix of a conditional pass (§5, §8.5): which attempt it is, what its judge sees and
//! when it changed nothing. The next attempt starts from the judged tree by its resume seed,
//! as one that continues blocked work does.

use orch_contract::Outcome;
use orch_store::read::{self, AttemptRow};
use orch_store::{StoreError, Transaction, work, write::kv_set};
use serde_json::{Value, json};

use super::super::codec::enum_text;
use super::super::engine::{Engine, Result, key, state};
use super::super::handoff::fix_list;
use super::super::ports::FixDelta;
use super::Target;
use crate::gitops::{Canonical, CanonicalError, glob_text};
use crate::model::Card;

/// The conditional pass that waits for its fix: `{attempt, verdict, start_tree, tree}`.
const MARK: &str = "pc_streak";

/// The change as a judge reads it, without the lines around each change when `bare`.
pub(super) fn shown(
    git: &Canonical,
    from: &str,
    to: &str,
    globs: &[String],
    bare: bool,
) -> std::result::Result<Vec<u8>, CanonicalError> {
    if bare {
        git.bare_diff_text(from, to, globs)
    } else {
        git.diff_text(from, to, globs)
    }
}

/// Send the card back for its one fix, from the tree that was judged.
pub(super) fn send_back(
    tx: &Transaction<'_>,
    c: &Card,
    a: &AttemptRow,
    t: &Target,
    verdict: &str,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let seed = json!({"attempt":a.id, "start_tree":t.from, "tree":t.tree});
    let mut mark = seed.clone();
    mark["verdict"] = json!(verdict);
    kv_set(tx, &key(c, MARK), &mark, now)?;
    kv_set(tx, &key(c, "resume_seed"), &seed, now)?;
    state(tx, c, "ready", now)
}

/// The judge decided for good: nothing waits for a fix.
pub(super) fn forget(
    tx: &Transaction<'_>,
    c: &Card,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let key = key(c, MARK);
    if read::kv_get(tx, &key)?.is_some() {
        kv_set(tx, &key, &Value::Null, now)?;
    }
    Ok(())
}

impl Engine<'_> {
    /// Whether a conditional pass of the card still waits for its one fix.
    pub(in crate::manager) fn fix_waits(&self, c: &Card) -> Result<bool> {
        Ok(read::kv_get(self.conn, &key(c, MARK))?.is_some_and(|mark| mark.is_object()))
    }

    /// The mark of the conditional pass that `a` is the one fix of: the first attempt after it
    /// that had a result or counted. One that a limit or an outage ended did not use it up.
    pub(super) fn conditional_fix(&self, c: &Card, a: &AttemptRow) -> Result<Option<Value>> {
        let Some(mark) = read::kv_get(self.conn, &key(c, MARK))?.filter(Value::is_object) else {
            return Ok(None);
        };
        let attempts = read::list_attempts_for_card(self.conn, &c.id)?;
        let place = |id: &str| attempts.iter().position(|x| x.id == id);
        let (Some(judged), Some(fix)) = (mark["attempt"].as_str().and_then(place), place(&a.id))
        else {
            return Ok(None);
        };
        let done = enum_text(&Outcome::Succeeded);
        let first = attempts.get(judged + 1..fix).is_some_and(|between| {
            between
                .iter()
                .all(|x| x.outcome.as_ref() != Some(&done) && !x.counts_as_failure)
        });
        Ok(first.then_some(mark))
    }

    /// What the fix changed on the judged tree. `None`: its judge gets the whole change, since
    /// `main` moved under the fix, the judged tree is gone, or there is nothing to compare.
    pub(super) fn fix_delta(
        &self,
        mark: &Value,
        t: &Target,
        globs: &[String],
        bare: bool,
    ) -> Result<Option<FixDelta>> {
        let (Some(tree), Some(verdict)) = (mark["tree"].as_str(), mark["verdict"].as_str()) else {
            return Ok(None);
        };
        if mark["start_tree"] != t.from {
            return Ok(None);
        }
        let row = work::get_verdict(self.conn, verdict)?;
        let Some(row) = row.filter(|v| !v.findings.is_empty()) else {
            return Ok(None);
        };
        let (Ok(diff), Ok(changes)) = (
            shown(self.git, tree, &t.tree, globs, bare),
            self.git.changes(tree, &t.tree, globs),
        ) else {
            return Ok(None);
        };
        if diff.is_empty() {
            return Ok(None);
        }
        Ok(Some(FixDelta {
            list: fix_list(&row.findings),
            diff,
            changed: changes
                .iter()
                .map(|change| glob_text(&change.path).into_owned())
                .collect(),
        }))
    }

    /// An attempt that began with the judged work of a conditional pass and ends on that very
    /// tree fixed nothing, though the tree differs from the one the card starts from.
    pub(in crate::manager) fn fix_changed_nothing(
        &self,
        c: &Card,
        start: &str,
        tree: &str,
    ) -> Result<bool> {
        let get = |name| read::kv_get(self.conn, &key(c, name)).map(|v| v.unwrap_or(Value::Null));
        let (mark, seed) = (get(MARK)?, get("resume_seed")?);
        Ok(mark["attempt"].is_string()
            && mark["attempt"] == seed["attempt"]
            && seed["start_tree"] == start
            && seed["tree"] == tree)
    }
}
