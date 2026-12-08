"""``orch-p0``: the P0 developer command (DESIGN §14 P0, §19.4 item 2).

Subcommands:

- ``detect [--follow [--baseline HARNESS=PATH ...]]``: version and flags of claude and
  agy (``--version``/``--help`` only, §4.7). A version outside ``tested_versions`` that
  ``orch.cliver`` followed after its free checks passes too and is marked as such
  (``auto_promoted``, owner decision 3). ``--follow`` first does what the manager does at
  start: ``ensure_pinned`` then ``follow_up`` for each CLI, in orch's own CLI store (free:
  only ``--version`` and help commands run, on staged copies). With nothing pinned yet,
  ``--baseline agy=<file>`` pins that binary of a tested version first, so a newer
  ``agy`` on PATH is compared with it instead of refused for lack of a baseline.
- ``checks list [--kind ...]``: the P0 check registry.
- ``checks run [--only ID ...] [--kind free|paid|manual|all] [--confirm-paid-tests]
  [--include-dangerous] [--record-fixtures] [--model HARNESS=ID ...] [--json]``: free
  checks by default. Paid checks run only after the paid-test gate (``orch.dev.paidgate``)
  and only with a model for each harness that spends turns: ``--model`` or the
  ``default`` alias in aliases.toml (§4.1: the code holds no model ids, DR-16).
- ``fixtures redact [PATH ...]``: apply today's account-limit redaction
  (``checks.reredact_recordings``) in place to recordings already written; default
  ``tests/fixtures/recorded``. Prints the changed files; exit 1 when a file still holds
  a secret-like value.
- ``agy-login [--home N] [--force]``: the one-time agy login of orch's login home ``N``
  (default 1, ``Paths.agy_home``, owner decision 2026-12-07): says what it will do, then
  runs agy on this terminal with HOME set to that home so the person completes the Google
  login there; orch never reads the token. Afterwards (and first: an already logged-in
  home is left alone unless ``--force``) the free ``agy usage`` says whether it worked.
- ``agy-status [--homes N] [--json]``: the free ``agy usage`` check (no model turn) of
  each login home: 로그인됨, 로그인 필요 or 알 수 없음. Exit 1 unless every one is
  logged in.
- ``measure mac|linux|summarize ...``: ``orch.measure.record``.
- ``mcp-stub [--record FILE]``: the orch MCP stdio stub (``orch.mcp.server``).

Exit codes: 0 every check passed (skip and needs_manual do not fail), 1 a check
failed, 2 the gate refused or the command line was wrong.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from collections.abc import Callable, Sequence
from pathlib import Path
from typing import Any, TextIO

from orch import agyhome
from orch import problem_codes as pc
from orch.dev import checks as ck
from orch.dev import paidgate

EXIT_OK = 0
EXIT_FAILED = 1
EXIT_USAGE = 2

STATUS_KO = {
    ck.Status.PASS: "통과",
    ck.Status.FAIL: "실패",
    ck.Status.SKIP: "건너뜀",
    ck.Status.NEEDS_MANUAL: "사람 확인 필요",
}
KIND_KO = {ck.Kind.FREE: "무료", ck.Kind.PAID: "유료", ck.Kind.MANUAL: "수동"}
_KINDS = {
    "free": (ck.Kind.FREE,),
    "paid": (ck.Kind.PAID,),
    "manual": (ck.Kind.MANUAL,),
    "all": (ck.Kind.FREE, ck.Kind.PAID, ck.Kind.MANUAL),
}
#: Delegated before argparse so their own options pass through untouched.
_DELEGATED = ("measure", "mcp-stub")


class _UsageError(Exception):
    pass


class _Parser(argparse.ArgumentParser):
    """Usage errors raise instead of exiting, so ``main`` returns 2."""

    def error(self, message: str) -> Any:  # type: ignore[override]
        raise _UsageError(message)


def _parser() -> argparse.ArgumentParser:
    ap = _Parser(prog="orch-p0", description="P0 점검 도구 (DESIGN §14 P0)")
    sub = ap.add_subparsers(dest="cmd", required=True, parser_class=_Parser)

    d = sub.add_parser("detect", help="claude·agy 버전과 플래그 탐지 (--version, --help만)")
    _exe_options(d)
    d.add_argument(
        "--follow",
        action="store_true",
        help="무료 점검(--version, --help만)을 통과한 새 버전을 orch가 따라가게 함 "
        "(관리 프로그램이 시작할 때 하는 일, orch 상태 디렉터리에 사본을 둠)",
    )
    d.add_argument(
        "--baseline",
        action="append",
        default=[],
        metavar="HARNESS=PATH",
        help="고정한 버전이 없을 때 비교 기준으로 먼저 고정할 시험한 버전의 실행 파일 "
        "(--follow와 함께, 예: agy=<시험한 버전 실행 파일>)",
    )
    d.add_argument("--json", action="store_true")

    c = sub.add_parser("checks", help="P0 점검 목록과 실행")
    csub = c.add_subparsers(dest="checks_cmd", required=True, parser_class=_Parser)
    ls = csub.add_parser("list", help="점검 목록")
    ls.add_argument("--kind", choices=sorted(_KINDS), default="all")
    ls.add_argument("--json", action="store_true")
    run = csub.add_parser("run", help="점검 실행 (기본: 무료 점검만)")
    run.add_argument("--only", nargs="+", action="extend", default=[], metavar="ID", help="이 점검만 실행")
    run.add_argument("--kind", choices=sorted(_KINDS), default="free")
    run.add_argument(
        "--confirm-paid-tests", action="store_true", help="유료 점검 실행 (터미널에서 yes 입력 필요)"
    )
    run.add_argument("--include-dangerous", action="store_true", help="위험 점검 포함 (agy 로그아웃 가능)")
    run.add_argument("--record-fixtures", action="store_true", help="유료 실행 출력을 가려서 fixture로 저장")
    run.add_argument("--keep-workdirs", action="store_true", help="점검용 임시 폴더를 지우지 않음")
    run.add_argument(
        "--model",
        action="append",
        default=[],
        metavar="HARNESS=ID",
        help="유료 점검이 쓸 모델 (예: claude=<모델 id>). 없으면 aliases.toml의 default 별칭",
    )
    run.add_argument("--json", action="store_true")
    _exe_options(run)

    f = sub.add_parser("fixtures", help="녹화한 fixture 다루기")
    fsub = f.add_subparsers(dest="fixtures_cmd", required=True, parser_class=_Parser)
    red = fsub.add_parser("redact", help="이미 녹화한 파일의 계정 한도 값을 자리표시자로 바꿈 (제자리)")
    red.add_argument(
        "paths", nargs="*", metavar="PATH", help="녹화 파일이나 폴더 (기본: tests/fixtures/recorded)"
    )

    lg = sub.add_parser("agy-login", help="orch 전용 agy 로그인 홈에서 agy 로그인 (한 번만, 터미널 필요)")
    lg.add_argument("--home", type=int, default=1, metavar="N", help="로그인 홈 번호 (기본 1)")
    lg.add_argument("--force", action="store_true", help="이미 로그인돼 있어도 다시 로그인")
    lg.add_argument("--agy", metavar="PATH", help="agy 실행 파일 (기본: PATH에서 찾음)")
    st = sub.add_parser("agy-status", help="로그인 홈마다 agy 로그인 상태 확인 (무료 agy usage)")
    st.add_argument(
        "--homes", type=int, default=None, metavar="N", help="확인할 홈 수 (기본: 있는 홈, 최소 1)"
    )
    st.add_argument("--agy", metavar="PATH", help="agy 실행 파일 (기본: PATH에서 찾음)")
    st.add_argument("--json", action="store_true")

    sub.add_parser("measure", help="측정 기록: measure mac|linux|summarize ... (orch.measure.record)")
    sub.add_parser("mcp-stub", help="orch MCP stdio 스텁 (orch.mcp.server)")
    return ap


def _exe_options(p: argparse.ArgumentParser) -> None:
    p.add_argument("--claude", metavar="PATH", help="claude 실행 파일 (기본: PATH에서 찾음)")
    p.add_argument("--agy", metavar="PATH", help="agy 실행 파일 (기본: PATH에서 찾음)")


def main(
    argv: Sequence[str] | None = None,
    *,
    context: ck.CheckContext | None = None,
    isatty: bool | None = None,
    input_fn: Callable[[str], str] = input,
    out: TextIO | None = None,
    err: TextIO | None = None,
) -> int:
    """Entry point of ``orch-p0`` and ``python -m orch.dev``.

    Keyword arguments exist for tests: a prepared ``context`` (fake runners,
    fake credential reader), the TTY answer and the input function of the gate.
    """
    args_list = list(sys.argv[1:] if argv is None else argv)
    out = out or sys.stdout
    err = err or sys.stderr
    if args_list and args_list[0] in _DELEGATED:
        return _delegate(args_list[0], args_list[1:])
    try:
        args = _parser().parse_args(args_list)
    except _UsageError as e:
        err.write(f"orch-p0: {e}\n")
        return EXIT_USAGE
    ctx = context or ck.CheckContext()
    for harness in ("claude", "agy"):
        path = getattr(args, harness, None)
        if path:
            ctx.exe[harness] = path
    if args.cmd == "detect":
        try:
            baselines = _baselines(args)
        except _UsageError as e:
            err.write(f"orch-p0: {e}\n")
            return EXIT_USAGE
        follow = _follow(ctx, baselines) if args.follow else None
        return _detect(ctx, as_json=args.json, out=out, follow=follow)
    if args.cmd == "fixtures":
        return _fixtures_redact([Path(x) for x in args.paths] or [ctx.recorded_root()], out=out, err=err)
    if args.cmd == "agy-login":
        tty = sys.stdin.isatty() if isatty is None else isatty
        return _agy_login(ctx, home_n=args.home, force=args.force, isatty=tty, out=out, err=err)
    if args.cmd == "agy-status":
        return _agy_status(ctx, count=args.homes, as_json=args.json, out=out, err=err)
    if args.checks_cmd == "list":
        return _list(_KINDS[args.kind], as_json=args.json, out=out)
    return _run(
        args,
        ctx,
        isatty=sys.stdin.isatty() if isatty is None else isatty,
        input_fn=input_fn,
        out=out,
        err=err,
    )


def _fixtures_redact(paths: list[Path], *, out: TextIO, err: TextIO) -> int:
    try:
        changed, findings = ck.reredact_recordings(paths)
    except (OSError, UnicodeDecodeError) as e:
        err.write(f"orch-p0: {e}\n")
        return EXIT_USAGE
    for path in changed:
        out.write(f"가림: {path}\n")
    out.write(f"바꾼 파일 {len(changed)}개\n")
    for line in findings:
        err.write(f"orch-p0: 비밀값처럼 보이는 값이 남음: {line}\n")
    return EXIT_FAILED if findings else EXIT_OK


# ------------------------------------------------------------------ agy login homes

_STATE_KO = {"ok": "로그인됨", "auth": "로그인 필요", "error": "알 수 없음"}


#: Detection problems that mean there is no agy to run at all (``detect.resolve_exe``).
_EXE_UNRESOLVED = frozenset({pc.EXE_RELATIVE, pc.EXE_MISSING, pc.EXE_NOT_EXECUTABLE})


def _agy_exe(ctx: ck.CheckContext, err: TextIO) -> str | None:
    """The agy to log in or check the login with (detection: --version/--help only).

    Detection is the paid checks' gate. A login and the free ``agy usage`` need no
    conformance, so an agy that detection refuses for its version or flags (an
    auto-updated PATH agy the manager did not follow, say) is used with a warning, as the
    setup guide does (``resolve_exe`` only). Only an agy that cannot be found is refused."""
    exe, det_ev = ck._detected_exe(ctx, "agy")
    if exe is not None:
        return exe
    codes = list(det_ev.get("detect_problems") or [])
    problems = ", ".join(codes)
    if not codes or set(codes) & _EXE_UNRESOLVED or not det_ev.get("exe"):
        err.write(f"orch-p0: agy를 쓸 수 없습니다(탐지 거부{': ' + problems if problems else ''})\n")
        return None
    err.write(
        f"orch-p0: 경고: 이 agy는 시험을 통과한 버전이 아닙니다({problems}). "
        "로그인과 무료 상태 확인에는 그대로 씁니다\n"
    )
    return str(det_ev["exe"])


def _agy_login(
    ctx: ck.CheckContext, *, home_n: int, force: bool, isatty: bool, out: TextIO, err: TextIO
) -> int:
    if home_n < 1:
        err.write("orch-p0: --home은 1 이상입니다\n")
        return EXIT_USAGE
    if not isatty:
        err.write("orch-p0: agy 로그인은 사람이 터미널에서 직접 합니다. 터미널에서 실행하세요\n")
        return EXIT_USAGE
    exe = _agy_exe(ctx, err)
    if exe is None:
        return EXIT_FAILED
    home = ctx.agy_login_home(home_n)
    try:
        agyhome.ensure_login_home(home)
    except OSError as e:
        err.write(f"orch-p0: 로그인 홈을 만들지 못했습니다: {e}\n")
        return EXIT_FAILED
    before = ctx.agy_home_status(exe, home)
    if before.ok and not force:
        out.write(f"agy 로그인 홈 {home_n}은 이미 로그인돼 있습니다 ({home}). 다시 하려면 --force\n")
        return EXIT_OK
    out.writelines(line + "\n" for line in agyhome.login_plan_ko(exe, home, home_n))
    out.flush()
    run = ctx.agy_login_runner or subprocess.run
    try:
        rc = agyhome.run_login(exe, home, environ=os.environ, run=run)
    except OSError as e:
        err.write(f"orch-p0: agy를 실행하지 못했습니다: {e}\n")
        return EXIT_FAILED
    ctx._agy_status.pop((exe, home), None)
    after = ctx.agy_home_status(exe, home)
    out.write(
        f"agy가 끝났습니다(종료 코드 {rc}). 로그인 홈 {home_n}: {_STATE_KO.get(after.state, after.state)}"
    )
    out.write(f" — {after.reason_ko}\n" if after.reason_ko and not after.ok else "\n")
    return EXIT_OK if after.ok else EXIT_FAILED


def _agy_status(ctx: ck.CheckContext, *, count: int | None, as_json: bool, out: TextIO, err: TextIO) -> int:
    if count is not None and count < 1:
        err.write("orch-p0: --homes는 1 이상입니다\n")
        return EXIT_USAGE
    if count is None:
        root = ctx.orch_paths().agy_homes
        found = (
            [int(p.name) for p in root.iterdir() if p.name.isdigit() and int(p.name) >= 1]
            if root.is_dir()
            else []
        )
        count = max([1, *found])
    homes = [(n, ctx.agy_login_home(n)) for n in range(1, count + 1)]
    exe = _agy_exe(ctx, err)
    rows = []
    for n, home in homes:
        st = (
            ctx.agy_home_status(exe, home)
            if exe is not None
            else agyhome.HomeStatus(home, "error", "agy 없음")
        )
        rows.append({"home": n, "path": str(home), "state": st.state, "reason": st.reason_ko})
    if as_json:
        out.write(json.dumps({"homes": rows}, ensure_ascii=False, indent=2) + "\n")
    else:
        for r in rows:
            note = f" — {r['reason']}" if r["reason"] and r["state"] != "ok" else ""
            out.write(
                f"agy 로그인 홈 {r['home']}: {_STATE_KO.get(r['state'], r['state'])} ({r['path']}){note}\n"
            )
        if any(r["state"] == "auth" for r in rows):
            out.write(f"할 일: {agyhome.LOGIN_TODO_KO} [--home N]\n")
    return EXIT_OK if all(r["state"] == "ok" for r in rows) else EXIT_FAILED


def _delegate(cmd: str, rest: list[str]) -> int:
    if cmd == "measure":
        from orch.measure import record

        return record.main(rest)
    from orch.mcp import server

    return server.main(rest)


# ------------------------------------------------------------------ detect


def _baselines(args: argparse.Namespace) -> dict[str, str]:
    """``--baseline HARNESS=PATH`` -> {harness: absolute path}; only with ``--follow``."""
    if args.baseline and not args.follow:
        raise _UsageError("--baseline은 --follow와 함께 씁니다")
    out: dict[str, str] = {}
    for item in args.baseline:
        harness, sep, path = item.partition("=")
        if not sep or harness not in ck.CAPABILITIES or not path.strip():
            names = ", ".join(ck.CAPABILITIES)
            raise _UsageError(f"--baseline은 하네스=실행 파일 꼴입니다 (하네스: {names}): {item!r}")
        out[harness] = os.path.abspath(os.path.expanduser(path.strip()))
    return out


def _follow(ctx: ck.CheckContext, baselines: dict[str, str]) -> list[dict[str, Any]]:
    """What the manager does at start, for each CLI: ``ensure_pinned`` then ``follow_up``.

    Free: only ``--version`` and help commands run, on staged copies (``orch.cliver``).
    A baseline is pinned only when nothing usable is pinned yet, and only if detection
    accepts it (a tested version); the CLI on PATH (or ``--claude``/``--agy``) is then
    judged against it. Paid checks accept what this auto-promotes (``auto_promoted``).
    """
    store = ctx.cli_versions()
    rows: list[dict[str, Any]] = []
    for harness in ("claude", "agy"):
        cap = ck.CAPABILITIES[harness]
        exe = ctx.exe.get(harness)
        base = baselines.get(harness)
        if base is not None:
            pinned = store.ensure_pinned(cap, exe=base, exe_name=harness)
        else:
            pinned = store.ensure_pinned(cap, exe=exe)
        followed = store.follow_up(cap, exe=exe)
        rows.append(
            {
                "harness": harness,
                "baseline": base,
                "pin": {
                    "action": pinned.action,
                    "version": pinned.version,
                    "how": pinned.how,
                    "problems": [{"code": p.code, "detail": p.detail} for p in pinned.problems],
                    "message_ko": pinned.message_ko,
                },
                "follow": followed.as_dict(),
                "current": store.current(harness),
            }
        )
    return rows


def _follow_lines(row: dict[str, Any]) -> list[str]:
    harness, pin, fol = row["harness"], row["pin"], row["follow"]
    lines = []
    if pin["action"] == "kept":
        what = pin["message_ko"] or f"고정한 {harness} {pin['version']} 그대로"
        if row["baseline"]:
            what += " (이미 고정한 버전이 있어 --baseline은 쓰지 않음)"
    else:
        what = pin["message_ko"] or f"{harness} {pin['version']} 고정"
    lines.append(f"  고정: {what}")
    if fol["action"] == "none" and not fol["message_ko"]:
        lines.append(f"  따라가기: 따라갈 새 버전 없음 (지금 {row['current'] or '고정 없음'})")
    else:
        lines.append(f"  따라가기: {fol['message_ko']}")
    for key, label in (
        ("added_flags", "새 플래그"),
        ("removed_flags", "빠진 플래그"),
        ("added_commands", "새 명령"),
        ("removed_commands", "빠진 명령"),
    ):
        if fol[key]:
            lines.append(f"    {label}: {', '.join(fol[key])}")
    for p in fol["problems"]:
        lines.append(f"    - {p['code']}: {p['detail']}")
    if fol["action"] == "refused" and row["current"] is None and not row["baseline"]:
        tested = ck.CAPABILITIES[harness].tested_versions
        lines.append(
            f"  → 시험한 버전({tested})의 {harness} 실행 파일이 있으면 "
            f"--baseline {harness}=<그 파일>로 먼저 고정한 뒤 다시 실행하세요"
        )
    return lines


def _detect(
    ctx: ck.CheckContext, *, as_json: bool, out: TextIO, follow: list[dict[str, Any]] | None = None
) -> int:
    if follow is not None and not as_json:
        for row in follow:
            out.write(f"{row['harness']} 버전 따라가기\n")
            out.writelines(line + "\n" for line in _follow_lines(row))
    rows = []
    for harness in ("claude", "agy"):
        det = ctx.probe(harness).detection
        rows.append(
            {
                "harness": harness,
                "exe": det.exe,
                "version": det.version,
                "tested_versions": ck.CAPABILITIES[harness].tested_versions,
                "in_tested_range": det.in_tested_range,
                # Passed only because orch followed it after the free checks (orch.cliver).
                "auto_promoted": det.in_allowed_set,
                "missing_flags": list(det.missing_flags),
                "problems": [{"code": p.code, "detail": p.detail} for p in det.problems],
                "ok": det.ok,
            }
        )
    if as_json:
        doc: dict[str, Any] = {"detections": rows}
        if follow is not None:
            doc["follow"] = follow
        out.write(json.dumps(doc, ensure_ascii=False, indent=2) + "\n")
    else:
        for r in rows:
            mark = "사용 가능" if r["ok"] else "거부"
            out.write(f"{r['harness']}: {mark} — {r['exe']} 버전 {r['version'] or '모름'}")
            if r["auto_promoted"]:
                out.write(
                    f" (시험 범위 {r['tested_versions']} 밖, 자동으로 따라간 버전:"
                    " 무료 점검 통과, 유료 점검은 아직)\n"
                )
            else:
                out.write(f" (시험 범위 {r['tested_versions']})\n")
            if r["missing_flags"]:
                out.write(f"  없는 필수 플래그: {', '.join(r['missing_flags'])}\n")
            for p in r["problems"]:
                out.write(f"  - {p['code']}: {p['detail']}\n")
    return EXIT_OK if all(r["ok"] for r in rows) else EXIT_FAILED


# ------------------------------------------------------------------ list


def _check_row(c: ck.Check) -> dict[str, Any]:
    return {
        "id": c.id,
        "kind": c.kind.value,
        "harness": c.harness,
        "title": c.title,
        "source": c.source,
        "expected_calls": c.expected_calls,
        "route": c.route,
        "dangerous": c.dangerous,
        "settles": list(c.settles),
        "instructions": c.instructions or None,
    }


def _list(kinds: Sequence[ck.Kind], *, as_json: bool, out: TextIO) -> int:
    items = [c for c in ck.REGISTRY if c.kind in kinds]
    if as_json:
        out.write(json.dumps({"checks": [_check_row(c) for c in items]}, ensure_ascii=False, indent=2) + "\n")
        return EXIT_OK
    for kind in kinds:
        group = [c for c in items if c.kind is kind]
        if not group:
            continue
        out.write(f"[{KIND_KO[kind]}] {len(group)}개\n")
        for c in group:
            extra = ""
            if c.kind is ck.Kind.PAID:
                extra = f" — 모델 턴 {c.expected_calls}회, {c.route}"
                if c.dangerous:
                    extra += ", 위험(--include-dangerous 필요)"
            out.write(f"  {c.id}: {c.title} ({c.source}){extra}\n")
    return EXIT_OK


# ------------------------------------------------------------------ run


def _select(args: argparse.Namespace) -> list[ck.Check]:
    if args.only:
        unknown = [i for i in args.only if i not in {c.id for c in ck.REGISTRY}]
        if unknown:
            raise _UsageError(f"알 수 없는 점검: {', '.join(unknown)}")
        dangerous = [i for i in args.only if ck.get(i).dangerous]
        if dangerous and not args.include_dangerous:
            raise _UsageError(f"위험 점검은 --include-dangerous가 필요합니다: {', '.join(dangerous)}")
    return ck.select(kinds=_KINDS[args.kind], only=args.only, include_dangerous=args.include_dangerous)


def _run(
    args: argparse.Namespace,
    ctx: ck.CheckContext,
    *,
    isatty: bool,
    input_fn: Callable[[str], str],
    out: TextIO,
    err: TextIO,
) -> int:
    try:
        selected = _select(args)
    except _UsageError as e:
        err.write(f"orch-p0: {e}\n")
        return EXIT_USAGE
    if not selected:
        err.write("orch-p0: 실행할 점검이 없습니다\n")
        return EXIT_USAGE
    paid = [c for c in selected if c.kind is ck.Kind.PAID]
    try:
        _paid_models(args, ctx, paid)
    except _UsageError as e:
        err.write(f"orch-p0: {e}\n")
        return EXIT_USAGE
    if paid:
        gate_out = err if args.json else out
        if not paidgate.confirm_paid(
            paid, flag_given=args.confirm_paid_tests, isatty=isatty, input_fn=input_fn, out=gate_out
        ):
            return EXIT_USAGE
    ctx.paid_confirmed = bool(paid)
    ctx.record_fixtures = args.record_fixtures
    ctx.keep_workdirs = ctx.keep_workdirs or args.keep_workdirs
    if not args.json:
        ctx.log = lambda msg: err.write(f"  … {msg}\n")

    reports: list[ck.CheckReport] = []
    for c in selected:
        if not args.json:
            out.write(f"{c.id} ({KIND_KO[c.kind]}): {c.title}\n")
            out.flush()
        rep = ck.run_check(c, ctx)
        reports.append(rep)
        if not args.json:
            _print_result(rep, out)
    code = EXIT_FAILED if any(r.result.status is ck.Status.FAIL for r in reports) else EXIT_OK
    counts = {s.value: sum(r.result.status is s for r in reports) for s in ck.Status}
    if args.json:
        doc = {"results": [r.as_dict() for r in reports], "counts": counts, "exit_code": code}
        out.write(json.dumps(doc, ensure_ascii=False, indent=2) + "\n")
    else:
        parts = [f"{STATUS_KO[s]} {counts[s.value]}" for s in ck.Status if counts[s.value]]
        out.write(f"합계 {len(reports)}개: " + ", ".join(parts) + "\n")
    return code


def _paid_models(args: argparse.Namespace, ctx: ck.CheckContext, paid: Sequence[ck.Check]) -> None:
    """Fill ``ctx.models`` from ``--model`` and aliases.toml, before the gate asks anything:
    every harness whose selected paid checks spend model turns needs one (DR-16)."""
    for item in args.model:
        harness, sep, model = item.partition("=")
        if not sep or harness not in ck.CAPABILITIES or not model.strip() or not model.isprintable():
            names = ", ".join(ck.CAPABILITIES)
            raise _UsageError(f"--model은 하네스=모델 꼴입니다 (하네스: {names}): {item!r}")
        ctx.models[harness] = model.strip()
    need = sorted({c.harness for c in paid if c.harness and c.expected_calls > 0} - set(ctx.models))
    if not need:
        return
    path = ctx.aliases_file
    if path is None:
        from orch.paths import Paths

        path = Paths.default().control_file("aliases.toml")
    found = ck.aliases_models(path)
    for harness in need:
        if harness in found:
            ctx.models[harness] = found[harness]
    missing = [h for h in need if h not in ctx.models]
    if missing:
        raise _UsageError(
            "유료 점검에 쓸 모델이 없습니다: "
            + ", ".join(f"--model {h}=<모델 id>" for h in missing)
            + f"를 주거나 aliases.toml({path})의 [harness.<하네스>.default] model을 채우세요"
        )


def _print_result(rep: ck.CheckReport, out: TextIO) -> None:
    res = rep.result
    out.write(f"  → {STATUS_KO[res.status]} ({rep.duration_s:.1f}초): {res.notes}\n")
    if res.status is ck.Status.FAIL:
        text = json.dumps(rep.as_dict()["evidence"], ensure_ascii=False)
        out.write(f"    근거: {text[:600]}{'…' if len(text) > 600 else ''}\n")
    for p in _recorded_paths(res.evidence):
        out.write(f"    녹화: {p}\n")
    out.flush()


def _recorded_paths(evidence: dict[str, Any]) -> list[str]:
    found: list[str] = []
    for key, value in evidence.items():
        if key == "recorded" and isinstance(value, list):
            found += [str(Path(v)) for v in value]
        elif isinstance(value, dict):
            found += _recorded_paths(value)
    return found


if __name__ == "__main__":  # pragma: no cover
    raise SystemExit(main())
