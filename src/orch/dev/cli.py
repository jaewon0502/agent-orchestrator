"""``orch-p0``: the P0 developer command (DESIGN §14 P0, §19.4 item 2).

Subcommands:

- ``detect``: version and flags of claude and agy (``--version``/``--help`` only, §4.7).
  A version outside ``tested_versions`` that ``orch.cliver`` followed after its free
  checks passes too and is marked as such (``auto_promoted``, owner decision 3).
- ``checks list [--kind ...]``: the P0 check registry.
- ``checks run [--only ID ...] [--kind free|paid|manual|all] [--confirm-paid-tests]
  [--include-dangerous] [--record-fixtures] [--model HARNESS=ID ...] [--json]``: free
  checks by default. Paid checks run only after the paid-test gate (``orch.dev.paidgate``)
  and only with a model for each harness that spends turns: ``--model`` or the
  ``default`` alias in aliases.toml (§4.1: the code holds no model ids, DR-16).
- ``measure mac|linux|summarize ...``: ``orch.measure.record``.
- ``mcp-stub [--record FILE]``: the orch MCP stdio stub (``orch.mcp.server``).

Exit codes: 0 every check passed (skip and needs_manual do not fail), 1 a check
failed, 2 the gate refused or the command line was wrong.
"""

from __future__ import annotations

import argparse
import json
import sys
from collections.abc import Callable, Sequence
from pathlib import Path
from typing import Any, TextIO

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
        return _detect(ctx, as_json=args.json, out=out)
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


def _delegate(cmd: str, rest: list[str]) -> int:
    if cmd == "measure":
        from orch.measure import record

        return record.main(rest)
    from orch.mcp import server

    return server.main(rest)


# ------------------------------------------------------------------ detect


def _detect(ctx: ck.CheckContext, *, as_json: bool, out: TextIO) -> int:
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
        out.write(json.dumps({"detections": rows}, ensure_ascii=False, indent=2) + "\n")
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
