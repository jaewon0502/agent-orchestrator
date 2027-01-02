"""Fake worker CLI for process-control tests. Run as ``[sys.executable, this_file]``.

Behaviour is driven only by these environment variables (all optional):

  FAKE_FIXTURE          jsonl file; each non-empty line is printed to stdout and flushed
  FAKE_LINE_DELAY       seconds to sleep before each fixture line (default 0)
  FAKE_TOUCH_FILE       append a line to this file after the fixture (settings_changed tests)
  FAKE_ECHO_STDIN=1     after the fixture, print {"type": "echo", "line": ...} per stdin line until EOF
  FAKE_STDERR           text written to stderr after the fixture
  FAKE_STDERR_REPEAT    write FAKE_STDERR this many times (default 1)
  FAKE_STDERR_FIRST=1   write FAKE_STDERR before the fixture instead of after it (a CLI
                        warning at startup, before its init line)
  FAKE_SLEEP            seconds to sleep before exiting (default 0)
  FAKE_EXIT             exit code (default 0)
  FAKE_IGNORE_SIGINT=1  ignore SIGINT
  FAKE_IGNORE_SIGTERM=1 ignore SIGTERM
  FAKE_SIGINT_EXIT      exit code used on SIGINT when not ignored (default 130)
  FAKE_SIGINT_LINE      line printed to stdout on SIGINT before exiting (a CLI ending its turn)
  FAKE_SPAWN_CHILD=1    start a sleeping grandchild in the same process group and print
                        {"type": "child", "pid": N} first
  FAKE_CHILD_KEEPS_STDOUT=1  the grandchild inherits stdout (holds the pipe open)
  FAKE_MAX_LIFETIME     hard cap in seconds via SIGALRM; the grandchild sleeps this long
                        (default 30), so nothing outlives a broken test for long
  FAKE_DUMP_ENV         path: write the whole environment there as JSON, first thing
  FAKE_WRITE_FILES      JSON object {path: text}, written before the fixture; a relative path
                        is relative to the working directory (the worktree), an absolute one
                        is written as given (a worker writing outside its worktree)

Signal dispositions are set before the grandchild starts, so an ignored signal
is inherited by it (as with a real CLI and its tool processes).
"""

from __future__ import annotations

import json
import os
import signal
import sys
import time

env = os.environ.get


def _write_stdout(text: str) -> None:
    # os.write, not sys.stdout: also called from the SIGINT handler.
    data = (text + "\n").encode("utf-8")
    while data:
        data = data[os.write(1, data) :]


def _on_sigint(signum: int, frame: object) -> None:
    line = env("FAKE_SIGINT_LINE")
    if line:
        _write_stdout(line)
    os._exit(int(env("FAKE_SIGINT_EXIT", "130")))


def _write_stderr() -> None:
    text = env("FAKE_STDERR")
    if text:
        data = text.encode("utf-8")
        for _ in range(int(env("FAKE_STDERR_REPEAT", "1"))):
            sys.stderr.buffer.write(data)
        sys.stderr.buffer.flush()


def main() -> int:
    max_lifetime = float(env("FAKE_MAX_LIFETIME", "30"))
    signal.alarm(max(1, int(max_lifetime)))  # default SIGALRM action ends the process
    signal.signal(signal.SIGINT, signal.SIG_IGN if env("FAKE_IGNORE_SIGINT") == "1" else _on_sigint)
    if env("FAKE_IGNORE_SIGTERM") == "1":
        signal.signal(signal.SIGTERM, signal.SIG_IGN)

    dump = env("FAKE_DUMP_ENV")
    if dump:
        with open(dump, "w", encoding="utf-8") as f:
            json.dump(dict(os.environ), f)

    writes = env("FAKE_WRITE_FILES")
    if writes:
        for path, text in json.loads(writes).items():
            parent = os.path.dirname(path)
            if parent:
                os.makedirs(parent, exist_ok=True)
            with open(path, "w", encoding="utf-8") as f:
                f.write(text)

    if env("FAKE_SPAWN_CHILD") == "1":
        import subprocess

        keep = env("FAKE_CHILD_KEEPS_STDOUT") == "1"
        child = subprocess.Popen(
            [sys.executable, "-I", "-S", "-c", f"import time; time.sleep({max_lifetime})"],
            stdin=subprocess.DEVNULL,
            stdout=None if keep else subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        _write_stdout(json.dumps({"type": "child", "pid": child.pid}))

    stderr_first = env("FAKE_STDERR_FIRST") == "1"
    if stderr_first:
        _write_stderr()

    delay = float(env("FAKE_LINE_DELAY", "0"))
    fixture = env("FAKE_FIXTURE")
    if fixture:
        with open(fixture, encoding="utf-8") as f:
            for line in f:
                line = line.rstrip("\r\n")
                if not line:
                    continue
                if delay:
                    time.sleep(delay)
                _write_stdout(line)

    touch = env("FAKE_TOUCH_FILE")
    if touch:
        with open(touch, "a", encoding="utf-8") as f:
            f.write("touched by fake_cli\n")

    if env("FAKE_ECHO_STDIN") == "1":
        for line in sys.stdin:
            _write_stdout(json.dumps({"type": "echo", "line": line.rstrip("\r\n")}))

    if not stderr_first:
        _write_stderr()

    # In naps: a signal that comes just as a sleep begins is handled only after that sleep.
    end = time.monotonic() + float(env("FAKE_SLEEP", "0"))
    while (left := end - time.monotonic()) > 0:
        time.sleep(min(left, 0.05))
    return int(env("FAKE_EXIT", "0"))


if __name__ == "__main__":
    code = main()
    sys.stdout.flush()
    os._exit(code)  # do not wait for or reap the grandchild
