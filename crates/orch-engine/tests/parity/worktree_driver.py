"""Python side of the work-tree parity test (crates/orch-engine/tests/worktree_parity.rs).

Builds a source repository with plumbing (fixed dates and names), then runs a list of
operations of ``orch.gitops`` on work trees (``materialize``, ``collect_tree``,
``uncollected``, ``wholly_ignored``, ``snapshot_wip``, ``archive_snapshot``,
``safe_extract_tar``) and file system steps on its own side directory, and prints each
operation with the reference's answer. The Rust test runs the same list on a side of its
own and compares.

Layout under <root>: ``source.git`` (shared, only read), ``py/`` (this side). In
arguments, ``@S`` stands for the side directory and ``@SRC`` for the source repository;
``{"$": k}`` is the answer of operation ``k``. Paths in answers are written with ``<S>``
for the side directory; tree and file paths travel as hex. A ``fuzzy`` operation's
``commit`` is only checked to be an object id (it carries the time of the run).

Usage: python3 -I worktree_driver.py <repository>/src <root>
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import stat
import subprocess
import sys
import tarfile
from pathlib import Path
from typing import Any

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 3:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import gitops  # noqa: E402

ROOT = Path(sys.argv[2]).absolute()
SOURCE = ROOT / "source.git"
SIDE = ROOT / "py"


def takes_raw_names() -> bool:
    """Whether the file system takes a name that is not UTF-8 (APFS refuses one)."""
    probe = os.fsencode(ROOT) + b"/probe\xff"
    try:
        os.close(os.open(probe, os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o600))
    except OSError:
        return False
    os.unlink(probe)
    return True


#: The names that are not UTF-8 are left out where the file system refuses them.
RAW_NAMES = takes_raw_names()

# ---------------------------------------------------------------------------
# The source repository


def plumb(*args: str, data: bytes | None = None, env: dict[str, str] | None = None) -> bytes:
    full = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(ROOT),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "LC_ALL": "C",
        "GIT_DIR": str(SOURCE),
        "GIT_AUTHOR_NAME": "Source Author",
        "GIT_AUTHOR_EMAIL": "author@example.com",
        "GIT_COMMITTER_NAME": "Source Author",
        "GIT_COMMITTER_EMAIL": "author@example.com",
        "GIT_AUTHOR_DATE": "1700000000 +0000",
        "GIT_COMMITTER_DATE": "1700000000 +0000",
        **(env or {}),
    }
    return subprocess.run(["git", *args], input=data, env=full, check=True, capture_output=True).stdout


def tree(entries: dict[bytes, tuple[str, bytes | str]]) -> str:
    """{path: (mode, content or gitlink id)} -> tree id."""
    index = ROOT / "build-index"
    if index.exists():
        index.unlink()
    lines = b""
    for path, (mode, content) in entries.items():
        if mode == gitops.GITLINK_MODE:
            assert isinstance(content, str)
            lines += f"{mode} commit {content}\t".encode() + path + b"\0"
        else:
            assert isinstance(content, bytes)
            oid = plumb("hash-object", "-w", "--stdin", data=content).strip().decode()
            lines += f"{mode} blob {oid}\t".encode() + path + b"\0"
    env = {"GIT_INDEX_FILE": str(index)}
    plumb("update-index", "-z", "--index-info", data=lines, env=env)
    return plumb("write-tree", env=env).strip().decode()


BASE: dict[bytes, tuple[str, bytes | str]] = {
    b"README.md": ("100644", b"# Project\n"),
    b"src/app.py": ("100644", b"".join(b"line %d\n" % i for i in range(30))),
    b"src/util/helpers.py": ("100644", b"def helper():\n    return 1\n"),
    b"bin/run.sh": ("100755", b"#!/bin/sh\necho run\n"),
    b"link": ("120000", b"src/app.py"),
    b"vendor/lib": ("160000", "1" * 40),
    b".gitignore": ("100644", b"*.log\nbuild/\n/out\n"),
    b"sub/.gitignore": ("100644", b"secret/\n"),
    b"sub/keep.txt": ("100644", b"keep\n"),
    b"odd\xff.txt": ("100644", b"odd name\n"),
    b"AGENTS.md": ("100644", b"rules for the model\n"),
    b"rules/AGENTS.md": ("100644", b"more rules\n"),
    b"docs/.gitattributes": ("100644", b"hidden.md export-ignore\nsubst.txt export-subst\n"),
    b"docs/hidden.md": ("100644", b"hidden from archive\n"),
    b"docs/subst.txt": ("100644", b"$Format:%H$\n"),
    b"docs/guide.md": ("100644", b"guide\n"),
}
if not RAW_NAMES:
    del BASE[b"odd\xff.txt"]


def build_source() -> str:
    subprocess.run(
        ["git", "init", "-q", "--bare", "--template=", "--initial-branch=main", str(SOURCE)],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "GIT_CONFIG_NOSYSTEM": "1", "HOME": str(ROOT)},
        check=True,
    )
    c0 = plumb("commit-tree", tree(BASE), data=b"base").strip().decode()
    plumb("update-ref", "refs/heads/main", c0)
    return c0


# ---------------------------------------------------------------------------
# Archives for safe_extract_tar


def tar_bytes(
    members: list[tuple[str, str, bytes | str]],
    fmt: int = tarfile.PAX_FORMAT,
    pax: dict[str, str] | None = None,
) -> str:
    """[(kind, name, content or link target)] -> hex of a tar stream; ``pax`` adds a pax
    global header."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=fmt, pax_headers=pax) as tf:
        for kind, name, content in members:
            info = tarfile.TarInfo(name)
            info.mtime = 1700000000
            if kind == "file":
                assert isinstance(content, bytes)
                info.size = len(content)
                tf.addfile(info, io.BytesIO(content))
                continue
            info.type = {
                "dir": tarfile.DIRTYPE,
                "sym": tarfile.SYMTYPE,
                "hard": tarfile.LNKTYPE,
                "fifo": tarfile.FIFOTYPE,
            }[kind]
            if kind == "dir":
                info.mode = 0o755
            if isinstance(content, str):
                info.linkname = content
            tf.addfile(info)
    return buf.getvalue().hex()


def blob_oid(data: bytes) -> str:
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


# ---------------------------------------------------------------------------
# The operations


def ph(p: bytes) -> str:
    return p.hex()


def build_ops(c0: str) -> list[dict[str, Any]]:
    ops: list[dict[str, Any]] = []

    def op(kind: str, fuzzy: bool = False, **args: Any) -> int:
        ops.append({"op": kind, "args": args, **({"fuzzy": True} if fuzzy else {})})
        return len(ops) - 1

    def put(path: str, data: bytes) -> None:
        op("write_file", path=ph(path.encode()), data=data.hex())

    hide = ["AGENTS.md", "rules/AGENTS.md"]
    op("ensure", source="@SRC", canon="@S/canon.git", slot="c")
    op("tree_of", rev=c0)

    # materialize
    op("materialize", tree=c0, dest="@S/w1", branch="main", hide=None)
    op("walk", path="@S/w1")
    op("status", path="@S/w1")
    op("materialize", tree=c0, dest="@S/w2", branch="work", hide=hide)
    op("walk", path="@S/w2")
    op("status", path="@S/w2")
    op("materialize", tree=c0, dest="@S/w1", branch="main", hide=None)
    put("@S/afile", b"x")
    op("materialize", tree=c0, dest="@S/afile", branch="main", hide=None)
    op("materialize", tree=c0, dest="@S/w3", branch="bad..name", hide=None)
    op("materialize", tree="nope", dest="@S/w4", branch="main", hide=None)
    op("mkdir", path=ph(b"@S/w5"))
    op("materialize", tree=c0, dest="@S/w5", branch="main", hide=None)

    # collection of an unchanged tree gives the start tree back
    op("collect", workdir="@S/w1", base=c0)
    op("collect", workdir="@S/w1", base=None)

    # the worker's changes
    put("@S/w1/src/app.py", b"changed app\n")
    op("unlink", path=ph(b"@S/w1/README.md"))
    put("@S/w1/new.txt", b"new file\n")
    if RAW_NAMES:
        op("write_file", path=ph(b"@S/w1/new\xfe.txt"), data=b"odd new\n".hex())
    put("@S/w1/copy.txt", b"changed app\n")
    put("@S/w1/app.log", b"log line\n")
    op("mkdir", path=ph(b"@S/w1/build"))
    put("@S/w1/build/out.o", b"\x00object" * 100)
    op("mkdir", path=ph(b"@S/w1/src/__pycache__"))
    put("@S/w1/src/__pycache__/app.cpython-312.pyc", b"bytecode")
    op("mkdir", path=ph(b"@S/w1/nested/.git"))
    put("@S/w1/nested/.git/HEAD", b"ref: refs/heads/main\n")
    put("@S/w1/nested/file.txt", b"in a nested repo\n")
    op("symlink", path=ph(b"@S/w1/newlink"), target="src/util/helpers.py")
    op("chmod", path=ph(b"@S/w1/src/util/helpers.py"), mode=0o755)
    put("@S/w1/vendor/lib/inner.txt", b"under a gitlink\n")
    op("mkdir", path=ph(b"@S/w1/Docs/.GIT"))
    put("@S/w1/Docs/.GIT/x", b"git dir by another case\n")
    op("mkdir", path=ph(b"@S/w1/emptydir"))
    op("mkdir", path=ph(b"@S/w1/sub/secret"))
    put("@S/w1/sub/secret/key", b"ignored secret\n")
    t1 = op("collect", workdir="@S/w1", base=c0)
    op("ls_tree", tree={"$": t1})
    op("collect", workdir="@S/w1", base=c0)

    # limits
    op("collect", workdir="@S/w1", base=c0, max_file_bytes=10)
    op("collect", workdir="@S/w1", base=c0, max_files=3)
    files = sum(1 for mode, _ in BASE.values() if mode != gitops.GITLINK_MODE)  # 15 with RAW_NAMES
    op("collect", workdir="@S/w5", base=c0, max_files=files - 1)
    op("collect", workdir="@S/w5", base=c0, max_files=files)
    op("collect", workdir="@S/w1", base=c0, max_files=20)
    put("@S/w1/fresh1.txt", b"fresh content one\n")
    put("@S/w1/fresh2.txt", b"fresh content two!\n")
    op("collect", workdir="@S/w1", base=c0, max_new_bytes=20)
    op("collect", workdir="@S/w1", base=c0, max_read_bytes=40)
    op("collect", workdir="@S/w1", base=c0)

    # symlinks into dirs workers may not read
    op("mkdir", path=ph(b"@S/secret"))
    put("@S/secret/key", b"login\n")
    op("symlink", path=ph(b"@S/w1/peek"), target="@S/secret/key")
    op("collect", workdir="@S/w1", base=c0, links=["@S/secret"])
    op("unlink", path=ph(b"@S/w1/peek"))
    op("symlink", path=ph(b"@S/w1/peek"), target="../secret/key")
    op("collect", workdir="@S/w1", base=c0, links=["@S/secret"])
    op("collect", workdir="@S/w1", base=c0, links=["@S/w1"])
    op("collect", workdir="@S/w1", base=c0)
    op("unlink", path=ph(b"@S/w1/peek"))
    op("symlink", path=ph(b"@S/w1/peek"), target="sub/../../secret/x")
    op("collect", workdir="@S/w1", base=c0, links=["@S/secret/"])
    op("unlink", path=ph(b"@S/w1/peek"))

    # hidden paths kept, then written over by the worker
    op("collect", workdir="@S/w2", base=c0, keep=hide)
    op("collect", workdir="@S/w2", base=c0)
    op("collect", workdir="@S/w2", base=c0, keep=hide, hidden=c0)
    put("@S/w2/rules", b"a file where a folder was\n")
    op("collect", workdir="@S/w2", base=c0, keep=hide)
    put("@S/w2/AGENTS.md", b"the worker wrote this\n")
    op("collect", workdir="@S/w2", base=c0, keep=hide)

    # a FIFO .gitignore; a missing or symlinked root
    op("unlink", path=ph(b"@S/w2/sub/.gitignore"))
    op("mkfifo", path=ph(b"@S/w2/sub/.gitignore"))
    op("collect", workdir="@S/w2", base=c0)
    op("unlink", path=ph(b"@S/w2/sub/.gitignore"))
    op("collect", workdir="@S/w2", base=c0)
    op("collect", workdir="@S/missing", base=c0)
    op("symlink", path=ph(b"@S/wlink"), target="@S/w2")
    op("collect", workdir="@S/wlink", base=c0)
    op("collect", workdir="@S/w1", base="nope")

    # what collection leaves out
    op("uncollected", workdir="@S/w1", base=c0, keep=None, max_paths=20)
    op("uncollected", workdir="@S/w1", base=c0, keep=None, max_paths=1)
    op("uncollected", workdir="@S/w1", base=c0, keep=["build", "nested"], max_paths=20)
    op("uncollected", workdir="@S/w1", base=c0, keep=["zzz"], max_paths=20)
    op("uncollected", workdir="@S/missing", base=c0, keep=None, max_paths=20)
    op("uncollected", workdir="@S/w1", base="bad rev", keep=None, max_paths=20)
    globs = ["build/**", "out/**", "src/**", "**/*.py", "app.log", "sub/secret/x", "sub/secret/", "nope/*.c"]
    op("wholly_ignored", tree=c0, globs=globs)
    op("wholly_ignored", tree=c0, globs=["build/**", "build/**"])
    op("wholly_ignored", tree=c0, globs=["**/x", "*.log"])
    op("wholly_ignored", tree=c0, globs=[])

    # collector snapshots
    s1 = op("snapshot_wip", fuzzy=True, workdir="@S/w1", attempt="a1", base=c0, start=None, tree=None)
    s2 = op("snapshot_wip", fuzzy=True, workdir="@S/w1", attempt="a1", base=c0, start=None, tree=None)
    op("same_commit", a={"$": s1}, b={"$": s2})
    s3 = op(
        "snapshot_wip", fuzzy=True, workdir="@S/nowhere", attempt="a1", base=c0, start=None, tree={"$": t1}
    )
    op("same_commit", a={"$": s1}, b={"$": s3})
    s4 = op("snapshot_wip", fuzzy=True, workdir="@S/w2", attempt="a2", base=c0, start=c0, tree=None)
    s5 = op("snapshot_wip", fuzzy=True, workdir="@S/w5", attempt="a2", base=c0, start=None, tree=None)
    op("same_commit", a={"$": s4}, b={"$": s5})
    op("snapshot_wip", fuzzy=True, workdir="@S/w5", attempt="a4", base=c0, start=c0, tree=None)
    op("snapshot_wip", workdir="@S/w1", attempt="bad id", base=c0, start=None, tree=None)
    op("snapshot_wip", workdir="@S/w1", attempt="a3", base="nope", start=None, tree=None)
    op("list_ref_names", prefix="refs/orch/wip/")

    # read-only snapshots
    op("archive", tree=c0, dest="@S/a1", hide=None)
    op("walk", path="@S/a1")
    op("archive", tree=c0, dest="@S/a2", hide=hide)
    op("walk", path="@S/a2")
    op("archive", tree=c0, dest="@S/a1", hide=None)
    op("archive", tree={"$": t1}, dest="@S/a3", hide=None)
    op("walk", path="@S/a3")
    op("archive", tree="nope", dest="@S/a4", hide=None)

    # archives
    good = tar_bytes(
        [
            ("dir", "d/", ""),
            ("file", "d/f.txt", b"f content\n"),
            ("sym", "l", "d/f.txt"),
            ("hard", "h", "d/f.txt"),
            ("fifo", "p", ""),
            ("file", "./x//y.txt", b"y\n"),
            ("file", "long/" + "n" * 140 + ".txt", b"long name\n"),
            ("file", "./", b""),
            ("dir", "e", ""),
        ],
        pax={"comment": "describes the archive"},
    )
    op("extract", data=good, dest="@S/t1", expected=None)
    op("walk", path="@S/t1")
    gnu = tar_bytes(
        [("file", "g/" + "m" * 120 + ".txt", b"gnu long\n"), ("dir", "g2", "")], tarfile.GNU_FORMAT
    )
    op("extract", data=gnu, dest="@S/t2", expected=None)
    op("walk", path="@S/t2")
    ustar = tar_bytes([("file", "plain.txt", b"plain\n")], tarfile.USTAR_FORMAT)
    want = {ph(b"plain.txt"): blob_oid(b"plain\n")}
    op("extract", data=ustar, dest="@S/t3", expected=want)
    op("extract", data=ustar, dest="@S/t4", expected={ph(b"plain.txt"): blob_oid(b"other\n")})
    op("extract", data=ustar, dest="@S/t5", expected={})
    op("extract", data=tar_bytes([("file", "/abs", b"x")]), dest="@S/t6", expected=None)
    op("extract", data=tar_bytes([("file", "a/../b", b"x")]), dest="@S/t7", expected=None)
    op("extract", data=tar_bytes([("file", "sub/.Git/config", b"x")]), dest="@S/t8", expected=None)
    op("extract", data=tar_bytes([("file", "f", b"1"), ("file", "f", b"2")]), dest="@S/t9", expected=None)
    op("extract", data=tar_bytes([("file", "q/r", b"1"), ("file", "q", b"2")]), dest="@S/t10", expected=None)
    op("extract", data=tar_bytes([("file", "q", b"1"), ("file", "q/r", b"2")]), dest="@S/t11", expected=None)
    op("extract", data=ustar, dest="@S/t1", expected=None)
    return ops


# ---------------------------------------------------------------------------
# Running them


class Upstream(Exception):
    """The operation names the answer of one that failed; it is not run."""


def side(v: Any, results: list[Any]) -> Any:
    if isinstance(v, str):
        if v.startswith("@SRC"):
            return str(SOURCE) + v[4:]
        if v.startswith("@S"):
            return str(SIDE) + v[2:]
        return v
    if isinstance(v, list):
        return [side(x, results) for x in v]
    if isinstance(v, dict):
        if set(v) == {"$"}:
            got = results[v["$"]]
            if isinstance(got, dict) and "err" in got:
                raise Upstream
            return got
        return {k: side(x, results) for k, x in v.items()}
    return v


def mask(s: str) -> str:
    return s.replace(str(SIDE), "<S>")


def side_path(hexed: str) -> bytes:
    """A path argument: hex of ``@S/...``."""
    raw = bytes.fromhex(hexed)
    return os.fsencode(str(SIDE)) + raw[2:] if raw.startswith(b"@S") else raw


def walk(top: Path) -> list[list[Any]]:
    """Every entry under ``top`` (not inside a ``.git``): path, kind, permissions, content."""
    out: list[list[Any]] = []
    base = os.fsencode(str(top))
    for dirpath, dirnames, filenames in os.walk(base):
        rel_dir = os.path.relpath(dirpath, base)
        for name in sorted(dirnames) + sorted(filenames):
            full = os.path.join(dirpath, name)
            rel = name if rel_dir == b"." else rel_dir + b"/" + name
            st = os.lstat(full)
            perm = stat.S_IMODE(st.st_mode)
            if stat.S_ISLNK(st.st_mode):
                out.append([rel.hex(), "link", perm, os.readlink(full).hex()])
            elif stat.S_ISDIR(st.st_mode):
                out.append([rel.hex(), "dir", perm, ""])
            else:
                with open(full, "rb") as f:
                    out.append([rel.hex(), "file", perm, hashlib.sha256(f.read()).hexdigest()])
        dirnames[:] = [d for d in dirnames if d != b".git"]
    out.sort()
    return out


def show(v: Any) -> Any:
    if isinstance(v, gitops.WipSnapshot):
        return {"commit": v.commit, "tree": v.tree, "changed": v.changed}
    if isinstance(v, gitops.Uncollected):
        return {"paths": [ph(os.fsencode(p)) for p in v.paths], "more": v.more, "bytes": v.bytes}
    if isinstance(v, gitops.SnapshotResult):
        return {
            "files": sorted(ph(os.fsencode(p)) for p in v.files),
            "skipped": [ph(os.fsencode(p)) for p in v.skipped],
        }
    if isinstance(v, list):
        return [show(x) for x in v]
    if isinstance(v, dict):
        return {mask(k): show(x) for k, x in v.items()}
    if isinstance(v, str):
        return mask(v)
    return v


def matcher(globs: list[str] | None) -> Any:
    if globs is None:
        return None
    return lambda p: gitops.matches_any(p, globs)


git = gitops.Git(SIDE / "gitconfig")
repos: dict[str, gitops.Canonical] = {}


def call(name: str, a: dict[str, Any]) -> Any:
    r = repos.get("c")
    match name:
        case "ensure":
            repos["c"] = git.ensure_canonical(a["source"], a["canon"], "main")
            return None
        case "mkdir":
            os.makedirs(side_path(a["path"]), exist_ok=True)
            return None
        case "write_file":
            Path(os.fsdecode(side_path(a["path"]))).write_bytes(bytes.fromhex(a["data"]))
            return None
        case "symlink":
            os.symlink(a["target"], side_path(a["path"]))
            return None
        case "unlink":
            os.unlink(side_path(a["path"]))
            return None
        case "chmod":
            os.chmod(side_path(a["path"]), a["mode"])
            return None
        case "mkfifo":
            os.mkfifo(side_path(a["path"]))
            return None
        case "walk":
            return walk(Path(a["path"]))
        case "status":
            res = subprocess.run(
                ["git", "-C", a["path"], "status", "--porcelain=v1", "-z", "--untracked-files=all"],
                env={
                    "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                    "GIT_CONFIG_NOSYSTEM": "1",
                    "HOME": str(ROOT),
                },
                capture_output=True,
            )
            if res.returncode != 0:
                listing = sorted(os.listdir(os.fsencode(a["path"])))
                raise AssertionError(f"git status failed: {res.stderr!r}; top level: {listing!r}")
            return res.stdout.hex()
        case "same_commit":
            return a["a"]["commit"] == a["b"]["commit"]
    assert r is not None
    match name:
        case "tree_of":
            return r.tree_of(a["rev"])
        case "ls_tree":
            return {ph(os.fsencode(p)): [e.mode, e.type, e.oid] for p, e in r.ls_tree(a["tree"]).items()}
        case "list_ref_names":
            return sorted(r.list_refs(a["prefix"]))
        case "materialize":
            return r.materialize(a["tree"], a["dest"], branch=a["branch"], hide=matcher(a["hide"]))
        case "collect":
            kw: dict[str, Any] = {}
            for k in ("max_file_bytes", "max_files", "max_new_bytes", "max_read_bytes"):
                if k in a:
                    kw[k] = a[k]
            return r.collect_tree(
                a["workdir"],
                base_tree=a["base"],
                keep_hidden=matcher(a.get("keep")),
                hidden_tree=a.get("hidden"),
                refuse_links_into=[Path(p) for p in a.get("links", [])],
                **kw,
            )
        case "uncollected":
            prefixes = a["keep"]
            keep = None if prefixes is None else (lambda p: any(p.startswith(x) for x in prefixes))
            return r.uncollected(a["workdir"], base_tree=a["base"], keep=keep, max_paths=a["max_paths"])
        case "wholly_ignored":
            return r.wholly_ignored(a["tree"], a["globs"])
        case "snapshot_wip":
            return r.snapshot_wip(
                a["workdir"], a["attempt"], a["base"], start_tree=a["start"], tree=a["tree"]
            )
        case "archive":
            return r.archive_snapshot(a["tree"], a["dest"], hide=matcher(a["hide"]))
        case "extract":
            expected = a["expected"]
            if expected is not None:
                expected = {os.fsdecode(bytes.fromhex(p)): o for p, o in expected.items()}
            return gitops.safe_extract_tar(io.BytesIO(bytes.fromhex(a["data"])), a["dest"], expected=expected)
    raise AssertionError(name)


def main() -> None:
    c0 = build_source()
    SIDE.mkdir()
    (SIDE / "gitconfig").write_text("")
    ops = build_ops(c0)
    results: list[Any] = []
    for o in ops:
        try:
            got = show(call(o["op"], side(o["args"], results)))
        except Upstream:
            got = {"skip": True}
        except gitops.WorkTreeRefused as e:
            got = {"err": "WorkTreeRefused", "msg": mask(str(e))}
        except gitops.CollectError as e:
            got = {"err": "CollectError", "msg": mask(str(e))}
        except gitops.SnapshotError as e:
            got = {"err": "SnapshotError", "msg": mask(str(e))}
        except gitops.GitError as e:
            got = {"err": type(e).__name__, "msg": mask(str(e))}
        except ValueError as e:
            got = {"err": "ValueError", "msg": mask(str(e))}
        except OSError as e:
            got = {"err": "OSError", "msg": mask(str(e))}
        results.append(got)
        o["want"] = got
    json.dump({"c0": c0, "ops": ops}, sys.stdout)


main()
