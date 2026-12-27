//! One explicit worker dispatch against a private, registered state root.
//! The in-process adapter is the only implementation the tests can bind.

use std::cell::Cell;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

use orch_engine::admission::{MacPoint, Point};
use orch_engine::control;
use orch_engine::manager::cli::{Adapter, Failure, Request, Response, Usage, Workspace};
use orch_engine::manager::runtime::{Turn, check_once, worker_once};
use orch_engine::model::Size;
use orch_engine::state::{ManagerLock, StatePaths, epoch_now};
use orch_store::write::{StopScope, add_stop, clear_stop, kv_set};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::*;

#[path = "guards.rs"]
mod guards;
#[path = "local_flow.rs"]
mod local_flow;
#[path = "../support/pytest.rs"]
mod pytest;
#[path = "resident.rs"]
mod resident;

const WRITER: &str = "codex.codex_chatgpt.writer.high";
const SECOND: &str = "codex.codex_chatgpt.other.high";

/// The applied default rubric the live judge receives.
pub(super) const RUBRIC: &str = "Block a change that misses the card.\n";

const DEFAULT_ROUTES: &str = r#"
            [roles.chore]
            offerings = [
              { harness="codex", route="codex_chatgpt", model="writer", effort="high" },
              { harness="codex", route="codex_chatgpt", model="other", effort="high" },
            ]
            [roles.test]
            offerings = [{ harness="codex", route="codex_chatgpt", model="writer", effort="high" }]
            [roles.build]
            offerings = [{ harness="codex", route="codex_chatgpt", model="writer", effort="high" }]
            [roles.verify]
            offerings = [{ harness="claude", route="claude_plan", model="critic" }]
        "#;

fn apply_policy(conn: &Connection, policy: &str, at: i64) {
    apply_files(conn, policy, at, true);
}

fn apply_files(conn: &Connection, policy: &str, at: i64, with_rubric: bool) {
    apply_files_with_routes(conn, DEFAULT_ROUTES, policy, at, with_rubric);
}

/// A bundle as `orch policy apply` takes one: `routes_toml` with the critic for every role
/// it leaves out, and the default rubric unless `with_rubric` is false.
fn apply_files_with_routes(
    conn: &Connection,
    routes_toml: &str,
    policy: &str,
    at: i64,
    with_rubric: bool,
) {
    let mut routes = routes_toml.to_string();
    for role in ["plan", "test", "build", "verify", "chore"] {
        if !routes.contains(&format!("[roles.{role}]")) {
            routes.push_str(&format!(
                "[roles.{role}]\nofferings = [{{ harness=\"claude\", route=\"claude_plan\", model=\"critic\" }}]\n"
            ));
        }
    }
    let mut files = std::collections::BTreeMap::from([
        ("routes.toml", routes.as_str()),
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
        ("policy.toml", policy),
        ("rubrics/default.md", RUBRIC),
    ]);
    if !with_rubric {
        files.remove("rubrics/default.md");
    }
    let files = files.into_iter().map(|(k, v)| (k.into(), v.into()));
    keep_snapshot(conn, &files.collect(), at);
}

/// Store the applied bundle `files` as `orch policy apply` does.
fn keep_snapshot(conn: &Connection, files: &std::collections::BTreeMap<String, String>, at: i64) {
    let pairs = serde_json::to_vec(&files.iter().collect::<Vec<_>>()).unwrap();
    let hash: String = Sha256::digest(pairs)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    conn.execute(
        "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES (?, ?, ?)",
        (hash, serde_json::to_string(files).unwrap(), at),
    )
    .unwrap();
}

fn policy(conn: &Connection) {
    policy_with_routes(conn, DEFAULT_ROUTES);
}

fn policy_with_routes(conn: &Connection, routes_toml: &str) {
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
    apply_files_with_routes(conn, routes_toml, "", 1, true);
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
        Self::with_card(chore(CARD))
    }

    fn with_card(card: CardSpec) -> Self {
        Self::with_cards(card, chore(SIBLING))
    }

    fn with_cards(card: CardSpec, sibling: CardSpec) -> Self {
        Self::with_cards_and_policy(card, sibling, policy)
    }

    fn with_routes(routes_toml: &str) -> Self {
        Self::with_cards_and_policy(chore(CARD), chore(SIBLING), |conn| {
            policy_with_routes(conn, routes_toml)
        })
    }

    fn with_cards_and_policy(
        mut card: CardSpec,
        sibling: CardSpec,
        apply: impl FnOnce(&Connection),
    ) -> Self {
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
        card.size_planned = Size::Standard;
        seed(
            &mut conn,
            repo.to_str().unwrap(),
            &[(CARD, card), (SIBLING, sibling)],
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
        measure: &mut dyn FnMut() -> Option<Point>,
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

fn available() -> Option<Point> {
    Some(Point::Mac(roomy_mac()))
}

fn roomy_mac() -> MacPoint {
    MacPoint {
        ts: epoch_now(),
        h: 64 << 30,
        pressure: "normal".into(),
        disk_free: Some(120 << 30),
        ..MacPoint::default()
    }
}

enum Action {
    Write,
    Change(&'static str, &'static str, bool),
    /// The one fix of a conditional pass: the file is there with the first content, the prompt
    /// has the findings, and the worker leaves the second content.
    Fix(&'static str, &'static str, &'static str),
    /// Block, after checking that the prompt holds every one of these.
    Told(&'static [&'static str]),
    Block,
    Retry,
    /// A done report with no change and measured usage: a counted failure.
    Idle,
    Drift,
    LoginRequired,
    StopOnWorkspace(StatePaths),
    /// Write a file, then fail as a worker whose process group was killed.
    Killed(&'static str, &'static str),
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
        // A repeated failure moves the lineage up the effort ladder.
        if !matches!(self.action, Action::Idle | Action::Told(_)) {
            assert_eq!(req.effort, Some("high"));
        }
        let message = match self.action {
            Action::StopOnWorkspace(_) => panic!("late stop was ignored"),
            Action::Write => {
                fs::write(req.workdir.join("notes.txt"), "draft\n").unwrap();
                "done".to_owned()
            }
            Action::Fix(name, judged, content) => {
                let file = req.workdir.join(name);
                assert_eq!(fs::read_to_string(&file).unwrap(), judged);
                for text in ["Fix only", "\"fix_list\": ["] {
                    assert!(req.prompt.contains(text), "{text}: {}", req.prompt);
                }
                fs::write(file, content).unwrap();
                json!({
                    "status": "done",
                    "claims": {"done":"fixed", "remaining":"", "caution":"", "ruled_out":[]},
                })
                .to_string()
            }
            Action::Change(name, content, blocked) => {
                fs::write(req.workdir.join(name), content).unwrap();
                let mut report = json!({
                    "status": if blocked {"blocked"} else {"done"},
                    "claims": {"done":"partial", "remaining":"", "caution":"", "ruled_out":[]},
                });
                if blocked {
                    report["blocked_reason"] = json!("missing_env");
                }
                report.to_string()
            }
            Action::Told(expected) => {
                for text in expected {
                    assert!(req.prompt.contains(text), "{text}: {}", req.prompt);
                }
                json!({
                    "status": "blocked", "blocked_reason": "missing_env",
                    "claims": {"done":"", "remaining":"", "caution":"", "ruled_out":[]},
                })
                .to_string()
            }
            Action::Block => json!({
                "status": "blocked", "blocked_reason": "missing_env",
                "claims": {"done":"", "remaining":"", "caution":"", "ruled_out":[]},
            })
            .to_string(),
            Action::Retry => return Err(Failure::Infra(WorkerFailure::Transient)),
            Action::Idle => json!({
                "status": "done",
                "claims": {"done":"looked only", "remaining":"all", "caution":"", "ruled_out":[]},
            })
            .to_string(),
            Action::Killed(name, content) => {
                fs::write(req.workdir.join(name), content).unwrap();
                return Err(Failure::Infra(WorkerFailure::Transient));
            }
            Action::Drift => return Err(Failure::Infra(WorkerFailure::Drift)),
            Action::LoginRequired => return Err(Failure::Infra(WorkerFailure::LoginRequired)),
        };
        let usage = if matches!(self.action, Action::Idle) {
            Usage {
                served_model: Some("test-model".into()),
                input: 100,
                output: 20,
                cache_read: 5,
                cache_write: 0,
                usd_micros: None,
                past_limit: None,
            }
        } else {
            Usage::default()
        };
        Ok(Response {
            message,
            usage,
            files_read: Default::default(),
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
fn an_end_without_reported_usage_counts_as_unmeasured_not_free() {
    // The fake reports usage only for Idle (100 in, 20 out); Write ends at the checks and
    // Retry is an infrastructure failure, both with nothing measured.
    for (action, turn, stored, unmeasured) in [
        (Action::Write, Turn::Checking, (None, None), 1),
        (Action::Retry, Turn::Retry, (None, None), 1),
        (Action::Idle, Turn::Retry, (Some(100), Some(20)), 0),
    ] {
        let f = Registered::new();
        assert_eq!(f.run(WRITER, action, &mut available).unwrap(), turn);
        let row: (Option<i64>, Option<i64>) = f
            .conn
            .query_row("SELECT tokens_in, tokens_out FROM attempts", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(row, stored);
        let spend = orch_store::slop::report(&f.conn, None).unwrap().total;
        assert_eq!((spend.attempts, spend.unmeasured), (1, unmeasured));
    }
}

#[test]
fn counted_failure_leaves_a_handoff_with_its_cost_and_the_earlier_attempt() {
    let f = Registered::new();
    f.run(WRITER, Action::Idle, &mut available).unwrap();
    assert_eq!(work::open_strikes(&f.conn, "L1").unwrap().len(), 1);
    let first = read::list_attempts_for_card(&f.conn, CARD).unwrap();
    let key = format!("card:{CARD}:handoff");
    let h = read::kv_get(&f.conn, &key).unwrap().unwrap();
    assert_eq!(h["attempt"], 1);
    assert_eq!(h["last_outcome"]["outcome"], "task_fail");
    assert_eq!(h["last_outcome"]["reason"], "no change");
    assert_eq!(h["worker_claims"]["done"], "looked only");
    assert_eq!(h["worker_claims"]["mark"], "unverified");
    assert_eq!(
        h["spent"],
        json!({"tokens_in":100,"tokens_out":20,"cache_read":5,"usd_est":"0","quota_pct":{}})
    );
    assert!(h.get("history").is_none());
    // §12: the worker turn has its ledger row, keyed to the attempt.
    let (attempt, tokens): (String, i64) = f
        .conn
        .query_row(
            "SELECT attempt_id, tokens_in + tokens_out FROM ledger",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(attempt, first[0].id);
    assert_eq!(tokens, 120);

    f.conn
        .execute("UPDATE cards SET state='ready' WHERE id=?", [CARD])
        .unwrap();
    f.conn.execute("DELETE FROM card_retry", []).unwrap();
    f.run(WRITER, Action::Idle, &mut available).unwrap();
    let h = read::kv_get(&f.conn, &key).unwrap().unwrap();
    assert_eq!(h["attempt"], 2);
    let past = h["history"].as_array().unwrap();
    assert_eq!(past.len(), 1);
    assert_eq!(past[0]["attempt"], 1);
    assert_eq!(past[0]["outcome"], "task_fail");
    assert_eq!(past[0]["reason"], "no change");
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

impl Registered {
    fn check(&self) -> Result<Turn, Error> {
        let attempt = read::list_attempts_for_card(&self.conn, CARD)
            .unwrap()
            .pop()
            .unwrap();
        check_once(&self.paths, "R1", CARD, &attempt.id)
    }

    fn records(&self) -> i64 {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM check_results WHERE purpose='attempt'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }
}

#[test]
fn one_named_check_durably_records_the_inputs_without_judging_or_merging() {
    let mut f = Registered::new();
    let main = f.git.rev_parse(MAIN).unwrap();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    assert_eq!(
        check_once(&f.paths, "R1", CARD, "A999").unwrap(),
        Turn::Idle
    );
    assert_eq!(f.records(), 0);
    // Pausing stops new worker turns. It does not prevent deterministic checks.
    orch_store::write(&mut f.conn, |tx| {
        kv_set(tx, control::PAUSE_KV_KEY, &json!({"since":1}), 1.)
    })
    .unwrap();
    assert_eq!(f.check().unwrap(), Turn::Judging);
    assert_eq!(f.check().unwrap(), Turn::Idle);
    assert_eq!(f.records(), 1);
    let a = read::list_attempts_for_card(&f.conn, CARD)
        .unwrap()
        .pop()
        .unwrap();
    let (key, report): (String, String) = f
        .conn
        .query_row(
            "SELECT config_key,report FROM check_results WHERE repo_id='R1' AND purpose='attempt'
         AND from_tree=? AND tree=? AND outcome='pass' AND card_id=? AND attempt_id=?",
            (&a.start_tree, &a.result_tree, CARD, &a.id),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // r2places.check_key on the reference card and the empty Git tree, with version 2 of the
    // rules: a pass from before the guardrails and the weakened checks counts for nothing.
    assert_eq!(
        key,
        "ck1:f0a2e333d3e414a2695faf328ecdb4929d86c9c117f86b1ca003031a2cc6655e"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&report).unwrap(),
        json!({"stage":"done","flaky":0,"failures":0,"ran":["nonexec"]})
    );
    assert!(
        read::kv_get(&f.conn, "card:C00001:check_summary")
            .unwrap()
            .is_some()
    );
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        read::get_card(&f.conn, SIBLING).unwrap().unwrap().state,
        "waiting"
    );
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), main);
    assert_eq!(f.calls.get(), 1);
}

#[test]
fn a_change_a_decision_forbids_fails_its_check() {
    for forbidden in ["notes.txt", "old/**"] {
        let mut spec = chore(CARD);
        spec.owns_paths.push("more.txt".into());
        let f = Registered::with_card(spec);
        let text = format!(
            "+++\nscope = [\"*.txt\"]\nforbid_paths = [\"{forbidden}\"]\n+++\n# Leave it\n"
        );
        let file = f.git.ls_tree(&one_file(&f.git, "a", text.as_bytes()));
        let entry = file.unwrap().into_values().next().unwrap();
        let entries = [("docs/decisions/0001-a.md".into(), entry)].into();
        let tree = f.git.write_tree(&entries).unwrap();
        let commit = f.git.commit_for_tree(&tree, None).unwrap();
        f.git.set_ref(MAIN, &commit).unwrap();
        assert_eq!(f.dispatch().unwrap(), Turn::Checking);
        if forbidden != "notes.txt" {
            assert_eq!(f.check().unwrap(), Turn::Judging);
            continue;
        }
        assert_eq!(f.check().unwrap(), Turn::Retry);
        assert_eq!(work::open_strikes(&f.conn, "L1").unwrap().len(), 1);
        let handoff = read::kv_get(&f.conn, "card:C00001:handoff")
            .unwrap()
            .unwrap();
        assert_eq!(
            handoff["checks"][0]["detail"],
            "non-executing check failed (decision_path), against decision 0001"
        );
        // The snapshots of the running worker said so already.
        assert_eq!(
            handoff["scope_violations"],
            json!([["decision_path", "notes.txt"]])
        );
    }
}

#[test]
fn check_respects_stops_and_refuses_an_inconsistent_end_mark() {
    let mut f = Registered::new();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    for (scope, target) in [(StopScope::All, None), (StopScope::Card, Some(CARD))] {
        orch_store::write(&mut f.conn, |tx| add_stop(tx, scope, target, Fixed.now())).unwrap();
        assert_eq!(f.check().unwrap(), Turn::Idle);
        orch_store::write(&mut f.conn, |tx| clear_stop(tx, scope, target, Fixed.now())).unwrap();
    }
    let lock = ManagerLock::acquire(&f.paths.manager_lock(), 42).unwrap();
    assert!(f.check().is_err());
    drop(lock);
    f.conn
        .execute("UPDATE cards SET state='red_check' WHERE id=?", [CARD])
        .unwrap();
    assert!(f.check().is_err());
    f.conn
        .execute("UPDATE cards SET state='checking' WHERE id=?", [CARD])
        .unwrap();
    f.conn
        .execute("UPDATE attempts SET result_tree=start_tree", [])
        .unwrap();
    assert!(f.check().is_err());
    assert_eq!(f.records(), 0);
    assert_eq!(
        read::get_card(&f.conn, CARD).unwrap().unwrap().state,
        "checking"
    );
}

#[test]
fn blocked_change_is_checked_and_retained_without_a_strike() {
    for (name, want) in [("notes.txt", "pass"), ("unowned.txt", "fail")] {
        let f = Registered::new();
        assert_eq!(
            f.run(
                WRITER,
                Action::Change(name, "partial", true),
                &mut available
            )
            .unwrap(),
            Turn::Checking
        );
        assert_eq!(f.check().unwrap(), Turn::Held);
        assert_eq!(f.check().unwrap(), Turn::Idle);
        let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
        assert_eq!(hold.kind.as_deref(), Some("blocked"));
        assert_eq!(hold.facts.unwrap()["checks"], want);
        assert!(
            read::kv_get(&f.conn, "card:C00001:resume_seed")
                .unwrap()
                .is_some()
        );
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
        assert!(
            work::latest_verdict_for_card(&f.conn, CARD)
                .unwrap()
                .is_none()
        );
        assert_eq!(f.records(), 1);
    }
}

#[test]
fn unready_place_applies_failures_but_never_grants_a_pass_or_caches_it() {
    for (name, want) in [("notes.txt", Turn::Checking), ("unowned.txt", Turn::Retry)] {
        let f = Registered::new();
        assert_eq!(
            f.run(WRITER, Action::Change(name, "work", false), &mut available)
                .unwrap(),
            Turn::Checking
        );
        f.conn.execute("UPDATE r2_places SET down=1", []).unwrap();
        assert_eq!(f.check().unwrap(), want);
        assert_eq!(f.records(), 0);
        assert_eq!(
            work::open_strikes(&f.conn, "L1").unwrap().len(),
            usize::from(want == Turn::Retry)
        );
        f.conn.execute("UPDATE r2_places SET down=0", []).unwrap();
        if want == Turn::Checking {
            assert_eq!(f.check().unwrap(), Turn::Judging);
        } else {
            assert_eq!(f.check().unwrap(), Turn::Idle);
        }
    }
}

#[test]
fn static_rule_failure_counts_once_and_never_stores_the_changed_line() {
    let mut spec = chore(CARD);
    spec.owns_paths = vec!["lib.rs".into()];
    let f = Registered::with_card(spec);
    let action = Action::Change("lib.rs", "if cfg!(test) { untrusted_payload() }", false);
    assert_eq!(
        f.run(WRITER, action, &mut available).unwrap(),
        Turn::Checking
    );
    assert_eq!(f.check().unwrap(), Turn::Retry);
    assert_eq!(f.check().unwrap(), Turn::Idle);
    let failures = work::open_strikes(&f.conn, "L1").unwrap();
    assert_eq!(failures.len(), 1);
    let report: String = f
        .conn
        .query_row(
            "SELECT report FROM check_results WHERE outcome='fail'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&report).unwrap(),
        json!({"stage":"nonexec","flaky":0,"failures":1})
    );
    assert!(
        !failures[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("untrusted_payload")
    );
}

#[test]
fn a_clean_python_module_passes_the_static_stage_as_the_reference_does() {
    let mut spec = chore(CARD);
    spec.owns_paths = vec!["mod.py".into()];
    let f = Registered::with_card(spec);
    assert_eq!(
        f.run(
            WRITER,
            Action::Change("mod.py", "value = 1", false),
            &mut available
        )
        .unwrap(),
        Turn::Checking
    );
    assert_eq!(f.check().unwrap(), Turn::Judging);
    assert_eq!(f.records(), 1);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn incomplete_runner_or_full_test_work_remains_pending_without_a_strike() {
    for (name, criteria, full) in [("notes.txt", true, false), ("notes.txt", false, true)] {
        let mut spec = chore(CARD);
        spec.owns_paths = vec![name.into()];
        if criteria {
            spec.done_criteria
                .push(orch_engine::criteria::DoneCriterion {
                    runner: "pytest".into(),
                    argv: vec!["pytest".into()],
                    expect: orch_engine::criteria::Expect {
                        tests_min: 1,
                        failed: 0,
                        skipped: 0,
                    },
                });
        }
        let mut f = Registered::with_card(spec);
        assert_eq!(
            f.run(
                WRITER,
                Action::Change(name, "value = 1", false),
                &mut available
            )
            .unwrap(),
            Turn::Checking
        );
        if full {
            orch_store::write(&mut f.conn, |tx| {
                kv_set(
                    tx,
                    "repo:R1:full_test",
                    &json!({"runner":"pytest","argv":["pytest"]}),
                    Fixed.now(),
                )
            })
            .unwrap();
        }
        assert_eq!(f.check().unwrap(), Turn::Checking);
        assert_eq!(f.check().unwrap(), Turn::Checking);
        assert_eq!(f.records(), 0);
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
        assert!(
            read::kv_get(&f.conn, "card:C00001:check_infra_streak")
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn failed_evidence_write_cannot_leave_a_card_approved_for_review() {
    let f = Registered::new();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    f.conn
        .execute_batch(
            "CREATE TRIGGER fail_write BEFORE INSERT ON check_results
        BEGIN SELECT RAISE(ABORT, 'write interrupted'); END;",
        )
        .unwrap();
    assert!(f.check().is_err());
    assert_eq!(f.records(), 0);
    assert_eq!(
        read::get_card(&f.conn, CARD).unwrap().unwrap().state,
        "checking"
    );
    assert!(
        read::kv_get(&f.conn, "card:C00001:check_summary")
            .unwrap()
            .is_none()
    );
    f.conn.execute_batch("DROP TRIGGER fail_write;").unwrap();
    assert_eq!(f.check().unwrap(), Turn::Judging);
    assert_eq!(f.calls.get(), 1);
}

#[test]
fn mutable_references_and_malformed_blocked_status_never_reach_review() {
    let f = Registered::new();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    let a = read::list_attempts_for_card(&f.conn, CARD)
        .unwrap()
        .pop()
        .unwrap();
    for (result, status) in [
        (&a.base_sha[..], "done"),
        (MAIN, "done"),
        (a.result_tree.as_deref().unwrap(), "blocked"),
        (a.result_tree.as_deref().unwrap(), "unknown"),
    ] {
        f.conn
            .execute(
                "UPDATE attempts SET result_tree=?1,
            end_mark=json_set(end_mark,'$.result_tree',?1,'$.worker_status',?2)",
                [result, status],
            )
            .unwrap();
        assert!(f.check().is_err());
        assert_eq!(f.records(), 0);
        assert_eq!(
            read::get_card(&f.conn, CARD).unwrap().unwrap().state,
            "checking"
        );
    }
}

#[test]
fn only_a_matching_nonempty_failed_content_id_skips_checks() {
    for legacy in [true, false] {
        let mut f = Registered::new();
        assert_eq!(f.dispatch().unwrap(), Turn::Checking);
        let a = read::list_attempts_for_card(&f.conn, CARD)
            .unwrap()
            .pop()
            .unwrap();
        let patch = f
            .git
            .diff_text::<&str>(&a.start_tree, a.result_tree.as_deref().unwrap(), &[])
            .unwrap();
        let cid = orch_engine::gitops::content_id(&patch);
        assert!(!cid.is_empty());
        orch_store::write(&mut f.conn, |tx| {
            work::insert_verdict(
                tx,
                &work::NewVerdict {
                    card_id: CARD,
                    attempt_id: &a.id,
                    head_sha: &a.base_sha,
                    patch_id: "",
                    diff_sha256: "digest",
                    verifier_offering: "claude.claude_plan.critic.none",
                    served_model: None,
                    diversity: "cross_vendor",
                    rubric_version: "1",
                    verdict: "FAIL",
                    findings: &[json!({"text":"notes are never saved","severity":"high"})],
                    repro_tests: &["test_notes".into()],
                    cost_usd: None,
                    content_id: (!legacy).then_some(cid.as_str()),
                },
                Fixed.now(),
            )
        })
        .unwrap();
        if legacy {
            assert_eq!(f.check().unwrap(), Turn::Judging);
            assert_eq!(f.records(), 1);
            assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
        } else {
            assert_eq!(f.check().unwrap(), Turn::Retry);
            assert_eq!(f.records(), 0);
            assert_eq!(work::open_strikes(&f.conn, "L1").unwrap().len(), 1);
            // The repeated change brings the earlier FAIL's findings to the next worker.
            let h = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
                .unwrap()
                .unwrap();
            assert_eq!(
                h["last_verdict"],
                json!({"verdict":"FAIL","findings":["notes are never saved"],
                       "repro_tests":["test_notes"]})
            );
            assert_eq!(h["last_outcome"]["outcome"], "verifier_fail");
        }
    }
}

#[test]
fn clean_test_card_waits_for_red_execution_across_restarts() {
    let mut spec = chore(CARD);
    spec.kind = CardKind::Test;
    spec.acceptance = Some(Acceptance {
        card: CARD.into(),
        paths: spec.owns_paths.clone(),
        test_ids: vec!["test_notes".into()],
    });
    let f = Registered::with_card(spec);
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    for _ in 0..2 {
        assert_eq!(f.check().unwrap(), Turn::Checking);
        assert_eq!(
            read::get_card(&f.conn, CARD).unwrap().unwrap().state,
            "red_check"
        );
    }
    assert_eq!(f.records(), 0);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

fn registered_build() -> Registered {
    use orch_engine::acceptance::{PinInput, pin};
    use orch_engine::criteria::{DoneCriterion, Expect};

    let paths = vec!["test_notes.py".to_string()];
    let mut test = CardSpec::new(SIBLING, CardKind::Test, "Test notes", "Add a red test");
    test.owns_paths = paths.clone();
    let mut spec = chore(CARD);
    spec.kind = CardKind::Build;
    spec.acceptance = Some(Acceptance {
        card: SIBLING.into(),
        paths: paths.clone(),
        test_ids: vec!["test_notes".into()],
    });
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_absent.txt".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let mut f = Registered::with_cards(spec, test);
    let tests = one_file(
        &f.git,
        "test_notes.py",
        b"def test_notes():\n    assert False\n",
    );
    let pinned = pin(
        &f.git,
        &PinInput {
            card_id: SIBLING,
            base_commit: &f.git.rev_parse(MAIN).unwrap(),
            test_result_tree: &tests,
            acceptance_paths: &paths,
            lock: None,
        },
    )
    .unwrap();
    orch_store::write(&mut f.conn, |tx| {
        work::set_acceptance(
            tx,
            SIBLING,
            &pinned.git_ref,
            &pinned.hashes_record(),
            Fixed.now(),
        )?;
        work::set_card_state(tx, SIBLING, "pinned", None, Fixed.now())
    })
    .unwrap();
    f
}

#[test]
fn build_with_a_missing_doctest_target_is_a_card_problem() {
    let f = registered_build();
    assert_eq!(f.dispatch().unwrap(), Turn::Checking);
    assert_eq!(f.check().unwrap(), Turn::Held);
    let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(hold.kind.as_deref(), Some("card_problem"));
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert_eq!(f.records(), 0);
}

#[test]
fn check_error_preserves_blocked_work_and_backs_off_other_builds() {
    for blocked in [true, false] {
        let f = registered_build();
        assert_eq!(
            f.run(
                WRITER,
                Action::Change("notes.txt", "partial", blocked),
                &mut available
            )
            .unwrap(),
            Turn::Checking
        );
        // Simulate a saved build start tree that lacks the pinned tests.
        let start = f.git.tree_of(MAIN).unwrap();
        f.conn
            .execute("UPDATE attempts SET start_tree=?", [&start])
            .unwrap();
        let a = read::list_attempts_for_card(&f.conn, CARD)
            .unwrap()
            .pop()
            .unwrap();
        if blocked {
            assert_eq!(f.check().unwrap(), Turn::Held);
            let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
            assert_eq!(hold.kind.as_deref(), Some("blocked"));
            let facts = hold.facts.unwrap();
            assert_eq!(facts["checks"], "error");
            assert_eq!(facts["check_report"], "");
            // The manager's own trouble, not the worker's.
            let handoff = read::kv_get(&f.conn, "card:C00001:handoff")
                .unwrap()
                .unwrap();
            assert_eq!(handoff["checks"][0]["cause"], "environment");
            assert_eq!(
                read::kv_get(&f.conn, "card:C00001:resume_seed")
                    .unwrap()
                    .unwrap(),
                json!({"attempt":a.id, "start_tree":start, "tree":a.result_tree})
            );
        } else {
            let now = epoch_now();
            assert_eq!(f.check().unwrap(), Turn::Retry);
            let retry = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
            assert!(retry.not_before >= now + 30.0);
            assert!(retry.avoid.is_empty());
        }
        assert_eq!(f.check().unwrap(), Turn::Idle);
        assert_eq!(f.records(), 0);
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
        assert!(
            work::latest_verdict_for_card(&f.conn, CARD)
                .unwrap()
                .is_none()
        );
    }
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

    // An offering already off for another reason keeps that reason: another version of the
    // CLI must not turn it back on.
    let mut off = Registered::with_routes(split_routes);
    orch_store::write(&mut off.conn, |tx| {
        orch_store::routes::disable(
            tx,
            &orch_store::routes::Offering {
                id: SECOND,
                harness: "codex",
                route: "codex_chatgpt",
                model_alias: "other",
                model: "other",
                effort: Some("high"),
                model_vendor: "openai",
                limit_owner: "openai:subscription",
            },
            "worker login required",
            1.0,
        )
    })
    .unwrap();
    assert_eq!(
        off.run(WRITER, Action::Drift, &mut available).unwrap(),
        Turn::Retry
    );
    assert_eq!(
        disabled_reason(&off.conn, SECOND).as_deref(),
        Some("worker login required")
    );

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

/// What a screen sends for an action, with its confirmation answered.
fn act(
    conn: &mut Connection,
    params: orch_contract::ActionParams,
) -> orch_contract::ActionResponse {
    use orch_contract::{ActionParams, ActionRequest, ActionStatus, Expect};
    let request = |id: &str, params: ActionParams| ActionRequest {
        request_id: id.into(),
        action: params.action(),
        item_id: None,
        target: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    };
    let board = orch_engine::human::handler::Board::new();
    let now = epoch_now();
    let facts = orch_engine::uxview::EngineFacts::new("run-1", now);
    let answer = board
        .answer(conn, &facts, &request("r-act", params), 0, now)
        .unwrap();
    if answer.status != ActionStatus::NeedsConfirm {
        return answer;
    }
    let challenge_id = answer.challenge.clone().unwrap().challenge_id;
    let confirm = request("r-confirm", ActionParams::Confirm { challenge_id });
    board.answer(conn, &facts, &confirm, 0, now).unwrap()
}

fn enable_offering(conn: &mut Connection, offering: &str) -> orch_contract::ActionResponse {
    let offering_id = offering.into();
    act(
        conn,
        orch_contract::ActionParams::OfferingEnable { offering_id },
    )
}

fn disabled_reason(conn: &Connection, offering: &str) -> Option<String> {
    conn.query_row(
        "SELECT disabled_reason FROM offerings WHERE id = ?1 AND disabled = 1",
        [offering],
        |r| r.get(0),
    )
    .ok()
}

#[test]
fn an_offering_the_person_turns_off_stays_off_until_the_person_turns_it_on() {
    use orch_contract::{ActionParams, ActionStatus, LoginState};
    use orch_engine::human::handler::Board;

    let mut f = Registered::new();
    // Off for a login first: the person's word outlasts the login's return.
    f.conn
        .execute(
            "UPDATE offerings SET disabled = 1, disabled_reason = ?1",
            [orch_engine::manager::logins::LOGIN_MISSING],
        )
        .unwrap();
    let off = |conn: &mut Connection, id: &str| {
        let offering_id = id.into();
        act(conn, ActionParams::OfferingDisable { offering_id })
    };
    let answer = off(&mut f.conn, WRITER);
    assert_eq!(answer.status, ActionStatus::Done, "{:?}", answer.error);
    let recheck = orch_contract::ActionRequest {
        request_id: "r-recheck".into(),
        action: orch_contract::ActionKind::CliRecheck,
        item_id: None,
        target: None,
        params: ActionParams::CliRecheck {
            harness: "codex".into(),
        },
        expect: orch_contract::Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    };
    let board = Board::new().with_cli_probe(|harness| orch_contract::CliDetect {
        harness: harness.into(),
        path_display: None,
        version: None,
        tested: true,
        adapter: "available".into(),
        login: LoginState::Ok,
        credential: "ok".into(),
        model_tiers: None,
        quota_source: orch_contract::QuotaSource::Passive,
        catalog_source: "observed".into(),
    });
    let now = epoch_now();
    let facts = orch_engine::uxview::EngineFacts::new("run-1", now);
    let answer = board.answer(&mut f.conn, &facts, &recheck, 0, now).unwrap();
    assert_eq!(answer.status, ActionStatus::Done, "{:?}", answer.error);
    assert_eq!(disabled_reason(&f.conn, SECOND), None);
    assert!(disabled_reason(&f.conn, WRITER).is_some());
    assert_eq!(
        enable_offering(&mut f.conn, WRITER).status,
        ActionStatus::Done
    );
    assert_eq!(disabled_reason(&f.conn, WRITER), None);
    let unknown = off(&mut f.conn, "codex.codex_chatgpt.nope.high");
    assert_eq!(unknown.error.unwrap().code, "not_found");
}

#[test]
fn a_drift_disabled_offering_can_be_turned_back_on() {
    use orch_contract::ActionStatus;

    let mut f = Registered::new();
    assert_eq!(
        f.run(WRITER, Action::Drift, &mut available).unwrap(),
        Turn::Retry
    );
    assert!(disabled_reason(&f.conn, WRITER).is_some());
    let answer = enable_offering(&mut f.conn, WRITER);
    assert_eq!(answer.status, ActionStatus::Done, "{:?}", answer.error);
    assert_eq!(disabled_reason(&f.conn, WRITER), None);
    let enabled: i64 = f
        .conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'offering_enabled' \
             AND json_extract(subject_ids, '$.offering') = ?1",
            [WRITER],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(enabled, 1);
    // A second press finds nothing to turn on and stays harmless; an unknown id is refused.
    assert_eq!(
        enable_offering(&mut f.conn, WRITER).status,
        ActionStatus::Done
    );
    let unknown = enable_offering(&mut f.conn, "codex.codex_chatgpt.nope.high");
    assert_eq!(unknown.status, ActionStatus::Rejected);
    assert_eq!(unknown.error.unwrap().code, "not_found");
}

/// §0 H: an offering turned off after a credential leak needs the person's identity, which
/// this socket cannot verify. A later disable reason does not wash the leak away.
#[test]
fn an_offering_off_after_a_credential_leak_is_not_turned_on() {
    use orch_contract::ActionStatus;

    let mut f = Registered::new();
    assert_eq!(
        f.run(WRITER, Action::Drift, &mut available).unwrap(),
        Turn::Retry
    );
    orch_store::write(&mut f.conn, |tx| {
        orch_engine::events::emit(
            tx,
            "leak_detected",
            orch_engine::events::Level::High,
            &[("offering".to_owned(), WRITER.to_owned())].into(),
            &[("registered".to_owned(), true.into())]
                .into_iter()
                .collect(),
            1.0,
        )
        .map(|_| ())
        .map_err(|_| orch_store::StoreError::Invalid("leak event"))
    })
    .unwrap();
    let answer = enable_offering(&mut f.conn, WRITER);
    assert_eq!(answer.status, ActionStatus::Rejected);
    assert_eq!(answer.error.unwrap().code, "refused");
    assert!(disabled_reason(&f.conn, WRITER).is_some());
}
