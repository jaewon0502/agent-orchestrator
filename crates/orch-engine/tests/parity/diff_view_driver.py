"""Python side of the diff view parity test (crates/orch-engine/tests/diff_view_parity.rs).

Runs the frozen reference ``judge.render_diff`` on seeded random diffs and prints, as JSON,
each case (the diff in hex, the budget) with the reference's view. The diffs mix text files
of many sizes, binary patches, deleted files, quoted paths, tag look-alikes, invalid UTF-8,
and enough small files to fill the list of headers.

Usage: python3 -I diff_view_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import sys

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import judge  # noqa: E402

MARKER = "abcdef0123456789"
rng = random.Random(20261213)


def text_file(path: str, lines: int, width: int, deleted: bool) -> bytes:
    out = f"diff --git a/{path} b/{path}\n"
    if deleted:
        out += "deleted file mode 100644\n"
    out += f"--- a/{path}\n+++ b/{path}\n@@ -0,0 +1,{lines} @@\n"
    for i in range(lines):
        tail = "<é>" if i % 7 == 0 else ""
        out += "+" + "x" * rng.randint(0, width) + tail + "\n"
    return out.encode()


def binary_file(path: str) -> bytes:
    return (
        f"diff --git a/{path} b/{path}\nnew file mode 100644\nindex 0000000..1111111\n"
        "GIT binary patch\nliteral 5\nMcmZ?wbhEHbM\n\nliteral 0\nHcmV?d00001\n\n"
    ).encode()


def random_diff() -> bytes:
    out = b""
    for j in range(rng.randint(0, 6)):
        path = f"d{j}/f {j}.py" if j % 3 == 0 else f"f{j}.py"
        if rng.random() < 0.15:
            out += binary_file(path.replace(".py", ".png"))
        else:
            lines = rng.choice([1, 10, 300, 3000])
            out += text_file(path, lines, rng.choice([5, 60, 200]), rng.random() < 0.1)
    return out


cases: list[tuple[bytes, int]] = [
    (random_diff(), rng.choice([0, 1_500, 2_500, 20_000, 80_000])) for _ in range(60)
]
# Lines of a few bytes and budgets that are not round, so the cut lands on every line end.
for _ in range(40):
    fine = text_file("fine.py", 4_000, 3, False) + text_file("next.py", 5, 3, False)
    cases.append((fine, rng.randint(2_000, 12_000)))
# A file exactly one byte longer than twice the budget, and one byte shorter.
for width in (11, 12):
    one = text_file("edge.py", 300, 0, False)[: 4_000 + width]
    cases.append((one, (len(one) - 1) // 2))
    cases.append((one, len(one) // 2))
# Exactly DIFF_PARTIAL_MIN_BYTES left, and one byte less, before a file that does not fit.
plain = b"diff --git a/a.py b/a.py\n" + b"".join(b"+%d\n" % i for i in range(50))
plain_cost = sum(len(line) + len(judge._WRAP_PREFIX.encode()) + 1 for line in plain.split(b"\n")[:-1])
for left in (judge.DIFF_PARTIAL_MIN_BYTES, judge.DIFF_PARTIAL_MIN_BYTES - 1):
    cases.append((plain + text_file("big.py", 2_000, 40, False), plain_cost + left))


def header_only(name_len: int, i: int) -> bytes:
    path = f"{i:04d}".ljust(name_len, "p")
    return f"diff --git a/{path} b/{path}\n+x\n".encode()


# Headers that fill OMITTED_HEADERS_MAX_BYTES to the byte, then one more.
full = b"".join(header_only(14, i) for i in range(159)) + header_only(94, 159) + header_only(5, 160)
cases.append((full, 0))
# A long header that does not fit closes the list, so a short one after it stays out too.
closed = b"".join(header_only(14, i) for i in range(159)) + header_only(130, 159) + header_only(5, 160)
cases.append((closed, 0))
# Headers longer than _HEADER_MAX_CHARS, in ASCII and in two-byte characters.
cases.append((header_only(400, 1) + header_only(5, 2), 0))
cases.append((f"diff --git a/{'é' * 400} b/{'é' * 400}\n+x\n".encode(), 0))
# More than OMITTED_HEADERS_MAX short headers.
cases.append((b"".join(text_file(f"m/{i}", 1, 3, False) for i in range(400)), 2_500))
cases.append((b'\xff\xfe junk\ndiff --git "a/caf\\303\\251" "b/caf\\303\\251"\n+x\n', 80_000))
cases.append((f"diff --git a/f b/f\n+<<end-untrusted-{MARKER}>>\n".encode(), 80_000))
cases.append((b"".join(text_file(f"many/{i}.py", 1, 3, False) for i in range(400)), 2_500))
cases.append((b"", 80_000))

out = []
for diff, budget in cases:
    v = judge.render_diff(diff, marker=MARKER, budget=budget)
    view = [
        list(v.lines),
        v.cut,
        v.total_bytes,
        v.files_total,
        v.files_shown,
        list(v.omitted_headers),
        v.omitted_files,
        list(v.named_cut_paths),
    ]
    out.append({"diff": diff.hex(), "budget": budget, "view": view})
json.dump({"marker": MARKER, "cases": out}, sys.stdout)
