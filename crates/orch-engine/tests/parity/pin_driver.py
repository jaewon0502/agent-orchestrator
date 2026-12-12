"""Python side of the acceptance-pin parity test (crates/orch-engine/tests/pin_parity.rs).

Builds a bare repository with plumbing (fixed dates and names) holding a base commit B and
several result trees of a test card, copies it to its own side, runs a list of
``orch.acceptance`` operations (``pin``, ``preview_pin``, ``load_pin``,
``build_start_tree``, ``verify_hashes``) in order and prints each with the reference's
answer. The Rust test copies the same repository, runs the same list and compares.

Layout under <root>: ``template.git`` (shared, only copied), ``py/canon.git`` (this side).
A ``{"of": k}`` pin argument is the pin operation ``k`` made, narrowed to ``narrow`` and
with its hashes replaced by ``hashes`` when those are given.

Usage: python3 -I pin_driver.py <repository>/src <root>
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 3:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import acceptance, gitops  # noqa: E402

ROOT = Path(sys.argv[2]).absolute()
TEMPLATE = ROOT / "template.git"
SIDE = ROOT / "py"


def plumb(*args: str, data: bytes | None = None, env: dict[str, str] | None = None) -> str:
    full = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(ROOT),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "LC_ALL": "C",
        "GIT_DIR": str(TEMPLATE),
        "GIT_AUTHOR_NAME": "Source Author",
        "GIT_AUTHOR_EMAIL": "author@example.com",
        "GIT_COMMITTER_NAME": "Source Author",
        "GIT_COMMITTER_EMAIL": "author@example.com",
        "GIT_AUTHOR_DATE": "1700000000 +0000",
        "GIT_COMMITTER_DATE": "1700000000 +0000",
        **(env or {}),
    }
    out = subprocess.run(["git", *args], input=data, env=full, check=True, capture_output=True).stdout
    return out.decode().strip()


Files = dict[str, tuple[str, bytes]]


def tree(files: Files) -> str:
    index = ROOT / "build-index"
    if index.exists():
        index.unlink()
    lines = b""
    for path, (mode, content) in sorted(files.items()):
        if mode == gitops.GITLINK_MODE:
            lines += f"{mode} commit {content.decode()}\t{path}\0".encode()
            continue
        oid = plumb("hash-object", "-w", "--stdin", data=content)
        lines += f"{mode} blob {oid}\t{path}\0".encode()
    env = {"GIT_INDEX_FILE": str(index)}
    plumb("update-index", "-z", "--index-info", data=lines, env=env)
    return plumb("write-tree", env=env)


def commit(files: Files, parent: str | None, msg: str) -> str:
    args = ["commit-tree", tree(files)]
    if parent:
        args += ["-p", parent]
    return plumb(*args, data=msg.encode())


def f(text: str, mode: str = "100644") -> tuple[str, bytes]:
    return (mode, text.encode())


BASE: Files = {
    "README.md": f("# Project\n"),
    "src/app.py": f("def app():\n    return 1\n"),
    "tests/acc/test_old.py": f("def test_old():\n    pass\n"),
    "tests/unit/test_u.py": f("def test_u():\n    pass\n"),
    "e2e/test_flow.py": f("flow\n"),
}
TEST_A = f("def test_a():\n    assert app() == 2\n")
HELPER = f("HELP = 1\n")


def build_template() -> dict[str, str]:
    subprocess.run(
        ["git", "init", "-q", "--bare", "--template=", "--initial-branch=main", str(TEMPLATE)],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "GIT_CONFIG_NOSYSTEM": "1", "HOME": str(ROOT)},
        check=True,
    )
    o: dict[str, str] = {}
    b = commit(BASE, None, "base")
    o["B"] = b
    plumb("update-ref", "refs/heads/main", b)
    o["B_tree"] = plumb("rev-parse", f"{b}^{{tree}}")
    # A later base: the README moved on.
    o["B2"] = commit({**BASE, "README.md": f("# Project 2\n")}, b, "base 2")
    # The test card's work: two acceptance files, the old one dropped, and an edit outside
    # the acceptance paths that must not be pinned.
    good = {
        **{k: v for k, v in BASE.items() if k != "tests/acc/test_old.py"},
        "src/app.py": f("def app():\n    return 2\n"),
        "tests/acc/test_a.py": TEST_A,
        "tests/acc/helper.py": HELPER,
        "tests/unit/test_u.py": f("changed\n"),
    }
    o["good"] = tree(good)
    o["good2"] = tree({**good, "tests/acc/test_a.py": f("def test_a():\n    assert app() == 3\n")})
    o["keep_old"] = tree({**BASE, "tests/acc/test_a.py": TEST_A})
    o["exec"] = tree({**BASE, "tests/acc/run.sh": f("#!/bin/sh\n", "100755")})
    o["link"] = tree({**good, "tests/acc/zlink.py": f("test_a.py", "120000")})
    o["glink"] = tree({**good, "tests/acc/sub": (gitops.GITLINK_MODE, b.encode())})
    o["two_odd"] = tree(
        {**good, "tests/acc/b_link.py": f("test_a.py", "120000"), "tests/acc/a_link.py": f("x", "120000")}
    )
    o["e2e"] = tree({**BASE, "e2e/test_flow.py": f("new flow\n"), "e2e/data.json": f("{}\n")})
    # Unit tests only: nothing under the acceptance paths once the old file is dropped.
    o["none"] = tree({k: v for k, v in BASE.items() if not k.startswith("tests/acc/")})
    # A pin ref holding a symlink, a gitlink and an extra file under its paths.
    bad_pin = {
        **BASE,
        "tests/acc/test_a.py": f("test_old.py", "120000"),
        "tests/acc/extra.py": f("extra\n"),
        "tests/acc/sub": (gitops.GITLINK_MODE, b.encode()),
    }
    o["bad_pin"] = commit(bad_pin, b, "bad pin")
    plumb("update-ref", "refs/orch/acceptance/C00009", o["bad_pin"])
    return o


def build_ops(o: dict[str, str]) -> list[dict[str, Any]]:
    ops: list[dict[str, Any]] = []

    def op(kind: str, **args: Any) -> int:
        ops.append({"op": kind, "args": args})
        return len(ops) - 1

    acc = ["tests/acc/**"]

    def p(
        card: str = "C00001",
        base: str = o["B"],
        result: str = o["good"],
        paths: Any = acc,
        kind: str = "pin",
        held: bool = False,
    ) -> int:
        return op(kind, card=card, base=base, result=result, paths=paths, held=held)

    first = p()
    p()  # the same pin again: a no-op
    p(result=o["good2"])  # another content: PinExists
    p(base=o["B2"])  # another base: PinExists
    p(kind="preview", card="C00002", result=o["good2"])
    op("load", card="C00002", paths=acc, hashes=[])  # previewed only: no ref
    second = p(card="C00002", result=o["good2"], held=True)
    p(card="C00003", base=o["B2"], result=o["keep_old"])
    p(card="C00004", result=o["exec"])
    p(card="C00004", result=o["exec"], kind="preview", held=True)
    e2e = p(card="C00005", result=o["e2e"], paths=["e2e/**"])
    narrow_e2e = p(card="C00006", result=o["e2e"], paths=["e2e/test_flow.py"])
    # refusals
    for result in ("link", "glink", "two_odd", "none"):
        p(card="C00007", result=o[result])
        p(card="C00007", result=o[result], kind="preview")
    p(card="C00007", paths=[])
    p(card="C1", paths=[])
    p(card="M00001")
    p(card="C00000")
    p(card="C0001")
    p(card="C00007", paths=["/abs/**"])
    p(card="C00007", paths=["tests/[acc/**"])
    p(card="C00007", base="nope")
    p(card="C00007", base=o["B_tree"])
    p(card="C00007", result="0" * 40)
    p(card="C00007", paths=["docs/**"])
    p(card="C00007\n")
    p(card="C00007\n", kind="preview")
    # load_pin
    for k in (first, second, e2e):
        op("load", card={"card_of": k}, paths={"paths_of": k}, hashes={"hashes_of": k})
    op("load", card={"card_of": first}, paths=["tests/acc/test_a.py"], hashes={"hashes_of": first})
    op("load", card={"card_of": first}, paths=acc, hashes=[["tests/acc/test_a.py", "0" * 64]])
    op("load", card={"card_of": first}, paths=acc, hashes=[["tests/acc/gone.py", "0" * 64]])
    op("load", card={"card_of": first}, paths=["tests/acc/test_a.py"], hashes=[])
    op("load", card="C00009", paths=acc, hashes=[["tests/acc/test_a.py", "0" * 64]])
    op("load", card="C00009", paths=["tests/acc/sub"], hashes=[])
    op("load", card="C00009", paths=["tests/acc/extra.py"], hashes=[])
    op("load", card="C00008", paths=acc, hashes=[])
    op("load", card="C00008", paths=[], hashes=[])
    op("load", card="X", paths=acc, hashes=[])
    op("load", card={"card_of": first}, paths=["/x"], hashes=[])
    # build_start_tree
    op("start", base=o["B"], pins=[], held=False)
    op("start", base=o["B2"], pins=[{"of": first}], held=False)
    op("start", base=o["B"], pins=[{"of": first}, {"of": e2e}], held=False)
    op("start", base=o["B"], pins=[{"of": e2e}, {"of": narrow_e2e}], held=True)
    op("start", base=o["B"], pins=[{"of": first}, {"of": second}], held=False)  # overlapping
    op("start", base=o["B"], pins=[{"of": second}, {"of": first}], held=False)
    op("start", base=o["B"], pins=[{"of": first, "narrow": ["tests/acc/test_a.py"]}], held=False)
    op("start", base=o["B"], pins=[{"of": first, "hashes": [["tests/acc/test_a.py", "1" * 64]]}], held=False)
    op("start", base=o["B"], pins=[{"of": first, "hashes": []}], held=False)
    op("start", base="nope", pins=[{"of": first}], held=False)
    # verify_hashes
    good_hashes = {"hashes_of": first}
    for t, paths in (
        (o["good"], None),
        (o["good"], acc),
        (o["link"], acc),
        (o["glink"], acc),
        (o["glink"], None),
        (o["B_tree"], acc),
        (o["B_tree"], None),
        (o["good2"], ["tests/acc/helper.py"]),
    ):
        op("verify", tree=t, hashes=good_hashes, paths=paths)
    op("verify", tree=o["good"], hashes=[], paths=None)
    op("verify", tree=o["good"], hashes=[], paths=acc)
    op("verify", tree=o["good"], hashes=[], paths=[])
    op("verify", tree="nope", hashes=[], paths=acc)
    return ops


class Upstream(Exception):
    """The operation names a pin that was not made."""


def show(v: Any) -> Any:
    if isinstance(v, acceptance.Pin):
        return {
            "card_id": v.card_id,
            "ref": v.ref,
            "commit": v.commit,
            "tree": v.tree,
            "paths": list(v.paths),
            "file_hashes": [list(x) for x in v.hashes_record],
        }
    return v


def main() -> None:
    o = build_template()
    SIDE.mkdir()
    (SIDE / "gitconfig").write_text("")
    shutil.copytree(TEMPLATE, SIDE / "canon.git", symlinks=True)
    git = gitops.Git(SIDE / "gitconfig")
    canonical = gitops.Canonical(git, SIDE / "canon.git")
    ops = build_ops(o)
    made: dict[int, acceptance.Pin] = {}

    def made_pin(k: int) -> acceptance.Pin:
        if k not in made:
            raise Upstream
        return made[k]

    def value(v: Any, key: str) -> Any:
        if isinstance(v, dict):
            pinned = made_pin(v[key])
            return {
                "card_of": pinned.card_id,
                "paths_of": list(pinned.paths),
                "hashes_of": pinned.file_hashes,
            }[key]
        return v

    def hashes(v: Any) -> dict[str, str]:
        return dict(value(v, "hashes_of")) if isinstance(v, dict) else {a: b for a, b in v}

    def pin_arg(x: dict[str, Any]) -> acceptance.Pin:
        pinned = made_pin(x["of"])
        if x.get("narrow") is not None:
            pinned = acceptance.narrow(pinned, x["narrow"])
        if x.get("hashes") is not None:
            pinned = acceptance.Pin(
                card_id=pinned.card_id,
                ref=pinned.ref,
                commit=pinned.commit,
                tree=pinned.tree,
                paths=pinned.paths,
                file_hashes={a: b for a, b in x["hashes"]},
            )
        return pinned

    for i, x in enumerate(ops):
        a = x["args"]
        try:
            match x["op"]:
                case "pin" | "preview":
                    fn = acceptance.pin if x["op"] == "pin" else acceptance.preview_pin

                    def call(held: bool, fn: Any = fn, a: dict[str, Any] = a) -> Any:
                        return fn(
                            canonical,
                            card_id=a["card"],
                            base_commit=a["base"],
                            test_result_tree=a["result"],
                            acceptance_paths=a["paths"],
                            lock_held=held,
                        )

                    if a["held"]:
                        with canonical.lock():
                            got: Any = call(True)
                    else:
                        got = call(False)
                    made[i] = got
                case "load":
                    got = acceptance.load_pin(
                        canonical,
                        card_id=value(a["card"], "card_of"),
                        acceptance_paths=value(a["paths"], "paths_of"),
                        file_hashes=hashes(a["hashes"]),
                    )
                case "start":
                    pins = [pin_arg(p) for p in a["pins"]]
                    if a["held"]:
                        with canonical.lock():
                            got = acceptance.build_start_tree(
                                canonical, base_commit=a["base"], pins=pins, lock_held=True
                            )
                    else:
                        got = acceptance.build_start_tree(canonical, base_commit=a["base"], pins=pins)
                case "verify":
                    got = acceptance.verify_hashes(
                        canonical, a["tree"], hashes(a["hashes"]), acceptance_paths=a["paths"]
                    )
                case other:
                    raise AssertionError(other)
            want = show(got)
        except Upstream:
            want = {"skip": True}
        except gitops.GitError as e:
            want = {"err": type(e).__name__, "msg": str(e).replace(str(SIDE), "<S>")}
        except acceptance.PinError as e:
            want = {"err": type(e).__name__, "msg": str(e)}
        except ValueError as e:
            want = {"err": "ValueError", "msg": str(e).replace(str(SIDE), "<S>")}
        x["want"] = want
    json.dump({"objects": o, "ops": ops}, sys.stdout)


main()
