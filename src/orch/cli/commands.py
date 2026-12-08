"""`orch`, `orch stop` and the internal commands (DESIGN §18.1, §19.3).

The person types only ``orch`` and ``orch stop``. The internal commands below map
1:1 onto human-socket ops; the home screen offers the same actions, and scripts
and tests call them directly. They are left out of ``orch --help`` (§18.1).

Exit codes: 0 ok, 1 refused or failed, 2 usage, 3 manager unavailable.
"""

from __future__ import annotations

import argparse
import shutil
import sqlite3
from collections.abc import Mapping, Sequence
from dataclasses import asdict
from typing import Any

from orch import agyhome, homelock, ids, owner_names
from orch import events as events_mod
from orch.control.init import init as control_init
from orch.human.client import HumanError, ManagerUnavailable
from orch.human.protocol import CRED_KINDS, MAX_MESSAGE_BYTES, Op, ProtocolError
from orch.human.render import render_status, render_top
from orch.human.server import SocketPathTooLong, check_socket_path, refusal_ko
from orch.human.wordtable import SECRET_HINT_KO, SecretDetected, interpret
from orch.model import GoalState
from orch.peercheck import PeerLevel
from orch.store import repo

from .backend import EXIT_FAILED, EXIT_OK, EXIT_UNAVAILABLE, EXIT_USAGE
from .context import Context
from .fmt import clean_block, clean_line, event_line, goal_line, goal_show_lines, result_ko
from .home import REFRESH_S, HomeScreen
from .inputs import InputError, read_text_file, resolve_repo
from .setup import (
    SetupDeps,
    SetupGuide,
    check_agy_login,
    check_cli_version,
    needs_setup,
    popen_runner,
    store_claude_token,
)
from .term import CLEAR, AnsiTerminal

__all__ = ["HELP_KO", "INTERNAL_COMMANDS", "STOP_HELP_KO", "build_parser", "run"]

HELP_KO = """사용법:
  orch                  홈 화면을 엽니다. 처음이면 설정 안내부터 합니다.
  orch "<하려는 말>"     홈 화면 입력 칸에 쓴 것처럼 처리합니다. 예: orch "L42 보류 풀어"
  orch stop             화면도 모델 호출도 없이 바로 전체 정지합니다.

나머지 일은 모두 orch 홈 화면에서 고르거나 입력 칸에 씁니다.
"""
STOP_HELP_KO = """사용법: orch stop [--card <id> | --offering <id> | --vendor <회사>]
  옵션이 없으면 바로 전체 정지합니다. 관리 프로그램이 몇 초 안에 답하지 않으면
  정지 요청 파일을 남기고, 관리 프로그램이 뜨면 먼저 전체 정지를 합니다.
  부분 정지는 홈 화면의 s 에서도 고를 수 있습니다.
"""
INTERNAL_COMMANDS = frozenset(
    {
        "init",
        "goal",
        "card",
        "status",
        "top",
        "events",
        "log",
        "policy",
        "pause",
        "stop",
        "resume",
        "unhold",
        "cred",
        "offering",
    }
)
_GOAL_FILE_MAX = 256 * 1024
_CARD_FILE_MAX = MAX_MESSAGE_BYTES - 4096
#: `orch cred add` kinds of later phases (§19.3, §7.5, §19.2).
CRED_PHASE_KO = {
    "anthropic-api": "API 키는 P3부터 넣을 수 있습니다 (API 경로가 P3부터입니다).",
    "gemini-api": "API 키는 P3부터 넣을 수 있습니다 (API 경로가 P3부터입니다).",
    "openai-api": "API 키는 P3부터 넣을 수 있습니다 (API 경로가 P3부터입니다).",
    "codex-home": "codex는 꺼 둠입니다 (사용자 결정). 켜기로 정한 뒤 넣습니다.",
    "hf-token": "HF 토큰은 P5부터 씁니다 (HF Jobs).",
    "webhook": "알림 웹훅은 P2부터입니다.",
}


class _UsageError(Exception):
    pass


class _Parser(argparse.ArgumentParser):
    """Usage errors raise instead of exiting, so ``run`` returns 2."""

    def error(self, message: str) -> Any:  # type: ignore[override]
        raise _UsageError(message)


def _scope_args(p: argparse.ArgumentParser) -> None:
    g = p.add_mutually_exclusive_group()
    g.add_argument("--card", metavar="<id>")
    g.add_argument("--offering", metavar="<id>")
    g.add_argument("--vendor", metavar="<회사>")


def build_parser() -> argparse.ArgumentParser:
    """Parser of the internal commands (never shown by `orch --help`)."""
    p = _Parser(prog="orch")
    sub = p.add_subparsers(dest="cmd", required=True)
    sub.add_parser("init")

    goal = sub.add_parser("goal").add_subparsers(dest="goal_cmd", required=True)
    ga = goal.add_parser("add")
    ga.add_argument("repo")
    src = ga.add_mutually_exclusive_group(required=True)
    src.add_argument("--prompt")
    src.add_argument("--file")
    ga.add_argument("--milestone")
    gl = goal.add_parser("list")
    gl.add_argument("--state", choices=[s.value for s in GoalState])
    goal.add_parser("show").add_argument("goal_id")
    goal.add_parser("cancel").add_argument("goal_id")

    card = sub.add_parser("card").add_subparsers(dest="card_cmd", required=True)
    ca = card.add_parser("add")
    ca.add_argument("goal_id")
    ca.add_argument("--file", required=True)

    sub.add_parser("status")
    sub.add_parser("top").add_argument("--once", action="store_true")
    ev = sub.add_parser("events")
    ev.add_argument("-f", "--follow", action="store_true")
    ev.add_argument("--level", choices=["info", "warn", "high"])
    ev.add_argument("--limit", type=int, default=50)

    log = sub.add_parser("log").add_subparsers(dest="log_cmd", required=True)
    log.add_parser("attempt").add_argument("attempt_id")

    pol = sub.add_parser("policy").add_subparsers(dest="policy_cmd", required=True)
    pol.add_parser("diff")
    pol.add_parser("apply").add_argument("--plan-hash", dest="plan_hash")

    sub.add_parser("pause")
    _scope_args(sub.add_parser("stop"))
    _scope_args(sub.add_parser("resume"))
    uh = sub.add_parser("unhold")
    uh.add_argument("target")
    uh.add_argument("--note")
    # DN-02: a card-problem hold with nothing changed is refused unless forced (with --note).
    uh.add_argument("--force", action="store_true")

    cred = sub.add_parser("cred").add_subparsers(dest="cred_cmd", required=True)
    cadd = cred.add_parser("add")
    cadd.add_argument("kind", choices=list(CRED_KINDS))
    cadd.add_argument("--name")
    cadd.add_argument("--vm")

    off = sub.add_parser("offering").add_subparsers(dest="offering_cmd", required=True)
    off.add_parser("enable").add_argument("offering_id")
    od = off.add_parser("disable")
    od.add_argument("offering_id")
    od.add_argument("--reason")
    return p


# --------------------------------------------------------------------------- output


def _out(ctx: Context, text: str) -> None:
    ctx.out.write(text if text.endswith("\n") else text + "\n")


def _err(ctx: Context, text: str) -> None:
    ctx.err.write(text if text.endswith("\n") else text + "\n")


def _op(ctx: Context, op: Op, args: Mapping[str, Any] | None = None) -> tuple[int, dict[str, Any] | None]:
    try:
        return EXIT_OK, ctx.client().call(op, args)
    except ManagerUnavailable as e:
        _err(ctx, e.message_ko)
        return EXIT_UNAVAILABLE, None
    except HumanError as e:
        for line in clean_block(e.message_ko, max_lines=60) or [e.code]:
            _err(ctx, line)
        return (EXIT_USAGE if e.code == "bad_request" else EXIT_FAILED), None


def _simple(ctx: Context, op: Op, args: Mapping[str, Any]) -> int:
    code, res = _op(ctx, op, args)
    if res is not None:
        _out(ctx, result_ko(op, args, res))
    return code


def _scope(ns: argparse.Namespace) -> tuple[str, str | None]:
    for scope in ("card", "offering", "vendor"):
        value = getattr(ns, scope, None)
        if value is not None:
            return scope, value
    return "all", None


# --------------------------------------------------------------------------- status / view


def print_status(ctx: Context) -> int:
    """`orch status`, and `orch` without a controlling terminal (§2.1, §18.1)."""
    st = ctx.backend().view(Op.STATUS)
    if st.view is None:
        _err(ctx, st.note_ko or "상태를 읽을 수 없습니다.")
        return EXIT_UNAVAILABLE
    if st.note_ko:
        _err(ctx, st.note_ko)
    ctx.out.write(render_status(st.view))
    return EXIT_OK


def cmd_top(ctx: Context, once: bool) -> int:
    backend = ctx.backend()
    interactive = ctx.interactive()
    if once or not interactive:
        st = backend.view(Op.TOP)
        if st.view is None:
            _err(ctx, st.note_ko or "상태를 읽을 수 없습니다.")
            return EXIT_UNAVAILABLE
        if st.note_ko:
            _err(ctx, st.note_ko)
        ctx.out.write(render_top(st.view, width=shutil.get_terminal_size().columns, color=interactive))
        return EXIT_OK
    try:
        while True:
            st = backend.view(Op.TOP)
            text = CLEAR + (f"! {st.note_ko}\n" if st.note_ko else "")
            if st.view is not None:
                text += render_top(st.view, width=shutil.get_terminal_size().columns, color=True)
            ctx.out.write(text)
            ctx.out.flush()
            ctx.sleep(REFRESH_S)
    except KeyboardInterrupt:
        return EXIT_OK


def _events(ctx: Context, args: dict[str, Any]) -> tuple[int, list[Mapping[str, Any]]]:
    try:
        res = ctx.client().call(Op.EVENTS, args)
        evs = res.get("events")
        return EXIT_OK, [e for e in evs if isinstance(e, Mapping)] if isinstance(evs, list) else []
    except ManagerUnavailable as e:
        backend = ctx.backend()
        with backend.ro() as conn:
            if conn is None:
                _err(ctx, e.message_ko)
                return EXIT_UNAVAILABLE, []
            try:
                recs = events_mod.list_events(
                    conn, since_id=args.get("since_id"), level=args.get("level"), limit=args.get("limit", 50)
                )
            except sqlite3.Error:
                _err(ctx, e.message_ko)
                return EXIT_UNAVAILABLE, []
        return EXIT_OK, [asdict(r) for r in recs]
    except HumanError as e:
        _err(ctx, clean_line(e.message_ko, 300))
        return (EXIT_USAGE if e.code == "bad_request" else EXIT_FAILED), []


def cmd_events(ctx: Context, follow: bool, level: str | None, limit: int) -> int:
    args: dict[str, Any] = {"limit": max(1, min(1000, limit))}
    if level:
        args["level"] = level
    code, evs = _events(ctx, args)
    if code != EXIT_OK:
        return code
    for e in evs:
        _out(ctx, event_line(e))
    if not follow:
        return EXIT_OK
    last = str(evs[-1]["id"]) if evs else None
    try:
        while True:
            ctx.sleep(REFRESH_S)
            more = dict(args)
            if last and ids.is_id(last, ids.Kind.EVENT):
                more["since_id"] = last
            code, evs = _events(ctx, more)
            for e in evs:
                _out(ctx, event_line(e))
            if evs:
                last = str(evs[-1]["id"])
            ctx.out.flush()
    except KeyboardInterrupt:
        return EXIT_OK


# --------------------------------------------------------------------------- commands


def cmd_init(ctx: Context) -> int:
    # P1a-DEFAULT: init needs a terminal (it creates the person's directories; a script
    # should not do that by accident). The setup guide runs the same init.
    if not ctx.interactive():
        _err(ctx, "orch init은 터미널에서 직접 실행하세요.")
        return EXIT_FAILED
    try:  # before anything is created: no manager could serve a too-long socket path
        check_socket_path(ctx.paths.human_socket)
    except SocketPathTooLong as e:
        _err(ctx, e.message_ko)
        return EXIT_FAILED
    report = control_init(ctx.paths)
    _out(
        ctx,
        f"폴더 {len(report.created_dirs)}개와 파일 {len(report.written_files)}개를 만들었습니다"
        f" (이미 있던 파일 {len(report.kept_files)}개는 그대로 둠).",
    )
    _out(ctx, f"제어 파일: {ctx.paths.control}")
    for d in report.loose_dirs:
        if d in report.tightened_dirs:
            _err(ctx, f"주의: {d} 는 다른 사용자도 읽거나 쓸 수 있어 0700으로 바꿨습니다.")
        else:
            _err(ctx, f"주의: {d} 는 다른 사용자도 읽거나 쓸 수 있습니다. 이 사용자의 폴더로 바꾸세요.")
    return EXIT_OK


def cmd_stop(ctx: Context, scope: str, target: str | None) -> int:
    try:
        out = ctx.backend().request_stop(scope, target)
    except ProtocolError as e:
        _err(ctx, e.message_ko)
        return EXIT_USAGE
    (_out if out.ok else _err)(ctx, out.message_ko)
    return out.code


def cmd_goal_add(ctx: Context, ns: argparse.Namespace) -> int:
    try:
        repo_ref = resolve_repo(ns.repo, ctx.cwd())
        prompt = (
            ns.prompt
            if ns.prompt is not None
            else read_text_file(ns.file, ctx.cwd(), max_bytes=_GOAL_FILE_MAX)
        )
    except InputError as e:
        _err(ctx, e.message_ko)
        return EXIT_FAILED
    args: dict[str, Any] = {"repo": repo_ref, "prompt": prompt}
    if ns.milestone:
        args["milestone"] = ns.milestone
    return _simple(ctx, Op.GOAL_ADD, args)


def cmd_goal_list(ctx: Context, state: str | None) -> int:
    args = {"state": state} if state else {}
    try:
        res = ctx.client().call(Op.GOAL_LIST, args)
        goals = [g for g in res.get("goals") or [] if isinstance(g, Mapping)]
    except ManagerUnavailable as e:
        with ctx.backend().ro() as conn:
            if conn is None:
                _err(ctx, e.message_ko)
                return EXIT_UNAVAILABLE
            states = [GoalState(state)] if state else None
            goals = [
                {
                    "id": g.id,
                    "repo_id": g.repo_id,
                    "state": g.state.value,
                    "milestone": g.milestone,
                    "prompt": g.prompt,
                }
                for g in repo.list_goals(conn, states=states)
            ]
    except HumanError as e:
        _err(ctx, clean_line(e.message_ko, 300))
        return EXIT_FAILED
    for g in goals:
        _out(ctx, goal_line(g))
    if not goals:
        _out(ctx, "목표가 없습니다.")
    return EXIT_OK


def cmd_goal_show(ctx: Context, goal_id: str) -> int:
    code, res = _op(ctx, Op.GOAL_SHOW, {"goal_id": goal_id})
    if res is not None:
        for line in goal_show_lines(res):
            _out(ctx, line)
    return code


def cmd_card_add(ctx: Context, goal_id: str, file: str) -> int:
    try:
        text = read_text_file(file, ctx.cwd(), max_bytes=_CARD_FILE_MAX)
    except InputError as e:
        _err(ctx, e.message_ko)
        return EXIT_FAILED
    return _simple(ctx, Op.CARD_ADD, {"goal_id": goal_id, "cards_json": text})


def cmd_log_attempt(ctx: Context, attempt_id: str) -> int:
    code, res = _op(ctx, Op.LOG_ATTEMPT, {"attempt_id": attempt_id})
    if res is not None:
        for line in clean_block(res.get("text") or ""):
            _out(ctx, line)
    return code


def cmd_policy_diff(ctx: Context) -> tuple[int, dict[str, Any] | None]:
    code, res = _op(ctx, Op.POLICY_DIFF)
    if res is None:
        return code, None
    for line in res.get("r2_preflight") or []:  # DN-19: each docker host's readiness check
        _out(ctx, clean_line(str(line), 300))
    if res.get("changed") is False:
        _out(ctx, "반영한 것과 바뀐 것이 없습니다.")
        return code, res
    for line in clean_block(res.get("diff") or ""):
        _out(ctx, line)
    if isinstance(res.get("plan_hash"), str):
        _out(ctx, f"계획 해시: {res['plan_hash']}")
    for name in res.get("ignored") or []:
        _out(ctx, f"반영하지 않는 파일: {clean_line(name, 120)}")
    return code, res


def cmd_policy_apply(ctx: Context, plan_hash: str | None) -> int:
    if plan_hash is None:
        code, res = cmd_policy_diff(ctx)
        if res is None:
            return code
        if res.get("changed") is False:
            return EXIT_OK
        plan_hash = res.get("plan_hash")
        if not isinstance(plan_hash, str):
            _err(ctx, "관리 프로그램 응답에 계획 해시가 없습니다.")
            return EXIT_FAILED
    return _simple(ctx, Op.POLICY_APPLY, {"plan_hash": plan_hash})


def local_refusal(ctx: Context) -> str | None:
    """Why this terminal may not run a step the CLI does on its own (the setup guide, the
    Claude token into the keychain, starting the manager), else None.

    Owner decision 2: those steps reach no manager, so its peer check cannot refuse them;
    the CLI applies the same check to itself. Only a terminal the manager would let
    operate runs them (not the Claude desktop app's panel, not under an agent CLI).
    """
    v = ctx.own_verdict()
    if v.level is PeerLevel.OPERATE:
        return None
    return refusal_ko(v.level, v.reasons, v.agent)


def cmd_cred_add(ctx: Context, kind: str, name: str | None, vm: str | None) -> int:
    # P1a-DEFAULT: only claude-setup-token in P1a; every other kind names its phase and
    # exits 1. The token in the keychain with the manager down is still exit 0 (the
    # manager reads the keychain when it starts). --name is metadata: the keychain
    # account stays creds.CLAUDE_TOKEN_ACCOUNT.
    if kind in CRED_PHASE_KO:
        _err(ctx, CRED_PHASE_KO[kind])
        return EXIT_FAILED
    if vm:
        _err(ctx, "원격 VM 자격증명은 P1c부터 넣을 수 있습니다.")
        return EXIT_FAILED
    if not ctx.interactive():
        _err(ctx, "토큰은 security가 터미널에서 묻습니다. 터미널에서 직접 실행하세요.")
        return EXIT_FAILED
    refused = local_refusal(ctx)
    if refused is not None:
        _err(ctx, f"토큰을 넣지 않았습니다. {refused}.")
        return EXIT_FAILED
    ok = store_claude_token(ctx.err.write, ctx.run_attached, ctx.client(), name=name)
    return EXIT_OK if ok else EXIT_FAILED


def dispatch(ns: argparse.Namespace, ctx: Context) -> int:
    cmd = ns.cmd
    if cmd == "init":
        return cmd_init(ctx)
    if cmd == "status":
        return print_status(ctx)
    if cmd == "top":
        return cmd_top(ctx, ns.once)
    if cmd == "events":
        return cmd_events(ctx, ns.follow, ns.level, ns.limit)
    if cmd == "goal":
        if ns.goal_cmd == "add":
            return cmd_goal_add(ctx, ns)
        if ns.goal_cmd == "list":
            return cmd_goal_list(ctx, ns.state)
        if ns.goal_cmd == "show":
            return cmd_goal_show(ctx, ns.goal_id)
        return _simple(ctx, Op.GOAL_CANCEL, {"goal_id": ns.goal_id})
    if cmd == "card":
        return cmd_card_add(ctx, ns.goal_id, ns.file)
    if cmd == "log":
        return cmd_log_attempt(ctx, ns.attempt_id)
    if cmd == "policy":
        if ns.policy_cmd == "diff":
            return cmd_policy_diff(ctx)[0]
        return cmd_policy_apply(ctx, ns.plan_hash)
    if cmd == "pause":
        return _simple(ctx, Op.PAUSE, {})
    if cmd == "stop":
        return cmd_stop(ctx, *_scope(ns))
    if cmd == "resume":
        scope, target = _scope(ns)
        return _simple(ctx, Op.RESUME, {"scope": scope, "target": target})
    if cmd == "unhold":
        forced = {"force": True} if ns.force else {}
        return _simple(ctx, Op.UNHOLD, {"target": ns.target, "note": ns.note, **forced})
    if cmd == "cred":
        return cmd_cred_add(ctx, ns.kind, ns.name, ns.vm)
    if cmd == "offering":
        if ns.offering_cmd == "enable":
            return _simple(ctx, Op.OFFERING_ENABLE, {"offering_id": ns.offering_id})
        return _simple(ctx, Op.OFFERING_DISABLE, {"offering_id": ns.offering_id, "reason": ns.reason})
    raise AssertionError(cmd)


# --------------------------------------------------------------------------- orch, orch "<말>"


def _setup_deps(ctx: Context, tty: Any) -> SetupDeps:
    # The free checks (gh, git config, scutil, agy usage) start through ctx.popen, like
    # start_detached, so a context that refuses process starts refuses them too.
    probe = popen_runner(ctx.popen)
    return SetupDeps(
        init=control_init,
        run_attached=ctx.run_attached,
        install_launchd=ctx.install_launchd,
        start_manager=ctx.start_manager,
        client=lambda: ctx.client(tty=tty),
        clock=ctx.clock,
        sleep=ctx.sleep,
        detect_names=lambda: owner_names.detect(run=probe, environ=ctx.environ),
        check_agy=lambda: check_agy_login(
            agyhome.account_query_runner(ctx.popen), environ=ctx.environ, home=ctx.paths.agy_home(1)
        ),
        login_agy=lambda: _agy_login_here(ctx),
        login_agy_plan=lambda: agyhome.login_plan_ko("agy", ctx.paths.agy_home(1), 1),
        check_cli=lambda h: check_cli_version(ctx.paths, h, run=probe, env_path=ctx.environ.get("PATH")),
    )


def _agy_login_here(ctx: Context) -> int:
    """The setup guide's agy login: agy from PATH on this terminal in login home 1."""
    from orch.adapters.detect import resolve_exe

    exe, _problem = resolve_exe("agy", env_path=ctx.environ.get("PATH") or "/usr/bin:/bin")
    if exe is None:
        _err(ctx, "PATH에 agy가 없습니다.")
        return 127
    try:
        return agyhome.run_login(exe, ctx.paths.agy_home(1), environ=ctx.environ)
    except homelock.HomeBusy:
        _err(ctx, "다른 orch 실행이 agy 로그인 홈을 쓰는 중입니다. 잠시 뒤 다시 하세요.")
        return 1


def cmd_home(ctx: Context) -> int:
    if not ctx.interactive():
        return print_status(ctx)
    if needs_setup(ctx.paths):
        refused = local_refusal(ctx)
        if refused is not None:
            _err(ctx, f"설정 안내를 열지 않았습니다. {refused}.")
            return print_status(ctx)
        tty = ctx.open_tty()
        if tty is None:
            return print_status(ctx)
        with tty:
            if not SetupGuide(ctx.paths, tty, _setup_deps(ctx, tty)).run():
                return EXIT_OK
    return run_home(ctx)


def run_home(ctx: Context, text: str | None = None) -> int:
    tty = ctx.open_tty()
    if tty is None:
        return print_status(ctx)
    with tty:
        term = AnsiTerminal(tty, fullscreen=text is None)
        screen = HomeScreen(
            term,
            ctx.backend(tty=term),
            clock=ctx.clock,
            cwd=ctx.cwd,
            run_attached=ctx.run_attached,
            start_manager=ctx.start_manager,
            local_refusal=lambda: local_refusal(ctx),
            fullscreen=text is None,
            # DN-27, DN-28: free CLI re-check and the launchd agents, through the context.
            check_cli=lambda h: check_cli_version(
                ctx.paths, h, run=popen_runner(ctx.popen), env_path=ctx.environ.get("PATH")
            ),
            launchd_check=lambda: ctx.launchd_loaded(ctx.paths),
            install_launchd=ctx.install_launchd,
            uninstall_launchd=ctx.uninstall_launchd,
        )
        if text is not None:
            try:
                with term.session():
                    code = screen.one_shot(text)
            except KeyboardInterrupt:
                _err(ctx, "그만뒀습니다.")
                return EXIT_FAILED
            if code is not None:
                return code
            term.fullscreen = screen.fullscreen = True
            screen.want_menu = False
        try:
            with term.session():
                screen.run()
        except KeyboardInterrupt:
            pass  # P1a-DEFAULT: Ctrl-C (or SIGTERM/SIGHUP) on the home screen is q: exit 0
    _out(ctx, "홈 화면을 나갑니다. 관리 프로그램은 계속 돕니다.")
    return EXIT_OK


def cmd_sentence(ctx: Context, text: str) -> int:
    """`orch "<하려는 말>"` (§18.1): like the input box, then exit.

    P1a-DEFAULT: without a controlling terminal it changes nothing, prints the status
    summary and exits 1; before setup it says to run `orch` first and exits 1.
    """
    if isinstance(interpret(text), SecretDetected):
        _err(ctx, SECRET_HINT_KO)
        return EXIT_FAILED
    if not ctx.interactive():
        _err(ctx, "제어 터미널이 없어 조작하지 않았습니다. 상태 요약만 보여 드립니다.")
        print_status(ctx)
        return EXIT_FAILED
    if needs_setup(ctx.paths):
        _err(ctx, "먼저 orch 를 실행해 설정을 마치세요.")
        return EXIT_FAILED
    return run_home(ctx, text)


def run(argv: Sequence[str], ctx: Context) -> int:
    argv = list(argv)
    if not argv:
        return cmd_home(ctx)
    first = argv[0]
    if first in ("-h", "--help", "help"):
        ctx.out.write(HELP_KO)
        return EXIT_OK
    if first == "stop" and any(a in ("-h", "--help") for a in argv[1:]):
        ctx.out.write(STOP_HELP_KO)
        return EXIT_OK
    if first in INTERNAL_COMMANDS:
        try:
            ns = build_parser().parse_args(argv)
        except _UsageError as e:
            _err(ctx, f"사용법이 맞지 않습니다: {e}")
            return EXIT_USAGE
        except SystemExit as e:  # argparse help of an internal command
            return int(e.code or 0) if isinstance(e.code, int) else EXIT_USAGE
        return dispatch(ns, ctx)
    if first.startswith("-"):
        # P1a-DEFAULT: an unknown option is a usage error, never a sentence.
        _err(ctx, f"모르는 옵션입니다: {clean_line(first, 40)}")
        ctx.err.write(HELP_KO)
        return EXIT_USAGE
    return cmd_sentence(ctx, " ".join(argv))
