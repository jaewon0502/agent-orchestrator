//! The test runners other than pytest (DESIGN.md §3.1, §24.1), on the same disposable copy.
//! Each one is started from the tools of this machine or, for a Node project, from the
//! packages of the repository. vitest and gotestsum write JUnit; Go, Rust and jest say it in
//! their own words, which `junit::own` reads.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

use super::{CHECK_TIMEOUT, CopyDir, Output, Problem, Run, TAIL, execute};
use crate::criteria::{self, DoneCriterion};
use crate::junit::own::{self, CargoBuild, GoFiles};
use crate::junit::{self, JunitReport, MAX_JUNIT_BYTES};
use crate::manager::envcache::Project;
use crate::stacks::{Stack, Tools, toolchain_env};
use crate::testfiles;

/// The most a runner may print of its own report.
const REPORT_MAX: usize = 64 * 1024 * 1024;
/// Entries of a copy looked at to say that it holds no test yet.
const WALK_MAX: usize = 100_000;

/// Run one criterion in `dir`, which holds the tree.
pub(super) fn run(
    dir: &CopyDir,
    stack: Stack,
    tools: &Tools,
    project: &Project,
    criterion: &DoneCriterion,
    stopped: &dyn Fn() -> bool,
) -> Result<Run, Problem> {
    project.attach(&dir.work)?;
    // The search path stays that of the run: these runners are started by their whole path.
    let mut vars = project.vars(OsStr::new(""));
    vars.retain(|(name, _)| name != "PATH");
    let argv = &criterion.argv;
    match stack {
        Stack::Pytest => Err(Problem::Invalid),
        Stack::Vitest | Stack::Jest => {
            let rest = if argv[0] == "npx" {
                &argv[2..]
            } else {
                &argv[1..]
            };
            node(dir, stack, tools, &vars, criterion, rest, stopped)
        }
        Stack::Go if argv[0] == "gotestsum" => {
            let program = tools.find("gotestsum").ok_or(Problem::NoRunner)?;
            let plan = criteria::inject_junit(criterion, &dir.junit_path()?)
                .map_err(|_| Problem::Invalid)?;
            let mut cmd = go_command(dir, tools, &vars)?;
            // gotestsum starts `go`, which is on the search path of the run.
            let env: Vec<_> = cmd
                .get_envs()
                .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())))
                .collect();
            cmd = dir.command(&program)?;
            cmd.env_clear().envs(env).args(&plan.argv[1..]);
            let output = execute(cmd, CHECK_TIMEOUT, TAIL, false, stopped)?;
            let data = dir.written(&plan.junit_path)?.ok_or(Problem::Failed)?;
            finish(&output, parse(&data, plan.runner)?)
        }
        Stack::Go => {
            let files = GoFiles::read(&dir.work);
            let mut cmd = go_command(dir, tools, &vars)?;
            // A result Go kept from an earlier run is no run.
            cmd.args(["test", "-json", "-count=1"]).args(&argv[2..]);
            let output = execute(cmd, CHECK_TIMEOUT, REPORT_MAX, true, stopped)?;
            let text = String::from_utf8_lossy(&output.stdout);
            let report = own::go(&text, &files, output.exit).ok_or(Problem::Failed)?;
            finish(&output, report)
        }
        Stack::Cargo => cargo(dir, tools, &vars, &argv[2..], stopped),
    }
}

fn finish(output: &Output, report: JunitReport) -> Result<Run, Problem> {
    Ok(Run {
        exit: output.exit,
        report,
    })
}

fn parse(data: &[u8], format: &str) -> Result<JunitReport, Problem> {
    junit::parse_junit(data, Some(format), MAX_JUNIT_BYTES).map_err(|_| Problem::Failed)
}

type Vars = [(String, OsString)];

fn go_command(dir: &CopyDir, tools: &Tools, vars: &Vars) -> Result<Command, Problem> {
    let mut cmd = dir.command(&tools.program(Stack::Go).ok_or(Problem::NoRunner)?)?;
    cmd.env("GOCACHE", dir.private.join("tmp/go-build"))
        .env("GOPATH", dir.private.join("home/go"))
        .envs(toolchain_env())
        .envs(vars.iter().cloned());
    Ok(cmd)
}

/// The build first, for the source of each test program and of each compile error; then the
/// tests, with everything they and cargo print in one stream.
fn cargo(
    dir: &CopyDir,
    tools: &Tools,
    vars: &Vars,
    args: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Run, Problem> {
    let program = tools.program(Stack::Cargo).ok_or(Problem::NoRunner)?;
    let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let command = |extra: &[&str], rest: &[String]| {
        let mut cmd = dir.command(&program)?;
        cmd.arg("test")
            .args(&args[..at])
            .args(extra)
            .args(rest)
            // Outside the copy: a test that lists its tree sees the repository.
            .env("CARGO_TARGET_DIR", dir.private.join("target"))
            .env("CARGO_TERM_COLOR", "never")
            .env("CARGO_TERM_PROGRESS_WHEN", "never")
            .env("CARGO_PROFILE_DEV_DEBUG", "0")
            .envs(toolchain_env())
            .envs(vars.iter().cloned());
        Ok::<_, Problem>(cmd)
    };
    let built = execute(
        command(&["--no-run", "--message-format=json"], &[])?,
        CHECK_TIMEOUT,
        REPORT_MAX,
        false,
        stopped,
    )?;
    let build = CargoBuild::read(&String::from_utf8_lossy(&built.stdout), &dir.work);
    if built.exit != 0 {
        let any = holds(&dir.work, |path| path.ends_with(".rs"));
        return finish(&built, build.broken(any));
    }
    let output = execute(
        command(&["--no-fail-fast"], &args[at..])?,
        CHECK_TIMEOUT,
        REPORT_MAX,
        true,
        stopped,
    )?;
    let text = String::from_utf8_lossy(&output.stdout);
    finish(
        &output,
        own::cargo(&text, &build, &dir.work).ok_or(Problem::Failed)?,
    )
}

/// vitest and jest come with the repository's own packages.
fn node(
    dir: &CopyDir,
    stack: Stack,
    tools: &Tools,
    vars: &Vars,
    criterion: &DoneCriterion,
    args: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Run, Problem> {
    let node = tools.program(stack).ok_or(Problem::NoRunner)?;
    let program = dir.work.join("node_modules/.bin").join(stack.runner());
    if !program.is_file() {
        return Err(Problem::NoRunner);
    }
    let path = dir.junit_path()?;
    let mut cmd = dir.command(&node)?;
    cmd.envs(vars.iter().cloned()).arg(&program);
    if stack == Stack::Jest {
        let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
        cmd.args(&args[..at])
            .args(["--ci", "--json"])
            .arg(format!("--outputFile={path}"))
            .args(&args[at..])
            .env("CI", "true");
    } else {
        let plan = criteria::inject_junit(criterion, &path).map_err(|_| Problem::Invalid)?;
        cmd.args(&plan.argv[criterion.argv.len() - args.len()..])
            .envs(plan.env);
    }
    let output = execute(cmd, CHECK_TIMEOUT, TAIL, false, stopped)?;
    let report = match dir.written(&path)? {
        Some(data) if stack == Stack::Jest => own::jest(&data, &dir.work).ok_or(Problem::Failed)?,
        Some(data) => parse(&data, stack.runner())?,
        // Neither writes a report when it finds no test file, as in a new project.
        None if !holds(&dir.work, |path| {
            testfiles::runs_as_test(path) && testfiles::language(path) == Some("js")
        }) =>
        {
            own::nothing(stack.runner())
        }
        None => return Err(Problem::Failed),
    };
    finish(&output, report)
}

/// Whether a file of the copy, by its path in the repository, is one `wanted` names.
fn holds(work: &Path, wanted: impl Fn(&str) -> bool) -> bool {
    let mut left = WALK_MAX;
    let mut dirs = vec![work.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if left == 0 {
                return true;
            }
            left -= 1;
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && entry.file_name() != "node_modules" {
                dirs.push(path);
            } else if kind.is_file()
                && path
                    .strip_prefix(work)
                    .is_ok_and(|p| wanted(&p.to_string_lossy()))
            {
                return true;
            }
        }
    }
    false
}

/// Run a criterion in a checkout that is there already, as the checks of a revert do, with the
/// packages that were installed before. The private folders of the run lie elsewhere.
pub(in crate::manager) fn run_in_worktree(
    worktree: &Path,
    project: &Project,
    criterion: &DoneCriterion,
    stopped: &dyn Fn() -> bool,
) -> Result<Run, Problem> {
    let stack = Stack::of(&criterion.runner).ok_or(Problem::Invalid)?;
    criteria::checked(criterion).map_err(|_| Problem::Invalid)?;
    let mut dir = CopyDir::new()?;
    dir.work = worktree.canonicalize()?;
    run(&dir, stack, &Tools::from_env(), project, criterion, stopped)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::criteria::Expect;
    use crate::junit::CaseStatus;
    use crate::test_program::install;

    fn criterion(stack: Stack, argv: &[&str]) -> DoneCriterion {
        DoneCriterion {
            runner: stack.runner().to_owned(),
            argv: argv.iter().map(|a| (*a).to_owned()).collect(),
            expect: Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        }
    }

    /// A copy that holds `files`.
    fn copy(files: &[(&str, &str)]) -> CopyDir {
        let dir = CopyDir::new().unwrap();
        for (path, text) in files {
            let file = dir.work.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        dir
    }

    /// The fake program `name` in a folder of its own, as the only tool of the machine.
    fn tool(name: &str, script: &str) -> (tempfile::TempDir, Tools) {
        let dir = tempfile::tempdir().unwrap();
        install(&dir.path().join(name), &format!("#!/bin/sh\n{script}\n"));
        let tools = Tools::new(dir.path().into());
        (dir, tools)
    }

    fn ids(run: &Run) -> Vec<(String, CaseStatus)> {
        let cases = run.report.cases.iter();
        cases.map(|c| (c.id.clone(), c.status)).collect()
    }

    /// The real cargo that runs this test, on a package without dependencies.
    #[test]
    fn cargo_tests_are_read_from_what_cargo_prints() {
        let manifest = "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        let dir = copy(&[
            ("Cargo.toml", manifest),
            ("src/lib.rs", "pub fn two() -> i32 { 2 }\n"),
            (
                "tests/api.rs",
                "#[test]\nfn adds() { assert_eq!(tiny::two(), 2); }\n\
                 #[test]\nfn fails() { println!(\"noise\"); assert_eq!(tiny::two(), 3); }\n\
                 #[test]\n#[ignore]\nfn waits() {}\n",
            ),
        ]);
        let all = criterion(Stack::Cargo, &["cargo", "test", "--workspace"]);
        let run_all = || {
            run(
                &dir,
                Stack::Cargo,
                &Tools::from_env(),
                &Project::default(),
                &all,
                &|| false,
            )
            .unwrap()
        };
        let first = run_all();
        assert_ne!(first.exit, 0);
        assert!(first.report.collection_errors.is_empty());
        assert_eq!(
            ids(&first),
            [
                ("tests/api.rs::adds".to_owned(), CaseStatus::Passed),
                ("tests/api.rs::fails".to_owned(), CaseStatus::Failed),
                ("tests/api.rs::waits".to_owned(), CaseStatus::Skipped),
            ]
        );
        assert!(!dir.work.join("target").exists());

        // A test that names what is not there does not compile, which is no failing test.
        fs::write(
            dir.work.join("tests/api.rs"),
            "#[test]\nfn adds() { tiny::three(); }\n",
        )
        .unwrap();
        let broken = run_all();
        assert_ne!(broken.exit, 0);
        assert!(broken.report.cases.is_empty());
        assert_eq!(broken.report.collection_errors.len(), 1);
    }

    #[test]
    fn go_tests_get_the_file_they_are_in() {
        let (_bin, tools) = tool(
            "go",
            r#"[ "$1 $2 $3 $4" = "test -json -count=1 ./..." ] || exit 9
[ "$GOTOOLCHAIN" = local ] || exit 8
echo '{"Action":"run","Package":"example/notes/store","Test":"TestAdds"}'
echo '{"Action":"pass","Package":"example/notes/store","Test":"TestAdds","Elapsed":0}'
echo '{"Action":"pass","Package":"example/notes/store","Elapsed":0.1}'"#,
        );
        let dir = copy(&[
            ("go.mod", "module example/notes\n\ngo 1.21\n"),
            (
                "store/add_test.go",
                "package store\n\nfunc TestAdds(t *testing.T) {}\n",
            ),
        ]);
        let all = criterion(Stack::Go, &["go", "test", "./..."]);
        let result = run(&dir, Stack::Go, &tools, &Project::default(), &all, &|| {
            false
        })
        .unwrap();
        assert_eq!(result.exit, 0);
        assert_eq!(
            ids(&result),
            [("store/add_test.go::TestAdds".to_owned(), CaseStatus::Passed)]
        );
        assert_eq!(
            run(
                &dir,
                Stack::Go,
                &Tools::new("/nowhere".into()),
                &Project::default(),
                &all,
                &|| { false }
            )
            .err(),
            Some(Problem::NoRunner)
        );
    }

    const VITEST: &str = r#"for a in "$@"; do case "$a" in --outputFile.junit=*) out="${a#*=}";; esac; done
[ -f quiet ] && exit 1
printf '<testsuites><testsuite name="src/a.test.ts" tests="1" failures="0" errors="0" skipped="0"><testcase classname="src/a.test.ts" name="store > adds" time="0"/></testsuite></testsuites>' > "$out""#;

    #[test]
    fn node_runners_come_from_the_repositorys_packages() {
        let (_bin, tools) = tool("node", r#"exec /bin/sh "$@""#);
        let test = ("src/a.test.ts", "test('adds', () => {})\n");
        let vitest = criterion(Stack::Vitest, &["npx", "vitest", "run", "src/a.test.ts"]);
        let run = |dir: &CopyDir, c: &DoneCriterion| {
            run(
                dir,
                Stack::of(&c.runner).unwrap(),
                &tools,
                &Project::default(),
                c,
                &|| false,
            )
        };
        assert_eq!(run(&copy(&[test]), &vitest).err(), Some(Problem::NoRunner));

        let dir = copy(&[test, ("node_modules/.bin/vitest", VITEST)]);
        let done = run(&dir, &vitest).unwrap();
        assert_eq!(
            ids(&done),
            [("src/a.test.ts::store > adds".to_owned(), CaseStatus::Passed)]
        );
        // No report is a failed run, but no test file yet is an empty one.
        fs::write(dir.work.join("quiet"), "").unwrap();
        assert_eq!(run(&dir, &vitest).err(), Some(Problem::Failed));
        fs::remove_file(dir.work.join("src/a.test.ts")).unwrap();
        assert!(run(&dir, &vitest).unwrap().usable_baseline());

        // jest says it in JSON, with absolute file names.
        let report = r#"for a in "$@"; do case "$a" in --outputFile=*) out="${a#*=}";; esac; done
[ "$1 $CI" = "--runTestsByPath true" ] || exit 9
printf '{"numTotalTests":1,"testResults":[{"name":"%s/src/b.test.js","status":"passed","message":"","assertionResults":[{"ancestorTitles":["store"],"title":"adds","status":"passed","failureMessages":[]}]}]}' "$PWD" > "$out""#;
        let dir = copy(&[
            ("src/b.test.js", "test('adds', () => {})\n"),
            ("node_modules/.bin/jest", report),
        ]);
        let jest = criterion(
            Stack::Jest,
            &["npx", "jest", "--runTestsByPath", "src/b.test.js"],
        );
        assert_eq!(
            ids(&run(&dir, &jest).unwrap()),
            [("src/b.test.js::store > adds".to_owned(), CaseStatus::Passed)]
        );
    }
}
