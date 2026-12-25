//! Keeps the Mac from idle sleep while something goes on without a person (DESIGN.md §2.1):
//! work that runs, and cards and goals that the manager takes on by itself. Once only people
//! can go on, it may sleep.

use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use orch_store::read::{self, CardFilter};
use orch_store::{Connection, StoreError, routes};

use super::stall;

/// Seconds until the program is tried again after it did not start or ended early.
const RETRY_S: f64 = 60.0;

/// Seconds between two looks at the cards; the idle sleep of a Mac takes at least a minute.
pub(super) const LOOK_S: f64 = 5.0;

/// What keeps the computer awake. A trait so that tests start no program.
pub trait KeepAwake {
    /// Hold it awake from now on, or let it sleep.
    fn keep(&mut self, awake: bool, now: f64);
}

/// `caffeinate -i -w <this process>`: it prevents only the idle sleep, and ends with the
/// manager even when that is killed.
pub struct Caffeinate {
    program: PathBuf,
    child: Option<Child>,
    not_before: f64,
}

impl Default for Caffeinate {
    fn default() -> Self {
        Self::at("caffeinate".into())
    }
}

impl Caffeinate {
    fn at(program: PathBuf) -> Self {
        Self {
            program,
            child: None,
            not_before: 0.0,
        }
    }

    fn release(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl KeepAwake for Caffeinate {
    fn keep(&mut self, awake: bool, now: f64) {
        if !awake {
            return self.release();
        }
        if let Some(child) = &mut self.child {
            if matches!(child.try_wait(), Ok(None)) {
                return;
            }
            self.child = None;
            self.not_before = now + RETRY_S;
        }
        if now < self.not_before {
            return;
        }
        // Ctrl+C in the manager's terminal is not for it.
        self.child = Command::new(&self.program)
            .args(["-i", "-w", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .ok();
        if self.child.is_none() {
            self.not_before = now + RETRY_S;
        }
    }
}

impl Drop for Caffeinate {
    fn drop(&mut self) {
        self.release();
    }
}

/// Whether a card of `repo` goes on without a person, now or once a delay is over.
///
/// # Errors
/// A database failure.
pub(super) fn cards_go_on(conn: &Connection, repo: &str, now: f64) -> Result<bool, StoreError> {
    let filter = CardFilter {
        repo_id: Some(repo),
        ..CardFilter::default()
    };
    let limits = routes::unavailable(conn, now)?;
    // A route that rests after infra failures is tried again by itself, as one is after a reset.
    let limit_ends =
        !limits.exhausted.is_empty() || !limits.models.is_empty() || limits.next_try().is_some();
    let stalls = stall::stalls(conn, now)?;
    Ok(read::list_cards(conn, filter)?
        .iter()
        .filter_map(|card| stalls.get(&card.id))
        .any(|stalled| stalled.why.goes_on(limit_ends)))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};

    use super::*;

    type Test<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn the_program_runs_while_it_is_needed_and_is_tried_again_after_a_minute() -> Test {
        let tmp = tempfile::tempdir()?;
        let (program, log) = (tmp.path().join("caffeinate"), tmp.path().join("log"));
        let mut awake = Caffeinate::at(program.clone());
        awake.keep(true, 100.0);
        assert!(awake.child.is_none(), "it is not there");

        let script = format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nexec sleep 60\n",
            log.display()
        );
        fs::write(&program, script)?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
        awake.keep(true, 159.0);
        assert!(awake.child.is_none(), "the minute is not over");
        awake.keep(true, 160.0);
        let first = awake.child.as_ref().ok_or("not started")?.id();
        let wanted = format!("-i -w {}\n", std::process::id());
        let started = Instant::now();
        while fs::read_to_string(&log).unwrap_or_default() != wanted {
            assert!(started.elapsed() < Duration::from_secs(20), "it never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        awake.keep(true, 161.0);
        assert_eq!(awake.child.as_ref().map(Child::id), Some(first));

        awake.keep(false, 162.0);
        assert!(awake.child.is_none());
        // Needed again: no failure went before, so it starts at once.
        awake.keep(true, 163.0);
        assert!(awake.child.is_some());
        Ok(())
    }
}
