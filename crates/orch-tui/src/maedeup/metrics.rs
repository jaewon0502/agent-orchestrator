//! Opt-in process tree observations. A local root PID is either supplied
//! explicitly or linked by the runner's attempt map, never by process name.

use crate::i18n::ScreenText as T;
use orch_contract::{
    CardState, Locale, Scalar, Snapshot,
    ids::{self, Kind},
};
use std::collections::{BTreeMap, HashMap, HashSet};

use orch_client::process as platform;

/// What the reading of this system counts.
pub(super) fn metric(l: Locale) -> &'static str {
    if cfg!(target_os = "macos") {
        T::MemFootprint.text(l)
    } else if cfg!(target_os = "linux") {
        "RSS"
    } else {
        T::Memory.text(l)
    }
}

/// An unavailable or exited process must not keep its last known measurement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMemory {
    pub label: String,
    pub bytes: Option<u64>,
}

pub(super) fn agent_code(harness: &str) -> &'static str {
    match harness {
        "claude" => "C",
        "codex" => "X",
        "agy" => "G",
        _ => "—",
    }
}

pub(super) fn worker_label(agent: &str, card: &str, attempt: &str) -> String {
    format!("{agent}·{card}·{attempt}")
}

/// Batch all pinned roots together so a nested worker is charged once.
/// Keep missing roots in the original positions, including their labels.
fn tree_samples<'a>(
    entries: impl Iterator<Item = (String, Option<&'a platform::Process>)>,
) -> Vec<AgentMemory> {
    let entries = entries.collect::<Vec<_>>();
    let roots = entries
        .iter()
        .filter_map(|(_, root)| *root)
        .collect::<Vec<_>>();
    let mut readings = platform::sample_trees(&roots).into_iter();
    entries
        .into_iter()
        .map(|(label, root)| AgentMemory {
            label,
            bytes: root.and_then(|_| readings.next().flatten().map(|tree| tree.bytes)),
        })
        .collect()
}

struct Target {
    label: String,
    pid: i32,
    process: Option<platform::Process>,
}

/// Session-local handles. The owner samples these outside the render loop.
#[derive(Default)]
pub struct LocalAgents(Vec<Target>);

impl LocalAgents {
    /// Pin the supplied process now. A PID that is unavailable at registration
    /// must not start reporting a different process if the system reuses it.
    pub fn add(&mut self, spec: &str) -> Result<(), &'static str> {
        const FORMAT: &str = "에이전트 이름과 PID를 X1=1234 형식으로 입력하세요.";
        let (label, raw) = spec.split_once('=').ok_or(FORMAT)?;
        if !(1..=12).contains(&label.len())
            || !label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            || !raw.bytes().all(|c| c.is_ascii_digit())
        {
            return Err(FORMAT);
        }
        let pid = raw.parse::<i32>().ok().filter(|n| *n > 0).ok_or(FORMAT)?;
        if self
            .0
            .iter()
            .any(|t| t.label.eq_ignore_ascii_case(label) || t.pid == pid)
        {
            return Err("같은 에이전트 이름이나 PID를 두 번 지정할 수 없습니다.");
        }
        self.0.push(Target {
            label: label.to_owned(),
            pid,
            process: platform::Process::open(pid),
        });
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn sample(&self) -> Vec<AgentMemory> {
        tree_samples(self.0.iter().map(|t| (t.label.clone(), t.process.as_ref())))
    }
}

const MAP_LIMIT: usize = 64 * 1024;
const WORKER_LIMIT: usize = 256;
const INVALID_MAP: &str = "작업자 매핑 파일 형식을 확인하세요.";
const AMBIGUOUS: &str = "중복된 작업자나 프로세스가 있어 측정을 중단했습니다.";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    run_id: String,
    workers: Vec<Worker>,
}

// A row must be an object, never a positional array. Strict maps also
// refuse a second spelling of the same key after JSON escape decoding.
#[derive(serde::Deserialize)]
#[serde(transparent)]
struct Worker(
    #[serde(deserialize_with = "orch_contract::json::strict_map")] BTreeMap<String, Scalar>,
);

fn manifest(snapshot: &Snapshot, input: &str) -> Result<HashMap<String, i32>, &'static str> {
    if input.len() > MAP_LIMIT || !input.trim_start().starts_with('{') {
        return Err(INVALID_MAP);
    }
    let file: Manifest = serde_json::from_str(input).map_err(|_| INVALID_MAP)?;
    if file.workers.len() > WORKER_LIMIT {
        return Err(INVALID_MAP);
    }
    if file.run_id.trim().is_empty()
        || file.run_id != snapshot.run_id
        || file.run_id != snapshot.engine.run_id
    {
        return Err("현재 실행과 작업자 매핑의 실행 ID가 다릅니다.");
    }
    let mut workers = HashMap::new();
    let mut pids = HashSet::new();
    for Worker(mut row) in file.workers {
        let (Some(Scalar::Str(id)), Some(Scalar::Int(raw))) =
            (row.remove("attempt_id"), row.remove("pid"))
        else {
            return Err(INVALID_MAP);
        };
        let pid = i32::try_from(raw).map_err(|_| INVALID_MAP)?;
        if !row.is_empty() || pid <= 0 || !valid_id(&id, Kind::Attempt) {
            return Err(INVALID_MAP);
        }
        if !pids.insert(pid) || workers.insert(id, pid).is_some() {
            return Err(AMBIGUOUS);
        }
    }
    Ok(workers)
}

pub(super) fn valid_id(id: &str, kind: Kind) -> bool {
    id.len() <= 21 && ids::parse_id(id, Some(kind)).is_ok()
}

struct Pin {
    attempt: String,
    card: String,
    pid: i32,
    process: Option<platform::Process>,
}

/// A bounded, session-local set of process identities. A failed read never
/// returns a previous measurement or reopens a pinned numeric PID.
#[derive(Default)]
pub struct AttemptMap {
    run: String,
    pins: Vec<Pin>,
}

impl AttemptMap {
    /// Sample only the intersection of the supplied manifest and current
    /// running local attempts. The caller clears the display on any error.
    /// No I/O on application files or worker control.
    pub fn sample(
        &mut self,
        snapshot: &Snapshot,
        input: &str,
    ) -> Result<Vec<AgentMemory>, &'static str> {
        let workers = manifest(snapshot, input)?;
        let mut places = snapshot
            .places
            .iter()
            .filter(|p| matches!(p.place.as_str(), "local" | "mac"));
        let local = places.next();
        if places.next().is_some() {
            return Err(AMBIGUOUS);
        }
        let Some(local) = local.filter(|p| p.kind == p.place) else {
            return Ok(vec![]);
        };
        if snapshot.engine.state == orch_contract::EngineState::Offline {
            return Ok(vec![]);
        }
        let mut attempts = HashSet::new();
        let mut cards = HashSet::new();
        let mut matches = Vec::new();
        for card in &snapshot.cards {
            let Some(id) = card.attempt_id.as_deref() else {
                continue;
            };
            let Some(&pid) = workers.get(id) else {
                continue;
            };
            if !attempts.insert(id) {
                return Err(AMBIGUOUS);
            }
            if card.state != CardState::Running
                || card.place.as_deref() != Some(local.place.as_str())
            {
                continue;
            }
            if !valid_id(&card.card_id, Kind::Card)
                || !cards.insert(&card.card_id)
                || (self.run == snapshot.run_id
                    && self
                        .pins
                        .iter()
                        .any(|p| p.attempt == id && p.card != card.card_id))
            {
                return Err(AMBIGUOUS);
            }
            let model = card.model.as_ref().map_or("—", |m| agent_code(&m.harness));
            matches.push((id, pid, &card.card_id, model));
        }
        if snapshot
            .cards
            .iter()
            .filter(|c| cards.contains(&c.card_id))
            .count()
            != cards.len()
        {
            return Err(AMBIGUOUS);
        }

        // Validate the whole file and join before touching any process. Keep
        // prior pins through missed updates and PID rotations within this run.
        if self.run != snapshot.run_id {
            self.pins.clear();
            self.run.clone_from(&snapshot.run_id);
        }
        let mut active = Vec::with_capacity(matches.len());
        let mut labels = Vec::with_capacity(matches.len());
        for (id, pid, card, model) in matches {
            let pin = match self
                .pins
                .iter()
                .position(|p| p.attempt == id && p.pid == pid)
            {
                Some(i) => self.pins.swap_remove(i),
                None => Pin {
                    attempt: id.to_owned(),
                    card: card.clone(),
                    pid,
                    process: platform::Process::open(pid),
                },
            };
            labels.push(worker_label(model, card, id));
            active.push(pin);
        }
        let readings = tree_samples(
            labels
                .into_iter()
                .zip(active.iter().map(|pin| pin.process.as_ref())),
        );
        let spare = WORKER_LIMIT - active.len();
        active.extend(self.pins.drain(..).take(spare));
        self.pins = active;
        Ok(readings)
    }
}

// The parallel test runner starts and retires threads while /proc is being
// walked. Pin a dedicated, ready child with a stable tree instead.
#[cfg(test)]
pub(super) struct TestWorker(std::process::Child);

#[cfg(test)]
impl TestWorker {
    pub(super) fn ready() -> Self {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};
        let mut worker = Self(
            Command::new("/bin/cat")
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        worker.0.stdin.as_mut().unwrap().write_all(b"x").unwrap();
        let mut ack = [0];
        worker
            .0
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ack)
            .unwrap();
        assert_eq!(&ack, b"x");
        worker
    }

    pub(super) fn pid(&self) -> u32 {
        self.0.id()
    }
}

#[cfg(test)]
impl Drop for TestWorker {
    fn drop(&mut self) {
        // wait closes the input pipe, so even a failed assertion reaps cat.
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_mock::MockEngine;
    use serde_json::json;

    fn running() -> Snapshot {
        MockEngine::load("home_running").unwrap().state().clone()
    }

    fn worker(pid: u32) -> String {
        json!({"run_id":"run-1","workers":[{"attempt_id":"A31","pid":pid}]}).to_string()
    }

    #[test]
    fn malformed_or_ambiguous_manifests_do_not_open_any_process() {
        let snap = running();
        let mut map = AttemptMap::default();
        for file in [
            r#"["run-1",[]]"#,
            r#"{"run_id":"run-1","workers":[],"unused":0}"#,
            r#"{"run_id":"run-1","run_id":"run-1","workers":[]}"#,
            r#"{"run_id":"other","workers":[]}"#,
            r#"{"run_id":"run-1","workers":[["A31",1]]}"#,
            r#"{"run_id":"run-1","workers":[{"attempt_id":"A31","pid":2,"pid":3}]}"#,
            r#"{"run_id":"run-1","workers":[{"attempt_id":"A31","pid":2,"label":"X"}]}"#,
            r#"{"run_id":"run-1","workers":[{"attempt_id":"A31","pid":1},{"attempt_id":"A34","pid":1}]}"#,
            r#"{"run_id":"run-1","workers":[{"attempt_id":"A31","pid":1},{"attempt_id":"A31","pid":2}]}"#,
            r#"{"run_id":"run-1","workers":[{"attempt_id":"C00031","pid":1}]}"#,
            r#"{"run_id":"run-1","workers":[{"attempt_id":"A31","pid":1.0}]}"#,
            &worker(0),
            &worker(u32::MAX),
            &" ".repeat(MAP_LIMIT + 1),
        ] {
            assert!(map.sample(&snap, file).is_err());
        }
        let many = (1..=WORKER_LIMIT + 1)
            .map(|i| json!({"attempt_id":format!("A{i}"),"pid":i}))
            .collect::<Vec<_>>();
        let file = json!({"run_id":"run-1","workers":many}).to_string();
        assert!(map.sample(&snap, &file).is_err());
        assert!(map.pins.is_empty());
    }

    #[test]
    fn joins_only_unambiguous_current_local_attempts_using_manager_ids() {
        let mut snap = running();
        let mut map = AttemptMap::default();
        let file = worker(i32::MAX as u32);
        let idx = snap
            .cards
            .iter()
            .position(|c| c.card_id == "C00012")
            .unwrap();
        let mut duplicate = snap.cards[idx].clone();
        duplicate.card_id = "C00099".into();
        snap.cards.push(duplicate);
        assert!(map.sample(&snap, &file).is_err());
        snap.cards.pop();
        snap.places[0].kind = "remote".into();
        assert!(map.sample(&snap, &file).unwrap().is_empty());
        snap.places[0].kind = "local".into();
        snap.cards[idx].place = Some("remote".into());
        assert!(map.sample(&snap, &file).unwrap().is_empty());
        snap.cards[idx].place = Some("local".into());
        snap.cards[idx].state = CardState::Merged;
        assert!(map.sample(&snap, &file).unwrap().is_empty());
        snap.cards[idx].state = CardState::Running;
        snap.cards[idx].card_id = "C00012\x1b".into();
        assert!(map.sample(&snap, &file).is_err());
        assert!(map.pins.is_empty());
        snap.cards[idx].card_id = "C00012".into();
        snap.cards[idx].model.as_mut().unwrap().harness = "codex".into();
        assert_eq!(
            map.sample(&snap, &file).unwrap(),
            [AgentMemory {
                label: "X·C00012·A31".into(),
                bytes: None
            }]
        );
        snap.cards[idx].attempt_id = Some("A99".into());
        assert!(map.sample(&snap, &file).unwrap().is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn pins_survive_stale_files_and_rotations_without_returning_stale_samples() {
        let snap = running();
        let mut map = AttemptMap::default();
        let child = TestWorker::ready();
        let current = worker(child.pid());
        let actual = map.sample(&snap, &current).unwrap();
        assert_eq!(actual[0].label, "C·C00012·A31");
        assert!(actual[0].bytes.is_some_and(|n| n > 0));
        // Model a PID becoming unreadable. Reopening the same number would
        // incorrectly pick up a process after its identity was lost.
        map.pins[0].process = None;
        assert!(map.sample(&snap, "{}").is_err());
        assert!(
            map.sample(&snap, r#"{"run_id":"run-1","workers":[]}"#)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            map.sample(&snap, &worker(i32::MAX as u32)).unwrap()[0].bytes,
            None
        );
        assert_eq!(map.sample(&snap, &current).unwrap()[0].bytes, None);
        let mut new_run = snap;
        new_run.run_id = "run-2".into();
        new_run.engine.run_id = "run-2".into();
        assert!(map.sample(&new_run, &current).is_err());
        let fresh = map
            .sample(&new_run, &current.replace("run-1", "run-2"))
            .unwrap();
        assert!(fresh[0].bytes.is_some_and(|n| n > 0));
    }

    #[test]
    fn only_explicit_distinct_targets_are_registered() {
        let mut agents = LocalAgents::default();
        for spec in [
            "",
            "=12",
            "A=0",
            "A=-1",
            "X=+9",
            "X=2147483648",
            "C\x1b=42",
            "A=B=12",
            "A=9,8",
            "A B=2",
            "1234567890123=2",
        ] {
            assert!(agents.add(spec).is_err());
        }
        assert!(agents.is_empty());
        assert!(agents.sample().is_empty());
        agents.add("X1=2147483647").unwrap();
        assert!(agents.add("x1=2").is_err());
        assert!(agents.add("C2=2147483647").is_err());
        assert_eq!(
            agents.sample(),
            [AgentMemory {
                label: "X1".into(),
                bytes: None
            }]
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn reads_a_live_child_then_discards_its_measurement_after_exit() {
        let child = TestWorker::ready();
        let mut agents = LocalAgents::default();
        // A missing root must not shift the next tree onto its label.
        agents.add("missing=2147483647").unwrap();
        agents.add(&format!("probe={}", child.pid())).unwrap();
        for _ in 0..2 {
            let sample = agents.sample();
            assert_eq!(sample[0].label, "missing");
            assert_eq!(sample[0].bytes, None);
            assert_eq!(sample[1].label, "probe");
            assert!(sample[1].bytes.is_some_and(|n| n > 0));
        }
        drop(child);
        assert_eq!(agents.sample()[1].bytes, None);
    }
}
