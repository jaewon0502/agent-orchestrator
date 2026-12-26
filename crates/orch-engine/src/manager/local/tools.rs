//! The tools that read the code of a project without running it (DESIGN.md §27.8
//! `GuardrailCheck`), on the same disposable copy as the tests, and what each says in a form of
//! its own.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;

use orch_contract::GuardrailCheck;
use regex::Regex;
use serde_json::Value;

use super::{CopyDir, Local, Output, Problem, execute};
use crate::gitops::Canonical;
use crate::guardrails;
use crate::manager::envcache::Project;
use crate::stacks::{Stack, Tools};

/// The most a tool may print.
const ANSWER_MAX: usize = 64 * 1024 * 1024;

/// One thing a tool found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::manager) struct Hit {
    /// The tool's own code for it.
    pub code: String,
    /// From the top of the repository.
    pub path: String,
    pub line: usize,
    /// For an import: the layer it is in, and the one it may not reach.
    pub layers: Option<(String, String)>,
    /// Which of [`Answer::projects`] it is in.
    pub project: String,
}

/// What a tool said of one tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::manager) struct Answer {
    pub hits: Vec<Hit>,
    /// The projects it was asked about one by one, or one without a name for the whole tree.
    pub projects: Vec<String>,
    /// Those of them that gave no answer, while another one did.
    pub silent: Vec<String>,
    /// Those of which only a part was read: the hits in them kept the tool from the rest.
    pub cut: Vec<String>,
    /// Those without a file to read.
    pub empty: Vec<String>,
}

impl Answer {
    /// Whether all of `project` was read. The name of none asks for any.
    pub fn whole(&self, project: &str) -> bool {
        let read = |p: &str| !self.silent.iter().chain(&self.cut).any(|not| not == p);
        match project {
            "" => self.projects.iter().any(|p| read(p)),
            _ => read(project) && read(""),
        }
    }

    pub fn of(&self, project: &str) -> Vec<Hit> {
        let of = self.hits.iter().filter(|h| h.project == project);
        of.cloned().collect()
    }
}

/// What one run of a tool said.
struct Said {
    hits: Vec<Hit>,
    read: Reach,
}

/// How much of the code a run read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    All,
    /// There is no file yet.
    Nothing,
    /// What it found kept it from the rest.
    Part,
}

impl Local {
    /// What the tool of `check` finds in `tree`. [`Problem::NoRunner`] when it is neither among
    /// the packages of the project nor on this machine, and [`Problem::Failed`] when it ended
    /// without an answer for any of its projects.
    pub(in crate::manager) fn findings(
        &self,
        git: &Canonical,
        tree: &str,
        check: &GuardrailCheck,
    ) -> Result<Answer, Problem> {
        let dir = CopyDir::new()?;
        dir.export(git, tree)?;
        self.findings_in(&dir, check)
    }

    /// [`Self::findings`] in a checkout that is there already.
    pub(in crate::manager) fn findings_at(
        &self,
        folder: &Path,
        check: &GuardrailCheck,
    ) -> Result<Answer, Problem> {
        let mut dir = CopyDir::new()?;
        dir.work = folder.canonicalize()?;
        self.findings_in(&dir, check)
    }

    fn findings_in(&self, dir: &CopyDir, check: &GuardrailCheck) -> Result<Answer, Problem> {
        let node = matches!(check.tool.as_str(), "eslint" | "tsc");
        let stack = if node { Stack::Vitest } else { Stack::Pytest };
        // A tool of this machine may do where the packages cannot be had.
        let made = self.packages(stack, &dir.work).and_then(Result::ok);
        let python = made.as_ref().and_then(|e| e.python());
        let programs = made.as_ref().and_then(|e| e.programs());
        let project = Project::from(made);
        project.attach(&dir.work)?;

        let argv = &check.command.argv;
        let name = argv.first().ok_or(Problem::Invalid)?;
        let in_folder = |folder: Option<PathBuf>| {
            let file = folder?.join(name);
            file.is_file().then_some(file)
        };
        let program = in_folder(programs)
            .or_else(|| in_folder(Some(dir.work.join("node_modules/.bin"))))
            .or_else(|| in_folder(self.python.parent().map(Path::to_path_buf)))
            .or_else(|| self.tools.find(name))
            .ok_or(Problem::NoRunner)?;
        let read = |name: &str| std::fs::read(dir.work.join(name)).ok();
        let mut projects = match check.tool.as_str() {
            "tsc" => guardrails::projects(&read),
            _ => Vec::new(),
        };
        if projects.is_empty() {
            projects.push(String::new());
        }
        let run = |name: &str| -> Result<Said, Problem> {
            let mut cmd = if node {
                let mut cmd = dir.command(&self.tools.find("node").ok_or(Problem::NoRunner)?)?;
                cmd.arg(&program);
                cmd
            } else {
                dir.command(&program)?
            };
            cmd.args(&argv[1..]);
            if !name.is_empty() {
                cmd.args(["-p", name]);
            }
            let stopped = || self.interrupted();
            ask(cmd, dir, check, &project, python.as_deref(), &stopped)
        };
        let mut answer = Answer::default();
        for name in &projects {
            match run(name) {
                Ok(Said { mut hits, read }) => {
                    hits.iter_mut().for_each(|h| h.project.clone_from(name));
                    answer.hits.append(&mut hits);
                    match read {
                        Reach::All => {}
                        Reach::Nothing => answer.empty.push(name.clone()),
                        Reach::Part => answer.cut.push(name.clone()),
                    }
                }
                // The others are read all the same.
                Err(Problem::Failed) => answer.silent.push(name.clone()),
                Err(problem) => return Err(problem),
            }
        }
        if answer.silent.len() == projects.len() {
            return Err(Problem::Failed);
        }
        answer.projects = projects;
        Ok(answer)
    }
}

/// What the tool of `check` finds in the checkout `folder`, with the packages of `project` that
/// are installed already, or else the programs of this machine. An answer for a part of the code is
/// none here.
pub(in crate::manager) fn findings_with(
    folder: &Path,
    check: &GuardrailCheck,
    project: &Project,
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<Hit>, Problem> {
    let mut dir = CopyDir::new()?;
    dir.work = folder.canonicalize()?;
    let argv = &check.command.argv;
    let name = argv.first().ok_or(Problem::Invalid)?;
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    let vars = project.vars(&path);
    let search = vars.into_iter().find(|(name, _)| name == "PATH");
    let tools = Tools::new(search.map_or(path, |(_, search)| search));
    let program = match Path::new(name).is_absolute() {
        true => PathBuf::from(name),
        false => tools.find(name).ok_or(Problem::NoRunner)?,
    };
    let python = Some(project.program("python")).filter(|p| p.is_absolute());
    let mut cmd = dir.command(&program)?;
    cmd.args(&argv[1..]);
    let said = ask(cmd, &dir, check, project, python.as_deref(), stopped)?;
    match said.read {
        Reach::Part => Err(Problem::Failed),
        _ => Ok(said.hits),
    }
}

/// The findings of one run of the tool of `check`, which `cmd` starts.
fn ask(
    mut cmd: Command,
    dir: &CopyDir,
    check: &GuardrailCheck,
    project: &Project,
    python: Option<&Path>,
    stopped: &dyn Fn() -> bool,
) -> Result<Said, Problem> {
    let mut vars = project.vars(OsStr::new(""));
    vars.retain(|(name, _)| name != "PATH");
    let own = check.command.env.iter().map(|v| (&v.name, &v.value));
    cmd.envs(vars)
        .envs(own)
        // One line for each finding, however long it is.
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .env("COLUMNS", "10000");
    match check.tool.as_str() {
        "ruff" => {
            cmd.arg("--output-format=json");
        }
        "mypy" => {
            cmd.args(["--no-pretty", "--no-color-output", "--no-error-summary"])
                .args(["--show-error-codes", "--hide-error-context"]);
            if let Some(python) = python {
                cmd.arg("--python-executable").arg(python);
            }
        }
        "pyright" => {
            cmd.arg("--outputjson");
            if let Some(python) = python {
                cmd.arg("--pythonpath").arg(python);
            }
        }
        "import-linter" => {}
        "eslint" => {
            cmd.arg("--format=json");
        }
        "tsc" => {
            cmd.args(["--pretty", "false"]);
        }
        _ => return Err(Problem::Invalid),
    }
    let timeout = Duration::from_secs(check.command.timeout_s);
    let output = execute(cmd, timeout, ANSWER_MAX, check.tool == "mypy", stopped)?;
    read(&check.tool, &dir.work, &output).ok_or(Problem::Failed)
}

/// Whether mypy says of a project that it has no file to read, and nothing else. That is how it
/// ends then, and nothing is wrong.
fn no_source(output: &Output, text: &str) -> bool {
    let mut said = text.lines().filter(|l| !l.trim().is_empty());
    let first = said.next();
    output.exit == 2
        && first.is_some_and(|l| l.starts_with("There are no .py[i] files in directory '"))
        && said.next().is_none()
}

/// Whether `tsc` went on from what it says in `text` to the types. It does not after an error in the
/// syntax of a file, in the options, or of a type that all code needs, and prints that alone. A
/// setting it cannot read stops nothing.
fn types_checked(text: &str) -> bool {
    static ERROR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:(.+?)\(\d+,\d+\): )?error TS(\d+):").expect("tsc errors")
    });
    let mut stopped = false;
    for m in text.lines().filter_map(|l| ERROR.captures(l)) {
        let code = m[2].parse().unwrap_or(0);
        if matches!(code, 5010 | 5023..=5025 | 5083 | 6046 | 6114 | 6258 | 17010 | 17018 | 18000..=18003)
        {
            continue;
        }
        let in_code = m
            .get(1)
            .is_some_and(|path| !path.as_str().ends_with(".json"));
        if in_code && !of_syntax(code) {
            return true;
        }
        stopped = true;
    }
    !stopped
}

/// Whether the scanner or the parser of `tsc` gives this code, in JavaScript included (6.0). Some
/// of them come with the types too.
fn of_syntax(code: u32) -> bool {
    matches!(
        code,
        1002 | 1003 | 1005 | 1007 | 1010..=1012 | 1034 | 1068 | 1069 | 1084 | 1109 | 1110 | 1121
            | 1124..=1132 | 1134..=1140 | 1142 | 1144..=1146 | 1160 | 1161 | 1177..=1181 | 1185
            | 1198 | 1199 | 1209 | 1223 | 1228 | 1260 | 1351..=1353 | 1357 | 1359 | 1369 | 1381
            | 1382 | 1385..=1390 | 1433..=1443 | 1453 | 1472 | 1477 | 1478 | 1487..=1490 | 2427
            | 2457 | 2458 | 2657 | 2754 | 2809 | 2819 | 6188 | 6189 | 8002..=8017 | 8033 | 8034
            | 8037..=8039 | 17002 | 17006..=17008 | 17014 | 17015 | 17021 | 18009 | 18016 | 18026
            | 18029 | 18030
    )
}

/// The findings in what `tool` printed, and how much it read. `None` when that is no answer.
fn read(tool: &str, work: &Path, output: &Output) -> Option<Said> {
    let mut read = Reach::All;
    let text = String::from_utf8_lossy(&output.stdout);
    let below = |path: &str| {
        let path = Path::new(path);
        let path = path.strip_prefix(work).unwrap_or(path);
        path.to_string_lossy().trim_start_matches("./").to_owned()
    };
    let line = |v: &Value| {
        v.as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
    };
    let hit = |code: &Value, path: &Value, line: usize| {
        Some(Hit {
            code: code.as_str().unwrap_or("syntax").to_owned(),
            path: below(path.as_str()?),
            line,
            layers: None,
            project: String::new(),
        })
    };
    let found: Vec<Hit> = match tool {
        "ruff" => {
            let all: Vec<Value> = serde_json::from_str(&text).ok()?;
            let all = all.iter();
            all.filter_map(|v| hit(&v["code"], &v["filename"], line(&v["location"]["row"])))
                .collect()
        }
        "pyright" => {
            let doc: Value = serde_json::from_str(&text).ok()?;
            let all = doc["generalDiagnostics"].as_array()?.iter();
            all.filter(|v| v["severity"] == "error")
                .filter_map(|v| {
                    let at = line(&v["range"]["start"]["line"]) + 1;
                    hit(&v["rule"], &v["file"], at)
                })
                .collect()
        }
        "eslint" => {
            let files: Vec<Value> = serde_json::from_str(&text).ok()?;
            let mut found = Vec::new();
            for file in &files {
                let all = file["messages"].as_array()?.iter();
                let errors = all.filter(|v| v["severity"] == 2);
                found.extend(
                    errors.filter_map(|v| hit(&v["ruleId"], &file["filePath"], line(&v["line"]))),
                );
            }
            found
        }
        "mypy" => {
            static LINE: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"^(.+?):(\d+)(?::\d+)?: error: .*?(?:\[([\w-]+)\])?\s*$")
                    .expect("mypy lines")
            });
            let found = lines(&LINE, &text, &below, (1, 2, 3));
            let empty = no_source(output, &text);
            if found.is_empty() && output.exit != 0 && !empty {
                return None;
            }
            // "errors prevented further checking"
            read = match output.exit {
                2 if empty => Reach::Nothing,
                2 => Reach::Part,
                _ => Reach::All,
            };
            found
        }
        "tsc" => {
            static LINE: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"^(.+?)\((\d+),\d+\): error (TS\d+):").expect("tsc lines")
            });
            let mut found = lines(&LINE, &text, &below, (1, 2, 3));
            // TS18003: the project has no file yet. TS6305: it was to be built first, and what it
            // finds without that is no fault of the code.
            let mut errors = text.lines().filter(|l| l.contains("error TS")).peekable();
            let empty = errors.peek().is_some() && errors.all(|l| l.contains("error TS18003:"));
            let nothing = found.is_empty() && output.exit != 0 && !empty;
            if nothing || text.contains("error TS6305:") {
                return None;
            }
            if empty {
                read = Reach::Nothing;
            } else if !types_checked(&text) {
                read = Reach::Part;
                // Those without a place stop it too.
                let bare = text.lines().filter_map(|l| l.strip_prefix("error "));
                found.extend(bare.filter_map(|l| l.split_once(':')).map(|(code, _)| Hit {
                    code: code.to_owned(),
                    path: "tsconfig.json".to_owned(),
                    ..Hit::default()
                }));
            }
            found
        }
        _ => imports(&text, work, output.exit)?,
    };
    // An answer without a finding of a tool that failed all the same is not one.
    let answered = output.exit <= 1 || !found.is_empty() || matches!(tool, "mypy" | "tsc");
    answered.then_some(Said { hits: found, read })
}

fn lines(
    pattern: &Regex,
    text: &str,
    below: &dyn Fn(&str) -> String,
    (path, line, code): (usize, usize, usize),
) -> Vec<Hit> {
    text.lines()
        .filter_map(|l| {
            let m = pattern.captures(l)?;
            Some(Hit {
                code: m.get(code).map_or("error", |c| c.as_str()).to_owned(),
                path: below(&m[path]),
                line: m[line].parse().ok()?,
                layers: None,
                project: String::new(),
            })
        })
        .collect()
}

/// `a.low is not allowed to import a.high:`, and below it each chain of imports that does.
fn imports(text: &str, work: &Path, exit: i32) -> Option<Vec<Hit>> {
    static CONTRACT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*([\w.]+) is not allowed to import ([\w.]+):").expect("contract lines")
    });
    static CHAIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*(?:-|•)\s*([\w.]+)\s*->\s*[\w.]+\s*\(l\.(\d+)").expect("chain lines")
    });
    let file = |module: &str| {
        let path = module.replace('.', "/");
        let candidates = ["src/", ""].into_iter().flat_map(|top| {
            [
                format!("{top}{path}.py"),
                format!("{top}{path}/__init__.py"),
            ]
        });
        let mut there = candidates.filter(|c| work.join(c).is_file());
        there.next().unwrap_or(path)
    };
    let mut layers = None;
    let mut found = Vec::new();
    for l in text.lines() {
        if let Some(m) = CONTRACT.captures(l) {
            layers = Some((m[1].to_owned(), m[2].to_owned()));
        } else if let (Some(m), Some(layers)) = (CHAIN.captures(l), &layers) {
            found.push(Hit {
                code: "import".to_owned(),
                path: file(&m[1]),
                line: m[2].parse().ok()?,
                layers: Some(layers.clone()),
                project: String::new(),
            });
        }
    }
    (exit == 0 || !found.is_empty()).then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(tool: &str, exit: i32, text: &str) -> Option<Vec<(String, String, usize)>> {
        let output = Output {
            exit,
            stdout: text.as_bytes().to_vec(),
        };
        let found = read(tool, Path::new("/w"), &output)?;
        let short = |h: Hit| (h.code, h.path, h.line);
        Some(found.hits.into_iter().map(short).collect())
    }

    /// The lines are those of tsc 5.9, 6.0 and 7.0, and mypy ends with 2 after an error that
    /// "prevented further checking".
    #[test]
    fn an_answer_that_an_error_cut_short_is_known() {
        let syntax = "b.ts(1,7): error TS1134: Variable declaration expected.\n";
        let types = "a.ts(1,14): error TS2322: Type 'string' is not 'number'.\n";
        let option = "tsconfig.json(4,21): error TS5095: Option 'bundler' can only be used.\n";
        let unknown = "tsconfig.json(1,35): error TS5023: Unknown compiler option 'x'.\n";
        let missing = "error TS2688: Cannot find type definition file for 'x'.\n";
        let regex = "b.ts(1,20): error TS1005: ')' expected.\n";
        let script = "b.js(1,8): error TS8010: Type annotations can only be used in TypeScript.\n";
        let none = "error TS18003: No inputs were found in config file.\n";
        for (tool, exit, text, reach, hits) in [
            ("tsc", 0, String::new(), Reach::All, 0),
            ("tsc", 2, none.to_owned(), Reach::Nothing, 0),
            ("tsc", 1, syntax.to_owned(), Reach::Part, 1),
            ("tsc", 2, option.to_owned(), Reach::Part, 1),
            ("tsc", 2, script.to_owned(), Reach::Part, 1),
            ("tsc", 2, format!("{unknown}{syntax}"), Reach::Part, 2),
            ("tsc", 2, format!("{unknown}{missing}"), Reach::Part, 2),
            ("tsc", 2, types.to_owned(), Reach::All, 1),
            ("tsc", 2, unknown.to_owned(), Reach::All, 1),
            ("tsc", 2, format!("{unknown}{types}"), Reach::All, 2),
            // One of these comes with the types too.
            ("tsc", 2, format!("{types}{regex}"), Reach::All, 2),
            (
                "mypy",
                1,
                "a.py:1: error: No [attr-defined]\n".to_owned(),
                Reach::All,
                1,
            ),
            (
                "mypy",
                2,
                "a.py:1: error: Invalid syntax  [syntax]\n".to_owned(),
                Reach::Part,
                1,
            ),
        ] {
            let output = Output {
                exit,
                stdout: text.clone().into_bytes(),
            };
            let said = read(tool, Path::new("/w"), &output).unwrap();
            assert_eq!(
                (said.read, said.hits.len()),
                (reach, hits),
                "{tool}: {text}"
            );
        }
    }

    fn one(code: &str, path: &str, line: usize) -> Option<Vec<(String, String, usize)>> {
        Some(vec![(code.to_owned(), path.to_owned(), line)])
    }

    #[test]
    fn each_tool_is_read_in_its_own_form() {
        let ruff = r#"[{"code":"F401","filename":"/w/src/a.py","location":{"column":8,"row":3}}]"#;
        assert_eq!(answer("ruff", 1, ruff), one("F401", "src/a.py", 3));
        let pyright = r#"{"generalDiagnostics":[
            {"file":"/w/a.py","severity":"error","rule":"reportCallIssue","range":{"start":{"line":4}}},
            {"file":"/w/a.py","severity":"warning","rule":"x","range":{"start":{"line":1}}}]}"#;
        assert_eq!(
            answer("pyright", 1, pyright),
            one("reportCallIssue", "a.py", 5)
        );
        let eslint = r#"[{"filePath":"/w/src/a.ts","messages":[
            {"ruleId":"eqeqeq","severity":2,"line":7},{"ruleId":"semi","severity":1,"line":8}]}]"#;
        assert_eq!(answer("eslint", 1, eslint), one("eqeqeq", "src/a.ts", 7));
        let mypy = "src/a.py:3: error: Incompatible return value  [return-value]\n\
                    src/a.py:3: note: See the docs\n";
        assert_eq!(answer("mypy", 1, mypy), one("return-value", "src/a.py", 3));
        let tsc = "src/a.ts(12,5): error TS2322: Type 'a' is not 'b'.\n  More of it.\n";
        assert_eq!(answer("tsc", 2, tsc), one("TS2322", "src/a.ts", 12));
    }

    #[test]
    fn a_tool_that_failed_gave_no_answer_and_an_empty_project_has_nothing_wrong() {
        for (tool, exit, text) in [
            ("ruff", 2, ""),
            ("ruff", 2, "[]"),
            ("mypy", 2, "mypy: error: unrecognized arguments"),
            (
                "mypy",
                2,
                "There are no .py[i] files in directory '.'\nmypy: error: unrecognized arguments\n",
            ),
            ("ruff", 2, "There are no .py[i] files in directory '.'\n"),
            (
                "tsc",
                2,
                "error TS5023: Unknown compiler option 'x'.\n\
                 error TS18003: No inputs were found in config file.\n",
            ),
            ("pyright", 3, "{}"),
            ("eslint", 2, "Oops! Something went wrong!"),
            (
                "tsc",
                2,
                "ui/d.ts(1,19): error TS6305: Output file 'core/dist/c.d.ts' has not been built.\n",
            ),
            (
                "import-linter",
                1,
                "Could not find package 'app' in your Python path.\n",
            ),
        ] {
            assert_eq!(answer(tool, exit, text), None, "{tool}");
        }
        for (tool, exit, text) in [
            ("ruff", 0, "[]"),
            ("mypy", 2, "There are no .py[i] files in directory '.'\n"),
            (
                "tsc",
                2,
                "error TS18003: No inputs were found in config file.\n",
            ),
            ("import-linter", 0, "Contracts: 1 kept, 0 broken.\n"),
        ] {
            assert_eq!(answer(tool, exit, text), Some(vec![]), "{tool}");
        }
    }

    /// `tsc` reads nothing by a file that only points to projects, and ends well.
    #[test]
    fn the_projects_of_a_tsconfig_are_checked_one_by_one() {
        use crate::test_program::install;

        let Some(local) = crate::manager::local::test_local() else {
            return;
        };
        let bin = tempfile::tempdir().unwrap();
        install(&bin.path().join("node"), "#!/bin/sh\nexec /bin/sh \"$@\"\n");
        let local = Local::clone(&local).with_tools(Tools::new(bin.path().into()));
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::create_dir_all(at("node_modules/.bin")).unwrap();
        install(
            &at("node_modules/.bin/tsc"),
            "#!/bin/sh\ncase \"$*\" in *'-p tsconfig.'*) ;; *) exit 0;; esac\n\
             echo \"$3(1,1): error TS2322: no\"\nexit 2\n",
        );
        let solution = r#"{"files": [], "references": [
            {"path": "./tsconfig.app.json"}, {"path": "./tsconfig.node.json"}]}"#;
        std::fs::write(at("tsconfig.json"), solution).unwrap();
        let read = |name: &str| std::fs::read(at(name)).ok();
        let rules = guardrails::detected(&guardrails::configured(&read), Stack::Vitest);
        let checks = guardrails::checks(&rules);
        let check = crate::manager::guards::of_design(&checks).next().unwrap();
        let found = local.findings_at(dir.path(), check).unwrap();
        let paths: Vec<_> = found.hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["tsconfig.app.json", "tsconfig.node.json"]);
        assert_eq!(found.projects, paths);
    }

    #[test]
    fn a_broken_layer_names_both_layers_and_the_file_that_crosses() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("src/app/domain");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("orders.py"), "import app.ui\n").unwrap();
        let text = "Contracts: 0 kept, 1 broken.\n\nLayers\n------\n\n\
                    app.domain is not allowed to import app.ui:\n\n\
                    -   app.domain.orders -> app.ui (l.1)\n";
        let found = imports(text, dir.path(), 1).unwrap();
        assert_eq!(
            found,
            [Hit {
                code: "import".to_owned(),
                path: "src/app/domain/orders.py".to_owned(),
                line: 1,
                layers: Some(("app.domain".to_owned(), "app.ui".to_owned())),
                project: String::new(),
            }]
        );
    }
}
