"""Review fixes in orch.protected (R4, R32) as nonexec and intake see them."""

from __future__ import annotations

import pytest

from orch import protected as prot
from orch.checks import nonexec
from orch.model import CardKind


@pytest.mark.parametrize(
    "path",
    [
        "pytest.toml",
        ".pytest.toml",
        ".pytest.ini",
        "sub/pytest.toml",
        "tests/.pytest.ini",
        "vite.config.ts",
        "web/vite.config.mjs",
        "babel.config.js",
        ".babelrc",
        ".babelrc.json",
    ],
)
def test_runner_config_names_are_protected(path: str) -> None:
    assert prot.is_protected(path) == prot.TEST_CONFIG
    assert prot.matches_any(path, prot.TEST_CONFIG_GLOBS, casefold=True)  # the R2 overlay list


@pytest.mark.parametrize("path", ["src/search/core.so", "pkg/m.abi3t.so", "build/Release/addon.node"])
def test_native_modules_are_import_hijack_for_build_cards(path: str) -> None:
    change = nonexec.PathChange(path=path, status="A", new_mode="100644")
    fails = nonexec.check([change], kind=CardKind.BUILD, owns_paths=("**",), acceptance_paths=())
    assert [f.code for f in fails] == ["import_hijack"]
    assert nonexec.check([change], kind=CardKind.PLAN, owns_paths=("**",), acceptance_paths=()) == []
