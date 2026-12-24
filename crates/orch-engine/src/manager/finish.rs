//! A finished goal goes into the person's repository, and the landing is written down
//! (DESIGN.md §25.6).

use std::collections::BTreeMap;
use std::path::Path;

use orch_contract::{
    Banner, DisplayText, LandingStateKind, LandingTarget, MessageKey, MessageRef, Scalar,
    TextOrigin, UxEventBody,
};
use orch_store::work::RepoRow;
use orch_store::{Connection, StoreError, read, v4, work};

use super::landing::{self, FallbackReason, LandingError, LandingOutcome, LandingRequest};
use crate::human::handler::count_dirty_files;
use crate::phase0::folder::FolderGuard;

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
    let landed = matches!(end, End::Landed);
    let mut events = orch_store::write(conn, |tx| {
        let mut events = Vec::with_capacity(tried.len() + 1);
        for (target, branch, sha) in &tried {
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
            events.push(UxEventBody::Landing {
                goal_id: start.goal_id.clone(),
                landing_seq: i64::try_from(rows).unwrap_or(i64::MAX),
                target: *target,
                state: if sha.is_some() {
                    LandingStateKind::Landed
                } else {
                    LandingStateKind::Failed
                },
            });
        }
        if landed {
            v4::set_goal_phase(tx, &start.goal_id, "landed", now)?;
        }
        Ok(events)
    })?;
    events.push(banner(&start.goal_id, message));
    Ok((end, events))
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
