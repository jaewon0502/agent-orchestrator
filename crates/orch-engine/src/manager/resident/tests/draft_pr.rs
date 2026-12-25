//! Landing as a draft pull request (§25.6), from the person's key to GitHub. gh is a program of
//! this test and the remote a bare repository in a temp folder, which git reaches over an "ssh"
//! of this test too. No network, no real gh.

use std::path::{Path, PathBuf};

use orch_contract::ids::Kind;
use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionStatus, Banner, ConfirmChallenge, Expect,
    LandingTarget, MessageKey, Scalar, TargetRef, TodoItem, TodoKind,
};
use serde_json::json;

use super::slow_checks::{banner, serve, shown};
use super::*;
use crate::manager::draft_pr::{self, Stage};
use crate::manager::landing::lures::{git, rev};

const URL: &str = "https://github.com/me/app/pull/7";
const SOON: Duration = Duration::from_secs(30);

/// The person's repository with its remote, and the goal G3 merged into canonical main.
struct World {
    _outside: tempfile::TempDir,
    _state: tempfile::TempDir,
    root: PathBuf,
    source: PathBuf,
    remote: PathBuf,
    canonical: PathBuf,
    paths: StatePaths,
    db: Connection,
}

fn script(path: &Path, text: &str) -> Test {
    fs::write(path, format!("#!/bin/sh\nPATH=/usr/bin:/bin\n{text}"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

impl World {
    /// A remote with `visibility` on GitHub, that the person can write to.
    fn new(visibility: &str) -> Test<Self> {
        let outside = tempfile::tempdir()?;
        let root = outside.path().canonicalize()?;
        let [source, remote, bin] = ["source", "me/app.git", "bin"].map(|d| root.join(d));
        for dir in [&source, &remote, &bin] {
            fs::create_dir_all(dir)?;
        }
        let real = Tools::from_env().find("git").ok_or("no git")?;
        let (real, here) = (real.display(), root.display());
        let key = "a".repeat(36);
        // The person's own settings name how their ssh is run.
        script(
            &bin.join("git"),
            &format!(
                "echo \"$*\" >> '{here}/git.log'\n\
                 export GIT_SSH_COMMAND='{here}/bin/ssh'\n\
                 export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1\n\
                 exec '{real}' \"$@\"\n"
            ),
        )?;
        script(
            &bin.join("ssh"),
            &format!(
                "for last; do :; done\n\
                 if [ -e '{here}/down' ]; then\n\
                   [ -e '{here}/leaving' ] && touch '{here}/logged-out'\n\
                   echo 'no route, ghp_{key}' >&2; exit 255\n\
                 fi\n\
                 [ -e '{here}/hang' ] && touch '{here}/hung' && exec sleep 600\n\
                 cd '{here}' && eval \"'{real}' ${{last#git-}}\" || exit\n\
                 case $last in *receive-pack*) [ ! -e '{here}/cut' ];; esac\n"
            ),
        )?;
        script(
            &bin.join("gh"),
            &format!(
                "cd '{here}' && echo \"$*\" >> gh.log\n\
                 if [ -e logged-out ]; then\n\
                   echo 'To get started with GitHub CLI, please run:  gh auth login' >&2\n\
                   exit 4\n\
                 fi\n\
                 case \"$1 $2\" in\n\
                 'repo view') [ -e view-lost ] && rm view-lost && exit 1; cat repo.json ;;\n\
                 'pr list') if [ -e prs.json ]; then cat prs.json; else echo '[]'; fi ;;\n\
                 'pr create')\n\
                   [ -e pr-down ] && exit 1\n\
                   cat > body.md\n\
                   echo '[{{\"url\":\"{URL}\",\"isCrossRepository\":false}}]' > prs.json\n\
                   [ -e pr-lost ] && exit 1\n\
                   echo '{URL}' ;;\n\
                 *) exit 1 ;;\n\
                 esac\n"
            ),
        )?;
        git(&remote, &["init", "-q", "--bare", "-b", "main"]);
        git(&source, &["init", "-q", "-b", "main"]);
        git(&source, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(
            &source,
            &["push", "-q", remote.to_str().ok_or("path")?, "main"],
        );
        git(
            &source,
            &["remote", "add", "origin", "git@github.com:me/app.git"],
        );
        git(
            &source,
            &["update-ref", "refs/remotes/origin/main", "refs/heads/main"],
        );

        let state = tempfile::tempdir()?;
        let (paths, mut db) = startable(state.path())?;
        let canonical = runtime::registered(&paths, &db, "R1")?;
        git(
            &canonical.path,
            &["fetch", "-q", source.to_str().ok_or("path")?, "main"],
        );
        let base = rev(&source, "main").ok_or("no base")?;
        canonical.set_ref(MAIN_REF, &base)?;
        orch_store::write(&mut db, |tx| {
            tx.execute(
                "UPDATE repos SET source_path = ?1, default_branch = 'main'",
                [source.to_str()],
            )?;
            tx.execute("UPDATE cards SET state = 'held'", [])?;
            tx.execute(
                "INSERT INTO goals (id, repo_id, prompt, state, phase, allowed_effects, \
                 created_at, updated_at) VALUES ('G3', 'R1', ?1, 'done', 'briefing', '[]', \
                 90.0, 96.0)",
                ["Add a filter, key AKIAIOSFODNN7EXAMPLE\nMore of it"],
            )?;
            tx.execute(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 created_at, updated_at) VALUES ('C00003', 'G3', 'R1', 'L1', 'C00003', 'chore', \
                 json_object('slug', 'C00003', 'kind', 'chore', 'title', \
                 'Ask @octocat ```for``` it', 'instructions', 'i'), 'merged', 90.0, 95.0)",
                [],
            )?;
            Ok(())
        })?;
        let world = Self {
            _outside: outside,
            _state: state,
            root,
            source,
            remote,
            canonical: canonical.path,
            paths,
            db,
        };
        world.on_github(visibility, "WRITE")?;
        let sha = world.merge("goal.txt")?;
        world.db.execute(
            "INSERT INTO merges (id, card_id, repo_id, candidate_sha, expected_old_sha, \
             status, enqueued_at, updated_at, merged_at) \
             VALUES ('M3', 'C00003', 'R1', ?1, ?2, 'merged', 92.0, 95.0, 95.0)",
            (&sha, &base),
        )?;
        Ok(world)
    }

    fn on_github(&self, visibility: &str, permission: &str) -> Test {
        let told = json!({
            "nameWithOwner": "me/app", "visibility": visibility, "isArchived": false,
            "viewerPermission": permission, "defaultBranchRef": {"name": "main"},
        });
        Ok(fs::write(self.root.join("repo.json"), told.to_string())?)
    }

    /// One more commit on canonical main, as a merged card makes one.
    fn merge(&self, name: &str) -> Test<String> {
        let scratch = tempfile::tempdir()?;
        let dir = scratch.path().canonicalize()?;
        let canonical = self.canonical.to_str().ok_or("path")?;
        git(&dir, &["clone", "-q", "-b", "main", canonical, "c"]);
        let clone = dir.join("c");
        fs::write(clone.join(name), "work\n")?;
        git(&clone, &["add", "."]);
        git(&clone, &["commit", "-q", "-m", name]);
        git(&clone, &["push", "-q", "origin", "HEAD:main"]);
        Ok(rev(&self.canonical, "main").ok_or("no main")?)
    }

    fn flag(&self, name: &str) -> Test {
        Ok(fs::write(self.root.join(name), "")?)
    }

    fn unflag(&self, name: &str) -> Test {
        Ok(fs::remove_file(self.root.join(name))?)
    }

    fn tools(&self) -> Tools {
        Tools::new(self.root.join("bin").into_os_string())
    }

    fn log(&self, name: &str) -> Vec<String> {
        let text = fs::read_to_string(self.root.join(name)).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    fn created(&self) -> usize {
        let calls = self.log("gh.log");
        calls.iter().filter(|c| c.starts_with("pr create")).count()
    }

    fn pushes(&self) -> usize {
        let calls = self.log("git.log");
        calls.iter().filter(|c| c.contains(" push ")).count()
    }

    /// What the remote holds, as `<name> <commit>`.
    fn refs(&self) -> Vec<String> {
        let format = "--format=%(refname) %(objectname)";
        let told = git(&self.remote, &["for-each-ref", format]);
        told.lines().map(str::to_owned).collect()
    }

    /// Run `work` with a manager that has looked at the remote, and a screen.
    fn managed<T>(&self, work: impl FnOnce(&mut Manager<'_>) -> Test<T>) -> Test<T> {
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let resident = resident_at(&self.paths, &clock, &mut measure)?.with_tools(self.tools());
        let mut manager = Manager { resident, asked: 0 };
        let board = Board::new().with_undo_check(|_, _| Ok(true));
        serve(&mut manager.resident, board)?;
        manager.until(|m| Ok(draft_pr::found(&m.resident.conn, "R1")?.is_some()))?;
        work(&mut manager)
    }
}

struct Manager<'a> {
    resident: Resident<'a, Seats>,
    asked: usize,
}

impl Manager<'_> {
    fn until(&mut self, done: impl Fn(&Self) -> Test<bool>) -> Test {
        let since = Instant::now();
        loop {
            self.resident.step(&mut Nothing::default())?;
            if done(self)? {
                return Ok(());
            }
            assert!(since.elapsed() < SOON, "it never came");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Until the push has ended, whichever way.
    fn settled(&mut self) -> Test {
        self.until(|m| Ok(m.draft()?.stage != Stage::Going))
    }

    fn draft(&self) -> Test<draft_pr::Draft> {
        Ok(draft_pr::of_goal(&self.resident.conn, "G3")?.ok_or("no draft PR")?)
    }

    fn row(&self, kind: TodoKind) -> Test<Option<TodoItem>> {
        let todo = shown(&self.resident)?.todo;
        let mut rows = todo.decide_now.into_iter().chain(todo.fyi);
        Ok(rows.find(|i| i.kind == kind))
    }

    /// The places the landing row offers, and what it says of the draft PR.
    fn offered(&self) -> Test<(Vec<String>, Option<String>)> {
        let row = self
            .row(TodoKind::LandingPending)?
            .ok_or("no landing row")?;
        let choices = &row.actions[0].params[0].choices;
        let choices = choices.iter().map(|c| c.value.clone()).collect();
        Ok((choices, row.detail.map(|d| d.text)))
    }

    /// Send `params` from the row of `kind` as the screen does.
    fn send(&mut self, kind: Option<TodoKind>, params: ActionParams) -> Test<ActionResponse> {
        self.asked += 1;
        let row = match kind {
            Some(kind) => Some(self.row(kind)?.ok_or("no such row")?),
            None => None,
        };
        let req = ActionRequest {
            request_id: format!("r-{}", self.asked),
            action: params.action(),
            target: row.as_ref().and_then(|r| r.target.clone()),
            item_id: row.as_ref().map(|r| r.item_id.clone()),
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: row.map(|r| r.version),
                blueprint: None,
                merge_id: None,
            },
        };
        let now = self.resident.clock.now();
        let humans = self.resident.humans.as_ref().ok_or("no screens")?;
        let board = humans.desk.board();
        board
            .answer(&mut self.resident.conn, &humans.facts, &req, 0, now)
            .map_err(|e| format!("{e:?}").into())
    }

    /// What the engine asks before it does `params`.
    fn question(&mut self, kind: Option<TodoKind>, params: ActionParams) -> Test<ConfirmChallenge> {
        let answer = self.send(kind, params)?;
        let said = format!("{answer:?}");
        Ok(answer.challenge.ok_or(said)?)
    }

    fn yes(&mut self, asked: ConfirmChallenge) -> Test<ActionStatus> {
        let challenge_id = asked.challenge_id;
        Ok(self
            .send(None, ActionParams::Confirm { challenge_id })?
            .status)
    }

    fn choose(&mut self) -> Test<ActionStatus> {
        let asked = self.question(Some(TodoKind::LandingPending), draft(None))?;
        self.yes(asked)
    }

    fn landing(&self) -> Test<Option<Banner>> {
        banner(&self.resident, "landing:G3")
    }
}

fn draft(branch: Option<&str>) -> ActionParams {
    ActionParams::LandingApply {
        goal_id: "G3".into(),
        target: LandingTarget::DraftPr,
        branch: branch.map(str::to_owned),
    }
}

fn decide(decision: &str) -> ActionParams {
    ActionParams::Se4Decide {
        item_id: "se4_approval:G3".into(),
        decision: decision.into(),
    }
}

fn row(db: &Connection) -> Test<(String, String, Option<String>, String)> {
    Ok(db.query_row(
        "SELECT target, state, remote, branch FROM landings ORDER BY id DESC LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?)
}

fn phase(db: &Connection) -> Test<String> {
    Ok(db.query_row("SELECT phase FROM goals WHERE id = 'G3'", [], |r| r.get(0))?)
}

#[test]
fn a_draft_pr_pushes_the_goal_branch_alone_and_says_where_it_is() -> Test {
    let world = World::new("PRIVATE")?;
    let (source, sha) = (&world.source, rev(&world.canonical, "main").ok_or("main")?);
    // What a push could bring along.
    git(source, &["branch", "mine"]);
    git(source, &["tag", "-a", "-m", "t", "v1", "main"]);
    git(source, &["config", "push.followTags", "true"]);
    // A hook of the folder never runs.
    script(
        &source.join(".git/hooks/pre-push"),
        &format!("touch '{}/hooked'\nexit 1\n", world.root.display()),
    )?;
    let main = world.refs();
    world.managed(|m| {
        assert_eq!(
            m.offered()?,
            (
                ["branch", "draft_pr", "main"].map(str::to_owned).to_vec(),
                None
            )
        );
        let asked = m.question(Some(TodoKind::LandingPending), draft(None))?;
        assert!(!asked.human_only);
        assert_eq!(asked.op_label.key, MessageKey::ConfirmLandingDraftPr);
        assert_eq!(asked.op_label.args["commits"], Scalar::Int(1));
        let place = Scalar::Str("origin (github.com/me/app) orch/G3".into());
        assert_eq!(asked.op_label.args["ref"], place);
        assert_eq!(world.refs(), main, "asking changes nothing");

        assert_eq!(m.yes(asked)?, ActionStatus::Accepted);
        m.settled()?;
        let told = m.landing()?.ok_or("no banner")?.message;
        assert_eq!(told.key, MessageKey::BriefLandingDoneDraftPr);
        assert_eq!(told.args["ref"], Scalar::Str(URL.into()));
        assert!(m.row(TodoKind::LandingPending)?.is_none());
        Ok(())
    })?;
    let mut want = main;
    want.push(format!("refs/heads/orch/G3 {sha}"));
    assert_eq!(world.refs(), want);
    assert_eq!(rev(source, "orch/G3"), Some(sha.clone()));
    assert!(!world.root.join("hooked").exists());
    let pushed = world.log("git.log");
    assert!(
        !pushed
            .iter()
            .any(|c| c.contains("force") || c.contains('+'))
    );
    assert_eq!(
        row(&world.db)?,
        (
            "draft_pr".into(),
            "landed".into(),
            Some("origin".into()),
            "orch/G3".into()
        )
    );
    assert_eq!(phase(&world.db)?, "landed");

    let calls = world.log("gh.log");
    let created = calls.iter().find(|c| c.starts_with("pr create"));
    assert_eq!(
        created.ok_or("no PR")?,
        "pr create --draft --repo github.com/me/app --head orch/G3 --base main \
         --title Add a filter, key [REDACTED:aws_access_key_id] --body-file -"
    );
    let body = fs::read_to_string(world.root.join("body.md"))?;
    assert!(body.contains(&sha) && body.contains("titles that a model wrote"));
    // In a code block GitHub tells nobody, and the title cannot end the block.
    assert!(body.contains("```text\nC00003 Ask @octocat '''for''' it\n```"));
    Ok(())
}

#[test]
fn a_remote_that_everyone_can_read_waits_for_the_person_also_in_auto() -> Test {
    let world = World::new("PUBLIC")?;
    let main = world.refs();
    world.db.execute(
        "UPDATE goals SET approval_mode = 'auto', landing_target = 'draft_pr' WHERE id = 'G3'",
        [],
    )?;
    world.managed(|m| {
        // Auto never opens one by itself.
        for _ in 0..5 {
            m.resident.step(&mut Nothing::default())?;
        }
        assert!(draft_pr::of_goal(&m.resident.conn, "G3")?.is_none());

        for decision in ["reject", "approve"] {
            assert_eq!(m.choose()?, ActionStatus::Accepted);
            m.resident.step(&mut Nothing::default())?;
            let row = m.row(TodoKind::Se4Approval)?.ok_or("nothing to approve")?;
            assert_eq!(row.target, TargetRef::new(Kind::Goal, "G3").ok());
            assert_eq!(world.pushes(), 0, "not before the approval");
            assert!(rev(&world.source, "orch/G3").is_none());
            let asked = m.question(Some(TodoKind::Se4Approval), decide(decision))?;
            assert_eq!(asked.human_only, decision == "approve");
            if decision == "reject" {
                assert_eq!(m.yes(asked)?, ActionStatus::Done);
                m.resident.step(&mut Nothing::default())?;
                assert!(m.row(TodoKind::Se4Approval)?.is_none());
                assert_eq!(world.refs(), main);
                continue;
            }
            let place = Scalar::Str("origin (github.com/me/app) orch/G3".into());
            assert_eq!(asked.op_label.key, MessageKey::ConfirmLandingDraftPr);
            assert_eq!(asked.op_label.args["ref"], place);
            assert_eq!(asked.op_label.args["commits"], Scalar::Int(1));

            // More was merged since: it was not what the person read.
            world.merge("other.txt")?;
            assert_eq!(m.yes(asked)?, ActionStatus::Stale);
            m.resident.step(&mut Nothing::default())?;
            assert_eq!(world.pushes(), 0);
            let asked = m.question(Some(TodoKind::Se4Approval), decide(decision))?;
            assert_eq!(asked.op_label.args["commits"], Scalar::Int(2));
            assert_eq!(m.yes(asked)?, ActionStatus::Accepted);
            m.settled()?;
        }
        assert_eq!(m.draft()?.url.as_deref(), Some(URL));
        Ok(())
    })?;
    assert_eq!(world.refs().len(), main.len() + 1);
    Ok(())
}

#[test]
fn without_a_usable_remote_the_row_says_why() -> Test {
    type Break = fn(&World) -> Test;
    let cases: [(&str, Break); 10] = [
        ("no_remote", |w| {
            git(&w.source, &["remote", "remove", "origin"]);
            Ok(())
        }),
        ("no_remote", |w| {
            let elsewhere = "git@gitlab.com:me/app.git";
            git(&w.source, &["remote", "set-url", "origin", elsewhere]);
            Ok(())
        }),
        // A push would go to both.
        ("no_remote", |w| {
            for url in ["git@github.com:me/app.git", "git@github.com:me/other.git"] {
                git(
                    &w.source,
                    &["remote", "set-url", "--add", "--push", "origin", url],
                );
            }
            Ok(())
        }),
        ("folder_config", |w| {
            let lure = format!("touch '{}/lured'; ssh", w.root.display());
            git(&w.source, &["config", "core.sshCommand", &lure]);
            Ok(())
        }),
        // It would get the token of the person's own credential helper.
        ("folder_config", |w| {
            git(&w.source, &["config", "http.proxy", "http://127.0.0.1:9"]);
            Ok(())
        }),
        ("no_gh", |w| Ok(fs::remove_file(w.root.join("bin/gh"))?)),
        ("no_login", |w| w.flag("logged-out")),
        ("no_access", |w| w.unflag("repo.json")),
        ("no_push", |w| w.on_github("PRIVATE", "READ")),
        ("one_judge", |w| {
            let alone = "UPDATE goals SET single_judge_at = 1.0, single_judge_by = 'human'";
            w.db.execute(alone, [])?;
            Ok(())
        }),
    ];
    for (why, spoil) in cases {
        let world = World::new("PRIVATE")?;
        spoil(&world)?;
        world.managed(|m| {
            let (choices, said) = m.offered()?;
            assert_eq!(choices, ["branch", "main"], "{why}");
            assert_eq!(said, Some(format!("draft_pr:{why}")));
            let answer = m.send(Some(TodoKind::LandingPending), draft(None))?;
            assert_eq!(answer.status, ActionStatus::Rejected, "{why}");
            Ok(())
        })?;
        assert!(!world.root.join("lured").exists());
        assert_eq!(world.pushes(), 0);
    }
    Ok(())
}

/// Once the person logged in, the choice comes without a restart.
#[test]
fn a_login_that_came_back_brings_the_choice() -> Test {
    let world = World::new("PRIVATE")?;
    world.flag("logged-out")?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let resident = resident_at(&world.paths, &clock, &mut measure)?.with_tools(world.tools());
    let mut m = Manager { resident, asked: 0 };
    serve(&mut m.resident, Board::new())?;
    m.until(|m| Ok(draft_pr::found(&m.resident.conn, "R1")?.is_some()))?;
    world.unflag("logged-out")?;
    clock.0.set(161.0);
    m.until(|m| Ok(m.offered()?.0.contains(&"draft_pr".to_owned())))
}

#[test]
fn a_push_that_fails_is_told_and_can_be_tried_again() -> Test {
    let world = World::new("PRIVATE")?;
    world.managed(|m| {
        world.flag("down")?;
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        let (choices, said) = m.offered()?;
        assert!(choices.contains(&"draft_pr".to_owned()));
        assert_eq!(said.as_deref(), Some("draft_pr:push_failed"));
        assert!(m.draft()?.pushed.is_none());
        assert_eq!(row(&world.db)?.1, "failed");
        let detail: String = world.db.query_row(
            "SELECT json_extract(payload, '$.detail') FROM events WHERE kind = 'goal_state' \
             ORDER BY n DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        assert!(detail.contains("no route, [REDACTED"), "{detail}");
        assert_eq!(phase(&world.db)?, "briefing");
        assert_eq!(world.created(), 0);

        world.unflag("down")?;
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        assert_eq!(phase(&world.db)?, "landed");
        Ok(())
    })
}

/// What else is merged or found while the question is open is not what the person read.
#[test]
fn a_yes_counts_only_for_the_push_that_was_asked_about() -> Test {
    let world = World::new("PRIVATE")?;
    world.managed(|m| {
        let asked = m.question(Some(TodoKind::LandingPending), draft(None))?;
        assert_eq!(asked.op_label.args["commits"], Scalar::Int(1));
        let sha = world.merge("other.txt")?;
        assert_eq!(m.yes(asked)?, ActionStatus::Stale);
        assert!(draft_pr::of_goal(&m.resident.conn, "G3")?.is_none());

        let asked = m.question(Some(TodoKind::LandingPending), draft(None))?;
        assert_eq!(asked.op_label.args["commits"], Scalar::Int(2));
        let slug = |slug: &str| -> Test {
            let sql = "UPDATE kv SET value = json_set(value, '$.slug', ?1) \
                       WHERE key = 'repo:R1:remote'";
            assert_eq!(world.db.execute(sql, [slug])?, 1);
            Ok(())
        };
        slug("me/other")?;
        assert_eq!(m.yes(asked)?, ActionStatus::Stale);
        slug("me/app")?;
        assert_eq!(world.pushes(), 0);
        assert!(rev(&world.source, "orch/G3").is_none());

        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        assert!(world.refs().contains(&format!("refs/heads/orch/G3 {sha}")));
        Ok(())
    })
}

/// GitHub does not answer the one time it counts, and does right after.
#[test]
fn a_try_that_ended_before_its_push_is_told_although_the_remote_is_fine_again() -> Test {
    let world = World::new("PRIVATE")?;
    world.managed(|m| {
        world.flag("view-lost")?;
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        let looks = || {
            let calls = world.log("gh.log");
            calls.iter().filter(|c| c.starts_with("repo view")).count()
        };
        m.until(|_| Ok(looks() == 3))?;
        for _ in 0..20 {
            m.resident.step(&mut Nothing::default())?;
            std::thread::sleep(Duration::from_millis(10));
        }
        let (choices, said) = m.offered()?;
        assert!(choices.contains(&"draft_pr".to_owned()));
        assert_eq!(said.as_deref(), Some("draft_pr:not_ready"));
        assert_eq!(world.pushes(), 0);

        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        assert_eq!(m.draft()?.url.as_deref(), Some(URL));
        Ok(())
    })
}

#[test]
fn what_stands_in_the_way_now_is_told_before_an_older_failure() -> Test {
    let world = World::new("PRIVATE")?;
    world.flag("down")?;
    world.flag("leaving")?;
    world.managed(|m| {
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        m.until(|m| Ok(m.offered()?.0 == ["branch", "main"]))?;
        let said = m.offered()?.1;
        assert_eq!(said.as_deref(), Some("draft_pr:failed:no_login"));
        Ok(())
    })
}

/// The approval names a branch that the person has checked out by the time they give it.
#[test]
fn an_approval_that_cannot_be_carried_out_gives_the_menu_back() -> Test {
    let world = World::new("PUBLIC")?;
    let approve = |m: &mut Manager<'_>| {
        m.resident.step(&mut Nothing::default())?;
        let asked = m.question(Some(TodoKind::Se4Approval), decide("approve"))?;
        m.yes(asked)
    };
    world.managed(|m| {
        world.flag("down")?;
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        assert_eq!(approve(m)?, ActionStatus::Accepted);
        m.settled()?;
        world.unflag("down")?;

        assert_eq!(m.choose()?, ActionStatus::Accepted);
        git(&world.source, &["switch", "-q", "orch/G3"]);
        assert_eq!(approve(m)?, ActionStatus::Rejected);
        m.resident.step(&mut Nothing::default())?;
        assert!(m.row(TodoKind::Se4Approval)?.is_none());
        let told = m.landing()?.ok_or("no banner")?.message;
        assert_eq!(told.args["suggest"], Scalar::Str("orch/G3-2".into()));

        let there = draft(Some("orch/G3-2"));
        let asked = m.question(Some(TodoKind::LandingPending), there)?;
        assert_eq!(m.yes(asked)?, ActionStatus::Accepted);
        assert_eq!(approve(m)?, ActionStatus::Accepted);
        m.settled()?;
        assert_eq!(m.draft()?.order.branch, "orch/G3-2");
        assert_eq!(m.draft()?.url.as_deref(), Some(URL));
        Ok(())
    })
}

/// orch had moved the branch here before the push failed, so an undo takes it back.
#[test]
fn an_undo_after_a_failed_push_reaches_the_branch_here() -> Test {
    let world = World::new("PRIVATE")?;
    world.managed(|m| {
        world.flag("down")?;
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        let undo = ActionParams::UndoGoal {
            goal_id: "G3".into(),
        };
        let asked = m.question(None, undo)?;
        assert_eq!(m.yes(asked)?, ActionStatus::Accepted);
        m.until(|_| Ok(phase(&world.db)? == "running"))?;
        let main = rev(&world.canonical, "main");
        assert_eq!(rev(&world.source, "orch/G3"), main);
        let told = m.landing()?.ok_or("no banner")?.message;
        assert_eq!(told.key, MessageKey::BriefLandingRevertedBranch);
        assert_eq!(banner(&m.resident, "remote:G3")?, None);
        Ok(())
    })
}

/// The connection ends after GitHub took the commits, or after it opened the pull request.
#[test]
fn an_answer_that_is_lost_makes_nothing_twice() -> Test {
    for lost in ["cut", "pr-lost"] {
        let world = World::new("PRIVATE")?;
        world.flag(lost)?;
        world.managed(|m| {
            assert_eq!(m.choose()?, ActionStatus::Accepted);
            m.settled()?;
            assert_eq!(m.draft()?.url.as_deref(), Some(URL), "{lost}");
            Ok(())
        })?;
        assert_eq!((world.pushes(), world.created()), (1, 1), "{lost}");
    }
    Ok(())
}

#[test]
fn a_push_without_its_pull_request_is_told_and_goes_on_from_there() -> Test {
    let world = World::new("PRIVATE")?;
    world.managed(|m| {
        world.flag("pr-down")?;
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        assert_eq!(m.offered()?.1.as_deref(), Some("draft_pr:pr_failed"));
        assert!(m.draft()?.pushed.is_some());

        world.unflag("pr-down")?;
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        assert_eq!(m.draft()?.url.as_deref(), Some(URL));
        Ok(())
    })?;
    assert_eq!(world.pushes(), 1);
    Ok(())
}

#[test]
fn a_pull_request_that_is_open_already_is_used() -> Test {
    let world = World::new("PRIVATE")?;
    // One of the same name from a fork is another's.
    let open = json!([
        {"url": "https://github.com/me/app/pull/3", "isCrossRepository": true},
        {"url": "https://github.com/me/app/pull/4", "isCrossRepository": false},
    ]);
    fs::write(world.root.join("prs.json"), open.to_string())?;
    world.managed(|m| {
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        let url = m.draft()?.url;
        assert_eq!(url.as_deref(), Some("https://github.com/me/app/pull/4"));
        Ok(())
    })?;
    assert_eq!(world.created(), 0);
    Ok(())
}

#[test]
fn a_branch_with_other_commits_stays_and_another_name_is_offered() -> Test {
    let world = World::new("PRIVATE")?;
    let scratch = tempfile::tempdir()?;
    let theirs = scratch.path().canonicalize()?;
    git(&theirs, &["init", "-q", "-b", "x"]);
    git(&theirs, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
    let remote = world.remote.to_str().ok_or("path")?;
    git(&theirs, &["push", "-q", remote, "x:refs/heads/orch/G3"]);
    let before = world.refs();
    world.managed(|m| {
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        assert_eq!(world.refs(), before);
        assert_eq!(m.offered()?.1.as_deref(), Some("draft_pr:branch_taken"));
        let told = m.landing()?.ok_or("no banner")?.message;
        assert_eq!(told.key, MessageKey::BriefLandingBranchMoved);
        assert_eq!(told.args["suggest"], Scalar::Str("orch/G3-2".into()));

        let there = draft(Some("orch/G3-2"));
        let asked = m.question(Some(TodoKind::LandingPending), there)?;
        assert_eq!(m.yes(asked)?, ActionStatus::Accepted);
        m.settled()?;
        assert_eq!(m.draft()?.url.as_deref(), Some(URL));
        Ok(())
    })?;
    let after = world.refs();
    assert!(before.iter().all(|r| after.contains(r)));
    assert_eq!(after.len(), before.len() + 1);
    Ok(())
}

/// The next manager goes on with what the person had said yes to.
#[test]
fn a_restart_in_the_middle_goes_on() -> Test {
    let world = World::new("PUBLIC")?;
    let since = Instant::now();
    world.managed(|m| {
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.resident.step(&mut Nothing::default())?;
        let asked = m.question(Some(TodoKind::Se4Approval), decide("approve"))?;
        assert_eq!(m.yes(asked)?, ActionStatus::Accepted);
        // Nothing else of the goal's branch goes on meanwhile.
        let undo = ActionParams::UndoGoal {
            goal_id: "G3".into(),
        };
        let busy = m.send(None, undo)?;
        assert_eq!(busy.error.ok_or("not refused")?.code, "busy");
        world.flag("hang")?;
        m.until(|_| Ok(world.root.join("hung").exists()))
    })?;
    // The manager did not wait for the remote to answer.
    assert!(since.elapsed() < SOON);
    world.unflag("hang")?;
    assert_eq!(world.pushes(), 0);
    assert_eq!(row(&world.db)?.1, "landing");
    world.managed(|m| m.settled())?;
    assert_eq!((world.pushes(), world.created()), (1, 1));
    assert_eq!(phase(&world.db)?, "landed");
    Ok(())
}

#[test]
fn a_remote_that_became_public_meanwhile_is_not_pushed_to() -> Test {
    let world = World::new("PRIVATE")?;
    world.managed(|m| {
        world.on_github("PUBLIC", "WRITE")?;
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        assert_eq!(m.offered()?.1.as_deref(), Some("draft_pr:changed"));
        assert_eq!(world.pushes(), 0);
        // It is looked at again, and then the person is asked as for any other.
        m.until(|m| {
            Ok(draft_pr::found(&m.resident.conn, "R1")?.and_then(|f| f.public) == Some(true))
        })?;
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.resident.step(&mut Nothing::default())?;
        assert!(m.row(TodoKind::Se4Approval)?.is_some());
        Ok(())
    })
}

/// An undo reaches the person's repository alone and says what is still on the remote. More work
/// then goes to the same branch and the same pull request.
#[test]
fn an_undo_leaves_the_remote_and_more_work_goes_to_the_same_pull_request() -> Test {
    let world = World::new("PRIVATE")?;
    world.managed(|m| {
        assert_eq!(m.choose()?, ActionStatus::Accepted);
        m.settled()?;
        let there = world.refs();
        let undo = ActionParams::UndoGoal {
            goal_id: "G3".into(),
        };
        let asked = m.question(None, undo)?;
        assert_eq!(m.yes(asked)?, ActionStatus::Accepted);
        m.until(|_| Ok(phase(&world.db)? == "running"))?;
        assert_eq!(world.refs(), there);
        let main = rev(&world.canonical, "main");
        assert_eq!(rev(&world.source, "orch/G3"), main);
        let told = m.landing()?.ok_or("no banner")?.message;
        assert_eq!(told.key, MessageKey::BriefLandingRevertedBranch);
        let left = banner(&m.resident, "remote:G3")?.ok_or("nothing said of the remote")?;
        assert_eq!(left.kind, "landing_remote");
        assert_eq!(left.message.args["ref"], Scalar::Str(URL.into()));

        world.merge("again.txt")?;
        world.db.execute(
            "UPDATE goals SET state = 'done', phase = 'briefing' WHERE id = 'G3'",
            [],
        )?;
        m.resident.step(&mut Nothing::default())?;
        // The revert and the new work.
        let asked = m.question(Some(TodoKind::LandingPending), draft(None))?;
        assert_eq!(asked.op_label.args["commits"], Scalar::Int(2));
        assert_eq!(m.yes(asked)?, ActionStatus::Accepted);
        m.settled()?;
        assert_eq!(phase(&world.db)?, "landed");
        assert_eq!(banner(&m.resident, "remote:G3")?, None);
        Ok(())
    })?;
    assert_eq!((world.pushes(), world.created()), (2, 1));
    let sha = rev(&world.canonical, "main").ok_or("main")?;
    assert!(world.refs().contains(&format!("refs/heads/orch/G3 {sha}")));
    Ok(())
}
