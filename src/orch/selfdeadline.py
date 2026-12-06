"""Self-deadline wrapper for one worker process group (DESIGN §2.1, §7.3).

Run as::

    python -I -S selfdeadline.py --deadline <epoch> --parent <manager pid> \\
        --report <json path> [--grace <seconds>] [--unset KEY]... [--setenv KEY=VALUE]... \\
        -- <argv...>

Standard library only, no ``orch`` import: ``-I`` keeps PYTHONPATH, the user site
and the worker's working directory out of ``sys.path`` (§7.2), ``-S`` skips
site-packages and their ``.pth`` files.

The wrapper is the leader of the worker's process group (``orch.proc.spawn``
starts it in a new session). It starts the CLI in the same group with the
inherited stdin, stdout and stderr and waits. It never writes to stdout: that is
the CLI's event stream. Why: the manager may stop or die, and the worker must
still end by itself (§2.1 "작업자마다 스스로 지키는 마감", §7.3 last bullet).

- The CLI exits: the wrapper exits the same way (same exit code; a death by
  SIGINT, SIGTERM, SIGHUP or SIGKILL is re-raised on itself, other signals give
  128+N). If the manager is gone by then, it first kills what is left in the group.
- The deadline passes, or the manager is gone (macOS has no PDEATHSIG, so the
  parent is polled about once a second): SIGINT to the CLI, ``--grace`` seconds,
  SIGTERM to the group, ``--grace`` seconds, SIGKILL to the CLI, then SIGKILL to
  the whole group, this process last. P1a-DEFAULT: time the machine slept does not
  count: the deadline moves by the growth of wall time minus monotonic time (the
  monotonic clock stops during sleep on macOS and Linux), as the manager's own
  monotonic deadline does, so a Mac waking from sleep does not end its workers.
- SIGINT, SIGTERM or SIGHUP sent to the wrapper (the manager's own stop,
  ``orch.proc.terminate``) are forwarded to the CLI. P0-CONFIRM: that claude and
  agy end their turn on the forwarded SIGINT exactly as when they lead the group.

The JSON report (mode 0600, replaced atomically) says what happened. ``reason``:
``running`` (written right after the CLI started), ``child_exit``, ``deadline``,
``parent_gone`` or ``spawn_failed``. ``child_exit`` is the CLI's exit code and
``signal`` the signal that ended it (None when it exited by itself).

The group kill is used only when the wrapper leads its own process group, so a
wrapper started without a new session can never signal its caller's group.

``--unset`` and ``--setenv`` restore the environment the manager built: Python's
C-locale coercion (PEP 538, not turned off by ``-I``) sets ``LC_CTYPE`` at
interpreter start, and macOS adds ``__CF_USER_TEXT_ENCODING``. The CLI gets
exactly the launch environment (§7.2 allowlist).
"""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import time

#: Parent check and wait slice (§2.1: "about every second").
POLL_S = 1.0
#: Default wait after SIGINT and after SIGTERM (§7.3: SIGINT -> 30 s -> SIGTERM).
DEFAULT_GRACE_S = 30.0
#: Wait after SIGKILL to the CLI before the group kill.
KILL_WAIT_S = 5.0
REPORT_VERSION = 1
#: Exit status for a usage error and for a CLI that could not be started (shell convention).
EXIT_USAGE = 2
EXIT_SPAWN_FAILED = 127

FORWARDED = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
#: Signals re-raised on the wrapper so the manager sees the CLI's own ending.
#: Core-dumping signals are not re-raised: they give 128+N instead.
RERAISED = frozenset({signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGKILL})


class UsageError(Exception):
    pass


class Options:
    def __init__(
        self,
        deadline: float,
        parent: int,
        report: str,
        grace: float,
        argv: list[str],
        unset: tuple[str, ...] = (),
        setenv: tuple[tuple[str, str], ...] = (),
    ) -> None:
        self.deadline = deadline
        self.parent = parent
        self.report = report
        self.grace = grace
        self.argv = argv
        self.unset = unset
        self.setenv = setenv


_SINGLE = ("--deadline", "--parent", "--report", "--grace")
_REPEATED = ("--unset", "--setenv")


def parse_args(args: list[str]) -> Options:
    if "--" not in args:
        raise UsageError("missing -- before the command")
    sep = args.index("--")
    head, argv = args[:sep], args[sep + 1 :]
    if not argv:
        raise UsageError("no command after --")
    values: dict[str, str] = {}
    unset: list[str] = []
    setenv: list[tuple[str, str]] = []
    it = iter(head)
    for flag in it:
        if flag not in _SINGLE and flag not in _REPEATED:
            raise UsageError(f"unknown option {flag!r}")
        if flag in values:
            raise UsageError(f"{flag} given twice")
        try:
            value = next(it)
        except StopIteration:
            raise UsageError(f"{flag} needs a value") from None
        if flag == "--unset":
            if not value or "=" in value:
                raise UsageError("--unset needs a variable name")
            unset.append(value)
        elif flag == "--setenv":
            key, sep, val = value.partition("=")
            if not key or not sep:
                raise UsageError("--setenv needs KEY=VALUE")
            setenv.append((key, val))
        else:
            values[flag] = value
    for required in ("--deadline", "--parent", "--report"):
        if required not in values:
            raise UsageError(f"{required} is required")
    try:
        deadline = float(values["--deadline"])
        parent = int(values["--parent"])
        grace = float(values.get("--grace", DEFAULT_GRACE_S))
    except ValueError as e:
        raise UsageError(str(e)) from None
    if deadline != deadline or parent <= 1 or not grace >= 0:  # NaN, init/launchd, negative
        raise UsageError("bad --deadline, --parent or --grace")
    if not os.path.isabs(values["--report"]):
        raise UsageError("--report must be an absolute path")
    return Options(deadline, parent, values["--report"], grace, argv, tuple(unset), tuple(setenv))


def _skew() -> float:
    """Wall time minus monotonic time; it grows by the time the machine slept."""
    return time.time() - time.monotonic()


class Wrapper:
    def __init__(self, opts: Options) -> None:
        self.opts = opts
        self._skew0 = _skew()
        self.child: subprocess.Popen[bytes] | None = None
        self.stopping = False
        self.pending: list[int] = []  # stop signals received before the CLI started
        self.forwarded: list[str] = []
        self.stages: list[str] = []
        self.own_group = os.getpgrp() == os.getpid()

    # ---------------------------------------------------------------- signals

    def on_signal(self, signum: int, frame: object) -> None:
        if self.stopping:
            return  # our own group SIGTERM during a self stop
        child = self.child
        if child is None:
            self.pending.append(signum)
            return
        self._send(child, signum)
        self.forwarded.append(signal.Signals(signum).name)

    @staticmethod
    def _send(child: subprocess.Popen[bytes], signum: int) -> None:
        # The pid cannot be reused before this process reaps it (returncode set).
        if child.returncode is None:
            try:
                os.kill(child.pid, signum)
            except ProcessLookupError:
                pass

    # ---------------------------------------------------------------- checks

    def parent_gone(self) -> bool:
        if os.getppid() != self.opts.parent:
            return True  # reparented: the manager exited
        try:
            os.kill(self.opts.parent, 0)
        except ProcessLookupError:
            return True
        except PermissionError:
            return False
        return False

    def deadline_now(self) -> float:
        """The deadline in wall time, moved later by the time slept since the start."""
        return self.opts.deadline + max(0.0, _skew() - self._skew0)

    def wait_child(self, timeout: float) -> bool:
        assert self.child is not None
        try:
            self.child.wait(timeout=max(0.0, timeout))
        except subprocess.TimeoutExpired:
            return False
        return True

    # ---------------------------------------------------------------- report

    def report(self, reason: str, **extra: object) -> None:
        child = self.child
        rc = child.returncode if child is not None else None
        data = {
            "version": REPORT_VERSION,
            "reason": reason,
            "wrapper_pid": os.getpid(),
            "child_pid": child.pid if child is not None else None,
            "child_exit": rc if rc is not None and rc >= 0 else None,
            "signal": -rc if rc is not None and rc < 0 else None,
            "deadline": self.opts.deadline,
            "at": time.time(),
            "stages": list(self.stages),
            "forwarded": list(self.forwarded),
        }
        data.update(extra)
        try:
            _write_private(self.opts.report, json.dumps(data, sort_keys=True) + "\n")
        except OSError as e:
            # The report is advisory; supervision goes on without it.
            _err(f"cannot write report: {e.strerror or e}")

    # ---------------------------------------------------------------- main

    def run(self) -> int:
        for sig in FORWARDED:
            signal.signal(sig, self.on_signal)
        for key in self.opts.unset:
            os.environ.pop(key, None)
        for key, value in self.opts.setenv:
            os.environ[key] = value
        try:
            # stdin, stdout and stderr inherited; close_fds keeps every other fd out.
            self.child = subprocess.Popen(self.opts.argv)
        except OSError as e:
            _err(f"cannot start {self.opts.argv[0]!r}: {e.strerror or e}")
            self.report("spawn_failed")
            return EXIT_SPAWN_FAILED
        self.report("running")
        for signum in self.pending:  # a stop that arrived while the CLI was starting
            self._send(self.child, signum)
            self.forwarded.append(signal.Signals(signum).name)
        self.pending.clear()

        while self.child.poll() is None:
            if self.parent_gone():
                return self.self_stop("parent_gone")
            now, deadline = time.time(), self.deadline_now()
            if now >= deadline:
                return self.self_stop("deadline")
            self.wait_child(min(POLL_S, deadline - now))

        rc = self.child.returncode
        assert rc is not None
        orphaned = self.parent_gone()
        self.report("child_exit", parent_gone=orphaned)
        if orphaned:
            # Nobody is left to clean up the CLI's leftovers (§2.1).
            self.stopping = True
            self.kill_group()
        return exit_like(rc)

    def self_stop(self, reason: str) -> int:
        """SIGINT -> grace -> group SIGTERM -> grace -> SIGKILL, this process last (§7.3)."""
        assert self.child is not None
        self.stopping = True
        self.report(reason, stopping=True)
        grace = self.opts.grace
        if self.child.poll() is None:
            self.stages.append("sigint")
            self._send(self.child, signal.SIGINT)
            if not self.wait_child(grace):
                self.stages.append("sigterm")
                if self.own_group:
                    _killpg(signal.SIGTERM)  # the handler ignores it here (stopping)
                else:
                    self._send(self.child, signal.SIGTERM)
                if not self.wait_child(grace):
                    self.stages.append("sigkill")
                    self._send(self.child, signal.SIGKILL)
                    self.wait_child(KILL_WAIT_S)
        self.report(reason)
        self.kill_group()
        rc = self.child.returncode
        return exit_like(rc) if rc is not None else 128 + int(signal.SIGKILL)

    def kill_group(self) -> None:
        """SIGKILL to everything left in the group, this process included (last)."""
        if self.own_group:
            _killpg(signal.SIGKILL)


def _killpg(sig: int) -> None:
    try:
        os.killpg(os.getpgrp(), sig)
    except (ProcessLookupError, PermissionError):
        pass


def exit_like(rc: int) -> int:
    """Exit status matching the CLI's: same code, or the same signal when possible."""
    if rc >= 0:
        return rc
    sig = -rc
    if sig in RERAISED:
        try:
            if sig != signal.SIGKILL:
                signal.signal(sig, signal.SIG_DFL)
            signal.pthread_sigmask(signal.SIG_UNBLOCK, [sig])
            os.kill(os.getpid(), sig)
            time.sleep(1.0)  # an unblocked signal to oneself is delivered before kill returns
        except OSError:
            pass
    return 128 + sig


def _write_private(path: str, text: str) -> None:
    """Write ``path`` (0600) through a temp file and rename; never follow a symlink."""
    directory, name = os.path.split(path)
    tmp = os.path.join(directory, f".{name}.{os.getpid()}.tmp")
    try:
        os.unlink(tmp)
    except FileNotFoundError:
        pass
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC
    fd = os.open(tmp, flags, 0o600)
    try:
        data = text.encode("utf-8")
        while data:
            data = data[os.write(fd, data) :]
    finally:
        os.close(fd)
    os.replace(tmp, path)


def _err(message: str) -> None:
    try:
        sys.stderr.write(f"selfdeadline: {message}\n")
        sys.stderr.flush()
    except (OSError, ValueError):
        pass


def main(argv: list[str]) -> int:
    try:
        opts = parse_args(argv[1:])
    except UsageError as e:
        _err(f"usage: {e}")
        return EXIT_USAGE
    return Wrapper(opts).run()


if __name__ == "__main__":
    sys.exit(main(sys.argv))
