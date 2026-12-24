//! A finished goal goes into the person's repository, and the landing is written down
//! (DESIGN.md §25.6). A person's choice and Auto (§24.3) both land here.

use std::collections::BTreeMap;
use std::path::Path;

use orch_contract::{
    Banner, DisplayText, JudgeDiversity, LandingStateKind, LandingTarget, MessageKey, MessageRef,
    Scalar, TextOrigin, UxEventBody,
};
use orch_store::work::RepoRow;
use orch_store::{Connection, StoreError, Transaction, read, v4, work};
use serde_json::json;

use super::applied;
use super::engine::event;
use super::landing::{self, FallbackReason, LandingError, LandingOutcome, LandingRequest};
use crate::events::Level;
use crate::human::handler::{count_dirty_files, judge_diversity};
use crate::phase0::folder::FolderGuard;
use crate::policy::control::ControlConfig;

/// What the next landing of a goal starts from.
pub(crate) struct Start {
    goal_id: String,
    pub repo: RepoRow,
    /// The branch of a branch landing: the one orch left the goal on, or `orch/<goal_id>`. After
    /// a landing was refused because that branch is the person's now, the next free name, which
    /// the refusal offered.
    pub branch: String,
    /// The commit orch left on `branch`.
    landed: Option<String>,
}

impl Start {
    /// `None` when the goal or its repository is gone.
    pub(crate) fn of(
        conn: &Connection,
        goal_id: &str,
        guard: &FolderGuard,
    ) -> Result<Option<Self>, StoreError> {
        let Some(goal) = read::get_goal(conn, goal_id)? else {
            return Ok(None);
        };
        let Some(repo) = work::get_repo(conn, &goal.repo_id)? else {
            return Ok(None);
        };
        let rows = v4::list_landings(conn, goal_id)?;
        let mut on_branch = rows
            .into_iter()
            .rev()
            .filter(|row| row.target == LandingTarget::Branch.as_str())
            .peekable();
        let refused = on_branch.peek().is_some_and(|row| row.state == "failed");
        let last = on_branch
            .find(|row| matches!(row.state.as_str(), "landed" | "reverted") && row.sha.is_some());
        let (mut branch, mut landed) = last.map_or_else(
            || (format!("orch/{goal_id}"), None),
            |row| (row.branch, row.sha),
        );
        if refused {
            let source = Path::new(&repo.source_path);
            let free = landing::free_branch(source, guard, goal_id, &branch, landed.as_deref());
            if let Some(free) = free {
                (branch, landed) = (free, None);
            }
        }
        Ok(Some(Self {
            goal_id: goal_id.to_owned(),
            repo,
            branch,
            landed,
        }))
    }

    pub(crate) fn request<'a>(
        &'a self,
        target: LandingTarget,
        guard: &'a FolderGuard,
    ) -> LandingRequest<'a> {
        LandingRequest {
            goal_id: &self.goal_id,
            canonical_repo: Path::new(&self.repo.canonical_path),
            source_repo: Path::new(&self.repo.source_path),
            default_branch: &self.repo.default_branch,
            target,
            branch: Some(&self.branch),
            last_landed_branch_sha: self.landed.as_deref(),
            guard,
        }
    }
}

/// How a landing ended.
pub(crate) enum End {
    /// On `main`, or on a branch.
    Landed,
    /// Nowhere: the branch is the person's now. The banner offers another name.
    BranchMoved,
    /// Nothing was tried, so nothing was written down.
    Refused(LandingError),
}

/// Land the goal and write down every target tried. The events tell the screens.
pub(crate) fn land(
    conn: &mut Connection,
    start: &Start,
    target: LandingTarget,
    guard: &FolderGuard,
    now: f64,
) -> Result<(End, Vec<UxEventBody>), StoreError> {
    let branch = LandingTarget::Branch;
    let (end, tried, message) = match landing::land(&start.request(target, guard)) {
        Ok(LandingOutcome::Landed { ref_name, sha, .. }) => {
            let message = if target == LandingTarget::Main {
                MessageRef {
                    key: MessageKey::BriefLandingDoneMain,
                    args: BTreeMap::new(),
                    text_args: BTreeMap::from([(
                        "branch".to_owned(),
                        DisplayText::new(&ref_name, TextOrigin::Engine),
                    )]),
                }
            } else {
                said(
                    MessageKey::BriefLandingDoneBranch,
                    [("ref", Scalar::Str(ref_name.clone()))],
                )
            };
            (End::Landed, vec![(target, ref_name, Some(sha))], message)
        }
        Ok(LandingOutcome::FellBackToBranch {
            reason,
            skipped_default,
            ref_name,
            sha,
            ..
        }) => {
            let fallback = ("fallback", Scalar::Str(ref_name.clone()));
            let message = match reason {
                FallbackReason::DirtyWorktree => {
                    let dirty = count_dirty_files(Path::new(&start.repo.source_path));
                    said(
                        MessageKey::BriefLandingFallbackDirty,
                        [("dirty_files", Scalar::Int(dirty)), fallback],
                    )
                }
                FallbackReason::NotFastForward => {
                    said(MessageKey::BriefLandingFallbackNotFf, [fallback])
                }
            };
            let tried = vec![
                (LandingTarget::Main, skipped_default, None),
                (branch, ref_name, Some(sha)),
            ];
            (End::Landed, tried, message)
        }
        Ok(LandingOutcome::BranchDiverged {
            ref_name,
            suggested_ref,
            ..
        }) => {
            let message = said(
                MessageKey::BriefLandingBranchMoved,
                [
                    ("ref", Scalar::Str(ref_name.clone())),
                    ("suggest", Scalar::Str(suggested_ref)),
                ],
            );
            (End::BranchMoved, vec![(branch, ref_name, None)], message)
        }
        Err(why) => return Ok((End::Refused(why), Vec::new())),
    };
    let mut events = orch_store::write(conn, |tx| {
        let events = record(tx, start, &tried, now)?;
        if matches!(end, End::Landed) {
            v4::set_goal_phase(tx, &start.goal_id, "landed", now)?;
        }
        Ok(events)
    })?;
    events.push(banner(&start.goal_id, message));
    Ok((end, events))
}

/// A target that was tried, the ref there, and the commit now on it unless it failed.
type Tried = (LandingTarget, String, Option<String>);

fn record(
    tx: &Transaction<'_>,
    start: &Start,
    tried: &[Tried],
    now: f64,
) -> Result<Vec<UxEventBody>, StoreError> {
    tried
        .iter()
        .map(|(target, branch, sha)| {
            v4::insert_landing(
                tx,
                &v4::NewLanding {
                    goal_id: &start.goal_id,
                    repo_id: &start.repo.id,
                    target: target.as_str(),
                    branch,
                    remote: None,
                    sha: sha.as_deref(),
                    state: if sha.is_some() { "landed" } else { "failed" },
                    undo_of_merge_id: None,
                    now,
                },
            )?;
            let rows = v4::list_landings(tx, &start.goal_id)?.len();
            Ok(UxEventBody::Landing {
                goal_id: start.goal_id.clone(),
                landing_seq: i64::try_from(rows).unwrap_or(i64::MAX),
                target: *target,
                state: if sha.is_some() {
                    LandingStateKind::Landed
                } else {
                    LandingStateKind::Failed
                },
            })
        })
        .collect()
}

/// Whether the settings leave a goal more than its own model to judge it. With one model it
/// lands on a branch only (§23.1).
pub(super) fn judged_by_another(config: &ControlConfig) -> bool {
    matches!(
        judge_diversity(config),
        JudgeDiversity::CrossVendor | JudgeDiversity::SameVendorDiffModel
    )
}

/// Land the finished goals of `repo` that are in Auto where their design says (§24.3). One that
/// is refused stays with the person: its failed row keeps this from trying it again.
pub(super) fn land_alone(
    conn: &mut Connection,
    repo: &str,
    guard: &FolderGuard,
    now: f64,
) -> Result<Vec<UxEventBody>, StoreError> {
    let mut events = Vec::new();
    for (goal_id, target) in waiting_in_auto(conn, repo)? {
        let to_main = target == LandingTarget::Main;
        if to_main && !applied::control_of(conn).is_some_and(|c| judged_by_another(&c)) {
            continue;
        }
        let Some(start) = Start::of(conn, &goal_id, guard)? else {
            continue;
        };
        let (end, landed) = land(conn, &start, target, guard, now)?;
        events.extend(landed);
        let End::Refused(why) = end else {
            continue;
        };
        events.extend(orch_store::write(conn, |tx| {
            event(
                tx,
                "goal_state",
                Level::Warn,
                &[("goal", &goal_id), ("repo", repo)],
                json!({"state": "done", "landing": "failed", "reason": format!("{why:?}")}),
                now,
            )?;
            record(tx, &start, &[(target, start.branch.clone(), None)], now)
        })?);
    }
    Ok(events)
}

/// The finished goals in Auto that nobody tried to land yet. A draft PR is always the person's.
fn waiting_in_auto(
    conn: &Connection,
    repo: &str,
) -> Result<Vec<(String, LandingTarget)>, StoreError> {
    let mut goals = conn.prepare(
        "SELECT id, landing_target = 'main' FROM goals \
         WHERE repo_id = ?1 AND state = 'done' AND phase = 'briefing' \
           AND approval_mode = 'auto' AND landing_target IN ('branch', 'main') \
           AND NOT EXISTS (SELECT 1 FROM landings l WHERE l.goal_id = goals.id) \
         ORDER BY id",
    )?;
    let rows = goals.query_map([repo], |r| {
        let to_main: bool = r.get(1)?;
        let target = if to_main {
            LandingTarget::Main
        } else {
            LandingTarget::Branch
        };
        Ok((r.get(0)?, target))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The one banner about where the goal is in the person's repository.
fn banner(goal_id: &str, message: MessageRef) -> UxEventBody {
    UxEventBody::Banner {
        banner: Banner {
            banner_id: format!("landing:{goal_id}"),
            kind: "landing".to_owned(),
            message,
            expires_at: None,
        },
    }
}

fn said<const N: usize>(key: MessageKey, args: [(&str, Scalar); N]) -> MessageRef {
    MessageRef {
        key,
        args: args.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
        text_args: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::landing::lures::git;
    use super::super::landing::tests::Repos;
    use super::super::resident::tests::apply_policy;
    use super::*;

    /// G3 is finished and has its briefing.
    fn finished(repos: &Repos) -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', 1.0)",
                (repos.source.to_str(), repos.canonical.to_str()),
            )?;
            work::insert_goal(
                tx,
                &work::NewGoal {
                    id: "G3",
                    repo_id: "R1",
                    prompt: "notes",
                    state: "done",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(1.0),
                },
                1.0,
            )?;
            v4::set_goal_phase(tx, "G3", "briefing", 2.0)
        })
        .unwrap();
        (dir, conn)
    }

    fn to_branch(conn: &mut Connection, repos: &Repos) -> (String, End) {
        let start = Start::of(conn, "G3", &repos.guard).unwrap().unwrap();
        let (end, _) = land(conn, &start, LandingTarget::Branch, &repos.guard, 3.0).unwrap();
        (start.branch, end)
    }

    #[test]
    fn a_branch_the_person_moved_on_gives_way_to_the_offered_name() {
        let repos = Repos::new("main");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let (_dir, mut conn) = finished(&repos);
        let tip = |name: &str| git(&repos.source, &["rev-parse", name]);
        git(&repos.source, &["branch", "orch/G3"]);
        let theirs = tip("orch/G3");

        let (branch, end) = to_branch(&mut conn, &repos);
        assert_eq!(branch, "orch/G3");
        assert!(matches!(end, End::BranchMoved));
        // The next landing goes to the name that refusal offered, and stays there.
        let (branch, end) = to_branch(&mut conn, &repos);
        assert_eq!(branch, "orch/G3-2");
        assert!(matches!(end, End::Landed));
        assert_eq!((tip("orch/G3"), tip("orch/G3-2")), (theirs, sha));
        let next = repos.add_canonical_commit("app.txt", "v3\n", "card 2");
        assert_eq!(to_branch(&mut conn, &repos).0, "orch/G3-2");
        assert_eq!(tip("orch/G3-2"), next);
    }

    fn in_mode(conn: &Connection, mode: &str, target: &str) {
        conn.execute(
            "UPDATE goals SET approval_mode = ?1, landing_target = ?2",
            [mode, target],
        )
        .unwrap();
    }

    fn landings(conn: &Connection) -> Vec<(String, String, String)> {
        let rows = v4::list_landings(conn, "G3").unwrap();
        rows.into_iter()
            .map(|r| (r.target, r.branch, r.state))
            .collect()
    }

    fn row(target: &str, branch: &str, state: &str) -> (String, String, String) {
        (target.to_owned(), branch.to_owned(), state.to_owned())
    }

    #[test]
    fn a_goal_in_auto_lands_by_itself_and_only_once() {
        let repos = Repos::new("main");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let (_dir, mut conn) = finished(&repos);
        in_mode(&conn, "review_important", "branch");
        let alone = |conn: &mut Connection| land_alone(conn, "R1", &repos.guard, 4.0).unwrap();
        assert!(alone(&mut conn).is_empty(), "a person lands it");
        in_mode(&conn, "auto", "draft_pr");
        assert!(alone(&mut conn).is_empty(), "a person makes the PR");

        in_mode(&conn, "auto", "branch");
        assert_eq!(alone(&mut conn).len(), 2);
        assert_eq!(git(&repos.source, &["rev-parse", "orch/G3"]), sha);
        assert_eq!(landings(&conn), [row("branch", "orch/G3", "landed")]);
        let phase = v4::get_goal_v4_meta(&conn, "G3").unwrap().unwrap().phase;
        assert_eq!(phase, "landed");
        assert!(alone(&mut conn).is_empty());
    }

    #[test]
    fn a_landing_of_auto_that_is_refused_waits_for_the_person() {
        // The person's own branch, and a folder that is gone.
        for gone in [false, true] {
            let repos = Repos::new("main");
            repos.add_canonical_commit("app.txt", "v2\n", "card 1");
            let (_dir, mut conn) = finished(&repos);
            in_mode(&conn, "auto", "branch");
            if gone {
                std::fs::remove_dir_all(&repos.source).unwrap();
            } else {
                git(&repos.source, &["branch", "orch/G3"]);
            }
            let events = land_alone(&mut conn, "R1", &repos.guard, 4.0).unwrap();
            assert!(!events.is_empty());
            assert_eq!(landings(&conn), [row("branch", "orch/G3", "failed")]);
            assert!(
                land_alone(&mut conn, "R1", &repos.guard, 5.0)
                    .unwrap()
                    .is_empty()
            );
            let phase = v4::get_goal_v4_meta(&conn, "G3").unwrap().unwrap().phase;
            assert_eq!(phase, "briefing");
        }
    }

    #[test]
    fn auto_lands_on_main_only_past_another_judge() {
        let repos = Repos::new("main");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let (_dir, mut conn) = finished(&repos);
        in_mode(&conn, "auto", "main");
        assert!(
            land_alone(&mut conn, "R1", &repos.guard, 4.0)
                .unwrap()
                .is_empty()
        );
        apply_policy(&mut conn, "[hosts.mac]\nkind = 'mac'\n").unwrap();
        land_alone(&mut conn, "R1", &repos.guard, 5.0).unwrap();
        assert_eq!(landings(&conn), [row("main", "main", "landed")]);
        assert_eq!(git(&repos.source, &["rev-parse", "main"]), sha);
    }

    #[test]
    fn a_branch_that_is_free_again_is_used() {
        let repos = Repos::new("main");
        let (_dir, mut conn) = finished(&repos);
        git(&repos.source, &["branch", "orch/G3"]);
        repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        assert!(matches!(to_branch(&mut conn, &repos).1, End::BranchMoved));
        git(&repos.source, &["branch", "-D", "orch/G3"]);
        let (branch, end) = to_branch(&mut conn, &repos);
        assert_eq!(branch, "orch/G3");
        assert!(matches!(end, End::Landed));
    }
}
