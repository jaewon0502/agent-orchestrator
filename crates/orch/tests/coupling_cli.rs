//! The executable cannot discover a binary or create state on a bad request.

use std::ffi::OsString;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::process::Command;

use orch_engine::manager::runtime::codex_homes;
use orch_engine::state::{STATE_ENV, StatePaths};

struct Scratch(StatePaths);

impl Scratch {
    fn new() -> Self {
        let id = RandomState::new().hash_one(());
        let dir = std::env::temp_dir().join(format!("orch-state-{id:016x}"));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self(StatePaths::new(dir.canonicalize().unwrap()))
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_orch"));
        cmd.env_clear().env(STATE_ENV, &self.0.root);
        cmd
    }

    fn empty(&self) {
        assert!(self.0.root.read_dir().unwrap().next().is_none());
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0.root);
    }
}

#[test]
fn only_explicit_phase_commands_access_state() {
    let d = Scratch::new();
    for (args, code) in [
        // DESIGN.md §22.4: the status without a terminal, 4 without an installation.
        (vec![], 4),
        (vec!["--help"], 0),
        (vec!["__manager"], 2),
        (vec!["__manager", "--resident-local", "R1"], 2),
        (vec!["__manager", "--resident-local", "R1", "python"], 2),
        (vec!["__manager", "--resident-local", "", "/tmp/python"], 2),
        (
            vec![
                "__manager",
                "--resident-local",
                "R1",
                "/tmp/python",
                "extra",
            ],
            2,
        ),
        (vec!["__manager", "--worker-once", "R1", "C1"], 2),
        (vec!["__manager", "--check-once", "R1", "C1"], 2),
        (vec!["__manager", "--check-local", "R1", "C1", "A1"], 2),
        (vec!["__manager", "--worker-local", "R1", "C1", "worker"], 2),
        (
            vec!["__manager", "--finish-once", "R1", "C1", "A1", "python"],
            2,
        ),
        (vec!["status", "unexpected"], 2),
    ] {
        let out = d.command().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(code));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("unexpected"));
    }
    d.empty();
}

#[test]
fn fail_closed_without_echoing_identifiers_or_falling_back_to_another_installation() {
    let d = Scratch::new();
    let args = ["__manager", "--worker-once", "R1", "C00001", "untrusted"];
    let out = d.command().args(args).output().unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr, b"manager state is missing or not private\n");
    let out = d
        .command()
        .args(args)
        .env(STATE_ENV, OsString::from_vec(vec![255]))
        .env("HOME", &d.0.root)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(out.stderr, b"invalid manager state path\n");
    let mut invalid = args;
    invalid[2] = "../untrusted";
    let out = d.command().args(invalid).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(out.stderr, b"invalid worker request\n");
    let mut check = args;
    check[1] = "--check-once";
    let out = d.command().args(check).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(out.stderr, b"invalid check request\n");
    check[4] = "A1";
    let out = d.command().args(check).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(out.stderr, b"manager state is missing or not private\n");
    d.empty();
}

#[test]
fn managed_seats_require_private_numbered_directories_in_numeric_order() {
    let d = Scratch::new();
    let seats = d.0.root.join("codex-homes");
    let mut dirs = fs::DirBuilder::new();
    dirs.mode(0o700);
    dirs.create(&seats).unwrap();
    assert!(codex_homes(&d.0).unwrap().is_empty());
    for name in ["10", "2", "unrelated"] {
        dirs.create(seats.join(name)).unwrap();
    }
    assert!(codex_homes(&d.0).unwrap() == [seats.join("2"), seats.join("10")]);
    for name in ["0", "02"] {
        dirs.create(seats.join(name)).unwrap();
        assert!(codex_homes(&d.0).is_err());
        fs::remove_dir(seats.join(name)).unwrap();
    }
    symlink(seats.join("2"), seats.join("1")).unwrap();
    assert!(codex_homes(&d.0).is_err());
    fs::remove_file(seats.join("1")).unwrap();
    fs::set_permissions(seats.join("2"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(codex_homes(&d.0).is_err());
}
