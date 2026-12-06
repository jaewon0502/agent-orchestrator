"""Round-4 review fixes U10/U11: verdicts are matched on a stored content id.

U10: ``git patch-id`` gives other ids with ``--verbatim`` (git 2.40+) than with
``--stable``, so a git upgrade let a FAILed change through (and lost every PASS).
U11: the round-3 whitespace filter compared raw diff bytes, which carry the base
(``index`` lines), so a FAIL was dropped once main moved under an edited test file.
Both now match on ``gitops.content_id``: whitespace-exact, independent of the git
version and of the base. Verdict rows made before DB schema 2 still pin on patch_id.
"""

from __future__ import annotations

import os
import subprocess
from pathlib import Path
from typing import Any

import pytest

import test_manager_fakes as tmf
from orch import gitops, mergeq
from orch.envbuild import MANAGER_GITCONFIG
from orch.gitops import Git
from orch.model import CardState, Diversity, GoalState, Size, Verdict, VerdictValue
from orch.store import db as dbmod
from orch.store import repo as store
from test_manager_fakes import CALC_WITH_MUL, FAIL_OUT, PASS_OUT, e2e, mul_cards
from test_mergeq import ACC, SEARCH, Build
from test_mergeq import World as QWorld
from test_proc import spawned  # noqa: F401
from test_review3_judgemerge import INDENTED, LOOSE, MUL_E2E

REFUSED_KO = "FAIL 판정을 받은 내용과 같아"

# ---------------------------------------------------------------------------
# gitops.content_id

ONE = (
    "diff --git a/a.py b/a.py\nindex 1111111..2222222 100644\n--- a/a.py\n+++ b/a.py\n"
    "@@ -1,2 +1,3 @@ def f():\n x = 1\n+y = 2\n z = 3\n"
)


def test_content_id_ignores_base_but_keeps_whitespace() -> None:
    moved = ONE.replace("index 1111111..2222222", "index 3333333..4444444").replace(
        "@@ -1,2 +1,3 @@ def f():", "@@ -40,2 +41,3 @@ class G:"
    )
    assert gitops.content_id(ONE) == gitops.content_id(moved) == gitops.content_id(ONE.encode())
    assert gitops.content_id(ONE).startswith(gitops.CONTENT_ID_SCHEME + ":")
    for other in (
        ONE.replace("+y = 2", "+    y = 2"),  # indentation
        ONE.replace("+y = 2", "+y = 2 "),  # trailing space
        ONE.replace("+y = 2\n", "+y = 2\r\n"),  # a "\r" is content, not a line break
        ONE.replace("a.py", "b.py"),  # another file
        ONE.replace(" z = 3", " z = 4"),  # context
        ONE.replace("100644\n--- a", "100644\nold mode 100644\nnew mode 100755\n--- a"),
    ):
        assert gitops.content_id(other) != gitops.content_id(ONE), other
    assert gitops.content_id("") == gitops.content_id(b"") == ""
    mode_only = "diff --git a/s.sh b/s.sh\nold mode 100644\nnew mode 100755\n"
    assert gitops.content_id(mode_only)


def test_content_id_of_binary_counts_the_new_blob() -> None:
    def binary(old: str, new: str, data: str) -> str:
        return (
            f"diff --git a/x.bin b/x.bin\nindex {old}..{new} 100644\nGIT binary patch\n"
            f"delta 12\n{data}\n\ndelta 12\n{data}\n\n"
        )

    same = gitops.content_id(binary("a" * 40, "b" * 40, "Tc$@"))
    assert gitops.content_id(binary("c" * 40, "b" * 40, "Xyz!")) == same  # delta against another base
    assert gitops.content_id(binary("a" * 40, "d" * 40, "Tc$@")) != same


@pytest.fixture
def qw(tmp_path: Path):
    cfg = tmp_path / "gitconfig"
    cfg.write_text(MANAGER_GITCONFIG, encoding="utf-8")
    world = QWorld(tmp_path, Git(cfg))
    yield world
    world.conn.close()


HELPERS1 = "import os\n" + "".join(f"\n\ndef h{i}():\n    return {i}\n" for i in range(8))
HELPERS2 = HELPERS1.replace("import os\n", "import sys\n", 1)
APPEND = "\n\ndef close(a, b):\n    return abs(a - b) < 1e-9\n"


def test_content_id_of_real_diffs_is_base_and_git_version_independent(
    qw: QWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    c = qw.canonical
    path = "tests/acceptance/helpers.py"
    base1 = qw.with_files(qw.tree(qw.main()), {path: HELPERS1.encode()})
    base2 = qw.with_files(qw.tree(qw.main()), {path: HELPERS2.encode()})
    d1 = c.diff_text(base1, qw.with_files(base1, {path: (HELPERS1 + APPEND).encode()}))
    d2 = c.diff_text(base2, qw.with_files(base2, {path: (HELPERS2 + APPEND).encode()}))
    dws = c.diff_text(base1, qw.with_files(base1, {path: (HELPERS1 + APPEND.replace("    ", "  ")).encode()}))
    assert d1 != d2  # the raw bytes carry the base (index line): the old T3 filter used them
    assert gitops.content_id(d1) == gitops.content_id(d2) != gitops.content_id(dws)
    verbatim = c.patch_id(d1)
    monkeypatch.setattr(gitops, "PATCH_ID_VERBATIM_VERSION", (999, 0, 0))  # git before 2.40
    stable = c.patch_id(d1)
    if c.git.version >= (2, 40, 0):
        assert verbatim != stable  # what U10 tripped on
    assert c.patch_id(dws) == stable  # --stable cannot tell whitespace apart
    assert gitops.content_id(d1) == gitops.content_id(d2)


# ---------------------------------------------------------------------------
# store: matching and the schema-1 rows


def _verdict(
    qw: QWorld, card: Any, attempt_id: str, patch_id: str, value: VerdictValue, cid: str | None
) -> str:
    v = Verdict(
        card_id=card.id,
        attempt_id=attempt_id,
        head_sha="0" * 40,
        patch_id=patch_id,
        diff_sha256="d",
        verifier_offering="agy.google_plan.default.none",
        served_model=None,
        diversity=Diversity.CROSS_VENDOR,
        rubric_version="r1",
        verdict=value,
    )
    return store.insert_verdict(qw.conn, v, content_id=cid)


def test_new_rows_match_on_content_id_and_old_rows_on_patch_id(qw: QWorld) -> None:
    t = qw.test_card()
    b = qw.build_card(t)
    job = Build(qw, b, SEARCH, verdict=None)
    fail = _verdict(qw, b, job.attempt_id, "p-stable", VerdictValue.FAIL, "c1:x")
    assert store.get_verdict(qw.conn, fail).content_id == "c1:x"
    # U10: the same content under the other patch-id mode.
    assert [
        v.id for v in store.lineage_fails_by_patch_id(qw.conn, b.id, "p-verbatim", content_id="c1:x")
    ] == [fail]
    # T3 kept: the same whitespace-blind patch-id with other content is another change.
    assert store.lineage_fails_by_patch_id(qw.conn, b.id, "p-stable", content_id="c1:y") == []
    # A caller without a content id keeps the patch-id match (the stricter side).
    assert [v.id for v in store.lineage_fails_by_patch_id(qw.conn, b.id, "p-stable")] == [fail]
    passed = _verdict(qw, b, job.attempt_id, "p-stable", VerdictValue.PASS, "c1:z")
    found = store.find_pass_by_patch_id(qw.conn, b.id, "p-verbatim", content_id="c1:z")
    assert found is not None and found.id == passed
    # A row made before schema 2 (no content id) pins on its patch-id.
    old = _verdict(qw, b, job.attempt_id, "p-old", VerdictValue.FAIL, None)
    assert [v.id for v in store.lineage_fails_by_patch_id(qw.conn, b.id, "p-old", content_id="c1:new")] == [
        old
    ]
    assert store.lineage_fails_by_patch_id(qw.conn, b.id, "p-other", content_id="c1:new") == []


def test_schema_1_db_migrates_and_its_verdicts_still_pin(tmp_path: Path) -> None:
    conn = dbmod.open_db(tmp_path / "orch.db")
    for stmt in dbmod._statements(dbmod.MIGRATIONS[0]):
        conn.execute(stmt)
    conn.execute("PRAGMA user_version = 1")
    conn.execute("PRAGMA foreign_keys = OFF")  # one verdict row is all this needs
    conn.execute(
        "INSERT INTO verdicts(id, card_id, attempt_id, head_sha, patch_id, diff_sha256, verifier_offering, "
        "served_model, diversity, rubric_version, verdict, findings, repro_tests, cost_usd, created_at) "
        "VALUES ('V1', 'C1', 'A1', 'h', 'p-old', 'd', 'o', NULL, 'cross_vendor', 'r1', 'FAIL', "
        "'[]', '[]', NULL, 0)"
    )
    # A read-only reader before the manager migrated does not trip over the missing column.
    assert store.get_verdict(conn, "V1").content_id is None
    assert dbmod.migrate(conn) == dbmod.SCHEMA_VERSION == 3
    assert [v.id for v in store.lineage_fails_by_patch_id(conn, "C1", "p-old", content_id="c1:a")] == ["V1"]
    conn.close()


# ---------------------------------------------------------------------------
# mergeq: the queue matches on the candidate's content id


def test_queue_matches_verdicts_across_a_patch_id_mode_change(
    qw: QWorld, monkeypatch: pytest.MonkeyPatch
) -> None:
    """U10 at merge: the verdicts were made with git before 2.40 (--stable), the
    candidate after the upgrade (--verbatim). The FAIL still blocks; a PASS is reused."""
    t = qw.test_card()
    b = qw.build_card(t)
    job = Build(qw, b, SEARCH, verdict=None)
    diff = qw.canonical.diff_text(job.start, job.result, ACC)
    monkeypatch.setattr(gitops, "PATCH_ID_VERBATIM_VERSION", (999, 0, 0))
    old_pid = qw.canonical.patch_id(diff)
    monkeypatch.undo()
    passed = _verdict(qw, b, job.attempt_id, old_pid, VerdictValue.PASS, gitops.content_id(diff))
    cand = job.candidate()
    assert cand.content_id == gitops.content_id(diff)
    reuse = mergeq.reuse_decision(qw.conn, card=b, candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.REUSE and reuse.verdict_id == passed, reuse
    fail = _verdict(qw, b, job.attempt_id, old_pid, VerdictValue.FAIL, gitops.content_id(diff))
    reuse = mergeq.reuse_decision(qw.conn, card=b, candidate=cand, effective_size=Size.SMALL)
    assert reuse.code is mergeq.ReuseCode.BLOCKED_FAIL and reuse.prior_verdict_id == fail


# ---------------------------------------------------------------------------
# manager: a test card's FAIL stands against the same tests


@pytest.fixture
def world(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    monkeypatch.setattr(tmf, "BASE_FILES", {**tmf.BASE_FILES, "tests/acceptance/helpers.py": HELPERS1})
    wd = tmf.World(tmp_path)
    yield wd
    wd.close()


def _nverdicts(m: Any, card_id: str) -> int:
    return m.conn.execute("SELECT count(*) FROM verdicts WHERE card_id = ?", (card_id,)).fetchone()[0]


def _settled(world: tmf.World, m: Any, gid: str, t1: str) -> bool:
    return (
        store.get_goal(m.conn, gid).state is GoalState.DONE
        or world.state(m, t1) in (CardState.HELD, CardState.PINNED, CardState.MERGED)
        or _nverdicts(m, t1) >= 3
    )


def _assert_refused(world: tmf.World, m: Any, t1: str) -> None:
    verdicts = [
        r[0] for r in m.conn.execute("SELECT verdict FROM verdicts WHERE card_id = ? ORDER BY rowid", (t1,))
    ]
    # DN-01: the same tests come back and are counted before a second judge run.
    assert verdicts[0] == "FAIL" and "PASS" not in verdicts, verdicts
    assert store.get_card(m.conn, t1).acceptance_ref is None, world.describe(m)
    refused = [
        e
        for e in world.events(m, "card_state")
        if e["subjects"].get("card") == t1 and REFUSED_KO in e["payload"].get("reason", "")
    ]
    assert refused, world.describe(m)
    cids = [
        r[0]
        for r in m.conn.execute("SELECT content_id FROM verdicts WHERE card_id = ? ORDER BY rowid", (t1,))
    ]
    atts = world.attempts(m, t1)
    assert len(atts) >= 2 and cids[0] and all(a.content_id == cids[0] for a in atts)


def test_fail_of_test_card_survives_a_git_upgrade_u10(
    world: tmf.World, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(gitops, "PATCH_ID_VERBATIM_VERSION", (999, 0, 0))  # git 2.39: --stable
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    loose = {"do": "done", "files": {"tests/acceptance/test_mul.py": LOOSE}}
    world.behave(
        {
            "C00001": [loose] * 4,
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    world.judge.verdicts["mul 수락 테스트"] = [FAIL_OUT, PASS_OUT]
    t1, _b1, _e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(m, lambda: _nverdicts(m, t1) >= 1, timeout=120)
    monkeypatch.setattr(gitops, "PATCH_ID_VERBATIM_VERSION", (2, 40, 0))  # git now 2.40+
    world.drive(m, lambda: _settled(world, m, gid, t1), timeout=240)
    _assert_refused(world, m, t1)


def _move_main(m: Any) -> None:
    """Another card's merge changes line 1 of helpers.py."""
    c = m.canonical("R1")
    gd = str(c.path)
    env = {**os.environ, "GIT_DIR": gd, "GIT_INDEX_FILE": str(Path(gd).parent / "r4-idx")}
    env.update(GIT_AUTHOR_NAME="a", GIT_AUTHOR_EMAIL="a@b", GIT_COMMITTER_NAME="a", GIT_COMMITTER_EMAIL="a@b")

    def g(*a: str, inp: bytes | None = None) -> str:
        res = subprocess.run(["git", *a], env=env, input=inp, check=True, capture_output=True)
        return res.stdout.decode().strip()

    with gitops.repo_lock(c.path):
        old = g("rev-parse", "refs/heads/main")
        g("read-tree", old)
        blob = g("hash-object", "-w", "--stdin", inp=HELPERS2.encode())
        g("update-index", "--cacheinfo", f"100644,{blob},tests/acceptance/helpers.py")
        new = g("commit-tree", g("write-tree"), "-p", old, "-m", "other card")
        g("update-ref", "refs/heads/main", new, old)
    os.unlink(env["GIT_INDEX_FILE"])


def test_fail_of_test_card_survives_a_moved_main_u11(world: tmf.World) -> None:
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    first = {"tests/acceptance/test_mul.py": LOOSE, "tests/acceptance/helpers.py": HELPERS1 + APPEND}
    again = {"tests/acceptance/test_mul.py": LOOSE, "tests/acceptance/helpers.py": HELPERS2 + APPEND}
    world.behave(
        {
            "C00001": [{"do": "done", "files": first}] + [{"do": "done", "files": again}] * 3,
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    world.judge.verdicts["mul 수락 테스트"] = [FAIL_OUT, PASS_OUT]
    t1, _b1, _e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(m, lambda: world.state(m, t1) is CardState.JUDGING, timeout=120)
    _move_main(m)
    world.drive(m, lambda: _settled(world, m, gid, t1), timeout=240)
    atts = world.attempts(m, t1)
    assert atts[0].base_sha != atts[1].base_sha
    c = m.canonical("R1")
    raw = [c.diff_text(a.start_tree, a.result_tree) for a in atts[:2]]
    assert raw[0] != raw[1]  # the raw diff bytes differ (index line)
    _assert_refused(world, m, t1)


def test_whitespace_fix_is_still_pinned_after_main_moved(world: tmf.World) -> None:
    """T3 kept with the new identity: the indented assert is another change, also when
    the second attempt starts from a moved main."""
    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    first = {"tests/acceptance/test_mul.py": LOOSE, "tests/acceptance/helpers.py": HELPERS1 + APPEND}
    fixed = {"tests/acceptance/test_mul.py": INDENTED, "tests/acceptance/helpers.py": HELPERS2 + APPEND}
    world.behave(
        {
            "C00001": [{"do": "done", "files": first}] + [{"do": "done", "files": fixed}] * 3,
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL}}],
            "C00003": [{"do": "done", "files": {"tests/e2e/test_flow.py": MUL_E2E}}],
        }
    )
    world.judge.verdicts["mul 수락 테스트"] = [FAIL_OUT, PASS_OUT]
    t1, _b1, _e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    world.drive(m, lambda: world.state(m, t1) is CardState.JUDGING, timeout=120)
    _move_main(m)
    world.drive(
        m, lambda: world.state(m, t1) in (CardState.PINNED, CardState.HELD, CardState.MERGED), timeout=240
    )
    assert store.get_card(m.conn, t1).acceptance_ref, world.describe(m)
