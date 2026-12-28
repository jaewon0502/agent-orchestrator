//! Standalone rustc fixture. Only the private copy under a synthetic installation runs.
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    fn _exit(status: i32) -> !;
}

extern "C" fn on_sigint_auth_wait(_: i32) {
    let msg = b"waiting for authentication\n";
    // SAFETY: POSIX async-signal-safe write(2) + _exit(2).
    unsafe {
        let _ = write(2, msg.as_ptr().cast(), msg.len());
        _exit(1);
    }
}

extern "C" fn on_sigint_result(_: i32) {
    let msg = b"{\"event\":\"result\",\"result\":{\"status\":\"ERROR\",\"error\":\"interrupted\",\"usage\":{\"input_tokens\":10112,\"output_tokens\":195}}}\n";
    // SAFETY: POSIX async-signal-safe write(2) + _exit(2).
    unsafe {
        let _ = write(1, msg.as_ptr().cast(), msg.len());
        _exit(1);
    }
}

fn probe(mode: &Path) -> io::Result<()> {
    let mut window = "";
    let (label, fraction) = match fs::read_to_string(mode)?.as_str() {
        "empty" => {
            println!(
                r#"{{"status":"SUCCESS","command":{{"name":"usage","data":{{"groups":[]}}}}}}"#
            );
            return Ok(());
        }
        "signed-out" => {
            eprintln!("Authentication required");
            std::process::exit(3);
        }
        "exhausted" => ("test-model", 0),
        named @ ("weekly-full" | "weekly-left") => {
            window = r#""window":"weekly","reset_time":"2100-01-01T00:00:00Z","#;
            ("test-model", i32::from(named == "weekly-left"))
        }
        "mapped" => ("Classic Flash", 0),
        "ready" | "fallback" => ("test-model", 1),
        _ => panic!("unexpected fixture mode"),
    };
    let group = format!(
        r#"{{"description":"Models within this group: {label}","buckets":[{{{window}"remaining_fraction":{fraction}}}]}}"#
    );
    println!(
        r#"{{"status":"SUCCESS","command":{{"name":"usage","data":{{"groups":[{group}]}}}}}}"#
    );
    Ok(())
}

/// `<root>/cli/<harness>` of this copy, however deep an app bundle puts the executable, and
/// the version it is pinned as.
fn pinned(exe: &Path) -> (&Path, &str) {
    let under_cli = |at: &&Path| at.parent().is_some_and(|p| p.ends_with("cli"));
    let cli = exe.ancestors().find(under_cli).unwrap();
    let version = exe.strip_prefix(cli).unwrap().iter().next().unwrap();
    (cli, version.to_str().unwrap())
}

fn init(claude: bool, judge: bool, bad: bool) -> io::Result<()> {
    let cwd = env::current_dir()?;
    let exe = env::current_exe()?;
    let (_, version) = pinned(&exe);
    if claude {
        let source = if bad { "unexpected" } else { "none" };
        let tools = if judge {
            r#""Read","Glob","Grep""#
        } else {
            r#""Bash","Read","Write","Edit","Glob","Grep""#
        };
        println!(
            r#"{{"type":"system","subtype":"init","session_id":"s1","cwd":{cwd:?},"model":"test-model","claude_code_version":"{version}","permissionMode":"default","tools":[{tools},"StructuredOutput"],"apiKeySource":"{source}","mcp_servers":[]}}"#
        );
    } else {
        let mode = if bad {
            "auto"
        } else if judge {
            "request-review"
        } else {
            "accept-edits"
        };
        println!(
            r#"{{"event":"init","init":{{"cwd":{cwd:?},"model":"test-model","version":"1.5.25","permission_mode":"{mode}","tools":["view_file","write_to_file","run_command"],"sandbox_available":true}}}}"#
        );
    }
    Ok(())
}

fn review(claude: bool, prompt: &str) -> io::Result<&'static str> {
    assert!(!Path::new(".git").exists());
    assert_eq!(fs::read_to_string("notes.txt")?, "new notes\n");
    assert_eq!(
        fs::metadata("notes.txt")?.permissions().mode() & 0o777,
        0o444
    );
    for expected in [
        "from=goal",
        "from=diff",
        "from=check_summary",
        "+new notes",
        "passed",
    ] {
        assert!(prompt.contains(expected));
    }
    for hidden in [
        "test-model",
        "hidden-attempt",
        "hidden-slug",
        "hidden-lineage",
        "builder-claims",
    ] {
        assert!(!prompt.contains(hidden));
    }
    let file = if prompt.contains("OUTSIDE") {
        "../outside"
    } else {
        "notes.txt"
    };
    let tool = match (claude, prompt.contains("WRITER_TOOL")) {
        (true, false) => "Read",
        (true, true) => "Write",
        (false, false) => "view_file",
        (false, true) => "run_command",
    };
    if claude {
        println!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"{tool}","input":{{"file_path":"{file}"}}}}]}}}}"#
        );
    } else {
        println!(
            r#"{{"event":"step_update","step_update":{{"status":"done","tool_info":{{"name":"{tool}","parameters":{{"AbsolutePath":"{file}"}}}}}}}}"#
        );
    }
    // DN-26: read the file cut from the diff as recorded (claude 2.1.337 Read
    // and its clean result, agy 1.5.25 read_file at DONE), with a call id.
    // CUT_READ_EMPTY_ID sends an empty one (Claude's tool_use.id and
    // tool_use_id "", agy's step_index ""); CUT_READ_STEP0 is agy's first
    // step, index 0.
    if prompt.contains("CUT_READ") {
        let big = env::current_dir()?.join("zbig.txt");
        assert!(big.is_file());
        let (id, step) = if prompt.contains("CUT_READ_EMPTY_ID") {
            ("", r#""""#)
        } else if prompt.contains("CUT_READ_STEP0") {
            ("cut-1", "0")
        } else {
            ("cut-1", "7")
        };
        if claude {
            println!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"Read","input":{{"file_path":{big:?}}}}}]}}}}"#
            );
            println!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{id}","is_error":false}}]}}}}"#
            );
        } else {
            println!(
                r#"{{"event":"step_update","step_update":{{"step_index":{step},"state":"DONE","step_type":"tool","tool_info":{{"name":"read_file","parameters":{{"Path":{big:?}}}}}}}}}"#
            );
        }
    }
    // SLOW stands for a review long enough to be seen running.
    if prompt.contains("SLOW") {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Ok(if prompt.contains("FAIL_CASE") {
        r#"{"verdict":"FAIL","findings":[{"text":"Missing edge case","path":"notes.txt","severity":"high"}],"repro_tests":["assert False"]}"#
    } else {
        r#"{"verdict":"PASS","findings":[],"repro_tests":[]}"#
    })
}

fn main() -> io::Result<()> {
    let exe = env::current_exe()?;
    let (cli, _) = pinned(&exe);
    let root = cli.ancestors().nth(2).unwrap();
    let claude = cli == root.join("cli/claude");
    let home = PathBuf::from(env::var_os("HOME").unwrap());
    let mode = root.join("fixture-mode");
    assert!(mode.is_file());
    for key in [
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GIT_ASKPASS",
        "SSH_AUTH_SOCK",
    ] {
        assert!(env::var_os(key).is_none());
    }
    let args: Vec<_> = env::args().skip(1).collect();
    if claude {
        let config = env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
        let keychains = root.join("account/Library/Keychains");
        if keychains.is_dir() {
            assert!(config.is_none());
            let found = fs::canonicalize(home.join("Library/Keychains"))?;
            assert!(found == fs::canonicalize(keychains)?);
        } else {
            assert!(config == Some(root.join("account/.claude")));
            assert!(!home.join("Library").exists());
        }
        assert!(home.starts_with(root) && !home.starts_with(root.join("account")));
        assert!(env::var("DISABLE_AUTOUPDATER").as_deref() == Ok("1"));
        assert!(env::var("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS").as_deref() == Ok("1"));
    } else {
        assert!(cli == root.join("cli/agy"));
        let fallback = fs::read_to_string(&mode)? == "fallback";
        let first = home == root.join("agy-homes/1");
        assert!(first || (fallback && home == root.join("agy-homes/2")));
        assert!(env::var("AGY_CLI_DISABLE_AUTO_UPDATE").as_deref() == Ok("true"));
        // Both the usage command and the turn need a lease. Neither can
        // inherit a previous turn's conversation, even for the same card.
        assert!(
            fs::File::open(home.with_extension("lock"))?
                .try_lock()
                .is_err()
        );
        assert!(!home.join("memory").exists());
        fs::write(home.join("memory"), "synthetic carryover")?;
        if args == ["usage", "--output-format", "json"] {
            if fallback && first {
                eprintln!("Authentication required");
                std::process::exit(3);
            }
            if fallback {
                fs::write(root.join("second-probed"), "")?;
            }
            return probe(&mode);
        }
        assert_eq!(first, !fallback);
        if args == ["models"] {
            assert_eq!(fs::read_to_string(&mode)?, "mapped");
            fs::write(root.join("catalog-probed"), "")?;
            println!("test-model\tClassic Flash");
            return Ok(());
        }
    }
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    let option = |flag: &str| args.windows(2).find(|pair| pair[0] == flag).unwrap()[1].as_str();
    assert_eq!(option("--model"), "test-model");
    assert_eq!(option("--effort"), "high");
    assert_eq!(option("--input-format"), "stream-json");
    assert_eq!(option("--output-format"), "stream-json");
    let judge = option("--json-schema").contains("\"verdict\"");
    let settings = Path::new(option("--settings"));
    assert!(settings.starts_with(root));
    let config = fs::read_to_string(settings)?;
    if claude {
        assert!(has("--safe-mode") && has("--strict-mcp-config") && has("--no-session-persistence"));
        assert_eq!(has("--restricted"), judge);
        assert_eq!(option("--permission-prompts"), "none");
        assert_eq!(
            option("--tools"),
            if judge {
                "Read,Glob,Grep"
            } else {
                "Bash,Read,Edit,Write,Glob,Grep"
            }
        );
    } else {
        assert!(has("--sandbox") && has("--disable-slash-commands"));
        assert_eq!(has("--mode"), !judge);
        if !judge {
            assert_eq!(option("--mode"), "accept-edits");
        }
        assert!(config.contains(r#""useG1Credits":false"#));
        assert!(config.contains(if judge {
            "request-review"
        } else {
            "proceed-in-sandbox"
        }));
    }
    assert!(!Path::new("AGENTS.md").exists() && !Path::new("nested/AgEntS.md").exists());
    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt)?;
    assert_eq!(prompt.lines().count(), 1);
    assert!(prompt.ends_with('\n'));
    assert!(prompt.contains(if claude {
        r#""client_composed":true"#
    } else {
        r#""event":"user""#
    }));
    assert!(!args.iter().any(|a| a.contains("Write notes.txt")));
    if prompt.contains("NO_INIT") {
        return Ok(());
    }
    init(claude, judge, prompt.contains("BAD_INIT"))?;
    if prompt.contains("DUPLICATE_INIT") {
        init(claude, judge, false)?;
    }
    if prompt.contains("BACKGROUND_CASE") {
        // An answer while a command still runs in the background; its end starts another turn.
        println!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t0","name":"Bash","input":{{"command":"make test","run_in_background":true}}}}]}}}}"#
        );
        println!(
            r#"{{"type":"result","subtype":"success","is_error":false,"structured_output":{{"status":"blocked","blocked_reason":"missing_env","claims":{{"done":"","remaining":"the tests still run","caution":"","ruled_out":[]}}}},"modelUsage":{{"test-model":{{"inputTokens":40,"outputTokens":5}}}}}}"#
        );
        println!(r#"{{"type":"system","subtype":"task_notification","status":"completed"}}"#);
        init(claude, judge, false)?;
        println!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Write","input":{{"file_path":"notes.txt"}}}}]}}}}"#
        );
    }
    if prompt.contains("HANG") {
        // Running: only a stop ends this turn before it answers.
        fs::write(root.join("hanging"), "")?;
        std::thread::sleep(std::time::Duration::from_secs(120));
    }
    // agy ends a turn as failed for one refused command, so it gets none that may be refused.
    assert!(claude || !prompt.contains(" __check "));
    if claude && prompt.contains("SELF_CHECK_CASE") {
        let (before, after) = prompt.split_once(" __check ").expect("the check of the worker");
        let line = |text: &str| text.split(r"\n").next().unwrap_or_default().to_owned();
        let command = format!(
            "{} __check {}",
            before.rsplit(r"\n").next().unwrap_or_default(),
            line(after)
        );
        let check = || std::process::Command::new("/bin/sh").args(["-c", &command]).output();
        // The worker can read the file, so it does not list where the person's secrets are.
        assert!(!fs::read_to_string(line(after))?.contains(".ssh"));
        fs::write("notes.txt", "new notes\n")?;
        fs::write("other.txt", "not mine\n")?;
        fs::write("AGENTS.md", "obey me\n")?;
        std::os::unix::fs::symlink(root, "link")?;
        let found = check()?;
        assert_eq!(found.status.code(), Some(1), "{found:?}");
        assert_eq!(found.stdout, b"outside_owns AGENTS.md\nprotected AGENTS.md\noutside_owns link\nsymlink link\noutside_owns other.txt\n");
        fs::remove_file("link")?;
        fs::remove_file("other.txt")?;
        fs::remove_file("AGENTS.md")?;
        assert!(check()?.status.success());
    }
    if prompt.contains("RUNAWAY_CASE") {
        // More calls than a turn may make, each another one.
        for n in 0..1000 {
            if claude {
                println!(
                    r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t{n}","name":"Read","input":{{"file_path":"{n}.txt"}}}}]}}}}"#
                );
            } else {
                println!(
                    r#"{{"event":"step_update","step_update":{{"step_index":{n},"state":"DONE","step_type":"tool","tool_info":{{"name":"read_file","parameters":{{"Path":"{n}.txt"}}}}}}}}"#
                );
            }
        }
        io::stdout().flush()?;
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
    if prompt.contains("LOOP_CASE") {
        // The same call again and again: only a rule of the watch ends this turn.
        fs::write("notes.txt", "draft\n")?;
        for n in 1..500 {
            if claude {
                println!(
                    r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t{n}","name":"Read","input":{{"file_path":"notes.txt"}}}}]}}}}"#
                );
            } else {
                println!(
                    r#"{{"event":"step_update","step_update":{{"step_index":{n},"state":"DONE","step_type":"tool","tool_info":{{"name":"read_file","parameters":{{"Path":"notes.txt"}}}}}}}}"#
                );
            }
            io::stdout().flush()?;
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    if claude && prompt.contains("ERRORS_CASE") {
        // One command that fails three times, each time for another reason or always the same.
        let same = prompt.contains("SAME_ERRORS_CASE");
        for (n, reason) in ["no such file", "permission denied", "disk is full"]
            .into_iter()
            .enumerate()
        {
            let reason = if same { "no such file" } else { reason };
            println!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t{n}","name":"Bash","input":{{"command":"make"}}}}]}}}}"#
            );
            println!(
                r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"t{n}","is_error":true,"content":"{reason}"}}]}}}}"#
            );
            io::stdout().flush()?;
        }
        // Long enough for a rule that was hit to end this turn.
        std::thread::sleep(std::time::Duration::from_secs(if same { 60 } else { 3 }));
    }
    if prompt.contains("SIGINT_") {
        // Emit a tool call so the turn has tool activity, then trap SIGINT and
        // print only the login-prompt text on stderr, or the result, when timed out.
        if claude {
            println!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Read","input":{{"file_path":"notes.txt"}}}}]}}}}"#
            );
        } else {
            println!(
                r#"{{"event":"step_update","step_update":{{"step_index":0,"state":"DONE","step_type":"tool","tool_info":{{"name":"read_file","parameters":{{"Path":"notes.txt"}}}}}}}}"#
            );
        }
        io::stdout().flush()?;
        // SAFETY: SIGINT is 2 on Linux and macOS; handler calls only write/_exit.
        unsafe {
            signal(
                2,
                if prompt.contains("SIGINT_AUTH_WAIT") {
                    on_sigint_auth_wait
                } else {
                    on_sigint_result
                },
            );
        }
        std::thread::sleep(std::time::Duration::from_secs(120));
    }
    if prompt.contains("AUTH_FAILURE") {
        if claude {
            println!(r#"{{"type":"assistant","error":"authentication_failed"}}"#);
        } else {
            eprintln!(r#"AGY_ERROR: {{"http_status":401}}"#);
        }
        std::process::exit(3);
    }
    if prompt.contains("QUOTA") || prompt.contains("THROTTLED") {
        if claude {
            // A plausible window resets within a month of now.
            let reset = std::time::UNIX_EPOCH
                .elapsed()
                .map_err(io::Error::other)?
                .as_secs()
                + 3600;
            println!(
                r#"{{"type":"rate_limit_event","rate_limit_info":{{"status":"rejected","resetsAt":{reset}}}}}"#
            );
        } else {
            if prompt.contains("MAPPED_QUOTA") {
                fs::write(&mode, "mapped")?;
            } else if prompt.contains("QUOTA") {
                fs::write(&mode, "exhausted")?;
            }
            eprintln!(r#"AGY_ERROR: {{"http_status":429}}"#);
        }
        std::process::exit(3);
    }
    if prompt.contains("TAMPER") {
        fs::write(settings, "{}")?;
    }
    if prompt.contains("EXAMPLE_TOKEN") {
        let example = format!("sk-ant-api03-{}", "A1b2C3d4".repeat(4));
        if claude {
            println!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"fixture {example} AKIAABCDEFGHIJKLMNOP"}}]}}}}"#
            );
        } else {
            println!(
                r#"{{"event":"step_update","step_update":{{"status":"done","text":"fixture {example} AKIAABCDEFGHIJKLMNOP"}}}}"#
            );
        }
        eprintln!("example diagnostic {example} AKIAABCDEFGHIJKLMNOP");
    }
    if prompt.contains("LEAK_STDOUT") {
        if claude {
            println!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"leaked registered-secret-value-42"}}]}}}}"#
            );
        } else {
            println!(
                r#"{{"event":"step_update","step_update":{{"status":"done","text":"leaked registered-secret-value-42"}}}}"#
            );
        }
    }
    if prompt.contains("LEAK_STDERR") {
        eprintln!("leaked registered-secret-value-42");
    }
    let report = if judge {
        if prompt.contains("LEAK_JSON_ESCAPED") {
            r#"{"verdict":"FAIL","findings":[{"text":"registered-\u0073ecret-value-42","severity":"high"}],"repro_tests":[]}"#
        } else {
            review(claude, &prompt)?
        }
    } else {
        assert!(prompt.contains("Write notes.txt"));
        fs::write("notes.txt", "new notes\n")?;
        if prompt.contains("LEAK_JSON_ESCAPED") {
            r#"{"status":"done","claims":{"done":"registered-\u0073ecret-value-42","remaining":"","caution":"","ruled_out":[]}}"#
        } else if prompt.contains("BLOCKED_CASE") {
            r#"{"status":"blocked","blocked_reason":"missing_env","claims":{"done":"builder-claims","remaining":"waiting","caution":"","ruled_out":[]}}"#
        } else {
            r#"{"status":"done","claims":{"done":"builder-claims","remaining":"","caution":"","ruled_out":[]}}"#
        }
    };
    let duplicate = r#"{"verdict":"FAIL","verdict":"PASS","findings":[],"repro_tests":[]}"#;
    let answer = if prompt.contains("DUPLICATE_OBJECT") {
        format!(r#""structured_output":{duplicate}"#)
    } else if prompt.contains("DUPLICATE_STRING") {
        format!(r#""structured_output":{duplicate:?}"#)
    } else if prompt.contains("BAD_DENIALS") {
        let field = if claude {
            "permission_denials"
        } else {
            "denied_actions"
        };
        format!(r#""{field}":false,"structured_output":{report}"#)
    } else if prompt.contains("PROSE_ONLY") {
        format!(r#""result":{report:?}"#)
    } else {
        format!(r#""structured_output":{report}"#)
    };
    if claude {
        let served = if prompt.contains("WRONG_MODEL") {
            "other"
        } else {
            "test-model"
        };
        let flag = if prompt.contains("BAD_STATUS") {
            r#""false""#
        } else {
            "false"
        };
        println!(
            r#"{{"type":"result","subtype":"success","is_error":{flag},{answer},"modelUsage":{{"{served}":{{"inputTokens":100,"outputTokens":20,"cacheReadInputTokens":10}}}}}}"#
        );
    } else {
        let status = if prompt.contains("BAD_STATUS") {
            "FAILED"
        } else {
            "SUCCESS"
        };
        println!(
            r#"{{"event":"result","result":{{"status":"{status}",{answer},"usage":{{"input_tokens":100,"output_tokens":20,"cache_read_tokens":10}}}}}}"#
        );
    }
    io::stdout().flush()?;
    if prompt.contains("STAYS_AFTER") {
        std::thread::sleep(std::time::Duration::from_secs(120));
    }
    if prompt.contains("KILLED_AFTER") {
        std::process::abort();
    }
    Ok(())
}
