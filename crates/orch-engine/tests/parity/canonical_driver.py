"""Python side of the canonical repository parity test (crates/orch-engine/tests/canonical_parity.rs).

Builds a source repository with plumbing (fixed dates and names, so every object id is
the same each run), then runs a list of operations of ``orch.gitops`` (``ensure_canonical``
and the ``Canonical`` methods, plus a few file system steps) on its own side directory and
prints each operation with the reference's answer. The Rust test runs the same list, in
order, on a side directory of its own, and compares.

Layout under <root>: ``source.git`` (shared, only read), ``py/`` (this side). In
arguments, ``@S`` stands for the side directory and ``@SRC`` for the source repository;
``{"$": k}`` is the answer of operation ``k`` on the same side (an operation that
names a failed one is not run). Paths in answers and messages are written with ``<S>``
for the side directory. Tree paths and bytes travel as hex.

Usage: python3 -I canonical_driver.py <repository>/src <root>
"""

from __future__ import annotations

import json
import os
import random
import subprocess
import sys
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
rng = random.Random(20261220)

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


def blob(data: bytes) -> str:
    return plumb("hash-object", "-w", "--stdin", data=data).strip().decode()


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
            lines += f"{mode} blob {blob(content)}\t".encode() + path + b"\0"
    env = {"GIT_INDEX_FILE": str(index)}
    plumb("update-index", "-z", "--index-info", data=lines, env=env)
    return plumb("write-tree", env=env).strip().decode()


def commit(tree_id: str, parents: list[str], msg: str) -> str:
    args = ["commit-tree", tree_id]
    for p in parents:
        args += ["-p", p]
    return plumb(*args, data=msg.encode()).strip().decode()


APP = b"".join(b"line %d of the app\n" % i for i in range(40))
BIG = b"".join(b"%06d big text line with some words\n" % i for i in range(9000))
BASE: dict[bytes, tuple[str, bytes | str]] = {
    b"README.md": ("100644", b"# Project\n\nHello.\n"),
    b"src/app.py": ("100644", APP),
    b"src/util/helpers.py": ("100644", b"def helper():\n    return 1\n"),
    b"tests/test_app.py": ("100644", b"def test_app():\n    assert True\n"),
    b"bin/run.sh": ("100755", b"#!/bin/sh\necho run\n"),
    b"link": ("120000", b"src/app.py"),
    b"vendor/lib": ("160000", "1" * 40),
    b"odd\xff.txt": ("100644", b"odd name\n"),
    b"data.bin": ("100644", b"\x00\x01\x02binary\x00" * 50),
    b"bad_utf8.txt": ("100644", b"ok \xff\xfe end\n\xe2\x82"),
    b"big.txt": ("100644", BIG),
    b"x": ("100644", b"x is a file here\n"),
    b"y/z": ("100644", b"y is a dir here\n"),
    b"docs/guide.md": ("100644", b"guide\n"),
}


def build_source() -> dict[str, str]:
    subprocess.run(
        ["git", "init", "-q", "--bare", "--template=", "--initial-branch=main", str(SOURCE)],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "GIT_CONFIG_NOSYSTEM": "1", "HOME": str(ROOT)},
        check=True,
    )
    c0 = commit(tree(BASE), [], "base")
    feature = dict(BASE)
    feature[b"src/app.py"] = ("100644", APP.replace(b"line 5 of", b"line FIVE of"))
    feature[b"tests/test_new.py"] = ("100644", b"def test_new():\n    pass\n")
    del feature[b"README.md"]
    feature[b"link"] = ("120000", b"README.md")
    feature[b"bin/run.sh"] = ("120000", b"../elsewhere")
    feature[b"docs/guide.md"] = ("100755", b"guide\n")
    feature[b"data.bin"] = ("100644", b"\x00\x09changed" * 30)
    c1 = commit(tree(feature), [c0], "feature")
    conflict = dict(BASE)
    conflict[b"src/app.py"] = ("100644", APP.replace(b"line 5 of", b"line five (other) of"))
    conflict[b"docs/guide.md"] = ("100644", b"guide, other\n")
    c2 = commit(tree(conflict), [c0], "conflict")
    clean = dict(BASE)
    clean[b"src/util/helpers.py"] = ("100644", b"def helper():\n    return 2\n")
    c3 = commit(tree(clean), [c0], "clean")
    collide = {
        b"x/y": ("100644", b"x is a dir there\n"),
        b"y": ("100644", b"y is a file there\n"),
        b"src/app.py": ("100644", b"other app\n"),
        b"tests/test_app.py": ("100644", b"def test_app():\n    assert False\n"),
    }
    c4 = commit(tree(collide), [], "collide")
    # Carries the blobs that write_tree is given, so the canonical copy has them.
    parts = {
        b"a.txt": ("100644", b"a\n"),
        b"b.txt": ("100644", b"b\n"),
        b"odd.txt": ("100644", b"odd\n"),
        b"ln": ("120000", b"a.txt"),
        b"nul_early": ("100644", b"a" * 100 + b"\x00tail\n"),
        b"nul_late": ("100644", b"a" * 9000 + b"\x00tail\n"),
    }
    c5 = commit(tree(parts), [], "parts")
    for name, c in (
        ("main", c0),
        ("feature", c1),
        ("conflict", c2),
        ("clean", c3),
        ("collide", c4),
        ("parts", c5),
    ):
        plumb("update-ref", f"refs/heads/{name}", c)
    plumb("tag", "v1", c0)
    build_bad_bundle()
    return {"c0": c0, "c1": c1, "c2": c2, "c3": c3, "c4": c4}


def build_bad_bundle() -> None:
    """A bundle whose commit has an author without an email, which fsck refuses."""
    bad = {"GIT_DIR": str(ROOT / "bad.git")}
    plumb("init", "-q", "--bare", "--template=", str(ROOT / "bad.git"))
    empty = plumb("hash-object", "-w", "-t", "tree", "--stdin", data=b"", env=bad).strip().decode()
    body = (
        f"tree {empty}\nauthor nobody 1700000000 +0000\n"
        "committer Some One <one@example.com> 1700000000 +0000\n\nbad\n"
    )
    c = plumb("hash-object", "--literally", "-w", "-t", "commit", "--stdin", data=body.encode(), env=bad)
    plumb("update-ref", "refs/heads/bad", c.strip().decode(), env=bad)
    plumb("bundle", "create", "-q", str(SOURCE / "bad.bundle"), "refs/heads/bad", env=bad)


# ---------------------------------------------------------------------------
# The operations


def h(b: bytes) -> str:
    return b.hex()


def ph(p: str) -> str:
    return os.fsencode(p).hex()


def build_ops(ids: dict[str, str]) -> list[dict[str, Any]]:
    c0, c1, c2, c3, c4 = (ids[k] for k in ("c0", "c1", "c2", "c3", "c4"))
    ops: list[dict[str, Any]] = []

    def op(kind: str, **args: Any) -> int:
        ops.append({"op": kind, "args": args})
        return len(ops) - 1

    def ref(k: int) -> dict[str, int]:
        return {"$": k}

    canon = "@S/repos/canon.git"
    feat = "refs/remotes/source/feature"
    op("mkdir", path="@S/repos")
    op("ensure", slot="c", source="@SRC", canon=canon, branch="main")
    op("ensure", slot="c", source="@SRC", canon=canon, branch="main")
    # Refused before or by git.
    op("ensure", slot="bad", source="@S/nowhere", canon="@S/repos/n.git")
    op("ensure", slot="bad", source="@SRC", canon="@SRC/inner.git")
    op("ensure", slot="bad", source="@SRC", canon="@S/missing/parent/c.git")
    op("ensure", slot="bad", source="@SRC", canon="@S/repos/c2.git", branch="bad..name")
    op("ensure", slot="bad", source="@SRC", canon="@S/repos/c3.git", branch="nosuch")
    op("mkdir", path="@S/repos/plain")
    op("ensure", slot="bad", source="@SRC", canon="@S/repos/plain")
    op("ensure", slot="f", source="@SRC", canon="@S/repos/feature.git", branch="feature")
    op("list_refs", repo="f", prefix="refs/")
    op("object_format")
    op("zero_oid")
    for data in (b"", b"hello\n", bytes(rng.randrange(256) for _ in range(70_000)), b"\x00" * 64):
        op("blob_id", data=h(data))

    # Objects and refs.
    for rev in ("main", "refs/remotes/source/feature", c1, "v1", "nosuch", "-x", "a b", "it's", "x\x80y", ""):
        op("rev_parse", rev=rev)
    for r in (
        "refs/heads/main",
        "refs/heads/none",
        "refs/remotes/source/clean",
        "bad",
        "refs/x/.y",
        "refs/a.lock",
    ):
        op("ref_value", ref=r)
    t_main = op("tree_of", rev="main")
    op("tree_of", rev=c1)
    op("tree_of", rev="nope")
    op("has_object", oid=ref(t_main))
    op("has_object", oid="1" * 40)
    op("has_object", oid="ABC")
    op(
        "commit_tree",
        tree=ref(t_main),
        parents=[c0],
        message="a message",
        date="1700000001 +0900",
        identity=["Some One", "one@example.com"],
    )
    op("commit_tree", tree=ref(t_main), parents=[], message="ends\n", date="1700000002 +0000", identity=None)
    op("commit_tree", tree=ref(t_main), parents=[c0, c1], message="two parents", date=FIXED, identity=None)
    loose = op("commit_tree", tree=ref(t_main), parents=[], message="loose", date=None, identity=None)
    ops[loose]["fuzzy"] = True
    op("commit_tree", tree="-bad", parents=[], message="m", date=FIXED, identity=None)
    op("commit_tree", tree=ref(t_main), parents=["1" * 40], message="m", date=FIXED, identity=None)
    op("commit_for_tree", tree=ref(t_main), parent=None)
    op("commit_for_tree", tree=c1, parent=c0)
    op("commit_for_tree", tree=c1, parent="")
    op("commit_for_tree", tree=c1, parent="nope")

    op("set_ref", ref="refs/orch/wip/a1", new=c0)
    op("set_ref", ref="refs/orch/wip/a2", new=c1)
    op("set_ref", ref="refs/orch/wip/bad name", new=c1)
    op("set_ref", ref="refs/orch/wip/a3", new="1" * 40)
    op("update_ref_cas", ref="refs/orch/wip/a1", new=c1, old=c0)
    op("update_ref_cas", ref="refs/orch/wip/a1", new=c2, old=c0)
    op("update_ref_cas", ref="refs/orch/new", new=c2, old=None)
    op("update_ref_cas", ref="refs/orch/new", new=c3, old=None)
    op("update_ref_cas", ref="refs/orch/new", new="2" * 40, old=c2)
    op("update_ref_cas", ref="refs/orch/new", new=c3, old="short")
    op("ref_value", ref="refs/orch/new")
    op("delete_ref", ref="refs/orch/new", old=c3)
    op("delete_ref", ref="refs/orch/new", old=c2)
    op("delete_ref", ref="refs/orch/new", old=None)
    op("delete_ref", ref="refs/orch/gone", old=c2)
    op("list_refs", prefix="refs/")
    op("list_refs", prefix="refs")
    op("list_refs", prefix="refs/orch/wip/")
    op("list_refs", prefix="refs/remotes/source")
    op("list_refs", prefix="refs/rem")
    op("list_refs", prefix="bad")
    op("drop_wip_refs", ids=[])
    op("drop_wip_refs", ids=["zz"])
    op("drop_wip_refs", ids=["a1", "a1", "zz", "a2"])
    op("drop_wip_refs", ids=["-bad"])
    op("list_refs", prefix="refs/orch")

    # Trees.
    op("ls_tree", tree="main")
    op("ls_tree", tree=c4)
    op("ls_tree", tree="--all")
    base_entries = [
        [ph("a.txt"), "100644", "blob", blob(b"a\n")],
        [ph("dir/b.txt"), "100755", "blob", blob(b"b\n")],
        [os.fsencode("dir/odd\udcfe").hex(), "100644", "blob", blob(b"odd\n")],
        [ph("ln"), "120000", "blob", blob(b"a.txt")],
        [ph("mod"), "160000", "commit", "3" * 40],
    ]
    op("write_tree", entries=base_entries)
    op("write_tree", entries=[])
    op("write_tree", entries=[[ph("missing"), "100644", "blob", "4" * 40]])
    op("write_tree", entries=[[ph(".git/config"), "100644", "blob", blob(b"a\n")]])
    op("write_tree", entries=[[ph("a//b"), "100644", "blob", blob(b"a\n")]])
    op("ls_tree", tree=ref(t_main))
    for base, src, globs in (
        ("main", c4, []),
        ("main", c4, ["x/**"]),
        ("main", c4, ["y"]),
        ("main", c4, ["src/**", "tests/"]),
        ("main", c4, ["nothing/**"]),
        ("main", feat, ["**/*.py"]),
        ("main", c4, ["/abs"]),
        ("main", c4, ["a//b"]),
        ("main", c4, ["x/**", "../up"]),
        (feat, "main", ["link", "bin/*"]),
        ("main", c4, ["odd?.txt"]),
    ):
        op("overlay", base=base, src=src, globs=globs)
    empty = op("write_tree", entries=[])
    op("overlay", base=ref(empty), src=ref(empty), globs=["/abs"])

    # Diffs.
    pairs = (
        ("main", feat, []),
        ("main", feat, ["tests/**"]),
        ("main", feat, ["src/", "link"]),
        (feat, "main", []),
        ("main", c4, []),
        ("main", "main", []),
        ("main", feat, ["/bad"]),
    )
    for a, b, ex in pairs:
        op("changes", a=a, b=b, exclude=ex)
        op("numstat", a=a, b=b, exclude=ex)
        d = op("diff_text", a=a, b=b, exclude=ex)
        op("patch_id", diff=ref(d))
    op("changes", a="nope", b="main", exclude=[])

    blobs = {
        "app": blob(APP),
        "big": blob(BIG),
        "bin": blob(b"\x00\x01\x02binary\x00" * 50),
        "bad": blob(b"ok \xff\xfe end\n\xe2\x82"),
        "empty": blob(b""),
        "nul_early": blob(b"a" * 100 + b"\x00tail\n"),
        "nul_late": blob(b"a" * 9000 + b"\x00tail\n"),
    }
    for name, limit in (
        ("app", 262144),
        ("big", 262144),
        ("big", 10),
        ("bin", 100),
        ("bad", 4),
        ("bad", 100),
    ):
        op("blob_text", blob=blobs[name], limit=limit)
    op("blob_text", blob=blobs["nul_early"], limit=1000)
    op("blob_text", blob=blobs["nul_late"], limit=10000)
    op("blob_text", blob=blobs["app"], limit=0)
    op("blob_text", blob="5" * 40, limit=10)
    op("blob_text", blob="nothex", limit=10)
    for t, globs in (
        ("main", ["**"]),
        ("main", ["tests/**", "link", "vendor/**"]),
        (feat, ["**/*.py", "bin/run.sh"]),
        ("feature", ["**"]),
        ("main", []),
        ("main", ["/x"]),
        ("main", ["odd?.txt"]),
    ):
        op("file_hashes", tree=t, globs=globs)

    # Merges, with git's own merge base and with the computed one (git before 2.40).
    for _ in range(2):
        op("merge_trees", base=c0, ours=c1, theirs=c3)
        op("merge_trees", base=c0, ours=c1, theirs=c2)
        op("merge_trees", base=c0, ours=feat, theirs=feat)
        op("merge_trees", base=c3, ours=c1, theirs=c2)
        op("merge_trees", base=c1, ours=c1, theirs=c2)
        op("merge_trees", base="nope", ours=c1, theirs=c2)
        op("set_version", v=[2, 39, 9])
    op("set_version", v=[2, 43, 0])

    # Bundles.
    b1 = op("create_bundle", revs=["refs/heads/main", c1], path="@S/b1.bundle", basis=[])
    op("verify_bundle", path=ref(b1))
    op("list_refs", prefix="refs/orch")
    op("create_bundle", revs=["refs/heads/feature"], path="@S/b2.bundle", basis=[c0])
    op("verify_bundle", path="@S/b2.bundle")
    op("create_bundle", revs=["refs/heads/none"], path="@S/b3.bundle", basis=[])
    op("create_bundle", revs=["abc"], path="@S/b3.bundle", basis=[])
    op("create_bundle", revs=[c2], path="@S/b3.bundle", basis=["nope"])
    op("list_refs", prefix="refs/orch")
    op("verify_bundle", path="@S/none.bundle")
    op("verify_bundle", path="@S/repos")
    op("write_file", path="@S/junk.bundle", data=h(b"not a bundle\n"))
    op("verify_bundle", path="@S/junk.bundle")
    op("fetch_bundle", path=ref(b1), map=[["refs/heads/main", "refs/orch/import/m"]])
    op("fetch_bundle", path="@S/b1.bundle", map=[["refs/orch/bundle/" + c1, "refs/orch/import/f"]])
    op("fetch_bundle", path="@S/b1.bundle", map=[["refs/heads/main", "refs/heads/stolen"]])
    op("fetch_bundle", path="@S/b1.bundle", map=[])
    op("fetch_bundle", path="@S/b1.bundle", map=[["HEAD", "refs/orch/import/h"]])
    op("fetch_bundle", path="@S/b1.bundle", map=[["bad", "refs/orch/import/b"]])
    op("fetch_bundle", path="@S/nothing", map=[["refs/heads/main", "refs/orch/import/m"]])
    op("fetch_bundle", path="@SRC/bad.bundle", map=[["refs/heads/bad", "refs/orch/import/bad"]])
    op("list_refs", prefix="refs/orch/import")
    op("sync_source", source="@SRC")
    op("sync_source", source="@S/nowhere")

    # Temporary index directories left by processes that are gone.
    for name in (
        "orch-idx-999999999-deadbeef-x",
        "orch-idx-1-deadbeef-y",
        "orch-idx-0-deadbeef-z",
        "orch-idx-12-DEADBEEF-w",
    ):
        op("mkdir", path=f"@S/repos/{name}")
    op("write_file", path="@S/repos/orch-idx-999999999-deadbeef-f", data="")
    op("write_tree", entries=base_entries[:1])
    op("listdir", path="@S/repos")

    # Reclaim: the loose commit goes unless kept.
    op("reclaim", keep=[ref(loose)], expire="now")
    op("has_object", oid=ref(loose))
    op("reclaim", keep=[], expire="now")
    op("has_object", oid=ref(loose))
    op("reclaim", keep=[], expire="now; rm")
    op("reclaim", keep=["xyz"], expire="now")
    op("has_object", oid=c3)
    # Integrity.
    base = op("integrity_baseline")
    op("check_integrity", baseline=ref(base))
    op("mkdir", path="@S/repos/canon.git/hooks")
    op("write_file", path="@S/repos/canon.git/hooks/pre-commit", data=h(b"#!/bin/sh\n"))
    op("run", args=["config", "orch.test", "1"])
    op("set_ref", ref="refs/replace/" + c0, new=c1)
    op("write_file", path="@S/repos/canon.git/info/exclude", data=h(b"*\n"))
    op("mkdir", path="@S/repos/canon.git/info")
    op("write_file", path="@S/repos/canon.git/info/exclude", data=h(b"*\n"))
    op("check_integrity", baseline=ref(base))
    op("symlink", path="@S/repos/canon.git/commondir", target="/elsewhere")
    op("check_integrity", baseline=ref(base))
    op("unlink", path="@S/repos/canon.git/commondir")
    op("integrity_baseline")
    op(
        "check_integrity",
        baseline={
            "config": None,
            "HEAD": {"weird": "x"},
            "hooks": {"post-commit": "sha256:00", "pre-commit": "sha256:11"},
            "worktrees": "dir",
            "ref_namespaces": ["refs/replace"],
        },
    )
    op("check_integrity", baseline={})

    # Planned departures (GA-n in canonical_parity.rs, which asserts the Rust answer): the
    # port also checks the kind of the files git rewrites itself, and fails closed on a
    # directory it cannot list and on a file over its 16 MiB fingerprint cap.
    def planned(ga: str, k: int) -> None:
        ops[k]["ga"] = ga

    op("symlink", path=f"{canon}/packed-refs", target="/elsewhere")
    planned("GA-1", op("check_integrity", baseline=ref(base)))
    op("unlink", path=f"{canon}/packed-refs")
    op("symlink", path=f"{canon}/objects/info/commit-graph", target="/elsewhere")
    planned("GA-2", op("check_integrity", baseline=ref(base)))
    op("unlink", path=f"{canon}/objects/info/commit-graph")
    if os.geteuid() != 0:  # root lists any directory
        op("mkdir", path=f"{canon}/hooks/locked")
        op("chmod", path=f"{canon}/hooks/locked", mode=0)
        planned("GA-3", op("check_integrity", baseline=ref(base)))
        op("chmod", path=f"{canon}/hooks/locked", mode=0o755)
    op("truncate", path=f"{canon}/hooks/big", size=(16 << 20) + 1)
    planned("GA-4", op("check_integrity", baseline=ref(base)))
    op("unlink", path=f"{canon}/hooks/big")
    op("check_integrity", baseline=ref(base))

    return ops


FIXED = gitops.FIXED_DATE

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
            if isinstance(got, str) and got.startswith("<S>"):
                return str(SIDE) + got[3:]
            return bytes.fromhex(got["hex"]) if isinstance(got, dict) and "hex" in got else got
        return {k: side(x, results) for k, x in v.items()}
    return v


def mask(s: str) -> str:
    return s.replace(str(SIDE), "<S>")


def show(v: Any) -> Any:
    if isinstance(v, gitops.Canonical):
        return mask(str(v.path))
    if isinstance(v, bytes):
        return {"hex": v.hex()}
    if isinstance(v, Path):
        return mask(str(v))
    if isinstance(v, gitops.TreeEntry):
        return [v.mode, v.type, v.oid]
    if isinstance(v, gitops.Change):
        return {
            "path": ph(v.path),
            "status": v.status,
            "old_mode": v.old_mode,
            "new_mode": v.new_mode,
            "old_blob": v.old_blob,
            "new_blob": v.new_blob,
            "is_symlink": v.is_symlink,
        }
    if isinstance(v, gitops.NumStat):
        return [ph(v.path), v.added, v.deleted]
    if isinstance(v, gitops.MergeResult):
        return {"tree": v.tree, "conflicts": [ph(c) for c in v.conflicts]}
    if isinstance(v, gitops.BlobText):
        return {"text": v.text, "truncated": v.truncated, "binary": v.binary, "size": v.size}
    if isinstance(v, list):
        return [show(x) for x in v]
    if isinstance(v, dict):
        return {mask(k): show(x) for k, x in v.items()}
    if isinstance(v, str):
        return mask(v)
    return v


def path_keys(d: dict[str, Any]) -> dict[str, Any]:
    return {ph(k): show(x) for k, x in d.items()}


git = gitops.Git(SIDE / "gitconfig")
repos: dict[str, gitops.Canonical] = {}


def call(name: str, a: dict[str, Any]) -> Any:
    r = repos.get(a.get("repo", "c"))
    match name:
        case "mkdir":
            os.makedirs(a["path"], exist_ok=True)
            return None
        case "write_file":
            Path(a["path"]).write_bytes(bytes.fromhex(a["data"]))
            return None
        case "symlink":
            os.symlink(a["target"], a["path"])
            return None
        case "unlink":
            os.unlink(a["path"])
            return None
        case "chmod":
            os.chmod(a["path"], a["mode"])
            return None
        case "truncate":
            with open(a["path"], "wb") as f:
                f.truncate(a["size"])
            return None
        case "listdir":
            return sorted(os.listdir(a["path"]))
        case "ensure":
            repo = git.ensure_canonical(a["source"], a["canon"], a.get("branch", "main"))
            repos[a["slot"]] = repo
            return repo.list_refs()
        case "set_version":
            git.version = tuple(a["v"])
            return None
        case "run":
            return r.run(a["args"]).stdout
    assert r is not None
    match name:
        case "object_format":
            return r.object_format
        case "zero_oid":
            return r.zero_oid
        case "blob_id":
            return r.blob_id(bytes.fromhex(a["data"]))
        case "rev_parse":
            return r.rev_parse(a["rev"])
        case "ref_value":
            return r.ref_value(a["ref"])
        case "tree_of":
            return r.tree_of(a["rev"])
        case "has_object":
            return r.has_object(a["oid"])
        case "commit_tree":
            who = gitops.CommitIdentity(*a["identity"]) if a["identity"] else None
            return r.commit_tree(a["tree"], a["parents"], a["message"], date=a["date"], identity=who)
        case "commit_for_tree":
            return r.commit_for_tree(a["tree"], a["parent"])
        case "set_ref":
            return r.set_ref(a["ref"], a["new"])
        case "update_ref_cas":
            return r.update_ref_cas(a["ref"], a["new"], a["old"])
        case "delete_ref":
            return r.delete_ref(a["ref"], a["old"])
        case "drop_wip_refs":
            return r.drop_wip_refs(a["ids"])
        case "reclaim":
            return r.reclaim(a["keep"], expire=a["expire"])
        case "list_refs":
            return r.list_refs(a["prefix"])
        case "ls_tree":
            return path_keys(r.ls_tree(a["tree"]))
        case "write_tree":
            entries = {
                os.fsdecode(bytes.fromhex(p)): gitops.TreeEntry(m, t, o) for p, m, t, o in a["entries"]
            }
            return r.write_tree(entries)
        case "overlay":
            return r.overlay(a["base"], a["src"], a["globs"])
        case "changes":
            return r.changes(a["a"], a["b"], a["exclude"])
        case "numstat":
            return r.numstat(a["a"], a["b"], a["exclude"])
        case "diff_text":
            return r.diff_text(a["a"], a["b"], a["exclude"])
        case "patch_id":
            return r.patch_id(a["diff"])
        case "blob_text":
            return r.blob_text(a["blob"], a["limit"])
        case "file_hashes":
            return path_keys(r.file_hashes(a["tree"], a["globs"]))
        case "merge_trees":
            return r.merge_trees(a["base"], a["ours"], a["theirs"])
        case "create_bundle":
            return r.create_bundle(a["revs"], a["path"], basis=a["basis"])
        case "verify_bundle":
            return r.verify_bundle(a["path"])
        case "fetch_bundle":
            return r.fetch_bundle(a["path"], dict(a["map"]))
        case "sync_source":
            return r.sync_source(a["source"])
        case "integrity_baseline":
            return r.integrity_baseline()
        case "check_integrity":
            return r.check_integrity(a["baseline"])
    raise AssertionError(name)


def main() -> None:
    ids = build_source()
    SIDE.mkdir()
    (SIDE / "gitconfig").write_text("")
    ops = build_ops(ids)
    results: list[Any] = []
    for o in ops:
        try:
            got = show(call(o["op"], side(o["args"], results)))
        except Upstream:
            got = {"skip": True}
        except gitops.GitError as e:
            got = {"err": type(e).__name__, "msg": mask(str(e))}
        except ValueError as e:
            got = {"err": "ValueError", "msg": mask(str(e))}
        except OSError as e:
            got = {"err": "OSError", "msg": mask(str(e))}
        results.append(got)
        o["want"] = got
    json.dump({"ids": ids, "ops": ops}, sys.stdout)


main()
