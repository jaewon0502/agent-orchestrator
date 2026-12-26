//! A finished goal goes into the person's repository, and the landing is written down
//! (DESIGN.md §25.6). A person's choice and Auto (§24.3) both land here.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use orch_contract::{
    Banner, DisplayText, FolderKind, JudgeDiversity, LandingStateKind, LandingTarget, MessageKey,
    MessageRef, Scalar, TextOrigin, UxEventBody,
};
use orch_store::work::RepoRow;
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read, v4, work};
use serde_json::json;

use super::applied;
use super::engine::event;
use super::landing::{self, FallbackReason, LandingError, LandingOutcome, LandingRequest};
use crate::events::Level;
use crate::human::handler::{count_dirty_files, judge_diversity};
use crate::phase0::folder::{self, FolderGuard};
use crate::policy::control::ControlConfig;
use crate::uxview::briefing::refresh_landing;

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
    /// Whether the repository is a folder that was empty at the start and filled up before the
    /// Seed was put there (§25.3 step 6). It is still no repository: a landing that a person
    /// confirms makes it one, and Auto leaves it to them.
    pub filled_up: bool,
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
        let filled_up = v4::get_repo_profile(conn, &repo.id)?
            .is_some_and(|p| p.source_kind == FolderKind::Empty.as_str())
            && matches!(
                folder::inspect_within(&repo.source_path, guard, Duration::ZERO).kind,
                FolderKind::Empty | FolderKind::Plain
            );
        Ok(Some(Self {
            goal_id: goal_id.to_owned(),
            repo,
            branch,
            landed,
            filled_up,
        }))
    }

    /// The same landing on the branch the person named instead.
    pub(crate) fn on(mut self, conn: &Connection, branch: &str) -> Result<Self, StoreError> {
        if self.branch != branch {
            self.landed = v4::list_landings(conn, &self.goal_id)?
                .into_iter()
                .rev()
                .filter(|row| row.branch == branch)
                .find_map(|row| row.sha);
            branch.clone_into(&mut self.branch);
        }
        Ok(self)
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
                on_main(&ref_name)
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
                    let dirty = count_dirty_files(Path::new(&start.repo.source_path), guard);
                    said(
                        MessageKey::BriefLandingFallbackDirty,
                        [("dirty_files", Scalar::Int(dirty)), fallback],
                    )
                }
                FallbackReason::NotFastForward => {
                    said(MessageKey::BriefLandingFallbackNotFf, [fallback])
                }
                FallbackReason::Held => said(MessageKey::BriefLandingFallbackHeld, [fallback]),
                FallbackReason::Filter => said(MessageKey::BriefLandingFallbackFilter, [fallback]),
                FallbackReason::GitRefused => said(MessageKey::BriefLandingFallbackGit, [fallback]),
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
    events.push(banner(&start.goal_id, message, None));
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
    let events = tried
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
        .collect::<Result<_, StoreError>>()?;
    refresh_landing(tx, &start.goal_id)?;
    Ok(events)
}

/// What the screens hear once the branch that `goal_id` had landed on has its undo: the landing
/// row that says so. Nothing for a goal that never landed, or whose other merges stay landed.
pub(crate) fn taken_back(conn: &Connection, goal_id: &str) -> Vec<UxEventBody> {
    let last = v4::list_landings(conn, goal_id).map(|mut rows| rows.pop());
    let Ok(Some(last)) = last else {
        return Vec::new();
    };
    if last.state != LandingStateKind::Reverted.as_str() {
        return Vec::new();
    }
    let (target, message) = if last.target == LandingTarget::Main.as_str() {
        let key = MessageKey::BriefLandingRevertedMain;
        let line = MessageRef {
            key,
            ..on_main(&last.branch)
        };
        (LandingTarget::Main, line)
    } else {
        let branch = [("ref", Scalar::Str(last.branch))];
        let line = said(MessageKey::BriefLandingRevertedBranch, branch);
        (LandingTarget::Branch, line)
    };
    vec![
        UxEventBody::Landing {
            goal_id: goal_id.to_owned(),
            landing_seq: last.landing_seq,
            target,
            state: LandingStateKind::Reverted,
        },
        banner(goal_id, message, None),
    ]
}

/// Whether the settings leave a goal more than its own model to judge it. With one model it
/// lands on a branch only (§23.1).
pub(super) fn judged_by_another(config: &ControlConfig) -> bool {
    matches!(
        judge_diversity(config),
        JudgeDiversity::CrossVendor | JudgeDiversity::SameVendorDiffModel
    )
}

/// Let Auto land the goal by itself, in the step that finishes it. A goal that an older version
/// finished has no such word: none of those versions landed one without the person.
pub(super) fn lands_alone(tx: &Transaction<'_>, goal_id: &str, now: f64) -> Result<(), StoreError> {
    kv_set(tx, &alone_key(goal_id), &json!(true), now)
}

/// Leave the landing of the goal to the person, also in Auto.
pub(crate) fn leaves_landing(tx: &Transaction<'_>, goal_id: &str) -> Result<(), StoreError> {
    tx.execute("DELETE FROM kv WHERE key = ?1", [&alone_key(goal_id)])?;
    Ok(())
}

fn alone_key(goal_id: &str) -> String {
    format!("goal:{goal_id}:lands_alone")
}

/// The word of [`lands_alone`] once git gave no answer to a first try.
const TRIED: &str = "tried";

/// Whether [`land_alone`] has a goal to land.
pub(super) fn waits_in_auto(conn: &Connection, repo: &str) -> Result<bool, StoreError> {
    Ok(!waiting_in_auto(conn, repo)?.is_empty())
}

/// Land the finished goals of `repo` that are in Auto where their design says (§24.3), and on a
/// branch instead of `main` when no other model is left to judge (§32.2). One that is refused
/// stays with the person: its failed row keeps this from trying it again. When git only gave no
/// answer about the person's repository, the next step tries once more before that.
pub(super) fn land_alone(
    conn: &mut Connection,
    repo: &str,
    guard: &FolderGuard,
    now: f64,
) -> Result<Vec<UxEventBody>, StoreError> {
    let mut events = Vec::new();
    for (goal_id, mut target) in waiting_in_auto(conn, repo)? {
        let Some(start) = Start::of(conn, &goal_id, guard)? else {
            continue;
        };
        let warn = |tx: &Transaction<'_>, log| {
            let ids = [("goal", goal_id.as_str()), ("repo", repo)];
            event(tx, "goal_state", Level::Warn, &ids, log, now)
        };
        let alone = target == LandingTarget::Main
            && !applied::control_of(conn).is_some_and(|c| judged_by_another(&c));
        if alone {
            target = LandingTarget::Branch;
            let log = json!({"state": "done", "landing": "branch", "reason": "one_judge_model"});
            orch_store::write(conn, |tx| warn(tx, log))?;
        }
        let (end, mut landed) = land(conn, &start, target, guard, now)?;
        if alone && matches!(end, End::Landed) {
            let fallback = [("fallback", Scalar::Str(start.branch.clone()))];
            let why = said(MessageKey::BriefLandingFallbackOneJudge, fallback);
            landed.pop();
            landed.push(banner(&goal_id, why, None));
        }
        events.extend(landed);
        let End::Refused(why) = end else {
            continue;
        };
        let (reason, detail) = why.reason();
        let word = alone_key(&goal_id);
        let again = matches!(why, LandingError::NoAnswer { .. })
            && read::kv_get(conn, &word)? != Some(json!(TRIED));
        let landing = if again { "again" } else { "failed" };
        let log = json!({"state": "done", "landing": landing, "reason": reason, "detail": detail});
        if again {
            orch_store::write(conn, |tx| {
                warn(tx, log)?;
                kv_set(tx, &word, &json!(TRIED), now)
            })?;
            continue;
        }
        let tried = if target == LandingTarget::Main {
            &start.repo.default_branch
        } else {
            &start.branch
        };
        events.extend(orch_store::write(conn, |tx| {
            warn(tx, log)?;
            record(tx, &start, &[(target, tried.clone(), None)], now)
        })?);
        let goal = [("goal_id", Scalar::Str(goal_id.clone()))];
        let failed = said(MessageKey::BriefLandingAutoFailed, goal);
        events.push(banner(&goal_id, failed, None));
    }
    Ok(events)
}

/// The finished goals in Auto that nobody tried to land yet. A draft PR is always the person's,
/// and so is a goal that an older version finished ([`lands_alone`]). The row of an older goal has
/// no target; its confirmed design has.
fn waiting_in_auto(
    conn: &Connection,
    repo: &str,
) -> Result<Vec<(String, LandingTarget)>, StoreError> {
    let mut goals = conn.prepare(
        "WITH waiting AS ( \
           SELECT id, COALESCE(landing_target, ( \
             SELECT json_extract(b.contracts_json, '$.work.landing.target') FROM blueprints b \
             WHERE b.goal_id = goals.id AND b.confirmed_at IS NOT NULL \
             ORDER BY b.version DESC LIMIT 1)) AS target \
           FROM goals \
           WHERE repo_id = ?1 AND state = 'done' AND phase = 'briefing' \
             AND approval_mode = 'auto' \
             AND EXISTS (SELECT 1 FROM kv WHERE key = 'goal:' || goals.id || ':lands_alone') \
             AND NOT EXISTS (SELECT 1 FROM landings l WHERE l.goal_id = goals.id)) \
         SELECT id, target = 'main' FROM waiting \
         WHERE target IN ('branch', 'main') ORDER BY id",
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
fn banner(goal_id: &str, message: MessageRef, expires_at: Option<f64>) -> UxEventBody {
    UxEventBody::Banner {
        banner: Banner {
            banner_id: format!("landing:{goal_id}"),
            kind: "landing".to_owned(),
            message,
            expires_at,
        },
    }
}

fn on_main(branch: &str) -> MessageRef {
    MessageRef {
        key: MessageKey::BriefLandingDoneMain,
        args: BTreeMap::new(),
        text_args: BTreeMap::from([(
            "branch".to_owned(),
            DisplayText::new(branch, TextOrigin::Engine),
        )]),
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
    use crate::uxview::briefing::{
        decode_raw_briefing, generate_goal_done_briefing, generate_plain_briefing,
    };
    use orch_contract::ActionKind;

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
        finished_here(conn);
    }

    /// The goal was finished by a version that lands goals by itself.
    fn finished_here(conn: &Connection) {
        conn.execute(
            "INSERT OR REPLACE INTO kv (key, value, updated_at) \
             VALUES ('goal:G3:lands_alone', 'true', 2.0)",
            [],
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

    /// Nobody would hear of a change that is hard to undo.
    #[test]
    fn a_goal_whose_hard_to_undo_changes_cannot_be_read_is_for_the_person_to_land() {
        let repos = Repos::new("main");
        repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let (_dir, mut conn) = finished(&repos);
        in_mode(&conn, "auto", "branch");
        conn.execute_batch(
            "INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
                 VALUES ('L1', 'R1', '[]', '[]', 1, 1);
             INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state,
                     created_at, updated_at)
                 VALUES ('C00001', 'G3', 'R1', 'L1', 'a', 'chore', '{}', 'merged', 1, 1);
             INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha,
                     start_tree, result_tree, outcome, started_at, one_way_json)
                 VALUES ('A00001', 'C00001', 'L1', 'R1', 'o', 'local', 'b', 's', 't',
                     'succeeded', 1, '{');",
        )
        .unwrap();
        assert!(generate_goal_done_briefing(&mut conn, None, "G3", 0.7, 2.0).is_err());
        assert!(waits_in_auto(&conn, "R1").unwrap());
        generate_plain_briefing(&mut conn, None, "G3", 0.7, 2.0).unwrap();
        assert!(!waits_in_auto(&conn, "R1").unwrap());
        assert!(matches!(to_branch(&mut conn, &repos).1, End::Landed));
        assert_eq!(landing(&conn).state, LandingStateKind::Landed);
    }

    /// What the event log says about the landings of Auto.
    fn reasons(conn: &Connection) -> Vec<(String, String)> {
        let sql = "SELECT json_extract(payload, '$.landing'), json_extract(payload, '$.reason') \
                   FROM events WHERE kind = 'goal_state' ORDER BY id";
        let mut q = conn.prepare(sql).unwrap();
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    /// What the last banner of `events` says.
    fn last_told(events: &[UxEventBody]) -> MessageRef {
        match events.last() {
            Some(UxEventBody::Banner { banner }) => banner.message.clone(),
            other => panic!("no banner: {other:?}"),
        }
    }

    #[test]
    fn a_landing_of_auto_that_is_refused_waits_for_the_person() {
        // The person's own branch, and a folder that is gone.
        for (target, gone, tried) in [
            ("branch", false, "orch/G3"),
            ("branch", true, "orch/G3"),
            ("main", true, "main"),
        ] {
            let repos = Repos::new("main");
            repos.add_canonical_commit("app.txt", "v2\n", "card 1");
            let (_dir, mut conn) = finished(&repos);
            apply_policy(&mut conn, "[hosts.mac]\nkind = 'mac'\n").unwrap();
            generate_goal_done_briefing(&mut conn, None, "G3", 0.7, 2.0).unwrap();
            in_mode(&conn, "auto", target);
            if gone {
                std::fs::remove_dir_all(&repos.source).unwrap();
            } else {
                git(&repos.source, &["branch", "orch/G3"]);
            }
            let events = land_alone(&mut conn, "R1", &repos.guard, 4.0).unwrap();
            // A branch that is the person's own has a name to offer.
            let told = if gone {
                MessageKey::BriefLandingAutoFailed
            } else {
                MessageKey::BriefLandingBranchMoved
            };
            assert_eq!(last_told(&events).key, told);
            assert_eq!(landings(&conn), [row(target, tried, "failed")]);
            assert_eq!(
                (landing(&conn).state, landing(&conn).r#ref.as_deref()),
                (LandingStateKind::Failed, Some(tried))
            );
            let why = ("failed".to_owned(), "invalid_repository".to_owned());
            assert_eq!(reasons(&conn), if gone { vec![why] } else { vec![] });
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
    fn a_landing_of_auto_that_git_did_not_answer_is_tried_once_more() {
        use crate::phase0::git::testing::leave_unanswered;
        for answers_then in [true, false] {
            let repos = Repos::new("main");
            let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
            let (_dir, mut conn) = finished(&repos);
            in_mode(&conn, "auto", "branch");
            let alone = |conn: &mut Connection| land_alone(conn, "R1", &repos.guard, 4.0).unwrap();
            leave_unanswered(Some("--is-shallow"));
            assert!(alone(&mut conn).is_empty(), "nobody is told yet");
            assert!(landings(&conn).is_empty());
            assert!(waits_in_auto(&conn, "R1").unwrap());
            let again = ("again".to_owned(), "no_answer".to_owned());
            assert_eq!(reasons(&conn), std::slice::from_ref(&again));

            if answers_then {
                leave_unanswered(None);
            }
            let events = alone(&mut conn);
            leave_unanswered(None);
            if answers_then {
                assert_eq!(landings(&conn), [row("branch", "orch/G3", "landed")]);
                assert_eq!(git(&repos.source, &["rev-parse", "orch/G3"]), sha);
                assert_eq!(reasons(&conn), [again]);
            } else {
                assert_eq!(last_told(&events).key, MessageKey::BriefLandingAutoFailed);
                assert_eq!(landings(&conn), [row("branch", "orch/G3", "failed")]);
                let failed = ("failed".to_owned(), "no_answer".to_owned());
                assert_eq!(reasons(&conn), [again, failed]);
                let sql = "SELECT json_extract(payload, '$.detail') FROM events \
                           WHERE kind = 'goal_state' ORDER BY id DESC LIMIT 1";
                let detail: String = conn.query_row(sql, [], |r| r.get(0)).unwrap();
                let why = "git cannot say whether it is a shallow clone: git ran past its time";
                assert_eq!(detail, why);
            }
            assert!(!waits_in_auto(&conn, "R1").unwrap());
        }
    }

    #[test]
    fn auto_lands_on_main_only_past_another_judge() {
        for judged in [false, true] {
            let repos = Repos::new("main");
            let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
            let (_dir, mut conn) = finished(&repos);
            in_mode(&conn, "auto", "main");
            if judged {
                apply_policy(&mut conn, "[hosts.mac]\nkind = 'mac'\n").unwrap();
            }
            let events = land_alone(&mut conn, "R1", &repos.guard, 5.0).unwrap();
            let told = last_told(&events);
            let on_main = git(&repos.source, &["rev-parse", "main"]) == sha;
            assert_eq!(on_main, judged);
            if judged {
                assert_eq!(told.key, MessageKey::BriefLandingDoneMain);
                assert_eq!(landings(&conn), [row("main", "main", "landed")]);
                assert!(reasons(&conn).is_empty());
            } else {
                // With one model left the goal lands where a new one would, and the person and
                // the log are told why.
                assert_eq!(told.key, MessageKey::BriefLandingFallbackOneJudge);
                assert_eq!(told.args["fallback"], Scalar::Str("orch/G3".into()));
                assert_eq!(landings(&conn), [row("branch", "orch/G3", "landed")]);
                assert_eq!(git(&repos.source, &["rev-parse", "orch/G3"]), sha);
                let why = ("branch".to_owned(), "one_judge_model".to_owned());
                assert_eq!(reasons(&conn), [why]);
            }
        }
    }

    /// No version before landed a goal in Auto by itself, so nobody agreed to it for those.
    #[test]
    fn a_goal_that_an_older_version_finished_is_landed_by_the_person() {
        for target in ["branch", "main"] {
            let repos = Repos::new("main");
            repos.add_canonical_commit("app.txt", "v2\n", "card 1");
            let before = git(&repos.source, &["for-each-ref"]);
            let (_dir, mut conn) = finished(&repos);
            apply_policy(&mut conn, "[hosts.mac]\nkind = 'mac'\n").unwrap();
            in_mode(&conn, "auto", target);
            conn.execute("DELETE FROM kv WHERE key = 'goal:G3:lands_alone'", [])
                .unwrap();
            assert!(!waits_in_auto(&conn, "R1").unwrap());
            assert!(
                land_alone(&mut conn, "R1", &repos.guard, 4.0)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(git(&repos.source, &["for-each-ref"]), before);
            assert!(landings(&conn).is_empty());
            // The person is asked, and may still land it.
            let facts = crate::uxview::EngineFacts::new("run", 4.0);
            let seen = crate::uxview::snapshot(&conn, &facts, 4.0, &mut Default::default());
            let todo = seen.unwrap().todo;
            let mut rows = todo.decide_now.iter().chain(&todo.fyi);
            assert!(rows.any(|row| row.item_id == "landing_pending:G3"));
            assert!(matches!(to_branch(&mut conn, &repos).1, End::Landed));
        }
    }

    #[test]
    fn a_goal_from_before_its_target_was_stored_lands_where_its_design_says() {
        let repos = Repos::new("main");
        let sha = repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let (_dir, mut conn) = finished(&repos);
        conn.execute("UPDATE goals SET approval_mode = 'auto'", [])
            .unwrap();
        finished_here(&conn);
        let alone = |conn: &mut Connection| land_alone(conn, "R1", &repos.guard, 4.0).unwrap();
        assert!(alone(&mut conn).is_empty(), "nothing says where");
        for (version, target, confirmed) in [(1, "branch", Some(1.0)), (2, "main", None)] {
            let contracts = json!({"work": {"landing": {"target": target}}}).to_string();
            conn.execute(
                "INSERT INTO blueprints (goal_id, version, hash, form, approval_mode, \
                 summary_json, contracts_json, skeleton_json, field_origins_json, quality_json, \
                 violations_json, applied_skills_json, origin, confirmed_at, confirmed_by, \
                 created_at) VALUES ('G3', ?1, 'h', 'cli', 'auto', '{}', ?2, '[]', '{}', '{}', \
                 '[]', '[]', 'model', ?3, iif(?3 IS NULL, NULL, 'auto'), 1.0)",
                (version, contracts, confirmed),
            )
            .unwrap();
        }
        assert!(!alone(&mut conn).is_empty());
        assert_eq!(landings(&conn), [row("branch", "orch/G3", "landed")]);
        assert_eq!(git(&repos.source, &["rev-parse", "orch/G3"]), sha);
    }

    fn briefing(conn: &Connection) -> orch_contract::Briefing {
        let id = v4::latest_goal_briefing_id(conn, "G3").unwrap().unwrap();
        let raw = v4::get_raw_briefing(conn, &id).unwrap().unwrap();
        decode_raw_briefing(&raw).unwrap()
    }

    fn landing(conn: &Connection) -> orch_contract::LandingState {
        briefing(conn).landing.unwrap()
    }

    /// The landing state of the finish briefing, the command to copy and whether it can land.
    fn briefed(conn: &Connection) -> (LandingStateKind, Option<String>, bool) {
        let briefing = briefing(conn);
        let actions = &briefing.actions;
        let copy = actions.iter().find_map(|a| a.copy.as_ref());
        (
            landing(conn).state,
            copy.map(|c| c.display.clone()),
            actions
                .iter()
                .any(|a| a.action == Some(ActionKind::LandingApply)),
        )
    }

    #[test]
    fn the_finish_briefing_follows_the_landing() {
        let repos = Repos::new("main");
        repos.add_canonical_commit("app.txt", "v2\n", "card 1");
        let (_dir, mut conn) = finished(&repos);
        generate_goal_done_briefing(&mut conn, None, "G3", 0.7, 2.0).unwrap();
        assert_eq!(briefed(&conn), (LandingStateKind::NotLanded, None, true));
        to_branch(&mut conn, &repos);
        let switch = Some("git switch orch/G3".to_owned());
        assert_eq!(briefed(&conn), (LandingStateKind::Landed, switch, false));

        // On `main` there is nothing to switch to.
        let (_dir, mut conn) = finished(&repos);
        generate_goal_done_briefing(&mut conn, None, "G3", 0.7, 2.0).unwrap();
        let start = Start::of(&conn, "G3", &repos.guard).unwrap().unwrap();
        land(&mut conn, &start, LandingTarget::Main, &repos.guard, 3.0).unwrap();
        assert_eq!(briefed(&conn), (LandingStateKind::Landed, None, false));
    }

    #[test]
    fn taking_a_landing_back_names_its_branch() {
        let repos = Repos::new("main");
        let (_dir, mut conn) = finished(&repos);
        for (target, branch, key) in [
            ("branch", "orch/G3", MessageKey::BriefLandingRevertedBranch),
            ("main", "main", MessageKey::BriefLandingRevertedMain),
        ] {
            orch_store::write(&mut conn, |tx| {
                v4::insert_landing(
                    tx,
                    &v4::NewLanding {
                        goal_id: "G3",
                        repo_id: "R1",
                        target,
                        branch,
                        remote: None,
                        sha: None,
                        state: "reverted",
                        undo_of_merge_id: None,
                        now: 8.0,
                    },
                )
                .map(drop)
            })
            .unwrap();
            let events = taken_back(&conn, "G3");
            let [
                UxEventBody::Landing { state, .. },
                UxEventBody::Banner { banner },
            ] = events.as_slice()
            else {
                panic!("{events:?}");
            };
            assert_eq!(*state, LandingStateKind::Reverted);
            assert_eq!((banner.message.key, banner.expires_at), (key, None));
        }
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
