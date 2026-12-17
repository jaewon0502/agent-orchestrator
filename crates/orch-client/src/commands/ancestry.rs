//! The file fallback has no server to check its caller (DESIGN §2.1).
//! Limit argument inspection to this process's ancestors. Never return or
//! log arguments, process names or the process table.
use crate::{ClientError, socket::ready};
use rustix::event::PollFlags;
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const AGENTS: [&str; 5] = ["claude", "agy", "gemini", "codex", "opencode"];
const PACKAGES: [&str; 4] = [
    "@anthropic-ai/claude-code",
    "@google/gemini-cli",
    "@openai/codex",
    "opencode-ai",
];
const SUFFIXES: [&str; 7] = [".js", ".mjs", ".cjs", ".ts", ".mts", ".py", ".exe"];

fn base(path: &str) -> String {
    let lower = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim_start_matches('-')
        .to_ascii_lowercase();
    SUFFIXES
        .iter()
        .find_map(|ext| lower.strip_suffix(ext))
        .unwrap_or(&lower)
        .to_owned()
}

fn interpreter(name: &str) -> bool {
    matches!(name, "node" | "nodejs" | "bun" | "deno")
        || ["python", "pypy"].iter().any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|v| v.bytes().all(|c| c.is_ascii_digit() || c == b'.'))
        })
}

fn named(words: &[&str]) -> bool {
    let Some(path) = words.first() else {
        return false;
    };
    let mut candidate = path.to_string();
    if AGENTS.contains(&base(path).as_str()) {
        return true;
    }
    if !["/", "~", "./", "../"].iter().any(|p| path.starts_with(p)) {
        return false;
    }
    for word in words.iter().skip(1).take(11) {
        if word.starts_with(['-', '/']) {
            break;
        }
        candidate.push(' ');
        candidate.push_str(word);
        if AGENTS.contains(&base(&candidate).as_str()) {
            return true;
        }
    }
    false
}

fn installed_host(comm: &str, args: &str) -> bool {
    // Of the installed desktop hosts, only the Claude main app and its
    // helpers are allowed to request a stop. A bundled CLI is still a CLI.
    if comm != "Claude" && !comm.starts_with("Claude Helper") {
        return false;
    }
    let home = std::env::home_dir().map(|path| path.join("Applications"));
    let Some((prefix, tail)) = args.split_once("/Claude.app/Contents/") else {
        return false;
    };
    if prefix
        .split('/')
        .any(|s| matches!(s, "." | "..") || s.ends_with(".app"))
    {
        return false;
    }
    let root = std::path::Path::new(prefix);
    if !root.starts_with("/Applications")
        && !root.starts_with("/System/Applications")
        && !home.is_some_and(|h| root.starts_with(h))
    {
        return false;
    }
    let Some((bundle, exe)) = tail.split_once("MacOS/Claude") else {
        return false;
    };
    if !bundle.is_empty()
        && !(bundle.starts_with("Frameworks/Claude Helper") && bundle.ends_with(".app/Contents/"))
    {
        return false;
    }
    (exe.is_empty() || exe.starts_with(' '))
        && !exe.split_whitespace().any(|w| {
            SUFFIXES.iter().any(|suffix| w.ends_with(suffix))
                || (w.starts_with('/') && AGENTS.contains(&base(w).as_str()))
        })
}

fn agent(comm: &str, args: &str) -> bool {
    let words: Vec<_> = args.split_whitespace().collect();
    let first = base(words.first().copied().unwrap_or_default());
    let command = base(comm);
    let lower = args.to_ascii_lowercase();
    let package = PACKAGES.iter().any(|m| lower.contains(m));
    if AGENTS.contains(&command.as_str()) || named(&words) {
        return package || !installed_host(comm, args);
    }
    if !(interpreter(&command) || interpreter(&first)) {
        return false;
    }
    if package {
        return true;
    }
    let mut i = 1;
    if matches!(first.as_str(), "deno" | "bun") && matches!(words.get(i), Some(&"run" | &"x")) {
        i += 1;
    }
    while let Some(&word) = words.get(i) {
        i += match word {
            "-e" | "--eval" | "-p" | "--print" | "-c" => return false,
            "-r" | "--require" | "--import" | "--loader" | "--experimental-loader" | "-C" => 2,
            flag if flag.starts_with('-') => 1,
            _ => return named(&words[i..]),
        };
    }
    false
}

fn unavailable() -> ClientError {
    ClientError::Offline("cannot verify the stop caller".into())
}

fn ps(args: &[&str], deadline: Instant) -> Result<String, ClientError> {
    let mut child = Command::new("ps")
        .args(args)
        .env_clear()
        .env("PATH", "/bin:/usr/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| unavailable())?;
    let mut collect = || {
        let mut stdout = child.stdout.take()?;
        let mut bytes = Vec::new();
        let mut buf = [0; 8192];
        while bytes.len() < 4 * 1024 * 1024 {
            ready(&stdout, PollFlags::IN, deadline).ok()?;
            let n = stdout.read(&mut buf).ok()?;
            if n == 0 {
                return child
                    .wait()
                    .ok()?
                    .success()
                    .then(|| String::from_utf8_lossy(&bytes).into_owned());
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        None
    };
    let Some(out) = collect() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(unavailable());
    };
    Ok(out)
}

fn chain(pid: u32, table: &str) -> Result<HashMap<u32, u32>, ClientError> {
    let mut parents = HashMap::new();
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let pid = fields
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or_else(unavailable)?;
        let parent = fields
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or_else(unavailable)?;
        if parents.insert(pid, parent).is_some() {
            return Err(unavailable());
        }
    }
    let mut chain = HashMap::new();
    let mut cursor = pid;
    while cursor > 1 {
        let parent = *parents.get(&cursor).ok_or_else(unavailable)?;
        if chain.insert(cursor, parent).is_some() || chain.len() > 128 {
            return Err(unavailable());
        }
        cursor = parent;
    }
    Ok(chain)
}

fn verify(chain: &HashMap<u32, u32>, text: &str) -> Result<(), ClientError> {
    let mut seen = HashSet::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let raw = fields.next().ok_or_else(unavailable)?;
        let pid = raw.parse::<u32>().map_err(|_| unavailable())?;
        let parent = fields
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(unavailable)?;
        if chain.get(&pid) != Some(&parent) || !seen.insert(pid) {
            return Err(unavailable());
        }
        // The repeated pid delimits ucomm, which can itself contain spaces.
        let tail: Vec<_> = fields.collect();
        let split = tail
            .iter()
            .position(|v| *v == raw)
            .ok_or_else(unavailable)?;
        if split == 0 {
            return Err(unavailable());
        }
        if agent(&tail[..split].join(" "), &tail[split + 1..].join(" ")) {
            return Err(ClientError::Protocol(
                "stop unavailable under an agent CLI".into(),
            ));
        }
    }
    if seen.len() != chain.len() {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn check() -> Result<(), ClientError> {
    let deadline = Instant::now() + Duration::from_secs(1);
    let parents = ps(&["-A", "-o", "pid=,ppid="], deadline)?;
    let chain = chain(std::process::id(), &parents)?;
    let ids = chain
        .keys()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let rows = ps(
        &["-ww", "-p", &ids, "-o", "pid=,ppid=,ucomm=,pid=,args="],
        deadline,
    )?;
    verify(&chain, &rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_ps_separates_the_command_from_arguments_with_a_repeated_pid() {
        // Only request this test process's arguments. Do not dump any row.
        let deadline = Instant::now() + Duration::from_secs(2);
        let pid = std::process::id();
        let parent = rustix::process::getppid().unwrap().as_raw_nonzero().get() as u32;
        let rows = ps(
            &[
                "-ww",
                "-p",
                &pid.to_string(),
                "-o",
                "pid=,ppid=,ucomm=,pid=,args=",
            ],
            deadline,
        )
        .unwrap();
        verify(&HashMap::from([(pid, parent)]), &rows).unwrap();
    }

    #[test]
    fn a_changed_or_ambiguous_chain_never_grants_an_offline_stop() {
        let table = "10 9\n9 1\n";
        let rows = "10 9 orch 10 orch stop\n9 1 Terminal 9 Terminal\n";
        assert!(chain(10, "10 9\n9 10").is_err());
        let valid = chain(10, table).unwrap();
        verify(&valid, rows).unwrap();
        assert!(verify(&valid, &(rows.to_owned() + rows)).is_err());
        assert!(verify(&valid, "10 9 orch 10 orch stop").is_err());
        assert!(verify(&valid, &rows.replace("9 1", "9 2")).is_err());
        assert!(matches!(
            verify(&valid, &rows.replace("Terminal", "codex")),
            Err(ClientError::Protocol(_))
        ));
    }

    #[test]
    fn identifies_named_cli_and_interpreter_but_allows_an_installed_host() {
        for (name, args) in [
            ("codex", "codex"),
            ("node", "node -r init.js /opt/tool box/bin/claude.js"),
            ("node", "node /opt/node_modules/@openai/codex/bin/entry.js"),
            ("python3.14", "python3.14 -u /tools/agy.py"),
            ("bun", "bun run /bin/opencode.ts"),
            ("sh", "/opt/cli/gemini"),
            ("Claude", "/tmp/Claude.app/Contents/MacOS/Claude"),
            (
                "Claude",
                "/Applications/Claude.app/Contents/MacOS/Claude /plugins/run.js",
            ),
        ] {
            assert!(agent(name, args));
        }
        assert!(!agent(
            "Claude",
            "/Applications/Claude.app/Contents/MacOS/Claude"
        ));
        assert!(!agent("zsh", "zsh -c echo codex"));
        assert!(!agent("node", "node --eval 'codex'"));
    }
}
