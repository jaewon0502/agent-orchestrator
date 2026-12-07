#!/usr/bin/env python3
"""Run the test suite on several pytest processes at once (stdlib only).

Every test file is one job: ``<pytest> -q -p no:cacheprovider <file>`` in its own process
group, with its own ``--basetemp`` and a per-job timeout. A few long files are split into
chunks of test ids. Jobs start longest first, using the wall times of earlier full runs
(``.test-timings.json`` at the repo root, gitignored; file size stands in for files never
timed). At the end one summary: totals, each failing test id with the tail of its output,
the skipped tests grouped by their skip reason (so a green run still shows which optional
suites, such as the Docker R2 tests, never ran), and the slowest jobs. Exit code 0 when
everything passed, 1 on any failure, error or timeout, 5 when nothing ran.

    python3 scripts/test_parallel.py                      # all of tests/
    python3 scripts/test_parallel.py -n 16                # 16 worker processes
    python3 scripts/test_parallel.py tests/e2e -k flow    # some paths; -k/-m go to pytest
    python3 scripts/test_parallel.py -- --tb=long         # everything after -- goes to pytest
    python3 scripts/test_parallel.py --pytest "python3 -m pytest"
"""

from __future__ import annotations

import argparse
import json
import math
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import xml.etree.ElementTree as ET
from concurrent.futures import Future, ThreadPoolExecutor, as_completed
from dataclasses import dataclass, field
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
CACHE = REPO / ".test-timings.json"
MAX_DEFAULT_WORKERS = 16
#: A file expected to take longer than this share of the ideal wall time (all estimates
#: / workers), and at least SPLIT_MIN_SECONDS, runs as chunks of its test ids.
SPLIT_SHARE = 0.5
SPLIT_MIN_SECONDS = 20.0
TAIL_LINES = 15
SLOWEST = 8
#: Skip reasons longer than this are cut in the summary.
REASON_MAX = 160


@dataclass
class Job:
    key: str  # cache key: the file, or "file#i/n" for a chunk
    file: str
    targets: list[str]  # what pytest gets: the file, or the chunk's node ids
    estimate: float = 0.0


@dataclass
class Result:
    job: Job
    seconds: float
    rc: int | None  # None: timed out
    passed: int = 0
    skipped: int = 0
    skip_reasons: list[str] = field(default_factory=list)  # one per skipped test (JUnit message)
    failed: list[tuple[str, str]] = field(default_factory=list)  # (node id, short output)
    errors: list[tuple[str, str]] = field(default_factory=list)
    problem: str = ""  # set when the job itself broke (timeout, crash, no report)

    @property
    def ok(self) -> bool:
        return not (self.failed or self.errors or self.problem)


def default_pytest() -> list[str]:
    return ["pytest"] if shutil.which("pytest") else [sys.executable, "-m", "pytest"]


def _hidden(rel: Path) -> bool:
    return any(part.startswith(".") for part in rel.parts)


def find_test_files(paths: list[str]) -> list[str]:
    """Test files under ``paths`` (default ``tests``), as repo-relative posix paths."""
    found: set[str] = set()
    for raw in paths or [str(REPO / "tests")]:
        p = Path(raw)
        p = p if p.is_absolute() else Path.cwd() / p
        if p.is_dir():
            # Hidden dirs below p only: the checkout itself may sit under one (a .claude worktree).
            hits = [f for f in p.rglob("test_*.py") if not _hidden(f.relative_to(p))]
        elif p.is_file():
            hits = [p]
        else:
            raise SystemExit(f"test_parallel: no such file or directory: {raw}")
        for f in hits:
            if not f.resolve().is_relative_to(REPO):
                raise SystemExit(f"test_parallel: not under the repository: {raw}")
            found.add(f.resolve().relative_to(REPO).as_posix())
    return sorted(found)


def load_cache() -> dict[str, float]:
    try:
        data = json.loads(CACHE.read_text(encoding="utf-8"))
        return {str(k): float(v) for k, v in data.items()}
    except (OSError, ValueError, AttributeError, TypeError):
        return {}


def save_cache(cache: dict[str, float]) -> None:
    tmp = CACHE.with_name(CACHE.name + ".tmp")
    try:
        tmp.write_text(json.dumps(dict(sorted(cache.items())), indent=0) + "\n", encoding="utf-8")
        os.replace(tmp, CACHE)
    except OSError as e:
        print(f"test_parallel: timing cache not saved: {e}", file=sys.stderr)


def collect_ids(pytest: list[str], file: str, extra: list[str]) -> list[str]:
    """Node ids of one file (``--collect-only -q``); empty if collection fails."""
    cmd = [*pytest, "-q", "-p", "no:cacheprovider", "--collect-only", *extra, file]
    try:
        out = subprocess.run(
            cmd, cwd=REPO, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=120
        )
    except (OSError, subprocess.TimeoutExpired):
        return []
    if out.returncode != 0:
        return []
    return [line for line in out.stdout.splitlines() if line.startswith(file + "::")]


def plan_jobs(
    files: list[str], cache: dict[str, float], pytest: list[str], extra: list[str], workers: int, split: bool
) -> list[Job]:
    """One job per file, long files split in chunks; sorted longest first."""
    sizes = {f: (REPO / f).stat().st_size for f in files}
    known = [f for f in files if f in cache]
    # Seconds per byte from timed files, so untimed files sort among them by size.
    rate = sum(cache[f] for f in known) / max(1, sum(sizes[f] for f in known)) if known else 1e-4
    est = {f: cache.get(f, sizes[f] * rate) for f in files}
    # Longest first ends close to the ideal (all work / workers) when no job is much
    # longer than half of it: only files above that are split.
    target = max(SPLIT_MIN_SECONDS, SPLIT_SHARE * sum(est.values()) / workers)
    want = {f: min(workers, math.ceil(est[f] / target)) for f in known if split and est[f] > target}
    ids: dict[str, list[str]] = {}
    if want:
        with ThreadPoolExecutor(max_workers=len(want)) as pool:
            ids = dict(zip(want, pool.map(lambda f: collect_ids(pytest, f, extra), want), strict=True))
    jobs: list[Job] = []
    for f in files:
        chunks = min(want.get(f, 1), len(ids.get(f, ())))
        if chunks < 2:
            jobs.append(Job(f, f, [f], est[f]))
            continue
        for i in range(chunks):
            part = ids[f][i::chunks]  # interleaved: neighbours (often equally slow) spread out
            jobs.append(Job(f"{f}#{i + 1}/{chunks}", f, part, est[f] / chunks))
    jobs.sort(key=lambda j: (-j.estimate, j.key))
    return jobs


def node_id(file: str, classname: str, name: str) -> str:
    """Rebuild a pytest node id from a JUnit ``classname``/``name`` pair."""
    if not classname:  # a collection error: name is the dotted module
        return file
    module = file[:-3].replace("/", ".") if file.endswith(".py") else file
    parts = [file]
    if classname.startswith(module + "."):
        parts += classname[len(module) + 1 :].split(".")
    elif classname != module:
        parts.append(classname)
    return "::".join([*parts, name])


def short_output(text: str, message: str = "") -> str:
    lines = [ln for ln in (text or "").rstrip().splitlines() if ln.strip()]
    tail = lines[-TAIL_LINES:]
    if not tail and message:
        tail = message.splitlines()[:TAIL_LINES]
    return "\n".join(tail)


def skip_reason(message: str, text: str) -> str:
    """One line per skip reason: pytest's JUnit ``message`` ("opt-in: set X=1"), else the
    text after the ``file:line:`` prefix of the element's text."""
    reason = " ".join(message.split())
    if not reason:
        first = (text.strip().splitlines() or [""])[0]
        reason = first.split(": ", 1)[1] if first.count(":") >= 2 and ": " in first else first
        reason = " ".join(reason.split())
    reason = reason.removeprefix("Skipped: ")
    reason = reason or "(no reason given)"
    return reason if len(reason) <= REASON_MAX else reason[: REASON_MAX - 1] + "…"


def skip_lines(results: list[Result]) -> list[str]:
    """``skipped by reason:`` and one ``<count>  <reason>`` line per reason, most first."""
    counts: dict[str, int] = {}
    for r in results:
        for reason in r.skip_reasons:
            counts[reason] = counts.get(reason, 0) + 1
    if not counts:
        return []
    rows = sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))
    return ["skipped by reason:", *(f"  {n:4d}  {reason}" for reason, n in rows)]


def read_junit(path: Path, res: Result) -> bool:
    try:
        root = ET.parse(path).getroot()
    except (OSError, ET.ParseError):
        return False
    for case in root.iter("testcase"):
        nid = node_id(res.job.file, case.get("classname", ""), case.get("name", ""))
        failure, error = case.find("failure"), case.find("error")
        if failure is not None:
            res.failed.append((nid, short_output(failure.text or "", failure.get("message", ""))))
        elif error is not None:
            res.errors.append((nid, short_output(error.text or "", error.get("message", ""))))
        elif (skipped := case.find("skipped")) is not None:
            res.skipped += 1
            res.skip_reasons.append(skip_reason(skipped.get("message", ""), skipped.text or ""))
        else:
            res.passed += 1
    return True


class Runner:
    def __init__(self, pytest: list[str], extra: list[str], timeout: float, workdir: Path):
        self.pytest, self.extra, self.timeout, self.workdir = pytest, extra, timeout, workdir
        self.procs: dict[int, subprocess.Popen] = {}
        self.lock = threading.Lock()
        self.stopping = False

    def run(self, n: int, job: Job) -> Result:
        log, junit = self.workdir / f"{n}.log", self.workdir / f"{n}.xml"
        # Each job its own --basetemp: pytest processes sharing the default pytest-of-<user>
        # root race in its end-of-session cleanup (exit 1 with every test passed).
        base = self.workdir / f"t{n}"
        cmd = [*self.pytest, "-q", "-p", "no:cacheprovider", f"--junitxml={junit}", f"--basetemp={base}"]
        cmd += [*self.extra, *job.targets]
        start = time.monotonic()
        with open(log, "wb") as out:
            with self.lock:
                if self.stopping:
                    return Result(job, 0.0, None, problem="not run (interrupted)")
                try:
                    # Own process group: a timeout or Ctrl-C also ends what the tests started.
                    proc = subprocess.Popen(
                        cmd,
                        cwd=REPO,
                        stdin=subprocess.DEVNULL,
                        stdout=out,
                        stderr=subprocess.STDOUT,
                        process_group=0,
                    )
                except OSError as e:
                    return Result(job, 0.0, None, problem=f"pytest did not start: {e}")
                self.procs[n] = proc
            try:
                rc: int | None = proc.wait(timeout=self.timeout)
            except subprocess.TimeoutExpired:
                rc = None
                kill_groups([proc])
            finally:
                with self.lock:
                    self.procs.pop(n, None)
        res = Result(job, time.monotonic() - start, rc)
        shutil.rmtree(base, ignore_errors=True)  # the tests' files; the rest goes with the workdir
        output = log.read_text(encoding="utf-8", errors="replace")
        if self.stopping and rc != 0:
            res.problem = "stopped (interrupted)"
            return res
        if rc is None:
            res.problem = f"timed out after {self.timeout:.0f}s"
        reported = read_junit(junit, res) if rc is not None else False
        if rc == 2 and reported and any(nid == job.file for nid, _ in res.errors):
            pass  # a collection error: already an ERROR line with its output, not a broken job
        elif rc is not None and rc not in (0, 1, 5):
            res.problem = f"pytest exit code {rc}"
        elif rc == 1 and reported and res.ok:
            res.problem = "pytest exit code 1 without a failing test"
        elif rc is not None and not reported and rc != 5:
            res.problem = f"no JUnit report (exit code {rc})"
        if res.problem:
            res.problem += "\n" + short_output(output)
        return res

    def stop_all(self) -> None:
        with self.lock:
            self.stopping = True
            procs = list(self.procs.values())
        kill_groups(procs)


def group_alive(p: subprocess.Popen) -> bool:
    """True while the job's pytest or anything else in its process group is still there."""
    if p.poll() is None:  # also reaps an exited leader, so a zombie does not count
        return True
    try:
        os.killpg(p.pid, 0)  # the group (pgid = the leader's pid) lasts until its last member ends
    except (ProcessLookupError, PermissionError):
        return False
    return True


def kill_groups(procs: list[subprocess.Popen], grace: float = 5.0) -> None:
    """SIGTERM each job's process group, then SIGKILL the groups still there after ``grace``.

    Whole groups, not only pytest: a child a test started may ignore SIGTERM and outlive it.
    """
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for p in procs:
            try:
                os.killpg(p.pid, sig)
            except (ProcessLookupError, PermissionError):
                pass
        end = time.monotonic() + grace
        while True:
            procs = [p for p in procs if group_alive(p)]
            if not procs or time.monotonic() >= end:
                break
            time.sleep(0.05)
        if not procs:
            return


def indent(text: str, pad: str = "    ") -> str:
    return "\n".join(pad + ln for ln in text.splitlines())


def summarize(results: list[Result], wall: float, workers: int, interrupted: bool) -> int:
    passed = sum(r.passed for r in results)
    skipped = sum(r.skipped for r in results)
    failed = [x for r in results for x in r.failed]
    errors = [x for r in results for x in r.errors]
    broken = [r for r in results if r.problem]
    out: list[str] = []
    for nid, text in failed:
        out += [f"FAILED {nid}", indent(text)] if text else [f"FAILED {nid}"]
    for nid, text in errors:
        out += [f"ERROR {nid}", indent(text)] if text else [f"ERROR {nid}"]
    for r in broken:
        head, _, rest = r.problem.partition("\n")
        out += [f"BROKEN {r.job.key}: {head}"] + ([indent(rest)] if rest else [])
    out += skip_lines(results)
    slow = sorted(results, key=lambda r: -r.seconds)[:SLOWEST]
    if slow:
        out.append("slowest: " + ", ".join(f"{r.job.key} {r.seconds:.0f}s" for r in slow))
    total = sum(r.seconds for r in results)
    counts = [f"{passed} passed"]
    counts += [f"{len(failed)} failed"] if failed else []
    counts += [f"{skipped} skipped"] if skipped else []
    counts += [f"{len(errors)} error{'s' * (len(errors) != 1)}"] if errors else []
    counts += [f"{len(broken)} broken job{'s' * (len(broken) != 1)}"] if broken else []
    out.append(
        f"{', '.join(counts)} in {wall:.1f}s "
        f"({len(results)} jobs on {workers} workers, {total:.0f}s summed)"
        + (" INTERRUPTED" if interrupted else "")
    )
    print("\n".join(out), flush=True)
    if interrupted:
        return 130
    if failed or errors or broken:
        return 1
    return 0 if passed + skipped else 5


def parse_args(argv: list[str]) -> tuple[argparse.Namespace, list[str]]:
    passthrough: list[str] = []
    if "--" in argv:
        i = argv.index("--")
        argv, passthrough = argv[:i], argv[i + 1 :]
    ap = argparse.ArgumentParser(
        prog="test_parallel.py", description="Run pytest files in parallel worker processes."
    )
    ap.add_argument("paths", nargs="*", help="test files or directories (default: tests)")
    ap.add_argument(
        "-n", "--workers", type=int, default=0, help="worker processes (default: CPU count, max 16)"
    )
    ap.add_argument(
        "--pytest", default="", help='pytest command (default: "pytest" on PATH, else python -m pytest)'
    )
    ap.add_argument("--timeout", type=float, default=600.0, help="seconds per job before it is killed (600)")
    ap.add_argument("--no-split", action="store_true", help="never split a long file into chunks")
    ap.add_argument("-k", dest="keyword", help="passed to pytest")
    ap.add_argument("-m", dest="markexpr", help="passed to pytest")
    args = ap.parse_args(argv)
    extra = [
        *(["-k", args.keyword] if args.keyword else []),
        *(["-m", args.markexpr] if args.markexpr else []),
    ]
    return args, extra + passthrough


def outcome(fut: Future[Result], job: Job) -> Result:
    try:
        return fut.result()
    except Exception as e:  # a bug here must not hide the other jobs' results
        return Result(job, 0.0, None, problem=f"runner error: {e!r}")


def _interrupt(signum: int, frame: object) -> None:
    raise KeyboardInterrupt


def main(argv: list[str] | None = None) -> int:
    # Popen(process_group=...) needs 3.11; an older python3 may come first on PATH (macOS /usr/bin).
    if sys.version_info < (3, 11):  # noqa: UP036
        print(f"test_parallel: needs Python 3.11 or later, not {sys.version.split()[0]}", file=sys.stderr)
        return 2
    args, extra = parse_args(sys.argv[1:] if argv is None else argv)
    sys.stdout.reconfigure(errors="replace")  # type: ignore[union-attr]  # test output can be any text
    # The jobs sit in their own process groups: on SIGTERM/SIGHUP stop them as on Ctrl-C.
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, _interrupt)
    pytest = shlex.split(args.pytest) if args.pytest else default_pytest()
    files = find_test_files(args.paths)
    if not files:
        print("test_parallel: no test files found", file=sys.stderr)
        return 5
    workers = args.workers if args.workers > 0 else min(os.cpu_count() or 2, MAX_DEFAULT_WORKERS)
    cache = load_cache()
    jobs = plan_jobs(files, cache, pytest, extra, workers, split=not args.no_split)
    workers = min(workers, len(jobs))
    tty = sys.stdout.isatty()
    print(f"{len(files)} files as {len(jobs)} jobs on {workers} workers: {shlex.join(pytest)}", flush=True)
    results: list[Result] = []
    interrupted = False
    start = time.monotonic()
    # A short prefix: tmp_path lives under it, and unix socket paths have a ~104 byte limit.
    with tempfile.TemporaryDirectory(prefix="orch-tp-", ignore_cleanup_errors=True) as tmp:
        runner = Runner(pytest, extra, args.timeout, Path(tmp))
        pool = ThreadPoolExecutor(max_workers=workers)
        futures = {pool.submit(runner.run, i, job): job for i, job in enumerate(jobs)}
        try:
            for fut in as_completed(futures):
                r = outcome(fut, futures[fut])
                results.append(r)
                if not r.ok and not runner.stopping:
                    bad = [f"{len(r.failed)} failed"] if r.failed else []
                    bad += [f"{len(r.errors)} error{'s' * (len(r.errors) != 1)}"] if r.errors else []
                    what = ", ".join(bad) or r.problem.partition("\n")[0]
                    print(("\r\033[K" if tty else "") + f"FAIL {r.job.key} ({what})", flush=True)
                if tty:
                    print(f"\r\033[K[{len(results)}/{len(jobs)}]", end="", flush=True)
        except KeyboardInterrupt:
            interrupted = True
            for fut in futures:  # first, or idle workers drain the queue while stop_all waits
                fut.cancel()
            runner.stop_all()
        pool.shutdown(wait=True)
        if interrupted:
            results = [outcome(f, job) for f, job in futures.items() if f.done() and not f.cancelled()]
        if tty:
            print("\r\033[K", end="")
    wall = time.monotonic() - start
    if not (args.paths or extra or interrupted):  # only full runs: one load level per cache
        per_file: dict[str, float] = {}
        for r in results:
            if r.rc is not None or r.problem.startswith("timed out"):
                per_file[r.job.file] = per_file.get(r.job.file, 0.0) + r.seconds
        merged = {**cache, **{f: round(s, 2) for f, s in per_file.items()}}
        save_cache({f: s for f, s in merged.items() if (REPO / f).is_file()})  # drop removed files
    return summarize(results, wall, workers, interrupted)


if __name__ == "__main__":
    sys.exit(main())
