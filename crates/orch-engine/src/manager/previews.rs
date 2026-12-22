//! The M1 preview (DESIGN.md §25.5): a folder a person can try the first milestone in, and the
//! command to do it. It is made from the commit the proofs passed on, once a passing bundle,
//! so what a person added to it stays. orch never runs the command.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use orch_contract::{CommandSpec, Milestone, ProofKind, ProofStep};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, read};
use serde::{Deserialize, Serialize};

use super::engine::{Error, Result};
use super::prompt;
use crate::gitops::Canonical;
use crate::phase0::gate;
use crate::phase0::proof::{ProofSelector, load_bundle, m1_preview_ready};
use crate::state::StatePaths;

/// What is remembered of a preview that was made.
#[derive(Serialize, Deserialize)]
pub(crate) struct Preview {
    pub(crate) bundle_id: String,
    pub(crate) run: CommandSpec,
    pub(crate) created_at: f64,
}

const BLOCKED: Error = Error::Invalid("the preview folder cannot be written");

fn key(goal_id: &str) -> String {
    format!("goal:{goal_id}:m1_preview")
}

/// The preview of a goal, while the latest M1 proofs still pass.
pub(crate) fn published(
    conn: &Connection,
    goal_id: &str,
) -> std::result::Result<Option<Preview>, StoreError> {
    let Some(stored) = read::kv_get(conn, &key(goal_id))? else {
        return Ok(None);
    };
    if !m1_preview_ready(conn, goal_id)? {
        return Ok(None);
    }
    Ok(serde_json::from_value(stored).ok())
}

/// Make the folder of a goal whose M1 proofs passed, unless it was made from them already.
/// Returns whether it was made now.
pub(super) fn publish(
    conn: &mut Connection,
    git: &Canonical,
    paths: &StatePaths,
    goal_id: &str,
    now: f64,
) -> Result<bool> {
    if !m1_preview_ready(conn, goal_id)? {
        return Ok(false);
    }
    let Some(bundle) = load_bundle(conn, ProofSelector::Goal(goal_id, Some(Milestone::M1)))? else {
        return Ok(false);
    };
    if published(conn, goal_id)?.is_some_and(|p| p.bundle_id == bundle.bundle_id) {
        return Ok(false);
    }
    let steps = gate::steps(conn, goal_id)?;
    let Some(step) = tried(&steps) else {
        return Ok(false);
    };
    let previews = paths.root.join("previews");
    match fs::DirBuilder::new().mode(0o700).create(&previews) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(BLOCKED),
        _ => {}
    }
    let folder = previews.join(goal_id);
    match fs::remove_dir_all(&folder) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(BLOCKED),
        _ => {}
    }
    git.materialize(&bundle.sha, &folder, "main", None)?;
    let preview = Preview {
        bundle_id: bundle.bundle_id,
        run: command_in(&folder, step),
        created_at: bundle.created_at,
    };
    let value =
        serde_json::to_value(&preview).map_err(|_| Error::Invalid("cannot record the preview"))?;
    orch_store::write(conn, |tx| kv_set(tx, &key(goal_id), &value, now))?;
    Ok(true)
}

/// The command to try M1 with: a success path that needs no input, when there is one.
fn tried(steps: &[(Milestone, Vec<ProofStep>)]) -> Option<&ProofStep> {
    steps
        .iter()
        .filter(|(milestone, _)| *milestone == Milestone::M1)
        .flat_map(|(_, steps)| steps)
        .filter(|s| s.kind == ProofKind::CliTranscript && s.command.is_some())
        .min_by_key(|s| (!s.required, s.stdin.is_some()))
}

/// The command of `step` as run in `folder`. `display` is what a person pastes into a shell.
fn command_in(folder: &Path, step: &ProofStep) -> CommandSpec {
    let mut run = step.command.clone().expect("a tried step has a command");
    let cwd = if run.cwd == "." {
        folder.to_path_buf()
    } else {
        folder.join(&run.cwd)
    };
    run.cwd = cwd.display().to_string();
    let quoted = |text: &str| prompt::command(&[text.to_owned()]);
    let env: String = run
        .env
        .iter()
        .map(|v| format!("{}={} ", v.name, quoted(&v.value)))
        .collect();
    run.display = format!(
        "cd {} && {env}{}",
        quoted(&run.cwd),
        prompt::command(&run.argv)
    );
    run
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_pasted_command_survives_spaces_in_the_folder_and_the_arguments() {
        let step: ProofStep = serde_json::from_value(json!({
            "proof_id": "p1", "kind": "cli_transcript", "path": "success", "area": null,
            "command": {
                "argv": ["python3", "-m", "notes", "it's two words"], "cwd": ".",
                "env": [{"name": "PYTHONPATH", "value": "src:."}], "timeout_s": 60,
                "display": "python -m notes",
            },
            "route": null, "ui": [], "stdin": null, "transitions": [],
            "expect": {
                "http": [], "dom": [], "exit_code": 0, "stdout_contains": [],
                "metric_check": null, "limits": null,
            },
            "required": true,
        }))
        .unwrap();

        let run = command_in(Path::new("/a b/previews/G1"), &step);

        assert_eq!(run.cwd, "/a b/previews/G1");
        assert_eq!(
            run.display,
            "cd '/a b/previews/G1' && PYTHONPATH=src:. python3 -m notes \
             'it'\"'\"'s two words'"
        );
    }
}
