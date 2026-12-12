//! The selected executable is always the synthetic fixture, including the login probe.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use orch::codex::Codex;
use orch_engine::gitops::{Canonical, CollectOpts, Git, GitOptions, Run, WIP_PREFIX};
use orch_engine::manager::cli::{Adapter, CliWorker, Failure, Request, Response, Usage, Workspace};
use orch_engine::manager::ports::{Work, WorkResult, Worker, WorkerFailure};
use orch_engine::manager::worker_status::parse_worker_status;
use orch_engine::mergeq::MAIN_REF;
use orch_engine::model::{Card, CardKind, CardSpec, CardState};
use orch_engine::router::Offering;

const RULES: [&str; 3] = ["AGENTS.md", "nested/AgEntS.md", ".codex/config.toml"];

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn private_dir(path: PathBuf) -> PathBuf {
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path.canonicalize().unwrap()
}

fn compile_fake(root: &Path) -> PathBuf {
    let exe = root.join("fake-worker");
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../orch-engine/tests/fixtures/fake_codex.rs");
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "-Dwarnings"])
            .arg(source)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap()
            .success()
    );
    exe
}

fn repository(root: &Path) -> (Canonical, String, String) {
    let git = Git::new(&root.join("global"), GitOptions::default()).unwrap();
    let repo = Canonical::new(git, &root.join("canonical.git"));
    repo.run(
        &["init", "--bare", "--initial-branch=main", "--template="],
        Run::default(),
    )
    .unwrap();
    let source = root.join("source");
    for rule in RULES {
        let file = source.join(rule);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "preserve\n").unwrap();
    }
    let tree = repo.collect_tree(&source, &CollectOpts::default()).unwrap();
    let base = repo.commit_for_tree(&tree, None).unwrap();
    repo.set_ref(MAIN_REF, &base).unwrap();
    (repo, base, tree)
}

// Observe the request and response at the adapter boundary. The worker consumes
// the original response and independently produces its private Collected result.
struct Observe(Codex);

impl Adapter for Observe {
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure> {
        self.0.workspace(offering)
    }

    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        for rule in RULES {
            assert!(!req.workdir.join(rule).exists());
        }
        let blocked = req.prompt.contains("FAKE_BLOCK");
        let response = self.0.invoke(req)?;
        let report = parse_worker_status(&response.message.as_str().into()).unwrap();
        assert_eq!(report.status, if blocked { "blocked" } else { "done" });
        assert_eq!(
            report.blocked_reason.as_deref(),
            blocked.then_some("missing_env")
        );
        assert_eq!(
            response.usage,
            Usage {
                input: 240,
                cache_read: 100,
                output: 25,
                ..Usage::default()
            }
        );
        Ok(response)
    }
}

#[test]
fn codex_worker_snapshots_only_completed_turns() {
    let id = RandomState::new().hash_one(());
    let root = Scratch(private_dir(
        std::env::temp_dir().join(format!("orch-coupling-{id:016x}")),
    ));
    let exe = compile_fake(&root.0);
    let (git, base, start) = repository(&root.0);
    let original = git.ls_tree(&start).unwrap();
    assert_eq!(original.len(), RULES.len());
    let seats = ["first", "second"].map(|name| private_dir(root.0.join(name)));
    let offering = Offering {
        id: Offering::make_id("codex", "codex_chatgpt", "writer", Some("high")),
        harness: "codex".into(),
        route: "codex_chatgpt".into(),
        model_alias: "writer".into(),
        model: "test-model".into(),
        effort: Some("high".into()),
        model_vendor: "openai".into(),
        limit_owner: "openai:subscription".into(),
    };
    let adapter = Codex::new(&exe, &offering, &seats).unwrap();
    let [first, second] = seats.each_ref().map(|p| File::open(p).unwrap());
    first.try_lock().unwrap();
    assert_eq!(adapter.has_free_home(), Ok(true));
    // A second process can take the last seat after the admission probe.
    second.try_lock().unwrap();
    assert_eq!(adapter.has_free_home(), Ok(false));

    let mut worker = CliWorker {
        adapter: Observe(adapter),
        worktrees: private_dir(root.0.join("work")),
    };
    let mut run = |attempt_id: &str, mode: &str| {
        let mut spec = CardSpec::new(
            "notes",
            CardKind::Chore,
            "Notes",
            &format!("Write notes.txt {mode}"),
        );
        spec.owns_paths.push("notes.txt".into());
        let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Running);
        worker.run(Work {
            git: &git,
            card: &card,
            cards: std::slice::from_ref(&card),
            goal_prompt: "Document the work",
            full_test: None,
            handoff: None,
            e2e_after_build: false,
            attempt_id,
            offering: &offering,
            effort: offering.effort.as_deref(),
            base_sha: &base,
            start_tree: &start,
            seed_tree: None,
        })
    };

    assert!(matches!(
        run("A1", ""),
        WorkResult::Infra(WorkerFailure::Transient)
    ));
    second.unlock().unwrap();
    for (attempt, mode, notes) in [
        ("A2", "", Some("done\n")),
        ("A3", "FAKE_BLOCK", Some("blocked\n")),
        ("A4", "FAKE_NO_CHANGE", None),
    ] {
        assert!(
            matches!(run(attempt, mode), WorkResult::Collected(_)),
            "{attempt}"
        );
        let mut entries = git.ls_tree(&format!("{WIP_PREFIX}{attempt}")).unwrap();
        let note = entries.remove(OsStr::new("notes.txt"));
        assert_eq!(
            note.map(|e| e.oid),
            notes.map(|s| git.blob_id(s.as_bytes()).unwrap())
        );
        assert_eq!(entries, original);
    }
    assert!(matches!(
        run("A5", "FAKE_LOGIN_REQUIRED"),
        WorkResult::Infra(WorkerFailure::LoginRequired)
    ));
    for attempt in ["A1", "A5"] {
        assert!(
            git.ref_value(&format!("{WIP_PREFIX}{attempt}"))
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(worker.adapter.0.has_free_home(), Ok(true));
    first.unlock().unwrap();
    assert_eq!(fs::read_dir(worker.worktrees).unwrap().count(), 0);
    assert_eq!(git.rev_parse(MAIN_REF).unwrap(), base);
}
