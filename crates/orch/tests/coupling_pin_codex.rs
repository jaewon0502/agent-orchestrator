//! A Codex release newer than the tested one is pinned after its free checks (§4.7,
//! owner decision 2026-12-08): the flags the adapter passes after `exec` are options of
//! `codex exec`, which clap lists only in `codex exec --help`.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

use orch_adapter_codex::CodexAdapter;
use orch_engine::manager::pinned;
use orch_engine::state::StatePaths;

/// A codex whose help is laid out as clap prints it: the top level lists the shared
/// options and the commands, `exec --help` lists the options of `exec`.
const FAKE_CODEX: &str = r#"#!/bin/sh
case "$*" in
--version) echo 'codex-cli 0.176.0' ;;
--help) cat <<'E'
Codex CLI

Usage: codex [OPTIONS] [PROMPT]
       codex [OPTIONS] <COMMAND> [ARGS]

Commands:
  exec        Run Codex non-interactively [aliases: e]
  login       Manage login
  help        Print this message or the help of the given subcommand(s)

Options:
  -c, --config <key=value>      Override a configuration value
      --enable <FEATURE>        Enable a feature
      --disable <FEATURE>       Disable a feature
  -m, --model <MODEL>           Model the agent should use
  -s, --sandbox <SANDBOX_MODE>  Select the sandbox policy
  -h, --help                    Print help
  -V, --version                 Print version
E
;;
"exec --help") cat <<'E'
Run Codex non-interactively

Usage: codex exec [OPTIONS] [PROMPT] [COMMAND]

Options:
  -c, --config <key=value>      Override a configuration value
      --enable <FEATURE>        Enable a feature
      --disable <FEATURE>       Disable a feature
  -m, --model <MODEL>           Model the agent should use
  -s, --sandbox <SANDBOX_MODE>  Select the sandbox policy
      --skip-git-repo-check     Allow running Codex outside a Git repository
      --output-schema <FILE>    Path to a JSON Schema file
      --color <COLOR>           Specifies color settings [default: auto]
      --json                    Print events to stdout as JSONL
      --strict-config           Fail on unknown config keys
  -h, --help                    Print help
E
;;
*) exit 2 ;;
esac
"#;

#[test]
fn a_newer_codex_whose_exec_help_lists_the_needed_flags_is_pinned() {
    let root = std::env::temp_dir().join(format!("orch-pin-codex-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let base = root.canonicalize().unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(base.join("cli"))
        .unwrap();
    let found = base.join("codex");
    fs::write(&found, FAKE_CODEX).unwrap();
    fs::set_permissions(&found, fs::Permissions::from_mode(0o755)).unwrap();
    let pinned = pinned::pin(&StatePaths::new(&base), &CodexAdapter, &found);
    fs::remove_dir_all(&root).unwrap();
    assert_eq!(pinned, Ok("0.176.0".to_owned()));
}
