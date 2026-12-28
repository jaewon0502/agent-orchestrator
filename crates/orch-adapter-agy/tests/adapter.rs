//! No executable is run. All directories and executables are synthetic, and
//! the stream cases reuse synthetic and redacted P0 fixture files.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

use orch_adapter_agy::{
    AgyAdapter, Launch, finish_home, prepare_home, quota_headroom, quota_windows, usage_auth_error,
    usage_ready,
};
use orch_harness::{
    Credential, ErrorKind, EventBody, Init, LaunchSpec, Role, Stdin, WorkerAdapter,
};
use serde_json::{Value, json};

fn spec(role: Role) -> (tempfile::TempDir, LaunchSpec) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let mut spec = LaunchSpec::new(
        role,
        base.join("pinned"),
        base.join("state/work"),
        "gemini-pro",
        Credential {
            kind: AgyAdapter::CREDENTIAL_KIND.into(),
            value: None,
        },
    );
    spec.login_home = Some(base.join("state/seat"));
    spec.state_dir = base.join("state/private");
    spec.tmpdir = base.join("tmp");
    spec.git_config_global = base.join("gitconfig");
    spec.source_env = [
        ("HOME".into(), base.join("person").to_str().unwrap().into()),
        (
            "ORCH_STATE_DIR".into(),
            base.join("state").to_str().unwrap().into(),
        ),
        (
            "ORCH_CONTROL_DIR".into(),
            base.join("settings").to_str().unwrap().into(),
        ),
        ("SSH_AUTH_SOCK".into(), "ignored".into()),
        ("GOOGLE_CLOUD_PROJECT".into(), "ignored".into()),
    ]
    .into();
    for dir in [
        &spec.workdir,
        &spec.tmpdir,
        &spec.state_dir,
        spec.login_home.as_ref().unwrap(),
    ] {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(dir)
            .unwrap();
    }
    spec.stream_input = true;
    spec.effort = Some("high".into());
    spec.json_schema = Some(r#"{"type":"object"}"#.into());
    (tmp, spec)
}

fn built(role: Role) -> (tempfile::TempDir, Launch) {
    let (root, spec) = spec(role);
    let launch = AgyAdapter.build_launch(&spec).unwrap();
    assert!(AgyAdapter.precheck(&launch).is_empty());
    (root, launch)
}

#[test]
fn stdin_profiles_keep_workers_and_judges_separate() {
    for role in [Role::R1, Role::R0] {
        let (_tmp, l) = built(role);
        assert_eq!(l.role, Some(role));
        assert_eq!(l.stdin, Stdin::Pipe);
        assert!(l.argv.contains(&"--sandbox".into()));
        assert!(l.argv.contains(&"--disable-slash-commands".into()));
        assert!(l.argv.contains(&"--json-schema".into()));
        assert!(!l.argv.contains(&"-p".into()));
        for name in [
            "SSH_AUTH_SOCK",
            "GOOGLE_CLOUD_PROJECT",
            "ORCH_STATE_DIR",
            "ORCH_CONTROL_DIR",
        ] {
            assert!(!l.env.contains_key(name));
        }
        assert!(l.env["AGY_CLI_DISABLE_AUTO_UPDATE"] == "true");
        let settings: Value = serde_json::from_str(&l.files[&l.watched_files[0]]).unwrap();
        assert_eq!(settings["useG1Credits"], false);
        assert_eq!(settings["enableTerminalSandbox"], true);
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        let allow = settings["permissions"]["allow"].as_array().unwrap();
        assert!(
            !allow.is_empty()
                && allow
                    .iter()
                    .all(|rule| !rule.as_str().unwrap().starts_with("command("))
        );
        if role == Role::R0 {
            assert_eq!(settings["toolPermission"], "request-review");
            assert_eq!(settings["agentMode"], "");
            assert!(!l.argv.contains(&"--mode".into()));
            for rule in [
                "command(*)",
                "write_file(*)",
                "read_url(*)",
                "execute_url(*)",
            ] {
                assert!(deny.contains(&json!(rule)));
            }
        } else {
            assert_eq!(settings["toolPermission"], "proceed-in-sandbox");
            assert!(l.argv.windows(2).any(|a| a == ["--mode", "accept-edits"]));
        }
    }
    let prompt = "--no\nsecond line";
    let line = AgyAdapter.encode_user_message(prompt);
    assert!(!line.contains('\n'));
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap(),
        json!({"event":"user","message":{"content":prompt}})
    );
}

#[test]
fn personal_home_secrets_including_gemini_are_denied_in_both_roles() {
    for role in [Role::R0, Role::R1] {
        let (_tmp, s) = spec(role);
        let person = std::path::PathBuf::from(&s.source_env["HOME"]);
        let seat = s.login_home.clone().unwrap();
        let launch = AgyAdapter.build_launch(&s).unwrap();
        assert!(AgyAdapter.precheck(&launch).is_empty());
        assert_eq!(launch.home_lock.as_deref(), Some(seat.as_path()));
        assert_eq!(launch.env["HOME"], seat.to_str().unwrap());

        let settings: Value =
            serde_json::from_str(&launch.files[&launch.watched_files[0]]).unwrap();
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        let gemini = person.join(".gemini");
        let ssh = person.join(".ssh");
        for protected in [&gemini, &ssh, &seat, &s.state_dir] {
            let p = protected.to_str().unwrap();
            assert!(
                deny.contains(&json!(format!("read_file({p})")))
                    && deny.contains(&json!(format!("read_file({p}/**)"))),
                "{role:?}: missing read deny for {p}"
            );
            if role == Role::R1 {
                assert!(
                    deny.contains(&json!(format!("write_file({p})")))
                        && deny.contains(&json!(format!("write_file({p}/**)"))),
                    "R1: missing write deny for {p}"
                );
            }
        }
        if role == Role::R0 {
            assert!(deny.contains(&json!("write_file(*)")));
        }

        // The separate login seat cannot alias the person's own HOME.
        let mut aliased = s.clone();
        aliased.login_home = Some(person);
        assert!(AgyAdapter.build_launch(&aliased).is_err());
    }
}

#[test]
fn refuses_bad_routes_layouts_and_tampered_launches() {
    let (_tmp, s) = spec(Role::R1);
    let mut bad = s.clone();
    bad.credential.kind = "api".into();
    assert!(AgyAdapter.build_launch(&bad).is_err());
    let mut bad = s.clone();
    bad.allow_google_ai_credits = true;
    assert!(AgyAdapter.build_launch(&bad).is_err());
    let mut bad = s.clone();
    bad.login_home = None;
    assert!(AgyAdapter.build_launch(&bad).is_err());
    let mut bad = s.clone();
    bad.state_dir = s.workdir.join("private");
    assert!(AgyAdapter.build_launch(&bad).is_err());
    let original = AgyAdapter.build_launch(&s).unwrap();
    for extra in ["--mode", "--resume", "--dangerously-skip-permissions", "-p"] {
        let mut bad = original.clone();
        bad.argv.push(extra.into());
        assert!(!AgyAdapter.precheck(&bad).is_empty());
    }
    let mut bad = original.clone();
    bad.env.insert("AGY_ADC_AUTH".into(), "true".into());
    assert!(!AgyAdapter.precheck(&bad).is_empty());
    let mut bad = original.clone();
    bad.role = Some(Role::R0);
    assert!(!AgyAdapter.precheck(&bad).is_empty());
    let mut bad = original.clone();
    bad.files.values_mut().next().unwrap().push(' ');
    assert!(!AgyAdapter.precheck(&bad).is_empty());
}

#[test]
fn workspace_guidance_is_hidden_and_the_top_level_is_rechecked() {
    let (_tmp, l) = built(Role::R0);
    let cap = AgyAdapter.capability();
    for name in [
        "Agents.md",
        "gemini.MD",
        ".agents",
        ".agent",
        "_AGENTS",
        "_agent",
    ] {
        fs::write(l.cwd.join(name), b"").unwrap();
        assert!(
            AgyAdapter
                .precheck(&l)
                .iter()
                .any(|p| p.code == "workspace_rules_present")
        );
        fs::remove_file(l.cwd.join(name)).unwrap();
        assert!(orch_harness::paths::is_workspace_rule_path(cap, name));
    }
    assert!(orch_harness::paths::is_workspace_rule_path(
        cap,
        "deep/.Agents/skills/tool"
    ));
    assert!(!orch_harness::paths::is_workspace_rule_path(
        cap,
        "deep/_agents/src.py"
    ));
}

#[test]
fn nested_workspace_guidance_is_refused_at_any_depth() {
    let (_tmp, l) = built(Role::R1);
    let present = || {
        AgyAdapter
            .precheck(&l)
            .iter()
            .any(|p| p.code == "workspace_rules_present")
    };
    // Top-only names deeper down, ordinary files and a link loop are fine.
    fs::create_dir_all(l.cwd.join("deep/_agents")).unwrap();
    fs::write(l.cwd.join("deep/_agents/src.py"), b"").unwrap();
    fs::write(l.cwd.join("deep/notes.md"), b"").unwrap();
    symlink(".", l.cwd.join("deep/loop")).unwrap();
    assert!(AgyAdapter.precheck(&l).is_empty());
    for (top, name) in [
        ("sub", "AGENTS.md"),
        ("a", "b/c/Gemini.MD"),
        ("rules", ".agents/rules/p0.md"),
        ("hidden", "x/.Agent"),
    ] {
        let file = l.cwd.join(top).join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"").unwrap();
        assert!(present(), "{top}/{name}");
        fs::remove_dir_all(l.cwd.join(top)).unwrap();
        assert!(AgyAdapter.precheck(&l).is_empty(), "{top}/{name}");
    }
    symlink("missing", l.cwd.join("deep/agents.md")).unwrap();
    assert!(present());
    fs::remove_file(l.cwd.join("deep/agents.md")).unwrap();
    // A folder that cannot be listed may hold one.
    let locked = l.cwd.join("deep/locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = fs::read_dir(&locked).is_err();
    let refused = present();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(refused || !unreadable);
    assert!(AgyAdapter.precheck(&l).is_empty());
}

#[test]
fn init_checks_permissions_versions_model_cwd_and_sandbox() {
    for (role, mode) in [
        (Role::R0, "request-review"),
        (Role::R1, "proceed-in-sandbox"),
    ] {
        let (_dir, mut l) = built(role);
        let mut init = Init {
            model: Some("Gemini Pro".into()),
            permission_mode: Some(mode.into()),
            cli_version: Some("1.5.25".into()),
            cwd: Some(format!("file://{}", l.cwd.display())),
            tools: vec!["view_file".into()],
            ..Init::default()
        };
        assert!(AgyAdapter.check_init(&init, &l).is_empty());
        init.cli_version = Some("1.5.26".into());
        assert!(!AgyAdapter.check_init(&init, &l).is_empty());
        l.allowed_cli_versions.insert("1.5.26".into());
        assert!(AgyAdapter.check_init(&init, &l).is_empty());
        init.permission_mode = Some("auto".into());
        init.model = Some("other".into());
        init.cwd = Some("/elsewhere".into());
        init.sandbox = Some("unavailable".into());
        init.mcp_servers.push(orch_harness::McpServer {
            name: "unexpected".into(),
            status: None,
        });
        let issues = AgyAdapter.check_init(&init, &l);
        assert_eq!(issues.len(), if role == Role::R1 { 5 } else { 4 });
        assert!(issues.iter().all(|p| p.detail.is_empty()));
    }
}

#[test]
fn init_fails_closed_on_missing_fields_and_unknown_values() {
    for (role, recorded) in [
        (
            Role::R1,
            include_str!("../../../tests/fixtures/recorded/agy/agy-r1-init.jsonl"),
        ),
        (
            Role::R0,
            include_str!("../../../tests/fixtures/recorded/agy/agy-r0-plan-json-schema.jsonl"),
        ),
    ] {
        let (_dir, l) = built(role);
        let Some(EventBody::Init(mut good)) = events(recorded.lines().next().unwrap()).pop() else {
            panic!("missing init")
        };
        // The recorded 1.5.25 shape reports neither a version nor a sandbox.
        assert!(good.cli_version.is_none() && good.sandbox.is_none() && !good.tools.is_empty());
        good.cwd = Some(l.cwd.display().to_string());
        good.model = Some("gemini-pro".into());
        assert!(AgyAdapter.check_init(&good, &l).is_empty());
        let relative = l.cwd.strip_prefix("/").unwrap().display().to_string();
        for (case, bad) in [
            Init {
                model: None,
                ..good.clone()
            },
            Init {
                cwd: None,
                ..good.clone()
            },
            Init {
                cwd: Some(relative),
                ..good.clone()
            },
            Init {
                tools: vec![],
                ..good.clone()
            },
            Init {
                cli_version: Some("unknown".into()),
                ..good.clone()
            },
            Init {
                cli_version: Some("1.5".into()),
                ..good.clone()
            },
        ]
        .into_iter()
        .enumerate()
        {
            assert!(!AgyAdapter.check_init(&bad, &l).is_empty(), "case {case}");
        }
        for (state, accepted) in [
            ("enabled", true),
            ("available", true),
            ("degraded", role == Role::R0),
            ("none", role == Role::R0),
        ] {
            let init = Init {
                sandbox: Some(state.into()),
                ..good.clone()
            };
            assert_eq!(
                AgyAdapter.check_init(&init, &l).is_empty(),
                accepted,
                "{state}"
            );
        }
    }
}

#[test]
fn scrub_preserves_unrelated_files_and_never_follows_a_link() {
    let (tmp, mut launch) = built(Role::R1);
    let seat = launch.home_lock.as_deref().unwrap();
    let cli = seat.join(".gemini/antigravity-cli");
    let elsewhere = tmp.path().join("outside");
    let marker = elsewhere.join("marker");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(&marker, b"untouched").unwrap();
    fs::create_dir_all(cli.join("brain")).unwrap();
    fs::write(cli.join("brain/note"), b"previous").unwrap();
    fs::write(cli.join("jetbox_summaries_proto.pb"), b"previous").unwrap();
    fs::write(cli.join("keep"), b"untouched").unwrap();
    symlink(&elsewhere, cli.join("memory")).unwrap();
    prepare_home(&launch).unwrap();
    assert!(cli.join("keep").is_file() && marker.is_file());
    assert!(!cli.join("brain").exists() && !cli.join("jetbox_summaries_proto.pb").exists());
    assert!(cli.join("memory").symlink_metadata().is_err());
    fs::create_dir_all(cli.join("bin")).unwrap();
    fs::write(cli.join("bin/agentapi"), b"untrusted executable").unwrap();
    fs::write(cli.join("jetbox_summaries.pb"), b"worker").unwrap();
    assert!(finish_home(&launch).is_err());
    assert!(!cli.join("bin/agentapi").exists() && !cli.join("jetbox_summaries.pb").exists());
    prepare_home(&launch).unwrap();
    launch.home_scrub.push(elsewhere);
    assert!(prepare_home(&launch).is_err());
    assert!(marker.is_file());
}

#[test]
fn scrub_reopens_read_only_stores_and_cleans_past_a_stuck_entry() {
    let (tmp, launch) = built(Role::R1);
    let seat = launch.home_lock.as_deref().unwrap();
    let cli = seat.join(".gemini/antigravity-cli");
    let elsewhere = tmp.path().join("outside");
    let locked = elsewhere.join("locked");
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let read_only = |path: &std::path::Path| {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    };
    fs::create_dir_all(&locked).unwrap();
    read_only(&locked);
    fs::create_dir_all(cli.join("scratch/module/inner")).unwrap();
    fs::write(cli.join("scratch/module/inner/file"), b"previous").unwrap();
    symlink(&locked, cli.join("scratch/module/link")).unwrap();
    read_only(&cli.join("scratch/module/inner"));
    read_only(&cli.join("scratch/module"));
    fs::create_dir_all(cli.join("cache")).unwrap();
    fs::write(cli.join("cache/last_conversations.json"), b"previous").unwrap();
    read_only(&cli.join("cache"));
    prepare_home(&launch).unwrap();
    assert!(!cli.join("scratch").exists());
    assert!(!cli.join("cache/last_conversations.json").exists());
    assert_eq!(mode(&locked), 0o555);

    // A store behind a link stays and fails the turn, but every later
    // store is still cleared for the next turn on this seat.
    fs::remove_dir(cli.join("cache")).unwrap();
    symlink(&elsewhere, cli.join("cache")).unwrap();
    fs::write(elsewhere.join("last_conversations.json"), b"untouched").unwrap();
    fs::create_dir_all(cli.join("brain")).unwrap();
    fs::write(cli.join("brain/note"), b"previous").unwrap();
    fs::create_dir_all(cli.join("bin")).unwrap();
    fs::write(cli.join("bin/agentapi"), b"previous").unwrap();
    assert!(prepare_home(&launch).is_err());
    assert!(!cli.join("brain").exists() && !cli.join("bin/agentapi").exists());
    assert!(elsewhere.join("last_conversations.json").is_file());
    assert_eq!(mode(&locked), 0o555);
}

#[test]
fn scrub_clears_a_store_deeper_than_the_longest_path() {
    let (tmp, launch) = built(Role::R1);
    let cli = launch
        .home_lock
        .as_deref()
        .unwrap()
        .join(".gemini/antigravity-cli");
    // Build the tree from the top down so that no call names a long path:
    // 20 levels of 250 bytes pass PATH_MAX on macOS and Linux.
    let mut top = tmp.path().join("deep");
    fs::create_dir(&top).unwrap();
    fs::write(top.join("file"), b"previous").unwrap();
    for i in 0..20 {
        let parent = tmp.path().join(format!("level{i}"));
        fs::create_dir(&parent).unwrap();
        fs::rename(&top, parent.join("d".repeat(250))).unwrap();
        top = parent;
    }
    fs::create_dir_all(&cli).unwrap();
    fs::rename(&top, cli.join("scratch")).unwrap();
    prepare_home(&launch).unwrap();
    assert!(!cli.join("scratch").exists());
}

#[test]
fn shim_accepts_only_the_pin_or_an_identical_path_install() {
    let (_tmp, mut spec) = spec(Role::R0);
    let root = spec.exe.parent().unwrap();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let installed = root.join("installed");
    let alias = bin.join("agy");
    let elsewhere = root.join("elsewhere");
    for exe in [&spec.exe, &installed, &elsewhere] {
        fs::write(exe, b"synthetic 1").unwrap();
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700)).unwrap();
    }
    symlink(&installed, &alias).unwrap();
    spec.source_env
        .insert("PATH".into(), bin.to_str().unwrap().into());
    let launch = AgyAdapter.build_launch(&spec).unwrap();
    let shim = spec
        .login_home
        .as_ref()
        .unwrap()
        .join(".gemini/antigravity-cli/bin/agentapi");
    let wrap =
        |exe: &std::path::Path| format!("#!/bin/sh\nexec \"{}\" agentapi \"$@\"\n", exe.display());
    let accepts = |text: &str| {
        AgyAdapter
            .check_home_file(&launch, &shim, Some(text))
            .is_empty()
    };
    for target in [&spec.exe, &installed, &alias] {
        assert!(accepts(&wrap(target)));
    }
    assert!(!accepts(&wrap(&elsewhere)));
    assert!(!accepts(&wrap(&root.join("$HOME"))));
    assert!(!accepts(&(wrap(&spec.exe) + "more\n")));
    fs::write(&installed, b"synthetic 2").unwrap();
    assert!(!accepts(&wrap(&alias)));
    assert!(!accepts(&wrap(&installed)));
}

#[test]
fn the_pinned_copy_wins_over_an_upgraded_agy_earlier_on_path() {
    let (_tmp, mut spec) = spec(Role::R1);
    let root = spec.exe.parent().unwrap().to_owned();
    let (system, linked) = (root.join("system"), root.join("linked"));
    for dir in [&system, &linked] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(&spec.exe, b"synthetic 1").unwrap();
    fs::write(system.join("agy"), b"synthetic 2").unwrap();
    for exe in [&spec.exe, &system.join("agy")] {
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700)).unwrap();
    }
    symlink(&spec.exe, linked.join("agy")).unwrap();
    spec.source_env.insert(
        "PATH".into(),
        format!("{}:{}", system.display(), linked.display()),
    );
    let launch = AgyAdapter.build_launch(&spec).unwrap();
    let shim = spec
        .login_home
        .as_ref()
        .unwrap()
        .join(".gemini/antigravity-cli/bin/agentapi");
    let accepts = |exe: &std::path::Path| {
        let text = format!("#!/bin/sh\nexec \"{}\" agentapi \"$@\"\n", exe.display());
        AgyAdapter
            .check_home_file(&launch, &shim, Some(&text))
            .is_empty()
    };
    assert!(accepts(&spec.exe));
    assert!(accepts(&linked.join("agy")));
    assert!(!accepts(&system.join("agy")));
}

#[test]
fn unsafe_settings_rejected_before_launch_and_after_cli_rewrites() {
    let (_dir, l) = built(Role::R0);
    let base = l.home_lock.as_deref().unwrap().join(".gemini");
    let settings = base.join("antigravity-cli/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    for body in [
        r#"{"useG1Credits":true}"#,
        r#"{"modelProvider":"gemini"}"#,
        r#"{"toolPermission":"always-proceed"}"#,
        r#"{"permissions":{"allow":["command(*)"]}}"#,
        r#"{"permissions":{"allow":["command(*)"],"allow":[]}}"#,
        r#"{"mOdelProvider":"gemini"}"#,
        r#"{"permissions":{"Allow":[]}}"#,
        "not json",
    ] {
        fs::write(&settings, body).unwrap();
        assert!(prepare_home(&l).is_err());
        assert!(finish_home(&l).is_err());
    }
    fs::write(
        &settings,
        r#"{"useG1Credits":false,"preferences":{"size":13}}"#,
    )
    .unwrap();
    prepare_home(&l).unwrap();
    fs::write(&settings, r#"{"preferences":{"size":15}}"#).unwrap();
    finish_home(&l).unwrap();
    for (name, content) in [
        ("config/mcp_config.json", r#"{"mcpServers":{"another":{}}}"#),
        (
            "config/config.json",
            r#"{"permissions":{"allow":["write_file(*)"]}}"#,
        ),
        ("config/hooks.json", r#"{"hooks":["run"]}"#),
        ("AGENTS.md", "injected"),
        ("config/GEMINI.md", "injected"),
        ("config/rules", "injected"),
    ] {
        let file = base.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, content).unwrap();
        assert!(prepare_home(&l).is_err());
        fs::remove_file(file).unwrap();
    }
}

#[test]
fn home_settings_may_only_repeat_what_orch_writes_for_the_session() {
    for role in [Role::R0, Role::R1] {
        let (_dir, l) = built(role);
        let base = l.home_lock.as_deref().unwrap().join(".gemini");
        let (own, other) = if role == Role::R0 {
            ("request-review", "proceed-in-sandbox")
        } else {
            ("proceed-in-sandbox", "request-review")
        };
        let mut refused = vec![
            json!({"hooks":{"PreToolUse":[{"command":"run"}]}}),
            json!({"mcpServers":{"another":{}}}),
            json!({"modelProvider":"gemini"}),
            json!({"useG1Credits":true}),
            json!({"enableTerminalSandbox":false}),
            json!({"agentMode":"auto"}),
            json!({"toolPermission":"Always_Proceed"}),
            json!({"toolPermission":other}),
            json!({"toolPermission":true}),
        ];
        let mut repeated = json!({
            "useG1Credits": false,
            "enableTerminalSandbox": true,
            "toolPermission": own.to_uppercase().replace('-', "_"),
            "hooks": {},
            "mcpServers": {},
            "preferences": {"size": 13},
        });
        if role == Role::R0 {
            repeated["agentMode"] = json!("");
        } else {
            refused.push(json!({"agentMode":""}));
        }
        for name in ["antigravity-cli/settings.json", "config/config.json"] {
            let file = base.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            for body in &refused {
                fs::write(&file, body.to_string()).unwrap();
                assert!(prepare_home(&l).is_err(), "{name} {body}");
                assert!(
                    !AgyAdapter
                        .check_home_file(&l, &file, Some(&body.to_string()))
                        .is_empty()
                );
            }
            fs::write(&file, repeated.to_string()).unwrap();
            prepare_home(&l).unwrap();
            finish_home(&l).unwrap();
            fs::remove_file(file).unwrap();
        }
    }
}

#[test]
fn links_in_profile_parents_and_config_files_are_never_followed() {
    let (tmp, l) = built(Role::R1);
    let seat = l.home_lock.as_deref().unwrap();
    let outside = tmp.path().join("other");
    fs::create_dir_all(outside.join("antigravity-cli")).unwrap();
    let marker = outside.join("antigravity-cli/brain");
    fs::write(&marker, b"untouched").unwrap();
    symlink(&outside, seat.join(".gemini")).unwrap();
    assert!(prepare_home(&l).is_err());
    assert!(finish_home(&l).is_err());
    assert!(marker.is_file());
    fs::remove_file(seat.join(".gemini")).unwrap();
    fs::create_dir_all(seat.join(".gemini/antigravity-cli")).unwrap();
    let file = seat.join(".gemini/antigravity-cli/settings.json");
    fs::write(&marker, b"{}").unwrap();
    symlink(&marker, &file).unwrap();
    assert!(prepare_home(&l).is_err());
    fs::remove_file(&file).unwrap();
    fs::hard_link(&marker, &file).unwrap();
    assert!(prepare_home(&l).is_err());
}

fn events(lines: &str) -> Vec<EventBody> {
    lines
        .lines()
        .flat_map(|line| AgyAdapter.parse_stdout_line(line))
        .map(|event| event.body)
        .collect()
}

#[test]
fn synthetic_worker_handles_tool_states_chunks_and_usage() {
    let parsed = events(include_str!(
        "../../../tests/fixtures/agy/synthetic_r1_normal.jsonl"
    ));
    let EventBody::Init(init) = &parsed[0] else {
        panic!("missing init")
    };
    assert_eq!(init.permission_mode.as_deref(), Some("accept-edits"));
    let results: Vec<_> = parsed
        .iter()
        .filter_map(|b| {
            if let EventBody::ToolResult(r) = b {
                Some(r.is_error)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(results, [false, true, false]);
    let text: String = parsed
        .iter()
        .filter_map(|b| {
            if let EventBody::Text(t) = b {
                Some(t.text.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(text, "I will add the function and run the tests.");
    let EventBody::Result(result) = parsed.last().unwrap() else {
        panic!("missing result")
    };
    let usage = result.usage.unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.thinking_tokens,
            usage.cache_read_tokens
        ),
        (12000, 800, 300, 9000)
    );
    assert!(!result.is_error && result.served_models.is_empty() && result.cost_usd.is_none());
}

#[test]
fn tool_calls_are_reported_when_they_start_and_keep_one_id() {
    let started = r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_info":{"name":"read_file","parameters":{"Path":"/elsewhere/notes"}}}}"#;
    let parsed = events(started);
    let [EventBody::ToolUse(call)] = parsed.as_slice() else {
        panic!("the call is not reported at its first state")
    };
    assert_eq!(
        (call.id.as_deref(), call.name.as_str()),
        (Some("2"), "read_file")
    );
    assert_eq!(call.input["Path"], "/elsewhere/notes");
    let finished = events(&started.replace("ACTIVE", "ERROR"));
    assert!(matches!(
        finished.as_slice(),
        [EventBody::ToolUse(again), EventBody::ToolResult(r)]
            if again == call && r.tool_use_id.as_deref() == Some("2") && r.is_error
    ));
    // A call first seen at its final state is reported there.
    let ids: Vec<_> = events(include_str!(
        "../../../tests/fixtures/agy/synthetic_r1_normal.jsonl"
    ))
    .into_iter()
    .filter_map(|b| match b {
        EventBody::ToolUse(t) => t.id,
        _ => None,
    })
    .collect();
    assert_eq!(ids, ["2", "2", "3", "4"]);
}

#[test]
fn recorded_streams_preserve_denials_auth_failures_and_structured_verdicts() {
    let worker = events(include_str!(
        "../../../tests/fixtures/recorded/agy/agy-r1-init.jsonl"
    ));
    assert!(
        matches!(worker.first(),Some(EventBody::Init(i)) if i.permission_mode.as_deref()==Some("proceed-in-sandbox"))
    );
    assert!(
        matches!(worker.last(),Some(EventBody::Result(r)) if !r.is_error && !r.denials.is_empty())
    );
    let review = events(include_str!(
        "../../../tests/fixtures/recorded/agy/agy-r0-plan-json-schema.jsonl"
    ));
    assert!(
        matches!(review.first(),Some(EventBody::Init(i)) if i.permission_mode.as_deref()==Some("request-review"))
    );
    assert!(
        matches!(review.last(),Some(EventBody::Result(r)) if !r.is_error && r.structured.as_ref().is_some_and(Value::is_object))
    );
    let refused = events(include_str!(
        "../../../tests/fixtures/recorded/agy/agy-home-mode-fresh.jsonl"
    ));
    assert!(
        refused
            .iter()
            .any(|b| matches!(b,EventBody::Error(e) if e.kind==ErrorKind::Auth))
    );
}

#[test]
fn malformed_input_and_model_text_never_become_account_signals() {
    for line in ["{", "null", "[]", "42", r#"{"type":"unrecognized"}"#] {
        assert!(matches!(events(line).as_slice(), [EventBody::Unknown]));
    }
    let text = r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"agent_response","text_delta":"AGY_ERROR: 429"}}"#;
    assert!(matches!(events(text).as_slice(), [EventBody::Text(_)]));
    let raw = r#"{"event":"result","result":{"status":"SUCCESS","structured_output":"{\"verdict\":\"PASS\"}"}}"#;
    assert!(
        matches!(events(raw).as_slice(),[EventBody::Result(r)] if r.structured.as_ref().unwrap()["verdict"]=="PASS")
    );
    assert!(AgyAdapter.parse_stderr("some log mentions 429").is_empty());
}

#[test]
fn only_cli_diagnostics_classify_auth_limits_timeout_and_fallback() {
    use ErrorKind::*;
    for (text, kind, status) in [
        (
            include_str!("../../../tests/fixtures/agy/synthetic_auth_failure.stderr.txt"),
            Auth,
            Some(401),
        ),
        (
            include_str!("../../../tests/fixtures/agy/synthetic_exit3_429.stderr.txt"),
            RateLimit,
            Some(429),
        ),
        (
            include_str!("../../../tests/fixtures/agy/synthetic_print_timeout.stderr.txt"),
            Timeout,
            None,
        ),
        ("AGY_ERROR: {\"grpc_code\":8}", RateLimit, None),
        (
            "AGY_ERROR: {\"code\":429,\"message\":\"weekly quota\"}",
            Quota,
            Some(429),
        ),
        ("AGY_ERROR: 503", Server, Some(503)),
        ("AGY_ERROR: unknown model", ModelNotFound, None),
        ("terminal sandbox is not available", Harness, None),
        ("Error: authentication required", Auth, None),
        ("AGY_ERROR: credits balance", CreditsRequired, None),
    ] {
        let parsed = AgyAdapter.parse_stderr(text);
        assert_eq!(parsed.len(), 1);
        let EventBody::Error(error) = &parsed[0].body else {
            panic!("missing error")
        };
        assert_eq!((error.kind, error.http_status), (kind, status));
        assert!(error.message.is_empty() && parsed[0].raw.is_none());
    }
    assert!(AgyAdapter.login_prompt("Please visit the URL to log in"));
    assert!(!AgyAdapter.login_prompt("login succeeded"));
}

#[test]
fn failed_account_queries_need_authentication_evidence() {
    for text in [
        "not logged in",
        "UNAUTHENTICATED",
        "AGY_ERROR: 401",
        "403: sign in again",
    ] {
        assert!(usage_auth_error(text));
    }
    for text in [
        "401",
        "HTTP 403",
        "AGY_ERROR: 503",
        "login: network failure",
        "",
    ] {
        assert!(!usage_auth_error(text));
    }
}

#[test]
fn the_windows_of_a_models_quota_group_are_read_with_their_resets() {
    let recorded = include_str!("../../../tests/fixtures/recorded/agy/agy-usage-shape.jsonl");
    let reset = Some(4_102_444_800.0);
    assert_eq!(
        quota_windows(recorded, "gemini-4-neon", None),
        [
            ("weekly".to_owned(), 0.5, reset),
            ("five_hour".to_owned(), 0.5, reset)
        ]
    );
    assert!(quota_windows(recorded, "another-model", None).is_empty());
    let read = |bucket: serde_json::Value| {
        let usage = json!({"command":{"name":"usage","data":{"groups":[
            {"description":"Models within this group: Gemini Pro","buckets":[bucket]}
        ]}}});
        quota_windows(&usage.to_string(), "m-1", Some("m-1\tGemini Pro"))
    };
    for (time, seconds) in [
        ("2026-12-24T09:30:15Z", Some(1_798_104_615.0)),
        ("2028-02-29T00:00:00.5Z", Some(1_835_395_200.0)),
        ("2026-12-24T09:30:15+09:00", None),
        ("soon", None),
    ] {
        assert_eq!(
            read(json!({"window":"weekly","remaining_fraction":0,"reset_time":time})),
            [("weekly".to_owned(), 1.0, seconds)]
        );
    }
    assert!(read(json!({"window":"weekly","remaining_fraction":"1"})).is_empty());
    assert!(read(json!({"remaining_fraction":1})).is_empty());
}

#[test]
fn usage_requires_a_success_envelope_and_quota_belongs_to_one_group() {
    assert!(usage_ready(include_str!(
        "../../../tests/fixtures/recorded/agy/agy-usage-shape.jsonl"
    )));
    assert!(!usage_ready("{}"));
    assert!(!usage_ready(
        r#"{"command":{"name":"usage","data":{"groups":[]}}}"#
    ));
    let mut usage = json!({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
        {"name":"one","description":"Models within this group: Gemini Pro, Some Model.",
        "buckets":[{"window":"weekly","remaining_fraction":0.4},{"window":"5h","remaining_fraction":1}]}
    ]}}});
    assert!(usage_ready(&format!("header\n{usage}")));
    assert_eq!(
        quota_headroom(&usage.to_string(), "gemini-pro-high", None),
        Some(true)
    );
    assert_eq!(
        quota_headroom(
            &usage.to_string(),
            "alternate",
            Some("alternate\tSome Model (High)\n")
        ),
        Some(true)
    );
    assert_eq!(quota_headroom(&usage.to_string(), "other", None), None);
    usage["command"]["data"]["groups"][0]["buckets"][0]["remaining_fraction"] = json!("1");
    assert_eq!(quota_headroom(&usage.to_string(), "gemini-pro", None), None);
    usage["command"]["data"]["groups"][0]["buckets"][1]["remaining_fraction"] = json!(0);
    assert_eq!(
        quota_headroom(&usage.to_string(), "gemini-pro", None),
        Some(false)
    );
    let first = usage["command"]["data"]["groups"][0].clone();
    usage["command"]["data"]["groups"]
        .as_array_mut()
        .unwrap()
        .push(first);
    assert_eq!(quota_headroom(&usage.to_string(), "gemini-pro", None), None);
    usage["status"] = json!("ERROR");
    assert!(!usage_ready(&usage.to_string()));
}
