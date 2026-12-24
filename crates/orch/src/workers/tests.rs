use super::*;
use orch_engine::manager::cli::Usage;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(10);

struct Scratch(StatePaths);

impl Scratch {
    fn new() -> Self {
        let id = RandomState::new().hash_one(());
        let root = std::env::temp_dir().join(format!("orch-fanout-{id:016x}"));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        Self(StatePaths::new(root.canonicalize().unwrap()))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0.root);
    }
}

fn offerings() -> [Offering; 3] {
    [
        ("claude", "claude_plan", "anthropic", "max"),
        ("agy", "google_plan", "google", "high"),
        ("codex", "codex_chatgpt", "openai", "medium"),
    ]
    .map(|(h, r, v, e)| Offering {
        id: Offering::make_id(h, r, "writer", Some(e)),
        harness: h.into(),
        route: r.into(),
        model_vendor: v.into(),
        model: format!("{v}-test"),
        limit_owner: format!("{v}:subscription"),
        model_alias: "writer".into(),
        effort: Some(e.into()),
    })
}

struct Fake(&'static str);

impl Adapter for Fake {
    fn workspace(&self, _: &Offering) -> Result<Workspace, WorkerFailure> {
        Ok(Workspace {
            rule_names: &[],
            root_rule_names: &[],
            refuse_links_into: vec![],
        })
    }

    fn invoke(&mut self, request: Request<'_>) -> Result<Response, Failure> {
        assert_eq!(request.offering.harness, self.0);
        Ok(Response {
            message: self.0.into(),
            usage: Usage::default(),
            files_read: Default::default(),
        })
    }
}

fn fakes() -> Bindings {
    Bindings {
        claude: Some(|_, _, _, _| Ok(Some(Box::new(Fake("claude"))))),
        agy: Some(|_, _, _, _| Ok(Some(Box::new(Fake("agy"))))),
        codex: Some(|_, _, _, _| Ok(Some(Box::new(Fake("codex"))))),
    }
}

fn invoke(worker: &mut Bound, offering: &Offering) -> Result<Response, Failure> {
    let paths = worker.paths.clone();
    worker.invoke(Request {
        workdir: &paths.root,
        offering,
        effort: Some("low"),
        prompt: "fixture",
        write_deny: &[],
        project: &Default::default(),
        timeout: LIMIT,
    })
}

#[test]
fn no_fallback_on_missing_busy_or_mismatched_routes() {
    let Scratch(ref paths) = Scratch::new();
    let [claude, mut agy, codex] = offerings();
    let bind = |registry: &Bindings, o| registry.bind(paths, "C00001", o);
    assert!(matches!(
        bind(&Bindings::managed(), &claude),
        Err(Transient)
    ));
    assert!(matches!(bind(&Bindings::managed(), &agy), Err(Drift)));
    let absent = Bindings {
        claude: None,
        agy: None,
        codex: None,
    };
    assert!(matches!(bind(&absent, &claude), Err(Drift)));
    assert!(matches!(bind(&absent, &agy), Err(Drift)));
    let mut registry = fakes();
    registry.codex = Some(|_, _, _, _| Ok(None));
    assert!(matches!(bind(&registry, &codex), Ok(None)));
    registry.codex = Some(|_, _, _, _| Err(LoginRequired));
    assert!(matches!(bind(&registry, &codex), Err(LoginRequired)));
    // Harness and model vendor are independent on this subscription.
    agy.model_vendor = "anthropic".into();
    let mut google = registry.bind(paths, "C00001", &agy).unwrap().unwrap();
    assert_eq!(invoke(&mut google, &agy).ok().unwrap().message, "agy");
    assert!(matches!(
        invoke(&mut google, &agy),
        Err(Failure::Infra(Drift))
    ));
    for field in ["id", "route", "owner", "vendor", "harness"] {
        let mut bad = claude.clone();
        match field {
            "id" => bad.id = agy.id.clone(),
            "route" => bad.route = "claude_api".into(),
            "owner" => bad.limit_owner = codex.limit_owner.clone(),
            "vendor" => bad.model_vendor = "google".into(),
            _ => bad.harness = "unknown".into(),
        }
        if field != "id" {
            bad.id = Offering::make_id(
                &bad.harness,
                &bad.route,
                &bad.model_alias,
                bad.effort.as_deref(),
            );
        }
        assert!(matches!(registry.bind(paths, "C00001", &bad), Err(Drift)));
    }
}

#[test]
fn reject_mutated_model_and_stop_between_binding_and_invoke() {
    let Scratch(ref paths) = Scratch::new();
    let route = &offerings()[0];
    let bind = || fakes().bind(paths, "C00001", route);
    let mut changed = route.clone();
    changed.model.push_str("-other");
    let mut first = bind().unwrap().unwrap();
    assert!(matches!(first.workspace(&changed), Err(Drift)));
    assert!(matches!(
        invoke(&mut first, &changed),
        Err(Failure::Infra(Drift))
    ));
    let mut second = bind().unwrap().unwrap();
    fs::write(paths.stop_request(), "").unwrap();
    assert!(matches!(bind(), Ok(None)));
    assert!(matches!(
        invoke(&mut second, route),
        Err(Failure::Infra(Transient))
    ));
}

struct Gated {
    inner: Box<dyn Adapter + Send>,
    entered: Sender<String>,
    release: Receiver<()>,
}

impl Adapter for Gated {
    fn workspace(&self, o: &Offering) -> Result<Workspace, WorkerFailure> {
        self.inner.workspace(o)
    }

    fn invoke(&mut self, request: Request<'_>) -> Result<Response, Failure> {
        let reply = self.inner.invoke(request)?;
        self.entered.send(reply.message.clone()).unwrap();
        self.release.recv_timeout(LIMIT).unwrap();
        if reply.message == "agy" {
            return Err(Failure::Infra(WorkerFailure::Timeout));
        }
        Ok(reply)
    }
}

fn next(mut poll: impl FnMut() -> Option<Completion>) -> Completion {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(done) = poll() {
            return done;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

#[test]
fn resident_pool_preserves_busy_seats_and_forwards_each_result_once() {
    let Scratch(ref paths) = Scratch::new();
    let [claude, _, codex] = offerings();
    let mut bindings = fakes();
    bindings.codex = Some(|_, _, _, _| Ok(None));
    let mut pool = ManagedPool::with_bindings(paths, bindings);
    assert!(matches!(pool.bind("C00001", &codex), Ok(None)));
    assert!(pool.try_join().is_none());
    let worker = pool.bind("C00002", &claude).unwrap().unwrap();
    let (send, recv) = mpsc::channel();
    pool.running
        .launch(worker, "A2", move |_, _| {
            recv.recv_timeout(LIMIT).unwrap();
            WorkResult::Infra(WorkerFailure::Timeout)
        })
        .unwrap();
    assert!(pool.try_join().is_none());
    // No registered process was spawned for this worker.
    assert!(pool.measurements().is_empty());
    send.send(()).unwrap();
    let done = next(|| pool.try_join());
    assert_eq!(done.card_id, "C00002");
    assert_eq!(done.attempt_id, "A2");
    assert_eq!(done.offering_id, claude.id);
    assert_eq!(done.result, WorkResult::Infra(WorkerFailure::Timeout));
    assert!(pool.try_join().is_none());
    assert!(pool.measurements().is_empty());
}

#[test]
fn three_overlapping_invocations_finish_independently_and_match_their_claims() {
    let Scratch(ref paths) = Scratch::new();
    let mut pool = InFlight::new(paths);
    let (entered, arrivals) = mpsc::channel();
    let mut releases = Vec::new();
    let registry = fakes();
    let routes = offerings();
    for (index, route) in routes.iter().enumerate() {
        let card = format!("C{:05}", index + 1);
        let attempt = format!("A{}", index + 1);
        let mut worker = registry.bind(paths, &card, route).unwrap().unwrap();
        let (release, wait) = mpsc::channel();
        releases.push(release);
        worker.adapter = Some(Box::new(Gated {
            inner: worker.adapter.take().unwrap(),
            entered: entered.clone(),
            release: wait,
        }));
        pool.launch(worker, &attempt, |mut worker, _| {
            let route = worker.offering.clone();
            match invoke(&mut worker, &route) {
                Ok(reply) => WorkResult::Succeeded {
                    tree: "tree".into(),
                    served_model: Some(reply.message),
                },
                Err(Failure::Infra(e)) => WorkResult::Infra(e),
                Err(_) => panic!("unexpected failure"),
            }
        })
        .unwrap();
    }
    // No release is sent until all three adapters have entered invoke.
    let mut seen = [(); 3].map(|_| arrivals.recv_timeout(LIMIT).unwrap());
    seen.sort();
    assert_eq!(seen, ["agy", "claude", "codex"]);
    assert!(pool.try_join().is_none());
    // These fakes never launch a CLI. They must not gain free headroom.
    let samples = pool.samples();
    assert_eq!(samples.len(), 3);
    assert!(samples.iter().all(|s| s.bytes.is_none()));
    assert!(
        samples
            .iter()
            .all(|s| s.reservation(8192).unreserved() == 8192)
    );
    for (card, attempt) in [("C00001", "A4"), ("C00004", "A2")] {
        let duplicate = registry.bind(paths, card, &routes[2]).unwrap().unwrap();
        assert_eq!(
            pool.launch(duplicate, attempt, |_, _| unreachable!()),
            Err(Transient)
        );
    }
    for index in [1, 2, 0] {
        releases[index].send(()).unwrap();
        let done = next(|| pool.try_join());
        assert_eq!(done.card_id, format!("C{:05}", index + 1));
        assert_eq!(done.attempt_id, format!("A{}", index + 1));
        assert_eq!(done.offering_id, routes[index].id);
        if index == 1 {
            assert_eq!(done.result, WorkResult::Infra(WorkerFailure::Timeout));
        } else {
            assert_eq!(
                done.result,
                WorkResult::Succeeded {
                    tree: "tree".into(),
                    served_model: Some(routes[index].harness.clone())
                }
            );
        }
    }
    assert!(pool.is_empty() && pool.try_join().is_none());
}

#[test]
fn refuse_cross_installation_and_join_failed_threads_before_reusing_a_card() {
    let Scratch(ref paths) = Scratch::new();
    let Scratch(ref other) = Scratch::new();
    let mut pool = InFlight::new(paths);
    let bind = |root| {
        fakes()
            .bind(root, "C00001", &offerings()[2])
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        pool.launch(bind(other), "A1", |_, _| unreachable!()),
        Err(Drift)
    );
    assert_eq!(
        pool.launch(bind(paths), "../A1", |_, _| unreachable!()),
        Err(Drift)
    );
    pool.launch(bind(paths), "A1", |_, _| panic!("fake failure"))
        .unwrap();
    assert_eq!(
        next(|| pool.try_join()).result,
        WorkResult::Infra(Transient)
    );
    let (sent, received) = mpsc::channel();
    pool.launch(bind(paths), "A2", move |_, _| {
        sent.send(()).unwrap();
        WorkResult::Infra(Transient)
    })
    .unwrap();
    drop(pool);
    received.try_recv().unwrap();
}

fn leader_exited(pid: u32) -> bool {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    stat.trim().is_empty() || stat.trim_start().starts_with('Z')
}

#[test]
fn the_pool_reports_each_worker_group_once_and_cancel_ends_that_worker() {
    use std::os::unix::process::CommandExt;
    let Scratch(ref paths) = Scratch::new();
    let route = &offerings()[0];
    let mut pool = ManagedPool::with_bindings(paths, fakes());
    let worker = pool.bind("C00001", route).unwrap().unwrap();
    let (spawned, leader) = mpsc::channel();
    pool.running
        .launch(worker, "A1", move |bound, _| {
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap();
            // The launcher's order: enter after spawn, leave before reaping.
            let entered = bound.group.enter(child.id());
            spawned.send(child.id()).unwrap();
            let deadline = Instant::now() + LIMIT;
            let mut ended = true;
            while !leader_exited(child.id()) {
                if Instant::now() >= deadline {
                    ended = false;
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(entered);
            child.wait().unwrap();
            // A panic here would join as Transient too, so report a miss distinctly.
            WorkResult::Infra(if ended {
                Transient
            } else {
                WorkerFailure::Timeout
            })
        })
        .unwrap();
    let pid = leader.recv_timeout(LIMIT).unwrap();
    assert_eq!(pool.spawned(), vec![("A1".to_owned(), i64::from(pid))]);
    assert!(pool.spawned().is_empty());
    pool.cancel("A2");
    assert!(pool.try_join().is_none());
    pool.cancel("A1");
    let done = next(|| pool.try_join());
    assert_eq!(done.attempt_id, "A1");
    assert_eq!(done.result, WorkResult::Infra(Transient));
}

#[test]
fn a_worker_cancelled_before_its_turn_never_launches() {
    let Scratch(ref paths) = Scratch::new();
    let route = &offerings()[0];
    let mut worker = fakes().bind(paths, "C00001", route).unwrap().unwrap();
    worker.group.stop();
    assert!(matches!(
        invoke(&mut worker, route),
        Err(Failure::Infra(Transient))
    ));
}

#[test]
fn the_pool_reports_each_turn_once_its_init_passed_for_the_admission_gate() {
    use std::os::unix::process::CommandExt;
    let Scratch(ref paths) = Scratch::new();
    let route = &offerings()[0];
    let mut pool = ManagedPool::with_bindings(paths, fakes());
    let worker = pool.bind("C00001", route).unwrap().unwrap();
    let group = worker.group();
    let (go, launch) = mpsc::channel();
    let (spawned, leader) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    pool.running
        .launch(worker, "A1", move |bound, _| {
            launch.recv_timeout(LIMIT).unwrap();
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap();
            // The Claude and agy launchers' hook at spawn.
            let entered = entry(&bound.group)(child.id());
            spawned.send(child.id()).unwrap();
            let _ = wait.recv_timeout(LIMIT);
            drop(entered);
            let _ = child.kill();
            child.wait().unwrap();
            WorkResult::Infra(Transient)
        })
        .unwrap();
    // Admitted but not started: the gate keeps waiting.
    assert!(pool.initialized().is_empty());
    go.send(()).unwrap();
    let pid = leader.recv_timeout(LIMIT).unwrap();
    // Stop and recovery get the group at spawn; the gate waits for the init.
    assert_eq!(pool.spawned(), vec![("A1".to_owned(), i64::from(pid))]);
    assert!(pool.initialized().is_empty());
    let init = initialized(&group);
    init();
    assert_eq!(pool.initialized(), vec!["A1".to_owned()]);
    init();
    assert!(pool.initialized().is_empty());
    release.send(()).unwrap();
    assert_eq!(next(|| pool.try_join()).attempt_id, "A1");
    assert!(pool.initialized().is_empty());
}

// When the next admission may be decided after a Claude or agy turn admitted
// at 0 s, through their launchers' hooks, whose init passes at `init` seconds,
// if at all. The manager ticks each second as in resident.rs. The leader's pid
// is fake: nothing here stops the group.
fn next_admission(init: Option<f64>) -> f64 {
    use orch_engine::admission::{AdmissionGate, MAX_WAIT_S};
    let Scratch(ref paths) = Scratch::new();
    let mut pool = ManagedPool::with_bindings(paths, fakes());
    let worker = pool.bind("C00001", &offerings()[0]).unwrap().unwrap();
    let group = worker.group();
    let (release, wait) = mpsc::channel::<()>();
    pool.running
        .launch(worker, "A1", move |_, _| {
            let _ = wait.recv();
            WorkResult::Infra(Transient)
        })
        .unwrap();
    let mut gate = AdmissionGate::new();
    gate.record_admit("A1", 0.);
    // Declared after the pool, so it leaves first even when a check fails and
    // the pool's drop finds no leader to signal.
    let entered = entry(&group)(4242);
    assert_eq!(pool.spawned(), vec![("A1".to_owned(), 4242)]);
    let mut decided = None;
    for now in (0..=MAX_WAIT_S as u32).map(f64::from) {
        if init == Some(now) {
            initialized(&group)();
        }
        for id in pool.initialized() {
            gate.record_stable(&id, now);
        }
        if gate.may_decide(now) {
            decided = Some(now);
            break;
        }
    }
    drop(entered);
    release.send(()).unwrap();
    assert_eq!(next(|| pool.try_join()).attempt_id, "A1");
    decided.unwrap()
}

#[test]
fn an_init_at_45_s_lets_the_next_admission_in_at_75_s() {
    assert_eq!(next_admission(Some(45.)), 75.);
}

#[test]
fn a_turn_whose_init_never_comes_holds_the_next_admission_for_2_minutes() {
    assert_eq!(next_admission(None), 120.);
}

#[test]
fn dropping_the_pool_stops_a_running_worker_before_joining_it() {
    use std::os::unix::process::CommandExt;
    let Scratch(ref paths) = Scratch::new();
    let route = &offerings()[0];
    let mut pool = InFlight::new(paths);
    let worker = fakes().bind(paths, "C00001", route).unwrap().unwrap();
    let (spawned, leader) = mpsc::channel();
    let (sent, ended) = mpsc::channel();
    pool.launch(worker, "A1", move |bound, _| {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let entered = bound.group.enter(child.id());
        spawned.send(child.id()).unwrap();
        let deadline = Instant::now() + LIMIT;
        let mut stopped = true;
        while !leader_exited(child.id()) {
            if Instant::now() >= deadline {
                stopped = false;
                let _ = child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(entered);
        child.wait().unwrap();
        sent.send(stopped).unwrap();
        WorkResult::Infra(Transient)
    })
    .unwrap();
    leader.recv_timeout(LIMIT).unwrap();
    // A supervisor that unwinds must not wait out the whole turn.
    drop(pool);
    assert_eq!(ended.try_recv(), Ok(true));
}

/// A login check that finds its limit used up finds a login all the same.
#[test]
fn a_used_up_limit_is_no_missing_login() {
    use orch_engine::manager::ports::ModelWindow;

    let window = ModelWindow::new("weekly_google").unwrap();
    for limit in [
        WorkerFailure::LimitReached,
        WorkerFailure::LimitUntil(9),
        WorkerFailure::ModelLimit(window, Some(9)),
    ] {
        assert_eq!(login_state(Err(limit)), LoginState::Ok);
    }
    assert_eq!(login_state(Err(LoginRequired)), LoginState::Missing);
    assert_eq!(login_state(Err(Transient)), LoginState::Unknown);
}
