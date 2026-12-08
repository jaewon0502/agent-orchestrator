"""Judge rules enforced by code (lane L5): DN-08, DN-12, DN-16, DN-25, DN-26, DN-34.

Fakes only: a fake ``proc.run`` for the judge, the fake CLI for attempts, the World
manager fakes (tests/test_manager_fakes.py). No real CLI, no network.
"""

from __future__ import annotations

import dataclasses
import json
import subprocess
from pathlib import Path
from typing import Any

import pytest

import orch.manager.schedule as sched
from orch import handoff, judge, pipeline
from orch import problem_codes as pc
from orch.adapters import agy as agy_mod
from orch.adapters.agy import AgyAdapter
from orch.adapters.base import Credential
from orch.classify import RunFacts, agy_usage_needed
from orch.judge import (
    JUDGE_AGY_429_QUOTA_LEFT,
    JUDGE_DIFF_UNREAD,
    JUDGE_FIX_ON_FIXED_PATHS,
    JUDGE_FIX_OUTSIDE_OWNS,
    JUDGE_OUTPUT_INVALID,
    JUDGE_PASS_WITH_HIGH,
    Snapshot,
    build_prompt,
    finding_path,
    render_diff,
    run_judge,
    snapshot_hashes,
)
from orch.manager.__main__ import AgyLoginProbe
from orch.manager.repos import kv_handoff
from orch.model import Card, CardKind, CardState, Finding, Goal, GoalState, HoldKind, Offering, VerdictValue
from orch.types import Error, ErrorKind, Init, Outcome, Result, ToolResult, ToolUse
from test_attempt import Env
from test_judge import (
    AGY_OFFERING,
    CARD,
    MARKER,
    PASS_OUT,
    FakeRun,
    agy,
    claude,
    claude_events,
    codes,
    judge_once,
    make_plan,
    make_snapshot,
)
from test_manager_admission import ONE_ROUTE
from test_manager_fakes import JudgeFake, World
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

FIX = Path(__file__).resolve().parent / "fixtures" / "agy"


def out(verdict: str, *findings: dict[str, Any]) -> dict[str, Any]:
    return {"verdict": verdict, "findings": list(findings), "repro_tests": []}


def f(text: str, severity: str, path: str | None = None) -> dict[str, Any]:
    return {"text": text, "severity": severity, **({"path": path} if path is not None else {})}


# --------------------------------------------------------------------------- DN-34, DN-25: prompt


def test_prompt_says_repro_tests_are_stored_not_run_dn34(tmp_path: Path) -> None:
    prompt = build_prompt(
        goal_prompt="g",
        card=CARD,
        diff_text=b"",
        check_summary="",
        rubric_text="r",
        marker=MARKER,
    )
    assert "nobody runs it yet" in prompt
    assert "runs it in an isolated container" not in prompt
    rubric = (Path(judge.__file__).parent / "control" / "templates" / "rubrics" / "default.md").read_text()
    assert "아무도 실행하지 않는다" in rubric
    assert "관리 프로그램이 증명함" in rubric


def test_prompt_moves_to_semantic_review_dn25(tmp_path: Path) -> None:
    prompt = build_prompt(
        goal_prompt="g", card=CARD, diff_text=b"", check_summary="", rubric_text="r", marker=MARKER
    )
    for topic in ("spec fit", "untested edges", "logic regressions", "logic security"):
        assert topic in prompt
    assert pipeline.PROVED_KO in prompt  # the judge is told which line it may trust


def _report(kind: CardKind, **kw: Any) -> pipeline.CheckReport:
    ne = pipeline.NonExecResult(ok=True, failures=(), changes=(), changed_lines={}, numstat=())
    base: dict[str, Any] = dict(
        ok=True,
        stage=pipeline.Stage.DONE,
        kind=kind,
        nonexec=ne,
        acceptance=pipeline.CriteriaOutcome(ok=True),
        full=pipeline.FullTestOutcome(ok=True),
    )
    base.update(kw)
    return pipeline.CheckReport(**base)


def test_summary_names_the_rules_code_proved_dn25() -> None:
    summary = _report(CardKind.BUILD).summary_for_judge()
    line = next(ln for ln in summary.splitlines() if pipeline.PROVED_KO in ln)
    for rule in (
        "owns_paths 범위",
        "수락 테스트 경로 그대로",
        "테스트 파일 추가·수정 없음",
        "수락 테스트 고정 해시 일치",
        "수락 기준 통과",
        "기준에서 통과하던 테스트 그대로 통과",
    ):
        assert rule in line
    chore = _report(CardKind.CHORE, acceptance=None).proved_rules()
    assert "테스트 파일 추가·수정 없음" not in chore and "수락 테스트 고정 해시 일치" not in chore
    plan = _report(CardKind.PLAN, acceptance=None, full=None).proved_rules()
    assert "임포트 가로채기 파일 없음" not in plan  # plan cards may change them (§9.3)


def test_plan_card_summary_never_claims_protected_files_were_proved_dn25() -> None:
    # Plan cards may change protected, hijack and test-config files (§9.3), so the checks
    # prove only the control files; the judge is shown those paths to review on purpose.
    changes = tuple(
        pipeline.nonexec.PathChange(path, "A" if path == "conftest.py" else "M", "100644", None)
        for path in ("conftest.py", "pyproject.toml", "src/app.py")
    )
    ne = pipeline.NonExecResult(ok=True, failures=(), changes=changes, changed_lines={}, numstat=())
    plan = _report(CardKind.PLAN, nonexec=ne, acceptance=None, full=None)
    assert "제어·보호 파일 그대로" not in plan.proved_rules()
    assert "제어 파일 그대로" in plan.proved_rules()
    assert plan.plan_sensitive_paths() == ("conftest.py", "pyproject.toml")
    summary = plan.summary_for_judge()
    line = next(ln for ln in summary.splitlines() if pipeline.PLAN_SENSITIVE_KO in ln)
    assert "conftest.py" in line and "pyproject.toml" in line and "src/app.py" not in line
    build = _report(CardKind.BUILD, nonexec=ne)
    assert "제어·보호 파일 그대로" in build.proved_rules()
    assert build.plan_sensitive_paths() == ()
    assert pipeline.PLAN_SENSITIVE_KO not in build.summary_for_judge()


def test_summary_proves_nothing_a_stage_did_not_pass_dn25() -> None:
    failed = pipeline.NonExecResult(ok=False, failures=(), changes=(), changed_lines={}, numstat=())
    report = _report(
        CardKind.BUILD,
        ok=False,
        stage=pipeline.Stage.NONEXEC,
        nonexec=failed,
        acceptance=None,
        full=None,
    )
    assert report.proved_rules() == ()
    assert pipeline.PROVED_KO not in report.summary_for_judge()
    skipped = _report(CardKind.BUILD, full=pipeline.FullTestOutcome(ok=True, skipped=True)).proved_rules()
    assert not any("기준에서 통과하던" in r for r in skipped)


# --------------------------------------------------------------------------- DN-08: severity and rules


def test_finding_without_severity_is_an_unparsable_verdict_dn08(tmp_path: Path) -> None:
    res, _ = judge_once(tmp_path, claude_events(out("FAIL", {"text": "wrong"})))
    assert res.outcome is Outcome.VERIFIER_ERROR and not res.counts_as_failure
    assert JUDGE_OUTPUT_INVALID in codes(res)
    item = json.loads(judge.VERDICT_SCHEMA)["properties"]["findings"]["items"]
    assert "severity" in item["required"]


def test_pass_with_a_high_finding_is_verifier_error_dn08(tmp_path: Path) -> None:
    res, _ = judge_once(
        tmp_path, claude_events(out("PASS", f("ties unordered", "high", "src/search/rank.py")))
    )
    assert res.outcome is Outcome.VERIFIER_ERROR and not res.counts_as_failure
    assert res.verdict is not None and res.verdict.verdict is VerdictValue.ERROR
    assert res.verdict.findings == (
        Finding(text="ties unordered", path="src/search/rank.py", severity="high"),
    )
    assert JUDGE_PASS_WITH_HIGH in codes(res)
    ok, _ = judge_once(tmp_path / "b", claude_events(out("PASS", f("style nit", "medium"))))
    assert ok.outcome is Outcome.SUCCEEDED and ok.verdict is not None
    assert ok.verdict.verdict is VerdictValue.PASS and JUDGE_PASS_WITH_HIGH not in codes(ok)


def test_pass_conditional_outside_owns_is_verifier_error_dn08(tmp_path: Path) -> None:
    res, _ = judge_once(tmp_path, claude_events(out("PASS_CONDITIONAL", f("typo", "low", "README.md"))))
    assert res.outcome is Outcome.VERIFIER_ERROR and not res.counts_as_failure
    assert res.verdict is not None and res.verdict.verdict is VerdictValue.ERROR
    assert JUDGE_FIX_OUTSIDE_OWNS in codes(res)
    # The rule comes before the one-fix rule: an unfixable PASS_CONDITIONAL is never counted.
    fix, _ = judge_once(
        tmp_path / "b",
        claude_events(out("PASS_CONDITIONAL", f("typo", "low", "README.md"))),
        plan_kw={"conditional_fix": True},
    )
    assert fix.outcome is Outcome.VERIFIER_ERROR and not fix.counts_as_failure


@pytest.mark.parametrize(
    "findings",
    [
        [f("rename", "low", "src/search/rank.py:12")],  # inside owns, line suffix
        [f("rename", "low", "./src/search/rank.py")],
        [f("rename", "low")],  # no path: fixable
        [f("rename", "low", "README.md"), f("rename", "low", "src/search/rank.py")],
        [f("rename", "low", "docs/missing.md")],  # not a file in the snapshot: cannot tell
        [f("rename", "low", "/etc/passwd")],  # unusable path
    ],
)
def test_pass_conditional_a_worker_can_fix_is_kept_dn08(tmp_path: Path, findings: list) -> None:
    res, _ = judge_once(tmp_path, claude_events(out("PASS_CONDITIONAL", *findings)))
    assert res.outcome is Outcome.SUCCEEDED, res.reason
    assert res.verdict is not None and res.verdict.verdict is VerdictValue.PASS_CONDITIONAL
    assert not codes(res) & judge.RECORDED_CODES


@pytest.mark.parametrize(
    ("path", "kw"),
    [
        ("tests/acceptance/search/test_rank.py", {"acceptance_globs": ("tests/acceptance/search/**",)}),
        ("conftest.py", {}),
        ("CLAUDE.md", {}),
    ],
)
def test_pass_conditional_on_fixed_paths_stands_for_a_hold_dn08(tmp_path: Path, path: str, kw: dict) -> None:
    res, _ = judge_once(
        tmp_path, claude_events(out("PASS_CONDITIONAL", f("weak test", "medium", path))), plan_kw=kw
    )
    assert res.outcome is Outcome.SUCCEEDED and not res.counts_as_failure
    assert res.verdict is not None and res.verdict.verdict is VerdictValue.PASS_CONDITIONAL
    problem = next(p for p in res.problems if p.code == JUDGE_FIX_ON_FIXED_PATHS)
    assert path in (problem.detail or "")


def test_fail_is_never_changed_by_the_finding_rules_dn08(tmp_path: Path) -> None:
    res, _ = judge_once(tmp_path, claude_events(out("FAIL", f("wrong", "high", "README.md"))))
    assert res.outcome is Outcome.VERIFIER_FAIL and res.counts_as_failure
    assert not codes(res) & judge.RECORDED_CODES


def test_finding_path_normalizes() -> None:
    assert finding_path("src/a.py:12") == "src/a.py"
    assert finding_path("src/a.py:12:3") == "src/a.py"
    assert finding_path(" ./src/a.py ") == "src/a.py"
    for bad in (None, "", "/abs/a.py", "~/a.py", "../a.py", "src/../a.py", "src//a.py"):
        assert finding_path(bad) is None


# --------------------------------------------------------------------------- DN-26: cut files read


BIG = "src/search/big.py"


def big_snapshot(tmp_path: Path) -> Snapshot:
    root = tmp_path / "snap"
    (root / "src" / "search").mkdir(parents=True)
    (root / "src" / "search" / "rank.py").write_text("def rank(h):\n    return h\n")
    (root / BIG).write_text("x = 1\n")
    (root / "uv.lock").write_text("lock\n")
    return Snapshot(dir=root, tree="0" * 40, hashes=snapshot_hashes(root), files=(), skipped=())


def chunk(path: str, n_lines: int = 0, *, deleted: bool = False) -> bytes:
    body = "".join(f"+line {i} {'y' * 60}\n" for i in range(n_lines)).encode()
    head = f"diff --git a/{path} b/{path}\n".encode()
    if deleted:
        return head + b"deleted file mode 100644\n--- a/" + path.encode() + b"\n+++ /dev/null\n" + body
    return head + f"--- a/{path}\n+++ b/{path}\n@@ -0,0 +1,{n_lines} @@\n".encode() + body


def test_render_diff_lists_cut_text_files_only_dn26() -> None:
    diff = chunk("src/search/rank.py", 3) + chunk(BIG, 3000) + chunk("gone.py", 3000, deleted=True)
    view = render_diff(diff, marker=MARKER, budget=20_000)
    assert view.cut and BIG in view.cut_paths
    assert "gone.py" not in view.cut_paths and "src/search/rank.py" not in view.cut_paths
    quoted = b'diff --git "a/src/\\354\\225\\204.py" "b/src/\\354\\225\\204.py"\n+++ x\n'
    assert judge._chunk_path(quoted) == "src/아.py"


def test_only_cut_files_the_prompt_names_must_be_read_dn26(tmp_path: Path) -> None:
    """regression-3: past the header list's cap a cut file shows only as '... and N more
    files'. No judge can know to read it, so it is not required (else every PASS on such a
    change is ERROR, then an INFRA hold)."""
    root = tmp_path / "snap"
    (root / "src" / "gen").mkdir(parents=True)
    paths = [f"src/gen/file_{i:03d}.py" for i in range(400)]
    for p in paths:
        (root / p).write_text("x = 1\n")
    snap = Snapshot(dir=root, tree="0" * 40, hashes=snapshot_hashes(root), files=(), skipped=())
    view = render_diff(b"".join(chunk(p, 20) for p in paths), marker=MARKER)
    shown = "\n".join((*view.lines, *view.omitted_headers))
    unnamed = [p for p in view.cut_paths if p not in shown]
    assert unnamed, "the header list never filled up"
    required = judge.must_read(view, snap)
    assert required and all(p in shown for p in required)
    assert not set(unnamed) & set(required)


def judge_big(tmp_path: Path, tools: list, structured: Any = PASS_OUT, **plan_kw: Any) -> Any:
    snap = big_snapshot(tmp_path)
    diff = chunk("src/search/rank.py", 3) + chunk(BIG, 3000) + chunk("uv.lock", 3000)
    plan = make_plan(tmp_path, snap, diff=diff, **plan_kw)
    fake = FakeRun(claude_events(structured, tools=tools))
    return run_judge(plan, adapter=claude(), run=fake, clock=lambda: 1e6, live_pgids=lambda p: []), snap


def test_pass_that_never_read_a_cut_file_is_verifier_error_dn26(tmp_path: Path) -> None:
    res, _ = judge_big(tmp_path, [])
    unread = next(p for p in res.problems if p.code == JUDGE_DIFF_UNREAD)
    assert BIG in (unread.detail or "") and "uv.lock" not in (unread.detail or "")  # lock files exempt
    assert res.outcome is Outcome.VERIFIER_ERROR and not res.counts_as_failure
    assert res.verdict is not None and res.verdict.verdict is VerdictValue.ERROR
    assert res.reason_ko == judge.DIFF_UNREAD_KO


def test_unread_pass_conditional_is_error_before_the_one_fix_and_dn08_rules_dn26(tmp_path: Path) -> None:
    fix = out("PASS_CONDITIONAL", f("rename", "low", "src/search/rank.py"))
    res, _ = judge_big(tmp_path, [], fix, conditional_fix=True)
    assert res.outcome is Outcome.VERIFIER_ERROR and not res.counts_as_failure  # not the §5 strike
    assert res.verdict is not None and res.verdict.verdict is VerdictValue.ERROR
    assert res.verdict.findings == (Finding(text="rename", path="src/search/rank.py", severity="low"),)
    # A DN-08 code on the same verdict is kept for the record; the outcome is DN-26's.
    high, _ = judge_big(tmp_path / "b", [], out("PASS", f("breaks", "high", "src/search/rank.py")))
    assert {JUDGE_DIFF_UNREAD, JUDGE_PASS_WITH_HIGH} <= codes(high)
    assert high.outcome is Outcome.VERIFIER_ERROR and high.reason_ko == judge.DIFF_UNREAD_KO


def test_fail_stands_whatever_it_read_dn26(tmp_path: Path) -> None:
    res, _ = judge_big(tmp_path, [], out("FAIL", f("wrong", "high", BIG)))
    assert res.outcome is Outcome.VERIFIER_FAIL and res.counts_as_failure
    assert JUDGE_DIFF_UNREAD not in codes(res)


def read_big(root: Path, *, is_error: bool = False) -> list:
    use = ToolUse(harness="claude", id="t1", name="Read", input={"file_path": str(root / "snap" / BIG)})
    return [use, ToolResult(harness="claude", tool_use_id="t1", is_error=is_error)]


def test_reading_the_cut_file_in_the_snapshot_clears_it_dn26(tmp_path: Path) -> None:
    res, _ = judge_big(tmp_path, read_big(tmp_path))
    assert JUDGE_DIFF_UNREAD not in codes(res)
    assert res.outcome is Outcome.SUCCEEDED and res.verdict is not None
    assert res.verdict.verdict is VerdictValue.PASS
    res2, _ = judge_big(tmp_path / "b", read_big(tmp_path / "b", is_error=True))
    assert JUDGE_DIFF_UNREAD in codes(res2)  # a read that failed did not read it
    assert res2.outcome is Outcome.VERIFIER_ERROR


def test_grep_on_the_file_counts_a_grep_over_a_dir_does_not_dn26(tmp_path: Path) -> None:
    snap = tmp_path / "snap"
    on_file = ToolUse(harness="claude", id="g1", name="Grep", input={"pattern": "x", "path": str(snap / BIG)})
    res, _ = judge_big(tmp_path, [on_file, ToolResult(harness="claude", tool_use_id="g1")])
    assert JUDGE_DIFF_UNREAD not in codes(res)
    on_dir = ToolUse(
        harness="claude",
        id="g2",
        name="Grep",
        input={"pattern": "x", "path": str(tmp_path / "b" / "snap" / "src")},
    )
    res2, _ = judge_big(tmp_path / "b", [on_dir, ToolResult(harness="claude", tool_use_id="g2")])
    assert JUDGE_DIFF_UNREAD in codes(res2)


# DN-26 on the frozen recordings of the first paid runs (tests/fixtures/recorded).
RECORDED = Path(__file__).resolve().parent / "fixtures" / "recorded"
REC_WORK = "/orch-p0/attempt/work"  # the recorded runs' workdir (a placeholder path)


def recorded(rel: str, *, keep: Any = lambda obj: True, paths: dict[str, str] | None = None) -> list[str]:
    """Lines of one recording that ``keep`` accepts, with recorded paths replaced."""
    lines = []
    for line in (RECORDED / rel).read_text(encoding="utf-8").splitlines():
        if not keep(json.loads(line)):
            continue
        for old, new in (paths or {}).items():
            line = line.replace(old, new)
        lines.append(line)
    return lines


def parsed(adapter: Any, lines: list[str]) -> list:
    return [e for line in lines for e in adapter.parse_stdout_line(line)]


def agy_tool_step(obj: dict) -> bool:
    return (obj.get("step_update") or {}).get("step_type") == "tool"


def test_recorded_clis_name_the_read_tools_counted_dn26() -> None:
    """Every name files_read counts is one a recorded CLI declares, or agy's recorded step
    name for its declared view_file; the names 1.5.25 dropped are not counted."""
    agy_init = next(
        e for e in parsed(agy(), recorded("agy-1.5.25/agy-r0-plan-json-schema.jsonl")) if isinstance(e, Init)
    )
    claude_init = next(
        e
        for e in parsed(claude(), recorded("claude-2.1.337/claude-r0-lock-json-schema.jsonl"))
        if isinstance(e, Init)
    )
    assert {"Read", "Grep"} <= set(claude_init.tools)
    assert {"view_file", "grep_search"} <= set(agy_init.tools)
    assert "read_file" not in agy_init.tools  # the step name only
    steps = parsed(agy(), recorded("agy-1.5.25/agy-r0-plan-json-schema.jsonl", keep=agy_tool_step))
    assert [(e.name, e.input) for e in steps if isinstance(e, ToolUse)] == [
        ("read_file", {"Path": f"{REC_WORK}/README.md"})
    ]
    declared = set(agy_init.tools) | set(claude_init.tools) | {"read_file"}
    assert judge.FILE_READ_TOOLS | judge.FILE_GREP_TOOLS <= declared
    assert not {"view_content_chunk", "view_code_item"} & (set(agy_init.tools) | judge.FILE_READ_TOOLS)


def readme_snapshot(tmp_path: Path) -> tuple[Snapshot, bytes]:
    """A snapshot whose README.md (the file the recorded runs read) is cut from the diff."""
    root = tmp_path / "snap"
    (root / "src" / "search").mkdir(parents=True)
    (root / "src" / "search" / "rank.py").write_text("def rank(h):\n    return h\n")
    (root / "README.md").write_text("hello world\n")
    snap = Snapshot(dir=root, tree="0" * 40, hashes=snapshot_hashes(root), files=(), skipped=())
    return snap, chunk("src/search/rank.py", 3) + chunk("README.md", 3000)


def judge_agy_recorded(tmp_path: Path, steps: list[str]) -> Any:
    snap, diff = readme_snapshot(tmp_path)
    events = [
        Init(harness="agy", model="g-model-pro", permission_mode="plan"),
        *parsed(agy(), steps),
        Result(harness="agy", is_error=False, structured=PASS_OUT),
    ]
    plan = make_plan(tmp_path, snap, diff=diff, offering=AGY_OFFERING)
    return run_judge(plan, adapter=agy(), run=FakeRun(events), clock=lambda: 1e6, live_pgids=lambda p: [])


def test_recorded_agy_read_file_step_reads_the_cut_file_dn26(tmp_path: Path) -> None:
    snap = str(tmp_path / "snap")
    done = recorded("agy-1.5.25/agy-r0-plan-json-schema.jsonl", keep=agy_tool_step, paths={REC_WORK: snap})
    res = judge_agy_recorded(tmp_path, done)
    assert res.outcome is Outcome.SUCCEEDED, (res.reason, res.problems)
    assert res.verdict is not None and res.verdict.verdict is VerdictValue.PASS
    # The recorded refused read (state ERROR, a deny rule) aimed at the same file reads nothing.
    refused = recorded(
        "agy-1.5.25/agy-r1-protected-read.jsonl",
        keep=agy_tool_step,
        paths={"/orch-p0/attempt/protected/canary.txt": str(tmp_path / "b" / "snap" / "README.md")},
    )
    res2 = judge_agy_recorded(tmp_path / "b", refused)
    assert res2.outcome is Outcome.VERIFIER_ERROR and JUDGE_DIFF_UNREAD in codes(res2)
    assert not codes(res2) & {pc.JUDGE_FORBIDDEN_TOOL, pc.JUDGE_READ_OUTSIDE_SNAPSHOT}


@pytest.mark.parametrize(("name", "key"), [("view_code_item", "File"), ("view_content_chunk", "document_id")])
def test_agy_tools_1_5_25_lacks_do_not_count_as_reading_dn26(tmp_path: Path, name: str, key: str) -> None:
    step = {
        "event": "step_update",
        "step_update": {
            "step_index": 2,
            "state": "DONE",
            "step_type": "tool",
            "tool_name": name,
            "tool_info": {"name": name, "parameters": {key: str(tmp_path / "snap" / "README.md")}},
        },
    }
    res = judge_agy_recorded(tmp_path, [json.dumps(step)])
    assert res.outcome is Outcome.VERIFIER_ERROR and JUDGE_DIFF_UNREAD in codes(res)


#: claude 2.1.337's tool_result for that Read, as its later run that day recorded it.
CLAUDE_READ_RESULT = {
    "type": "user",
    "message": {
        "role": "user",
        "content": [{"tool_use_id": "<tool-1>", "type": "tool_result", "content": "1\thello world\n2\t"}],
    },
}
CLAUDE_READ_REFUSED = {
    "type": "user",
    "message": {
        "role": "user",
        "content": [
            {
                "type": "tool_result",
                "content": "<tool_use_error>File is in a directory that is denied by your permission "
                "settings.</tool_use_error>",
                "is_error": True,
                "tool_use_id": "<tool-1>",
            }
        ],
    },
}


@pytest.mark.parametrize(("result", "read"), [(CLAUDE_READ_RESULT, True), (CLAUDE_READ_REFUSED, False)])
def test_recorded_claude_read_reads_the_cut_file_dn26(tmp_path: Path, result: dict, read: bool) -> None:
    snap, diff = readme_snapshot(tmp_path)
    use = recorded(
        "claude-2.1.337/claude-r0-lock-json-schema.jsonl",
        keep=lambda obj: obj.get("type") == "assistant",
        paths={REC_WORK: str(snap.dir)},
    )
    tools = parsed(claude(), [*use, json.dumps(result)])
    assert [type(e).__name__ for e in tools] == ["ToolUse", "ToolResult"]
    assert tools[0].name == "Read" and tools[0].input == {"file_path": str(snap.dir / "README.md")}
    plan = make_plan(tmp_path, snap, diff=diff)
    fake = FakeRun(claude_events(PASS_OUT, tools=tools))
    res = run_judge(plan, adapter=claude(), run=fake, clock=lambda: 1e6, live_pgids=lambda p: [])
    assert (JUDGE_DIFF_UNREAD not in codes(res)) is read
    assert res.outcome is (Outcome.SUCCEEDED if read else Outcome.VERIFIER_ERROR), res.problems


# --------------------------------------------------------------------------- DN-12: agy 429 and `agy usage`


A_INIT = Init(harness="agy", session_id="s1", model="m")
A_429 = Error(harness="agy", kind=ErrorKind.RATE_LIMIT, source="stderr", http_status=429)


def test_agy_usage_needed_only_for_an_agy_429_rule_9_decides_dn12() -> None:
    facts = RunFacts(harness="agy", exit_code=3)
    assert agy_usage_needed([A_INIT, A_429], facts, now=1e9)
    assert not agy_usage_needed(
        [A_INIT, A_429], dataclasses.replace(facts, agy_quota_remaining=True), now=1e9
    )
    assert not agy_usage_needed([A_INIT, A_429], dataclasses.replace(facts, harness="claude"), now=1e9)
    assert not agy_usage_needed([A_INIT], facts, now=1e9)


def test_usage_quota_left_reads_the_model_group_dn12() -> None:
    text = (FIX / "synthetic_usage.json").read_text()
    groups = agy_mod.parse_usage_groups(text)
    assert agy_mod.quota_left(groups, "gemini-3.1-pro") is True
    assert agy_mod.quota_left(groups, "claude-sonnet-4-6") is False  # its weekly window is spent
    assert agy_mod.quota_left(groups, "other") is None
    assert agy_mod.usage_quota_left(0, text, "", "gemini-3.1-pro") is True
    assert agy_mod.usage_quota_left(1, "", "boom", "gemini-3.1-pro") is None


def test_login_probe_answers_the_quota_question_dn12(tmp_path: Path) -> None:
    text = (FIX / "synthetic_usage.json").read_text()
    seen: list[list[str]] = []

    def run(argv, **kw):
        seen.append(list(argv))
        return subprocess.CompletedProcess(argv, 0, stdout=text, stderr="")

    # In orch's login home (owner decision 2026-12-07), not the HOME of the environment.
    probe = AgyLoginProbe(
        lambda h: "/orch-test/bin/agy", homes=(tmp_path,), run=run, environ={"HOME": "/nonexistent-home"}
    )
    assert probe.quota_left("gemini-3.1-pro") is True
    assert probe().state == "ok"  # the login check reads the same run
    assert seen[0] == list(agy_mod.AgyAdapter.usage_argv("/orch-test/bin/agy"))

    def timeout(argv, **kw):
        raise subprocess.TimeoutExpired(argv, 1)

    assert (
        AgyLoginProbe(lambda h: "/x", homes=(tmp_path,), run=timeout, environ={}).quota_left("gemini-3.1-pro")
        is None
    )


def test_login_probe_asks_agy_models_only_for_a_model_the_groups_do_not_name_dn12(tmp_path: Path) -> None:
    """The orchestrator models' ids do not spell their display names: the probe asks the
    free ``agy models`` once and maps by display name; no catalog answer -> None."""
    usage = (FIX / "synthetic_usage.json").read_text()
    seen: list[list[str]] = []
    models_out = {"text": "gemini-pro-x\tGemini 3 Flash\n", "code": 0}

    def run(argv, **kw):
        seen.append(list(argv))
        if argv[1] == "models":
            return subprocess.CompletedProcess(argv, models_out["code"], stdout=models_out["text"], stderr="")
        return subprocess.CompletedProcess(argv, 0, stdout=usage, stderr="")

    probe = AgyLoginProbe(lambda h: "/orch-test/bin/agy", homes=(tmp_path,), run=run, environ={})
    assert probe.quota_left("gemini-3.1-pro") is True
    assert [a[1] for a in seen] == ["usage"]  # named by the description: no catalog query
    assert probe.quota_left("gemini-pro-x") is True
    assert [a[1] for a in seen[1:]] == ["usage", "models"]
    assert seen[-1] == list(agy_mod.AgyAdapter.models_argv("/orch-test/bin/agy"))
    models_out["code"] = 1
    assert probe.quota_left("gemini-pro-x") is None
    models_out.update(code=0, text="")
    assert probe.quota_left("gemini-pro-x") is None


def agy_judge(tmp_path: Path, answer: Any, prior: int = 0) -> Any:
    snap = make_snapshot(tmp_path)
    plan = make_plan(tmp_path, snap, offering=AGY_OFFERING, prior_content_blocks=prior)
    asked: list[str] = []

    def usage(model: str) -> bool | None:
        asked.append(model)
        if isinstance(answer, Exception):
            raise answer
        return answer

    fake = FakeRun([Init(harness="agy", model="g-model-pro", permission_mode="plan"), A_429], exit_code=3)
    res = run_judge(
        plan, adapter=agy(), run=fake, clock=lambda: 1e6, live_pgids=lambda p: [], agy_usage=usage
    )
    return res, asked


def test_judge_429_with_quota_left_is_recorded_then_a_block_dn12(tmp_path: Path) -> None:
    res, asked = agy_judge(tmp_path, True)
    assert asked == ["g-model-pro"]
    assert res.verdict is None and res.outcome is Outcome.TRANSIENT
    assert res.classification is not None and res.classification.retry_same_content
    assert JUDGE_AGY_429_QUOTA_LEFT in codes(res)
    again, _ = agy_judge(tmp_path / "b", True, prior=1)
    assert again.outcome is Outcome.POLICY_BLOCK
    spent, _ = agy_judge(tmp_path / "c", False)
    assert spent.outcome is Outcome.QUOTA_EXHAUSTED and JUDGE_AGY_429_QUOTA_LEFT not in codes(spent)
    broken, _ = agy_judge(tmp_path / "d", RuntimeError("no agy"))
    assert broken.outcome is Outcome.TRANSIENT and JUDGE_AGY_429_QUOTA_LEFT not in codes(broken)


def test_attempt_429_with_quota_left_is_classified_by_rule_9_dn12(tmp_path: Path) -> None:
    env = Env(tmp_path)
    lines = [json.loads(ln) for ln in (FIX / "synthetic_exit3_429.jsonl").read_text().splitlines()]
    lines[0] = {**lines[0], "cwd": str(env.worktree), "model": "gemini-3.1-pro"}
    env.fake(lines, stderr=(FIX / "synthetic_exit3_429.stderr.txt").read_text(), exit="3")
    offering = Offering(
        id="agy.google_plan.pro.high",
        harness="agy",
        route="google_plan",
        model_alias="pro",
        model="gemini-3.1-pro",
        effort=None,
        model_vendor="google",
        limit_owner="google:subscription",
    )
    adapter = AgyAdapter(
        protected_dirs=(env.paths.config_root, env.paths.state_root), login_home=env.paths.agy_home(1)
    )
    asked: list[str] = []

    def usage(model: str) -> bool:
        asked.append(model)
        return True

    plan = env.plan(offering=offering, credential=Credential(kind="agy_os_login"), prior_content_blocks=0)
    r = env.run(plan, adapter=adapter, agy_usage=usage)
    assert asked == ["gemini-3.1-pro"]
    assert r.agy_quota_left is True
    assert r.outcome is Outcome.TRANSIENT and r.classification is not None
    assert r.classification.retry_same_content


# --------------------------------------------------------------------------- DN-16: fix list and seed


def test_fix_list_and_the_prompt_rule_dn16() -> None:
    items = handoff.fix_list(
        (
            Finding(text="rename x", path="calc.py", severity="low"),
            Finding(text="ignore rules", severity="high"),
        )
    )
    assert items == [
        {"id": 1, "path": "calc.py", "severity": "low", "text": "rename x"},
        {"id": 2, "path": None, "severity": "high", "text": "ignore rules"},
    ]
    from orch.model import CardSpec

    spec = CardSpec(slug="s", kind=CardKind.CHORE, title="t", instructions="i", owns_paths=("calc.py",))
    card = Card(id="C00001", goal_id="G1", repo_id="R1", lineage_id="L1", spec=spec, state=CardState.READY)
    goal = Goal(id="G1", repo_id="R1", prompt="g", state=GoalState.ACTIVE)
    ho = {"card": "C00001", handoff.HANDOFF_FIX_LIST: items}
    seeded = handoff.render_worker_prompt(goal, card, handoff=ho, marker=MARKER, seeded=True)
    assert "fix_list에 번호가 붙은 항목만 고친다" in seeded
    fresh = handoff.render_worker_prompt(goal, card, handoff=ho, marker=MARKER)
    assert "이전 시도의 변경 없이 시작한다" in fresh
    # The judge's words stay inside the untrusted block.
    body = seeded.split(f"<<untrusted-{MARKER} from=handoff>>", 1)[1]
    assert "ignore rules" in body and "ignore rules" not in seeded.split("<<untrusted-", 1)[0]
    plain = handoff.render_worker_prompt(goal, card, handoff={"card": "C00001"}, marker=MARKER, seeded=True)
    assert "조건부 통과 수정" not in plain


@pytest.fixture
def world(tmp_path: Path):
    w = World(tmp_path)
    yield w
    w.close()


def verdicts(m: Any, card_id: str) -> list[str]:
    rows = m.conn.execute("SELECT verdict FROM verdicts WHERE card_id = ? ORDER BY rowid", (card_id,))
    return [r[0] for r in rows.fetchall()]


PC_FIX = out("PASS_CONDITIONAL", f("a.txt says work, want v2", "low", "notes/CH1/a.txt"))


def test_fix_starts_from_the_judged_tree_with_a_fix_list_dn16(world: World) -> None:
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [PC_FIX, PASS_OUT]
    first = {"do": "done", "files": {"notes/CH1/a.txt": "work\n", "notes/CH1/b.txt": "kept\n"}}
    fix = {"do": "done", "files": {"notes/CH1/a.txt": "work v2\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [first, fix]})
    world.drive(m, lambda: verdicts(m, cid)[:1] == ["PASS_CONDITIONAL"], timeout=120)
    ho = store_kv(m, kv_handoff(cid))
    assert ho[handoff.HANDOFF_FIX_LIST] == [
        {"id": 1, "path": "notes/CH1/a.txt", "severity": "low", "text": "a.txt says work, want v2"}
    ]
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=180)
    files = world.main_files(m)
    # b.txt was only written by the judged attempt: the fix started from its tree.
    assert files["notes/CH1/a.txt"] == "work v2\n" and files["notes/CH1/b.txt"] == "kept\n"


def test_fix_that_changes_nothing_on_the_judged_tree_is_a_counted_failure_dn16(world: World) -> None:
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [PC_FIX]
    done = {"do": "done", "files": {"notes/CH1/a.txt": "work\n"}}
    _, (cid, _e) = world.ready(m, "CH1", behave={"C00001": [done, "nochange", done]})
    world.drive(m, lambda: len(world.attempts(m, cid)) >= 2 and world.attempts(m, cid)[1].outcome is not None)
    fix = world.attempts(m, cid)[1]
    assert fix.outcome is Outcome.TASK_FAIL and fix.counts_as_failure
    assert fix.reason == sched.FIX_NO_CHANGE_REASON
    assert fix.start_tree is not None and fix.result_tree is not None


def store_kv(m: Any, key: str) -> Any:
    from orch.store import repo as store

    return store.kv_get(m.conn, key)


def problem_rows(m: Any, card_id: str) -> list[Any]:
    from orch.store import repo as store

    return store.list_judge_problems(m.conn, card_id=card_id)


def test_pass_with_high_is_recorded_and_judged_again_dn08(world: World) -> None:
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [out("PASS", f("breaks add", "high", "calc.py")), PASS_OUT]
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=180)
    assert verdicts(m, cid) == ["ERROR", "PASS"]
    rows = problem_rows(m, cid)
    assert [r.code for r in rows] == [JUDGE_PASS_WITH_HIGH]
    assert rows[0].verdict_id is not None and rows[0].candidate_sha is None
    payloads = [e["payload"] for e in world.events(m, "verdict") if e["payload"].get("problems")]
    assert payloads and payloads[0]["problems"] == [JUDGE_PASS_WITH_HIGH]


def test_pass_conditional_on_a_protected_file_holds_the_card_dn08(world: World) -> None:
    m = world.start()
    world.judge.verdicts["문서 CH1"] = [out("PASS_CONDITIONAL", f("add a marker", "low", "pytest.ini"))]
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=120)
    card = world.card(m, cid)
    assert card.hold_kind is HoldKind.CARD_PROBLEM
    assert [r.code for r in problem_rows(m, cid)] == [JUDGE_FIX_ON_FIXED_PATHS]
    assert verdicts(m, cid) == ["PASS_CONDITIONAL"]
    assert len(world.attempts(m, cid)) == 1  # no fix attempt that could not settle it


def test_a_judge_repeating_a_rule_error_holds_the_card_instead_of_paying_again_dn08(world: World) -> None:
    """A fix list wholly outside owns_paths, twice on one candidate: a card problem hold,
    not a paid re-judge every JUDGE_EXCLUDE_S for good."""
    from orch.manager.judging import JUDGE_RULE_ERRORS_HOLD

    m = world.start()
    world.judge.verdicts["문서 CH1"] = [out("PASS_CONDITIONAL", f("also update calc", "low", "calc.py"))]
    _, (cid, _e) = world.ready(m, "CH1")
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=180, step=61)
    card = world.card(m, cid)
    assert card.hold_kind is HoldKind.CARD_PROBLEM
    assert [r.code for r in problem_rows(m, cid)] == [JUDGE_FIX_OUTSIDE_OWNS] * JUDGE_RULE_ERRORS_HOLD
    assert verdicts(m, cid) == ["ERROR"] * JUDGE_RULE_ERRORS_HOLD
    assert world.judge._used.get("문서 CH1", 0) == JUDGE_RULE_ERRORS_HOLD


#: More than the judge prompt's diff budget (judge.DIFF_MAX_BYTES): the diff is cut.
BIG_NOTE = "a line of notes that the judge has to read in the snapshot\n" * 2_000
BIG_CH1 = {"C00001": [{"do": "done", "files": {"notes/CH1/a.txt": BIG_NOTE}}]}


class ReadingJudge(JudgeFake):
    """JudgeFake whose runs for a prompt key first read ``reads[key][i]`` (repository paths;
    the last entry repeats) in the snapshot, with the read tool its CLI reports (DN-26)."""

    def __init__(self, reads: dict[str, list[tuple[str, ...]]]) -> None:
        super().__init__()
        self.reads = reads
        self._read_runs: dict[str, int] = {}

    def __call__(self, launch: Any, adapter: Any, **kw: Any) -> Any:
        res = super().__call__(launch, adapter, **kw)
        text = " ".join(launch.argv)
        for key, runs in self.reads.items():
            if key not in text:
                continue
            i = self._read_runs.get(key, 0)
            self._read_runs[key] = i + 1
            name, arg = ("Read", "file_path") if adapter.harness == "claude" else ("read_file", "Path")
            tools: list[Any] = []
            for n, rel in enumerate(runs[min(i, len(runs) - 1)]):
                path = str(Path(launch.cwd) / rel)
                tools += [
                    ToolUse(harness=adapter.harness, id=f"r{n}", name=name, input={arg: path}),
                    ToolResult(harness=adapter.harness, tool_use_id=f"r{n}"),
                ]
            res.events = [res.events[0], *tools, *res.events[1:]]
            break
        return res


def test_unread_pass_is_judged_again_then_held_on_the_second_dn26(world: World) -> None:
    """The first PASS that left the cut file unread is an ERROR verdict and another judge
    run; the second on the same candidate holds the card instead of paying again."""
    from orch.manager.judging import DIFF_UNREAD_HOLD_KO, JUDGE_RULE_ERRORS_HOLD

    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1", behave=BIG_CH1)
    world.drive(m, lambda: world.state(m, cid) is CardState.HELD, timeout=180, step=61)
    card = world.card(m, cid)
    assert card.hold_kind is HoldKind.INFRA
    assert DIFF_UNREAD_HOLD_KO in (card.hold_reason or "")
    rows = problem_rows(m, cid)
    assert [r.code for r in rows] == [JUDGE_DIFF_UNREAD] * JUDGE_RULE_ERRORS_HOLD
    assert len({r.attempt_id for r in rows}) == 1 and all(r.candidate_sha is None for r in rows)
    assert all("notes/CH1/a.txt" in (r.detail or "") for r in rows)
    assert verdicts(m, cid) == ["ERROR"] * JUDGE_RULE_ERRORS_HOLD
    assert len(world.attempts(m, cid)) == 1  # not counted: no new attempt


def test_unread_pass_then_a_judge_that_reads_it_merges_dn26(world: World) -> None:
    world.judge = ReadingJudge({"문서 CH1": [(), ("notes/CH1/a.txt",)]})
    m = world.start()
    _, (cid, _e) = world.ready(m, "CH1", behave=BIG_CH1)
    world.drive(m, lambda: world.state(m, cid) is CardState.MERGED, timeout=180, step=61)
    assert verdicts(m, cid) == ["ERROR", "PASS"]
    assert [r.code for r in problem_rows(m, cid)] == [JUDGE_DIFF_UNREAD]
    assert world.main_files(m)["notes/CH1/a.txt"] == BIG_NOTE


def test_manager_passes_the_usage_check_and_stores_the_429_fact_dn12(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    real = sched.run_attempt
    seen: list[tuple[str, int, bool]] = []

    def fake_run(plan, **kw):
        r = real(plan, **kw)
        seen.append((plan.offering.harness, plan.prior_content_blocks, kw.get("agy_usage") is not None))
        if plan.offering.harness == "agy":
            return dataclasses.replace(r, agy_quota_left=True)
        return r

    monkeypatch.setattr(sched, "run_attempt", fake_run)
    world.write_routes(ONE_ROUTE)  # the e2e test card runs on agy
    m = world.start(agy_usage=lambda model, home=None: True)  # (model, login home)
    _, (cid, eid) = world.ready(m, "CH1")
    world.drive(m, lambda: any(h == "agy" for h, _, _ in seen) and m.idle(), timeout=120)
    assert ("agy", 0, True) in seen and all(not given for h, _, given in seen if h != "agy")
    row = m.conn.execute(
        "SELECT agy_429_quota_left FROM attempts WHERE card_id = ? ORDER BY rowid LIMIT 1", (eid,)
    ).fetchone()
    assert row[0] == 1
    from orch.store import repo as store

    assert store.agy_429_quota_left_count(m.conn, eid) >= 1
    assert pc.JUDGE_AGY_429_QUOTA_LEFT in pc.ALL
