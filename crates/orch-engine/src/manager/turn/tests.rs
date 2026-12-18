use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::{Command, Output};

use serde_json::json;
use sha2::{Digest, Sha256};

use super::{Drift, GITCONFIG, StatePaths, google_seats};

#[test]
fn seat_count_requires_a_private_database_and_an_intact_applied_policy() {
    let dir = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let paths = StatePaths::new(dir.path());
    assert_eq!(google_seats(&paths), Err(Drift));
    assert!(!paths.db().exists());

    let mut db = orch_store::open(paths.db()).unwrap();
    orch_store::migrate(&mut db).unwrap();
    assert_eq!(google_seats(&paths), Err(Drift));
    for (policy, expected) in [
        ("", Ok(1)),
        ("[agy]", Ok(1)),
        ("[agy]\nlogin_homes=8", Ok(8)),
        ("[agy]\nlogin_homes=9", Err(Drift)),
        ("[agy]\nlogin_homes=0", Err(Drift)),
        ("[agy]\nlogin_homes=true", Err(Drift)),
        ("[agy]\nlogin_homes='2'", Err(Drift)),
        ("agy=1", Err(Drift)),
        ("[agy", Err(Drift)),
        ("[agy]\nlogin_homes=3", Ok(3)),
    ] {
        let hash: String = Sha256::digest(json!([["policy.toml", policy]]).to_string().as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        db.execute(
            "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES (?, ?, 1)",
            [hash, json!({"policy.toml":policy}).to_string()],
        )
        .unwrap();
        assert_eq!(google_seats(&paths), expected);
    }
    fs::set_permissions(paths.db(), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(google_seats(&paths), Err(Drift));
    fs::set_permissions(paths.db(), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(google_seats(&paths), Ok(3));
    db.execute("UPDATE policy_snapshots SET files='{}'", [])
        .unwrap();
    assert_eq!(google_seats(&paths), Err(Drift));
    drop(db);
    let other = dir.path().join("replacement");
    fs::rename(paths.db(), &other).unwrap();
    symlink(other, paths.db()).unwrap();
    assert_eq!(google_seats(&paths), Err(Drift));
}

#[test]
fn git_run_during_a_turn_skips_repository_hooks_and_fsmonitor() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitconfig");
    fs::write(&config, GITCONFIG).unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| -> Output {
        Command::new("git")
            .current_dir(&repo)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir.path())
            .env("GIT_CONFIG_GLOBAL", &config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap()
    };
    assert!(git(&["init", "-q"]).status.success());
    let marker = dir.path().join("hook-ran");
    let hook = repo.join(".git/hooks/pre-commit");
    fs::write(&hook, format!("#!/bin/sh\n: > '{}'\n", marker.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let commit = git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);
    assert!(commit.status.success());
    assert!(!marker.exists());
    assert_eq!(git(&["config", "core.fsmonitor"]).stdout, b"false\n");
    assert_eq!(git(&["config", "credential.helper"]).stdout, b"\n");
}
