use super::{Process, sample_trees};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
};

// Both shells must wait for their child instead of replacing themselves.
// The echo through cat proves the grandchild is ready before we sample.
fn family() -> (Child, Process, Process) {
    let mut job = Command::new("/bin/sh")
        .args(["-c", "/bin/sh -c 'echo $$; /bin/cat; :'; :"])
        .env_clear()
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(job.stdin.as_mut().unwrap(), "ready").unwrap();
    let mut lines = BufReader::new(job.stdout.take().unwrap()).lines();
    let child_pid = lines.next().unwrap().unwrap().parse().unwrap();
    assert_eq!(lines.next().unwrap().unwrap(), "ready");
    let parent = Process::open(job.id() as i32).unwrap();
    let child = Process::open(child_pid).unwrap();
    (job, parent, child)
}

#[test]
fn two_workers_own_separate_trees_and_a_nested_root_takes_only_its_subtree() {
    let (mut first, a, b) = family();
    let (mut second, c, _) = family();
    assert!(a.is_group_child(std::process::id() as i32));
    assert!(!a.is_group_child(c.pid));
    assert!(!b.is_group_child(a.pid));
    let own = a.bytes().unwrap();
    let jobs = sample_trees(&[&a, &c]);
    let jobs_bytes = jobs[0].unwrap().bytes;
    assert!(jobs_bytes > own);
    for item in jobs {
        let sample = item.unwrap();
        assert_eq!(sample.processes, 3);
        assert!(sample.bytes > 0);
    }
    let nested = sample_trees(&[&b, &a, &c]);
    assert_eq!(nested[0].unwrap().processes, 2);
    assert_eq!(nested[1].unwrap().processes, 1);
    assert!(nested[1].unwrap().bytes < jobs_bytes);
    assert_eq!(nested[2].unwrap().processes, 3);
    let duplicate = sample_trees(&[&a, &b, &b]);
    assert_eq!(duplicate[0].unwrap().processes, 1);
    assert_eq!(duplicate[1..], [None, None]);

    assert!(first.wait().unwrap().success());
    let remaining = sample_trees(&[&a, &b, &c]);
    assert_eq!(remaining[..2], [None, None]);
    assert_eq!(remaining[2].unwrap().processes, 3);
    assert!(second.wait().unwrap().success());
}

#[test]
fn ambiguous_or_missing_roots_never_yield_a_partial_result() {
    assert!(sample_trees(&[]).is_empty());
    assert!(Process::open(0).is_none());
    assert!(Process::open(-1).is_none());
    let (mut job, root, _) = family();
    let alias = Process::open(job.id() as i32).unwrap();
    assert_eq!(sample_trees(&[&alias, &root]), [None, None]);
    assert!(job.wait().unwrap().success());
    assert_eq!(sample_trees(&[&root]), [None]);
}

#[test]
fn signal_worker_refuses_init_and_its_own_group_and_ends_a_child_group() {
    use super::{Stop, signal_worker};
    for leader in [-1, 0, 1, std::process::id() as i32] {
        assert!(!signal_worker(leader, Stop::Kill));
    }
    let own_group = rustix::process::getpgrp().as_raw_nonzero().get();
    assert!(!signal_worker(own_group, Stop::Terminate));
    let (mut job, parent, child) = family();
    assert_ne!(parent.pid, child.pid);
    assert!(signal_worker(parent.pid, Stop::Kill));
    job.wait().unwrap();
    // The grandchild shares the group, so the group signal reached it too.
    #[cfg(target_os = "linux")]
    for _ in 0..200 {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.pid));
        let state = stat.ok().and_then(|s| {
            let rest = s.get(s.rfind(')')? + 2..)?;
            rest.chars().next()
        });
        if matches!(state, None | Some('Z' | 'X')) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    #[cfg(target_os = "linux")]
    panic!("the grandchild outlived its group's SIGKILL");
}
