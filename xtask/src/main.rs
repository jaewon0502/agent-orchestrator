//! Repository tools. `cargo run -p xtask -- check-deps` reads `cargo metadata` and checks the
//! crate graph against docs/RUST_ARCHITECTURE.md §5. `cargo run -p xtask -- schema [--check]`
//! writes or checks the committed JSON Schema of `orch status --json`.
//! `checks` inspects the P0 catalog, replays synthetic checks and can sample the local host.

mod checks;
mod deps;
mod schema;

use std::process::{Command, ExitCode};

const USAGE: &str = "usage: cargo run -p xtask -- check-deps | schema [--check] | checks --help";

fn main() -> ExitCode {
    // Do not let args() panic and echo a malformed path or identifier.
    let Ok(args) = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["check-deps"] => check_deps(),
        ["schema"] => report(schema::run(false)),
        ["schema", "--check"] => report(schema::run(true)),
        ["checks", args @ ..] => checks::command(args),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn report(r: Result<String, String>) -> ExitCode {
    match r {
        Ok(msg) => {
            println!("{msg}");
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}

fn check_deps() -> ExitCode {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    // --no-deps: the workspace members with the dependencies they declare, which is what the
    // rules are about; no registry access is needed.
    let out = match Command::new(&cargo)
        .args(["metadata", "--format-version", "1", "--no-deps", "--locked"])
        .output()
    {
        Ok(out) => out,
        Err(e) => {
            eprintln!("check-deps: could not run {cargo} metadata: {e}");
            return ExitCode::FAILURE;
        }
    };
    if !out.status.success() {
        eprintln!(
            "check-deps: {cargo} metadata failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return ExitCode::FAILURE;
    }
    let ws = match deps::parse_metadata(&out.stdout) {
        Ok(ws) => ws,
        Err(e) => {
            eprintln!("check-deps: cannot read cargo metadata: {e}");
            return ExitCode::FAILURE;
        }
    };
    let violations = deps::check(&ws);
    if violations.is_empty() {
        let edges = ws
            .crates
            .iter()
            .flat_map(|c| &c.deps)
            .filter(|d| d.internal)
            .count();
        println!(
            "check-deps: {} crates, {edges} internal dependencies, docs/RUST_ARCHITECTURE.md §5 holds",
            ws.crates.len()
        );
        return ExitCode::SUCCESS;
    }
    for v in &violations {
        eprintln!("check-deps: [{}] {}", v.rule, v.message);
    }
    eprintln!(
        "check-deps: {} violation(s) of docs/RUST_ARCHITECTURE.md §5. A new crate or a new \
         dependency direction changes that section first.",
        violations.len()
    );
    ExitCode::FAILURE
}
