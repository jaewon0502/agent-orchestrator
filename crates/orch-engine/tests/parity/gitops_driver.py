"""Python side of the git runner parity test (crates/orch-engine/tests/gitops_parity.rs).

Builds seeded inputs and prints, as JSON, each with the frozen reference's answer:
- the argument checks of ``orch.gitops`` (object ids, revisions, ref names, attempt ids,
  tree paths, commit identities) and ``parse_git_version``;
- ``content_id`` on made-up diffs, ``_display_args``, ``str(GitError)`` and ``format(x, "g")``;
- ``Git`` itself, run against a fake git (a shell script that prints its argv and
  environment, fails, or hangs) and against the real git for ``patch_id``.

Bytes travel as hex. Paths under the scratch directory are written ``<T>``, so the Rust
side can build the same layout in its own directory.

Usage: python3 -I gitops_driver.py <repository>/src
"""

from __future__ import annotations

import json
import os
import random
import shutil
import sys
import tempfile
from pathlib import Path

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import gitops  # noqa: E402

rng = random.Random(20261219)

#: The fake git. ``version`` prints the version named by its own file name (a file named
#: ``git-2.37.9`` is git 2.37.9, ``git-junk`` prints no version); ``fail`` exits 3 with
#: stderr; ``hang`` starts a sleeping child and waits; anything else prints argv and the
#: sorted environment.
FAKE_GIT = r"""#!/bin/sh
for a in "$@"; do
  case "$a" in
    version)
      v=${0##*/git-}
      if [ "$v" = junk ]; then echo "no version here"; else echo "git version $v"; fi
      exit 0 ;;
    fail)
      printf 'bad thing\n  second line  \n' >&2
      exit 3 ;;
    hang)
      sleep 30 &
      echo $! > "$HANG_PID"
      wait
      exit 0 ;;
  esac
done
printf 'ARG %s\n' "$@"
/usr/bin/env | LC_ALL=C /usr/bin/sort | /usr/bin/sed "s/^/ENV /"
"""

RUN_CASES = [
    {"args": ["status"], "git_dir": None, "work_tree": None, "index_file": None, "config": [], "env": []},
    {
        "args": ["log", "--oneline", "x y"],
        "git_dir": "canon.git",
        "work_tree": "wt/./sub",
        "index_file": "idx/../idx2",
        "config": ["core.bare=true", "x.y=1"],
        "env": [["GIT_AUTHOR_NAME", "n"], ["PATH", "/over"]],
    },
    {"args": [], "git_dir": "a//b", "work_tree": None, "index_file": "i", "config": [], "env": []},
]


def h(b: bytes) -> str:
    return b.hex()


def mixed(pool: list[str], lo: int, hi: int) -> str:
    return "".join(rng.choice(pool) for _ in range(rng.randint(lo, hi)))


CHARS = [
    "a",
    "Z",
    "0",
    "9",
    "-",
    "_",
    ".",
    "/",
    "refs/",
    "refs/heads/",
    "..",
    "@{",
    "@",
    "{",
    "~",
    "^",
    ":",
    "?",
    "*",
    "[",
    "\\",
    " ",
    "\t",
    "\n",
    "\x7f",
    "\x00",
    "\x1c",
    "\x1f",
    ".lock",
    "lock",
    "\u00e9",
    "\u00a0",
    "\u0085",
    "\u1680",
    "\u180e",
    "\u2000",
    "\u200b",
    "\u2028",
    "\u202f",
    "\u3000",
    "\ufeff",
    ".git",
    ".GIT",
    ".Git",
    "git",
    "\u0130",
    "\u017f",
    "\u212a",
    "x",
]
HEX = "0123456789abcdefABCDEFg"
ID_CHARS = ["a", "Z", "0", " ", ".", "_", "-", "+", "@", "\n", "\u00e9", "\t", "x"]
VER_PARTS = [
    "git version ",
    "git version",
    "git  version ",
    "Git version ",
    "2",
    "38",
    "0",
    "1",
    "40",
    "999",
    "007",
    ".",
    "..",
    "-rc1",
    " ",
    "\n",
    "x",
    "\u0663",
    "(Apple Git-146)",
    "windows.1",
]
DIFF_LINES = [
    "diff --git a/x b/x",
    "diff --git a/y b/y",
    "diff --gitx",
    "index 1a2b..3c4d 100644",
    "index 1a2b..3c4d",
    "index 1a2b",
    "index ..",
    "index ab..cd..ef 100755",
    "index ",
    "indexx",
    "@@ -1,2 +1,3 @@ def f():",
    "@@ -5 +5 @@",
    "@@@ -1 -1 +1 @@@",
    "@",
    "--- a/x",
    "+++ b/x",
    "+added",
    "-removed",
    " context",
    "\\ No newline at end of file",
    "GIT binary patch",
    "literal 5",
    "zcmV",
    "Binary files a/x and b/x differ",
    "Binary files",
    "new file mode 100644",
    "",
    "\r",
    "+tab\there",
    "  ",
    "\u00e9",
    "\xff",
]


def rev_like() -> str:
    return mixed(CHARS, 0, 6)


def oid_like() -> str:
    n = rng.choice([0, 1, 39, 40, 41, 63, 64, 65])
    s = "".join(rng.choice(HEX[:16]) for _ in range(n))
    if s and rng.random() < 0.3:
        i = rng.randrange(len(s))
        s = s[:i] + rng.choice(HEX + "\n ") + s[i + 1 :]
    return s


def ref_like() -> str:
    base = rng.choice(["refs/heads/", "refs/orch/wip/", "refs/", "ref/", ""])
    return base + mixed(CHARS, 0, 5)


def ok(fn, value):
    try:
        out = fn(value)
    except ValueError:
        return None
    except gitops.SnapshotError:
        return None
    return out


checks = []
for _ in range(3000):
    kind = rng.choice(["oid", "rev", "ref", "attempt", "tree"])
    value = {
        "oid": oid_like,
        "rev": rev_like,
        "ref": ref_like,
        "attempt": lambda: mixed(CHARS[:8] + ["a"] * 6, 0, 70),
        "tree": lambda: mixed(CHARS, 0, 6),
    }[kind]()
    fn = {
        "oid": gitops._check_oid,
        "rev": gitops._check_rev,
        "ref": gitops._check_ref,
        "attempt": gitops._check_attempt_id,
        "tree": gitops._tree_path_parts,
    }[kind]
    checks.append({"kind": kind, "value": value, "out": ok(fn, value)})

identities = []
for _ in range(800):
    name = mixed(ID_CHARS, 0, 3) if rng.random() < 0.5 else mixed(ID_CHARS[:8], 60, 66)
    email = mixed(ID_CHARS, 0, 6) + rng.choice(["@", "", "@@"]) + mixed(ID_CHARS, 0, 6)
    try:
        gitops.CommitIdentity(name, email)
        good = True
    except ValueError:
        good = False
    identities.append({"name": name, "email": email, "ok": good})
identities.append({"name": "a" * 64, "email": "b@c", "ok": True})
identities.append({"name": "a" * 65, "email": "b@c", "ok": False})
identities.append({"name": "x", "email": "e" * 64 + "@" + "d" * 190, "ok": True})
identities.append({"name": "x", "email": "e" * 65 + "@d", "ok": False})
identities.append({"name": "x", "email": "e@" + "d" * 191, "ok": False})
for value in ["a" * 64, "a" * 65, "0" + "-" * 63, "_a", "-a"]:
    checks.append({"kind": "attempt", "value": value, "out": ok(gitops._check_attempt_id, value)})

versions = []
for raw in [
    b"git version 2.38",
    b"git version 2.38\n",
    b"git version 2.38.x",
    b"git version 2.",
    b"xgit version 10.1.2.3",
]:
    v = gitops.parse_git_version(raw)
    versions.append({"text": h(raw), "out": list(v) if v else None})
for _ in range(1500):
    raw = mixed(VER_PARTS, 1, 7).encode("utf-8")
    if rng.random() < 0.1:
        raw += bytes([rng.randrange(256)])
    v = gitops.parse_git_version(raw)
    versions.append({"text": h(raw), "out": list(v) if v else None})

content = []
for _ in range(3000):
    lines = [rng.choice(DIFF_LINES) for _ in range(rng.randint(0, 14))]
    text = "\n".join(lines)
    if rng.random() < 0.5:
        text += "\n"
    raw = text.encode("utf-8", "surrogateescape") if rng.random() < 0.8 else text.encode("latin-1", "replace")
    content.append({"diff": h(raw), "out": gitops.content_id(raw)})

display = []
for _ in range(400):
    argv = [
        rng.choice(["/usr/bin/git", "-c", "a=b", "status", "-c", "--git-dir=/x", "x y", ""])
        for _ in range(rng.randint(0, 8))
    ]
    display.append({"argv": argv, "out": gitops._display_args(argv)})

errors = []
for _ in range(400):
    argv = [
        rng.choice(["/usr/bin/git", "-c", "a=b", "status", "log", "\u00e9"]) for _ in range(rng.randint(1, 6))
    ]
    stderr = bytes(
        rng.choice(b" \n\t abcXYZ\xc3\xa9\xff\xe2\x82") for _ in range(rng.choice([0, 3, 40, 2100, 2500]))
    )
    note = rng.choice(["", "", "spawn failed", "timed out after 2s", "not a bare repository: /x"])
    rc = rng.choice([1, 2, 128, -1, -9, -15, 255])
    errors.append(
        {
            "argv": argv,
            "rc": rc,
            "stderr": h(stderr),
            "note": note,
            "out": str(gitops.GitError(argv, rc, stderr, note)),
        }
    )

floats = [
    0.0,
    0.5,
    1.0,
    2.0,
    30.0,
    60.0,
    120.0,
    900.0,
    0.25,
    1e-5,
    1e-4,
    0.0001234567,
    123456.0,
    999999.0,
    999999.5,
    1e6,
    1234567.0,
    1e16,
    3.14159265,
    2.5e-7,
    9.999995,
    100000.0,
    0.1,
    1.5,
]
for _ in range(600):
    floats.append(
        rng.choice(
            [
                rng.uniform(0, 10),
                rng.uniform(0, 1e7),
                10 ** rng.uniform(-8, 12),
                round(rng.uniform(0, 1000), rng.randint(0, 4)),
            ]
        )
    )
gfmt = [{"x": x, "out": format(x, "g")} for x in floats]

# -- the runner itself, against a fake git and the real one

tmp = Path(tempfile.mkdtemp(prefix="orch-gitops-parity-")).resolve()
os.chdir(tmp)


def masked(b: bytes) -> str:
    return b.decode("utf-8", "replace").replace(str(tmp), "<T>")


def fake(version: str) -> Path:
    p = tmp / "bin" / f"git-{version}"
    p.parent.mkdir(exist_ok=True)
    p.write_text(FAKE_GIT)
    p.chmod(0o755)
    return p


config = tmp / "gitconfig"
config.write_text("")
fake_path = "/usr/bin:/bin"
g = gitops.Git(config, binary=str(fake("2.45.1")), path=fake_path, timeout=5)
runs = []
for case in RUN_CASES:
    res = g.run(
        case["args"],
        git_dir=Path(case["git_dir"]) if case["git_dir"] else None,
        work_tree=Path(case["work_tree"]) if case["work_tree"] else None,
        index_file=Path(case["index_file"]) if case["index_file"] else None,
        config=case["config"],
        env=dict(case["env"]),
    )
    runs.append(
        {
            **case,
            "returncode": res.returncode,
            "stdout": masked(res.stdout),
            "argv": [masked(a.encode()) for a in res.argv],
        }
    )

failures = []
try:
    g.run(["fail"])
except gitops.GitError as e:
    failures.append({"args": ["fail"], "ok": [0], "str": masked(str(e).encode()), "rc": e.returncode})
res = g.run(["fail"], ok=(0, 3))
failures.append(
    {"args": ["fail"], "ok": [0, 3], "str": None, "rc": res.returncode, "stderr": masked(res.stderr)}
)
os.environ["HANG_PID"] = str(tmp / "hang.pid")
try:
    g.run(["hang"], timeout=0.5, env={"HANG_PID": str(tmp / "hang.pid")})
except gitops.GitTimeout as e:
    failures.append({"args": ["hang"], "ok": [0], "str": masked(str(e).encode()), "rc": e.returncode})

setup = []
for ver in ["2.37.9", "2.38.0", "1.99999.3", "junk"]:
    try:
        got = gitops.Git(config, binary=str(fake(ver)), path=fake_path)
        setup.append({"version": ver, "error": None, "got": list(got.version)})
    except gitops.GitVersionError as e:
        setup.append({"version": ver, "error": str(e), "got": None})
try:
    gitops.Git(config, binary=str(tmp / "bin" / "missing"), path=fake_path)
except gitops.GitVersionError as e:
    setup.append({"version": "missing", "error": str(e), "got": None})
try:
    gitops.Git(config, path=str(tmp / "nowhere"))
except gitops.GitVersionError as e:
    setup.append({"version": "nowhere", "error": str(e), "got": None})

real = shutil.which("git")
patch_ids = []
if real:
    rg = gitops.Git(config, binary=real, path=os.environ.get("PATH", fake_path))
    hunks = [
        b"diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n",
        b"diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -3 +3 @@\n-a\n+ b\n",
        b"diff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -1,2 +1,2 @@\n x\n-y\n+z\n",
        b"",
        b"not a diff\n",
    ]
    for _ in range(40):
        parts = rng.sample(hunks[:3], rng.randint(1, 3))
        patch_ids.append({"diff": h(b"".join(parts)), "out": rg.patch_id(b"".join(parts))})
    for d in hunks[3:]:
        patch_ids.append({"diff": h(d), "out": rg.patch_id(d)})

os.chdir("/")
shutil.rmtree(tmp)

json.dump(
    {
        "fake_git": FAKE_GIT,
        "fake_path": fake_path,
        "checks": checks,
        "identities": identities,
        "versions": versions,
        "content": content,
        "display": display,
        "errors": errors,
        "gfmt": gfmt,
        "runs": runs,
        "failures": failures,
        "setup": setup,
        "patch_ids": patch_ids,
        "real_git": real is not None,
        "consts": {
            "safe_config": list(gitops.SAFE_CONFIG),
            "min": list(gitops.MIN_GIT_VERSION),
            "merge_base": list(gitops.MERGE_BASE_OPTION_VERSION),
            "verbatim": list(gitops.PATCH_ID_VERBATIM_VERSION),
            "timeouts": [
                gitops.DEFAULT_TIMEOUT,
                gitops.SLOW_TIMEOUT,
                gitops.DEFAULT_LOCK_TIMEOUT,
                gitops.KILL_WAIT,
            ],
            "tail": gitops.STDERR_TAIL_CHARS,
            "prefixes": [
                gitops.SOURCE_PREFIX,
                gitops.WIP_PREFIX,
                gitops.IMPORT_PREFIX,
                gitops.BUNDLE_TMP_PREFIX,
            ],
            "namespaces": sorted(gitops.MANAGED_REF_NAMESPACES),
            "manager": [gitops.MANAGER_NAME, gitops.MANAGER_EMAIL, gitops.FIXED_DATE],
            "modes": [gitops.FILE_MODE, gitops.EXEC_MODE, gitops.SYMLINK_MODE, gitops.GITLINK_MODE],
            "scheme": gitops.CONTENT_ID_SCHEME,
        },
    },
    sys.stdout,
)
