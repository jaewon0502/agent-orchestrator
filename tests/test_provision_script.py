"""scripts/provision-remote-vm.sh, the P0 remote VM preparation (DESIGN §19.4 item 3, §17.1, §17.2).

Only what is safe on any host runs here: syntax and lint, ``--probe`` (read-only),
``--dry-run --root <tmp>`` (renders the unit and code copy into a temp dir) and
``--check --root <tmp>``. Apply itself needs the Linux VM and root; off Linux it must
refuse. No real claude, agy or docker is ever run: PATH leaves them out and the CLI
test uses fake executables.
"""

from __future__ import annotations

import hashlib
import os
import pwd
import re
import shutil
import signal
import stat
import subprocess
import sys
import time
from pathlib import Path

import pytest

from orch.peercheck import PS_ARGV

REPO = Path(__file__).resolve().parents[1]
SCRIPT = REPO / "scripts" / "provision-remote-vm.sh"
README = REPO / "scripts" / "README.md"
SRC = REPO / "src"
UNIT = Path("etc/systemd/system/orch-metrics-record.service")
CODE = Path("opt/agent-orchestrator/src")
MANIFEST = Path("opt/agent-orchestrator/MANIFEST.sha256")
STATE = Path("var/lib/orch-metrics")
SAFE_PATH = "/usr/bin:/bin:/usr/sbin:/sbin"
KEY_RE = re.compile(r"^[a-z0-9_.-]+=")
ON_LINUX = sys.platform.startswith("linux")
EXEC_PATH_RE = re.compile(r"/[A-Za-z0-9._/+@-]+")


def root_only(path: str, kind: str = "x") -> str | None:
    """Python twin of the script's ``root_chain``: the path ``path`` resolves to when root
    alone can change it (every directory passed and symlink followed from / root-owned, no
    directory and not the end group/other-writable, the end of ``kind``), else None."""

    def ok(node: str, link: bool = False) -> bool:
        st = os.lstat(node)
        return st.st_uid == 0 and (link or not st.st_mode & 0o022)

    if not path.startswith("/"):
        return None
    try:
        if not ok("/"):
            return None
        todo = [n for n in reversed(path.split("/")) if n]
        cur, hops = "", 0
        while todo:
            name = todo.pop()
            if name == ".":
                continue
            if name == "..":
                cur = cur.rsplit("/", 1)[0]
                continue
            node = f"{cur}/{name}"
            if os.path.islink(node):
                hops += 1
                if not ok(node, link=True) or hops > 40:
                    return None
                target = os.readlink(node)
                if target.startswith("/"):
                    cur = ""
                todo += [n for n in reversed(target.split("/")) if n]
                continue
            if not ok(node) or (todo and not os.path.isdir(node)):
                return None
            cur = node
    except OSError:
        return None
    real = cur or "/"
    if kind == "d":
        good = os.path.isdir(real)
    else:
        good = os.path.isfile(real) and (kind == "f" or os.access(real, os.X_OK))
    return real if good else None


def unit_python(given: str) -> str:
    """What ExecStart holds for ``--python given``: the resolved file once root alone can
    change it (owner decision: pin the real interpreter), else the given path."""
    real = root_only(given)
    return real if real and EXEC_PATH_RE.fullmatch(real) else given


DEFAULT_EXEC = (
    f"{unit_python('/usr/bin/python3')} -s -P -m orch.measure.record linux --interval 5 --hours 24 "
    "--out /var/lib/orch-metrics/p0-linux.jsonl"
)

# --------------------------------------------------------------------- helpers


def _bash_version(path: str) -> tuple[int, int] | None:
    try:
        out = subprocess.run(
            [path, "-c", 'echo "${BASH_VERSINFO[0]} ${BASH_VERSINFO[1]}"'],
            capture_output=True,
            text=True,
            timeout=10,
        )
    except OSError:
        return None
    parts = out.stdout.split()
    return (int(parts[0]), int(parts[1])) if out.returncode == 0 and len(parts) == 2 else None


@pytest.fixture(scope="module")
def bash() -> str:
    fixed = ("/opt/homebrew/bin/bash", "/usr/local/bin/bash", "/usr/bin/bash", "/bin/bash")
    for cand in (shutil.which("bash"), *fixed):
        if cand and os.access(cand, os.X_OK) and (_bash_version(cand) or (0, 0)) >= (4, 4):
            return cand
    pytest.skip("no bash >= 4.4 here (the VM has bash 5)")


def _env(home: Path, path: str = SAFE_PATH, **extra: str) -> dict[str, str]:
    env = {"PATH": path, "HOME": str(home), "LC_ALL": "C"}
    if "TMPDIR" in os.environ:
        env["TMPDIR"] = os.environ["TMPDIR"]
    env.update(extra)
    return env


def run(bash: str, tmp: Path, *args: str, path: str = SAFE_PATH, **extra: str) -> subprocess.CompletedProcess:
    home = tmp / "home"
    home.mkdir(exist_ok=True)
    return subprocess.run(
        [bash, str(SCRIPT), *args],
        cwd=tmp,
        env=_env(home, path, **extra),
        capture_output=True,
        text=True,
        timeout=120,
    )


def script_with(
    bash: str, tmp: Path, code: str, *args: str, path: str = SAFE_PATH, **extra: str
) -> subprocess.CompletedProcess:
    """Run the script's own text up to its final ``main "$@"``, then ``code``: shell
    functions defined there replace the script's (``FAKE_ROOT``, ``FAKE_LINUX``), and
    ``code`` calls ``main "$@"`` or single functions."""
    head, sep, tail = SCRIPT.read_text().rpartition('\nmain "$@"\n')
    assert sep and not tail.strip()
    patched = tmp / "provision-patched.sh"
    patched.write_text(f"{head}\n{code}\n")
    home = tmp / "home"
    home.mkdir(exist_ok=True)
    return subprocess.run(
        [bash, str(patched), *args],
        cwd=tmp,
        env=_env(home, path, **extra),
        capture_output=True,
        text=True,
        timeout=120,
    )


# Every path counts as root-owned, mode 755, but the "path=uid mode" lines in $FAKE_META.
FAKE_ROOT = r"""
node_meta() {
  local line
  while IFS= read -r line; do
    if [ "${line%%=*}" = "$1" ]; then printf '%s' "${line#*=}"; return 0; fi
  done <<<"${FAKE_META:-}"
  [ -e "$1" ] || [ -L "$1" ] || return 1
  printf '0 755'
}
"""
# apply and --check check and run the interpreter only on Linux.
FAKE_LINUX = r"""
uname() { if [ "$*" = -s ]; then echo Linux; else command uname "$@"; fi; }
"""


def render(bash: str, tmp: Path, *extra: str) -> tuple[Path, subprocess.CompletedProcess]:
    root = tmp / "root"
    root.mkdir(exist_ok=True)
    res = run(bash, tmp, "--dry-run", "--force-distro", "--root", str(root), "--src", str(SRC), *extra)
    return root, res


def parse_unit(text: str) -> dict[str, dict[str, list[str]]]:
    sections: dict[str, dict[str, list[str]]] = {}
    cur: dict[str, list[str]] | None = None
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith(("#", ";")):
            continue
        if line.startswith("[") and line.endswith("]"):
            cur = sections.setdefault(line[1:-1], {})
            continue
        assert cur is not None, f"key outside a section: {line}"
        key, sep, value = line.partition("=")
        assert sep, f"not key=value: {line}"
        cur.setdefault(key, []).append(value)
    return sections


def code_lines() -> list[str]:
    """Script lines that are not comments (heredoc comment lines are skipped too)."""
    return [ln for ln in SCRIPT.read_text().splitlines() if ln.strip() and not ln.strip().startswith("#")]


def tree_digest(root: Path) -> dict[str, tuple[int, str]]:
    out = {}
    for p in sorted(root.rglob("*")):
        mode = stat.S_IMODE(p.lstat().st_mode)
        digest = hashlib.sha256(p.read_bytes()).hexdigest() if p.is_file() else ""
        out[str(p.relative_to(root))] = (mode, digest)
    return out


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def expected_code_files() -> list[str]:
    measure = sorted(f"orch/measure/{p.name}" for p in (SRC / "orch" / "measure").glob("*.py"))
    return ["orch/__init__.py", *measure]


def copy_src(dst: Path) -> Path:
    for rel in expected_code_files():
        (dst / rel).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(SRC / rel, dst / rel)
    return dst


def probe_report(stdout: str) -> dict[str, str]:
    report = {}
    for line in stdout.splitlines():
        assert KEY_RE.match(line), f"not key=value: {line!r}"
        key, _, value = line.partition("=")
        assert key not in report, f"duplicate key {key}"
        report[key] = value
    return report


# ------------------------------------------------------------ static checks


def test_bash_syntax(bash):
    res = subprocess.run([bash, "-n", str(SCRIPT)], capture_output=True, text=True, timeout=30)
    assert res.returncode == 0, res.stderr


def test_shellcheck_clean():
    sc = shutil.which("shellcheck")
    if sc is None:
        pytest.skip("shellcheck not installed")
    res = subprocess.run([sc, "-x", str(SCRIPT)], capture_output=True, text=True, timeout=60)
    assert res.returncode == 0, res.stdout + res.stderr


def test_script_is_executable_and_strict():
    assert os.access(SCRIPT, os.X_OK)
    assert SCRIPT.read_text().splitlines()[0] == "#!/usr/bin/env bash"
    assert "set -euo pipefail" in code_lines()


def test_header_lists_p1c_extensions():
    header = []
    for line in SCRIPT.read_text().splitlines()[1:]:
        if not line.startswith("#"):
            break
        header.append(line)
    text = "\n".join(header)
    for item in (
        "P1c",
        "orch-w1..N",
        "agy-w1..K",
        "AuthorizedKeysFile",
        "orch-mgr",
        "orch-agent-ctl",
        "sudoers",
        "rootless docker",
        "AppArmor",
        "IPAddressDeny",
        "§19.4",
        "§17.1",
        "optional",
        "§14 P1c",
        "P1c entry checks",
        "manual-linux-agy-token-location",
        "manual-linux-r2-token-mount",
        "manual-linux-24h-record",
    ):
        assert item in text, item
    # Remote hosts became optional and the P1c move is the design now (owner decision
    # 2026-12-06), so the header no longer calls it a deviation from DESIGN.
    assert "declared deviation" not in text
    assert "P0 1대" not in text


def test_help_says_remote_host_is_optional_and_cgroups_are_p1c(bash, tmp_path):
    out = run(bash, tmp_path, "--help").stdout
    assert "optional remote Linux host" in out
    assert "MemAvailable/PSI" in out
    assert "P1c entry check" in out


@pytest.mark.parametrize(
    "pattern",
    [
        r"\b(curl|wget)\b",  # no downloads at all, so no curl | sh
        r"\b0?777\b",
        r"sudoers|visudo",
        r"sshd|ssh_config|/etc/ssh",
        r"\b(iptables|ip6tables|nft|ufw|firewall-cmd)\b",
        r"\b(usermod|userdel|groupmod|groupdel|gpasswd|chpasswd|chsh)\b",
        r"\bpasswd\s+-[^S]",  # only `passwd -S` (status) is allowed
        r"docker",
        r"loginctl",
        r"systemctl\s+enable",
        r"\b(apt|apt-get|dpkg|snap|pip3?|npm)\b",
        r"\beval\b",
        r"^\s*(source|\.)\s",  # os-release is parsed, never sourced
        r"\b(claude|agy)\s+(-p|--print|login|logout|usage|models|auth)\b",
    ],
)
def test_no_forbidden_operation(pattern):
    hits = [ln for ln in code_lines() if re.search(pattern, ln)]
    assert not hits, hits


def test_whole_file_has_no_pipe_to_shell_or_world_writable():
    text = SCRIPT.read_text()
    assert not re.search(r"(curl|wget)[^\n]*\|\s*(ba|z|da)?sh\b", text)
    assert not re.search(r"chmod\s+(-R\s+)?(0?777|a\+w|o\+w)", text)


def test_rm_rf_only_on_own_temp_dir():
    hits = [ln.strip() for ln in code_lines() if "rm -rf" in ln]
    assert hits == ['if [ -n "$OWN_TMP" ]; then rm -rf -- "${OWN_TMP:?}"; fi']
    assignments = {ln.strip() for ln in code_lines() if re.match(r"\s*OWN_TMP=", ln)}
    assert assignments == {
        'OWN_TMP=""',
        'OWN_TMP=$(mktemp "$(dirname "$path")/.orch-provision.XXXXXX")',
        "OWN_TMP=$(mktemp -d)",
    }
    # One trap removes it on every exit, an interrupt included.
    for line in ("trap drop_tmp EXIT", "trap 'exit 129' HUP", "trap 'exit 130' INT", "trap 'exit 143' TERM"):
        assert line in code_lines(), line


def test_cli_is_only_asked_for_its_version():
    runs = [ln for ln in code_lines() if '"$path"' in ln and "timeout" in ln]
    assert len(runs) == 1 and runs[0].rstrip().endswith('"$path" --version 2>&1 </dev/null); then')


def test_ps_argv_is_peercheck_argv():
    argv = " ".join(PS_ARGV)
    assert sum(argv in ln for ln in code_lines()) == 2  # reported and run, never rebuilt


# ----------------------------------------------------------------- arguments


def test_help(bash, tmp_path):
    res = run(bash, tmp_path, "--help")
    assert res.returncode == 0
    for word in ("--probe", "--check", "--dry-run", "--start", "--stop", "--root", "--force-distro"):
        assert word in res.stdout


@pytest.mark.parametrize(
    "args",
    [
        ["--bogus"],
        ["--probe", "--check"],
        ["--start", "--probe"],
        ["--start", "--stop"],
        ["--dry-run", "--probe"],
        ["--dry-run", "--check"],
        ["--root", "/tmp"],
        ["--dry-run", "--root", "/"],
        ["--dry-run", "--root", "/nonexistent-orch-test-dir"],
        ["--probe-user", "root"],
        ["--probe", "--probe-user", "Bad Name"],
        ["--no-cli"],
        ["--src"],
        ["--dry-run", "--python", "python3"],
        ["--dry-run", "--python", "/usr/bin/python3 -I"],
        ["--dry-run", "--record-name", "a b"],
        ["--dry-run", "--record-name", "../x"],
        ["--dry-run", "--hours", "0"],
        ["--dry-run", "--hours", "200"],
        ["--dry-run", "--interval", "0.5"],
        ["--dry-run", "--interval", "x"],
        ["--dry-run", "--cgroup", "../x"],
        ["--dry-run", "--cgroup", "a%b"],
        ["--dry-run", "--cgroup", "a b"],
        # The recorder's argparse would take these for options and stop at start (P3-D5).
        ["--dry-run", "--cgroup=--hours"],
        ["--dry-run", "--cgroup", "-x"],
    ],
)
def test_usage_errors(bash, tmp_path, args):
    res = run(bash, tmp_path, *args)
    assert res.returncode == 2, (res.stdout, res.stderr)
    assert "ERROR" in res.stderr


def test_old_bash_is_refused(tmp_path):
    old = "/bin/bash"
    version = _bash_version(old) if os.access(old, os.X_OK) else None
    if version is None or version >= (4, 4):
        pytest.skip("no bash older than 4.4 here")
    res = run(old, tmp_path, "--probe")
    assert res.returncode == 2 and "bash >= 4.4" in res.stderr


@pytest.mark.skipif(ON_LINUX, reason="checks the refusal on a host that is not Linux")
@pytest.mark.parametrize(
    "args",
    [
        ["--src", str(SRC)],
        ["--src", str(SRC), "--force-distro"],
        ["--start", "--src", str(SRC), "--force-distro"],
        ["--check", "--force-distro"],
        ["--stop", "--force-distro"],
    ],
)
def test_refused_off_linux(bash, tmp_path, args):
    res = run(bash, tmp_path, *args)
    assert res.returncode == 3, (res.stdout, res.stderr)
    assert "Linux" in res.stderr
    assert "+ " not in res.stdout  # no command was run


def test_distro_gate(bash, tmp_path):
    fedora = tmp_path / "os-release-fedora"
    fedora.write_text('NAME="Fedora Linux"\nID=fedora\nVERSION_ID=41\n')
    ubuntu = tmp_path / "os-release-ubuntu"
    ubuntu.write_text('PRETTY_NAME="Ubuntu 24.04.1 LTS"\nNAME="Ubuntu"\nID=ubuntu\nID_LIKE=debian\n')
    root = tmp_path / "root"
    root.mkdir()
    base = ["--dry-run", "--root", str(root), "--src", str(SRC)]
    res = run(bash, tmp_path, *base, ORCH_OS_RELEASE=str(fedora))
    assert res.returncode == 4 and "fedora" in res.stderr and "--force-distro" in res.stderr
    assert not any(root.iterdir())
    res = run(bash, tmp_path, *base, "--force-distro", ORCH_OS_RELEASE=str(fedora))
    assert res.returncode == 0, res.stderr
    res = run(bash, tmp_path, *base, ORCH_OS_RELEASE=str(ubuntu))
    assert res.returncode == 0, res.stderr


# ------------------------------------------------------------ dry run render


@pytest.fixture(scope="module")
def rendered(bash, tmp_path_factory):
    tmp = tmp_path_factory.mktemp("render")
    root, res = render(bash, tmp)
    assert res.returncode == 0, res.stdout + res.stderr
    return root, res


def test_unit_has_hardening_keys(rendered):
    root, _ = rendered
    unit = parse_unit((root / UNIT).read_text())
    svc = unit["Service"]
    want = {
        "User": "orch-metrics",
        "Group": "orch-metrics",
        "NoNewPrivileges": "yes",
        "ProtectSystem": "strict",
        "ProtectHome": "yes",
        "PrivateTmp": "yes",
        "PrivateDevices": "yes",
        "PrivateNetwork": "yes",
        "ReadWritePaths": "/var/lib/orch-metrics",
        "RestrictAddressFamilies": "AF_UNIX",
        "IPAddressDeny": "any",
        "CapabilityBoundingSet": "",
        "AmbientCapabilities": "",
        "UMask": "0077",
    }
    for key, value in want.items():
        assert svc.get(key) == [value], key
    max_mem = svc["MemoryMax"][0]
    m = re.fullmatch(r"(\d+)M", max_mem)
    assert m and int(m.group(1)) <= 512, max_mem
    assert svc["Restart"] == ["no"]  # one supervised run; a restart would append a second one
    # §17.1: ProtectProc=invisible is for workers; ProcSubset=pid would hide /proc/meminfo.
    assert "ProtectProc" not in svc and "ProcSubset" not in svc
    text = (root / UNIT).read_text()
    assert "ProtectProc= is left at its default on purpose" in text
    # Not enabled at boot: --start is a separate, explicit step.
    assert "Install" not in unit


def test_unit_execstart(rendered):
    root, _ = rendered
    svc = parse_unit((root / UNIT).read_text())["Service"]
    assert svc["ExecStart"] == [DEFAULT_EXEC]
    assert svc["Environment"] == [
        "PYTHONPATH=/opt/agent-orchestrator/src",
        "PYTHONDONTWRITEBYTECODE=1",
        "PYTHONUTF8=1",
    ]
    assert "%" not in svc["ExecStart"][0]  # no systemd specifiers by accident


def test_record_cli_takes_the_unit_flags(capsys):
    """The unit runs `python -m orch.measure.record linux --interval --hours --out [--cgroup]`
    (§17.2 remote, 5 s); every flag the script can render must be in that CLI."""
    from orch.measure import record

    with pytest.raises(SystemExit) as exc:
        record.main(["linux", "--help"])
    if exc.value.code != 0:
        pytest.xfail("orch.measure.record has no 'linux' subcommand yet (record.py is owned elsewhere)")
    help_text = capsys.readouterr().out
    for flag in ("--interval", "--hours", "--out", "--cgroup"):
        assert flag in help_text, flag


def test_code_copy_and_modes(rendered):
    root, _ = rendered
    code = root / CODE
    files = sorted(str(p.relative_to(code)) for p in code.rglob("*") if p.is_file())
    assert files == sorted(expected_code_files())
    for rel in files:
        assert stat.S_IMODE((code / rel).stat().st_mode) == 0o644, rel
        assert sha256(code / rel) == sha256(SRC / rel)
    for d in (root / "opt/agent-orchestrator", code, code / "orch", code / "orch/measure"):
        assert stat.S_IMODE(d.stat().st_mode) == 0o755, d
    assert stat.S_IMODE((root / STATE).stat().st_mode) == 0o700
    assert stat.S_IMODE((root / UNIT).stat().st_mode) == 0o644
    assert stat.S_IMODE((root / MANIFEST).stat().st_mode) == 0o644
    lines = (root / MANIFEST).read_text().splitlines()
    assert lines == [f"{sha256(SRC / rel)}  {rel}" for rel in expected_code_files()]
    # Nothing beyond the measurement code (no adapters, mcp, ...).
    assert not (code / "orch" / "adapters").exists()


def test_dry_run_prints_actions_and_changes_nothing(rendered):
    _, res = rendered
    out = res.stdout
    try:
        pwd.getpwnam("orch-metrics")
    except KeyError:
        assert "DRY-RUN: useradd --system --user-group --no-create-home --home-dir /nonexistent" in out
        assert "--shell /usr/sbin/nologin" in out
    assert "DRY-RUN: install -d -m 0700 -o orch-metrics -g orch-metrics /var/lib/orch-metrics" in out
    assert "DRY-RUN: write /etc/systemd/system/orch-metrics-record.service" in out
    assert f"ExecStart={DEFAULT_EXEC}" in out  # the rendered unit is shown for review
    assert "DRY-RUN: systemctl daemon-reload" in out
    assert "systemctl start" not in out
    assert "\n+ " not in out  # no real command ran
    assert out.rstrip().endswith("dry run: nothing on this system was changed.")


def test_dry_run_start_flag(bash, tmp_path):
    _, res = render(bash, tmp_path, "--start")
    assert res.returncode == 0, res.stderr
    assert "DRY-RUN: systemctl start orch-metrics-record.service" in res.stdout


def test_dry_run_stop(bash, tmp_path):
    res = run(bash, tmp_path, "--stop", "--dry-run", "--force-distro")
    assert res.returncode == 0, res.stderr
    assert "DRY-RUN: systemctl stop orch-metrics-record.service" in res.stdout


def test_dry_run_is_idempotent(bash, tmp_path):
    root, first = render(bash, tmp_path)
    assert first.returncode == 0, first.stderr
    before = tree_digest(root)
    _, second = render(bash, tmp_path)
    assert second.returncode == 0, second.stderr
    assert tree_digest(root) == before
    for action in ("DRY-RUN: write", "DRY-RUN: install", "DRY-RUN: rm", "daemon-reload"):
        assert action not in second.stdout, action
    assert "unchanged: /etc/systemd/system/orch-metrics-record.service" in second.stdout


def test_dry_run_removes_stale_code(bash, tmp_path):
    root, res = render(bash, tmp_path)
    assert res.returncode == 0, res.stderr
    cache = root / CODE / "orch/measure/__pycache__"
    cache.mkdir()
    (cache / "linux.cpython-312.pyc").write_bytes(b"x")
    (root / CODE / "orch/old.py").write_text("x = 1\n")
    _, res = render(bash, tmp_path)
    assert res.returncode == 0, res.stderr
    assert "DRY-RUN: rm -f /opt/agent-orchestrator/src/orch/old.py" in res.stdout
    assert "DRY-RUN: rmdir /opt/agent-orchestrator/src/orch/measure/__pycache__" in res.stdout
    assert not cache.exists() and not (root / CODE / "orch/old.py").exists()


def test_options_reach_execstart(bash, tmp_path):
    root, res = render(
        bash,
        tmp_path,
        "--python",
        "/usr/local/bin/python3.12",
        "--record-name",
        "vm1-day2",
        "--hours",
        "0.5",
        "--interval",
        "10",
        "--cgroup",
        "system.slice/orch-w*.service",
        "--cgroup=system.slice/agy-w*.service",
    )
    assert res.returncode == 0, res.stderr
    svc = parse_unit((root / UNIT).read_text())["Service"]
    # --cgroup=GLOB, so argparse never reads a glob as an option (P3-D5).
    assert svc["ExecStart"] == [
        f"{unit_python('/usr/local/bin/python3.12')} -s -P -m orch.measure.record linux --interval 10 "
        "--hours 0.5 --out /var/lib/orch-metrics/vm1-day2.jsonl "
        "--cgroup=system.slice/orch-w*.service --cgroup=system.slice/agy-w*.service"
    ]


def test_src_symlinks_are_refused(bash, tmp_path):
    src = copy_src(tmp_path / "src")
    (src / "orch/measure/evil.py").symlink_to(SRC / "orch/measure/linux.py")
    root, res = render_with_src(bash, tmp_path, src)
    assert res.returncode == 1 and "symlink" in res.stderr
    assert not any(root.iterdir())  # refused before anything was rendered


def test_src_symlinked_package_dir_is_refused(bash, tmp_path):
    real = copy_src(tmp_path / "real")
    src = tmp_path / "src"
    src.mkdir()
    (src / "orch").symlink_to(real / "orch")
    _, res = render_with_src(bash, tmp_path, src)
    assert res.returncode == 1 and "symlink" in res.stderr


def test_src_without_recorder_is_refused(bash, tmp_path):
    src = copy_src(tmp_path / "src")
    (src / "orch/measure/record.py").unlink()
    _, res = render_with_src(bash, tmp_path, src)
    assert res.returncode == 1 and "record.py" in res.stderr


def render_with_src(bash: str, tmp: Path, src: Path) -> tuple[Path, subprocess.CompletedProcess]:
    root = tmp / "root"
    root.mkdir(exist_ok=True)
    res = run(bash, tmp, "--dry-run", "--force-distro", "--root", str(root), "--src", str(src))
    return root, res


# --------------------------------------------------------------- staged check


def check(bash: str, tmp: Path, root: Path, *extra: str) -> subprocess.CompletedProcess:
    return run(bash, tmp, "--check", "--force-distro", "--root", str(root), *extra)


def test_check_passes_on_rendered_tree(bash, tmp_path):
    root, res = render(bash, tmp_path)
    assert res.returncode == 0, res.stderr
    res = check(bash, tmp_path, root, "--src", str(SRC))
    assert res.returncode == 0, res.stdout + res.stderr
    assert "FAIL" not in res.stdout
    assert "PASS unit content matches the rendered unit" in res.stdout
    assert "PASS installed code matches --src" in res.stdout
    assert re.search(r"^SUMMARY: \d+ passed, 0 failed$", res.stdout, re.M)


@pytest.mark.parametrize(
    "tamper, expect",
    [
        (lambda r: (r / UNIT).write_text((r / UNIT).read_text() + "ProtectProc=invisible\n"), "unit content"),
        (lambda r: (r / CODE / "orch/measure/linux.py").write_text("# changed\n"), "does not match MANIFEST"),
        (lambda r: (r / CODE / "orch/measure/linux.py").chmod(0o666), "orch/measure/linux.py is 666"),
        (lambda r: (r / CODE / "orch/extra.py").write_text(""), "unexpected entry"),
        (lambda r: (r / STATE).chmod(0o755), "/var/lib/orch-metrics is 755"),
        (lambda r: (r / MANIFEST).write_text("not a manifest\n"), "MANIFEST line not understood"),
    ],
)
def test_check_catches_tampering(bash, tmp_path, tamper, expect):
    root, res = render(bash, tmp_path)
    assert res.returncode == 0, res.stderr
    tamper(root)
    res = check(bash, tmp_path, root)
    assert res.returncode == 1, res.stdout
    assert expect in "\n".join(ln for ln in res.stdout.splitlines() if ln.startswith("FAIL"))


def test_check_with_other_options_fails_on_unit(bash, tmp_path):
    root, res = render(bash, tmp_path)
    assert res.returncode == 0, res.stderr
    res = check(bash, tmp_path, root, "--record-name", "other")
    assert res.returncode == 1 and "FAIL unit content" in res.stdout


OPTIONS = Path("opt/agent-orchestrator/apply-options")
CUSTOM = ("--python", "/usr/local/bin/python3.12", "--record-name", "vm1-day2", "--hours", "0.5")


def test_apply_stores_its_options_without_secrets(bash, tmp_path):
    """HP-19 (DN-29): apply keeps its unit options next to MANIFEST.sha256, root 0644."""
    root, res = render(bash, tmp_path, *CUSTOM, "--cgroup", "system.slice/orch-w*.service")
    assert res.returncode == 0, res.stderr
    assert "DRY-RUN: write /opt/agent-orchestrator/apply-options (mode 0644, owner root:root" in res.stdout
    lines = [ln for ln in (root / OPTIONS).read_text().splitlines() if not ln.startswith("#")]
    assert lines == [
        "python=/usr/local/bin/python3.12",
        "record_name=vm1-day2",
        "hours=0.5",
        "interval=5",
        "cgroup=system.slice/orch-w*.service",
    ]
    assert stat.S_IMODE((root / OPTIONS).stat().st_mode) == 0o644
    assert "option --record-name=vm1-day2 (from command line)" in res.stdout
    assert "option --interval=5 (from default)" in res.stdout


def test_check_and_a_later_apply_reuse_the_stored_options(bash, tmp_path):
    root, res = render(bash, tmp_path, *CUSTOM)
    assert res.returncode == 0, res.stderr
    res = check(bash, tmp_path, root)  # no options given: apply's are used
    assert res.returncode == 0, res.stdout + res.stderr
    assert "PASS unit content matches the rendered unit" in res.stdout
    assert "INFO option --record-name=vm1-day2 (from /opt/agent-orchestrator/apply-options)" in res.stdout
    assert "PASS /opt/agent-orchestrator/apply-options (644)" in res.stdout
    # apply (with --start) again without the options: nothing changes, the unit stays.
    before = tree_digest(root)
    _, res = render(bash, tmp_path, "--start")
    assert res.returncode == 0, res.stderr
    assert tree_digest(root) == before
    assert "unchanged: /etc/systemd/system/orch-metrics-record.service" in res.stdout
    assert "DRY-RUN: systemctl start orch-metrics-record.service" in res.stdout


def test_check_names_an_option_given_with_another_value(bash, tmp_path):
    root, res = render(bash, tmp_path, *CUSTOM)
    assert res.returncode == 0, res.stderr
    res = check(bash, tmp_path, root, "--record-name", "vm1-day2", "--hours", "24")
    assert res.returncode == 1
    fails = [ln for ln in res.stdout.splitlines() if ln.startswith("FAIL")]
    assert any("option --hours 24 (apply used: 0.5)" in ln for ln in fails), fails
    assert not any("--record-name" in ln for ln in fails)  # the same value is no mismatch


def test_a_stored_value_is_validated_again(bash, tmp_path):
    root, res = render(bash, tmp_path)
    assert res.returncode == 0, res.stderr
    (root / OPTIONS).write_text("python=/usr/bin/python3; rm -rf /\n")
    res = check(bash, tmp_path, root)
    assert res.returncode == 2 and "--python must be an absolute path" in res.stderr


@pytest.mark.parametrize("mode", ["check", "apply"])
def test_stored_options_are_read_after_the_host_checks(bash, tmp_path, mode):
    """P3-D3: apply-options is read only after preflight, so a host that apply and --check
    refuse never gets its stored values used (a bad one would be a usage error, exit 2)."""
    root, res = render(bash, tmp_path)
    assert res.returncode == 0, res.stderr
    (root / OPTIONS).write_text("hours=x\n")
    fedora = tmp_path / "os-release-fedora"
    fedora.write_text("ID=fedora\n")
    args = ["--check"] if mode == "check" else ["--dry-run", "--src", str(SRC)]
    res = run(bash, tmp_path, *args, "--root", str(root), ORCH_OS_RELEASE=str(fedora))
    assert res.returncode == 4, (res.stdout, res.stderr)
    assert "fedora" in res.stderr and "--hours" not in res.stderr


def _load_options(bash: str, tmp: Path, meta: dict[Path, str]) -> subprocess.CompletedProcess:
    """load_stored_options on the host (no --root), the target tree under tmp/target and
    ownership faked: root, mode 755, but for the paths in ``meta``."""
    opts = tmp / "target" / OPTIONS
    opts.parent.mkdir(parents=True)
    opts.write_text("python=/usr/local/bin/python3.12\nrecord_name=vm1\n")
    code = (
        FAKE_ROOT
        + 'p() { printf "%s%s" "$FAKE_TARGET" "$1"; }\n'
        + 'load_stored_options\nprintf "python=%s\\n" "${STORED[python]-}"'
    )
    fake_meta = "\n".join(f"{tmp / 'target' / path}={v}" for path, v in meta.items())
    return script_with(bash, tmp, code, FAKE_META=fake_meta, FAKE_TARGET=str(tmp / "target"))


@pytest.mark.parametrize(
    "meta, expect",
    [
        ({OPTIONS: "1000 644"}, "apply-options is not root-owned"),
        ({OPTIONS: "0 666"}, "apply-options is group/other-writable (mode 666)"),
        ({OPTIONS.parent: "0 775"}, "/opt/agent-orchestrator is group/other-writable (mode 775)"),
        ({OPTIONS.parent: "1000 755"}, "/opt/agent-orchestrator is not root-owned"),
        ({Path("opt"): "0 1777"}, "/opt is group/other-writable (mode 1777)"),
    ],
)
def test_stored_options_another_account_can_change_are_refused(bash, tmp_path, meta, expect):
    """P3-D3: the file picks what the unit runs, so on the host it is read only while root
    alone can change it; otherwise this stops instead of quietly using defaults."""
    res = _load_options(bash, tmp_path, meta)
    assert res.returncode == 1, (res.stdout, res.stderr)
    assert expect in res.stderr and "not read" in res.stderr
    assert "python=" not in res.stdout


def test_root_only_stored_options_are_loaded(bash, tmp_path):
    res = _load_options(bash, tmp_path, {OPTIONS: "0 644"})
    assert res.returncode == 0, res.stderr
    assert res.stdout.splitlines() == ["python=/usr/local/bin/python3.12"]


def test_a_symlinked_options_file_is_refused(bash, tmp_path):
    root, res = render(bash, tmp_path, *CUSTOM)
    assert res.returncode == 0, res.stderr
    elsewhere = tmp_path / "elsewhere"
    elsewhere.write_text((root / OPTIONS).read_text())
    (root / OPTIONS).unlink()
    (root / OPTIONS).symlink_to(elsewhere)
    res = check(bash, tmp_path, root)
    assert res.returncode == 1
    assert "apply-options is a symlink or not a regular file" in res.stderr


def test_check_reports_code_out_of_date_with_src(bash, tmp_path):
    root, res = render(bash, tmp_path)
    assert res.returncode == 0, res.stderr
    src = copy_src(tmp_path / "newer")
    (src / "orch/measure/record.py").write_text((SRC / "orch/measure/record.py").read_text() + "\n# newer\n")
    res = check(bash, tmp_path, root, "--src", str(src))
    assert res.returncode == 1
    assert "FAIL installed orch/measure/record.py differs from --src" in res.stdout


# ---------------------------------------------------------- interpreter check


@pytest.mark.parametrize("mode", [0o755, 0o777])
def test_python_problem_refuses_before_running_interpreter(bash, tmp_path, mode):
    """apply and --check run python_problem as root: a replaceable --python must be
    refused without being executed."""
    if mode == 0o755 and os.geteuid() == 0:
        pytest.skip("the stub would be root-owned")
    marker = tmp_path / "ran"
    stub = tmp_path / "python3"
    stub.write_text(f'#!/bin/sh\ntouch "{marker}"\necho 3.12.0\n')
    stub.chmod(mode)
    res = script_with(bash, tmp_path, 'PYTHON="$1"\nresolve_python\npython_problem', str(stub))
    assert res.returncode == 0, res.stderr
    assert "must be root-owned and not group/world-writable" in res.stdout
    assert not marker.exists()


def test_python_link_in_a_user_dir_is_refused(bash, tmp_path):
    """P3-D1: a link to a root-owned interpreter, in a directory another account can
    change, can be retargeted later; the old check looked only at the link's target."""
    system = "/usr/bin/python3"
    if os.geteuid() == 0 or root_only(system) is None:
        pytest.skip("needs a normal user and a root-only /usr/bin/python3")
    link = tmp_path / "userbin" / "python3"
    link.parent.mkdir()
    link.symlink_to(system)
    root = tmp_path / "root"
    root.mkdir()
    args = ("--dry-run", "--force-distro", "--root", str(root), "--src", str(SRC), "--python", str(link))
    res = script_with(bash, tmp_path, FAKE_LINUX + 'main "$@"', *args)
    assert res.returncode == 0, res.stderr  # a dry run warns; apply stops on the same problem
    assert f"WARNING: --python {link}: " in res.stderr
    assert "must be root-owned and not group/world-writable" in res.stderr
    assert "interpreter: the unit runs" not in res.stdout


def _python_tree(tmp: Path) -> tuple[Path, Path]:
    """tmp/a/bin/python3 -> ../../b/lib/python3.99, a stub that prints a version."""
    real = tmp / "b" / "lib" / "python3.99"
    real.parent.mkdir(parents=True)
    real.write_text("#!/bin/sh\necho 3.99.0\n")
    real.chmod(0o755)
    link = tmp / "a" / "bin" / "python3"
    link.parent.mkdir(parents=True)
    link.symlink_to("../../b/lib/python3.99")
    return link, real


def test_unit_runs_the_resolved_interpreter(bash, tmp_path):
    """P3-D1, owner decision: ExecStart holds the file --python resolves to, so retargeting
    the link later changes nothing that runs. apply-options keeps the given path, so the
    next apply follows a Python upgrade of the distro; until then --check fails the unit."""
    link, real = _python_tree(tmp_path)
    root = tmp_path / "root"
    root.mkdir()
    fake = FAKE_ROOT + FAKE_LINUX + 'main "$@"'
    args = ("--force-distro", "--root", str(root))
    res = script_with(bash, tmp_path, fake, "--dry-run", *args, "--src", str(SRC), "--python", str(link))
    assert res.returncode == 0, res.stderr
    svc = parse_unit((root / UNIT).read_text())["Service"]
    assert svc["ExecStart"][0].startswith(f"{real} -s -P -m orch.measure.record linux "), svc["ExecStart"]
    assert f"interpreter: the unit runs {real} (what --python {link} resolves to" in res.stdout
    assert "WARNING" not in res.stderr
    assert f"python={link}" in (root / OPTIONS).read_text().splitlines()
    res = script_with(bash, tmp_path, fake, "--check", *args)
    assert res.returncode == 0, res.stdout + res.stderr
    assert "PASS unit content matches the rendered unit" in res.stdout
    shutil.copyfile(real, real.with_name("python3.100"))
    real.with_name("python3.100").chmod(0o755)
    link.unlink()
    link.symlink_to("../../b/lib/python3.100")  # what a distro upgrade does to python3
    res = script_with(bash, tmp_path, fake, "--check", *args)
    assert res.returncode == 1
    assert "--python now resolves to another file: apply again" in res.stdout


@pytest.mark.parametrize(
    "meta, expect",
    [
        pytest.param({}, "", id="root-only"),
        pytest.param({"a/bin": "1000 755"}, "/a/bin is not root-owned", id="link-dir-user-owned"),
        pytest.param({"a/bin": "0 775"}, "/a/bin is group/other-writable (mode 775)", id="link-dir-writable"),
        pytest.param({"a": "0 1777"}, "/a is group/other-writable (mode 1777)", id="sticky-dir"),
        pytest.param({"a/bin/python3": "1000 777"}, "/a/bin/python3 is not root-owned", id="link-user-owned"),
        pytest.param({"b": "0 2775"}, "/b is group/other-writable (mode 2775)", id="target-way-writable"),
        pytest.param(
            {"b/lib/python3.99": "1000 755"}, "python3.99 is not root-owned", id="target-user-owned"
        ),
        pytest.param(
            {"b/lib/python3.99": "0 757"}, "python3.99 is group/other-writable", id="target-writable"
        ),
    ],
)
def test_root_chain_checks_every_step(bash, tmp_path, meta, expect):
    """P3-D1: every directory from /, every symlink followed and the file itself."""
    link, real = _python_tree(tmp_path / "t")
    fake_meta = "\n".join(f"{tmp_path / 't' / rel}={v}" for rel, v in meta.items())
    code = FAKE_ROOT + 'root_chain x "$1"\nprintf "%s|%s\\n" "$CHAIN_REAL" "$CHAIN_PROBLEM"'
    res = script_with(bash, tmp_path, code, str(link), FAKE_META=fake_meta)
    assert res.returncode == 0, res.stderr
    got_real, _, problem = res.stdout.rstrip("\n").partition("|")
    if expect:
        assert expect in problem, problem
    else:
        assert (got_real, problem) == (str(real), "")


@pytest.mark.parametrize(
    "make, expect",
    [
        (lambda real: real.chmod(0o644), "python3.99 is not a regular executable file"),
        (lambda real: (real.unlink(), real.mkdir()), "python3.99 is not a regular executable file"),
        (lambda real: real.unlink(), "python3.99 is missing or cannot be read"),
    ],
)
def test_root_chain_wants_a_regular_executable_file(bash, tmp_path, make, expect):
    link, real = _python_tree(tmp_path / "t")
    make(real)
    code = FAKE_ROOT + 'root_chain x "$1"\nprintf "%s\\n" "$CHAIN_PROBLEM"'
    res = script_with(bash, tmp_path, code, str(link))
    assert res.returncode == 0, res.stderr
    assert expect in res.stdout


def test_root_chain_agrees_with_its_python_twin(bash, tmp_path):
    """The shell walk and the twin the tests use for ExecStart agree on this host's real
    files: system interpreters and shells, merged-/usr links, user directories."""
    link = tmp_path / "python3"
    link.symlink_to("/usr/bin/python3")
    paths = ["/usr/bin/python3", "/bin/sh", "/usr/bin/env", "/usr/bin", "/tmp", sys.executable, str(link)]
    paths += [str(tmp_path), "/nonexistent-orch/x", shutil.which("bash") or "/bin/bash"]
    code = (
        'for k in x f d; do for path in "$@"; do root_chain "$k" "$path"\n'
        'printf "%s|%s|%s|%s\\n" "$k" "$path" "$CHAIN_REAL" "$CHAIN_PROBLEM"; done; done'
    )
    res = script_with(bash, tmp_path, code, *paths)
    assert res.returncode == 0, res.stderr
    lines = res.stdout.splitlines()
    assert len(lines) == 3 * len(paths)
    for line in lines:
        kind, path, real, problem = line.split("|")
        twin = root_only(path, kind)
        if twin is None:
            assert problem, line
        else:
            assert (real, problem) == (twin, ""), line


# ------------------------------------------------------ service check (fake systemd)

SHOWN_EXEC = (
    "/usr/bin/python3.12 -s -P -m orch.measure.record linux --interval 5 --hours 24 "
    "--out /var/lib/orch-metrics/p0-linux.jsonl"
)
SHOWN_OK = {
    "FragmentPath": "/etc/systemd/system/orch-metrics-record.service",
    "LoadState": "loaded",
    "NeedDaemonReload": "no",
    "User": "orch-metrics",
    "NoNewPrivileges": "yes",
    "ProtectSystem": "strict",
    "ProtectHome": "yes",
    "PrivateTmp": "yes",
    "PrivateDevices": "yes",
    "PrivateNetwork": "yes",
    "CapabilityBoundingSet": "",
    "EnvironmentFiles": "",
    "PassEnvironment": "",
    "DropInPaths": "",
    # P0-CONFIRM: the spelling of systemd 255 (Ubuntu 24.04), one block per command.
    "ExecStart": (
        f"{{ path=/usr/bin/python3.12 ; argv[]={SHOWN_EXEC} ; ignore_errors=no ; start_time=[n/a] ; "
        "stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }"
    ),
    "Environment": "PYTHONPATH=/opt/agent-orchestrator/src PYTHONDONTWRITEBYTECODE=1 PYTHONUTF8=1",
}
FAKE_SYSTEMCTL = """#!/bin/sh
case $1 in
  show) if [ -f "$FAKE_SD/$3" ]; then cat "$FAKE_SD/$3"; fi; exit 0 ;;
  is-active) echo inactive; exit 0 ;;
esac
exit 1
"""


def service_check(bash: str, tmp: Path, **shown: str) -> tuple[int, list[str]]:
    """check_service against a fake systemctl that shows SHOWN_OK updated with ``shown``;
    the unit is the default one with ExecStart on /usr/bin/python3.12."""
    sd = tmp / "systemctl-show"
    sd.mkdir(parents=True)
    for prop, value in {**SHOWN_OK, **shown}.items():
        (sd / prop).write_text(value + "\n")
    bindir = tmp / "fakebin"
    bindir.mkdir()
    (bindir / "systemctl").write_text(FAKE_SYSTEMCTL)
    (bindir / "systemctl").chmod(0o755)
    code = (
        "recorder_cli_ok() { true; }\n"  # it needs runuser and the measuring account
        "PYTHON=/usr/bin/python3.12 PYTHON_EXEC=/usr/bin/python3.12\n"
        'check_service\necho "FAILS=$FAIL_N"'
    )
    res = script_with(bash, tmp, code, path=f"{bindir}:{SAFE_PATH}", FAKE_SD=str(sd))
    assert res.returncode == 0, res.stderr
    lines = res.stdout.splitlines()
    return int(lines[-1].removeprefix("FAILS=")), lines


def test_service_check_passes_on_the_rendered_values(bash, tmp_path):
    fails, lines = service_check(bash, tmp_path)
    assert fails == 0, lines
    for want in (
        "PASS no drop-in made for orch-metrics-record.service",
        "PASS effective ExecStart is the rendered one",
        f"PASS effective Environment={SHOWN_OK['Environment']}",
        "PASS effective EnvironmentFiles=",
    ):
        assert want in lines, want


@pytest.mark.parametrize(
    "drop_in",
    [
        "/etc/systemd/system/orch-metrics-record.service.d/override.conf",
        "/run/systemd/system.control/orch-metrics-record.service.d/50-MemoryMax.conf",  # set-property
        "/usr/lib/systemd/system/orch-metrics-record.service.d/10-x.conf",
        "/etc/systemd/system/orch-.service.d/10-x.conf",  # a prefix drop-in for orch-*.service
    ],
)
def test_service_check_fails_on_a_drop_in_for_this_service(bash, tmp_path, drop_in):
    """P3-D4 (owner decision): a drop-in made for this service changes it without touching
    the unit file, which is all check_unit sees."""
    fails, lines = service_check(
        bash, tmp_path, DropInPaths=f"/etc/systemd/system/service.d/x.conf {drop_in}"
    )
    assert fails == 1, lines
    want = f"FAIL drop-in changes {UNIT.name}: {drop_in} (remove it, then systemctl daemon-reload)"
    assert want in lines
    assert "INFO drop-in for every service: /etc/systemd/system/service.d/x.conf" in "\n".join(lines)


def test_service_check_lists_distro_drop_ins_as_info(bash, tmp_path):
    """P3-D4 (owner decision): drop-ins for every service come with some distros; they are
    INFO, and the effective values catch what they change."""
    distro = "/usr/lib/systemd/system/service.d/10-timeout-abort.conf"
    fails, lines = service_check(bash, tmp_path, DropInPaths=distro)
    assert fails == 0, lines
    assert f"INFO drop-in for every service: {distro} (effective values checked below)" in lines
    fails, lines = service_check(
        bash, tmp_path / "env", DropInPaths=distro, Environment="PYTHONPATH=/home/w/evil PYTHONUTF8=1"
    )
    assert fails == 1 and any(
        ln.startswith("FAIL effective Environment='PYTHONPATH=/home/w/evil") for ln in lines
    )


@pytest.mark.parametrize(
    "shown, expect",
    [
        pytest.param(
            {"Environment": "PYTHONPATH=/home/w/evil PYTHONDONTWRITEBYTECODE=1 PYTHONUTF8=1"},
            "FAIL effective Environment='PYTHONPATH=/home/w/evil",
            id="environment",
        ),
        pytest.param(
            {"FragmentPath": "/etc/systemd/system.control/orch-metrics-record.service"},
            "FAIL effective FragmentPath='/etc/systemd/system.control/orch-metrics-record.service'",
            id="shadowing-unit-file",
        ),
        pytest.param(
            {"EnvironmentFiles": "/etc/default/orch (ignore_errors=no)"},
            "FAIL effective EnvironmentFiles='/etc/default/orch",
            id="environment-file",
        ),
        pytest.param(
            {"ExecStart": SHOWN_OK["ExecStart"].replace("/usr/bin/python3.12", "/home/w/python3")},
            "FAIL effective ExecStart '{ path=/home/w/python3",
            id="other-interpreter",
        ),
        pytest.param(  # ExecStart=@/home/w/x /usr/bin/python3.12 ...: argv[] alone looks right
            {"ExecStart": SHOWN_OK["ExecStart"].replace("path=/usr/bin/python3.12", "path=/home/w/x")},
            "FAIL effective ExecStart '{ path=/home/w/x",
            id="other-argv0",
        ),
        pytest.param(
            {"ExecStart": SHOWN_OK["ExecStart"].replace(" --hours 24", " --hours 1")},
            "FAIL effective ExecStart",
            id="other-arguments",
        ),
        pytest.param(
            {"ExecStart": SHOWN_OK["ExecStart"] + "\n" + SHOWN_OK["ExecStart"]},
            "FAIL effective ExecStart",
            id="two-commands",
        ),
    ],
)
def test_service_check_compares_the_effective_command_and_environment(bash, tmp_path, shown, expect):
    """P3-D4: what systemd will run must be what apply writes, whatever changed it."""
    fails, lines = service_check(bash, tmp_path, **shown)
    assert fails == 1, lines
    assert any(ln.startswith(expect) for ln in lines), lines


# ---------------------------------------------------------------------- probe


REQUIRED_PROBE_KEYS = (
    "probe.version",
    "os.kernel_name",
    "kernel.release",
    "os.id",
    "os.supported",
    "cgroup.v2",
    "psi.memory",
    "psi.cpu",
    "psi.io",
    "psi.cpu_full",
    "mem.available_kb",
    "swap.present",
    "python3.unit_interpreter",
    "python3.unit_version",
    "python3.unit_ok",
    "python3.version",
    "systemd.version",
    "userns.unprivileged_userns_clone",
    "userns.max_user_namespaces",
    "apparmor.restrict_unprivileged_userns",
    "bwrap.path",
    "bwrap.works",
    "socat.path",
    "ps.argv",
    "ps.exit",
    "ps.format_ok",
    "dbus.session_env_set",
    "cli.claude.path",
    "cli.claude.version",
    "cli.agy.path",
    "cli.agy.version",
    "orch_metrics.account",
)


def test_probe_is_read_only_key_value(bash, tmp_path):
    res = run(bash, tmp_path, "--probe", "--no-cli", "--python", sys.executable)
    assert res.returncode == 0, res.stderr
    report = probe_report(res.stdout)
    for key in REQUIRED_PROBE_KEYS:
        assert key in report, key
    assert report["ps.argv"] == " ".join(PS_ARGV)
    assert report["ps.exit"] == "0"
    assert report["python3.unit_interpreter"] == sys.executable
    # The test interpreter is >= 3.12; as root it runs only if root alone can change it.
    runs = os.geteuid() != 0 or root_only(sys.executable) is not None
    assert report["python3.unit_ok"] == ("yes" if runs else "no")
    assert report["cli.claude.version"] in ("absent", "skipped(--no-cli)")
    assert report["cli.agy.version"] in ("absent", "skipped(--no-cli)")
    assert report["os.kernel_name"] == os.uname().sysname
    # Nothing was written: not to HOME, not to the working directory.
    assert sorted(p.name for p in tmp_path.iterdir()) == ["home"]
    assert not any((tmp_path / "home").iterdir())


@pytest.mark.skipif(sys.platform != "darwin", reason="peercheck already relies on this argv on macOS")
def test_probe_ps_format_on_macos(bash, tmp_path):
    report = probe_report(run(bash, tmp_path, "--probe", "--no-cli").stdout)
    assert report["ps.format_ok"] == "yes"
    assert report["ps.self_pid_repeat"] == "yes"
    assert report["ps.bad_rows"] == "0"


def test_probe_users(bash, tmp_path):
    me = pwd.getpwuid(os.getuid()).pw_name
    if not re.fullmatch(r"[a-z_][a-z0-9_-]{0,31}", me):
        pytest.skip(f"user name {me!r} is outside the --probe-user pattern")
    res = run(bash, tmp_path, "--probe", "--no-cli", "--probe-user", me, "--probe-user", "nosuchuser_orchzz")
    assert res.returncode == 0, res.stderr
    report = probe_report(res.stdout)
    assert report[f"dbus.{me}.exists"] == "yes"
    assert report[f"dbus.{me}.uid"] == str(os.getuid())
    assert report[f"dbus.{me}.bus_socket"] in ("yes", "no")
    assert report["dbus.nosuchuser_orchzz.exists"] == "no"


def _fake_cli(bindir: Path, name: str, log: Path) -> None:
    exe = bindir / name
    exe.write_text(f'#!/bin/sh\nprintf "%s|%s\\n" "$HOME" "$*" >> "{log}"\necho "9.9.9 ({name} fake)"\n')
    exe.chmod(0o755)


def test_probe_cli_versions_use_fakes_only(bash, tmp_path):
    if os.geteuid() == 0:
        pytest.skip("as root the fakes under a temp dir are never run (test_probe_as_root_*)")
    bindir = tmp_path / "fakebin"
    bindir.mkdir()
    log = tmp_path / "cli.log"
    for name in ("claude", "agy"):
        _fake_cli(bindir, name, log)
    path = f"{bindir}:{SAFE_PATH}"

    res = run(bash, tmp_path, "--probe", "--no-cli", path=path)
    report = probe_report(res.stdout)
    assert report["cli.claude.path"] == str(bindir / "claude")
    assert report["cli.agy.version"] == "skipped(--no-cli)"
    assert not log.exists()

    res = run(bash, tmp_path, "--probe", path=path)
    assert res.returncode == 0, res.stderr
    report = probe_report(res.stdout)
    if shutil.which("timeout", path=path) is None:
        assert report["cli.claude.version"] == "skipped(no timeout command)"
        assert not log.exists()
        pytest.skip("no timeout on SAFE_PATH; temp-HOME --version path not exercised")
    assert report["cli.claude.version"] == "9.9.9 (claude fake)"
    assert report["cli.agy.version"] == "9.9.9 (agy fake)"
    calls = log.read_text().splitlines()
    assert len(calls) == 2
    for call in calls:
        home, args = call.split("|")
        assert args == "--version"
        assert home != str(tmp_path / "home") and not Path(home).exists()  # a temp HOME, removed after


# Root as far as the script can tell; `id -u` too, as the script asked before P3-D2.
AS_ROOT = r"""
is_root() { true; }
id() { if [ "$*" = -u ]; then echo 0; else command id "$@"; fi; }
"""
PROBED = ("claude", "agy", "bwrap", "socat", "python3")


def _probed_fakes(tmp: Path) -> tuple[Path, Path]:
    """tmp/fakebin: every program --probe runs, each leaving a mark in tmp/ran when run,
    and `timeout` when SAFE_PATH has none (so the CLI part runs on macOS too)."""
    bindir, ran = tmp / "fakebin", tmp / "ran"
    bindir.mkdir()
    ran.mkdir()
    for name in PROBED:
        (bindir / name).write_text(f'#!/bin/sh\ntouch "{ran}/{name}"\necho "{name} version 9.9.9 (fake)"\n')
        (bindir / name).chmod(0o755)
    real_timeout = shutil.which("timeout")
    if shutil.which("timeout", path=SAFE_PATH) is None and real_timeout:
        (bindir / "timeout").symlink_to(real_timeout)
    return bindir, ran


def test_probe_as_root_runs_nothing_another_account_can_change(bash, tmp_path):
    """P3-D2: as root, --probe reports a program that another account could change and
    skips running it; its own helpers come only from root-only PATH directories."""
    bindir, ran = _probed_fakes(tmp_path)
    args = ("--probe", "--python", str(bindir / "python3"))
    res = script_with(bash, tmp_path, AS_ROOT + 'main "$@"', *args, path=f"{bindir}:{SAFE_PATH}")
    assert res.returncode == 0, res.stderr
    report = probe_report(res.stdout)
    assert report["probe.as_root"] == "yes"
    assert sorted(p.name for p in ran.iterdir()) == []  # nothing ran as root
    for key, name in (
        ("cli.claude", "claude"),
        ("cli.agy", "agy"),
        ("bwrap", "bwrap"),
        ("socat", "socat"),
        ("python3", "python3"),
    ):
        assert report[f"{key}.path"] == str(bindir / name)
        version = report["python3.version" if name == "python3" else f"{key}.version"]
        assert version.startswith("skipped(root, "), (key, version)
    assert report["python3.unit_version"].startswith("skipped(root, ")
    assert report["bwrap.works"] == "skipped(root)"
    assert str(bindir) in report["probe.root_path_dropped"].split()


def test_probe_as_root_runs_root_only_programs(bash, tmp_path):
    """The same probe when root alone can change the programs (faked): they run."""
    bindir, ran = _probed_fakes(tmp_path)
    args = ("--probe", "--python", str(bindir / "python3"))
    res = script_with(bash, tmp_path, AS_ROOT + FAKE_ROOT + 'main "$@"', *args, path=f"{bindir}:{SAFE_PATH}")
    assert res.returncode == 0, res.stderr
    report = probe_report(res.stdout)
    assert report["probe.root_path_dropped"] == "none"
    assert report["bwrap.version"] == "bwrap version 9.9.9 (fake)"
    assert report["socat.version"] == "socat version 9.9.9 (fake)"
    assert report["python3.version"] == "python3 version 9.9.9 (fake)"
    assert report["python3.ok"] == "no"  # it ran, and it is no Python
    if (bindir / "timeout").exists() or shutil.which("timeout", path=SAFE_PATH):
        assert report["cli.claude.version"] == "claude version 9.9.9 (fake)"
    assert {"bwrap", "socat", "python3"} <= {p.name for p in ran.iterdir()}


def test_probe_as_root_takes_no_helper_from_the_callers_path(bash, tmp_path):
    """P3-D2: not even the helpers that decide which PATH directories are root-only (stat,
    readlink), the script's own dirname or the cat of --help come from the caller's PATH.
    Here the caller's stat lies ("0 755": root-owned, not writable) to keep its directory."""
    bindir, ran = _probed_fakes(tmp_path)
    (bindir / "stat").write_text(f'#!/bin/sh\ntouch "{ran}/stat"\necho "0 755"\n')
    for name in ("readlink", "dirname", "cat"):
        real = shutil.which(name, path=SAFE_PATH)
        assert real, name
        (bindir / name).write_text(f'#!/bin/sh\ntouch "{ran}/{name}"\nexec "{real}" "$@"\n')
    for name in ("stat", "readlink", "dirname", "cat"):
        (bindir / name).chmod(0o755)
    path = f"{bindir}:{SAFE_PATH}"
    args = ("--probe", "--python", str(bindir / "python3"))
    res = script_with(bash, tmp_path, AS_ROOT + 'main "$@"', *args, path=path)
    assert res.returncode == 0, res.stderr
    report = probe_report(res.stdout)
    assert sorted(p.name for p in ran.iterdir()) == []  # nothing ran as root
    assert str(bindir) in report["probe.root_path_dropped"].split()
    for key in ("cli.claude.version", "cli.agy.version", "bwrap.version", "socat.version", "python3.version"):
        assert report[key].startswith("skipped(root, "), (key, report[key])
    res = script_with(bash, tmp_path, AS_ROOT + 'main "$@"', "--probe", "--help", path=path)
    assert res.returncode == 0 and res.stdout.startswith("Usage: provision-remote-vm.sh"), res.stderr
    assert sorted(p.name for p in ran.iterdir()) == []


# ------------------------------------------------------------- temporary files


def test_write_text_leaves_no_temp_file_on_failure(bash, tmp_path):
    """P3-D6: a failed chown (or any later step) must not leave .orch-provision.* behind."""
    target = tmp_path / "etc" / "unit.service"
    target.parent.mkdir()
    res = script_with(
        bash, tmp_path, 'write_text "$1" 0644 no-such-user-x:no-such-group-x hello', str(target)
    )
    assert res.returncode != 0
    assert sorted(p.name for p in target.parent.iterdir()) == []


def test_an_interrupted_probe_leaves_no_temp_home(bash, tmp_path):
    """P3-D6: SIGTERM while a CLI answers --version in its temporary HOME removes that HOME."""
    if os.geteuid() == 0:
        pytest.skip("as root the fake CLI under a temp dir is never run (test_probe_as_root_*)")
    bindir = tmp_path / "fakebin"
    bindir.mkdir()
    started, go = tmp_path / "started", tmp_path / "go"
    (bindir / "claude").write_text(
        f'#!/bin/sh\nprintf "%s" "$HOME" > "{started}.part"\nmv "{started}.part" "{started}"\n'
        f'while [ ! -e "{go}" ]; do sleep 0.1; done\necho "1.0 (claude fake)"\n'
    )
    (bindir / "claude").chmod(0o755)
    if shutil.which("timeout", path=SAFE_PATH) is None:
        real_timeout = shutil.which("timeout")
        if real_timeout is None:
            pytest.skip("no timeout command here")
        (bindir / "timeout").symlink_to(real_timeout)
    home = tmp_path / "home"
    home.mkdir()
    proc = subprocess.Popen(
        [bash, str(SCRIPT), "--probe"],
        cwd=tmp_path,
        env=_env(home, f"{bindir}:{SAFE_PATH}"),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        deadline = time.monotonic() + 60
        while not started.exists():
            assert proc.poll() is None, proc.communicate()
            assert time.monotonic() < deadline, "the fake CLI never started"
            time.sleep(0.05)
        temp_home = Path(started.read_text())
        assert temp_home.is_dir() and temp_home != home
        proc.send_signal(signal.SIGTERM)
        go.touch()  # the CLI answers; the script then runs its TERM trap
        _, err = proc.communicate(timeout=60)
    finally:
        go.touch()
        if proc.poll() is None:
            proc.kill()
            proc.communicate()
    assert proc.returncode == 143, (proc.returncode, err)
    assert not temp_home.exists()


# --------------------------------------------------------------------- README


def test_readme():
    text = README.read_text()
    words = ("provision-remote-vm.sh", "--probe", "--check", "--dry-run", "--start", "--stop", "orch-metrics")
    words += ("apply-options",)  # HP-19: the stored apply options
    words += ("drop-in", "--cgroup=<패턴>", "skipped(root, <이유>)", "/usr/bin/python3.12")  # P3-D1..D5
    for word in words:
        assert word in text, word
    assert "측정" in text and "P1c" in text
