//! Exercise the public reader against a migrated store, independent of the TUI.
use super::{ClientError, read};
use std::{fs, os::unix::fs::PermissionsExt};
use tempfile::{TempDir, tempdir};

fn installation() -> TempDir {
    let dir = tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn store(dir: &TempDir) -> orch_store::Connection {
    let db = dir.path().join("orch.db");
    let mut conn = orch_store::open(&db).unwrap();
    fs::set_permissions(db, fs::Permissions::from_mode(0o600)).unwrap();
    orch_store::migrate(&mut conn).unwrap();
    conn.execute_batch(
        r#"INSERT INTO repos(id,source_path,canonical_path,default_branch,created_at)
           VALUES ('R1','/src','/repo','main',1);
           INSERT INTO goals(id,repo_id,prompt,state,allowed_effects,created_at,updated_at)
           VALUES ('G1','R1','build','active','[]',1,1);
           INSERT INTO lineages(id,repo_id,owns_paths,test_ids,created_at,updated_at)
           VALUES ('L1','R1','[]','[]',1,1),('L2','R1','[]','[]',1,1);
           INSERT INTO cards(id,goal_id,repo_id,lineage_id,slug,kind,spec,state,created_at,updated_at)
           VALUES ('C00001','G1','R1','L1','first','build','{}','ready',1,1),
                  ('C00002','G1','R1','L2','second','build','{}','ready',1,1);"#,
    ).unwrap();
    conn
}

#[test]
fn missing_installation_is_never_created_by_the_reader() {
    let dir = installation();
    for root in [dir.path().to_owned(), dir.path().join("missing")] {
        assert!(matches!(read(&root), Err(ClientError::Offline(_))));
    }
    assert!(dir.path().read_dir().unwrap().next().is_none());
}

#[test]
fn a_newer_start_supersedes_the_last_admission_denial() {
    let dir = installation();
    let db = store(&dir);
    db.execute_batch(
        r#"INSERT INTO events(n,id,ts,kind,level,subject_ids,payload)
           VALUES (1,'E1',1,'admission_blocked','info','{"host":"mac"}',
                   '{"reasons":["insufficient memory headroom"]}');"#,
    )
    .unwrap();
    let denial = read(dir.path()).unwrap().last_denial.unwrap();
    assert_eq!(denial.reasons, ["insufficient memory headroom"]);
    db.execute_batch(
        r#"INSERT INTO events(n,id,ts,kind,level,subject_ids,payload)
           VALUES (2,'E2',2,'attempt_started','info','{"card":"C00001","attempt":"A1"}','{}');"#,
    )
    .unwrap();
    assert!(read(dir.path()).unwrap().last_denial.is_none());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn live_workers_are_matched_independently_by_card_and_attempt() {
    use super::observe_worker;
    use std::{
        io::{Read, Write},
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        process::{Child, Command, Stdio},
    };
    fn child() -> Child {
        // The echo confirms that the child is ready and will block on stdin.
        let mut child = Command::new("/bin/cat")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.as_mut().unwrap().write_all(b"x").unwrap();
        child.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
        child
    }
    let dir = installation();
    let db = store(&dir);
    let root = dir.path().canonicalize().unwrap();
    db.execute_batch(
        "UPDATE cards SET state='running';
         INSERT INTO attempts(id,card_id,lineage_id,role,offering_id,host_id,base_sha,start_tree,started_at)
         VALUES ('A1','C00001','L1','build','o','local','base','tree',1),
                ('A2','C00002','L2','build','o','local','base','tree',1);",
    ).unwrap();
    let mut lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(root.join("manager.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    writeln!(lock, "{}", std::process::id()).unwrap();
    let work = root.join("worktrees");
    for name in ["A1", "A2", "A3"] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(work.join(name))
            .unwrap();
    }
    let samples = || {
        let status = read(&root).unwrap();
        [("C00001", "A1"), ("C00002", "A2")].map(|(card, attempt)| {
            let w = status
                .cards
                .iter()
                .find(|c| c.id == card)
                .unwrap()
                .worker
                .as_ref()
                .unwrap();
            assert_eq!(w.attempt, attempt);
            w.bytes
        })
    };

    let mut first = child();
    let mut second = child();
    {
        let _wrong_card = observe_worker(&root, "C00002", &work.join("A1"), first.id()).unwrap();
        let _wrong_attempt =
            observe_worker(&root, "C00002", &work.join("A3"), second.id()).unwrap();
        assert_eq!(samples(), [None, None]);
    }
    let lease = observe_worker(&root, "C00001", &work.join("A1"), first.id()).unwrap();
    let _other = observe_worker(&root, "C00002", &work.join("A2"), second.id()).unwrap();
    assert!(
        samples()
            .into_iter()
            .all(|bytes| bytes.is_some_and(|n| n > 0))
    );
    // A stale lease alone cannot keep reporting a child that has exited.
    assert!(second.wait().unwrap().success());
    assert!(matches!(samples(), [Some(_), None]));
    drop(lease);
    assert!(first.try_wait().unwrap().is_none());
    assert_eq!(samples(), [None, None]);
    assert!(first.wait().unwrap().success());
}
