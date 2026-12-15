"""Python side of the merge-candidate parity test (crates/orch-engine/tests/candidate_parity.rs).

Builds a bare repository with plumbing (fixed dates and names) holding a base commit B,
the start and result trees of a build attempt, and several "main" branches that moved
from B in different ways. It copies that repository to its own side, runs a list of
``orch.mergeq`` candidate operations (``build_candidate``, ``build_e2e_candidate``,
``with_verdict``, ``verdict_patch_id``, ``predict_conflicts``) and prints each with the
reference's answer. The Rust test copies the same repository, runs the same list and
compares.

Layout under <root>: ``template.git`` (shared, only copied), ``py/canon.git`` (this side).
A candidate argument ``{"cand": k}`` is the candidate operation ``k`` built; a
``{"commit_of": k}`` argument is that candidate's commit. A ``fuzzy`` operation's commit
carries the time of the run and is only checked to be an object id.

Usage: python3 -I candidate_driver.py <repository>/src <root>
"""

from __future__ import annotations

import hashlib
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

from orch import gitops, mergeq  # noqa: E402
from orch.model import Acceptance, Card, CardKind, CardSpec, CardState  # noqa: E402

ROOT = Path(sys.argv[2]).absolute()
TEMPLATE = ROOT / "template.git"
SIDE = ROOT / "py"
NOW = 1700000500

# ---------------------------------------------------------------------------
# The template repository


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


APP = "".join(f"line {i}\n" for i in range(30))
BASE: Files = {
    "README.md": f("# Project\n"),
    "src/app.py": f(APP),
    "src/util.py": f("def util():\n    return 1\n"),
    "bin/run.sh": f("#!/bin/sh\necho run\n", "100755"),
    "docs/context.md": f("context\n"),
    "auth/login.py": f("def login():\n    pass\n"),
    "pyproject.toml": f(
        '[project]\nname = "p"\nversion = "1"\n\n[tool.pytest.ini_options]\naddopts = "-q"\n'
    ),
    "package.json": f('{"name": "p", "jest": {"verbose": true}}\n'),
    "tests/acc/test_b.py": f("def test_b():\n    assert True\n"),
    "e2e/test_flow.py": f("old flow\n"),
}


def changed(files: Files, **edits: tuple[str, bytes] | None) -> Files:
    out = dict(files)
    for k, v in edits.items():
        path = k.replace("__", "/").replace("_DOT_", ".")
        if v is None:
            out.pop(path, None)
        else:
            out[path] = v
    return out


def build_template() -> dict[str, str]:
    subprocess.run(
        ["git", "init", "-q", "--bare", "--template=", "--initial-branch=main", str(TEMPLATE)],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "GIT_CONFIG_NOSYSTEM": "1", "HOME": str(ROOT)},
        check=True,
    )
    o: dict[str, str] = {}
    b = commit(BASE, None, "base")
    o["B"] = b
    pinned = {
        **BASE,
        "tests/acc/test_a.py": f("def test_a():\n    assert app() == 2\n"),
        "tests/acc/helper.py": f("HELP = 1\n"),
    }
    o["start"] = tree(pinned)
    app2 = APP.replace("line 3\n", "line 3 changed\n")
    work = {**pinned, "src/app.py": f(app2), "src/new.py": f("NEW = 1\n")}
    o["result"] = tree(work)
    # The worker also edits its own acceptance test and the other card's: neither may land.
    o["result_edits_tests"] = tree(
        {
            **work,
            "tests/acc/test_a.py": f("def test_a():\n    pass\n"),
            "tests/acc/test_b.py": f("def test_b():\n    pass\n"),
        }
    )
    o["result_auth"] = tree({**work, "auth/login.py": f("def login():\n    return 1\n")})
    o["result_same"] = o["start"]
    o["result_mode"] = tree({**pinned, "bin/run.sh": ("100644", BASE["bin/run.sh"][1])})
    o["chore_result"] = tree({**BASE, "src/util.py": f("def util():\n    return 2\n")})
    o["start_plain"] = tree(BASE)
    o["other_result"] = tree({**BASE, "src/app.py": f(APP.replace("line 20\n", "line 20 x\n"))})
    o["third_result"] = tree({**BASE, "README.md": f("# Other\n")})

    refs: dict[str, Files] = {
        "at_b": BASE,
        "main": {**BASE, "README.md": f("# Project moved\n")},
        "ctx": {**BASE, "docs/context.md": f("context changed\n")},
        "auth": {**BASE, "auth/login.py": f("def login():\n    raise\n")},
        "pyp": changed(
            BASE,
            pyproject_DOT_toml=f(
                '[project]\nname = "p"\nversion = "1"\n\n[tool.pytest.ini_options]\naddopts = "-x"\n'
            ),
        ),
        "pyv": changed(
            BASE,
            pyproject_DOT_toml=f(
                '[project]\nname = "p"\nversion = "2"\n\n[tool.pytest.ini_options]\naddopts = "-q"\n'
            ),
        ),
        "pkg": changed(BASE, package_DOT_json=f('{"name": "p", "jest": {"verbose": false}}\n')),
        "pkgname": changed(BASE, package_DOT_json=f('{"name": "q", "jest": {"verbose": true}}\n')),
        "clash": {**BASE, "src/app.py": f(APP.replace("line 3\n", "line 3 main\n"))},
        "accedit": {**BASE, "tests/acc/test_a.py": f("def test_a():\n    assert False\n")},
        "accb": {**BASE, "tests/acc/test_b.py": f("def test_b():\n    assert 1\n")},
        "pyglink": {**BASE, "pyproject.toml": (gitops.GITLINK_MODE, b"2" * 40)},
        "delb": changed(BASE, tests__acc__test_b_DOT_py=None),
        "e2eedit": {**BASE, "e2e/test_flow.py": f("main flow\n")},
        "has_all": {**pinned, "src/app.py": f(app2), "src/new.py": f("NEW = 1\n")},
    }
    for name, files in refs.items():
        c = commit(files, b, name)
        o[f"ref:{name}"] = c
        plumb("update-ref", f"refs/heads/{name}", c)
    # A later main on top of "main", for a PASS judged fresh there.
    m2 = commit({**refs["main"], "docs/context.md": f("context later\n")}, o["ref:main"], "m2")
    plumb("update-ref", "refs/heads/m2", m2)
    o["ref:m2"] = m2
    # An unrelated commit whose parent is B, and one on top of it (off main).
    o["on_b"] = commit({**BASE, "README.md": f("# side\n")}, b, "side")
    o["off_main"] = commit({**BASE, "README.md": f("# side 2\n")}, o["on_b"], "side 2")
    # A pyproject.toml longer than the text limit whose test tables change past the limit.
    limit = gitops.DEFAULT_TEXT_LIMIT
    head = '[project]\nname = "p"\n'
    pad = "#" * (limit - len(head) - 1) + "\n"
    big = head + pad
    assert len(big.encode()) == limit
    big_base = {**BASE, "pyproject.toml": f(big + '[tool.pytest.ini_options]\naddopts = "-q"\n')}
    o["B2"] = commit(big_base, None, "big base")
    plumb("update-ref", "refs/heads/bigmain", o["B2"])
    o["start_big"] = tree(big_base)
    o["result_big"] = tree(
        {**big_base, "pyproject.toml": f(big + '[tool.pytest.ini_options]\naddopts = "-x"\n')}
    )
    # The end-to-end pin: a commit holding the goal's acceptance files.
    pin_files = {**BASE, "e2e/test_flow.py": f("new flow\n"), "e2e/data.json": f("{}\n"), "x.txt": f("x\n")}
    o["pin"] = commit(pin_files, b, "pin")
    o["pin_flow_sha"] = hashlib.sha256(b"new flow\n").hexdigest()
    o["pin_data_sha"] = hashlib.sha256(b"{}\n").hexdigest()
    return o


# ---------------------------------------------------------------------------
# The operations


def card(
    cid: str = "C00001",
    kind: str = "build",
    title: str = "Add the thing",
    e2e: bool = False,
    acc: list[str] | None = None,
    context: list[str] | None = None,
    ref: str | None = None,
    hashes: list[list[str]] | None = None,
) -> dict[str, Any]:
    return {
        "id": cid,
        "kind": kind,
        "title": title,
        "e2e": e2e,
        "acc": acc,
        "context": context or [],
        "ref": ref,
        "hashes": hashes or [],
    }


def build_ops(o: dict[str, str]) -> list[dict[str, Any]]:
    ops: list[dict[str, Any]] = []

    def op(kind: str, fuzzy: bool = False, **args: Any) -> int:
        extra: dict[str, Any] = {}
        if fuzzy:
            extra["fuzzy"] = True
        ops.append({"op": kind, "args": args, **extra})
        return len(ops) - 1

    acc = ["tests/acc/**"]
    own = ["tests/acc/test_a.py", "tests/acc/helper.py"]
    build = card(acc=["tests/acc/test_a.py"])

    def b(
        c: dict[str, Any] = build,
        main: str = "main",
        result: str = "result",
        start: str = "start",
        globs: list[str] | None = acc,
        own_globs: list[str] | None = own,
        **kw: Any,
    ) -> int:
        args = {
            "card": c,
            "base": o["B"],
            "start": o.get(start, start),
            "result": o.get(result, result),
            "globs": globs,
            "own": own_globs,
            "main_ref": f"refs/heads/{main}",
            "verdict": "V3",
            "attempt": "A7",
            "now": NOW,
            "judged": None,
        }
        args.update(kw)
        return op("build", fuzzy=args["now"] is None, **args)

    first = b()
    b(main="at_b")
    b(own_globs=None)
    b(globs=["tests/acc/test_a.py", "tests/acc/helper.py"], own_globs=None)
    b(result="result_edits_tests")
    b(result="result_edits_tests", own_globs=None)
    b(main="ctx", c=card(acc=["tests/acc/test_a.py"], context=["docs/**"]))
    b(main="ctx", c=card(acc=["tests/acc/test_a.py"], context=["src/**"]))
    for m in ("auth", "pyp", "pyv", "pkg", "pkgname", "clash", "accedit", "accb", "has_all", "pyglink"):
        b(main=m)
    b(main="delb", own_globs=[*own, "tests/acc/test_b.py"])
    b(main="delb")
    b(
        c=card(kind="chore", title="Tidy"),
        base=o["B2"],
        main="bigmain",
        start="start_big",
        result="result_big",
        globs=[],
        own_globs=None,
    )
    b(result="result_auth")
    b(result="result_same")
    b(result="result_mode")
    b(result="result_same", main="has_all")
    # chore and plan cards: no acceptance globs
    chore = card(kind="chore", title="Tidy")
    b(c=chore, start="start_plain", result="chore_result", globs=[], own_globs=None)
    b(c=card(kind="plan", title="Plan"), start="start_plain", result="chore_result", globs=[], own_globs=None)
    b(c=chore, start="start_plain", result="start_plain", globs=[], own_globs=None)
    b(
        c=chore,
        start="start_plain",
        result="chore_result",
        globs=[],
        own_globs=None,
        verdict=None,
        attempt=None,
    )
    # titles
    for title in (
        "",
        "  spaced\t\ttitle \n second line  ",
        "Fix <b>bold</b> & co",
        "x" * 80,
        "x" * 70 + " y" * 10,
        ("word " * 14) + "end of the long title",
        "a\x00b\x1b[31mred\x1b[0m\x7fz",
        "token sk-ant-abcdefghijklmnopqrstuvwxyz0123456789 here",
        # Unicode titles: Korean, NFKC forms, format and private-use characters, Unicode
        # spaces and separators, and a cut counted in characters.
        "Korean 제목",
        "한글 제목 <태그> & 끝",
        "\uff26\uff35\uff2c\uff2c\u3000\uff57ide \u2460 \ufb01",
        "a\u200bb\u202ec\ufeffd\ue000e",
        "one\u2028two\u2029three\u1680four\u00a0five",
        "\u1112\u1161\u11ab cafe\u0301",
        "가" * 80,
        "가나 " * 30,
    ):
        b(
            c=chore,
            start="start_plain",
            result="chore_result",
            globs=[],
            own_globs=None,
            card=card(kind="chore", title=title),
        )
    # refusals
    b(c=card(kind="test", e2e=True, acc=["e2e/**"]))
    b(c=card(kind="test", acc=["tests/acc/**"]))
    b(c=build, globs=[], own_globs=None)
    b(c=chore, start="start_plain", result="chore_result", globs=["tests/**"], own_globs=None)
    b(own_globs=["tests/other.py"])
    b(own_globs=["tests/acc/*.py"])
    b(own_globs=["docs/**"])
    b(globs=["tests/acc/*.py"], own_globs=["tests/acc/?.py"])
    b(globs=["tests/acc/*.py"], own_globs=["tests/acc/test_?.py"])
    b(globs=["tests/acc/**"], own_globs=["tests/acc/test_?.py"])
    b(c=card(cid="C1", acc=["x"]))
    b(c=card(cid="C00001\n", acc=["x"]))
    b(verdict="V0")
    b(attempt="X7")
    b(verdict="V12\n")
    b(globs=["/abs/**"], own_globs=None)
    b(own_globs=["tests/acc/test_a.py", "../x"])
    b(main="nope")
    b(base="0" * 40)
    b(start="not-a-tree")
    b(base="HEAD~1:bad")
    b(now=None)
    # a PASS judged fresh on a later main
    b(main="m2", judged={"commit_of": first})
    b(main="m2", judged="not-hex")
    b(main="m2", judged=o["on_b"])
    b(main="m2", judged="f" * 40)
    b(main="m2", judged=o["off_main"])
    b(main="main", judged={"commit_of": first})

    # end-to-end cards
    e2e = card(cid="C00009", kind="test", title="Goal flow", e2e=True, acc=["e2e/**"], ref=o["pin"])

    def e(c: dict[str, Any] = e2e, main: str = "main", **kw: Any) -> int:
        args = {
            "card": c,
            "base": o["B"],
            "pin": None,
            "globs": None,
            "main_ref": f"refs/heads/{main}",
            "verdict": None,
            "attempt": "A2",
            "now": NOW,
        }
        args.update(kw)
        return op("e2e", **args)

    e()
    e(main="at_b")
    e(globs=["e2e/test_flow.py"])
    e(pin=o["pin"], c=card(cid="C00009", kind="test", e2e=True, acc=["e2e/**"]))
    good = [["e2e/test_flow.py", o["pin_flow_sha"]], ["e2e/data.json", o["pin_data_sha"]], ["other", "zz"]]
    e(c=card(cid="C00009", kind="test", e2e=True, acc=["e2e/**"], ref=o["pin"], hashes=good))
    e(c=card(cid="C00009", kind="test", e2e=True, acc=["e2e/**"], ref=o["pin"], hashes=good[:1]))
    e(
        c=card(
            cid="C00009",
            kind="test",
            e2e=True,
            acc=["e2e/**"],
            ref=o["pin"],
            hashes=[["e2e/test_flow.py", "0"]],
        )
    )
    e(c=card(cid="C00009", kind="test", e2e=True, acc=["e2e/**"]))
    e(c=card(cid="C00009", kind="test", e2e=True, acc=["e2e/**"], ref=""), pin="")
    e(c=build)
    e(c=card(cid="C00009", kind="test", e2e=True, acc=None, ref=o["pin"]))
    e(c=card(cid="C00009", kind="test", e2e=True, acc=["e2e/**"], ref=o["pin"]), globs=[])
    e(main="accedit")
    e(c=card(cid="C00009", kind="test", e2e=True, acc=["e2e/**"], ref="0" * 40))
    e(main="e2eedit")
    e(verdict="A1")
    e(globs=["e2e/[x]"])

    # with_verdict
    op("with_verdict", cand={"cand": first}, verdict="V44", now=NOW + 5)
    op("with_verdict", cand={"cand": first}, verdict="C00001", now=NOW)
    empty = b(result="result_same")
    op("with_verdict", cand={"cand": empty}, verdict="V44", now=NOW)
    conflict = b(main="clash")
    op("with_verdict", cand={"cand": conflict}, verdict="V44", now=NOW)

    # verdict-time patch-id
    for start, result, globs in (
        ("start", "result", acc),
        ("start", "result_edits_tests", acc),
        ("start", "result_edits_tests", []),
        ("start", "result_same", acc),
        ("start", "result_mode", acc),
        ("start_plain", "chore_result", []),
        ("start", "result", ["/bad"]),
    ):
        op("verdict_pid", start=o[start], result=o[result], globs=globs, lock=True)
    op("verdict_pid", start=o["start"], result=o["result"], globs=acc, lock=False)

    # predicted conflicts
    op(
        "predict",
        changes=[
            ["C00001", o["start_plain"], o["result"]],
            ["C00002", o["start_plain"], o["other_result"]],
            ["C00003", o["start_plain"], o["third_result"]],
            ["C00004", o["start_plain"], o["chore_result"]],
            ["C00005", o["start_plain"], o["start_plain"]],
        ],
    )
    op("predict", changes=[])
    op("predict", changes=[["C00001", o["start_plain"], "nope"]])
    return ops


# ---------------------------------------------------------------------------
# Running


def make_card(c: dict[str, Any]) -> Card:
    spec = CardSpec(
        slug="s",
        kind=CardKind(c["kind"]),
        title=c["title"],
        instructions="do it",
        acceptance=None
        if c["acc"] is None
        else Acceptance(card="C00002", paths=tuple(c["acc"]), test_ids=()),
        context_files=tuple(c["context"]),
        end_to_end=c["e2e"],
    )
    return Card(
        id=c["id"],
        goal_id="G1",
        repo_id="R1",
        lineage_id="L1",
        spec=spec,
        state=CardState.QUEUED,
        acceptance_ref=c["ref"],
        acceptance_hashes=tuple((p, h) for p, h in c["hashes"]),
    )


def show(v: Any) -> Any:
    if isinstance(v, mergeq.Candidate):
        return {
            "card_id": v.card_id,
            "end_to_end": v.end_to_end,
            "main_ref": v.main_ref,
            "main_old": v.main_old,
            "base_commit": v.base_commit,
            "tree": v.tree,
            "commit": v.commit,
            "conflicts": list(v.conflicts),
            "patch_id": v.patch_id,
            "diff_sha256": v.diff_sha256,
            "content_id": v.content_id,
            "touched_context": v.touched_context,
            "context_hits": list(v.context_hits),
            "touched_sensitive": v.touched_sensitive,
            "sensitive_hits": list(v.sensitive_hits),
            "card_sensitive": v.card_sensitive,
            "subject": v.subject,
            "verdict_id": v.verdict_id,
            "attempt_id": v.attempt_id,
            "judged_head": v.judged_head,
            "in_main": v.in_main,
            "ok": v.ok,
            "empty": v.empty,
        }
    if isinstance(v, tuple):
        return list(v)
    return v


class Upstream(Exception):
    """The operation names one that failed."""


def main() -> None:
    o = build_template()
    SIDE.mkdir()
    (SIDE / "gitconfig").write_text("")
    shutil.copytree(TEMPLATE, SIDE / "canon.git", symlinks=True)
    git = gitops.Git(SIDE / "gitconfig")
    canonical = gitops.Canonical(git, SIDE / "canon.git")
    ops = build_ops(o)
    built: dict[int, mergeq.Candidate] = {}

    def cand(ref: Any) -> mergeq.Candidate:
        if ref["cand"] not in built:
            raise Upstream
        return built[ref["cand"]]

    for i, x in enumerate(ops):
        a = x["args"]
        try:
            match x["op"]:
                case "build":
                    judged = a["judged"]
                    if isinstance(judged, dict):
                        judged = cand({"cand": judged["commit_of"]}).commit
                    got: Any = mergeq.build_candidate(
                        canonical,
                        card=make_card(a["card"]),
                        base_commit=a["base"],
                        start_tree=a["start"],
                        result_tree=a["result"],
                        acceptance_globs=a["globs"],
                        own_globs=a["own"],
                        judged_head=judged,
                        main_ref=a["main_ref"],
                        verdict_id=a["verdict"],
                        attempt_id=a["attempt"],
                        now=a["now"],
                    )
                    built[i] = got
                case "e2e":
                    got = mergeq.build_e2e_candidate(
                        canonical,
                        card=make_card(a["card"]),
                        base_commit=a["base"],
                        acceptance_commit=a["pin"],
                        acceptance_globs=a["globs"],
                        main_ref=a["main_ref"],
                        verdict_id=a["verdict"],
                        attempt_id=a["attempt"],
                        now=a["now"],
                    )
                case "with_verdict":
                    got = mergeq.with_verdict(
                        canonical, cand(a["cand"]), verdict_id=a["verdict"], now=a["now"]
                    )
                case "verdict_pid":
                    if a["lock"]:
                        got = mergeq.verdict_patch_id(
                            canonical,
                            start_tree=a["start"],
                            result_tree=a["result"],
                            acceptance_globs=a["globs"],
                        )
                    else:
                        with canonical.lock():
                            got = mergeq.verdict_patch_id(
                                canonical,
                                start_tree=a["start"],
                                result_tree=a["result"],
                                acceptance_globs=a["globs"],
                                lock=False,
                            )
                case "predict":
                    got = mergeq.predict_conflicts(canonical, {cid: (s, r) for cid, s, r in a["changes"]})
                case other:
                    raise AssertionError(other)
            want = show(got)
        except Upstream:
            want = {"skip": True}
        except gitops.GitError as e:
            want = {"err": type(e).__name__, "msg": str(e).replace(str(SIDE), "<S>")}
        except ValueError as e:
            want = {"err": "ValueError", "msg": str(e).replace(str(SIDE), "<S>")}
        x["want"] = want
    json.dump({"objects": o, "ops": ops}, sys.stdout)


main()
