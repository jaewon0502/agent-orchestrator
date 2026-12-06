"""Tests for orch.peercheck: socket peer identity and process-tree checks (DESIGN §2.1)."""

from __future__ import annotations

import contextlib
import os
import socket
import struct
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

from orch import peercheck
from orch.peercheck import (
    PS_ARGV,
    AuditToken,
    PeerCheckError,
    PeerIdentity,
    PeerLevel,
    PeerVerdict,
    ProcessTableError,
    ProcRow,
    agent_cli_above,
    agent_cli_name,
    agent_host_app,
    ancestry,
    check_commander_peer,
    check_human_peer,
    is_agent_cli,
    more_restrictive,
    parse_ps,
    peer_audit_token,
    peer_cred_linux,
    peer_identity,
    peer_pid,
    peer_uid,
    process_table,
    same_process,
)

# Output of PS_ARGV on macOS. Column layout copied from a real run on Darwin 27
# (BSD ps); pids, users and paths are made up. ucomm is cut at 16 characters.
MACOS_PS = """\
    1     0     1     0     0 ??       launchd              1 /sbin/launchd
  300     1   300     0   501 ??       Terminal           300 /System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal
 4100   300  4100  4120     0 ttys001  login             4100 login -pf dev
 4101  4100  4101  4120   501 ttys001  zsh               4101 -zsh
 4120  4101  4120  4120   501 ttys001  Python            4120 /opt/homebrew/Cellar/python@3.13/3.13.1/Frameworks/Python.framework/Versions/3.13/Resources/Python.app/Contents/MacOS/Python /Users/dev/.local/bin/orch
 4130  4101  4130  4120   501 ttys001  Python            4130 /opt/homebrew/Cellar/python@3.13/3.13.1/Frameworks/Python.framework/Versions/3.13/Resources/Python.app/Contents/MacOS/Python /Users/dev/.local/bin/orch status
 5000     1  5000     0   501 ??       Claude            5000 /Applications/Claude.app/Contents/MacOS/Claude
 5010  5000  5000     0   501 ??       Claude Helper (R  5010 /Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude Helper (Renderer) --type=renderer
 5020  5000  5020     0   501 ??       disclaimer        5020 /Applications/Claude.app/Contents/Helpers/disclaimer --pgroup -- /Users/dev/Library/Application Support/Claude/claude-code/2.1.336/claude.app/Contents/MacOS/claude --output-format stream-json
 5021  5020  5020     0   501 ??       claude            5021 /Users/dev/Library/Application Support/Claude/claude-code/2.1.336/claude.app/Contents/MacOS/claude --output-format stream-json --verbose
 5030  5021  5030     0   501 ??       zsh               5030 /bin/zsh -c orch status
 5031  5030  5030     0   501 ??       Python            5031 /opt/homebrew/Cellar/python@3.13/3.13.1/Frameworks/Python.framework/Versions/3.13/Resources/Python.app/Contents/MacOS/Python /Users/dev/.local/bin/orch status
 6099   300  6099  6000     0 ttys002  login             6099 login -pf dev
 6100  6099  6100  6000   501 ttys002  zsh               6100 -zsh
 6000  6100  6000  6000   501 ttys002  2.1.336           6000 /Users/dev/.local/bin/claude
 6010  6000  6000  6000   501 ttys002  node              6010 npm exec @upstash/context7-mcp
 6020  6000  6020  6000   501 ttys002  zsh               6020 /bin/zsh -c orch approve A221
 7099   300  7099  7100     0 ttys003  login             7099 login -pf dev
 7100  7099  7100  7100   501 ttys003  agy               7100 agy
"""  # noqa: E501

# Synthetic: procps-ng layout (wider pid columns, "?" for no tty, tpgid -1), not
# recorded. P0-CONFIRM: replace with a real capture from the remote Linux VM.
LINUX_PS = """\
      1       0       1      -1     0 ?        systemd               1 /sbin/init splash
      2       0       0      -1     0 ?        kthreadd              2 [kthreadd]
     45       2       0      -1     0 ?        kworker/0:1-eve      45 [kworker/0:1-events]
    812       1     812      -1     0 ?        sshd                812 sshd: /usr/sbin/sshd -D [listener] 0 of 10-100 startups
   4100     812    4100      -1     0 ?        sshd               4100 sshd: dev [priv]
   4150    4100    4100      -1  1000 ?        sshd               4150 sshd: dev@pts/0
   4151    4150    4151    4300  1000 pts/0    bash               4151 -bash
   4300    4151    4300    4300  1000 pts/0    orch               4300 /usr/bin/python3 /home/dev/.local/bin/orch
   5000       1    5000      -1  1000 ?        node               5000 node /home/dev/.npm-global/bin/gemini --output-format stream-json
   5001    5000    5000      -1  1000 ?        bash               5001 bash -c orch approve A221
   5100       1    5100      -1  1000 ?        Web Content        5100 /usr/lib/firefox/firefox -contentproc -childID 1
"""  # noqa: E501

UID = 501
MANAGER_PID = 900  # never a pid in the synthetic tables


@pytest.fixture(autouse=True)
def own_home(monkeypatch: pytest.MonkeyPatch) -> None:
    """The manager user's home is /Users/dev in these tables, whoever runs the tests."""
    monkeypatch.setattr(peercheck, "_own_home", lambda: "/Users/dev")


def row(pid, ppid, *, pgid=None, uid=UID, tty="ttys001", comm="zsh", args=None, tpgid=None):
    return ProcRow(
        pid=pid,
        ppid=ppid,
        pgid=pid if pgid is None else pgid,
        uid=uid,
        tty=tty,
        comm=comm,
        args=comm if args is None else args,
        tpgid=tpgid,
    )


def table_of(*rows):
    return {r.pid: r for r in rows}


def human_base():
    """launchd -> Terminal -> login -> zsh -> orch (foreground on ttys001)."""
    return table_of(
        row(1, 0, uid=0, tty=None, comm="launchd", args="/sbin/launchd"),
        row(300, 1, tty=None, comm="Terminal", args="/System/Applications/Utilities/Terminal.app/x/Terminal"),
        row(4100, 300, uid=0, comm="login", args="login -pf dev", tpgid=4120),
        row(4101, 4100, comm="zsh", args="-zsh", tpgid=4120),
        row(4120, 4101, comm="Python", args="/usr/bin/python3 /Users/dev/.local/bin/orch", tpgid=4120),
    )


def human(peer_pid, table, **kw):
    kw.setdefault("my_uid", UID)
    kw.setdefault("manager_pid", MANAGER_PID)
    uid = kw.pop("peer_uid", UID)
    return check_human_peer(PeerIdentity(pid=peer_pid, uid=uid), table=table, **kw)


# --- parse_ps / process_table ---------------------------------------------------


def test_parse_macos_capture():
    t = parse_ps(MACOS_PS)
    assert len(t) == len(MACOS_PS.splitlines())
    assert t[1] == ProcRow(pid=1, ppid=0, pgid=1, uid=0, tty=None, comm="launchd", args="/sbin/launchd")
    assert t[4120].tty == "ttys001" and t[4120].tpgid == 4120 and t[4120].pgid == 4120
    assert t[5010].comm == "Claude Helper (R"
    helper = "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/"
    assert t[5010].args.startswith(helper)
    assert t[5021].comm == "claude"
    assert t[5021].args.startswith("/Users/dev/Library/Application Support/Claude/claude-code/")
    assert t[6000].comm == "2.1.336" and t[6000].args == "/Users/dev/.local/bin/claude"
    assert t[5030].tty is None and t[5030].tpgid is None  # macOS prints tpgid 0 without a tty
    assert t[7100].ppid == 7099 and t[7100].uid == 501


def test_parse_linux_synthetic():
    t = parse_ps(LINUX_PS)
    assert len(t) == len(LINUX_PS.splitlines())
    assert t[5100].comm == "Web Content" and t[5100].args.startswith("/usr/lib/firefox/firefox")
    assert t[4300].tty == "pts/0" and t[4300].tpgid == 4300
    assert t[5000].tty is None and t[5000].tpgid is None  # procps prints -1
    assert t[45].comm == "kworker/0:1-eve" and t[45].args == "[kworker/0:1-events]"
    assert t[4150].args == "sshd: dev@pts/0"


def test_parse_strips_padding_and_skips_junk():
    text = "  PID  PPID\n\ngarbage line\n 6010  6000  6000  6000   501 ttys002  node   6010 npm exec x   \n"
    t = parse_ps(text)
    assert list(t) == [6010]
    assert t[6010].args == "npm exec x"


def test_parse_row_without_args():
    t = parse_ps("   77     1    77     0     0 ??       zombie              77\n")
    assert t[77].comm == "zombie" and t[77].args == ""


def test_parse_does_not_split_on_unicode_line_separators():
    # A process title cannot smuggle a fake row for pid 1 through U+2028.
    forged = "    1     0     1     0     0 ??       launchd              1 /sbin/launchd"
    text = f" 6010  6000  6000  6000   501 ttys002  node              6010 x {forged}\n"
    t = parse_ps(text)
    assert list(t) == [6010]
    assert t[6010].args.endswith("/sbin/launchd")


def test_parse_duplicate_pid_fails_closed():
    line = " 4120  4101  4120  4120   501 ttys001  Python            4120 orch\n"
    with pytest.raises(ProcessTableError):
        parse_ps(line + line)


def _fake_run(stdout=b"", returncode=0, exc=None, calls=None):
    def run(argv, **kw):
        if calls is not None:
            calls.append((argv, kw))
        if exc is not None:
            raise exc
        return SimpleNamespace(returncode=returncode, stdout=stdout, stderr=b"")

    return run


def test_process_table_one_ps_call_with_fixed_env():
    calls = []
    t = process_table(_fake_run(MACOS_PS.encode(), calls=calls), timeout=3.0)
    assert t[4120].comm == "Python"
    assert len(calls) == 1
    argv, kw = calls[0]
    assert argv == list(PS_ARGV)
    assert argv[0] == "ps" and "-A" in argv and "-ww" in argv
    assert kw["env"]["PATH"] == "/bin:/usr/bin"
    assert kw["timeout"] == 3.0
    assert kw["stdin"] is subprocess.DEVNULL


def test_process_table_accepts_text_output():
    assert 4300 in process_table(_fake_run(LINUX_PS))


@pytest.mark.parametrize(
    "run",
    [
        _fake_run(returncode=1, stdout=MACOS_PS.encode()),
        _fake_run(exc=subprocess.TimeoutExpired(["ps"], 5)),
        _fake_run(exc=FileNotFoundError("ps")),
        _fake_run(stdout=b""),
        _fake_run(stdout=b"PID PPID\n"),
    ],
    ids=["exit1", "timeout", "missing", "empty", "header-only"],
)
def test_process_table_fails_closed(run):
    with pytest.raises(ProcessTableError):
        process_table(run)


# --- ancestry ----------------------------------------------------------------------


def test_ancestry_walks_to_pid_1():
    t = parse_ps(MACOS_PS)
    assert [r.pid for r in ancestry(4120, t)] == [4120, 4101, 4100, 300, 1]
    assert [r.pid for r in ancestry(1, t)] == [1]


def test_ancestry_cycle_missing_parent_and_unknown_pid():
    t = table_of(row(10, 11), row(11, 10), row(20, 999), row(30, 30))
    assert [r.pid for r in ancestry(10, t)] == [10, 11]
    assert [r.pid for r in ancestry(20, t)] == [20]
    assert [r.pid for r in ancestry(30, t)] == [30]
    assert ancestry(12345, t) == []


# --- is_agent_cli ------------------------------------------------------------------


@pytest.mark.parametrize(
    ("comm", "args", "name"),
    [
        ("claude", "claude --output-format stream-json", "claude"),
        ("2.1.336", "/Users/dev/.local/bin/claude", "claude"),
        ("claude", "/Users/dev/Library/Application Support/Claude/claude-code/2.1.336/claude", "claude"),
        ("2.1.336", "/Users/dev/Library/Application Support/x/claude --verbose", "claude"),
        # The desktop app's own copy of the CLI is an .app, but not an installed one.
        (
            "claude",
            "/Users/dev/Library/Application Support/Claude/claude-code/2.1.336/claude.app/Contents/MacOS/"
            "claude",
            "claude",
        ),
        ("claude", "/Applications/Claude.app/Contents/Resources/claude --verbose", "claude"),
        ("Claude", "/Applications/Claude.app/Contents/MacOS/Claude /Users/dev/bin/claude", "claude"),
        (
            "Claude",
            "/Applications/Claude.app/Contents/MacOS/Claude /x/node_modules/@anthropic-ai/claude-code/cli.js",
            "claude",
        ),
        ("Claude", "/Applications/Claude.app/Contents/MacOS/Claude cli.js", "claude"),
        ("2.1.336", "/Applications/Claude.app/Contents/MacOS/Claude", "claude"),  # comm is not the app's
        ("Claude", "/Users/dev/Downloads/Claude.app/Contents/MacOS/Claude", "claude"),  # not installed
        # Installed only under /Applications, /System/Applications or the user's own
        # ~/Applications, spelled without '..' (SP-2).
        ("Claude", "/Applications/../Users/dev/Downloads/Claude.app/Contents/MacOS/Claude", "claude"),
        ("Claude", "/Users/Shared/Applications/Claude.app/Contents/MacOS/Claude", "claude"),
        ("Claude", "/Users/other/Applications/Claude.app/Contents/MacOS/Claude", "claude"),
        ("Claude", "/Applications//Claude.app/Contents/MacOS/Claude", "claude"),
        ("C", "/Applications/Claude.app/Contents/MacOS/Claude", "claude"),  # comm only a prefix
        # Only the host app's main or helper executable is the app (SP-1): a sidecar in
        # Contents/MacOS, a CLI under Contents/Frameworks/<dir>/, another agent-named app.
        ("opencode", "/Applications/OpenCode.app/Contents/MacOS/opencode serve", "opencode"),
        (
            "claude",
            "/Applications/Claude.app/Contents/Frameworks/claude-code/2.1.400/claude"
            " --output-format stream-json",
            "claude",
        ),
        ("claude", "/Applications/Foo.app/Contents/MacOS/claude -p hi", "claude"),
        ("claude", "/Applications/Claude.app/Contents/MacOS/claude -p hi", "claude"),  # not the main exe
        ("OpenCode", "/Applications/OpenCode.app/Contents/MacOS/OpenCode", "opencode"),  # not a host app
        ("Codex", "/Applications/Codex.app/Contents/MacOS/Codex", "codex"),
        ("agy", "agy", "agy"),
        ("agy", "/usr/local/bin/agy -p hi", "agy"),
        ("codex", "codex exec", "codex"),
        ("opencode", "opencode run", "opencode"),
        ("node", "/opt/homebrew/opt/node/bin/node /opt/homebrew/bin/gemini -p hi", "gemini"),
        ("node", "node /usr/lib/node_modules/@openai/codex/bin/codex.js exec", "codex"),
        ("node", "node --no-warnings /Users/dev/Library/Application Support/n/bin/claude", "claude"),
        ("node", "node --require /x/hook.js /opt/bin/claude", "claude"),
        ("node", "node /A B/node_modules/@anthropic-ai/claude-code/cli.js", "@anthropic-ai/claude-code"),
        ("node", "npm exec @anthropic-ai/claude-code", "@anthropic-ai/claude-code"),
        ("bun", "bun run /home/dev/.bun/bin/opencode", "opencode"),
        ("Python", "/opt/x/Python.app/Contents/MacOS/Python /home/dev/bin/claude.py", "claude"),
    ],
)
def test_is_agent_cli_matches(comm, args, name):
    r = row(1000, 1, comm=comm, args=args)
    assert is_agent_cli(r)
    assert agent_cli_name(r) == name
    assert agent_host_app(r) is None


@pytest.mark.parametrize(
    ("comm", "args", "app"),
    [
        # The Claude desktop app: its terminal panel can be typed into by its AI (owner decision 2).
        ("Claude", "/Applications/Claude.app/Contents/MacOS/Claude", "Claude"),
        ("Claude", "/Users/dev/Applications/Claude.app/Contents/MacOS/Claude", "Claude"),
        (
            "Claude Helper (R",
            "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/"
            "Claude Helper (Renderer) --type=renderer"
            " --user-data-dir=/Users/dev/Library/Application Support/Claude",
            "Claude",
        ),
        (
            "Claude Helper (P",
            "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Plugin).app/Contents/MacOS/"
            "Claude Helper (Plugin) --type=utility",
            "Claude",
        ),
    ],
)
def test_agent_host_app_matches(comm, args, app):
    r = row(1000, 1, comm=comm, args=args)
    assert agent_host_app(r) == app
    assert not is_agent_cli(r) and agent_cli_name(r) is None


@pytest.mark.parametrize(
    ("comm", "args"),
    [
        ("Terminal", "/System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal"),
        ("Rex", "/Applications/Rex.app/Contents/MacOS/Rex"),
        ("disclaimer", "/Applications/Claude.app/Contents/Helpers/disclaimer --pgroup -- /x/claude"),
    ],
)
def test_agent_host_app_needs_an_agent_name(comm, args):
    r = row(1000, 1, comm=comm, args=args)
    assert agent_host_app(r) is None and not is_agent_cli(r)


def test_an_agent_named_app_other_than_claude_denies_its_whole_tree():
    """SP-1: OpenCode.app main -> an 'opencode-cli' sidecar (no agent name) -> zsh -> orch.
    Only the Claude desktop app is a host app, so the OpenCode main process is a CLI."""
    t = table_of(
        row(1, 0, uid=0, tty=None, comm="launchd", args="/sbin/launchd"),
        row(5000, 1, tty=None, comm="OpenCode", args="/Applications/OpenCode.app/Contents/MacOS/OpenCode"),
        row(
            5001,
            5000,
            tty=None,
            comm="opencode-cli",
            args="/Applications/OpenCode.app/Contents/MacOS/opencode-cli serve",
        ),
        row(5002, 5001, tty="ttys009", args="/bin/zsh -l", tpgid=5003),
        row(5003, 5002, comm="Python", args="/usr/bin/python3 /Users/dev/.local/bin/orch", tpgid=5003),
    )
    v = human(5003, t)
    assert v.level is PeerLevel.DENY
    assert "agent_cli_ancestor:pid=5000,name=opencode" in v.reasons and v.agent == "opencode"
    assert agent_cli_above(5003, t) == "opencode"


def test_own_applications_follows_the_user_database(monkeypatch):
    r = row(1000, 1, comm="Claude", args="/Users/dev/Applications/Claude.app/Contents/MacOS/Claude")
    assert agent_host_app(r) == "Claude"
    monkeypatch.setattr(peercheck, "_own_home", lambda: "/Users/someone")
    assert agent_host_app(r) is None and agent_cli_name(r) == "claude"
    monkeypatch.setattr(peercheck, "_own_home", lambda: None)
    assert agent_host_app(r) is None
    assert agent_host_app(row(1000, 1, comm="Claude", args="/Applications/Claude.app/Contents/MacOS/Claude"))


def test_agent_cli_above_walks_the_chain():
    mac = parse_ps(MACOS_PS)
    assert agent_cli_above(5031, mac) == "claude"  # under the desktop app's claude
    assert agent_cli_above(6020, mac) == "claude"
    assert agent_cli_above(4120, mac) is None  # a plain terminal
    assert agent_cli_above(5010, mac) is None  # the desktop app's helper is no CLI
    assert agent_cli_above(4999, mac) is None  # not in the table


def test_desktop_app_capture_splits_app_and_cli():
    mac = parse_ps(MACOS_PS)
    assert agent_host_app(mac[5000]) == "Claude"  # main app
    assert agent_host_app(mac[5010]) == "Claude"  # renderer helper
    assert agent_host_app(mac[5021]) is None and agent_cli_name(mac[5021]) == "claude"  # its CLI
    assert agent_host_app(mac[5020]) is None and not is_agent_cli(mac[5020])  # disclaimer


@pytest.mark.parametrize(
    ("comm", "args"),
    [
        ("zsh", "-zsh"),
        ("vim", "vim /tmp/claude"),
        ("grep", "grep -r claude ."),
        ("tmux", "tmux new -s claude"),
        ("node", "node /srv/app/server.js --name claude"),
        ("node", "node -e require('claude')"),
        ("Python", "/usr/bin/python3 /Users/dev/.local/bin/orch"),
        ("claudette", "claudette"),
        ("runner", "/opt/claude-tools/bin/runner"),
        ("2.1.336", "/Users/dev/.local/bin/notclaude"),
    ],
)
def test_is_agent_cli_rejects(comm, args):
    assert not is_agent_cli(row(1000, 1, comm=comm, args=args))


# --- check_human_peer ----------------------------------------------------------------


def test_human_operate_from_foreground_terminal():
    v = human(4120, human_base())
    assert v == PeerVerdict(PeerLevel.OPERATE)
    assert v.can_operate and v.level == "operate"


def test_human_deny_agent_ancestor():
    t = human_base() | table_of(
        row(6000, 4101, comm="2.1.336", args="/Users/dev/.local/bin/claude", tpgid=6000),
        row(6020, 6000, args="/bin/zsh -c orch approve A221", tpgid=6000, pgid=6000),
    )
    v = human(6020, t)
    assert v.level is PeerLevel.DENY
    assert "agent_cli_ancestor:pid=6000,name=claude" in v.reasons


def test_human_deny_peer_itself_agent_cli():
    t = human_base() | table_of(row(4200, 4101, comm="agy", args="agy", tpgid=4200))
    assert human(4200, t).level is PeerLevel.DENY


def test_human_readonly_without_tty():
    t = human_base() | table_of(row(4140, 300, tty=None, args="/usr/bin/python3 orch status"))
    v = human(4140, t)
    assert v.level is PeerLevel.READONLY
    assert v.reasons == ("no_controlling_tty",)


def test_human_readonly_when_not_terminal_foreground():
    t = human_base() | table_of(row(4130, 4101, args="python3 orch", tpgid=4120))
    v = human(4130, t)
    assert v.level is PeerLevel.READONLY
    assert v.reasons == ("not_terminal_foreground:pgid=4130,tpgid=4120",)
    assert human(4130, t, require_foreground=False).level is PeerLevel.OPERATE


def test_human_deny_manager_spawned_pgid():
    t = human_base() | table_of(
        row(7000, 1, pgid=7000, tty=None, comm="worker"),
        row(7001, 7000, pgid=7001, args="setsid escapee", tpgid=7001),
    )
    v = human(7001, t, manager_spawned_pgids=frozenset({7000}))
    assert v.level is PeerLevel.DENY
    assert v.reasons == ("manager_spawned_pgid:pid=7000,pgid=7000",)


def test_human_deny_other_uid():
    v = human(4120, human_base(), peer_uid=502)
    assert v.level is PeerLevel.DENY
    assert "uid_mismatch:peer=502,manager=501" in v.reasons


def test_human_deny_when_pid_now_belongs_to_other_uid():
    t = human_base() | table_of(row(4150, 4101, uid=502, tpgid=4150))
    v = human(4150, t)
    assert v.level is PeerLevel.DENY
    assert v.reasons[0].startswith("uid_changed:")


def test_human_deny_manager_descendant_explicit_and_default():
    t = human_base() | table_of(row(MANAGER_PID, 1, tty=None, comm="Python"), row(910, MANAGER_PID))
    assert human(910, t).reasons == (f"manager_descendant:pid={MANAGER_PID}",)
    me = os.getpid()
    t2 = table_of(row(1, 0, uid=0, tty=None), row(me, 1, tty=None, comm="Python"), row(me + 1, me))
    v = check_human_peer(PeerIdentity(pid=me + 1, uid=UID), table=t2, my_uid=UID)
    assert v.reasons == (f"manager_descendant:pid={me}",)


def test_human_deny_peer_missing_from_table():
    v = human(4999, human_base())
    assert v == PeerVerdict(PeerLevel.DENY, ("peer_not_in_table:pid=4999",))


def test_human_readonly_on_cycle_or_missing_parent():
    cyc = table_of(row(10, 11, tpgid=10), row(11, 10, tpgid=10))
    v = human(10, cyc)
    assert v.level is PeerLevel.READONLY
    assert v.reasons[0].startswith("ancestry_incomplete:")
    cut = table_of(row(20, 999, tpgid=20))
    assert human(20, cut).reasons == ("ancestry_incomplete:stopped_at=20,ppid=999",)


def test_human_collects_every_deny_reason():
    t = human_base() | table_of(
        row(7000, 1, pgid=7000, tty=None, comm="claude"),
        row(7001, 7000, pgid=7000, tpgid=7000),
    )
    v = human(7001, t, peer_uid=502, manager_spawned_pgids=frozenset({7000}))
    kinds = {r.split(":", 1)[0] for r in v.reasons}
    assert kinds == {"uid_mismatch", "uid_changed", "agent_cli_ancestor", "manager_spawned_pgid"}


def test_human_on_parsed_captures():
    mac = parse_ps(MACOS_PS)
    assert human(4120, mac).level is PeerLevel.OPERATE
    assert human(4130, mac).level is PeerLevel.READONLY
    v = human(5031, mac)
    assert v.level is PeerLevel.DENY  # under the desktop app's claude
    assert "agent_cli_ancestor:pid=5021,name=claude" in v.reasons and v.agent == "claude"
    assert "agent_host_app:pid=5000,name=Claude" not in v.reasons  # deny keeps only deny reasons
    assert human(6020, mac).level is PeerLevel.DENY  # `!` shell under a claude TUI
    assert human(6010, mac).level is PeerLevel.DENY  # MCP server in claude's foreground group
    lin = parse_ps(LINUX_PS)
    assert human(4300, lin, my_uid=1000, peer_uid=1000).level is PeerLevel.OPERATE
    v = human(5001, lin, my_uid=1000, peer_uid=1000)
    assert v.level is PeerLevel.DENY and "agent_cli_ancestor:pid=5000,name=gemini" in v.reasons


def test_more_restrictive_order():
    deny, ro, stop, op = PeerLevel.DENY, PeerLevel.READONLY, PeerLevel.STOP_ONLY, PeerLevel.OPERATE
    assert more_restrictive(op, stop) is stop and more_restrictive(stop, ro) is ro
    assert more_restrictive(ro, deny) is deny and more_restrictive(deny, op) is deny
    assert more_restrictive(op) is op and more_restrictive() is deny


def test_human_unreadable_socket_denies():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        v = check_human_peer(s, table=human_base(), my_uid=UID)
    assert v.level is PeerLevel.DENY and v.reasons[0].startswith("peer_identity_unavailable:")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:  # never connected
        v = check_human_peer(s, table=human_base(), my_uid=UID)
    assert v.level is PeerLevel.DENY


# --- check_commander_peer ---------------------------------------------------------------


def commander_table():
    """Manager 900 spawned the commander CLI 5021 (pgid 5021); 5040 is the orch MCP server."""
    return table_of(
        row(1, 0, uid=0, tty=None, comm="launchd"),
        row(MANAGER_PID, 1, tty=None, comm="Python", args="python3 -m orch.manager"),
        row(5021, MANAGER_PID, tty=None, comm="claude", args="claude -p --input-format stream-json"),
        row(5040, 5021, pgid=5021, tty=None, comm="Python", args="python3 -m orch.mcp"),
        row(5050, MANAGER_PID, tty=None, comm="claude", args="claude -p"),
        row(4120, 1, comm="Python", args="python3 orch", tpgid=4120),
    )


def commander(pid, table=None, *, lease_pgid=5021, uid=UID, my_uid=UID):
    t = commander_table() if table is None else table
    return check_commander_peer(PeerIdentity(pid=pid, uid=uid), table=t, lease_pgid=lease_pgid, my_uid=my_uid)


def test_commander_operate_inside_lease_group():
    assert commander(5040) == PeerVerdict(PeerLevel.OPERATE)
    assert commander(5021).level is PeerLevel.OPERATE


def test_commander_deny_outside_lease_group():
    v = commander(5050)
    assert v.level is PeerLevel.DENY and v.reasons == ("not_in_lease_pgid:pgid=5050,lease=5021",)
    assert commander(4120).level is PeerLevel.DENY  # the human's terminal
    assert commander(5040, lease_pgid=5050).level is PeerLevel.DENY  # an old generation


def test_commander_deny_without_lease_or_with_other_uid():
    assert commander(5040, lease_pgid=None).reasons == ("no_active_lease",)
    v = commander(5040, uid=502)
    assert v.level is PeerLevel.DENY and v.reasons[0] == "uid_mismatch:peer=502,manager=501"


def test_commander_deny_when_leader_gone_or_peer_missing():
    t = commander_table()
    del t[5021]
    assert commander(5040, t).reasons == ("lease_leader_missing:pgid=5021",)
    assert commander(4999).reasons == ("peer_not_in_table:pid=4999",)


# --- peer identity with a fake socket -------------------------------------------------------


class FakeSock:
    """Stands in for an accepted AF_UNIX socket; ``opts`` maps (level, option) to the reply."""

    family = socket.AF_UNIX

    def __init__(self, opts):
        self.opts = opts

    def getsockopt(self, level, option, buflen=None):
        return self.opts[(level, option)]


def _mac_opts(token_pid=4120, peerpid=4120, cred_uid=501, cred_version=0):
    token = struct.pack("=8I", 4294967295, 501, 20, 501, 20, token_pid, 100, 77)
    xucred = struct.pack("=IIh", cred_version, cred_uid, 1) + bytes(66)
    return {(0, 0x006): token, (0, 0x002): peerpid, (0, 0x001): xucred}


@pytest.mark.macos
def test_macos_identity_from_token():
    assert peer_identity(FakeSock(_mac_opts())) == PeerIdentity(pid=4120, uid=501, pidversion=77)


@pytest.mark.macos
@pytest.mark.parametrize(
    "opts",
    [
        _mac_opts(peerpid=4121),
        _mac_opts(cred_uid=0),
        _mac_opts(cred_version=1),
        _mac_opts(token_pid=0, peerpid=0),
        {**_mac_opts(), (0, 0x006): b"\0" * 16},
    ],
    ids=["pid-disagrees", "uid-disagrees", "xucred-version", "pid-zero", "short-token"],
)
def test_macos_identity_inconsistent_fails_closed(opts):
    with pytest.raises(PeerCheckError):
        peer_identity(FakeSock(opts))
    v = check_human_peer(FakeSock(opts), table=human_base(), my_uid=UID, manager_pid=MANAGER_PID)
    assert v.level is PeerLevel.DENY and v.reasons[0].startswith("peer_identity_unavailable:")


@pytest.mark.linux
def test_linux_identity_from_peercred():
    good = FakeSock({(socket.SOL_SOCKET, socket.SO_PEERCRED): struct.pack("=iII", 4300, 1000, 1000)})
    assert peer_identity(good) == PeerIdentity(pid=4300, uid=1000, pidversion=None)
    # An unconnected socket reports pid 0 and uid/gid -1.
    bad = FakeSock({(socket.SOL_SOCKET, socket.SO_PEERCRED): struct.pack("=iII", 0, 2**32 - 1, 2**32 - 1)})
    with pytest.raises(PeerCheckError):
        peer_identity(bad)


# --- same_process --------------------------------------------------------------------------


def _tok(pid=4120, pidversion=77):
    ids = dict(auid=501, euid=501, egid=20, ruid=501, rgid=20, asid=100)
    return AuditToken(pid=pid, pidversion=pidversion, **ids)


def test_same_process():
    assert same_process(_tok(), _tok())
    assert not same_process(_tok(), _tok(pidversion=78))  # pid reused
    assert not same_process(_tok(), _tok(pid=4121))
    assert same_process(_tok(), PeerIdentity(pid=4120, uid=501, pidversion=77))
    assert same_process(PeerIdentity(pid=5, uid=1), PeerIdentity(pid=5, uid=1))  # Linux: pid only
    assert not same_process(PeerIdentity(pid=5, uid=1), PeerIdentity(pid=5, uid=1, pidversion=3))


# --- live sockets -----------------------------------------------------------------------------

_CLIENT = r"""
import os, socket, sys
path, n = sys.argv[1], int(sys.argv[2])
conns = []
for _ in range(n):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(path)
    s.sendall(b"%d\n" % os.getpid())
    conns.append(s)
conns[0].settimeout(20)
conns[0].recv(1)
"""


def _readline(conn: socket.socket) -> bytes:
    buf = b""
    while not buf.endswith(b"\n"):
        chunk = conn.recv(64)
        if not chunk:
            break
        buf += chunk
    return buf


@contextlib.contextmanager
def connected_client(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, n: int = 1):
    """A real AF_UNIX listener and a python client that opens ``n`` connections.

    Binds a relative path from inside tmp_path: macOS caps sun_path at 104 bytes.
    Yields (client Popen, accepted sockets, pids the client reported).
    """
    monkeypatch.chdir(tmp_path)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind("p.sock")
    srv.listen(n)
    srv.settimeout(10)
    proc = subprocess.Popen(
        [sys.executable, "-I", "-c", _CLIENT, "p.sock", str(n)], cwd=tmp_path, stdin=subprocess.DEVNULL
    )
    conns: list[socket.socket] = []
    try:
        for _ in range(n):
            c, _addr = srv.accept()
            c.settimeout(10)
            conns.append(c)
        pids = [int(_readline(c)) for c in conns]
        yield proc, conns, pids
    finally:
        for c in conns:
            with contextlib.suppress(OSError):
                c.sendall(b"x")
            c.close()
        srv.close()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def test_live_peer_identity_is_the_client(tmp_path, monkeypatch):
    with connected_client(tmp_path, monkeypatch) as (proc, conns, pids):
        ident = peer_identity(conns[0])
        assert ident.pid == pids[0] == proc.pid
        assert ident.uid == os.geteuid()
        assert peer_pid(conns[0]) == pids[0]
        if sys.platform == "darwin":
            assert isinstance(ident.pidversion, int)
        else:
            assert ident.pidversion is None


@pytest.mark.macos
def test_live_macos_audit_token_layout(tmp_path, monkeypatch):
    with connected_client(tmp_path, monkeypatch) as (_proc, conns, pids):
        tok = peer_audit_token(conns[0])
        assert tok.pid == pids[0]  # val[5]
        assert tok.euid == tok.ruid == os.getuid()  # val[1], val[3]
        assert tok.egid == os.getegid() and tok.rgid == os.getgid()  # val[2], val[4]
        assert tok.pidversion > 0  # val[7]
        assert peer_uid(conns[0]) == os.geteuid()
        with pytest.raises(PeerCheckError):
            peer_cred_linux(conns[0])


@pytest.mark.linux
def test_live_linux_peercred(tmp_path, monkeypatch):
    with connected_client(tmp_path, monkeypatch) as (_proc, conns, pids):
        assert peer_cred_linux(conns[0]) == (pids[0], os.geteuid(), os.getegid())
        with pytest.raises(PeerCheckError):
            peer_audit_token(conns[0])


def test_live_same_process_across_connections_and_clients(tmp_path, monkeypatch):
    with connected_client(tmp_path, monkeypatch, n=2) as (_proc, conns, _pids):
        a, b = peer_identity(conns[0]), peer_identity(conns[1])
        assert same_process(a, b)
    (tmp_path / "p.sock").unlink()
    with connected_client(tmp_path, monkeypatch) as (_proc, conns, _pids):
        c = peer_identity(conns[0])
    assert not same_process(a, c)


def test_live_process_table_and_human_check(tmp_path, monkeypatch):
    with connected_client(tmp_path, monkeypatch) as (_proc, conns, pids):
        table = process_table()
        me = table[os.getpid()]
        assert me.ppid == os.getppid() and me.uid == os.geteuid()
        chain = [r.pid for r in ancestry(pids[0], table)]
        assert chain[:2] == [pids[0], os.getpid()]
        # The client is our child, and we stand in for the manager here.
        v = check_human_peer(conns[0], table=table, my_uid=os.geteuid())
        assert v.level is PeerLevel.DENY
        assert f"manager_descendant:pid={os.getpid()}" in v.reasons
