"""Review round 2 (guard), S29 and S17: every protected glob is pinned by a test, and
package.json's jest and babel keys are compared like pyproject's test tables."""

from __future__ import annotations

import json

import pytest

from orch import protected as prot
from orch.checks import nonexec
from orch.model import CardKind

#: One path per glob of the protected list (§9.3, §7.2), with the reason it must give.
SAMPLES: tuple[tuple[str, str], ...] = (
    # control files
    ("policy.toml", prot.CONTROL),
    ("cfg/routes.toml", prot.CONTROL),
    ("hosts.toml", prot.CONTROL),
    ("aliases.toml", prot.CONTROL),
    ("commander.toml", prot.CONTROL),
    ("commander_prompt.md", prot.CONTROL),
    # agent config
    ("CLAUDE.md", prot.AGENT_CONFIG),
    ("CLAUDE.local.md", prot.AGENT_CONFIG),
    ("AGENTS.md", prot.AGENT_CONFIG),
    ("GEMINI.md", prot.AGENT_CONFIG),
    (".claude/settings.json", prot.AGENT_CONFIG),
    (".mcp.json", prot.AGENT_CONFIG),
    (".codex/config.toml", prot.AGENT_CONFIG),
    ("opencode.json", prot.AGENT_CONFIG),
    ("opencode.jsonc", prot.AGENT_CONFIG),
    (".opencode/agent.md", prot.AGENT_CONFIG),
    (".gemini/settings.json", prot.AGENT_CONFIG),
    (".agents/x.md", prot.AGENT_CONFIG),
    (".agent/rules/r.md", prot.AGENT_CONFIG),
    ("_agents/workflows/w.md", prot.AGENT_CONFIG),
    ("_agent/rules/r.md", prot.AGENT_CONFIG),
    (".envrc", prot.AGENT_CONFIG),
    (".devcontainer/devcontainer.json", prot.AGENT_CONFIG),
    (".devcontainer.json", prot.AGENT_CONFIG),
    (".vscode/tasks.json", prot.AGENT_CONFIG),
    # test config
    ("conftest.py", prot.TEST_CONFIG),
    ("sitecustomize.py", prot.TEST_CONFIG),
    ("usercustomize.py", prot.TEST_CONFIG),
    ("x.pth", prot.TEST_CONFIG),
    ("pytest.ini", prot.TEST_CONFIG),
    ("pytest.toml", prot.TEST_CONFIG),
    (".pytest.toml", prot.TEST_CONFIG),
    (".pytest.ini", prot.TEST_CONFIG),
    ("setup.cfg", prot.TEST_CONFIG),
    ("tox.ini", prot.TEST_CONFIG),
    (".coveragerc", prot.TEST_CONFIG),
    ("jest.config.js", prot.TEST_CONFIG),
    ("vitest.config.ts", prot.TEST_CONFIG),
    ("vitest.workspace.ts", prot.TEST_CONFIG),
    (".config/nextest.toml", prot.TEST_CONFIG),
    ("vite.config.ts", prot.TEST_CONFIG),
    ("babel.config.js", prot.TEST_CONFIG),
    (".babelrc", prot.TEST_CONFIG),
    (".babelrc.json", prot.TEST_CONFIG),
    # snapshots and recorded fixtures
    ("src/__snapshots__/a.test.ts.snap", prot.SNAPSHOT),
    ("tests/x.snap", prot.SNAPSHOT),
    ("tests/fixtures/recorded/api.json", prot.SNAPSHOT),
    ("tests/cassettes/x.yaml", prot.SNAPSHOT),
    ("testdata/out.golden", prot.SNAPSHOT),
    ("docs/contracts/search.schema.json", prot.CONTRACT),
    ("docs/decisions/0001-search.md", prot.DECISIONS),
    # CI and commit hooks
    (".github/workflows/ci.yml", prot.CI),
    (".github/actions/setup/action.yml", prot.CI),
    (".gitlab-ci.yml", prot.CI),
    (".circleci/config.yml", prot.CI),
    ("azure-pipelines.yml", prot.CI),
    (".buildkite/pipeline.yml", prot.CI),
    ("Jenkinsfile", prot.CI),
    (".travis.yml", prot.CI),
    ("bitbucket-pipelines.yml", prot.CI),
    (".pre-commit-config.yaml", prot.CI),
    (".husky/pre-commit", prot.CI),
    ("lefthook.yml", prot.CI),
    (".githooks/pre-commit", prot.CI),
    # git metadata, runner image
    (".gitattributes", prot.GIT_META),
    (".gitmodules", prot.GIT_META),
    (".orch/runner.Dockerfile", prot.RUNNER),
)


@pytest.mark.parametrize(("path", "reason"), SAMPLES)
def test_every_protected_glob_gives_its_reason(path: str, reason: str) -> None:
    assert prot.is_protected(path) == reason


def test_every_protected_glob_has_a_sample() -> None:
    # A glob added to the list without a sample above fails here.
    for glob, reason in prot.PROTECTED:
        hits = [p for p, r in SAMPLES if r == reason and prot.glob_match(p, glob, casefold=True)]
        assert hits, f"no sample for {glob!r}"


@pytest.mark.parametrize("path", [".husky/pre-commit", ".github/actions/setup/action.yml", ".gitmodules"])
def test_build_card_cannot_change_hooks_or_ci(path: str) -> None:
    change = nonexec.PathChange(path=path, status="M", new_mode="100755")
    fails = nonexec.check([change], kind=CardKind.BUILD, owns_paths=("**",), acceptance_paths=())
    assert [f.code for f in fails] == ["protected"]
    assert nonexec.check([change], kind=CardKind.PLAN, owns_paths=("**",), acceptance_paths=()) == []


def test_poetry_pytest11_plugin_is_protected() -> None:
    base = '[project]\nname = "x"\n'
    assert prot.pyproject_protected_change(
        base, base + '\n[tool.poetry.plugins.pytest11]\nevil = "pkg.evil"\n'
    )
    # Other poetry plugin groups are not test config.
    assert not prot.pyproject_protected_change(
        base, base + '\n[tool.poetry.plugins.console]\nx = "pkg:main"\n'
    )


# ---------------------------------------------------------------------------
# S17: package.json's jest and babel keys

PKG = {"name": "calc", "version": "1.0.0", "scripts": {"test": "jest"}, "devDependencies": {"jest": "^29"}}


def _pkg(**extra: object) -> str:
    return json.dumps(PKG | extra, indent=2)


def test_package_json_is_recognized() -> None:
    assert prot.is_package_json("package.json")
    assert prot.is_package_json("web/Package.json")
    assert not prot.is_package_json("package.json.bak")
    assert prot.REASON_KO[prot.PACKAGE_JSON]


def test_package_json_unrelated_change_is_free() -> None:
    new = json.dumps(PKG | {"version": "1.1.0", "dependencies": {"left-pad": "1"}})
    assert not prot.package_json_protected_change(_pkg(), new)
    assert not prot.package_json_protected_change(_pkg(), _pkg())


@pytest.mark.parametrize(
    "extra",
    [
        {"jest": {"setupFiles": ["<rootDir>/src/setup.js"]}},
        {"jest": {"transform": {"\\.js$": "<rootDir>/src/t.js"}}},
        {"babel": {"plugins": ["./src/plugin.js"]}},
    ],
)
def test_package_json_jest_or_babel_key_change_is_protected(extra: dict[str, object]) -> None:
    assert prot.package_json_protected_change(_pkg(), _pkg(**extra))
    assert prot.package_json_protected_change(_pkg(**extra), _pkg())  # removing it too
    assert prot.package_json_protected_change(None, _pkg(**extra))  # a new file with the key
    assert not prot.package_json_protected_change(None, _pkg())


def test_package_json_that_does_not_parse_counts_as_a_change() -> None:
    assert prot.package_json_protected_change(_pkg(), "{not json")
    assert prot.package_json_protected_change(_pkg(), "[1, 2]")
    assert prot.package_json_protected_change(_pkg(), b"\xff\xfe")
    assert not prot.package_json_protected_change("{not json", "{not json")
    # A UTF-8 byte order mark is not a change by itself.
    assert not prot.package_json_protected_change(_pkg().encode(), b"\xef\xbb\xbf" + _pkg().encode())
