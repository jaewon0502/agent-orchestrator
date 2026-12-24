//! No process or credentials. Recorded help and init lines are repository fixtures.

use orch_adapter_claude::ClaudeAdapter;
use orch_harness::{
    Credential, EventBody, Init, Launch, LaunchSpec, McpServer, Role, Stdin, WorkerAdapter, version,
};
use regex::Regex;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

fn spec(role: Role) -> LaunchSpec {
    let root = Path::new("/orch-test");
    let mut spec = LaunchSpec::new(
        role,
        root.join("bin/claude"),
        root.join("work"),
        "test-model",
        Credential {
            kind: ClaudeAdapter::CREDENTIAL_KIND.into(),
            value: None,
        },
    );
    spec.stream_input = true;
    spec.home = root.join("attempt");
    spec.login_home = Some(root.join("account"));
    spec.state_dir = root.join("state");
    spec.tmpdir = root.join("tmp");
    spec.git_config_global = root.join("gitconfig");
    spec.effort = Some("high".into());
    spec
}

fn option<'a>(launch: &'a Launch, key: &str) -> &'a str {
    launch.argv.windows(2).find(|v| v[0] == key).unwrap()[1].as_str()
}

fn settings(launch: &Launch) -> Value {
    let file = Path::new(option(launch, "--settings"));
    serde_json::from_str(&launch.files[file]).unwrap()
}

fn problem(launch: &Launch, code: &str) -> bool {
    ClaudeAdapter
        .precheck(launch)
        .iter()
        .any(|p| p.code == code)
}

#[test]
fn subscription_inherits_no_environment_route_or_additional_settings() {
    let mut request = spec(Role::R1);
    for key in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_CODE_USE_VERTEX",
        "GH_TOKEN",
        "GIT_ASKPASS",
        "SSH_AUTH_SOCK",
    ] {
        request.source_env.insert(key.into(), "forbidden".into());
    }
    request.source_env.insert("LANG".into(), "C".into());
    let launch = ClaudeAdapter.build_launch(&request).unwrap();
    assert!(ClaudeAdapter.precheck(&launch).is_empty());
    assert!(
        launch
            .env
            .get("CLAUDE_CONFIG_DIR")
            .is_some_and(|p| Path::new(p) == request.login_home.as_ref().unwrap().join(".claude"))
    );
    assert!(launch.env["HOME"] == request.home.to_str().unwrap());
    assert_eq!(launch.env["LANG"], "C");
    assert!(!launch.env.values().any(|s| s == "forbidden"));
    assert_eq!(launch.env["CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"], "1");
    assert_eq!(launch.env["DISABLE_AUTOUPDATER"], "1");
    assert_eq!(launch.stdin, Stdin::Pipe);
    assert!(launch.argv.iter().any(|s| s == "--no-session-persistence"));
    assert!(launch.argv.iter().any(|s| s == "--safe-mode"));
    assert_eq!(option(&launch, "--setting-sources"), "");
    assert_eq!(option(&launch, "--permission-prompts"), "none");
    assert_eq!(option(&launch, "--input-format"), "stream-json");
    assert_eq!(option(&launch, "--output-format"), "stream-json");
    assert_eq!(option(&launch, "--tools"), "Bash,Read,Edit,Write,Glob,Grep");
    let cfg = settings(&launch);
    assert!(cfg.get("sandbox").is_none());
    assert_eq!(cfg["permissions"]["defaultMode"], "default");
    assert_eq!(
        cfg["permissions"]["blockWritesOutsideWorkingDirectories"],
        true
    );
    assert!(
        cfg["permissions"]["allow"]
            .as_array()
            .unwrap()
            .contains(&json!("Edit(//orch-test/work/**)"))
    );
    assert_eq!(launch.watched_files.len(), 2);
    for key in [
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_USE_BEDROCK",
        "ANTHROPIC_AUTH_TOKEN",
        "GIT_ASKPASS",
    ] {
        let mut changed = launch.clone();
        changed.env.insert(key.to_owned(), String::new());
        assert!(problem(&changed, "env_forbidden_key"));
    }
    for (flag, code) in [
        ("--bare", "flag_bare"),
        ("--resume", "flag_resume"),
        ("--resume=session", "flag_resume"),
        ("--allowedTools", "forbidden_flag"),
        ("--permission-mode", "forbidden_flag"),
        ("--add-dir", "forbidden_flag"),
        ("--tools", "forbidden_flag"),
        ("--settings", "forbidden_flag"),
        ("--dangerously-skip-permissions", "flag_bypass_permissions"),
    ] {
        let mut changed = launch.clone();
        changed.argv.push(flag.into());
        assert!(problem(&changed, code));
    }
    for (flag, code) in [
        ("--strict-mcp-config", "flag_strict_mcp_missing"),
        (
            "--no-session-persistence",
            "flag_no_session_persistence_missing",
        ),
        ("-p", "flag_print_missing"),
        ("--settings", "flag_missing"),
    ] {
        let mut changed = launch.clone();
        changed.argv.retain(|arg| arg != flag);
        assert!(problem(&changed, code));
    }
    for (key, code) in [
        ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "env_instructions_on"),
        ("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "env_scrub_off"),
        ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "env_instructions_on"),
        ("DISABLE_AUTOUPDATER", "autoupdater_enabled"),
        ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "env_forbidden_key"),
        ("CLAUDE_CONFIG_DIR", "config_dir_missing"),
    ] {
        let mut changed = launch.clone();
        changed.env.remove(key);
        assert!(problem(&changed, code));
    }
    let mut changed = launch.clone();
    changed
        .env
        .insert("CLAUDE_CODE_RETRY_WATCHDOG".into(), "1".into());
    assert!(problem(&changed, "env_retry_watchdog"));
    let mut changed = launch;
    changed
        .argv
        .extend(["--permission-mode".into(), "bypassPermissions".into()]);
    assert!(problem(&changed, "flag_bypass_permissions"));
    assert!(problem(&changed, "role_mode_mismatch"));
}

/// On macOS the login is a keychain item, which the CLI finds only by its user and without a
/// named config directory.
#[test]
fn a_keychain_login_is_found_by_its_user_and_not_by_a_config_directory() {
    let mut request = spec(Role::R1);
    request.source_env.insert("USER".into(), "person".into());
    let launch = ClaudeAdapter.build_launch(&request).unwrap();
    assert!(!launch.env.contains_key("USER"));

    let keychains = "/orch-test/account/Library/Keychains";
    request
        .source_env
        .insert("ORCH_LOGIN_KEYCHAINS".into(), keychains.into());
    let launch = ClaudeAdapter.build_launch(&request).unwrap();
    assert!(ClaudeAdapter.precheck(&launch).is_empty());
    assert_eq!(launch.env["USER"], "person");
    assert!(!launch.env.contains_key("CLAUDE_CONFIG_DIR"));
    assert!(!launch.env.contains_key("ORCH_LOGIN_KEYCHAINS"));
    assert!(launch.env["HOME"] == request.home.to_str().unwrap());
    for path in [keychains, "/orch-test/attempt/Library/Keychains"] {
        assert!(read_denied(&launch, &format!("{path}/login.keychain-db")));
    }

    let mut changed = launch.clone();
    let config = "/orch-test/account/.claude".to_owned();
    changed.env.insert("CLAUDE_CONFIG_DIR".into(), config);
    assert!(!ClaudeAdapter.precheck(&changed).is_empty());
    let mut changed = launch;
    changed.link_guard.pop();
    assert!(problem(&changed, "config_dir_missing"));
}

#[test]
fn the_spec_cannot_weaken_a_role_or_put_manager_files_in_the_worktree() {
    fn refused(change: impl FnOnce(&mut LaunchSpec)) {
        let mut request = spec(Role::R0);
        change(&mut request);
        assert!(ClaudeAdapter.build_launch(&request).is_err());
    }
    refused(|s| s.role = Role::Commander);
    refused(|s| s.credential.kind = "api".into());
    refused(|s| s.credential.value = Some(String::new()));
    refused(|s| s.model.clear());
    refused(|s| s.model = "--bare".into());
    refused(|s| s.effort = Some("automatic".into()));
    refused(|s| s.tools = Some(vec!["Bash".into()]));
    refused(|s| s.write_deny.push("tests/**".into()));
    refused(|s| s.login_home = None);
    refused(|s| s.login_home = Some(s.workdir.clone()));
    refused(|s| s.state_dir = s.workdir.join("state"));
    refused(|s| s.prompt = Some("exposed".into()));
    refused(|s| s.json_schema = Some("[]".into()));
    refused(|s| {
        s.mcp_servers.insert("external".into(), Value::Null);
    });
    refused(|s| {
        s.extra_settings.insert("env".into(), Value::Null);
    });
    let launch = ClaudeAdapter.build_launch(&spec(Role::R0)).unwrap();
    assert!(launch.argv.iter().any(|s| s == "--no-session-persistence"));
    assert_eq!(option(&launch, "--tools"), "Read,Glob,Grep");
    assert!(settings(&launch)["permissions"]["allow"].is_null());
    let mut broken = launch.clone();
    broken.argv.retain(|v| v != "--no-session-persistence");
    assert!(problem(&broken, "flag_no_session_persistence_missing"));
    let mut broken = launch.clone();
    broken.argv.retain(|v| v != "--restricted");
    assert!(problem(&broken, "flag_restricted_missing"));
    let mut broken = launch.clone();
    let i = broken.argv.iter().position(|v| v == "--tools").unwrap() + 1;
    broken.argv[i].push_str(",Bash");
    assert!(problem(&broken, "r0_tools_not_read_only"));
    let mut broken = launch.clone();
    broken.files.insert(
        launch.watched_files[1].clone(),
        json!({"mcpServers":{"other":{}}}).to_string(),
    );
    assert!(problem(&broken, "mcp_config_mismatch"));
    let mut broken = launch.clone();
    let mut cfg = settings(&launch);
    cfg["permissions"]["allow"] = json!(["Edit"]);
    broken
        .files
        .insert(launch.watched_files[0].clone(), cfg.to_string());
    assert!(problem(&broken, "role_allow_rule"));
}

#[test]
fn r1_denials_cover_unusual_paths_and_the_resolved_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("café");
    let work = tmp.path().join("link");
    std::fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(&root, &work).unwrap();
    let mut request = spec(Role::R1);
    request.workdir = work;
    request.write_deny = vec![
        "tests/**/**/test_*.py".into(),
        "dir/".into(),
        "a[x] ".into(),
    ];
    let mut launch = ClaudeAdapter.build_launch(&request).unwrap();
    assert!(ClaudeAdapter.precheck(&launch).is_empty());
    let mut cfg = settings(&launch);
    let rules = cfg["permissions"]["deny"].as_array_mut().unwrap();
    for path in [
        "/link/tests/**/test_*.py)",
        "/café/dir/**)",
        "/cafe\u{301}/a?x??)",
    ] {
        assert!(rules.iter().any(|v| v.as_str().unwrap().ends_with(path)));
    }
    rules.pop();
    launch
        .files
        .insert(launch.watched_files[0].clone(), cfg.to_string());
    assert!(problem(&launch, "write_deny_missing"));
    for bad in ["", "~", "a\0b", "/abs", "a//b", "a/../b", "a/./", "a//"] {
        request.write_deny = vec![bad.to_owned()];
        assert!(ClaudeAdapter.build_launch(&request).is_err());
    }
}

// An absolute Read deny pattern as a gitignore-style matcher reads it: `**`
// crosses folders, `*` and `?` stay in one name, `[...]` is one listed character.
// `fold` reads it case-insensitively, as node-ignore does by default.
fn read_pattern(rule: &str, fold: bool) -> Option<Regex> {
    let glob = rule.strip_prefix("Read(/")?.strip_suffix(')')?;
    let mut text = String::from(if fold { "(?i)^" } else { "^" });
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.next_if_eq(&'*').is_some() => text.push_str(".*"),
            '*' => text.push_str("[^/]*"),
            '?' => text.push_str("[^/]"),
            '[' => {
                text.push('[');
                for d in chars.by_ref().take_while(|&d| d != ']') {
                    text.push_str(&regex::escape(&d.to_string()));
                }
                text.push(']');
            }
            _ => text.push_str(&regex::escape(&c.to_string())),
        }
    }
    text.push('$');
    Regex::new(&text).ok()
}

// A rule that names the path or a folder above it hides the path.
fn denied_as(launch: &Launch, path: &str, fold: bool) -> bool {
    let cfg = settings(launch);
    let rules: Vec<Regex> = cfg["permissions"]["deny"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| read_pattern(v.as_str().unwrap(), fold))
        .collect();
    Path::new(path)
        .ancestors()
        .any(|p| rules.iter().any(|r| r.is_match(p.to_str().unwrap())))
}

// Hidden even by a matcher that keeps case, so hidden by either kind.
fn read_denied(launch: &Launch, path: &str) -> bool {
    denied_as(launch, path, false)
}

// Readable even by a matcher that folds case, so readable by either kind.
fn read_open(launch: &Launch, path: &str) -> bool {
    !denied_as(launch, path, true)
}

// The engine's own layout: the worktree is <state>/worktrees/<attempt> and the
// turn's private files are in <state>/turn-*. The spec names no manager root.
fn installed(role: Role, attempt: &str) -> (LaunchSpec, PathBuf) {
    let root = Path::new("/orch-test/account/.local/state/agent-orchestrator");
    let mut request = spec(role);
    request.exe = root.join("cli/claude/2.1.337/claude");
    request.workdir = root.join("worktrees").join(attempt);
    let turn = root.join("turn-1");
    request.home = turn.join("home");
    request.state_dir = turn.join("state");
    request.tmpdir = turn.join("tmp");
    request.git_config_global = turn.join("gitconfig");
    (request, root.to_owned())
}

const MANAGER_DATA: &[&str] = &[
    "orch.db",
    "orch.db-wal",
    "orch.db-shm",
    "repos/R1.git/config",
    "cli/claude/2.1.337/claude",
    "agy-homes/1/.gemini/oauth_creds.json",
    "codex-homes/C1/auth.json",
    "sockets/human/orch.sock",
    "logs/manager.log",
];

#[test]
fn default_install_hides_manager_data_and_other_attempts_but_not_the_own_worktree() {
    for role in [Role::R1, Role::R0] {
        let (request, root) = installed(role, "A12");
        let launch = ClaudeAdapter.build_launch(&request).unwrap();
        assert!(ClaudeAdapter.precheck(&launch).is_empty());
        assert!(!launch.env.keys().any(|k| k.starts_with("ORCH_")));
        let under = |rel: &str| root.join(rel).to_str().unwrap().to_owned();
        let others = [
            "worktrees/A1/notes.txt",
            "worktrees/A2",
            "worktrees/A120/tests/test_x.py",
            "worktrees/A13",
            "worktrees/A12-old",
            "worktrees/B12",
        ];
        for rel in MANAGER_DATA.iter().chain(&others) {
            assert!(read_denied(&launch, &under(rel)), "{role:?} {rel}");
        }
        for rel in [
            "worktrees/A12",
            "worktrees/A12/src/lib.rs",
            "turn-1/tmp/out",
        ] {
            assert!(read_open(&launch, &under(rel)), "{role:?} {rel}");
        }
    }
}

#[test]
fn manager_roots_come_from_the_engine_environment_and_never_reach_the_child() {
    let mut request = spec(Role::R1);
    request.workdir = "/orch-data/state/worktrees/A7".into();
    request
        .source_env
        .insert("ORCH_STATE_DIR".into(), "/orch-data/state/".into());
    request
        .source_env
        .insert("ORCH_CONTROL_DIR".into(), "/orch-data/control".into());
    let launch = ClaudeAdapter.build_launch(&request).unwrap();
    assert!(ClaudeAdapter.precheck(&launch).is_empty());
    assert!(!launch.env.keys().any(|k| k.starts_with("ORCH_")));
    for rel in MANAGER_DATA.iter().chain(&["worktrees/A8/notes.txt"]) {
        assert!(
            read_denied(&launch, &format!("/orch-data/state/{rel}")),
            "{rel}"
        );
    }
    for path in [
        "/orch-data/control/policy.toml",
        "/orch-test/account/.config/agent-orchestrator/policy.toml",
        "/orch-test/account/.local/state/agent-orchestrator/orch.db",
    ] {
        assert!(read_denied(&launch, path), "{path}");
    }
    assert!(read_open(
        &launch,
        "/orch-data/state/worktrees/A7/notes.txt"
    ));
    // Precheck rebuilds the rules from the same roots, not from defaults.
    let mut changed = launch.clone();
    changed.link_guard.clear();
    assert!(!ClaudeAdapter.precheck(&changed).is_empty());
    let mut changed = launch;
    let mut cfg = settings(&changed);
    cfg["permissions"]["deny"]
        .as_array_mut()
        .unwrap()
        .retain(|v| !v.as_str().unwrap().contains("orch.db"));
    changed
        .files
        .insert(changed.watched_files[0].clone(), cfg.to_string());
    assert!(problem(&changed, "settings_invalid"));
    // A judge snapshot outside the state root: the whole root is hidden.
    let mut judge = spec(Role::R0);
    judge.source_env = request.source_env;
    let launch = ClaudeAdapter.build_launch(&judge).unwrap();
    assert!(ClaudeAdapter.precheck(&launch).is_empty());
    for path in [
        "/orch-data/state/worktrees/A7/notes.txt",
        "/orch-data/state",
    ] {
        assert!(read_denied(&launch, path), "{path}");
    }
}

#[test]
fn manager_rules_match_unusual_and_resolved_spellings_of_the_state_root() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("caf\u{e9} [1]").join("state");
    std::fs::create_dir_all(real.join("worktrees/A3")).unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let real = real.canonicalize().unwrap();
    let mut request = spec(Role::R1);
    request.workdir = real.join("worktrees/A3");
    request
        .source_env
        .insert("ORCH_STATE_DIR".into(), link.to_str().unwrap().into());
    let launch = ClaudeAdapter.build_launch(&request).unwrap();
    assert!(ClaudeAdapter.precheck(&launch).is_empty());
    // No escape is documented: a bracket in the path is widened to `?`.
    let deny = settings(&launch)["permissions"]["deny"].to_string();
    assert!(deny.contains("caf\u{e9} ?1?/state/orch.db") && !deny.contains("[1]"));
    for root in [&real, &link] {
        let text = root.to_str().unwrap();
        for form in [text.nfc().collect::<String>(), text.nfd().collect()] {
            for rel in ["orch.db", "repos/R1.git/HEAD", "worktrees/A4/x"] {
                assert!(
                    read_denied(&launch, &format!("{form}/{rel}")),
                    "{form} {rel}"
                );
            }
            assert!(read_open(&launch, &format!("{form}/worktrees/A3/x")));
        }
    }
}

#[test]
fn state_layouts_the_rules_cannot_express_refuse_to_launch() {
    let refused = |workdir: &str, key: &str, value: &str| {
        let mut request = spec(Role::R1);
        request.workdir = workdir.into();
        request
            .source_env
            .insert("ORCH_CONTROL_DIR".into(), "/orch-data/control".into());
        request
            .source_env
            .insert("ORCH_STATE_DIR".into(), "/orch-data/state".into());
        request.source_env.insert(key.into(), value.into());
        ClaudeAdapter.build_launch(&request).is_err()
    };
    let state = "/orch-data/state";
    for workdir in [
        state,
        "/orch-data/state/worktrees",
        "/orch-data/state/repos/R1",
        "/orch-data/state/agy-homes/1/work",
        "/orch-data/state/worktrees/A.1",
        "/orch-data/state/worktrees/caf\u{e9}",
        "/orch-data/control/work",
    ] {
        assert!(refused(workdir, "ORCH_STATE_DIR", state), "{workdir}");
    }
    let work = "/orch-data/state/worktrees/A1";
    for key in ["ORCH_STATE_DIR", "ORCH_CONTROL_DIR"] {
        for value in [
            "",
            "/",
            "relative/dir",
            "/orch-data/../state",
            "/orch-data/a\nb",
        ] {
            assert!(refused(work, key, value), "{key}={value:?}");
        }
    }
    assert!(!refused(work, "ORCH_STATE_DIR", state));
}

fn init(fixture: &str, launch: &Launch) -> Init {
    ClaudeAdapter
        .parse_stdout_line(fixture.lines().next().unwrap())
        .into_iter()
        .find_map(|e| {
            let EventBody::Init(mut info) = e.body else {
                return None;
            };
            info.cwd = launch.cwd.to_str().map(str::to_owned);
            Some(info)
        })
        .unwrap()
}

#[test]
fn recorded_worker_and_judge_inits_are_checked_by_role() {
    let worker = ClaudeAdapter.build_launch(&spec(Role::R1)).unwrap();
    let actual = init(
        include_str!("../../../tests/fixtures/recorded/claude-2.1.337/claude-r1-init-auth.jsonl"),
        &worker,
    );
    assert!(ClaudeAdapter.check_init(&actual, &worker).is_empty());
    let mut judge = spec(Role::R0);
    judge.json_schema = Some(r#"{"type":"object"}"#.into());
    let review = ClaudeAdapter.build_launch(&judge).unwrap();
    let actual = init(
        include_str!(
            "../../../tests/fixtures/recorded/claude-2.1.337/claude-r0-lock-json-schema.jsonl"
        ),
        &review,
    );
    assert!(ClaudeAdapter.check_init(&actual, &review).is_empty());
    let plain = ClaudeAdapter.build_launch(&spec(Role::R0)).unwrap();
    assert!(!ClaudeAdapter.check_init(&actual, &plain).is_empty());
    let mut tampered = actual;
    tampered.cwd = Some("/mismatch".into());
    tampered.permission_mode = Some("acceptEdits".into());
    tampered.auth_source = Some("api".into());
    tampered.tools.push("Bash".into());
    tampered.mcp_servers.push(McpServer {
        name: "extra".into(),
        status: None,
    });
    tampered.cli_version = Some("8.2.1".into());
    let problems = ClaudeAdapter.check_init(&tampered, &review);
    for code in [
        "cwd_mismatch",
        "permission_mode_mismatch",
        "auth_source_mismatch",
        "tools_mismatch",
        "mcp_not_allowed",
        "cli_version_untested",
    ] {
        assert!(problems.iter().any(|p| p.code == code), "{code}");
    }
}

#[test]
fn only_recorded_flags_and_a_single_verbatim_stdin_message() {
    for help in [
        include_str!("../../../tests/fixtures/claude/recorded_help_2.1.336.txt"),
        include_str!("../../../tests/fixtures/claude/recorded_help_2.1.337.txt"),
    ] {
        let seen = version::flags_from_help(help, false);
        for &flag in ClaudeAdapter.capability().required_flags {
            assert!(seen.contains(flag), "missing {flag}");
        }
    }
    let prompt = "/command\n@path \"quoted\"";
    let line = ClaudeAdapter.encode_user_message(prompt);
    assert!(!line.contains('\n'));
    let obj: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(obj["message"]["content"], prompt);
    assert_eq!(obj["client_composed"], true);
    assert_ne!(line, ClaudeAdapter.encode_user_message(prompt));
}
