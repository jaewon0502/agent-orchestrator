"""DN-33: claude R1 workers get the card's write-deny rules (owner 2026-12-07).

``attempt.write_deny_globs`` picks the repo globs a card may not write; ``ClaudeAdapter``
binds them to the worktree as ``Edit(//<worktree>/<glob>)`` deny rules and its precheck
refuses a launch that lost one. The globs are checked against ``checks.nonexec`` (a deny
rule never refuses a write the post-run checks would accept) and the rendered rules
against a small gitignore matcher (the syntax Claude Code reads them in, permissions.md).
Pure: no process is started; real dirs only under ``tmp_path``.
"""

from __future__ import annotations

import dataclasses
import itertools
import json
import os
import re
import unicodedata
from pathlib import Path

import pytest

from orch import problem_codes as pc
from orch import protected as prot
from orch.adapters import claude as cl
from orch.adapters.base import Credential, Launch, LaunchSpec, Role
from orch.adapters.claude import ClaudeAdapter, workdir_edit_rules, write_deny_rules
from orch.attempt import BUILD_TEST_DIR_GLOBS, BUILD_TEST_NAME_GLOBS, write_deny_globs
from orch.checks import is_test_file, nonexec
from orch.classify import RunFacts, classify
from orch.model import CardKind
from orch.types import Outcome

# Fake paths only (no /tmp or /var, whose realpath gains /private on macOS).
WORK = Path("/orch-test/state/worktrees/A7")
STATE = Path("/orch-test/state/attempts/A7/state")
ACC = ("tests/acceptance/search/**", "tests/acceptance/e2e/")
#: A ``python_files`` glob the start tree's pytest config adds (``PytestCollect.test_globs``).
CONFIG_TEST_GLOBS = ("checks/check_*.py",)


def spec(role: Role = Role.R1, **kw) -> LaunchSpec:
    base: dict = dict(
        role=role,
        exe="/orch-test/bin/claude",
        workdir=WORK,
        home=Path("/orch-test/state/attempts/A7/home"),
        state_dir=STATE,
        tmpdir=Path("/orch-test/state/attempts/A7/tmp"),
        git_config_global=Path("/orch-test/state/gitconfig"),
        model="claude-test-model",
        credential=Credential(kind="claude_oauth_token", value="test-oauth-value-1"),
        source_env={"PATH": "/usr/bin:/bin"},
        prompt="fix it",
    )
    if role is Role.COMMANDER:
        base.update(
            prompt=None,
            mcp_servers={"orch": {"type": "stdio", "command": "/orch-test/bin/orch-mcp", "args": []}},
            tools=("mcp__orch__status",),
        )
    base.update(kw)
    return LaunchSpec(**base)


def adapter() -> ClaudeAdapter:
    return ClaudeAdapter(protected_dirs=(Path("/orch-test/config"),), user_home=Path("/orch-test/home"))


def settings_of(launch: Launch) -> dict:
    return json.loads(launch.files[STATE / cl.SETTINGS_FILE])


def with_settings(launch: Launch, settings: dict) -> Launch:
    files = dict(launch.files)
    files[STATE / cl.SETTINGS_FILE] = json.dumps(settings)
    return dataclasses.replace(launch, files=files)


def codes(problems) -> list[str]:
    out = [p.code for p in problems]
    assert set(out) <= pc.ALL
    return out


# --------------------------------------------------------------------------- a gitignore matcher


def gitignore_match(pattern: str, path: str) -> bool:
    """An absolute rule pattern (``/a/**/b*``) against an absolute path: ``*`` and ``?``
    stay in one segment, ``**`` in the middle is zero or more segments, at the end one or
    more (gitignore(5)). The rules carry no bracket or escape syntax (``_RULE_SYNTAX``)."""
    segs = pattern.split("/")[1:]
    rx = ""
    for i, seg in enumerate(segs):
        if seg == "**":
            rx += "/.+" if i == len(segs) - 1 else "(?:/[^/]+)*"
        else:
            rx += "/" + "".join("[^/]*" if c == "*" else "[^/]" if c == "?" else re.escape(c) for c in seg)
    return re.fullmatch(rx, path) is not None


def rule_pattern(rule: str) -> str:
    assert rule.startswith("Edit(//") and rule.endswith(")"), rule
    return rule[len("Edit(/") : -1]


def denied(rules: list[str], path: str) -> bool:
    return any(gitignore_match(rule_pattern(r), path) for r in rules)


def witnesses(glob: str, *, bare_folder: bool = True) -> list[str]:
    """Paths of the ``orch.protected`` dialect that ``glob`` matches: ``**`` as zero, one or
    two folders, ``*`` and ``?`` as letters. ``bare_folder`` False: a trailing ``**`` is one
    or more names, as in gitignore (the dialect's ``tests/**`` also matches ``tests`` itself;
    a deny rule leaves a file of that bare name to the post-run checks)."""
    segs = (glob + "**" if glob.endswith("/") else glob).split("/")
    folders: list[list[str]] = [[], ["d"], ["d", "e"]]
    choices = [
        (folders if bare_folder or i < len(segs) - 1 else folders[1:])
        if s == "**"
        else [[s.replace("*", "w").replace("?", "q")]]
        for i, s in enumerate(segs)
    ]
    out = []
    for combo in itertools.product(*choices):
        path = "/".join(p for part in combo for p in part)
        if path and nonexec.clean_path_problem(path) is None and prot.glob_match(path, glob):
            out.append(path)
    return out


# --------------------------------------------------------------------------- which globs


def test_globs_by_card_kind():
    def globs(kind, **kw):
        return set(write_deny_globs(kind, acceptance_paths=ACC, **kw))

    control = set(prot.CONTROL_GLOBS)
    protected_globs = {g for g, _ in prot.PROTECTED}
    assert globs(CardKind.PLAN) == control  # plan cards change protected files (§9.3)
    assert globs(CardKind.TEST) == protected_globs  # PROTECTED holds the control globs first
    assert globs(CardKind.CHORE) == protected_globs | set(ACC)
    build = globs(CardKind.BUILD, test_globs=CONFIG_TEST_GLOBS, test_roots=())
    assert build == protected_globs | set(ACC) | set(BUILD_TEST_NAME_GLOBS) | set(CONFIG_TEST_GLOBS) | set(
        BUILD_TEST_DIR_GLOBS
    )
    # Test roots unknown, or known and not the whole tree: no tests/·test/ folder rules (T8).
    assert not set(BUILD_TEST_DIR_GLOBS) & globs(CardKind.BUILD)
    assert not set(BUILD_TEST_DIR_GLOBS) & globs(CardKind.BUILD, test_roots=("tests/**",))
    one = write_deny_globs(CardKind.BUILD, acceptance_paths=(*ACC, *ACC), test_roots=())
    assert len(one) == len(set(one))  # each glob once, in a stable order
    assert one[: len(prot.CONTROL_GLOBS)] == prot.CONTROL_GLOBS


def test_test_name_globs_cover_the_code_suffixes_only():
    from orch.checks import CODE_SUFFIXES

    for word in ("test", "spec"):
        for ext in CODE_SUFFIXES:
            assert f"**/*.{word}{ext}" in BUILD_TEST_NAME_GLOBS
            assert f"**/*.{word}.*{ext}" in BUILD_TEST_NAME_GLOBS
    assert not any(g.endswith((".json", ".yaml", ".snap")) for g in BUILD_TEST_NAME_GLOBS)


@pytest.mark.parametrize("kind", list(CardKind))
@pytest.mark.parametrize("roots", [(), ("tests/**",)])
def test_every_denied_path_fails_the_post_run_checks(kind, roots):
    """Soundness: a write a deny rule refuses is one ``checks.nonexec`` fails anyway, for an
    added and for a changed file, even when the card owns the whole tree."""
    globs = write_deny_globs(kind, acceptance_paths=ACC, test_globs=CONFIG_TEST_GLOBS, test_roots=roots)
    seen = 0
    for glob in globs:
        for path in witnesses(glob):
            for change in (
                nonexec.PathChange(path=path, status="A", new_mode="100644"),
                nonexec.PathChange(path=path, status="M", new_mode="100644", old_mode="100644"),
            ):
                fails = nonexec.check(
                    [change],
                    kind=kind,
                    owns_paths=("**",),
                    acceptance_paths=ACC,
                    pyproject_texts={},
                    extra_test_globs=CONFIG_TEST_GLOBS,
                    test_roots=roots,
                )
                assert fails, f"{kind.value}: {glob} denies {path} ({change.status}) the checks accept"
                seen += 1
    assert seen >= 2 * len(globs)


@pytest.mark.parametrize(
    ("path", "roots"),
    [
        ("src/app.py", ()),
        ("api/openapi.spec.yaml", ()),  # T8: a spec document, not a test
        ("src/settings.test.json", ()),
        ("src/latest.py", ()),
        ("src/myfw/test/client.py", ("tests/**",)),  # T8: product code outside the test roots
        ("docs/guide.md", ()),
    ],
)
def test_build_globs_leave_product_files_writable(path, roots):
    globs = write_deny_globs(CardKind.BUILD, acceptance_paths=ACC, test_roots=roots)
    assert not prot.matches_any(path, globs)
    assert not is_test_file(path, test_roots=roots)


def test_build_globs_refuse_test_files():
    globs = write_deny_globs(CardKind.BUILD, acceptance_paths=ACC, test_roots=())
    for path in (
        "tests/test_app.py",
        "tests/helpers.py",
        "src/pkg/test/data.json",
        "web/__tests__/a.js",
        "web/a.test.ts",
        "web/a.spec.e2e.tsx",
        "pkg/a_test.go",
        "pkg/testdata/in.txt",
        "tests/acceptance/search/test_rank.py",
        "conftest.py",
    ):
        assert prot.matches_any(path, globs), path


# --------------------------------------------------------------------------- rendering


def test_rules_for_an_example_worktree():
    """The contract's example: a build card of a goal whose acceptance tests live under
    tests/acceptance/search/, worktree /orch-test/state/worktrees/A7 (no links)."""
    rules = write_deny_rules(WORK, ["tests/**", "**/conftest.py", "tests/acceptance/e2e/", "**/*.test.*.ts"])
    assert rules == [
        "Edit(//orch-test/state/worktrees/A7/tests/**)",
        "Edit(//orch-test/state/worktrees/A7/**/conftest.py)",
        "Edit(//orch-test/state/worktrees/A7/tests/acceptance/e2e/**)",
        "Edit(//orch-test/state/worktrees/A7/**/*.test.*.ts)",
    ]


@pytest.mark.parametrize("kind", list(CardKind))
def test_rendered_rules_match_what_the_globs_match(kind):
    globs = write_deny_globs(kind, acceptance_paths=ACC, test_globs=CONFIG_TEST_GLOBS, test_roots=())
    rules = write_deny_rules(WORK, globs)
    assert len(rules) == len(globs)
    for glob in globs:
        (rule,) = write_deny_rules(WORK, [glob])
        for path in witnesses(glob, bare_folder=False):
            assert gitignore_match(rule_pattern(rule), f"{WORK}/{path}"), (rule, path)
    # Bound to the worktree: the same name elsewhere is not refused.
    assert not denied(rules, "/orch-test/state/worktrees/A8/policy.toml")
    assert denied(rules, f"{WORK}/policy.toml")
    if kind is CardKind.BUILD:
        assert not denied(rules, f"{WORK}/src/app.py")
        assert not denied(rules, f"{WORK}/api/openapi.spec.yaml")


def test_glob_syntax_in_paths_is_matched_literally(tmp_path):
    """A worktree path or a repo glob may hold characters gitignore reads as syntax
    (brackets, a backslash, parentheses, braces, a literal * or ?): each becomes ``?``, which
    still matches it, and no rule carries that syntax (P1a-DEFAULT, DN-33)."""
    odd = tmp_path / "My [Work] (x) {y} a*b?c"
    wt = odd / "wt"
    wt.mkdir(parents=True)
    rules = write_deny_rules(wt, ["src/[id]/page.tsx", "tests/"])
    real = os.path.realpath(wt)
    for rule in rules:
        assert not set(rule_pattern(rule)) & set("[]\\(){}"), rule
    assert denied(rules, f"{real}/src/[id]/page.tsx")
    assert denied(rules, f"{real}/tests/test_a.py")
    assert not denied(rules, f"{real}/src/app.py")


def test_trailing_space_is_kept():
    (rule,) = write_deny_rules(WORK, ["docs/notes "])
    assert rule == "Edit(//orch-test/state/worktrees/A7/docs/notes?)"  # gitignore drops a bare one


@pytest.mark.parametrize("glob", ["", "/etc/passwd", "~/x", "a//b", "a/../b", "./a", "a/\nb", "a\x00"])
def test_unclean_globs_are_refused(glob):
    with pytest.raises(ValueError):
        write_deny_rules(WORK, [glob])


@pytest.mark.parametrize("glob", ["", "/etc/**", "~/x", "a//b", "a/../b", "./a", "tests/./unit/**", "a\x00"])
def test_globs_no_deny_rule_can_be_made_of_are_left_out(glob):
    """A glob the adapter would refuse is left out of the card's globs instead of failing
    every claude attempt's setup; the post-run checks still apply it."""
    globs = write_deny_globs(CardKind.BUILD, acceptance_paths=(glob,), test_globs=(glob, "qa/**/check_*.py"))
    assert glob not in globs and "qa/**/check_*.py" in globs
    adapter().build_launch(spec(write_deny=globs))  # no ValueError


@pytest.mark.parametrize("testpaths", ["qa//unit", "qa/./unit", "./qa/unit/.", "qa/unit//"])
def test_unclean_testpaths_still_launch_and_still_fail_the_checks(tmp_path, testpaths):
    """pytest joins "qa//unit" and "qa/./unit" to qa/unit. The test globs read from such a
    config once made every claude build attempt fail setup (a glob with an empty or "."
    segment), and a changed qa/unit/check_x.py passed the post-run checks."""
    from dataclasses import replace

    from orch import pipeline
    from pipeline_fixtures import ACC_PATHS, BASE, BUILD_CARD, make_canonical, mktree

    repo = make_canonical(tmp_path)
    config = f"[pytest]\npythonpath = .\ntestpaths = {testpaths}\npython_files = check_*.py\n"
    base = mktree(repo, {**BASE, "pytest.ini": config.encode(), "qa/unit/check_x.py": b"X = 1\n"})
    collect = pipeline.pytest_collect(repo, base)
    assert collect.test_roots == ("qa/unit/**",) and "qa/unit/**/check_*.py" in collect.test_globs
    globs = write_deny_globs(CardKind.BUILD, test_globs=collect.test_globs, test_roots=collect.test_roots)
    launch = adapter().build_launch(spec(write_deny=globs))
    assert f"Edit(/{WORK}/qa/unit/**/check_*.py)" in settings_of(launch)["permissions"]["deny"]
    card = replace(BUILD_CARD, owns_paths=("calc.py", "qa/**"))
    to = mktree(repo, {"qa/unit/check_x.py": b"X = 2\n"}, base=base)
    ne = pipeline.nonexec_stage(repo, card=card, from_tree=base, to_tree=to, acceptance_paths=ACC_PATHS)
    assert ("test_modified", "qa/unit/check_x.py") in {(f.code, f.path) for f in ne.failures}


def test_symlinked_worktree_gets_both_spellings(tmp_path):
    real = tmp_path / "real-state" / "wt"
    real.mkdir(parents=True)
    link = tmp_path / "state-link"
    link.symlink_to(tmp_path / "real-state")
    rules = write_deny_rules(link / "wt", ["tests/**"])
    assert f"Edit(/{link}/wt/tests/**)" in rules
    assert f"Edit(/{os.path.realpath(real)}/tests/**)" in rules
    assert denied(rules, f"{os.path.realpath(real)}/tests/x.py")


def test_case_insensitive_volume_gets_the_stored_case(tmp_path):
    stored = tmp_path / "CaseDir" / "Wt"
    stored.mkdir(parents=True)
    typed = tmp_path / "casedir" / "wt"
    if not typed.exists():
        pytest.skip("this volume is case-sensitive")
    rules = write_deny_rules(typed, ["tests/**"])
    prefixes = {rule_pattern(r).rsplit("/tests/", 1)[0] for r in rules}
    assert {str(typed), str(stored)} <= prefixes


def test_nfc_and_nfd_spellings():
    nfd = unicodedata.normalize("NFD", "작업")
    rules = write_deny_rules(Path("/orch-test") / nfd / "wt", ["tests/**"])
    assert rules == [
        f"Edit(//orch-test/{nfd}/wt/tests/**)",
        f"Edit(//orch-test/{unicodedata.normalize('NFC', nfd)}/wt/tests/**)",
    ]


# --------------------------------------------------------------------------- settings and precheck


GLOBS = write_deny_globs(CardKind.BUILD, acceptance_paths=ACC, test_roots=())


def test_r1_settings_carry_the_rules_and_the_launch_the_globs():
    launch = adapter().build_launch(spec(write_deny=GLOBS))
    perms = settings_of(launch)["permissions"]
    assert launch.write_deny == GLOBS
    assert set(write_deny_rules(WORK, GLOBS)) <= set(perms["deny"])
    # The allow rules are the role's, unchanged (ROLE_ALLOW_RULE stays quiet).
    assert perms["allow"] == ["Bash", *workdir_edit_rules(WORK)]
    assert pc.WRITE_DENY_MISSING not in codes(adapter().precheck(launch))
    plain = adapter().build_launch(spec())
    assert codes(adapter().precheck(launch)) == codes(adapter().precheck(plain))


def test_precheck_refuses_a_launch_that_lost_a_rule():
    launch = adapter().build_launch(spec(write_deny=GLOBS))
    settings = settings_of(launch)
    victim = f"Edit(/{WORK}/tests/acceptance/search/**)"
    settings["permissions"]["deny"].remove(victim)
    problems = adapter().precheck(with_settings(launch, settings))
    assert pc.WRITE_DENY_MISSING in codes(problems)
    assert victim in next(p.detail for p in problems if p.code == pc.WRITE_DENY_MISSING)


@pytest.mark.parametrize("deny", ["Edit(//x/**)", None, {"a": 1}])
def test_precheck_refuses_a_deny_list_that_is_not_a_list(deny):
    launch = adapter().build_launch(spec(write_deny=("tests/**",)))
    settings = settings_of(launch)
    settings["permissions"]["deny"] = deny
    assert pc.WRITE_DENY_MISSING in codes(adapter().precheck(with_settings(launch, settings)))


def test_precheck_refuses_an_unclean_glob_on_a_hand_built_launch():
    launch = adapter().build_launch(spec(write_deny=("tests/**",)))
    bad = dataclasses.replace(launch, write_deny=("/etc/**",))
    assert pc.WRITE_DENY_MISSING in codes(adapter().precheck(bad))


def test_extra_settings_cannot_drop_the_rules():
    extra = {"permissions": {"deny": ["Read(//orch-test/more/**)"]}}
    launch = adapter().build_launch(spec(write_deny=GLOBS, extra_settings=extra))
    deny = settings_of(launch)["permissions"]["deny"]
    assert "Read(//orch-test/more/**)" in deny and set(write_deny_rules(WORK, GLOBS)) <= set(deny)
    assert pc.WRITE_DENY_MISSING not in codes(adapter().precheck(launch))


@pytest.mark.parametrize("role", [Role.R0, Role.COMMANDER])
def test_write_deny_is_for_r1_only(role):
    with pytest.raises(ValueError, match="R1"):
        adapter().build_launch(spec(role, write_deny=("tests/**",)))


def test_no_write_deny_no_rules():
    launch = adapter().build_launch(spec())
    assert launch.write_deny == ()
    assert not [r for r in settings_of(launch)["permissions"]["deny"] if r.startswith(f"Edit(/{WORK}/")]


# --------------------------------------------------------------------------- classification


def test_a_refused_write_does_not_end_the_run():
    """A claude R1 run whose write was refused by a deny rule finishes like any other: the
    denial is informational, the post-run checks decide (§5, classify rule 3)."""
    a = adapter()
    lines = [
        {
            "type": "system",
            "subtype": "init",
            "session_id": "s1",
            "apiKeySource": "none",
            "claude_code_version": "2.1.337",
            "cwd": str(WORK),
            "tools": list(cl.R1_TOOLS),
            "mcp_servers": [],
            "model": "claude-test-model",
            "permissionMode": "default",
        },
        {
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "tu1",
                        "name": "Write",
                        "input": {"file_path": f"{WORK}/tests/test_new.py", "content": "x"},
                    }
                ],
            },
        },
        {  # synthetic wording; the paid check records the real one
            "type": "user",
            "message": {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "tu1",
                        "is_error": True,
                        "content": "Permission to use Write has been denied.",
                    }
                ],
            },
        },
        {
            "type": "result",
            "subtype": "success",
            "is_error": False,
            "result": "done",
            "permission_denials": [
                {"tool_name": "Write", "tool_use_id": "tu1", "tool_input": {"file_path": "tests/test_new.py"}}
            ],
        },
    ]
    events = [e for line in lines for e in a.parse_stdout_line(json.dumps(line))]
    got = classify(events, RunFacts(harness="claude", exit_code=0, tool_calls=1), now=0.0)
    assert got.outcome is Outcome.SUCCEEDED and not got.counts_as_failure
    assert "permission denials (informational)" in got.reason
