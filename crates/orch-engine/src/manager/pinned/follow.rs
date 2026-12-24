//! Following the person's CLI (§4.7, cliver.py): a newer one on PATH that passes the free
//! checks becomes the manager's, and one that behaves differently is turned away again. A run
//! that is on keeps the copy it was started with. [`follow`] runs CLIs and copies them, so it
//! belongs beside the manager's steps; the rest only edits the pin state.

use std::fs::{File, TryLockError};
use std::time::SystemTime;

use orch_harness::Capability;

use super::{
    BTreeSet, MetadataExt as _, NoPin, Path, Staged, StatePaths, Value, current, in_range, json,
    kept, lacks, locked, mtime_ns, named, options, pin_tested, read_state, refused, save_state,
    utc_now, version, version_of,
};

/// The ended runs during which a version followed by itself is watched.
const WATCHED: i64 = 3;
/// The cards that must show the same sign before a version past that is turned away.
const CARDS: usize = 2;
/// A copy that was left half made is removed after a day.
const STALE_S: u64 = 86_400;

/// What one look at the CLI on PATH came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Followed {
    /// The same file as at the last look, or one that cannot be checked now.
    Nothing,
    /// It is the version in use, or an older one.
    Same,
    /// Another version is in use from now on.
    Now { from: Option<String>, to: String },
    /// A newer version that is not taken: the flags it lost, none when it was turned away
    /// before.
    Refused {
        version: String,
        lost: Vec<String>,
        keeps: String,
    },
    /// There is no copy to run and none can be made of the installed version.
    Stopped { installed: Option<String> },
}

/// What a run that ended badly does to the version it ran.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum After {
    /// It stays, and what the run turned off stays off.
    Nothing,
    /// Another version runs next, or it takes another card to tell: what the run turned off
    /// comes back.
    Again,
    /// The version before it is in use again.
    Back { to: String },
    /// There is no version to go back to: it is not run any more.
    Stopped,
}

/// Look at the CLI `found` on PATH, and follow it when the free checks pass.
#[must_use]
pub fn follow(paths: &StatePaths, cap: &Capability, found: Option<&Path>) -> Followed {
    let (harness, tested) = (cap.harness, cap.tested_versions);
    let dir = paths.root.join("cli").join(harness);
    remove_stale(&dir);
    // One that cannot be removed now is tried again at the next look.
    let _ = remove_left(&dir, harness);
    if current(paths, harness, tested).is_ok() {
        let judged = found.map(|found| judge(paths, cap, found));
        return judged.and_then(Result::ok).unwrap_or(Followed::Nothing);
    }
    let was = read_state(&dir, harness)
        .ok()
        .and_then(|s| s["current"].as_str().map(str::to_owned));
    let (flags, env) = (cap.required_flags, cap.autoupdate_env);
    let pinned = found
        .ok_or(NoPin::Unusable)
        .and_then(|found| pin_tested(paths, harness, tested, flags, env, found));
    match pinned {
        Ok(to) if was.as_ref() == Some(&to) => Followed::Same,
        Ok(to) => Followed::Now { from: was, to },
        Err(NoPin::Untested(installed)) => Followed::Stopped {
            installed: Some(installed),
        },
        Err(_) => Followed::Stopped { installed: None },
    }
}

/// Compare the CLI `found` with the usable copy in use.
fn judge(paths: &StatePaths, cap: &Capability, found: &Path) -> Result<Followed, NoPin> {
    let (harness, tested, env) = (cap.harness, cap.tested_versions, cap.autoupdate_env);
    let dir = paths.root.join("cli").join(harness);
    let real = found.canonicalize().map_err(|_| NoPin::Io)?;
    let meta = real.metadata().map_err(|_| NoPin::Io)?;
    // What this build expects of a CLI belongs to it: an orch update looks again.
    let seen = json!({
        "path": real.to_str(), "dev": meta.dev(), "ino": meta.ino(), "size": meta.len(),
        "mtime_ns": mtime_ns(&meta), "capability": [tested, cap.required_flags],
    });
    let state = read_state(&dir, harness)?;
    if state["seen"] == seen {
        return Ok(Followed::Nothing);
    }
    let in_use = state["current"].as_str().ok_or(NoPin::Io)?.to_owned();
    let new = version_of(found, env).ok_or(NoPin::Unusable)?;
    let judged = |answer| {
        let _lock = locked(&dir)?;
        let mut state = read_state(&dir, harness)?;
        state["seen"] = seen.clone();
        save_state(&dir, &state)?;
        Ok(answer)
    };
    if version::parse_version(&new) <= version::parse_version(&in_use) {
        return judged(Followed::Same);
    }
    let refuse = |lost| {
        judged(Followed::Refused {
            version: new.clone(),
            lost,
            keeps: in_use.clone(),
        })
    };
    if refused(&state, &new, tested) {
        return refuse(Vec::new());
    }
    let staged = Staged::new(&dir, &real, named(found, harness)?, &new, env)?;
    let takes = options(&staged.exe(), harness, env).ok_or(NoPin::Unusable)?;
    let mut lost: BTreeSet<String> = lacks(Some(&takes), cap.required_flags)
        .into_iter()
        .collect();
    let how = if in_range(&new, tested) {
        "code_range"
    } else {
        // One this build was not tested with keeps every flag of the copy in use. A copy made
        // before its flags were noted is asked for them.
        let noted = serde_json::from_value(state["versions"][&in_use]["flags"].clone()).ok();
        let had: Option<BTreeSet<String>> = noted.or_else(|| {
            let exe = kept(paths, harness, tested, &state, &in_use).ok()?;
            options(&exe, harness, env)
        });
        let had = had.ok_or(NoPin::Unusable)?;
        lost.extend(had.difference(&takes).cloned());
        "auto_free_check"
    };
    if !lost.is_empty() {
        return refuse(lost.into_iter().collect());
    }
    let _lock = locked(&dir)?;
    let mut state = read_state(&dir, harness)?;
    if state["current"] != *in_use {
        return Ok(Followed::Nothing);
    }
    staged.keep(&dir, &mut state, &new, &real, how, Some(takes))?;
    state["previous"] = json!(in_use);
    state["current"] = json!(new);
    state["seen"] = seen;
    prune(&dir, &mut state);
    save_state(&dir, &state)?;
    Ok(Followed::Now {
        from: Some(in_use),
        to: new,
    })
}

/// Drop every copy but the one in use and the one to go back to. One that a run still has
/// ([`super::hold`]) goes at a later look ([`remove_left`]). What is known of a version that was
/// turned away stays.
fn prune(dir: &Path, state: &mut Value) {
    let stay = [state["current"].clone(), state["previous"].clone()];
    let Some(versions) = state["versions"].as_object_mut() else {
        return;
    };
    versions.retain(|v, entry| {
        if stay.iter().any(|kept| kept == v) {
            return true;
        }
        if version::parse_version(v).is_some_and(|parsed| version::version_text(parsed) == *v) {
            let copy = entry["exe"].as_str().and_then(|exe| File::open(exe).ok());
            let runs = copy.as_ref().map(File::try_lock);
            if matches!(runs, Some(Err(TryLockError::WouldBlock))) {
                return true;
            }
            let _ = std::fs::remove_dir_all(dir.join(v));
        }
        !entry["rejected"].is_null()
    });
}

/// Remove the copies that a run still had when their version was left.
fn remove_left(dir: &Path, harness: &str) -> Result<(), NoPin> {
    let left = |state: &Value| {
        let stay = [state["current"].as_str(), state["previous"].as_str()];
        let mut known = state["versions"].as_object().into_iter().flatten();
        stay[0].is_some()
            && known.any(|(v, _)| !stay.contains(&Some(v.as_str())) && dir.join(v).exists())
    };
    if !left(&read_state(dir, harness)?) {
        return Ok(());
    }
    let _lock = locked(dir)?;
    let mut state = read_state(dir, harness)?;
    if left(&state) {
        prune(dir, &mut state);
        save_state(dir, &state)?;
    }
    Ok(())
}

fn remove_stale(dir: &Path) {
    let old = |path: &Path| {
        let changed = path.symlink_metadata().and_then(|m| m.modified()).ok();
        changed
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .is_some_and(|age| age.as_secs() > STALE_S)
    };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let stage = entry.file_name().to_string_lossy().starts_with(".stage-");
        if stage && old(&entry.path()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn watched(entry: &Value) -> bool {
    entry["how"] == "auto_free_check" && entry["attempts"].as_i64().unwrap_or(0) < WATCHED
}

/// A run of `version` ended without the CLI being at fault: it counts toward the time a
/// version followed by itself is watched.
pub fn ran(paths: &StatePaths, harness: &str, version: &str) {
    let dir = paths.root.join("cli").join(harness);
    let count = || {
        let counts = |state: &Value| {
            let entry = &state["versions"][version];
            entry.is_object() && (watched(entry) || !entry["stopped"].is_null())
        };
        if !counts(&read_state(&dir, harness)?) {
            return Ok(());
        }
        let _lock = locked(&dir)?;
        let mut state = read_state(&dir, harness)?;
        if counts(&state) {
            let entry = &mut state["versions"][version];
            entry["attempts"] = json!(entry["attempts"].as_i64().unwrap_or(0) + 1);
            entry["stopped"] = Value::Null;
            save_state(&dir, &state)?;
        }
        Ok::<_, NoPin>(())
    };
    // One that is not counted keeps the version watched a little longer.
    let _ = count();
}

/// A run of `version` on `card` ended because the CLI did not do what it was launched for.
/// `sign`: what it did can only come from its version. The rest may be the machine's or the
/// run's own doing, and turns no version away.
#[must_use]
pub fn drifted(
    paths: &StatePaths,
    harness: &str,
    tested: &str,
    version: &str,
    card: &str,
    sign: bool,
) -> After {
    let dir = paths.root.join("cli").join(harness);
    let decide = || {
        let _lock = locked(&dir)?;
        let mut state = read_state(&dir, harness)?;
        if state["current"] != *version {
            // It ended after another version was taken. One that shows a sign is no version to
            // go back to either.
            if sign && state["previous"] == *version {
                state["previous"] = Value::Null;
                save_state(&dir, &state)?;
            }
            return Ok(After::Again);
        }
        let previous = state["previous"].as_str().map(str::to_owned);
        let previous = previous.filter(|v| kept(paths, harness, tested, &state, v).is_ok());
        let entry = &mut state["versions"][version];
        let on_watch = watched(entry);
        if sign && !on_watch {
            let cards = &mut entry["drift_cards"]["version"];
            let mut seen: Vec<String> = serde_json::from_value(cards.clone()).unwrap_or_default();
            if !seen.iter().any(|c| c == card) {
                seen.push(card.to_owned());
            }
            *cards = json!(seen);
            if seen.len() < CARDS {
                save_state(&dir, &state)?;
                return Ok(After::Again);
            }
        }
        let Some(to) = previous else {
            if !sign {
                return Ok(After::Nothing);
            }
            entry["stopped"] = json!({"why": "drift", "at": utc_now()});
            save_state(&dir, &state)?;
            return Ok(After::Stopped);
        };
        if sign {
            entry["rejected"] = json!("drift");
            entry["rejected_in_range"] = json!(in_range(version, tested));
            // The file on PATH is judged again, so that the person hears of it.
            state["seen"] = Value::Null;
        } else if !on_watch {
            return Ok(After::Nothing);
        }
        state["current"] = json!(to);
        state["previous"] = Value::Null;
        prune(&dir, &mut state);
        save_state(&dir, &state)?;
        Ok::<_, NoPin>(After::Back { to })
    };
    decide().unwrap_or(After::Nothing)
}

/// The vendor turned `version` away and wants a newer one.
#[must_use]
pub fn outdated(paths: &StatePaths, harness: &str, version: &str) -> After {
    let dir = paths.root.join("cli").join(harness);
    let stop = || {
        let _lock = locked(&dir)?;
        let mut state = read_state(&dir, harness)?;
        if state["current"] != *version {
            return Ok(After::Again);
        }
        state["versions"][version]["stopped"] = json!({"why": "upgrade", "at": utc_now()});
        save_state(&dir, &state)?;
        Ok::<_, NoPin>(After::Stopped)
    };
    stop().unwrap_or(After::Nothing)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    use std::path::PathBuf;

    use orch_harness::{AuthCheckPoint, AuthConcurrency};

    use super::*;

    const HELP: &str = "  -p, --print      Print\n  --model <name>   A model";
    pub(crate) const CAP: Capability = Capability {
        harness: "fake",
        auth_check_point: AuthCheckPoint::InitEvent,
        auth_concurrency: AuthConcurrency::Shared,
        credential_delivery: "none",
        serving_model_visible: false,
        limit_signals: &[],
        commander_tool_lock: "none",
        halts_without_sandbox: None,
        cache_ttl_s: None,
        catalog_cmd: None,
        tested_versions: ">=1.2,<1.3",
        required_flags: &["-p"],
        autoupdate_env: &[],
        workspace_rule_names: &[],
        workspace_rule_root_names: &[],
        text_chunks: false,
    };

    /// A state directory and a CLI on PATH that counts how often it is asked.
    struct Place {
        _dir: tempfile::TempDir,
        paths: StatePaths,
        found: PathBuf,
        asked: PathBuf,
    }

    impl Place {
        fn new() -> Self {
            let dir = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap();
            let base = dir.path().canonicalize().unwrap();
            fs::DirBuilder::new()
                .mode(0o700)
                .create(base.join("cli"))
                .unwrap();
            Self {
                paths: StatePaths::new(&base),
                found: base.join("fake"),
                asked: base.join("asked"),
                _dir: dir,
            }
        }

        /// A shell writes it (see the tests of the parent module).
        fn install(&self, version: &str, help: &str) {
            let asked = self.asked.display();
            let text = format!(
                "#!/bin/sh\necho x >> '{asked}'\nif [ \"$1\" = --help ]; then\ncat <<'E'\n{help}\nE\nelse echo {version}; fi\n"
            );
            let _ = fs::remove_file(&self.found);
            let status = std::process::Command::new("sh")
                .args(["-c", r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#, "sh"])
                .arg(text)
                .arg(&self.found)
                .status();
            assert!(status.unwrap().success());
        }

        fn follow(&self) -> Followed {
            follow(&self.paths, &CAP, Some(&self.found))
        }

        fn drift(&self, version: &str, card: &str, sign: bool) -> After {
            drifted(
                &self.paths,
                "fake",
                CAP.tested_versions,
                version,
                card,
                sign,
            )
        }

        fn state(&self) -> Value {
            read_state(&self.paths.root.join("cli/fake"), "fake").unwrap()
        }

        fn in_use(&self) -> Option<PathBuf> {
            current(&self.paths, "fake", CAP.tested_versions).ok()
        }

        /// 1.2.0 was followed by 1.4.0, which this build was not tested with.
        fn followed() -> Self {
            let place = Self::new();
            place.install("1.2.0", HELP);
            place.follow();
            place.install("1.4.0", &format!("{HELP}\n  --new   One more"));
            assert_eq!(place.follow(), now(Some("1.2.0"), "1.4.0"));
            place
        }
    }

    fn now(from: Option<&str>, to: &str) -> Followed {
        Followed::Now {
            from: from.map(str::to_owned),
            to: to.to_owned(),
        }
    }

    fn back(to: &str) -> After {
        After::Back { to: to.to_owned() }
    }

    #[test]
    fn a_newer_cli_is_followed_once_the_free_checks_pass() {
        let place = Place::new();
        assert_eq!(
            place.follow(),
            Followed::Stopped { installed: None },
            "nothing is installed"
        );
        place.install("1.2.0", HELP);
        assert_eq!(place.follow(), now(None, "1.2.0"));
        assert_eq!(place.follow(), Followed::Same);
        let asked = fs::read(&place.asked).unwrap();
        assert_eq!(place.follow(), Followed::Nothing);
        assert_eq!(fs::read(&place.asked).unwrap(), asked, "one look is enough");

        place.install("1.4.0", &format!("{HELP}\n  --new   One more"));
        assert_eq!(place.follow(), now(Some("1.2.0"), "1.4.0"));
        let cli = place.paths.root.join("cli/fake");
        assert_eq!(place.in_use(), Some(cli.join("1.4.0/fake")));
        // The one before stays for going back; one before that goes.
        assert!(cli.join("1.2.0/fake").exists());
        place.install("1.5.0", &format!("{HELP}\n  --new   One more"));
        assert_eq!(place.follow(), now(Some("1.4.0"), "1.5.0"));
        assert!(!cli.join("1.2.0").exists() && cli.join("1.4.0/fake").exists());

        place.install("1.4.9", HELP);
        assert_eq!(
            place.follow(),
            Followed::Same,
            "an older one is not followed"
        );
    }

    #[test]
    fn a_cli_that_lost_a_flag_is_not_taken() {
        let place = Place::new();
        place.install("1.2.0", HELP);
        place.follow();
        place.install("1.4.0", "  -p, --print      Print");
        let refused = Followed::Refused {
            version: "1.4.0".into(),
            lost: vec!["--model".into()],
            keeps: "1.2.0".into(),
        };
        assert_eq!(place.follow(), refused);
        assert_eq!(place.follow(), Followed::Nothing, "it is told once");
        assert!(place.in_use().unwrap().ends_with("1.2.0/fake"));
        // Among the tested versions only what orch needs counts.
        place.install("1.2.5", "  -p, --print      Print");
        assert_eq!(place.follow(), now(Some("1.2.0"), "1.2.5"));
    }

    #[test]
    fn a_watched_version_that_drifts_is_turned_away() {
        let place = Place::followed();
        assert_eq!(place.drift("1.4.0", "C1", true), back("1.2.0"));
        assert!(place.in_use().unwrap().ends_with("1.2.0/fake"));
        // A run of it that ends later changes nothing more.
        assert_eq!(place.drift("1.4.0", "C2", true), After::Again);
        assert_eq!(
            place.follow(),
            Followed::Refused {
                version: "1.4.0".into(),
                lost: Vec::new(),
                keeps: "1.2.0".into(),
            }
        );
        // An orch that was tested with it takes it again.
        let tested = Capability {
            tested_versions: ">=1.2,<1.5",
            ..CAP
        };
        assert_eq!(
            follow(&place.paths, &tested, Some(&place.found)),
            now(Some("1.2.0"), "1.4.0")
        );
    }

    /// §4.7: a run keeps its copy to its end, also when that version is turned away meanwhile.
    #[test]
    fn a_copy_that_a_run_still_has_goes_at_a_later_look() {
        let place = Place::followed();
        let left = place.in_use().unwrap();
        let run = super::super::hold(&left).unwrap();
        assert_eq!(place.drift("1.4.0", "C1", true), back("1.2.0"));
        assert!(left.exists());
        assert!(matches!(place.follow(), Followed::Refused { .. }));
        assert!(left.exists());
        drop(run);
        // A process another test starts right now can have it open a moment longer.
        for _ in 0..100 {
            assert_eq!(place.follow(), Followed::Nothing);
            if !left.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!left.exists());
        assert_eq!(place.state()["versions"]["1.4.0"]["rejected"], "drift");
        assert!(place.in_use().unwrap().ends_with("1.2.0/fake"));
    }

    #[test]
    fn a_drift_that_may_be_the_machines_turns_no_version_away() {
        let place = Place::followed();
        assert_eq!(place.drift("1.4.0", "C1", false), back("1.2.0"));
        assert!(place.state()["versions"]["1.4.0"].is_null());
        // The same file is not followed again until it changes.
        assert_eq!(place.follow(), Followed::Nothing);
        assert_eq!(place.drift("1.2.0", "C1", false), After::Nothing);
    }

    #[test]
    fn after_three_runs_two_cards_have_to_show_it() {
        let place = Place::followed();
        for _ in 0..WATCHED {
            ran(&place.paths, "fake", "1.4.0");
        }
        ran(&place.paths, "fake", "1.4.0");
        assert_eq!(place.state()["versions"]["1.4.0"]["attempts"], WATCHED);
        assert_eq!(place.drift("1.4.0", "C1", false), After::Nothing);
        assert_eq!(place.drift("1.4.0", "C1", true), After::Again);
        assert_eq!(place.drift("1.4.0", "C1", true), After::Again);
        assert_eq!(place.drift("1.4.0", "C2", true), back("1.2.0"));
    }

    #[test]
    fn a_version_with_nothing_to_go_back_to_stops_until_there_is_another() {
        let place = Place::new();
        place.install("1.2.0", HELP);
        place.follow();
        assert_eq!(place.drift("1.2.0", "C1", true), After::Again);
        assert_eq!(place.drift("1.2.0", "C2", true), After::Stopped);
        assert_eq!(place.in_use(), None);
        let stopped = Followed::Stopped {
            installed: Some("1.2.0".into()),
        };
        assert_eq!(place.follow(), stopped);
        place.install("1.2.1", HELP);
        assert_eq!(place.follow(), now(Some("1.2.0"), "1.2.1"));
    }

    #[test]
    fn a_version_the_vendor_dropped_waits_for_a_newer_one() {
        let place = Place::followed();
        assert_eq!(outdated(&place.paths, "fake", "1.4.0"), After::Stopped);
        // Going back to 1.2.0 would not help.
        assert!(matches!(place.follow(), Followed::Stopped { .. }));
        assert_eq!(place.in_use(), None);
        // It has to keep what the dropped one had (§4.7).
        place.install("1.6.0", HELP);
        assert!(matches!(place.follow(), Followed::Stopped { .. }));
        place.install("1.6.1", &format!("{HELP}\n  --new   One more"));
        assert_eq!(place.follow(), now(Some("1.4.0"), "1.6.1"));
        assert_eq!(outdated(&place.paths, "fake", "1.4.0"), After::Again);
    }
}
