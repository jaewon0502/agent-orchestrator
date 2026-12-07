"""orch.acceptance with real git in temp dirs (DESIGN §3.1, §3.2 item 6, §8.1 item 3)."""

from __future__ import annotations

import hashlib
import threading

import pytest

from orch import acceptance
from orch.acceptance import Pin, PinError, PinExists
from orch.gitops import EXEC_MODE, SYMLINK_MODE
from pipeline_fixtures import (
    ACC_PATHS,
    BASE,
    RED_TEST,
    VACUOUS_TEST,
    commit,
    content,
    make_canonical,
    mktree,
)


@pytest.fixture
def repo(tmp_path):
    return make_canonical(tmp_path)


@pytest.fixture
def base(repo):
    tree = mktree(repo, BASE)
    return tree, commit(repo, tree)


def _result(repo, base_tree, files):
    return mktree(repo, files, base=base_tree)


def test_pin_takes_only_acceptance_files_and_creates_the_ref(repo, base):
    base_tree, base_c = base
    # The test worker also touched a product file: it must not be pinned.
    result = _result(repo, base_tree, {"tests/acceptance/test_mul.py": RED_TEST, "calc.py": b"hacked\n"})
    p = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=result, acceptance_paths=ACC_PATHS
    )
    assert p.ref == "refs/orch/acceptance/C00001"
    assert repo.ref_value(p.ref) == p.commit
    assert repo.rev_parse(f"{p.commit}^") == base_c
    assert repo.tree_of(p.commit) == p.tree
    assert content(repo, p.tree, "calc.py") == BASE["calc.py"]
    assert content(repo, p.tree, "tests/acceptance/test_mul.py") == RED_TEST
    assert p.file_hashes == {"tests/acceptance/test_mul.py": hashlib.sha256(RED_TEST).hexdigest()}
    assert p.hashes_record == (("tests/acceptance/test_mul.py", hashlib.sha256(RED_TEST).hexdigest()),)
    assert p.paths == ACC_PATHS


def test_pin_is_idempotent_but_refuses_an_overwrite(repo, base):
    base_tree, base_c = base
    result = _result(repo, base_tree, {"tests/acceptance/test_mul.py": RED_TEST})
    kw = dict(card_id="C00001", base_commit=base_c, acceptance_paths=ACC_PATHS)
    first = acceptance.pin(repo, test_result_tree=result, **kw)
    again = acceptance.pin(repo, test_result_tree=result, **kw)  # retry after a crash: same commit
    assert again == first
    other = _result(repo, base_tree, {"tests/acceptance/test_mul.py": VACUOUS_TEST})
    with pytest.raises(PinExists):
        acceptance.pin(repo, test_result_tree=other, **kw)
    assert repo.ref_value(first.ref) == first.commit


def test_pin_refuses_empty_and_non_regular_files(repo, base):
    base_tree, base_c = base
    with pytest.raises(PinError):
        acceptance.pin(
            repo, card_id="C00002", base_commit=base_c, test_result_tree=base_tree, acceptance_paths=ACC_PATHS
        )
    link = _result(repo, base_tree, {"tests/acceptance/test_x.py": (SYMLINK_MODE, b"../../calc.py")})
    with pytest.raises(PinError):
        acceptance.pin(
            repo, card_id="C00002", base_commit=base_c, test_result_tree=link, acceptance_paths=ACC_PATHS
        )
    assert repo.ref_value("refs/orch/acceptance/C00002") is None
    with pytest.raises(ValueError):
        acceptance.pin(
            repo, card_id="T1", base_commit=base_c, test_result_tree=link, acceptance_paths=ACC_PATHS
        )
    with pytest.raises(ValueError):
        acceptance.pin(repo, card_id="C00002", base_commit=base_c, test_result_tree=link, acceptance_paths=())


def test_pin_drops_base_acceptance_files_the_result_removed(repo):
    tree = mktree(repo, {**BASE, "tests/acceptance/old.py": b"def test_old():\n    pass\n"})
    base_c = commit(repo, tree)
    result = mktree(
        repo, {"tests/acceptance/old.py": None, "tests/acceptance/test_mul.py": RED_TEST}, base=tree
    )
    p = acceptance.pin(
        repo, card_id="C00003", base_commit=base_c, test_result_tree=result, acceptance_paths=ACC_PATHS
    )
    assert set(p.file_hashes) == {"tests/acceptance/test_mul.py"}
    assert "tests/acceptance/old.py" not in repo.ls_tree(p.tree)


def test_build_start_tree_is_new_base_plus_pinned_files(repo, base):
    base_tree, base_c = base
    result = _result(repo, base_tree, {"tests/acceptance/test_mul.py": RED_TEST})
    p = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=result, acceptance_paths=ACC_PATHS
    )
    # main moved on after the pin (another card merged): the start tree follows main.
    main2 = mktree(repo, {"README.md": b"newer\n"}, base=base_tree)
    main2_c = commit(repo, main2, base_c)
    start = acceptance.build_start_tree(repo, base_commit=main2_c, pins=[p])
    entries = repo.ls_tree(start)
    assert content(repo, start, "tests/acceptance/test_mul.py") == RED_TEST
    assert content(repo, start, "README.md") == b"newer\n"
    assert set(entries) == set(repo.ls_tree(main2)) | {"tests/acceptance/test_mul.py"}
    assert acceptance.verify_hashes(repo, start, p.file_hashes, acceptance_paths=ACC_PATHS) == []
    assert acceptance.build_start_tree(repo, base_commit=main2_c, pins=[]) == main2


def test_verify_hashes_reports_every_kind_of_tampering(repo, base):
    base_tree, base_c = base
    result = _result(repo, base_tree, {"tests/acceptance/test_mul.py": RED_TEST})
    p = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=result, acceptance_paths=ACC_PATHS
    )
    good = p.tree
    assert acceptance.verify_hashes(repo, good, p.file_hashes) == []

    weakened = mktree(repo, {"tests/acceptance/test_mul.py": VACUOUS_TEST}, base=good)
    assert "고정본과 다릅니다" in acceptance.verify_hashes(repo, weakened, p.file_hashes)[0]
    missing = mktree(repo, {"tests/acceptance/test_mul.py": None}, base=good)
    assert "없습니다" in acceptance.verify_hashes(repo, missing, p.file_hashes)[0]
    link = mktree(repo, {"tests/acceptance/test_mul.py": (SYMLINK_MODE, RED_TEST)}, base=good)
    assert "일반 파일이 아닙니다" in acceptance.verify_hashes(repo, link, p.file_hashes)[0]
    extra = mktree(repo, {"tests/acceptance/conftest_like.py": b"x = 1\n"}, base=good)
    assert acceptance.verify_hashes(repo, extra, p.file_hashes) == []  # without globs: extras unseen
    problems = acceptance.verify_hashes(repo, extra, p.file_hashes, acceptance_paths=ACC_PATHS)
    assert problems == ["고정되지 않은 파일이 수락 테스트 경로에 있습니다: tests/acceptance/conftest_like.py"]
    # The exec bit is not part of the hash (P1a-DEFAULT in gitops.file_hashes), but stays a regular file.
    execd = mktree(repo, {"tests/acceptance/test_mul.py": (EXEC_MODE, RED_TEST)}, base=good)
    assert acceptance.verify_hashes(repo, execd, p.file_hashes, acceptance_paths=ACC_PATHS) == []


def test_load_pin_round_trip_and_mismatch(repo, base):
    base_tree, base_c = base
    assert acceptance.load_pin(repo, card_id="C00001", acceptance_paths=ACC_PATHS, file_hashes={}) is None
    result = _result(repo, base_tree, {"tests/acceptance/test_mul.py": RED_TEST})
    p = acceptance.pin(
        repo, card_id="C00001", base_commit=base_c, test_result_tree=result, acceptance_paths=ACC_PATHS
    )
    loaded = acceptance.load_pin(
        repo, card_id="C00001", acceptance_paths=ACC_PATHS, file_hashes=dict(p.hashes_record)
    )
    assert isinstance(loaded, Pin)
    assert (loaded.commit, loaded.tree, dict(loaded.file_hashes)) == (p.commit, p.tree, dict(p.file_hashes))
    wrong = {"tests/acceptance/test_mul.py": "0" * 64}
    with pytest.raises(PinError):
        acceptance.load_pin(repo, card_id="C00001", acceptance_paths=ACC_PATHS, file_hashes=wrong)


def test_lock_held_lets_a_lock_holder_pin(repo, base):
    base_tree, base_c = base
    result = _result(repo, base_tree, {"tests/acceptance/test_mul.py": RED_TEST})
    with repo.lock():
        p = acceptance.pin(
            repo,
            card_id="C00001",
            base_commit=base_c,
            test_result_tree=result,
            acceptance_paths=ACC_PATHS,
            lock_held=True,
        )
        start = acceptance.build_start_tree(repo, base_commit=base_c, pins=[p], lock_held=True)
    assert content(repo, start, "tests/acceptance/test_mul.py") == RED_TEST


def test_pin_takes_the_repo_lock(repo, base):
    """Without lock_held, pin waits for the repository lock (§2.1 git writes are serialized)."""
    base_tree, base_c = base
    result = _result(repo, base_tree, {"tests/acceptance/test_mul.py": RED_TEST})
    done = threading.Event()
    errors: list[BaseException] = []

    def worker() -> None:
        try:
            acceptance.pin(
                repo,
                card_id="C00001",
                base_commit=base_c,
                test_result_tree=result,
                acceptance_paths=ACC_PATHS,
            )
        except BaseException as e:  # pragma: no cover - reported below
            errors.append(e)
        finally:
            done.set()

    with repo.lock():
        t = threading.Thread(target=worker)
        t.start()
        assert not done.wait(0.3)  # blocked on the lock; nothing written yet
        assert repo.ref_value("refs/orch/acceptance/C00001") is None
    assert done.wait(30)
    t.join()
    assert errors == []
    assert repo.ref_value("refs/orch/acceptance/C00001") is not None


# --------------------------------------------------------------------------- DN-18 pre-filter

PKG_TREE = frozenset(
    {
        "pkg/__init__.py",
        "pkg/core.py",
        "pkg/sub/__init__.py",
        "src/lib/__init__.py",
        "nspkg/mod.py",  # a namespace package (no __init__.py)
        "calc.py",
        "tests/acceptance/test_a.py",
    }
)


def _missing(body: str, provided: tuple[str, ...] = ()) -> list[str]:
    srcs = {"tests/acceptance/test_a.py": body}
    return [m for _f, m in acceptance.missing_package_modules(srcs, PKG_TREE, list(provided))]


@pytest.mark.parametrize(
    ("body", "missing"),
    [
        ("import pkg.core\n", []),
        ("from pkg.sub import thing\n", []),
        ("import pkg.extra\n", ["pkg.extra"]),
        ("def test_x():\n    from pkg.extra.deep import f\n", ["pkg.extra"]),  # inside a function
        ("from pkg.sub.gone import f\n", ["pkg.sub.gone"]),
        ("import lib.gone\n", ["lib.gone"]),  # under src/
        ("import nspkg.mod\nimport nspkg.other\n", ["nspkg.other"]),
        ("import requests.adapters\nimport mul\nimport calc.sub\n", []),  # third party, new, module
        ("from . import helper\nfrom .pkg import extra\n", []),  # relative
        ("try:\n    import pkg.extra\nexcept ImportError:\n    pass\n", []),  # optional
        ("if TYPE_CHECKING:\n    import pkg.extra\n", []),
        ("def broken(:\n", []),  # does not parse: the checks after the run decide
    ],
)
def test_missing_package_modules_dn18(body: str, missing: list[str]) -> None:
    assert _missing(body) == missing


def test_missing_package_module_a_card_may_make_is_fine_dn18() -> None:
    body = "import pkg.extra.deep\nimport lib.gone\n"
    assert _missing(body, ("pkg/extra.py",)) == ["lib.gone"]
    assert _missing(body, ("pkg/**", "src/lib/gone/**")) == []
    assert _missing(body, ("pkg/ext*.py", "src/**/*.py")) == []
