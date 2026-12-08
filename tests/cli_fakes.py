"""Fakes for the `orch` CLI tests (tests/test_cli*.py): no terminal, no manager, no security/launchctl."""

from __future__ import annotations

import contextlib
import io
import os
import shutil
import tempfile
from collections.abc import Callable, Iterator, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import orch
from orch import launchd
from orch.cli.context import Context
from orch.human.client import HumanError, ManagerUnavailable
from orch.human.protocol import Op, ProtocolError, validate_args
from orch.paths import Paths
from orch.peercheck import ProcRow

T0 = 2_000_000.0
FAKE_TOKEN = "sk-ant-oat01-" + "Zq9x" * 10  # token-shaped, not a real token
#: What launchd's import check prints when the python imports this orch (the folder it got).
ORCH_IMPORTED = (str(Path(orch.__path__[0]).resolve()) + "\n").encode()


def import_check_stdout(argv: Any) -> bytes:
    """A fake runner's stdout: :data:`ORCH_IMPORTED` for launchd's import check, else none."""
    return ORCH_IMPORTED if list(argv[1:3]) == ["-c", launchd.IMPORT_CHECK_CODE] else b""


class Clock:
    def __init__(self, t: float = T0) -> None:
        self.t = t

    def __call__(self) -> float:
        return self.t


class FakeClient:
    """Validates args like HumanClient, records calls, answers per op.

    ``answers[op]``: a dict (returned), an exception (raised) or a callable(args) -> dict.
    ``down``: every call raises ManagerUnavailable (still recorded in ``tried``).
    """

    def __init__(self, answers: Mapping[str, Any] | None = None, *, down: bool = False) -> None:
        self.answers: dict[str, Any] = dict(answers or {})
        self.down = down
        self.calls: list[tuple[str, dict[str, Any]]] = []
        self.tried: list[str] = []
        self.timeouts: list[float] = []
        self.ttys: list[Any] = []

    def call(self, op: Op | str, args: Mapping[str, Any] | None = None) -> dict[str, Any]:
        op = Op(op)
        try:
            norm = validate_args(op, dict(args or {}))
        except ProtocolError as e:
            raise HumanError(e.code.value, e.message_ko) from None
        self.tried.append(op.value)
        if self.down:
            raise ManagerUnavailable()
        self.calls.append((op.value, norm))
        ans = self.answers.get(op.value, {})
        if isinstance(ans, BaseException):
            raise ans
        if callable(ans):
            return ans(norm)
        return dict(ans)

    def ops(self) -> list[str]:
        return [op for op, _ in self.calls]

    def without(self, *ops: str) -> list[tuple[str, dict[str, Any]]]:
        return [c for c in self.calls if c[0] not in ops]

    def factory(self) -> Callable[..., FakeClient]:
        def make(timeout: float, tty: Any = None) -> FakeClient:
            self.timeouts.append(timeout)
            self.ttys.append(tty)
            return self

        return make


@dataclass(frozen=True)
class Line:
    """A scripted line for ``readline`` (str, or a callable evaluated when read)."""

    value: str | Callable[[], str]

    def get(self) -> str:
        return self.value() if callable(self.value) else self.value


TICK = object()  # scripted: no key before the poll timeout (the clock moves on)


class FakeTerm:
    """Scripted terminal: bursts (bytes), TICK and Line items, consumed in order."""

    def __init__(self, script: list[Any], *, clock: Clock | None = None, size: tuple[int, int] = (110, 60)):
        self.script = list(script)
        self.clock = clock
        self._size = size
        self.out: list[str] = []
        self.events: list[str] = []

    def _next(self, what: str) -> Any:
        if not self.script:
            raise AssertionError(f"script exhausted while waiting for a {what}")
        return self.script.pop(0)

    def poll(self, timeout: float | None) -> bytes:
        item = self._next("key")
        if item is TICK:
            if self.clock is not None:
                self.clock.t += 2.0
            return b""
        assert isinstance(item, bytes), f"expected a key, script has {item!r}"
        return item

    def read_burst(self) -> bytes:
        item = self._next("burst")
        assert isinstance(item, bytes), f"expected a burst, script has {item!r}"
        self.events.append("read_burst")
        return item

    def readline(self) -> str:
        item = self._next("line")
        assert isinstance(item, Line), f"expected a line, script has {item!r}"
        self.events.append("readline")
        return item.get()

    def flush_input(self) -> None:
        self.events.append("flush")

    def write(self, text: str) -> None:
        self.out.append(text)

    @contextlib.contextmanager
    def keypress_mode(self) -> Iterator[None]:
        yield

    @contextlib.contextmanager
    def cooked(self) -> Iterator[None]:
        self.events.append("cooked_on")
        try:
            yield
        finally:
            self.events.append("cooked_off")

    def size(self) -> tuple[int, int]:
        return self._size

    def text(self) -> str:
        return "".join(self.out)


class FakeIO:
    """Line-mode terminal for the setup guide: readline answers and confirm bursts."""

    def __init__(self, answers: list[Any]) -> None:
        self.answers = list(answers)
        self.out: list[str] = []

    def _next(self) -> Any:
        if not self.answers:
            raise AssertionError("setup guide asked more than the script answers")
        return self.answers.pop(0)

    def readline(self) -> str:
        item = self._next()
        if isinstance(item, Line):
            return item.get()
        assert isinstance(item, str), f"expected a line, script has {item!r}"
        return item

    def read_burst(self) -> bytes:
        item = self._next()
        assert isinstance(item, bytes), f"expected a burst, script has {item!r}"
        return item

    def flush_input(self) -> None:
        pass

    def write(self, text: str) -> None:
        self.out.append(text)

    @contextlib.contextmanager
    def keypress_mode(self) -> Iterator[None]:
        yield

    def text(self) -> str:
        return "".join(self.out)


@contextlib.contextmanager
def short_paths() -> Iterator[Paths]:
    """Paths under a short /tmp dir: a macOS socket path is at most 104 bytes."""
    d = Path(tempfile.mkdtemp(dir="/tmp", prefix="oc"))
    try:
        yield Paths(config_root=d / "c", state_root=d / "s")
    finally:
        shutil.rmtree(d, ignore_errors=True)


def terminal_table(*above: tuple[str, str]) -> dict[int, ProcRow]:
    """A process table where this process runs in a terminal's foreground:
    launchd -> ``above`` (comm, args; outermost first) -> zsh -> this process.

    Default (nothing above): a terminal the person opened, so the CLI's checks of its
    own terminal (owner decision 2) pass whoever runs the tests (an agent CLI included).
    """
    me, uid = os.getpid(), os.geteuid()
    rows = [ProcRow(pid=1, ppid=0, pgid=1, uid=0, tty=None, comm="launchd", args="/sbin/launchd")]
    parent = 1
    for n, (comm, args) in enumerate(above, start=2):
        assert n != me
        rows.append(ProcRow(pid=n, ppid=parent, pgid=n, uid=uid, tty=None, comm=comm, args=args))
        parent = n
    shell = len(above) + 2
    assert shell != me
    rows.append(
        ProcRow(pid=shell, ppid=parent, pgid=shell, uid=uid, tty="ttys001", comm="zsh", args="-zsh", tpgid=me)
    )
    rows.append(
        ProcRow(
            pid=me, ppid=shell, pgid=me, uid=uid, tty="ttys001", comm="Python", args="python3 orch", tpgid=me
        )
    )
    return {r.pid: r for r in rows}


def no_agent() -> None:
    """``Backend(own_agent=...)``: no agent CLI above this process."""
    return None


CLAUDE_APP_PANEL = (("Claude", "/Applications/Claude.app/Contents/MacOS/Claude"),)
CLAUDE_CLI_ABOVE = (("claude", "/Users/dev/.local/bin/claude"),)


def make_ctx(
    paths: Paths, *, interactive: bool = False, client: FakeClient | None = None, **kw: Any
) -> Context:
    kw.setdefault("process_table", terminal_table)
    ctx = Context(
        paths=paths,
        out=io.StringIO(),
        err=io.StringIO(),
        clock=kw.pop("clock", Clock()),
        sleep=kw.pop("sleep", lambda s: None),
        interactive=lambda: interactive,
        open_tty=lambda: None,
        client_factory=client.factory() if client is not None else None,
        python="/usr/bin/python3-fake",
        environ={"PATH": "/usr/bin:/bin", "HOME": "/nonexistent-home", "LANG": "C.UTF-8"},
        **kw,
    )
    return ctx


def out_of(ctx: Context) -> str:
    return ctx.out.getvalue()  # type: ignore[attr-defined]


def err_of(ctx: Context) -> str:
    return ctx.err.getvalue()  # type: ignore[attr-defined]
