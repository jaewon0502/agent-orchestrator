"""Review fixes, integration cluster, unit level (R6, R7, R10/R17/R39/R77, R25, R35, R43/R74,
R98, R108, and the detection error of R18/R26/R45).

No real CLI, docker or keychain: fake exec functions, fake runs and temp repos only.
"""

from __future__ import annotations

import json
import os
import sys
import threading
import time
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from orch import redact
from orch.attempt import AttemptSetupError, _served_model
from orch.gitops import Canonical
from orch.human import render
from orch.judge import JUDGE_NOT_STARTED, run_judge
from orch.manager import __main__ as main_mod
from orch.manager import schedule
from orch.paths import Paths
from orch.runners import DockerLocalBackend
from orch.runners.base import STOPPED_KO, CommandPlan, R2Result, StoppableBackend
from orch.store import db
from orch.store.repo import AttemptUsage
from test_attempt import Env, init_line, result_line, tool_result_line, tool_use_line
from test_judge import PASS_OUT, FakeRun, claude, claude_events, codes, make_plan, make_snapshot
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)
from test_runners import FakeExec, make_job

# --------------------------------------------------------------------------- R10/R17/R77: R2 stop


class SlowBackend:
    """An R2 backend whose job runs until it is cancelled (or 10 s pass)."""

    def __init__(self) -> None:
        self.started = threading.Event()
        self.release = threading.Event()
        self.runs: list[str] = []
        self.cancelled: list[str] = []

    def describe(self) -> dict[str, object]:
        return {"kind": "slow"}

    def run(self, job: Any) -> R2Result:
        self.runs.append(job.job_id)
        self.started.set()
        self.release.wait(10)
        return R2Result(job_id=job.job_id, results=())

    def cancel(self, job_id: str) -> bool:
        self.cancelled.append(job_id)
        self.release.set()
        return True


def test_stoppable_backend_does_not_start_a_job_under_a_stop(tmp_path: Path) -> None:
    slow, stop = SlowBackend(), threading.Event()
    stop.set()
    res = StoppableBackend(slow, stop).run(make_job(tmp_path))
    assert res.infra_error == STOPPED_KO and res.results == ()
    assert slow.runs == []


def test_stoppable_backend_cancels_the_running_job(tmp_path: Path) -> None:
    slow, stop = SlowBackend(), threading.Event()
    job = make_job(tmp_path)
    out: list[R2Result] = []
    t = threading.Thread(target=lambda: out.append(StoppableBackend(slow, stop, poll_s=0.01).run(job)))
    t.start()
    assert slow.started.wait(5)
    t0 = time.monotonic()
    stop.set()
    t.join(5)
    assert not t.is_alive() and time.monotonic() - t0 < 3
    assert slow.cancelled == [job.job_id]
    assert out[0].infra_error == STOPPED_KO  # what ran says nothing about the tests


def test_docker_cancel_kills_the_container_and_reports_the_stop(tmp_path: Path) -> None:
    in_cmd, killed = threading.Event(), threading.Event()

    def slow_cmd(call: Any) -> tuple[int, bytes, bytes]:
        in_cmd.set()
        killed.wait(10)
        return 137, b"", b"killed\n"

    def kill(call: Any) -> tuple[int, bytes, bytes]:
        killed.set()
        return 0, b"", b""

    fake = FakeExec(overrides={"exec-cmd": slow_cmd, "kill": kill})
    backend = DockerLocalBackend(fake)
    job = make_job(tmp_path)
    assert backend.cancel(job.job_id) is False  # not running
    out: list[R2Result] = []
    t = threading.Thread(target=lambda: out.append(backend.run(job)))
    t.start()
    assert in_cmd.wait(5)
    assert backend.cancel(job.job_id) is True
    t.join(10)
    assert not t.is_alive()
    assert out[0].infra_error == STOPPED_KO
    keys = fake.keys()
    assert "kill" in keys and keys[-1] == "rm"  # the container is still removed
    assert backend.cancel(job.job_id) is False  # finished jobs are forgotten


def test_docker_job_cancelled_before_its_tests_runs_no_test(tmp_path: Path) -> None:
    holder: dict[str, Any] = {}

    def create(call: Any) -> tuple[int, bytes, bytes]:
        holder["backend"].cancel("A1-acc")
        return 0, b"", b""

    fake = FakeExec(overrides={"create": create})
    holder["backend"] = backend = DockerLocalBackend(fake)
    two = (
        CommandPlan(argv=("pytest", "-q"), junit_path="/out/junit-1.xml"),
        CommandPlan(argv=("pytest", "-q"), junit_path="/out/junit-2.xml"),
    )
    res = backend.run(make_job(tmp_path, *two))
    assert res.infra_error == STOPPED_KO
    assert "exec-cmd" not in fake.keys() and fake.keys()[-1] == "rm"


# --------------------------------------------------------------------------- R39/R43/R74: judges


def test_run_judge_under_a_stop_does_not_launch(tmp_path: Path) -> None:
    stop = threading.Event()
    stop.set()
    plan = make_plan(tmp_path, make_snapshot(tmp_path), stop_event=stop)
    fake = FakeRun(claude_events(PASS_OUT))
    res = run_judge(plan, adapter=claude(), run=fake, clock=lambda: 1e6, live_pgids=lambda p: [])
    assert fake.calls == []
    assert JUDGE_NOT_STARTED in codes(res) and not res.counts_as_failure


def test_run_judge_is_wrapped_stoppable_and_reports_its_group(tmp_path: Path) -> None:
    stop = threading.Event()
    plan = make_plan(tmp_path, make_snapshot(tmp_path), stop_event=stop, parent_pid=os.getpid())
    fake = FakeRun(claude_events(PASS_OUT))
    groups: list[int] = []
    res = run_judge(
        plan, adapter=claude(), run=fake, clock=lambda: 1e6, live_pgids=lambda p: [], on_spawn=groups.append
    )
    assert res.verdict is not None and not res.problems
    launch, kw = fake.calls[0]
    argv = list(launch.argv)
    # §2.1: the judge CLI runs under the self-deadline wrapper with the manager as parent.
    assert argv[0] == sys.executable and "--parent" in argv
    assert argv[argv.index("--parent") + 1] == str(os.getpid())
    assert "--model" in argv  # the CLI's own argv follows
    assert kw["stop_event"] is stop
    kw["on_spawn"](SimpleNamespace(pgid=4321, pid=4321))
    assert groups == [4321]


# --------------------------------------------------------------------------- R7: served model


def test_served_model_is_the_requested_one_not_a_helper() -> None:
    served = ("claude-haiku-4-5", "claude-sonnet-5-20260101")
    assert _served_model(served, "sonnet") == "claude-sonnet-5-20260101"
    assert _served_model(served, "claude-haiku-4-5") == "claude-haiku-4-5"
    assert _served_model(("x-1", "x-2"), "other") == "x-1"
    assert _served_model((), "sonnet") is None


# --------------------------------------------------------------------------- R25: exe check


def test_missing_cli_executable_is_a_setup_error(tmp_path: Path) -> None:
    e = Env(tmp_path)
    with pytest.raises(AttemptSetupError):
        e.run(e.plan(exe=str(tmp_path / "bin" / "gone")))
    os.chmod(e.exe, 0o600)
    with pytest.raises(AttemptSetupError):
        e.run()
    assert not e.worktree.exists()  # nothing was set up


# --------------------------------------------------------------------------- R108: snapshot lock


def test_attempt_snapshots_read_the_worktree_outside_the_repo_lock(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    e = Env(tmp_path)
    lock_free: list[bool] = []
    real = Canonical.collect_tree

    def probing(self: Canonical, workdir: Any, **kw: Any) -> str:
        try:
            with self.lock(timeout=0):
                lock_free.append(True)
        except Exception:
            lock_free.append(False)
        return real(self, workdir, **kw)

    monkeypatch.setattr(Canonical, "collect_tree", probing)
    e.fake([init_line(e.worktree), result_line()], write_files={"src/new.py": "X = 1\n"})
    res = e.run()
    assert res.result_tree is not None and lock_free and all(lock_free), lock_free


def test_snapshot_wip_takes_a_collected_tree(tmp_path: Path) -> None:
    e = Env(tmp_path)
    c = e.canonical
    dest = tmp_path / "wt"
    c.materialize(e.start_tree, dest)
    (dest / "README.md").write_text("progress\n", encoding="utf-8")
    tree = c.collect_tree(dest, base_tree=e.start_tree)
    (dest / "README.md").write_text("later\n", encoding="utf-8")  # not read again
    with c.lock():
        snap = c.snapshot_wip(dest, "A9", e.base, tree=tree)
    assert snap.changed and snap.tree == tree
    assert c.ref_value("refs/orch/wip/A9") == snap.commit


# --------------------------------------------------------------------------- R6: redaction, leaks

PEM = (
    "-----BEGIN RSA PRIVATE KEY-----\n"
    "MIIEowIBAAKCAQEAx1z2Y3w4v5u6t7s8r9q0p1o2n3m4l5k6j7i8h9g0f1e2d3c4\n"
    "b5a6Z7Y8X9W0V1U2T3S4R5Q6P7O8N9M0L1K2J3I4H5G6F7E8D9C0B1A2zyxwvuts\n"
    "-----END RSA PRIVATE KEY-----"
)
AWS_SECRET = "wJalrXUtnFEMI/K7MDENG/" + "bPxRfiCYEXAMPLEKEY"


def test_pem_private_keys_are_found_whole() -> None:
    text = f"log line\n{PEM}\nafter\n"
    (f,) = redact.find(text)
    assert f.kind == "private_key" and text[f.start : f.end] == PEM
    assert redact.DEFAULT.redact(text) == "log line\n[REDACTED:private_key]\nafter\n"
    dumped = json.dumps({"content": text})  # a stream event: line breaks as "\n"
    (g,) = redact.find(dumped)
    assert g.kind == "private_key" and dumped[g.start : g.end].endswith("PRIVATE KEY-----")
    cut = PEM.split("-----END")[0]  # a truncated tail still covers the key lines
    (h,) = redact.find(cut)
    assert cut[h.start : h.end].rstrip().endswith("zyxwvuts")


def test_aws_secret_access_key_values_are_found() -> None:
    for text in (f"aws_secret_access_key = {AWS_SECRET}\n", f'{{"AWS_SECRET_ACCESS_KEY": "{AWS_SECRET}"}}'):
        (f,) = redact.find(text)
        assert f.kind == "aws_secret_access_key" and text[f.start : f.end] == AWS_SECRET


def _env_with(tmp_path: Path, rel: str, text: str) -> Env:
    from test_attempt import sh_git

    e = Env(tmp_path)
    src = tmp_path / "source"
    (src / rel).parent.mkdir(parents=True, exist_ok=True)
    (src / rel).write_text(text, encoding="utf-8")
    sh_git(src, "add", "-A")
    sh_git(src, "commit", "-qm", "fixture")
    e.canonical.run(["fetch", "-q", str(src), "+refs/heads/main:refs/heads/main"])
    e.base = e.canonical.rev_parse("refs/heads/main")
    e.start_tree = e.canonical.tree_of(e.base)
    return e


def test_a_pem_key_from_the_repo_echoed_by_a_tool_is_not_a_leak(tmp_path: Path) -> None:
    e = _env_with(tmp_path, "fixtures/key.pem", PEM + "\n")
    e.fake(
        [
            init_line(e.worktree),
            tool_use_line(1, "cat fixtures/key.pem"),
            tool_result_line(1, PEM),
            result_line(),
        ],
        write_files={"src/new.py": "X = 1\n"},
    )
    res = e.run()
    assert res.leak_findings == (), res.leak_findings


def test_a_new_pem_key_in_the_stream_is_a_leak(tmp_path: Path) -> None:
    e = Env(tmp_path)
    e.fake(
        [init_line(e.worktree), tool_use_line(1, "cat ~/key"), tool_result_line(1, PEM), result_line()],
        write_files={"src/new.py": "X = 1\n"},
    )
    res = e.run()
    assert [f.kind for f in res.leak_findings] == ["private_key"]


def test_worker_secret_paths_are_the_existing_ones(tmp_path: Path) -> None:
    (tmp_path / ".ssh").mkdir()
    (tmp_path / ".gemini").mkdir()
    (tmp_path / ".netrc").write_text("machine x\n", encoding="utf-8")
    got = main_mod.worker_secret_paths(home=tmp_path)
    assert set(got) == {tmp_path / ".ssh", tmp_path / ".gemini", tmp_path / ".netrc"}
    assert tmp_path / ".gemini" not in main_mod.worker_secret_paths(home=tmp_path, skip=(".gemini",))


def test_production_adapters_get_the_secret_paths(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    seen: dict[str, Any] = {}
    secret = tmp_path / ".ssh"
    monkeypatch.setattr(main_mod, "worker_secret_paths", lambda *, skip=(): (secret, *skip))
    monkeypatch.setattr(main_mod, "Manager", lambda paths, **kw: seen.update(kw))
    monkeypatch.setattr(main_mod, "mac_measure", lambda: None)
    paths = Paths(tmp_path / "c", tmp_path / "s")
    main_mod.build(paths)
    assert seen["adapters"]["claude"].secret_paths == (secret,)
    # agy runs in orch's login homes (owner decision 2026-12-07): the person's own ~/.gemini
    # is a secret path like the rest, and the adapter's default home is login home 1.
    assert seen["adapters"]["agy"].secret_paths == (secret,)
    assert seen["adapters"]["agy"].login_home == paths.agy_home(1)


# --------------------------------------------------------------------------- R35, detection codes


def test_keep_awake_runs_caffeinate_for_the_manager_on_macos() -> None:
    calls: list[tuple[list[str], dict]] = []

    def popen(argv: list[str], **kw: Any) -> str:
        calls.append((argv, kw))
        return "proc"

    assert main_mod.keep_awake(platform="darwin", exe=sys.executable, popen=popen) == "proc"
    ((argv, kw),) = calls
    assert argv == [sys.executable, "-i", "-w", str(os.getpid())] and kw["close_fds"]
    assert main_mod.keep_awake(platform="linux", exe=sys.executable, popen=popen) is None
    assert main_mod.keep_awake(platform="darwin", exe="/nonexistent/caffeinate", popen=popen) is None

    def failing(argv: list[str], **kw: Any) -> str:
        raise OSError("no")

    assert main_mod.keep_awake(platform="darwin", exe=sys.executable, popen=failing) is None
    assert len(calls) == 1


def test_detection_failure_carries_its_codes() -> None:
    probs = (SimpleNamespace(code="timeout"), SimpleNamespace(code="exe_launch_failed"))
    bad = SimpleNamespace(ok=False, exe=None, problems=probs)
    store = SimpleNamespace(ensure_pinned=lambda capability: bad)  # orch.cliver stand-in
    with pytest.raises(main_mod.DetectionFailed) as ei:
        main_mod.PinnedExe(store)("claude")
    assert str(ei.value) == "claude: timeout; exe_launch_failed"  # the message stays
    assert [p.code for p in ei.value.problems] == ["timeout", "exe_launch_failed"]
    assert isinstance(ei.value, RuntimeError)
    hu = schedule.HarnessUnavailable.from_error("claude", ei.value)
    assert hu.transient  # a slow --version does not turn the harness off


# --------------------------------------------------------------------------- R98: shed waste


def test_shed_waste_is_added_up_and_shown(tmp_path: Path) -> None:
    conn = db.open_db(tmp_path / "state.db")
    db.migrate(conn)
    assert schedule.shed_waste(None) == {"tokens": 0, "usd_est": None}
    w = schedule.shed_waste(AttemptUsage(tokens_in=1000, tokens_out=200, cache_read_tokens=50, usd_est=0.25))
    assert w == {"tokens": 1250, "usd_est": 0.25}
    with conn:
        schedule.add_shed_waste(conn, w, now=1.0)
        schedule.add_shed_waste(conn, {"tokens": 10, "usd_est": 0.5}, now=2.0)
    total = json.loads(
        conn.execute("SELECT value FROM kv WHERE key = ?", (render.SHED_WASTE_KV,)).fetchone()[0]
    )
    assert total["attempts"] == 2 and total["tokens"] == 1260 and total["usd_est"] == 0.75
    view = render.load_top_view(conn, now=3.0)
    assert (view.shed_waste_attempts, view.shed_waste_tokens) == (2, 1260)
    assert "덜어내기 낭비 시도 2개 · 토큰 1,260" in render.render_top(view, color=False)
    empty = render.TopView(now=0.0, merged=0, running=0, judging=0, merge_queue=0)
    assert "덜어내기 낭비" not in render.render_top(empty, color=False)
