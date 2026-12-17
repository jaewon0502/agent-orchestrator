//! One explicit worker dispatch against a private, registered state root.
//! The in-process adapter is the only implementation the tests can bind.

use std::cell::Cell;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

use orch_engine::admission::MacPoint;
use orch_engine::control;
use orch_engine::manager::cli::{Adapter, Failure, Request, Response, Usage, Workspace};
use orch_engine::manager::runtime::{Turn, worker_once};
use orch_engine::model::Size;
use orch_engine::state::{ManagerLock, StatePaths, epoch_now};
use orch_store::write::{StopScope, add_stop, clear_stop, kv_set};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::*;

const WRITER: &str = "codex.codex_chatgpt.writer.high";
const SECOND: &str = "codex.codex_chatgpt.other.high";

fn policy(conn: &Connection) {
    policy_with_routes(
        conn,
        r#"
            [roles.chore]
            offerings = [
              { harness="codex", route="codex_chatgpt", model="writer", effort="high" },
              { harness="codex", route="codex_chatgpt", model="other", effort="high" },
            ]
            [roles.verify]
            offerings = [{ harness="claude", route="claude_plan", model="critic" }]
        "#,
    );
}

/// A whole bundle, as `orch policy apply` takes one: `routes_toml` with the critic for every
/// role it leaves out, and the default rubric.
fn policy_with_routes(conn: &Connection, routes_toml: &str) {
    let mut routes = routes_toml.to_string();
    for role in ["plan", "test", "build", "verify", "chore"] {
        if !routes.contains(&format!("[roles.{role}]")) {
            routes.push_str(&format!(
                "[roles.{role}]\nofferings = [{{ harness=\"claude\", route=\"claude_plan\", model=\"critic\" }}]\n"
            ));
        }
    }
    let files = std::collections::BTreeMap::from([
        ("routes.toml", routes.as_str()),
        ("rubrics/default.md", "x\n"),
        (
            "aliases.toml",
            r#"
            [harness.codex.writer]
            model = "test-model"
            vendor = "openai"
            [harness.codex.other]
            model = "second-model"
            vendor = "openai"
            [harness.claude.critic]
            model = "other-model"
            vendor = "anthropic"
        "#,
        ),
        (
            "hosts.toml",
            r#"[hosts.mac]
            kind = 'mac'
            enabled = true
            [hosts.check]
            kind = 'docker_local'
            enabled = true
            r2_image = 'fixture'
        "#,
        ),
        ("policy.toml", ""),
    ]);
    conn.execute_batch(
        r#"
        INSERT INTO hosts(id,kind,enabled,config,updated_at)
            VALUES ('check','docker_local',1,'{"r2_image":"fixture"}',1);
        INSERT INTO r2_places(host_id,image_id,preflight_ok,preflight_at,updated_at)
            VALUES ('check','fixture-id',1,2,2);
        INSERT INTO r2_images(image_id,shadow_names,shadow_probed_at,updated_at)
            VALUES ('fixture-id','["xyz","abc"]',2,2);
    "#,
    )
    .unwrap();
    let pairs = serde_json::to_vec(&files.iter().collect::<Vec<_>>()).unwrap();
    let hash: String = Sha256::digest(pairs)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    conn.execute(
        "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES (?, ?, 1)",
        (hash, serde_json::to_string(&files).unwrap()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO offerings
            (id,harness,route,model_alias,model,effort,model_vendor,limit_owner,updated_at)
         VALUES
            (?, 'codex','codex_chatgpt','writer','test-model','high','openai','openai:subscription',1),
            (?, 'codex','codex_chatgpt','other','second-model','high','openai','openai:subscription',1),
            ('claude.claude_plan.critic.none','claude','claude_plan','critic','other-model',NULL,
             'anthropic','anthropic:subscription',1)",
        [WRITER, SECOND],
    ).unwrap();
}

struct Registered {
    paths: StatePaths,
    conn: Connection,
    git: Canonical,
    calls: Cell<usize>,
    _dir: TempDir,
}

impl Registered {
    fn new() -> Self {
        Self::with_policy(policy)
    }

    fn with_routes(routes_toml: &str) -> Self {
        Self::with_policy(|conn| policy_with_routes(conn, routes_toml))
    }

    fn with_policy(apply: impl FnOnce(&Connection)) -> Self {
        let dir = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let paths = StatePaths::new(dir.path().canonicalize().unwrap());
        for name in ["repos", "worktrees", "repos/R1.git"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(paths.root.join(name))
                .unwrap();
        }
        let repo = paths.root.join("repos/R1.git");
        let git = Git::new(&paths.root.join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", repo.to_str().unwrap()],
            &Run::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &repo);
        let tree = git.write_tree(&Default::default()).unwrap();
        git.set_ref(MAIN, &git.commit_for_tree(&tree, None).unwrap())
            .unwrap();

        let mut conn = orch_store::open(paths.db()).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let mut card = chore(CARD);
        card.size_planned = Size::Standard;
        seed(
            &mut conn,
            repo.to_str().unwrap(),
            &[(CARD, card), (SIBLING, chore(SIBLING))],
        );
        let baseline = git.integrity_baseline().unwrap();
        orch_store::write(&mut conn, |tx| {
            kv_set(tx, "repo:R1:integrity", &baseline, Fixed.now())
        })
        .unwrap();
        apply(&conn);
        Self {
            paths,
            conn,
            git,
            calls: Cell::new(0),
            _dir: dir,
        }
    }

    fn run(
        &self,
        expected: &str,
        action: Action,
        measure: &mut dyn FnMut() -> Option<MacPoint>,
    ) -> Result<Turn, Error> {
        worker_once(&self.paths, "R1", CARD, expected, measure, |offering| {
            assert_eq!(offering.id, expected);
            Ok(Some(Fake {
                calls: &self.calls,
                action,
            }))
        })
    }

    fn dispatch(&self) -> Result<Turn, Error> {
        self.run(WRITER, Action::Write, &mut available)
    }

    fn untouched(&self) {
        assert_eq!(self.calls.get(), 0);
        assert!(
            read::list_attempts_for_card(&self.conn, CARD)
                .unwrap()
                .is_empty()
        );
    }
}

fn available() -> Option<MacPoint> {
    Some(MacPoint {
        ts: epoch_now(),
        h: 64 << 30,
        pressure: "normal".into(),
        disk_free: Some(120 << 30),
        ..MacPoint::default()
    })
}

enum Action {
    Write,
    Block,
    Retry,
    Drift,
    LoginRequired,
    StopOnWorkspace(StatePaths),
}

struct Fake<'a> {
    calls: &'a Cell<usize>,
    action: Action,
}

impl Adapter for Fake<'_> {
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure> {
        assert_eq!(offering.id, WRITER);
        if let Action::StopOnWorkspace(paths) = &self.action {
            assert!(control::write_stop_file(&paths.stop_request(), epoch_now()).unwrap());
        }
        Ok(Workspace {
            rule_names: &[],
            root_rule_names: &[],
            refuse_links_into: vec![],
        })
    }

    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        self.calls.set(self.calls.get() + 1);
        assert_eq!(req.offering.model, "test-model");
        assert_eq!(req.effort, Some("high"));
        let message = match self.action {
            Action::StopOnWorkspace(_) => panic!("late stop was ignored"),
            Action::Write => {
                fs::write(req.workdir.join("notes.txt"), "draft\n").unwrap();
                "done".to_owned()
            }
            Action::Block => json!({
                "status": "blocked", "blocked_reason": "missing_env",
                "claims": {"done":"", "remaining":"", "caution":"", "ruled_out":[]},
            })
            .to_string(),
            Action::Retry => return Err(Failure::Infra(WorkerFailure::Transient)),
            Action::Drift => return Err(Failure::Infra(WorkerFailure::Drift)),
            Action::LoginRequired => return Err(Failure::Infra(WorkerFailure::LoginRequired)),
        };
        Ok(Response {
            message,
            usage: Usage::default(),
        })
    }
}

#[test]
fn dispatch_ends_at_checking_and_never_replays_the_attempt() {
    let f = Registered::new();
    let main = f.git.rev_parse(MAIN).unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    assert_eq!(f.dispatch().unwrap(), Turn::Idle);
    assert_eq!(f.calls.get(), 1);
    assert_eq!(
        read::get_card(&f.conn, CARD).unwrap().unwrap().state,
        "checking"
    );
    assert_eq!(
        read::get_card(&f.conn, SIBLING).unwrap().unwrap().state,
        "waiting"
    );
    let attempts = read::list_attempts_for_card(&f.conn, CARD).unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].offering_id, WRITER);
    assert_eq!(
        attempts[0].result_tree.as_deref(),
        Some(one_file(&f.git, "notes.txt", b"draft\n").as_str())
    );
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), main);
}

#[test]
fn blocked_and_transient_outcomes_reach_different_durable_states() {
    for (action, turn, state) in [
        (Action::Block, Turn::Held, "held"),
        (Action::Retry, Turn::Retry, "ready"),
    ] {
        let f = Registered::new();
        assert_eq!(f.run(WRITER, action, &mut available).unwrap(), turn);
        assert_eq!(f.calls.get(), 1);
        assert_eq!(read::get_card(&f.conn, CARD).unwrap().unwrap().state, state);
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    }
}

#[test]
fn stops_and_pause_prevent_attempts() {
    let mut f = Registered::new();
    for (scope, target) in [
        (StopScope::All, None),
        (StopScope::Card, Some(CARD)),
        (StopScope::Offering, Some(WRITER)),
        (StopScope::Vendor, Some("openai")),
    ] {
        orch_store::write(&mut f.conn, |tx| add_stop(tx, scope, target, Fixed.now())).unwrap();
        assert_eq!(f.dispatch().unwrap(), Turn::Idle);
        f.untouched();
        orch_store::write(&mut f.conn, |tx| clear_stop(tx, scope, target, Fixed.now())).unwrap();
    }
    orch_store::write(&mut f.conn, |tx| {
        kv_set(tx, control::PAUSE_KV_KEY, &json!({"since":1}), 1.)
    })
    .unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Idle);
    f.untouched();
}

#[test]
fn expected_offering_cannot_override_the_scheduler_or_admission() {
    let f = Registered::new();
    assert_eq!(
        f.run(SECOND, Action::Write, &mut available).unwrap(),
        Turn::Idle
    );
    assert_eq!(
        f.run(WRITER, Action::Write, &mut || None).unwrap(),
        Turn::Idle
    );
    f.conn
        .execute("UPDATE offerings SET disabled = 1 WHERE id = ?", [WRITER])
        .unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Idle);
    f.untouched();
}

#[test]
fn busy_binding_does_not_create_an_attempt() {
    let f = Registered::new();
    let mut bound = false;
    let turn = worker_once(&f.paths, "R1", CARD, WRITER, &mut available, |_| {
        bound = true;
        Ok(None::<Fake<'_>>)
    })
    .unwrap();
    assert!(bound);
    assert_eq!(turn, Turn::Idle);
    f.untouched();
}

#[test]
fn manager_lock_and_pending_stop_prevent_dispatch() {
    let f = Registered::new();
    let lock = ManagerLock::acquire(&f.paths.manager_lock(), 42).unwrap();
    assert!(f.dispatch().is_err());
    drop(lock);
    assert!(control::write_stop_file(&f.paths.stop_request(), epoch_now()).unwrap());
    assert_eq!(f.dispatch().unwrap(), Turn::Idle);
    f.untouched();
}

#[test]
fn stop_arriving_during_binding_is_checked_again_before_dispatch() {
    let f = Registered::new();
    let turn = worker_once(&f.paths, "R1", CARD, WRITER, &mut available, |_| {
        assert!(control::write_stop_file(&f.paths.stop_request(), epoch_now()).unwrap());
        Ok(Some(Fake {
            calls: &f.calls,
            action: Action::Write,
        }))
    })
    .unwrap();
    assert_eq!(turn, Turn::Idle);
    f.untouched();
}

#[test]
fn unconfigured_route_and_missing_baseline_refuse_before_binding() {
    let f = Registered::new();
    let refuse = |expected| {
        assert!(
            worker_once::<Fake<'_>>(&f.paths, "R1", CARD, expected, &mut available, |_| {
                panic!("invalid state reached adapter binding")
            })
            .is_err()
        );
    };
    refuse("claude.claude_plan.critic.none");
    f.conn
        .execute("DELETE FROM kv WHERE key = 'repo:R1:integrity'", [])
        .unwrap();
    refuse(WRITER);
    f.untouched();
}

#[test]
fn stop_during_measurement_prevents_the_attempt() {
    let f = Registered::new();
    let mut measure = || {
        assert!(control::write_stop_file(&f.paths.stop_request(), epoch_now()).unwrap());
        available()
    };
    assert_eq!(
        f.run(WRITER, Action::Write, &mut measure).unwrap(),
        Turn::Idle
    );
    f.untouched();
}

#[test]
fn stop_during_workspace_preparation_never_launches_a_child() {
    let f = Registered::new();
    assert_eq!(
        f.run(
            WRITER,
            Action::StopOnWorkspace(f.paths.clone()),
            &mut available
        )
        .unwrap(),
        Turn::Retry
    );
    assert_eq!(f.calls.get(), 0);
    assert!(read::list_running_attempts(&f.conn).unwrap().is_empty());
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn down_stale_or_unmeasured_check_places_wait_before_binding() {
    let f = Registered::new();
    for change in [
        "UPDATE r2_places SET down=1",
        "UPDATE r2_places SET down=0,preflight_at=0",
        "UPDATE r2_places SET preflight_at=2,preflight_ok=0",
        "UPDATE r2_places SET preflight_ok=1; UPDATE r2_images SET shadow_probed_at=NULL",
        "UPDATE r2_images SET shadow_probed_at=2; UPDATE hosts SET enabled=0",
        "UPDATE hosts SET enabled=1,config='{}'",
    ] {
        f.conn.execute_batch(change).unwrap();
        assert_eq!(
            worker_once::<Fake<'_>>(&f.paths, "R1", CARD, WRITER, &mut available, |_| {
                panic!("unready check place reached binding")
            })
            .unwrap(),
            Turn::Idle
        );
        f.untouched();
    }
}

#[test]
fn only_a_matching_collectable_main_baseline_unlocks_full_test_work() {
    let mut f = Registered::new();
    // _baseline_key from the Python reference for this full test and host.
    let key = "ck1:f80a82ecd7b21f291323be6e6e77c5fc878941fca234067e07e17744e132f206";
    let full = json!({"runner":"pytest","argv":["pytest"]});
    orch_store::write(&mut f.conn, |tx| {
        kv_set(tx, "repo:R1:full_test", &full, Fixed.now())
    })
    .unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Idle);
    let report = json!({"report":{"format":"pytest","cases":[["bad","failed",0,0,0]],"collection_errors":[]}});
    f.conn
        .execute(
            "INSERT INTO check_results(repo_id,purpose,tree,config_key,outcome,report,checked_at)
         VALUES ('R1','baseline',?,?,'collect_error',?,?)",
            (
                f.git.tree_of(MAIN).unwrap(),
                key,
                report.to_string(),
                epoch_now(),
            ),
        )
        .unwrap();
    for change in [
        "outcome='collect_error'",
        "outcome='no_runner'",
        "outcome='fail',checked_at=1",
        "checked_at=strftime('%s','now')-1,config_key='different'",
    ] {
        f.conn
            .execute(&format!("UPDATE check_results SET {change}"), [])
            .unwrap();
        assert_eq!(f.dispatch().unwrap(), Turn::Idle);
        f.untouched();
    }
    f.conn
        .execute("UPDATE check_results SET config_key=?", [key])
        .unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    assert_eq!(f.calls.get(), 1);
}

#[test]
fn harness_drift_disables_same_harness_offerings_across_roles_while_login_stays_scoped() {
    let split_routes = r#"
        [roles.chore]
        offerings = [
          { harness="codex", route="codex_chatgpt", model="writer", effort="high" },
        ]
        [roles.test]
        offerings = [
          { harness="codex", route="codex_chatgpt", model="other", effort="high" },
        ]
        [roles.verify]
        offerings = [{ harness="claude", route="claude_plan", model="critic" }]
    "#;
    let disabled_by_alias = |conn: &Connection| -> Vec<(String, i64)> {
        let mut stmt = conn
            .prepare("SELECT model_alias, disabled FROM offerings ORDER BY model_alias")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };

    // Drift on the chore writer disables every distinct Codex offering across all roles,
    // without touching Claude or allowing the test-only offering to be scheduled for chore.
    let f = Registered::with_routes(split_routes);
    assert!(
        f.run(SECOND, Action::Write, &mut available).is_err(),
        "scheduling stays restricted to the selected role"
    );
    assert_eq!(
        f.run(WRITER, Action::Drift, &mut available).unwrap(),
        Turn::Retry
    );
    assert_eq!(
        disabled_by_alias(&f.conn),
        vec![
            ("critic".to_owned(), 0),
            ("other".to_owned(), 1),
            ("writer".to_owned(), 1),
        ]
    );
    let mut stmt = f
        .conn
        .prepare(
            "SELECT json_extract(subject_ids, '$.offering') FROM events \
             WHERE kind = 'offering_disabled' ORDER BY 1",
        )
        .unwrap();
    let disabled_events: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(disabled_events, vec![SECOND.to_owned(), WRITER.to_owned()]);

    // LoginRequired stays scoped to the single failing offering id.
    let f_login = Registered::with_routes(split_routes);
    assert_eq!(
        f_login
            .run(WRITER, Action::LoginRequired, &mut available)
            .unwrap(),
        Turn::Retry
    );
    assert_eq!(
        disabled_by_alias(&f_login.conn),
        vec![
            ("critic".to_owned(), 0),
            ("other".to_owned(), 0),
            ("writer".to_owned(), 1),
        ]
    );
    let mut stmt = f_login
        .conn
        .prepare(
            "SELECT json_extract(subject_ids, '$.offering') FROM events \
             WHERE kind = 'offering_disabled' ORDER BY 1",
        )
        .unwrap();
    let login_events: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(login_events, vec![WRITER.to_owned()]);
}
