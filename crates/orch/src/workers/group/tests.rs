use super::{Entered, Group};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SHORT: Duration = Duration::from_millis(200);

// A leader of its own group that ignores SIGINT and SIGTERM (and so does the
// sleep it waits on): only the final SIGKILL ends it.
// It says so once its traps are in place.
fn stubborn() -> Child {
    use std::io::Read;
    let mut child = Command::new("/bin/sh")
        .args(["-c", "trap '' INT TERM; echo; exec /bin/sleep 30"])
        .env_clear()
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0u8];
    child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
    child
}

// A shell would wait for its child after SIGINT, so the leader is sleep itself.
fn polite() -> Child {
    Command::new("/bin/sleep")
        .arg("30")
        .env_clear()
        .process_group(0)
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

fn exited(pid: u32) -> bool {
    let out = Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    stat.trim().is_empty() || stat.trim_start().starts_with('Z')
}

// The launcher's order: leave the group while the leader is unreaped, then reap.
fn supervise(
    mut child: Child,
    entered: Option<Entered>,
    limit: Duration,
) -> (ExitStatus, Duration) {
    let start = Instant::now();
    while !exited(child.id()) {
        assert!(
            start.elapsed() < limit,
            "the worker was not stopped in time"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(entered);
    (child.wait().unwrap(), start.elapsed())
}

#[test]
fn a_stop_runs_the_reference_sequence_up_to_sigkill() {
    use std::os::unix::process::ExitStatusExt;
    let group = Arc::new(Group::with_graces(SHORT, SHORT));
    let child = stubborn();
    let entered = group.enter(child.id());
    assert!(entered.is_some());
    group.stop();
    let (status, took) = supervise(child, entered, Duration::from_secs(10));
    assert_eq!(status.signal(), Some(9));
    assert!(
        took >= SHORT * 2,
        "SIGKILL came before both graces: {took:?}"
    );
}

#[test]
fn an_interrupted_leader_ends_the_sequence_early() {
    use std::os::unix::process::ExitStatusExt;
    let group = Arc::new(Group::with_graces(Duration::from_secs(20), SHORT));
    let child = polite();
    let entered = group.enter(child.id());
    group.stop();
    let (status, took) = supervise(child, entered, Duration::from_secs(10));
    assert_eq!(status.signal(), Some(2));
    assert!(took < Duration::from_secs(5));
}

#[test]
fn a_stop_before_spawn_ends_the_next_leader_at_once() {
    let group = Arc::new(Group::with_graces(SHORT, SHORT));
    group.stop();
    group.stop();
    assert!(group.stop_requested());
    let child = stubborn();
    let entered = group.enter(child.id());
    let (status, _) = supervise(child, entered, Duration::from_secs(10));
    assert!(!status.success());
}

#[test]
fn a_group_that_was_left_is_never_signalled() {
    let group = Arc::new(Group::with_graces(SHORT, SHORT));
    let mut child = polite();
    // Leave without the leader having exited: nothing may reach it any more.
    drop(group.enter(child.id()));
    group.stop();
    std::thread::sleep(SHORT * 3);
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn the_first_leader_is_reported_once_and_bad_ids_are_refused() {
    let group = Arc::new(Group::default());
    assert_eq!(group.take_spawned(), None);
    assert!(group.enter(0).is_none());
    assert!(group.enter(1).is_none());
    assert!(group.enter(u32::MAX).is_none());
    let first = group.enter(4242);
    let second = group.enter(4343);
    assert_eq!(group.take_spawned(), Some(4242));
    assert_eq!(group.take_spawned(), None);
    drop((first, second));
}

#[test]
fn entered_says_a_leader_entered_and_leaves_both_reports() {
    let group = Arc::new(Group::default());
    assert!(group.enter(1).is_none());
    assert!(!group.entered());
    drop(group.enter(4242));
    group.mark_initialized();
    // Read twice after the leader left, as a judge does after its run.
    assert!(group.entered() && group.entered());
    // Recovery still gets the PID and the admission gate the init, once each.
    assert_eq!(group.take_spawned(), Some(4242));
    assert!(group.take_initialized());
    assert_eq!(group.take_spawned(), None);
    assert!(!group.take_initialized());
    assert!(group.entered());
}

#[test]
fn a_counted_leader_is_among_the_managers_groups_while_it_runs() {
    let groups = orch_engine::manager::resident::Groups::default();
    for controlled in [false, true] {
        let group = Arc::new(Group::default());
        let mut child = polite();
        // Not counted: a worker's group reaches the manager through its pool.
        let entered = group.enter(child.id()).unwrap();
        assert!(groups.current().is_empty());
        drop(entered);
        group.count_in(groups.clone());
        let pid = child.id();
        let entered = if controlled {
            group.enter_controlled(pid)
        } else {
            group.enter(pid)
        }
        .unwrap();
        assert_eq!(groups.current(), [i64::from(pid)].into());
        drop(entered);
        assert!(groups.current().is_empty(), "left with its leader");
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[test]
fn a_controlled_leader_relies_on_cancel_without_duplicate_signals() {
    let group = Arc::new(Group::with_graces(SHORT, SHORT));
    let cancel = group.cancel_handle();
    assert!(!cancel.is_cancelled());
    let mut child = polite();
    let entered = group.enter_controlled(child.id()).unwrap();
    assert_eq!(group.take_spawned(), Some(i64::from(child.id())));
    assert!(!group.take_initialized());
    group.mark_initialized();
    assert!(group.take_initialized());
    assert!(!group.take_initialized());
    group.stop();
    assert!(group.stop_requested());
    assert!(cancel.is_cancelled());
    // Cooperative cancellation belongs to the adapter: Group must not also signal the leader.
    std::thread::sleep(SHORT * 3);
    assert!(child.try_wait().unwrap().is_none());
    drop(entered);
    child.kill().unwrap();
    child.wait().unwrap();
}
