//! Read only the current thread's rollout, never login files or another session's text.
use crate::{Failure, Usage, launch::Prepared};
use rustix::fs::OFlags;
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    pub window_minutes: u64,
    pub used_percent: f64,
    pub resets_at: Option<i64>,
}

/// Directory entries one search may read inside this session's date folders.
const SEARCH_BUDGET: usize = 50_000;

#[derive(Default)]
pub(crate) struct Rollout {
    /// Wall-clock start of the worker; bounds the date folders searched.
    started: Option<SystemTime>,
    file: Option<RolloutFile>,
    last_search: Option<(Instant, Duration)>,
    tail: Vec<u8>,
    session: bool,
    context: bool,
    pub chatgpt: bool,
    pub usage: Option<Usage>,
    pub limits: Vec<Limit>,
}

struct RolloutFile {
    file: File,
    path: PathBuf,
    predates_worker: bool,
    session_record: Option<SessionRecord>,
}

// Retain the range and the verified claim, not the session text.
struct SessionRecord {
    start: u64,
    len: usize,
    chatgpt: bool,
}

impl RolloutFile {
    // A cached descriptor can still read a removed or replaced file. Its previously
    // parsed records are valid only while the same single-link log keeps growing.
    fn check(&mut self) -> Result<u64, Failure> {
        let opened = self.file.metadata().map_err(|_| Failure::Drift)?;
        let current = self.path.symlink_metadata().map_err(|_| Failure::Drift)?;
        let position = self.file.stream_position().map_err(|_| Failure::Io)?;
        if !current.is_file()
            || current.nlink() != 1
            || (current.dev(), current.ino()) != (opened.dev(), opened.ino())
            || current.len() < position
        {
            return Err(Failure::Drift);
        }
        Ok(position)
    }

    // A truncate and rewrite can keep the inode and length. At EOF recheck the session
    // that owns the accumulated evidence, without rescanning a long-running worker's log.
    fn check_session(&self, launch: &Prepared<'_>, id: &str) -> Result<(), Failure> {
        let Some(row) = &self.session_record else {
            return Ok(());
        };
        let mut line = vec![0; row.len];
        self.file
            .read_exact_at(&mut line, row.start)
            .map_err(|_| Failure::Drift)?;
        let record: Value = serde_json::from_slice(&line).map_err(|_| Failure::Drift)?;
        if line.last() != Some(&b'\n') || record["type"] != "session_meta" {
            return Err(Failure::Drift);
        }
        let mut observed = Rollout::default();
        observed.record(record, launch, id)?;
        if observed.chatgpt != row.chatgpt {
            return Err(Failure::Drift);
        }
        Ok(())
    }
}

/// Gregorian date of a day count since 1970-01-01 (H. Hinnant's `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn day_number(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| (d.as_secs() / 86_400) as i64)
}

/// The date folders (`YYYY/MM/DD`) this session can have written, oldest first. Codex
/// names them by local date, so one extra day on each side covers every UTC offset.
/// Older history is never scanned, however large a long-used login home grows.
pub(crate) fn session_days(started: SystemTime, now: SystemTime) -> Vec<String> {
    let (first, last) = (day_number(started), day_number(now));
    (first.min(last) - 1..=first.max(last) + 1)
        .map(|day| {
            let (y, m, d) = civil(day);
            format!("{y:04}/{m:02}/{d:02}")
        })
        .collect()
}

// The sole allowed layout is sessions/YYYY/MM/DD/rollout-...-<thread UUID>.jsonl.
// Only the given date folders are entered; their parents are still checked for links.
fn find(
    path: &Path,
    depth: usize,
    prefix: &str,
    days: &[String],
    suffix: &str,
    budget: &mut usize,
    require_unique: bool,
) -> Result<Option<PathBuf>, Failure> {
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Failure::Io),
        Ok(meta) => meta,
    };
    if !meta.is_dir() {
        return Err(Failure::Drift);
    }
    let mut entries = Vec::new();
    let mut found = None;
    for entry in fs::read_dir(path).map_err(|_| Failure::Io)? {
        *budget = budget.checked_sub(1).ok_or(Failure::OutputTooLarge)?;
        let entry = entry.map_err(|_| Failure::Io)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if depth == 3 {
            if name.starts_with("rollout-") && name.ends_with(suffix) {
                if found.replace(entry.path()).is_some() {
                    return Err(Failure::Drift);
                }
                if !require_unique {
                    break;
                }
            }
        } else if name.len() == if depth == 0 { 4 } else { 2 }
            && name.bytes().all(|b| b.is_ascii_digit())
        {
            let rel = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if days.iter().any(|day| {
                day.strip_prefix(rel.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }) {
                entries.push((entry.path(), rel));
            }
        }
    }
    entries.sort_unstable();
    for (dir, rel) in entries.iter().rev() {
        if let Some(path) = find(dir, depth + 1, rel, days, suffix, budget, require_unique)? {
            if found.replace(path).is_some() {
                return Err(Failure::Drift);
            }
            if !require_unique {
                break;
            }
        }
    }
    Ok(found)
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

// Some filesystems only report whole seconds. When available, the creation time
// also distinguishes a previous thread's file that was appended to before discovery.
fn predates_launch(start: SystemTime, modified: SystemTime, created: Option<SystemTime>) -> bool {
    let old = |time| {
        start
            .duration_since(time)
            .is_ok_and(|age| age > Duration::from_secs(1))
    };
    old(modified) || created.is_some_and(old)
}

impl Rollout {
    /// A rollout tracker for a worker that starts now.
    pub(crate) fn starting_now() -> Self {
        Self {
            started: Some(SystemTime::now()),
            ..Self::default()
        }
    }

    fn locate(
        &mut self,
        login: &Path,
        days: &[String],
        id: &str,
        eof: bool,
        mut budget: usize,
        now: Instant,
    ) -> Result<(), Failure> {
        // The announcement can precede file creation. Back off independently of the
        // number of chunks, but never defer the final check when the worker exits.
        if self.file.is_some() && !eof {
            return Ok(());
        }
        let delay = match self.last_search {
            Some((last, delay)) if !eof && now.duration_since(last) < delay => return Ok(()),
            Some((_, delay)) => (delay * 2).min(Duration::from_secs(4)),
            None => Duration::from_millis(250),
        };
        self.last_search = Some((now, delay));
        // Follow the first match promptly during execution. Before publishing any
        // evidence, check the bounded tree for duplicates, including late arrivals.
        let path = match find(
            &login.join("sessions"),
            0,
            "",
            days,
            &format!("-{id}.jsonl"),
            &mut budget,
            eof,
        ) {
            Err(Failure::OutputTooLarge) if !eof => None,
            result => result?,
        };
        if let Some(log) = &self.file {
            if path.as_ref() != Some(&log.path) {
                return Err(Failure::Drift);
            }
        } else if let Some(path) = path {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
                .open(&path)
                .map_err(|_| Failure::Drift)?;
            let meta = file.metadata().map_err(|_| Failure::Io)?;
            let modified = meta.modified().map_err(|_| Failure::Io)?;
            let predates_worker = self
                .started
                .is_some_and(|start| predates_launch(start, modified, meta.created().ok()));
            self.file = Some(RolloutFile {
                file,
                path,
                predates_worker,
                session_record: None,
            });
        }
        Ok(())
    }

    pub fn observe(&mut self, launch: &Prepared<'_>, id: &str, eof: bool) -> Result<(), Failure> {
        let started = *self.started.get_or_insert_with(SystemTime::now);
        let days = session_days(started, SystemTime::now());
        self.locate(&launch.login, &days, id, eof, SEARCH_BUDGET, Instant::now())?;
        let Some(mut log) = self.file.take() else {
            return Ok(());
        };
        let position = log.check()?;
        if log.predates_worker {
            // Withhold evidence, but let finish preserve an explicit CLI refusal.
            self.file = Some(log);
            return Ok(());
        }
        let mut tail_start = position
            .checked_sub(self.tail.len() as u64)
            .ok_or(Failure::Drift)?;
        let mut chunk = [0; 32 * 1024];
        // Limit work per poll while the child is active. Never follow an unbounded writer.
        let mut remaining = if eof { 64 * 1024 * 1024 } else { 512 * 1024 };
        while remaining > 0 {
            let n = read_chunk(&mut log.file, &mut chunk, &mut remaining)?;
            if n == 0 {
                break;
            }
            self.tail.extend_from_slice(&chunk[..n]);
            let mut offset = 0;
            while let Some(end) = self.tail[offset..].iter().position(|&b| b == b'\n') {
                let v: Value = serde_json::from_slice(&self.tail[offset..offset + end])
                    .map_err(|_| Failure::MalformedOutput)?;
                let had_session = self.session;
                self.record(v, launch, id)?;
                if !had_session && self.session {
                    log.session_record = Some(SessionRecord {
                        start: tail_start + offset as u64,
                        len: end + 1,
                        chatgpt: self.chatgpt,
                    });
                }
                offset += end + 1;
            }
            tail_start += offset as u64;
            self.tail.drain(..offset);
            if self.tail.len() > 4 * 1024 * 1024 {
                return Err(Failure::OutputTooLarge);
            }
        }
        if eof {
            log.check()?;
            log.check_session(launch, id)?;
            if remaining == 0 {
                return Err(Failure::OutputTooLarge);
            }
            if !self.tail.is_empty() {
                let v = serde_json::from_slice(&self.tail).map_err(|_| Failure::MalformedOutput)?;
                self.record(v, launch, id)?;
                self.tail.clear();
            }
        }
        self.file = Some(log);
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
                if !self.session {
                    return Err(Failure::Drift);
                }
                let settings = &p["thread_settings"];
                if !settings.is_object() {
                    return Err(Failure::MalformedOutput);
                }
                check_service_tier(settings)?;
                self.check_auth_mode(settings)?;
            }
            Some("event_msg") if p["type"] == "token_count" => {
                if !self.session {
                    return Err(Failure::Drift);
                }
                let totals = &p["info"]["total_token_usage"];
                if !totals.is_null() {
                    self.usage = Some(Usage::parse(totals)?);
                }
                if let Some(limits) = p["rate_limits"].as_object() {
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
                            // A partial update can move a window between slots. Keep
                            // the two most recently observed distinct durations.
                            self.limits.retain(|r| r.window_minutes != minutes);
                            if self.limits.len() == 2 {
                                self.limits.remove(0);
                            }
                            self.limits.push(Limit {
                                window_minutes: minutes,
                                used_percent: used.min(100.0),
                                resets_at: row["resets_at"].as_i64().filter(|&t| t >= 0),
                            });
                        }
                    }
                }
            }
            _ => return Ok(()),
        }
        self.check_auth_mode(p)
    }

    fn check_auth_mode(&mut self, p: &Value) -> Result<(), Failure> {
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
    use crate::{LaunchSpec, Role};
    use serde_json::json;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    fn with_launch<T>(run: impl FnOnce(&Prepared<'_>) -> T) -> T {
        let login = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        fs::set_permissions(login.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let spec = LaunchSpec {
            executable: &std::env::current_exe().unwrap(),
            login_home: login.path(),
            workdir: work.path(),
            role: Role::ReadOnly,
            model: "test-model",
            effort: "high",
        };
        let launch = spec.prepare().unwrap();
        run(&launch)
    }

    /// Yesterday, today and tomorrow (UTC) as date folders.
    fn around_today() -> Vec<String> {
        let now = SystemTime::now();
        session_days(now, now)
    }

    fn days(list: &[&str]) -> Vec<String> {
        list.iter().map(|d| d.to_string()).collect()
    }

    fn session_file(launch: &Prepared<'_>) -> PathBuf {
        let dir = launch.login.join("sessions").join(&around_today()[1]);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout-test-id.jsonl");
        let meta = r#"{"type":"session_meta","payload":{"id":"id","model_provider":"openai"}}"#;
        let context = r#"{"type":"turn_context","payload":{"model":"test-model","approval_policy":"never","sandbox_policy":{"type":"read-only"}}}"#;
        fs::write(&path, format!("{meta}\n{context}\n")).unwrap();
        path
    }

    // Observe an already valid session twice without starting a worker or using a timer.
    fn observe_after(change: impl FnOnce(&Path), eof: bool) -> Result<bool, Failure> {
        with_launch(|launch| {
            let mut rollout = Rollout::starting_now();
            let path = session_file(launch);
            rollout.observe(launch, "id", false).unwrap();
            rollout.verify().unwrap();
            change(&path);
            rollout.observe(launch, "id", eof)?;
            rollout.verify()?;
            Ok(rollout.chatgpt)
        })
    }

    #[test]
    fn usage_and_settings_cannot_attest_an_unidentified_session() {
        with_launch(|launch| {
            for kind in ["token_count", "thread_settings_applied"] {
                let mut rollout = Rollout::default();
                let event = json!({"type":"event_msg","payload":{
                    "type":kind,"auth_mode":"chatgpt","thread_settings":{},
                    "rate_limits":{"primary":{"window_minutes":300,"used_percent":80}}
                }});
                assert_eq!(rollout.record(event, launch, "id"), Err(Failure::Drift));
                assert!(!rollout.chatgpt && rollout.limits.is_empty());
            }
        });
    }

    #[test]
    fn applied_auth_mode_cannot_contradict_the_subscription() {
        for (auth, expected) in [("api", Err(Failure::Drift)), ("chatgpt", Ok(true))] {
            let append = |path: &Path| {
                let event = json!({"type":"event_msg","payload":{
                    "type":"thread_settings_applied","thread_settings":{"auth_mode":auth}
                }});
                let mut file = OpenOptions::new().append(true).open(path).unwrap();
                writeln!(file, "{event}").unwrap();
            };
            assert_eq!(observe_after(append, true), expected);
        }
    }

    #[test]
    fn incomplete_updates_keep_the_latest_valid_observation_per_window() {
        with_launch(|launch| {
            let mut rollout = Rollout::default();
            let meta =
                json!({"type":"session_meta","payload":{"id":"id","model_provider":"openai"}});
            rollout.record(meta, launch, "id").unwrap();
            let count = |rows: Value| {
                json!({"type":"event_msg","payload":{
                    "type":"token_count","rate_limits":rows
                }})
            };
            for rows in [
                json!({"primary":{"window_minutes":300,"used_percent":40,"resets_at":100},
                       "secondary":{"window_minutes":10080,"used_percent":77}}),
                json!({"secondary":{"window_minutes":300,"used_percent":53,"resets_at":200}}),
                json!({}),
                json!({"primary":{"window_minutes":300},"secondary":{"used_percent":5}}),
            ] {
                rollout.record(count(rows), launch, "id").unwrap();
            }
            assert_eq!(rollout.limits.len(), 2);
            assert!(rollout.limits.contains(&Limit {
                window_minutes: 300,
                used_percent: 53.0,
                resets_at: Some(200)
            }));
            assert!(rollout.limits.contains(&Limit {
                window_minutes: 10080,
                used_percent: 77.0,
                resets_at: None
            }));
            for minutes in 1..=10 {
                let row = json!({"primary":{"window_minutes":minutes,"used_percent":2}});
                rollout.record(count(row), launch, "id").unwrap();
            }
            assert_eq!(rollout.limits.len(), 2);
            assert!(
                rollout
                    .limits
                    .iter()
                    .all(|row| matches!(row.window_minutes, 9 | 10))
            );
        });
    }

    #[test]
    fn final_evidence_must_identify_exactly_one_rollout_across_dates() {
        for day in around_today() {
            let duplicate = |path: &Path| {
                let dir = path.ancestors().nth(4).unwrap().join(&day);
                fs::create_dir_all(&dir).unwrap();
                fs::copy(path, dir.join("rollout-duplicate-id.jsonl")).unwrap();
            };
            assert_eq!(observe_after(duplicate, true), Err(Failure::Drift));
        }
    }

    #[test]
    fn an_ambiguous_final_search_cannot_pick_one_of_two_new_files() {
        with_launch(|launch| {
            let dir = launch.login.join("sessions").join(&around_today()[2]);
            fs::create_dir_all(&dir).unwrap();
            for name in ["rollout-one-id.jsonl", "rollout-two-id.jsonl"] {
                fs::write(dir.join(name), "").unwrap();
            }
            assert_eq!(
                Rollout::default().observe(launch, "id", true),
                Err(Failure::Drift)
            );
        });
    }

    #[test]
    fn a_same_length_rewrite_cannot_keep_the_previous_session() {
        let rewrite = |path: &Path| {
            let before = fs::read_to_string(path).unwrap();
            let after = before.replace(r#""id":"id""#, r#""id":"xx""#);
            assert_ne!(before, after);
            assert_eq!(before.len(), after.len());
            fs::write(path, after).unwrap();
        };
        assert_eq!(observe_after(rewrite, true), Err(Failure::Drift));
    }

    #[test]
    fn file_times_allow_rounding_but_a_new_append_does_not_reset_creation() {
        let start = UNIX_EPOCH + Duration::from_secs(100);
        let rounded = start - Duration::from_secs(1);
        let old = rounded - Duration::from_nanos(1);
        assert!(!predates_launch(start, rounded, None));
        assert!(!predates_launch(start, start, Some(rounded)));
        assert!(predates_launch(start, start, Some(old)));
        assert!(predates_launch(start, old, None));
    }

    #[test]
    fn removing_an_auth_claim_in_place_invalidates_the_session() {
        with_launch(|launch| {
            let mut tracker = Rollout::starting_now();
            let path = session_file(launch);
            let original = fs::read_to_string(&path)
                .unwrap()
                .replace(r#""id":"id""#, r#""id":"id","auth_mode":"chatgpt""#);
            fs::write(&path, &original).unwrap();
            tracker.observe(launch, "id", false).unwrap();
            assert!(tracker.chatgpt);
            fs::write(path, original.replace("auth_mode", "other_key")).unwrap();
            assert_eq!(tracker.observe(launch, "id", true), Err(Failure::Drift));
        });
    }

    #[test]
    fn a_log_from_before_the_worker_cannot_supply_its_evidence() {
        with_launch(|launch| {
            let path = session_file(launch);
            let mut tracker = Rollout::starting_now();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(tracker.started.unwrap() - Duration::from_secs(60))
                .unwrap();
            tracker.observe(launch, "id", false).unwrap();
            // Later writes cannot turn the old session into the current one.
            OpenOptions::new()
                .append(true)
                .open(path)
                .unwrap()
                .write_all(b"{}\n")
                .unwrap();
            tracker.observe(launch, "id", true).unwrap();
            assert_eq!(tracker.verify(), Err(Failure::Drift));
            assert!(!tracker.session && !tracker.context);
        });
    }

    #[test]
    fn a_split_session_header_after_another_record_is_rechecked_at_exit() {
        with_launch(|launch| {
            let mut tracker = Rollout::starting_now();
            let path = session_file(launch);
            let body = fs::read_to_string(&path).unwrap();
            // The first poll ends inside session_meta at 512 KiB.
            let before = format!(r#"{{"padding":"{}"}}"#, "x".repeat(512 * 1024 - 32));
            fs::write(&path, format!("{before}\n{body}")).unwrap();
            tracker.observe(launch, "id", false).unwrap();
            assert!(!tracker.session && !tracker.tail.is_empty());
            tracker.observe(launch, "id", false).unwrap();
            tracker.verify().unwrap();
            tracker.observe(launch, "id", true).unwrap();
            tracker.verify().unwrap();
        });
    }

    #[test]
    fn replacing_the_rollout_retires_previously_valid_evidence() {
        let replace = |path: &Path| {
            let old = path.with_extension("old");
            fs::rename(path, &old).unwrap();
            fs::copy(old, path).unwrap();
        };
        assert_eq!(observe_after(replace, true), Err(Failure::Drift));
    }

    #[test]
    fn removing_the_rollout_invalidates_the_open_descriptor() {
        let remove = |path: &Path| fs::remove_file(path).unwrap();
        assert_eq!(observe_after(remove, false), Err(Failure::Drift));
    }

    #[test]
    fn truncation_below_the_read_offset_is_drift() {
        let truncate = |path: &Path| fs::write(path, "").unwrap();
        assert_eq!(observe_after(truncate, true), Err(Failure::Drift));
    }

    #[test]
    fn a_rollout_cannot_be_shared_by_hard_link() {
        let alias = |path: &Path| fs::hard_link(path, path.with_extension("alias")).unwrap();
        assert_eq!(observe_after(alias, false), Err(Failure::Drift));
    }

    #[test]
    fn appending_to_the_original_rollout_advances_the_evidence() {
        let append = |path: &Path| {
            let event =
                r#"{"type":"event_msg","payload":{"type":"token_count","auth_mode":"chatgpt"}}"#;
            let mut file = OpenOptions::new().append(true).open(path).unwrap();
            writeln!(file, "{event}").unwrap();
        };
        assert_eq!(observe_after(append, true), Ok(true));
    }

    #[test]
    fn retries_are_throttled_but_eof_always_checks_for_a_late_rollout() {
        let now = Instant::now();
        let day = days(&["2026/01/17"]);
        for initial_budget in [0, 10] {
            let root = tempfile::tempdir().unwrap();
            let login = root.path();
            let dir = login.join("sessions/2026/01/17");
            fs::create_dir_all(&dir).unwrap();
            let mut rollout = Rollout::default();
            rollout
                .locate(login, &day, "id", false, initial_budget, now)
                .unwrap();
            fs::write(dir.join("rollout-late-id.jsonl"), "").unwrap();
            rollout.locate(login, &day, "id", false, 10, now).unwrap();
            assert!(rollout.file.is_none());
            rollout.locate(login, &day, "id", true, 10, now).unwrap();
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
        let day = days(&["2026/01/17"]);
        let mut check = |ms| {
            rollout
                .locate(
                    root.path(),
                    &day,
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
        let day = days(&["2026/01/17"]);
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        let sessions = login.join("sessions");
        fs::write(&sessions, "").unwrap();
        assert_eq!(
            Rollout::default().locate(login, &day, "id", false, 10, now),
            Err(Failure::Drift)
        );
        fs::remove_file(&sessions).unwrap();
        fs::create_dir_all(sessions.join("2026")).unwrap();
        let mut rollout = Rollout::default();
        rollout.locate(login, &day, "id", false, 0, now).unwrap();
        assert_eq!(
            rollout.locate(login, &day, "id", true, 0, now),
            Err(Failure::OutputTooLarge)
        );
        // A linked date folder inside the window is drift, not an empty search.
        fs::create_dir_all(sessions.join("2026/02")).unwrap();
        std::os::unix::fs::symlink(sessions.join("2026/02"), sessions.join("2026/01")).unwrap();
        assert_eq!(
            Rollout::default().locate(login, &day, "id", true, 10, now),
            Err(Failure::Drift)
        );
    }

    #[test]
    fn session_days_span_the_run_with_a_day_of_slack_on_each_side() {
        let at = |days: u64, secs: u64| UNIX_EPOCH + Duration::from_secs(days * 86_400 + secs);
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_782), (2024, 2, 29));
        assert_eq!(
            session_days(at(20_801, 0), at(20_801, 86_399)),
            days(&["2026/12/13", "2026/12/14", "2026/12/15"])
        );
        assert_eq!(
            session_days(at(20_818, 82_800), at(20_819, 3_600)),
            days(&["2026/12/30", "2026/12/31", "2027/01/01", "2027/01/02"])
        );
        // A clock that steps backwards still covers both readings.
        assert_eq!(session_days(at(20_819, 0), at(20_818, 0)).len(), 4);
    }

    #[test]
    fn a_large_history_outside_the_session_days_is_never_read() {
        let now = Instant::now();
        let root = tempfile::tempdir().unwrap();
        let login = root.path();
        // Far more old entries than the budget, in another year and on an older day.
        for old in ["2020/01/01", "2026/01/15"] {
            let dir = login.join("sessions").join(old);
            fs::create_dir_all(&dir).unwrap();
            for n in 0..40 {
                fs::write(dir.join(format!("rollout-old-{n}.jsonl")), "").unwrap();
            }
        }
        let dir = login.join("sessions/2026/01/17");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("rollout-new-id.jsonl"), "").unwrap();
        let window = days(&["2026/01/16", "2026/01/17", "2026/01/18"]);
        let mut rollout = Rollout::default();
        rollout.locate(login, &window, "id", true, 10, now).unwrap();
        assert!(rollout.file.is_some());
        // The same budget over the whole history overflows.
        let everything = days(&["2020/01/01", "2026/01/15", "2026/01/17"]);
        assert_eq!(
            Rollout::default().locate(login, &everything, "id", true, 10, now),
            Err(Failure::OutputTooLarge)
        );
        // A duplicate inside the window is still refused.
        let dir = login.join("sessions/2026/01/18");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("rollout-copy-id.jsonl"), "").unwrap();
        assert_eq!(
            Rollout::default().locate(login, &window, "id", true, 10, now),
            Err(Failure::Drift)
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
