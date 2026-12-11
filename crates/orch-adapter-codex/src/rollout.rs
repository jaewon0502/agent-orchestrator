//! Read only the current thread's rollout, never login files or another session's text.
use crate::{Failure, Usage, launch::Prepared};
use rustix::fs::OFlags;
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    pub window_minutes: u64,
    pub used_percent: f64,
    pub resets_at: Option<i64>,
}

#[derive(Default)]
pub(crate) struct Rollout {
    file: Option<File>,
    last_search: Option<(Instant, Duration)>,
    tail: Vec<u8>,
    session: bool,
    context: bool,
    pub chatgpt: bool,
    pub usage: Option<Usage>,
    pub limits: Vec<Limit>,
}

// The sole allowed layout is sessions/YYYY/MM/DD/rollout-...-<thread UUID>.jsonl.
fn find(
    path: &Path,
    depth: usize,
    suffix: &str,
    budget: &mut usize,
) -> Result<Option<File>, Failure> {
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Failure::Io),
        Ok(meta) => meta,
    };
    if !meta.is_dir() {
        return Err(Failure::Drift);
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(path).map_err(|_| Failure::Io)? {
        *budget = budget.checked_sub(1).ok_or(Failure::OutputTooLarge)?;
        let entry = entry.map_err(|_| Failure::Io)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if depth == 3 {
            if name.starts_with("rollout-") && name.ends_with(suffix) {
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
                    .open(entry.path())
                    .map_err(|_| Failure::Drift)?;
                if !file.metadata().is_ok_and(|m| m.is_file()) {
                    return Err(Failure::Drift);
                }
                return Ok(Some(file));
            }
        } else if name.len() == if depth == 0 { 4 } else { 2 }
            && name.bytes().all(|b| b.is_ascii_digit())
        {
            entries.push(entry.path());
        }
    }
    entries.sort_unstable();
    for dir in entries.iter().rev() {
        if let Some(file) = find(dir, depth + 1, suffix, budget)? {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

// A live writer can append a full chunk after a short read near the end of the budget.
fn read_chunk(
    reader: &mut impl Read,
    buf: &mut [u8],
    remaining: &mut usize,
) -> Result<usize, Failure> {
    let cap = buf.len().min(*remaining);
    let n = reader.read(&mut buf[..cap]).map_err(|_| Failure::Io)?;
    *remaining -= n;
    Ok(n)
}

fn check_service_tier(settings: &Value) -> Result<(), Failure> {
    match settings.get("service_tier") {
        None | Some(Value::Null) => Ok(()),
        Some(tier) if tier == "default" => Ok(()),
        _ => Err(Failure::Drift),
    }
}

impl Rollout {
    fn locate(
        &mut self,
        login: &Path,
        id: &str,
        eof: bool,
        mut budget: usize,
        now: Instant,
    ) -> Result<(), Failure> {
        // The announcement can precede file creation. Back off independently of the
        // number of chunks, but never defer the final check when the worker exits.
        if self.file.is_some() {
            return Ok(());
        }
        let delay = match self.last_search {
            Some((last, delay)) if !eof && now.duration_since(last) < delay => return Ok(()),
            Some((_, delay)) => (delay * 2).min(Duration::from_secs(4)),
            None => Duration::from_millis(250),
        };
        self.last_search = Some((now, delay));
        self.file = match find(
            &login.join("sessions"),
            0,
            &format!("-{id}.jsonl"),
            &mut budget,
        ) {
            Err(Failure::OutputTooLarge) if !eof => None,
            result => result?,
        };
        Ok(())
    }

    pub fn observe(&mut self, launch: &Prepared<'_>, id: &str, eof: bool) -> Result<(), Failure> {
        self.locate(&launch.login, id, eof, 50_000, Instant::now())?;
        let Some(mut file) = self.file.take() else {
            return Ok(());
        };
        let mut chunk = [0; 32 * 1024];
        // Limit work per poll while the child is active. Never follow an unbounded writer.
        let mut remaining = if eof { 64 * 1024 * 1024 } else { 512 * 1024 };
        while remaining > 0 {
            let n = read_chunk(&mut file, &mut chunk, &mut remaining)?;
            if n == 0 {
                break;
            }
            self.tail.extend_from_slice(&chunk[..n]);
            let mut offset = 0;
            while let Some(end) = self.tail[offset..].iter().position(|&b| b == b'\n') {
                let v: Value = serde_json::from_slice(&self.tail[offset..offset + end])
                    .map_err(|_| Failure::MalformedOutput)?;
                self.record(v, launch, id)?;
                offset += end + 1;
            }
            self.tail.drain(..offset);
            if self.tail.len() > 4 * 1024 * 1024 {
                return Err(Failure::OutputTooLarge);
            }
        }
        if eof && remaining == 0 {
            return Err(Failure::OutputTooLarge);
        }
        if eof && !self.tail.is_empty() {
            let v = serde_json::from_slice(&self.tail).map_err(|_| Failure::MalformedOutput)?;
            self.record(v, launch, id)?;
            self.tail.clear();
        }
        self.file = Some(file);
        Ok(())
    }

    fn record(&mut self, v: Value, launch: &Prepared<'_>, id: &str) -> Result<(), Failure> {
        let p = &v["payload"];
        match v["type"].as_str() {
            Some("session_meta") => {
                if self.session || p["id"] != id || p["model_provider"] != "openai" {
                    return Err(Failure::Drift);
                }
                self.session = true;
            }
            Some("turn_context") => {
                if !self.session
                    || p["model"] != launch.spec.model
                    || p["approval_policy"] != "never"
                    || p["sandbox_policy"]["type"] != launch.spec.role.sandbox()
                    || p.get("effort").is_some_and(|v| v != launch.spec.effort)
                {
                    return Err(Failure::Drift);
                }
                check_service_tier(p)?;
                self.context = true;
            }
            // Codex CLI 0.175.0 can report the effective tier only in this event.
            Some("event_msg") if p["type"] == "thread_settings_applied" => {
                let settings = &p["thread_settings"];
                if !settings.is_object() {
                    return Err(Failure::MalformedOutput);
                }
                check_service_tier(settings)?;
            }
            Some("event_msg") if p["type"] == "token_count" => {
                let totals = &p["info"]["total_token_usage"];
                if !totals.is_null() {
                    self.usage = Some(Usage::parse(totals)?);
                }
                if let Some(limits) = p["rate_limits"].as_object() {
                    let mut rows = Vec::new();
                    for k in ["primary", "secondary"] {
                        if let Some(row) = limits.get(k).filter(|r| !r.is_null()) {
                            // Quota metadata may be partial. Never invent a window or
                            // interpret a missing percentage as unused capacity.
                            let Some(minutes) = row["window_minutes"].as_u64().filter(|&n| n > 0)
                            else {
                                continue;
                            };
                            let Some(used) = row["used_percent"].as_f64().filter(|&n| n >= 0.0)
                            else {
                                continue;
                            };
                            rows.push(Limit {
                                window_minutes: minutes,
                                used_percent: used.min(100.0),
                                resets_at: row["resets_at"].as_i64().filter(|&t| t >= 0),
                            });
                        }
                    }
                    self.limits = rows;
                }
            }
            _ => return Ok(()),
        }
        if let Some(auth) = p.get("auth_mode") {
            if auth != "chatgpt" {
                return Err(Failure::Drift);
            }
            self.chatgpt = true;
        }
        Ok(())
    }

    pub fn verify(&self) -> Result<(), Failure> {
        if self.session && self.context {
            Ok(())
        } else {
            Err(Failure::Drift)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_are_throttled_but_eof_always_checks_for_a_late_rollout() {
        let now = Instant::now();
        for initial_budget in [0, 10] {
            let root = tempfile::tempdir().unwrap();
            let login = root.path();
            let dir = login.join("sessions/2026/01/17");
            fs::create_dir_all(&dir).unwrap();
            let mut rollout = Rollout::default();
            rollout
                .locate(login, "id", false, initial_budget, now)
                .unwrap();
            fs::write(dir.join("rollout-late-id.jsonl"), "").unwrap();
            rollout.locate(login, "id", false, 10, now).unwrap();
            assert!(rollout.file.is_none());
            rollout.locate(login, "id", true, 10, now).unwrap();
            assert!(rollout.file.is_some());
        }
    }

    #[test]
    fn missing_rollouts_back_off_and_resume_observation_before_eof() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/2026/01/17");
        fs::create_dir_all(&dir).unwrap();
        let mut rollout = Rollout::default();
        let start = Instant::now();
        let mut check = |ms| {
            rollout
                .locate(
                    root.path(),
                    "id",
                    false,
                    10,
                    start + Duration::from_millis(ms),
                )
                .unwrap();
            rollout.file.is_some()
        };
        assert!(!check(0));
        assert!(!check(250));
        fs::write(dir.join("rollout-late-id.jsonl"), "").unwrap();
        assert!(!check(749));
        assert!(check(750));
    }

    #[test]
    fn drift_is_immediate_and_the_final_search_still_enforces_its_budget() {
        let now = Instant::now();
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let sessions = login.join("sessions");
        fs::write(&sessions, "").unwrap();
        assert_eq!(
            Rollout::default().locate(login, "id", false, 10, now),
            Err(Failure::Drift)
        );
        fs::remove_file(&sessions).unwrap();
        fs::create_dir_all(sessions.join("2026")).unwrap();
        let mut rollout = Rollout::default();
        rollout.locate(login, "id", false, 0, now).unwrap();
        assert_eq!(
            rollout.locate(login, "id", true, 0, now),
            Err(Failure::OutputTooLarge)
        );
    }

    #[test]
    fn a_short_then_full_read_leaves_excess_bytes_for_the_next_poll() {
        let mut reader = b"a".as_slice().chain(b"bcdef".as_slice());
        let mut buf = [0; 4];
        let mut remaining = 4;
        assert_eq!(read_chunk(&mut reader, &mut buf, &mut remaining), Ok(1));
        assert_eq!(read_chunk(&mut reader, &mut buf, &mut remaining), Ok(3));
        assert_eq!(remaining, 0);
        assert_eq!(&buf[..3], b"bcd");
        assert_eq!(reader.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"ef");
    }
}
