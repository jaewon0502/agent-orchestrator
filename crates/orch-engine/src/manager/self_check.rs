//! The check a worker runs by itself before it finishes (DESIGN.md §8.1): the rules about where
//! its card may make changes, by the code that decides about them afterwards. It names what is
//! broken and nothing more: what the later check looks for in the text stays with the manager.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use super::attempt::goal_inputs;
use super::cli::{Workspace, collect, is_rule_file};
use super::ports::Work;
use super::pytest_collect::{self, PytestCollect};
use super::turn::deadline;
use super::{nonexec, scope};
use crate::decisions::Decision;
use crate::gitops::{Canonical, Git, GitOptions, Run};
use crate::model::{CardKind, CardSpec};
use crate::pasted;

/// The hidden subcommand of the orch binary that calls [`run`].
pub const COMMAND: &str = "__check";
/// What it reads, beside the worktree.
pub(super) const FILE: &str = "check.json";

/// What the rules need to know of an attempt. The worker can read it, so it does not list the
/// folders that no link may point into: the rules name every link anyway.
#[derive(Serialize, Deserialize)]
struct Attempt {
    workdir: PathBuf,
    git: PathBuf,
    git_binary: PathBuf,
    /// The tree the change is held against, and the one the worktree was made of.
    trees: (String, String),
    rule_names: Vec<String>,
    root_rule_names: Vec<String>,
    packages: bool,
    kind: CardKind,
    owns_paths: Vec<String>,
    acceptance: Vec<String>,
    /// What the decision records in force forbid.
    forbidden: Vec<String>,
    collect: PytestCollect,
}

/// The command line for the worker in `workdir`. Without one it finishes unchecked, as the
/// check after its run is the one that counts. For agy there is none: one refused command
/// fails its whole turn, and its sandbox may refuse one that works outside the worktree.
pub(super) fn command(
    job: &Work<'_>,
    workspace: &Workspace,
    (workdir, seed, packages): (&Path, &str, bool),
) -> Option<String> {
    if job.offering.harness == "agy" {
        return None;
    }
    let orch = deadline::orch()?;
    let dir = deadline::reports(workdir)?;
    let spec = &job.card.spec;
    let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
    let criteria = spec.done_criteria.iter().chain(job.full_test);
    let start = job.git.ls_tree(job.start_tree).ok()?;
    let attempt = Attempt {
        workdir: workdir.to_owned(),
        git: job.git.path.clone(),
        git_binary: job.git.git.binary.clone(),
        trees: (job.start_tree.to_owned(), seed.to_owned()),
        rule_names: names(workspace.rule_names),
        root_rule_names: names(workspace.root_rule_names),
        packages,
        kind: spec.kind,
        owns_paths: spec.owns_paths.clone(),
        acceptance: goal_inputs(job.card, job.cards).0,
        forbidden: (job.decisions.iter())
            .flat_map(|d| d.forbid_paths.clone())
            .collect(),
        collect: pytest_collect::from_entries(job.git, &start, criteria).ok()?,
    };
    let file = dir.join(FILE);
    deadline::private_dir(&dir).ok()?;
    fs::write(&file, serde_json::to_vec(&attempt).ok()?).ok()?;
    let argv = [orch.to_str()?, COMMAND, file.to_str()?].map(str::to_owned);
    Some(pasted::join(&argv))
}

impl Attempt {
    /// The rules that the files in the worktree break now, each with the path. The files are
    /// read into a repository of its own, which only borrows from the manager's.
    fn broken(&self) -> Option<Vec<(&'static str, String)>> {
        // The shell of a Codex worker has no TMPDIR, and its sandbox closes the folder that the
        // system names instead. It leaves /tmp open.
        let dir = tempfile::tempdir().or_else(|_| tempfile::tempdir_in("/tmp"));
        let dir = dir.ok()?;
        let options = GitOptions {
            binary: Some(self.git_binary.clone()),
            ..GitOptions::default()
        };
        let git = Git::new(&dir.path().join("gitconfig"), options).ok()?;
        let format = Canonical::new(git.clone(), &self.git)
            .object_format()
            .ok()?;
        let own = dir.path().join("own.git");
        let format = format!("--object-format={}", format.name());
        let init = ["init", "--bare", "-q", &format, own.to_str()?];
        git.run(&init, &Run::default()).ok()?;
        let lender = format!("{}\n", self.git.join("objects").display());
        fs::write(own.join("objects/info/alternates"), lender).ok()?;
        let git = Canonical::new(git, &own);

        let hidden = |path: &OsStr| is_rule_file(path, &self.rule_names, &self.root_rule_names);
        let trees = (self.trees.0.as_str(), self.trees.1.as_str());
        let tree = collect(&git, &self.workdir, trees, &hidden, &[], self.packages).ok()?;
        let changes = git.changes::<&str>(trees.0, &tree, &[]).ok()?;
        let mut spec = CardSpec::new("", self.kind, "", "");
        spec.owns_paths.clone_from(&self.owns_paths);
        let decisions = [Decision::forbids(self.forbidden.clone())];
        let mut broken = nonexec::check(
            &git,
            &changes,
            &spec,
            &self.acceptance,
            &decisions,
            &self.collect,
            None,
        )
        .ok()?;
        let packages = nonexec::dependencies(&git, &changes).ok()?;
        broken.extend(packages.into_iter().map(|p| ("dependency_unmanaged", p)));
        Some(broken)
    }
}

/// `orch __check <file>`: one line for each rule that the files break, and 1 if there is any.
pub fn run(args: &[OsString]) -> ExitCode {
    let [file] = args else {
        return ExitCode::from(2);
    };
    let attempt = fs::read(file).ok();
    let attempt = attempt.and_then(|text| serde_json::from_slice::<Attempt>(&text).ok());
    let Some(broken) = attempt.and_then(|attempt| attempt.broken()) else {
        eprintln!("The check could not run. Finish without it.");
        return ExitCode::from(2);
    };
    for (rule, path) in &broken {
        println!("{}", line(rule, path));
    }
    if broken.is_empty() {
        println!("Every change is where this card may make one.");
        return ExitCode::SUCCESS;
    }
    ExitCode::FAILURE
}

/// The one line of one violation, whatever is in the name of the file.
fn line(rule: &str, path: &str) -> String {
    format!("{rule} {}", scope::shown(path).replace('\n', "\\n"))
}

#[cfg(test)]
mod tests {
    use super::line;

    #[test]
    fn a_name_with_a_line_break_makes_no_second_violation() {
        for end in ["\n", "\r", "\r\n", "\u{2028}"] {
            let path = format!("odd{end}protected note.txt");
            assert_eq!(line("bad_path", &path), "bad_path odd\\nprotected note.txt");
        }
    }
}
