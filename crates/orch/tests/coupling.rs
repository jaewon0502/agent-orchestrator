//! Exercise the executable's adapter bindings with the production engine.

#[path = "coupling/codex.rs"]
mod codex;

#[path = "coupling/subscriptions.rs"]
mod subscriptions;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use orch_engine::manager::ports::WorkResult;
use orch_engine::manager::resident::Groups;
use orch_engine::manager::turn::deadline;

/// Every turn of this test process runs under the orch binary's own deadline, as the turns of
/// a real manager do.
fn keep_deadlines() {
    deadline::install(env!("CARGO_BIN_EXE_orch").into());
    let _ = orch_adapter_codex::install_turn_supervisor(deadline::wrap);
}

/// How a run ended. A CLI that `started` has its row in the ledger, however its turn ended: a
/// collected turn says itself what it used, and of any other the group tells the watch that
/// it runs.
fn ending(result: WorkResult, started: bool) -> WorkResult {
    let (ended, facts) = result.split();
    let booked = facts.usage.is_some() || matches!(ended, WorkResult::Collected(_));
    assert_eq!(booked, started, "{ended:?}");
    ended
}

/// Runs `run` while another thread notes every process group `groups` holds, and returns
/// what `run` returned with the groups seen. The watch ends with `run`, also when `run`
/// panics, and in any case after a minute.
fn watching_groups<T>(groups: &Groups, run: impl FnOnce() -> T) -> (T, BTreeSet<i64>) {
    /// Ends the watch when dropped, by a return or a panic.
    struct Done<'a>(&'a AtomicBool);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let watch = s.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut seen = BTreeSet::new();
            while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
                seen.extend(groups.current());
                std::thread::sleep(Duration::from_millis(5));
            }
            seen
        });
        let ran = {
            let _done = Done(&done);
            run()
        };
        (ran, watch.join().unwrap())
    })
}

#[test]
fn a_watch_ends_when_what_it_watches_panics() {
    let groups = Groups::default();
    let started = Instant::now();
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        watching_groups::<()>(&groups, || panic!("the judge fails"))
    }));
    assert!(failed.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
}
