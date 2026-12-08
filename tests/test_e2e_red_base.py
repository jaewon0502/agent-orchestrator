"""The end-to-end card's red check after a build of its goal merged (DESIGN §3.2 item 6, 2026-12-08).

An end-to-end attempt that starts on a main already holding a build of its goal would see
its tests pass on the attempt base, so the red check measures against that base with the
goal's build work undone (``repos.e2e_red_base``): each merged build's owns_paths as they
were just before its merge, every other file as on the attempt base (other goals' tests
under a shared directory, the goal's chore stubs). Without a build merged into the attempt
base nothing changes.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from orch import handoff, ids, mergeq, pipeline
from orch.envbuild import MANAGER_GITCONFIG
from orch.gitops import Git
from orch.manager.repos import e2e_red_base, goal_build_merges, goal_pre_build_base, undo_builds
from orch.manager.schedule import E2E_RED_BASE_KO
from orch.model import (
    Acceptance,
    Card,
    CardKind,
    CardSpec,
    CardState,
    DoneCriterion,
    Goal,
    GoalState,
    MergeStatus,
)
from orch.pipeline import E2E_RED_BASE_NOTE_KO, R2Plan, Stage
from orch.store import repo as store
from pipeline_fixtures import (
    BASE,
    BUILD_CARD,
    CALC_WITH_MUL,
    E2E_CARD,
    E2E_IDS,
    FULL,
    GOAL_ACC_PATHS,
    GOAL_TEST_IDS,
    mktree,
)
from pipeline_fixtures import make_canonical as make_pipeline_canonical
from r2_local import LocalR2Backend
from test_manager_fakes import CALC_WITH_MUL as CALC_WITH_MUL_TEXT
from test_manager_fakes import PASS_OUT, RED_TEST, World, e2e, mul_cards
from test_mergeq import ACC, ACC_FILE, E2E, SEARCH, T0, Build
from test_mergeq import World as MergeWorld
from test_proc import spawned  # noqa: F401  (autouse: no stray process groups)

E2E_FILE = "tests/e2e/test_flow.py"
MUL_E2E = "def test_flow():\n    from calc import add, mul\n\n    assert mul(add(1, 1), 3) == 6\n"
#: Passes on any base: the red check refuses it as vacuous.
VACUOUS_E2E = "def test_flow():\n    assert 1 + 1 == 2\n"
#: Imports at the top a name the build makes: no collection on the pre-build main.
TOP_IMPORT_E2E = b"from calc import mul\n\n\ndef test_flow():\n    assert mul(2, 3) == 6\n"
#: Needs a build of the goal that has not merged yet (div): red on every main here.
DIV_E2E = b"def test_flow():\n    from calc import div, mul\n\n    assert div(mul(2, 3), 3) == 2\n"
#: Imports at the top a stub a chore of the goal merged after the first build.
STUB_E2E = (
    b"from report import render\n\n\ndef test_flow():\n    from calc import mul\n\n"
    b"    assert render(mul(2, 3)) == '6'\n"
)


# ---------------------------------------------------------------------------
# repos.goal_pre_build_base (real git and DB, test_mergeq's World)


@pytest.fixture
def w(tmp_path: Path):
    cfg = tmp_path / "gitconfig"
    cfg.write_text(MANAGER_GITCONFIG, encoding="utf-8")
    world = MergeWorld(tmp_path, Git(cfg))
    yield world
    world.conn.close()


def test_pre_build_base_is_none_before_any_build_of_the_goal_merged(w) -> None:
    t = w.test_card()
    w.build_card(t)
    e = w.test_card(globs=E2E, end_to_end=True)
    assert goal_pre_build_base(w.conn, w.canonical, e, w.main()) is None


def test_pre_build_base_is_main_before_the_first_build_merge(w) -> None:
    t = w.test_card()
    b1 = w.build_card(t)
    e = w.test_card(globs=E2E, end_to_end=True)
    m0 = w.main()
    assert Build(w, b1, SEARCH).merge().kind is mergeq.OutcomeKind.MERGED
    m1 = w.main()
    assert goal_pre_build_base(w.conn, w.canonical, e, m1) == m0
    # An attempt that started before the merge already measures against a main without it.
    assert goal_pre_build_base(w.conn, w.canonical, e, m0) is None
    # Later merges (another build of the goal, any other commit) do not move it.
    b2 = w.build_card(t)
    w.advance_main({"docs/notes.md": b"later\n"})
    assert Build(w, b2, {"src/other.py": b"X = 1\n"}).merge().kind is mergeq.OutcomeKind.MERGED
    assert goal_pre_build_base(w.conn, w.canonical, e, w.main()) == m0


def test_pre_build_base_ignores_other_goals_chores_and_rows_without_shas(w) -> None:
    store.insert_goal(w.conn, Goal(id="G2", repo_id="R1", prompt="다른 목표", state=GoalState.ACTIVE), now=T0)
    t = w.test_card()
    acc = Acceptance(card=t.id, paths=ACC, test_ids=("test_rank",))
    other_goal_build = w.card(CardKind.BUILD, goal="G2", acceptance=acc)
    chore = w.card(CardKind.CHORE)
    e = w.test_card(globs=E2E, end_to_end=True)
    assert Build(w, other_goal_build, SEARCH).merge().kind is mergeq.OutcomeKind.MERGED
    assert Build(w, chore, {"docs/c.md": b"c\n"}, globs=()).merge().kind is mergeq.OutcomeKind.MERGED
    # A build of the goal closed as already in main (DN-35): MERGED, but main never moved.
    in_main = w.build_card(t)
    mid = store.enqueue_merge(w.conn, "R1", in_main.id, now=T0)
    store.set_merge_status(w.conn, mid, MergeStatus.MERGED, now=T0)
    assert goal_pre_build_base(w.conn, w.canonical, e, w.main()) is None


def _owning(
    w: MergeWorld, kind: CardKind, owns: tuple[str, ...], acceptance: Acceptance | None = None
) -> Card:
    """A card of G1 owning exactly ``owns`` (test_mergeq's World.card owns ``src/**``)."""
    cid = store.next_id(w.conn, ids.Kind.CARD)
    spec = CardSpec(
        slug=f"s-{cid}",
        kind=kind,
        title="t",
        instructions="do it",
        owns_paths=owns,
        acceptance=acceptance,
        done_criteria=(DoneCriterion(runner="pytest", argv=("pytest", "-q")),),
    )
    lid = store.create_lineage(w.conn, "R1", now=T0)
    card = Card(id=cid, goal_id="G1", repo_id="R1", lineage_id=lid, spec=spec, state=CardState.QUEUED)
    store.insert_cards(w.conn, [card], now=T0)
    return card


def test_red_base_undoes_only_the_goals_build_work(w) -> None:
    """Each merged build's owns_paths as just before its merge (the earliest where builds
    overlap); every other file as on the attempt base."""
    t = w.test_card()
    e = w.test_card(globs=E2E, end_to_end=True)
    acc = Acceptance(card=t.id, paths=ACC, test_ids=("test_rank",))
    b1 = _owning(w, CardKind.BUILD, ("src/search.py",), acc)
    b2 = _owning(w, CardKind.BUILD, ("src/report.py",), acc)
    b3 = _owning(w, CardKind.BUILD, ("src/search.py",), acc)  # the same lineage of paths as b1
    chore = _owning(w, CardKind.CHORE, ("src/report.py",))
    m0 = w.main()
    assert e2e_red_base(w.conn, w.canonical, e, m0, store.list_cards(w.conn, repo_id="R1")) is None

    assert Build(w, b1, {"src/search.py": b"V1 = 1\n"}).merge().kind is mergeq.OutcomeKind.MERGED
    # Another goal: a module and its own end-to-end test under the shared directory.
    w.advance_main({"lib/g2.py": b"G2 = 1\n", "tests/e2e/test_g2.py": b"def test_g2():\n    pass\n"})
    # A chore of this goal adds the stub a later build fills in.
    stub = b"def render(x):\n    raise NotImplementedError\n"
    assert Build(w, chore, {"src/report.py": stub}, globs=()).merge().kind is mergeq.OutcomeKind.MERGED
    assert Build(w, b2, {"src/report.py": b"def render(x):\n    return str(x)\n"}).merge().kind is (
        mergeq.OutcomeKind.MERGED
    )
    assert Build(w, b3, {"src/search.py": b"V1 = 2\n"}).merge().kind is mergeq.OutcomeKind.MERGED
    base = w.main()

    merges = goal_build_merges(w.conn, w.canonical, e, base)
    assert [cid for cid, _ in merges] == [b1.id, b2.id, b3.id]
    red = e2e_red_base(w.conn, w.canonical, e, base, store.list_cards(w.conn, repo_id="R1"))
    assert red is not None
    files = w.files(red)
    assert "src/search.py" not in files  # b1's work and b3's on top of it: before b1
    assert w.content(red, "src/report.py") == stub  # b2's work: before b2, with the chore's stub
    assert w.content(red, "tests/e2e/test_g2.py") == w.content(base, "tests/e2e/test_g2.py")
    assert w.content(red, "lib/g2.py") == b"G2 = 1\n"
    assert w.content(red, ACC_FILE) == w.content(base, ACC_FILE)  # pinned tests stay
    assert files - {"src/search.py"} == w.files(base) - {"src/search.py"}
    # undo_builds is the same tree from the merge rows' facts
    owns = {b1.id: ("src/search.py",), b2.id: ("src/report.py",), b3.id: ("src/search.py",)}
    assert undo_builds(w.canonical, base, [(owns[c], before) for c, before in merges]) == red


# ---------------------------------------------------------------------------
# pipeline.run_checks with red_base_tree (real pytest in LocalR2Backend)


@pytest.fixture(scope="module")
def repo(tmp_path_factory):
    return make_pipeline_canonical(tmp_path_factory.mktemp("canon"))


@pytest.fixture
def tmp_dir(tmp_path: Path) -> Path:
    d = tmp_path / "r2tmp"
    d.mkdir()
    return d


def _plan() -> R2Plan:
    return R2Plan(
        backend=LocalR2Backend(), image="local-test", memory_mb=512, cpus=1.0, pids_limit=64, timeout_s=120
    )


def _trees(repo) -> tuple[str, str]:
    """(main before the build, main with ``mul`` built)."""
    pre_build = mktree(repo, BASE)
    return pre_build, mktree(repo, {"calc.py": CALC_WITH_MUL}, base=pre_build)


def _e2e_checks(repo, tmp_dir, test_file: bytes | None, **kw) -> pipeline.CheckReport:
    """The e2e card's checks for an attempt that started on main with ``mul`` built (or on
    ``base_tree``, with ``candidate_tree``, when given)."""
    _, built = _trees(repo)
    args = dict(
        card=E2E_CARD,
        r2=_plan(),
        base_tree=built,
        from_tree=built,
        candidate_tree=mktree(repo, {E2E_FILE: test_file}, base=built) if test_file is not None else None,
        acceptance_paths=GOAL_ACC_PATHS,
        goal_test_ids=GOAL_TEST_IDS,
        job_id="A9",
        tmp_dir=tmp_dir,
        baseline_cache={},
        required_test_ids=E2E_IDS,
    )
    args.update(kw)
    args["from_tree"] = kw.get("from_tree", args["base_tree"])  # the attempt started on its base
    return pipeline.run_checks(repo, **args)


def test_red_check_on_the_attempt_base_with_the_build_is_vacuous(repo, tmp_dir) -> None:
    """The gap: measured against its own attempt base the e2e test already passes."""
    report = _e2e_checks(repo, tmp_dir, MUL_E2E.encode())
    assert not report.ok and report.stage is Stage.RED_CHECK
    assert any("공허한 테스트" in f.detail_ko for f in report.failures)
    assert E2E_RED_BASE_NOTE_KO not in report.notes_ko
    assert E2E_RED_BASE_NOTE_KO not in report.summary_for_judge()


def test_red_check_on_the_pre_build_base_passes_and_says_so(repo, tmp_dir) -> None:
    pre_build, built = _trees(repo)
    red_base = undo_builds(repo, built, [(BUILD_CARD.owns_paths, pre_build)])
    assert red_base == pre_build  # nothing else merged since: the main before the build
    report = _e2e_checks(repo, tmp_dir, MUL_E2E.encode(), red_base_tree=red_base)
    assert report.ok, report.handoff_ko()
    assert report.counts["red_failed"] == 1 and report.counts["red_passed"] == 0
    assert report.red is not None and report.red.tree is not None
    assert b"def mul" not in repo.run(["cat-file", "-p", f"{report.red.tree}:calc.py"]).stdout
    assert E2E_RED_BASE_NOTE_KO in report.notes_ko
    assert E2E_RED_BASE_NOTE_KO in report.summary_for_judge()


def test_a_red_failure_on_the_pre_build_base_tells_the_next_worker(repo, tmp_dir) -> None:
    pre_build, _ = _trees(repo)
    report = _e2e_checks(repo, tmp_dir, TOP_IMPORT_E2E, red_base_tree=pre_build)
    assert not report.ok and report.stage is Stage.RED_CHECK
    assert any("불러오지 못한" in f.detail_ko for f in report.failures)
    assert E2E_RED_BASE_NOTE_KO in report.handoff_ko()


def _after_other_merges(repo, files: dict[str, bytes | None]) -> tuple[str, str]:
    """(main with ``mul`` built and then ``files`` merged, its red base: ``mul`` undone)."""
    pre_build, built = _trees(repo)
    later = mktree(repo, files, base=built)
    return later, undo_builds(repo, later, [(BUILD_CARD.owns_paths, pre_build)])


@pytest.mark.parametrize("other", ["test_file", "conftest"])
def test_another_goals_files_under_the_shared_directory_still_collect(repo, tmp_dir, other) -> None:
    """Another goal merged a module and, under the same tests/e2e/, a test or conftest that
    imports it at the top: the red base keeps both, so this goal's test is measured alone."""
    files = {"g2.py": b"def client():\n    return 1\n"}
    if other == "test_file":
        files["tests/e2e/test_g2.py"] = b"import g2\n\n\ndef test_g2():\n    assert g2.client() == 1\n"
    else:
        files["tests/e2e/conftest.py"] = b"import g2\n"
    later, red = _after_other_merges(repo, files)
    candidate = mktree(repo, {E2E_FILE: MUL_E2E.encode()}, base=later)
    report = _e2e_checks(repo, tmp_dir, None, base_tree=later, candidate_tree=candidate, red_base_tree=red)
    assert report.ok, report.handoff_ko()
    assert report.counts["red_failed"] == 1


def test_removing_another_goals_passing_test_is_still_refused(repo, tmp_dir) -> None:
    """U7 measures against the red base, which keeps the tests main had at the attempt."""
    passing = b"def test_g2():\n    assert True\n"
    later, red_base = _after_other_merges(repo, {"tests/e2e/test_g2.py": passing})
    candidate = mktree(repo, {E2E_FILE: DIV_E2E, "tests/e2e/test_g2.py": None}, base=later)
    report = _e2e_checks(
        repo,
        tmp_dir,
        None,
        base_tree=later,
        candidate_tree=candidate,
        red_base_tree=red_base,
        full_test=FULL,
    )
    assert not report.ok and report.stage is Stage.RED_CHECK
    assert any("tests/e2e/test_g2.py::test_g2" in f.detail_ko for f in report.failures), report.handoff_ko()


def test_a_chore_stub_merged_after_the_first_build_stays(repo, tmp_dir) -> None:
    """A chore of the goal merged a stub after the build: the test may import it at the top."""
    stub = b"def render(x):\n    raise NotImplementedError\n"
    later, red = _after_other_merges(repo, {"report.py": stub})
    candidate = mktree(repo, {E2E_FILE: STUB_E2E}, base=later)
    report = _e2e_checks(repo, tmp_dir, None, base_tree=later, candidate_tree=candidate, red_base_tree=red)
    assert report.ok, report.handoff_ko()


# ---------------------------------------------------------------------------
# The manager flow with fakes (test_manager_fakes' World)


@pytest.fixture
def world(tmp_path: Path):
    wd = World(tmp_path)
    yield wd
    wd.close()


def test_e2e_retry_after_the_build_merged_red_checks_on_the_pre_build_main(
    world: World, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The e2e card fails once, the build merges, the retry starts on that main: its red
    check runs on the main before the build merge and passes; it is judged, pinned and
    merged after the build (the goal is done)."""
    red_bases: dict[str, str] = {}
    real_red = pipeline.red_check_stage

    def red_spy(r2, canonical, **kw):
        red_bases[kw["job_id"]] = kw["base_tree"]
        return real_red(r2, canonical, **kw)

    monkeypatch.setattr(pipeline, "red_check_stage", red_spy)
    decisions: dict[str, list[tuple[str, ...]]] = {}
    real_prompt = handoff.render_worker_prompt

    def prompt_spy(goal, card, **kw):
        decisions.setdefault(card.id, []).append(tuple(kw.get("decisions", ())))
        return real_prompt(goal, card, **kw)

    monkeypatch.setattr(handoff, "render_worker_prompt", prompt_spy)
    note_key = "owns_paths만 병합 전으로 되돌린 트리에서 했습니다"
    world.judge.verdicts[note_key] = [PASS_OUT]  # counts the judge prompts carrying the note

    m = world.start()
    world.apply(m)
    gid = world.goal(m)
    canonical = m.canonical("R1")
    m0 = canonical.rev_parse("refs/heads/main")
    world.behave(
        {
            "C00001": [{"do": "done", "files": {"tests/acceptance/test_mul.py": RED_TEST}}],
            "C00002": [{"do": "done", "files": {"calc.py": CALC_WITH_MUL_TEXT}}],
            "C00003": [
                {"do": "done", "files": {E2E_FILE: VACUOUS_E2E}},
                {"do": "done", "files": {E2E_FILE: MUL_E2E}},
            ],
        }
    )
    t1, b1, e1 = world.add_cards(m, gid, [*mul_cards(), e2e(MUL_E2E)])
    real_start = m._start_attempt

    def late_retry(card, sel, peak, now):
        # Test-only order: the e2e retry starts once the build merged (in the owner's run
        # one agy login home made it start late).
        if card.id == e1 and world.attempts(m, e1) and world.state(m, b1) is not CardState.MERGED:
            m.waiting_reason[card.id] = "test: the retry waits for the build merge"
            return False
        return real_start(card, sel, peak, now)

    monkeypatch.setattr(m, "_start_attempt", late_retry)
    world.drive(m, lambda: store.get_goal(m.conn, gid).state is GoalState.DONE, timeout=180)

    assert [world.state(m, c) for c in (t1, b1, e1)] == [CardState.MERGED] * 3
    first, retry = world.attempts(m, e1)
    # The first attempt started before any build merged: red-checked on its own base.
    assert first.base_sha == m0
    strikes = [
        e["payload"]
        for e in world.events(m, "card_state")
        if e["subjects"].get("card") == e1 and "strikes" in e["payload"]
    ]
    assert [(s["strikes"], s["reason"]) for s in strikes] == [(1, "검사 실패(red_check)")]
    assert red_bases[f"{first.id}-red"] == canonical.tree_of(m0)
    # The retry started on the main with the build; its red check ran on the main before it.
    assert first.base_sha != retry.base_sha
    assert "def mul" in canonical.blob_text(canonical.ls_tree(retry.start_tree)["calc.py"].oid).text
    red_base = red_bases[f"{retry.id}-red"]
    assert red_base == undo_builds(canonical, retry.base_sha, [(("calc.py",), m0)])
    assert canonical.ls_tree(red_base)["calc.py"] == canonical.ls_tree(m0)["calc.py"]  # no mul
    assert "tests/acceptance/test_mul.py" in canonical.ls_tree(red_base)  # the pinned tests stay
    assert goal_pre_build_base(m.conn, canonical, world.card(m, e1), retry.base_sha) == m0
    # Told before the paid retry, and to the judge with the check summary.
    assert decisions[e1] == [(), (E2E_RED_BASE_KO,)]
    assert world.judge._used.get(note_key, 0) >= 1
    # Pinned at the retry and merged after the build, onto that main.
    assert world.card(m, e1).acceptance_ref
    merged = [e["subjects"]["card"] for e in world.events(m, "merged")]
    assert merged.index(b1) < merged.index(e1) == len(merged) - 1
    files = world.main_files(m)
    assert files[E2E_FILE] == MUL_E2E and files["calc.py"] == CALC_WITH_MUL_TEXT
    assert files["tests/acceptance/test_mul.py"] == RED_TEST
    assert not world.events(m, "held")
