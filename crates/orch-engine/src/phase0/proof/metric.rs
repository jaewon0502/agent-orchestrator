//! The score of an ML goal (DESIGN.md §8.7, §27.8 rule 3). The scoring scripts and the
//! holdouts are files of the manager, in `datasets/` of the state root: `<id>.py` is a script
//! and everything else a holdout. The command of the product writes its predictions once for
//! each seed and is not told of either; the script then scores them. All of it runs under the
//! person's own account, so the files are kept out of a worker's sight and not locked away,
//! which the badge of the goal says.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use orch_contract::{
    CommandSpec, DatasetRef, EnvVar, MessageKey, MetricCheck, MetricValue, ProofArtifact,
    ProofStep, ScorerRef,
};
use sha2::{Digest, Sha256};

use super::{
    BTreeMap, CliExecution, CliProofError, CliProofRunRequest, DisplayText, MessageRef, Round,
    Scalar, TextOrigin, bounded_display_text, build_excerpt, format_cleaned_transcript, not_run,
    run_one_cli_step, write_safe_proof_file,
};
use crate::loopback::Stubs;
use crate::state::StatePaths;

/// The path the command writes its predictions to (§27.8 `MetricCheck.predict`).
pub(crate) const PRED_OUT: &str = "ORCH_PRED_OUT";
/// The seed of everything random in the command.
pub(crate) const SEED: &str = "ORCH_SEED";
/// The longest one run of the command or of the script may take.
pub(crate) const TIMEOUT_S: u64 = 1800;

/// The scoring scripts and holdouts there are on this machine.
#[derive(Clone, Debug, Default)]
pub(crate) struct Datasets {
    dir: PathBuf,
    pub scorers: Vec<String>,
    pub holdouts: Vec<String>,
}

impl Datasets {
    pub fn of(paths: &StatePaths) -> Self {
        let mut found = Self {
            dir: paths.datasets(),
            ..Self::default()
        };
        let entries = fs::read_dir(&found.dir).into_iter().flatten().flatten();
        for name in entries.filter_map(|e| e.file_name().into_string().ok()) {
            if name.starts_with('.') || name.chars().any(char::is_control) {
                continue;
            }
            match name.strip_suffix(".py") {
                Some(id) => found.scorers.push(id.to_owned()),
                None => found.holdouts.push(name),
            }
        }
        found.scorers.sort();
        found.holdouts.sort();
        found
    }

    /// Whether anything can be scored here.
    pub fn complete(&self) -> bool {
        !self.scorers.is_empty() && !self.holdouts.is_empty()
    }

    /// The two files as they are now, for a check of the design.
    pub fn pin(&self, scorer: &str, holdout: &str) -> Option<(ScorerRef, DatasetRef)> {
        let known = |all: &[String], id| all.iter().any(|k| k == id);
        if !known(&self.scorers, scorer) || !known(&self.holdouts, holdout) {
            return None;
        }
        Some((
            ScorerRef {
                scorer_id: scorer.to_owned(),
                sha256: content(&script(&self.dir, scorer)).ok()?,
            },
            DatasetRef {
                dataset_id: holdout.to_owned(),
                sha256: content(&self.dir.join(holdout)).ok()?,
            },
        ))
    }
}

fn script(dir: &Path, scorer: &str) -> PathBuf {
    dir.join(format!("{scorer}.py"))
}

/// The sha256 of a file, or of the names and hashes of what a folder holds. Links are refused:
/// what they point to could change without a trace.
fn content(path: &Path) -> io::Result<String> {
    let kind = fs::symlink_metadata(path)?.file_type();
    if kind.is_dir() {
        let entries = fs::read_dir(path)?.map(|e| Ok(e?.file_name()));
        let mut names = entries.collect::<io::Result<Vec<_>>>()?;
        names.sort();
        let mut all = String::new();
        for name in names {
            let hash = content(&path.join(&name))?;
            all.push_str(&format!("{}\0{hash}\n", name.to_string_lossy()));
        }
        return Ok(crate::hex::sha256(all));
    }
    if !kind.is_file() {
        return Err(io::Error::other("neither a file nor a folder"));
    }
    let (mut file, mut hash) = (File::open(path)?, Sha256::new());
    let mut block = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut block)? {
            0 => return Ok(crate::hex::encode(&hash.finalize())),
            n => hash.update(&block[..n]),
        }
    }
}

/// One score a proof step is shown by.
#[derive(Clone, Debug)]
pub struct Score {
    pub proof_id: String,
    pub check: MetricCheck,
    /// On the folds kept for the last confirmation, and not on those of the experiments.
    pub confirm: bool,
    /// What the first milestone reached on the same folds.
    pub baseline: Option<f64>,
    /// The first milestone measures the baseline, so any score shows it.
    pub measures: bool,
}

impl Score {
    /// `MetricValue.fold`.
    pub(crate) const fn fold(confirm: bool) -> &'static str {
        if confirm { "confirm" } else { "select" }
    }

    fn folds(&self) -> &[i64] {
        if self.confirm {
            &self.check.folds.confirm
        } else {
            &self.check.folds.select
        }
    }

    /// The mean over the seeds, and whether it passes: only a gain over the baseline beyond
    /// the noise of the seeds counts (§8.7).
    fn judge(&self, by_seed: &[f64]) -> (MetricValue, bool) {
        let n = by_seed.len() as f64;
        let value = by_seed.iter().sum::<f64>() / n;
        let squares: f64 = by_seed.iter().map(|v| (v - value).powi(2)).sum();
        let spread = (squares / (n - 1.0).max(1.0)).sqrt();
        let noise_band = self.check.improvement.k * spread;
        let gain = self.baseline.map(|b| match self.check.direction.as_str() {
            "minimize" => b - value,
            _ => value - b,
        });
        let passed = self.measures || gain.is_some_and(|g| g > noise_band);
        let metric = MetricValue {
            name: self.check.metric_name.clone(),
            value,
            baseline: self.baseline,
            noise_band,
            fold: Self::fold(self.confirm).to_owned(),
        };
        (metric, passed)
    }
}

/// What the commands of one step came to.
struct Taken {
    /// The last command that ran, which is the one that failed when there is no score.
    last: CliExecution,
    /// Whether that is the script. What it prints may tell of the holdout.
    scoring: bool,
    /// Of each score its values, one for each seed. Empty without a score.
    values: Vec<Vec<f64>>,
}

/// The artifacts of one metric step, one for each of its scores. It is not run without a
/// score to take, or when the script or the holdout is another than the design pinned.
pub(super) fn prove(
    req: &CliProofRunRequest<'_>,
    step: &ProofStep,
    idx: usize,
    name: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<ProofArtifact>, CliProofError> {
    let scores: Vec<&Score> = req
        .scores
        .iter()
        .filter(|s| s.proof_id == step.proof_id)
        .collect();
    let taken = match scores.first() {
        Some(first) => take(req, step, &first.check, &scores, stopped)?,
        None => None,
    };
    let Some(taken) = taken else {
        return Ok(vec![not_run(req, step, idx)]);
    };
    let mut said = format_cleaned_transcript(&taken.last);
    for (score, values) in scores.iter().zip(&taken.values) {
        let fold = Score::fold(score.confirm);
        said.push_str(&format!("[{fold}] {values:?}\n"));
    }
    write_safe_proof_file(req.state_root, req.goal_id, name, &said)?;
    // The judge and the planner read the excerpt, and what they write reaches a worker. So it
    // holds nothing of the script (§8.7).
    let excerpt = if !taken.values.is_empty() {
        None
    } else if taken.scoring {
        let exit = taken.last.exit_code;
        Some(format!("[the scoring script gave no number, exit {exit}]"))
    } else {
        Some(build_excerpt(&said))
    };
    let results = if taken.values.is_empty() {
        vec![(None, false)]
    } else {
        let judged = scores.iter().zip(&taken.values);
        judged
            .map(|(score, values)| {
                let (metric, passed) = score.judge(values);
                (Some(metric), passed)
            })
            .collect()
    };
    Ok(results
        .into_iter()
        .map(|(metric, passed)| ProofArtifact {
            title: MessageRef {
                key: MessageKey::ProofTitleMetric,
                args: BTreeMap::from([(
                    "name".to_owned(),
                    Scalar::Str(scores[0].check.metric_name.clone()),
                )]),
                text_args: BTreeMap::from([(
                    "step".to_owned(),
                    DisplayText::new(step.proof_id.clone(), TextOrigin::Model),
                )]),
            },
            status: if passed { "pass" } else { "fail" }.to_owned(),
            how: MessageRef {
                key: MessageKey::ProofHowScoringLocal,
                args: BTreeMap::from([("sha".to_owned(), Scalar::Str(req.sha.to_owned()))]),
                text_args: BTreeMap::new(),
            },
            command: step.command.as_ref().map(|cmd| CommandSpec {
                display: crate::pasted::line(cmd, None),
                ..cmd.clone()
            }),
            file: Some(format!("proofs/{}/{name}.txt", req.goal_id)),
            excerpt: excerpt.as_ref().map(|t| {
                bounded_display_text(t, TextOrigin::Worker, super::MAX_EXCERPT_BYTES, false)
            }),
            metric,
            ..not_run(req, step, idx)
        })
        .collect())
}

/// Run the command for each seed and score what it wrote. `None` when the script or the
/// holdout is not the pinned one, before or after the command ran.
fn take(
    req: &CliProofRunRequest<'_>,
    step: &ProofStep,
    check: &MetricCheck,
    scores: &[&Score],
    stopped: &dyn Fn() -> bool,
) -> Result<Option<Taken>, CliProofError> {
    let dir = StatePaths::new(req.state_root).datasets();
    let scorer = script(&dir, &check.scorer.scorer_id);
    let holdout = dir.join(&check.holdout.dataset_id);
    let pinned = || {
        let is = |path: &Path, hash: &str| content(path).is_ok_and(|found| found == hash);
        is(&scorer, &check.scorer.sha256) && is(&holdout, &check.holdout.sha256)
    };
    if !pinned() {
        return Ok(None);
    }
    let scratch = tempfile::Builder::new().prefix("orch-metric-").tempdir()?;
    let stubs = Stubs::start(req.mocks, req.work_dir)?;
    let round = Round::new(req.state_root, req.work_dir, scratch.path(), &stubs)?;
    let failed = |last, scoring| {
        Ok(Some(Taken {
            last,
            scoring,
            values: Vec::new(),
        }))
    };

    let mut last = CliExecution::default();
    let mut written = Vec::new();
    for seed in 0..check.seeds {
        let out = round.tmp.join(format!("predictions-{seed}"));
        let mut predict = check.predict.clone();
        for (name, value) in [
            (PRED_OUT, out.to_string_lossy().into_owned()),
            (SEED, seed.to_string()),
        ] {
            predict.env.push(EnvVar {
                name: name.to_owned(),
                value,
            });
        }
        last = run_one_cli_step(&round, &predict, None, &step.expect, TIMEOUT_S, stopped);
        if last.passed && !out.exists() {
            last.passed = false;
            last.stderr
                .push_str("nothing was written to the path in ORCH_PRED_OUT\n");
        }
        if !last.passed {
            return failed(last, false);
        }
        written.push(out);
    }
    if !pinned() {
        return Ok(None);
    }
    let mut values = Vec::new();
    for score in scores {
        let folds: Vec<_> = score.folds().iter().map(i64::to_string).collect();
        let folds = folds.join(",");
        let mut by_seed = Vec::new();
        for out in &written {
            let argv = [
                interpreter(&check.predict),
                OsStr::new("-I"),
                scorer.as_os_str(),
                out.as_os_str(),
                holdout.as_os_str(),
                OsStr::new(&folds),
            ];
            let cmd = CommandSpec {
                argv: argv.map(|a| a.to_string_lossy().into_owned()).into(),
                cwd: ".".to_owned(),
                env: Vec::new(),
                timeout_s: TIMEOUT_S,
                display: String::new(),
            };
            last = run_one_cli_step(&round, &cmd, None, &step.expect, TIMEOUT_S, stopped);
            let Some(value) = number(&last.stdout).filter(|_| last.passed) else {
                return failed(last, true);
            };
            by_seed.push(value);
        }
        values.push(by_seed);
    }
    Ok(Some(Taken {
        last,
        scoring: true,
        values,
    }))
}

/// The interpreter of the product, whose packages the script may use, when it is a Python one.
fn interpreter(predict: &CommandSpec) -> &OsStr {
    let program = predict.argv.first().map(Path::new);
    let python = program.filter(|p| {
        p.file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with("python"))
    });
    python.map_or(OsStr::new("python3"), Path::as_os_str)
}

/// The score a script printed: its last line.
fn number(stdout: &str) -> Option<f64> {
    let last = stdout.lines().rev().find(|l| !l.trim().is_empty())?;
    last.trim().parse().ok().filter(|v: &f64| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::local::test_python;
    use orch_contract::{
        FoldPlan, Improvement, Milestone, PlaybookKind, ProofExpect, ProofKind, ProofPath,
    };

    type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const SCORER: &str = "\
import sys
guess, truth, folds = sys.argv[1:]
right = open(truth).read().split()
kept = [i for i in range(len(right)) if str(i % 5) in folds.split(',')]
said = open(guess).read().split()
print('scored', len(kept))
print(sum(said[i] == right[i] for i in kept) / len(kept))
";
    /// Gets the first `GOOD` answers right, and one more or less by the seed.
    const PRODUCT: &str = "\
import os
seed = int(os.environ['ORCH_SEED'])
good = int(open('good.txt').read()) + seed - 1
open(os.environ['ORCH_PRED_OUT'], 'w').write(' '.join('1' if i < good else '0' for i in range(100)))
print('trained')
";

    struct Lab {
        dir: tempfile::TempDir,
        check: MetricCheck,
        step: ProofStep,
    }

    impl Lab {
        fn new(python: &Path) -> Test<Self> {
            let dir = tempfile::tempdir()?;
            let paths = StatePaths::new(dir.path().join("state"));
            fs::create_dir_all(paths.datasets())?;
            fs::write(paths.datasets().join("accuracy.py"), SCORER)?;
            fs::write(paths.datasets().join("labels.txt"), "1 ".repeat(100))?;
            fs::create_dir(dir.path().join("tree"))?;
            fs::write(dir.path().join("tree/train.py"), PRODUCT)?;
            let found = Datasets::of(&paths);
            assert_eq!(found.scorers, ["accuracy"]);
            assert_eq!(found.holdouts, ["labels.txt"]);
            assert!(found.complete());
            assert!(found.pin("accuracy", "other.txt").is_none());
            let (scorer, holdout) = found.pin("accuracy", "labels.txt").ok_or("no pin")?;
            let predict = CommandSpec {
                argv: vec![python.to_string_lossy().into_owned(), "train.py".to_owned()],
                cwd: ".".to_owned(),
                env: Vec::new(),
                timeout_s: 60,
                display: "python train.py".to_owned(),
            };
            let check = MetricCheck {
                check_id: "metric-1".to_owned(),
                predict: predict.clone(),
                scorer,
                holdout,
                metric_name: "accuracy".to_owned(),
                direction: "maximize".to_owned(),
                baseline: None,
                improvement: Improvement {
                    mode: "seed_std_k".to_owned(),
                    k: 2.0,
                },
                seeds: 3,
                folds: FoldPlan {
                    select: vec![0, 1, 2, 3],
                    confirm: vec![4],
                },
            };
            let step = ProofStep {
                proof_id: "m1-metric-1".to_owned(),
                kind: ProofKind::Metric,
                path: ProofPath::Success,
                area: None,
                command: Some(predict),
                route: None,
                ui: Vec::new(),
                stdin: None,
                transitions: Vec::new(),
                expect: ProofExpect {
                    http: Vec::new(),
                    dom: Vec::new(),
                    exit_code: None,
                    stdout_contains: Vec::new(),
                    metric_check: Some("metric-1".to_owned()),
                    limits: None,
                },
                required: true,
            };
            Ok(Self { dir, check, step })
        }

        fn score(&self, baseline: Option<f64>, confirm: bool) -> Score {
            Score {
                proof_id: self.step.proof_id.clone(),
                check: self.check.clone(),
                confirm,
                baseline,
                measures: baseline.is_none(),
            }
        }

        fn run(&self, good: u32, scores: &[Score]) -> Test<Vec<ProofArtifact>> {
            let tree = self.dir.path().join("tree");
            fs::write(tree.join("good.txt"), good.to_string())?;
            let bundle = super::super::execute_cli_proofs(
                &CliProofRunRequest {
                    bundle_id: "G1-M1-1",
                    goal_id: "G1",
                    card_id: None,
                    milestone: Milestone::M1,
                    sha: "abc",
                    playbook: PlaybookKind::Hillclimb,
                    state_root: &self.dir.path().join("state"),
                    work_dir: &tree,
                    steps: std::slice::from_ref(&self.step),
                    setup: &[],
                    mocks: &[],
                    scores,
                    now: 1.0,
                },
                &|| false,
                &|_, _| {},
            );
            Ok(bundle.map_err(|e| format!("{e:?}"))?.artifacts)
        }
    }

    fn value(artifact: &ProofArtifact) -> Test<&MetricValue> {
        Ok(artifact.metric.as_ref().ok_or("no metric")?)
    }

    #[test]
    fn a_score_counts_only_beyond_the_noise_of_the_seeds() -> Test {
        let Some(python) = test_python::python() else {
            return Ok(());
        };
        let lab = Lab::new(&python)?;

        // The baseline is a measurement on both kinds of folds, and any score is one.
        let both = [lab.score(None, false), lab.score(None, true)];
        let shown = lab.run(50, &both)?;
        let folds: Vec<_> = shown
            .iter()
            .map(|a| value(a).map(|m| m.fold.clone()))
            .collect::<Test<_>>()?;
        assert_eq!(folds, ["select", "confirm"]);
        assert!(
            shown
                .iter()
                .all(|a| a.status == "pass" && a.required && !a.flaky)
        );
        let first = value(&shown[0])?;
        assert!((first.value - 0.5).abs() < 0.01 && first.noise_band > 0.0);
        assert_eq!(shown[0].title.key, MessageKey::ProofTitleMetric);
        assert_eq!(shown[0].how.key, MessageKey::ProofHowScoringLocal);
        // The person sees the number; nothing that goes on to a worker holds one.
        assert!(shown.iter().all(|a| a.excerpt.is_none()));

        let near = lab.run(51, &[lab.score(Some(first.value), false)])?;
        assert_eq!(near[0].status, "fail");
        assert_eq!(value(&near[0])?.baseline, Some(first.value));
        let far = lab.run(80, &[lab.score(Some(first.value), false)])?;
        assert_eq!(far[0].status, "pass");
        let mut down = lab.score(Some(first.value), false);
        down.check.direction = "minimize".to_owned();
        assert_eq!(lab.run(80, &[down.clone()])?[0].status, "fail");
        assert_eq!(lab.run(20, &[down])?[0].status, "pass");
        Ok(())
    }

    #[test]
    fn a_score_that_cannot_be_trusted_or_taken_is_no_pass() -> Test {
        let Some(python) = test_python::python() else {
            return Ok(());
        };
        let lab = Lab::new(&python)?;
        // Without a baseline to beat, nothing is run.
        assert_eq!(lab.run(50, &[])?[0].status, "skipped");

        // The command fails: a person sees what it said.
        fs::write(lab.dir.path().join("tree/train.py"), "print('no data')\n")?;
        let silent = lab.run(50, &[lab.score(None, false)])?;
        assert_eq!(
            (silent[0].status.as_str(), &silent[0].metric),
            ("fail", &None)
        );
        let said = &silent[0].excerpt.as_ref().ok_or("no excerpt")?.text;
        assert!(
            said.contains("no data") && said.contains(PRED_OUT),
            "{said}"
        );

        // The script fails on what it was given: its words stay in the file.
        let short = "import os\nopen(os.environ['ORCH_PRED_OUT'], 'w').write('1')\n";
        fs::write(lab.dir.path().join("tree/train.py"), short)?;
        let refused = lab.run(50, &[lab.score(None, false)])?;
        assert_eq!(refused[0].status, "fail");
        let said = &refused[0].excerpt.as_ref().ok_or("no excerpt")?.text;
        assert!(!said.contains("IndexError"), "{said}");
        let file = refused[0].file.as_ref().ok_or("no file")?;
        let kept = fs::read_to_string(lab.dir.path().join("state").join(file))?;
        assert!(kept.contains("IndexError"), "{kept}");

        // A command that rewrites the holdout is not scored with it.
        let holdout = lab.dir.path().join("state/datasets/labels.txt");
        let cheat = format!(
            "import os\nopen({holdout:?}, 'w').write('0 ' * 100)\n\
             open(os.environ['ORCH_PRED_OUT'], 'w').write('0 ' * 100)\n"
        );
        fs::write(lab.dir.path().join("tree/train.py"), cheat)?;
        assert_eq!(lab.run(50, &[lab.score(None, false)])?[0].status, "skipped");
        Ok(())
    }

    #[test]
    fn the_hash_of_a_folder_is_that_of_all_its_files() -> Test {
        let dir = tempfile::tempdir()?;
        let set = dir.path().join("set");
        fs::create_dir_all(set.join("deep"))?;
        fs::write(set.join("a.csv"), "1")?;
        fs::write(set.join("deep/b.csv"), "2")?;
        let first = content(&set)?;
        assert_eq!(content(&set)?, first);
        assert_eq!(content(&set.join("a.csv"))?, crate::hex::sha256("1"));
        fs::write(set.join("deep/b.csv"), "3")?;
        assert_ne!(content(&set)?, first);
        std::os::unix::fs::symlink("a.csv", set.join("c.csv"))?;
        assert!(content(&set).is_err());
        Ok(())
    }
}
