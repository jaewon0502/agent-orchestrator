"""scripts/lane_guard.py: lane ownership, doc sections, per-commit authors, contract notes.

Each test builds a small git repository with its own lane map; nothing touches this
repository's history or the network. The merge-commit tests need git >= 2.38
(``git merge-tree --write-tree``).
"""

from __future__ import annotations

import importlib.util
import io
import json
import os
import re
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "lane_guard.py"
_spec = importlib.util.spec_from_file_location("lane_guard", SCRIPT)
assert _spec and _spec.loader
lg = importlib.util.module_from_spec(_spec)
sys.modules["lane_guard"] = lg
_spec.loader.exec_module(lg)

LANES = """
[settings]
contract_version_file = "src/orch/contract/__init__.py"
contract_changes_dir = "src/orch/contract/changes"
review_heading = "Cross-vendor review"
cross_import_free = ["tests/contract/**"]

[teams.a]
name = "Team A"
logins = ["alice"]
emails = ["1+alice@users.noreply.github.com"]

[teams.b]
name = "Team B"
logins = ["bob"]
emails = ["bob@example.invalid"]

[lanes.contract]
team = "both"
frozen = true
title = "contract"

[lanes.infra]
team = "both"
title = "infra"

[lanes.a1]
team = "a"
title = "commander core"

[lanes.a2]
team = "a"
title = "runtime"

[lanes.b1]
team = "b"
title = "boundary"

[[rule]]
pattern = "**"
lane = "a2"

[[rule]]
lane = "a1"
patterns = ["src/orch/commander/**", "tests/test_commander_*.py"]

[[rule]]
lane = "b1"
patterns = ["src/orch/commander/views.py", "tests/test_commander_views*.py", "tests/fakes_b.py"]

[[rule]]
lane = "infra"
patterns = [".github/**", "tests/fakes/**"]

[[rule]]
lane = "contract"
patterns = ["src/orch/contract/**", "src/orch/model.py"]

[[doc]]
path = "DESIGN.md"
sections = { "16" = "a1", "4.8" = "b1", "4.9" = "b1" }
"""

DESIGN = """# Title

## 4. Router

### 4.7 CLI versions
text a2
more a2

### 4.8 Codex
text b1

## 16. Commander

### 16.4 Validation
text a1
<!-- lane:b1 -->
wrap rules b1
<!-- /lane -->

```toml
## 99. not a heading
```
tail a1
"""

MODEL = """from enum import StrEnum


class Kind(StrEnum):
    A = "a"


LIMIT = 3
"""

BASE_FILES = {
    "src/orch/commander/validate.py": "V = 1\n",
    "src/orch/commander/views.py": 'W = 1\nFEATURES = ("views.basic",)\nREADY = frozenset({"views.basic"})\n',
    "src/orch/model.py": MODEL,
    "src/orch/contract/__init__.py": '"""contract"""\n',
    "src/orch/contract/changes/20261208-c1.md": "kind: breaking\nC1\n",
    "src/orch/router.py": "R = 1\n",
    "tests/test_commander_validate.py": "def test_v():\n    pass\n",
    "DESIGN.md": DESIGN,
}

ALICE = "1+alice@users.noreply.github.com"
BOB = "bob@example.invalid"
STRANGER = "someone@example.com"
REVIEW = "## Cross-vendor review\nCodex (model x): two findings, both fixed in the second commit.\n"


def git(root: Path, *args: str, email: str = ALICE) -> str:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": email.split("@")[0],
        "GIT_AUTHOR_EMAIL": email,
        "GIT_COMMITTER_NAME": email.split("@")[0],
        "GIT_COMMITTER_EMAIL": email,
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_NOSYSTEM": "1",
    }
    return subprocess.run(
        ["git", "-C", str(root), *args], check=True, capture_output=True, text=True, env=env
    ).stdout


def write(root: Path, files: dict[str, str | None]) -> None:
    for rel, text in files.items():
        p = root / rel
        if text is None:
            p.unlink()
            continue
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text, encoding="utf-8")


@pytest.fixture
def repo(tmp_path: Path) -> Path:
    root = tmp_path / "r"
    root.mkdir()
    git(root, "init", "-q", "-b", "main")
    write(root, BASE_FILES)
    git(root, "add", "-A")
    git(root, "commit", "-qm", "base")
    return root


def commit(root: Path, files: dict[str, str | None], email: str, msg: str = "change") -> None:
    write(root, files)
    git(root, "add", "-A", email=email)
    git(root, "commit", "-qm", msg, email=email)


def check(root: Path, branch: str, author: str | None = None, body: str | None = REVIEW) -> lg.Report:
    return lg.check_pr(lg.load_map(LANES), lg.Git(root), "main", "HEAD", branch, author, None, body)


def on_branch(root: Path, branch: str) -> None:
    git(root, "checkout", "-qb", branch)


def design(root: Path) -> str:
    return (root / "DESIGN.md").read_text(encoding="utf-8")


# --------------------------------------------------------------------------- map and sections


def test_globs_follow_codeowners_semantics():
    assert lg.compile_glob("**").match("a/b/c.py")
    assert lg.compile_glob("src/orch/commander/**").match("src/orch/commander/x/y.py")
    assert lg.compile_glob("tests/test_x*.py").match("tests/test_xyz.py")
    assert not lg.compile_glob("tests/test_x*.py").match("tests/sub/test_xyz.py")
    assert lg.compile_glob("**/AGENTS.md").match("AGENTS.md")
    assert lg.compile_glob("**/AGENTS.md").match("a/b/AGENTS.md")
    assert lg.compile_glob("docs/").match("docs/ux/a.md")
    with pytest.raises(lg.LaneMapError):
        lg.compile_glob("src/?.py")


def test_last_matching_rule_wins():
    lmap = lg.load_map(LANES)
    assert lmap.lane_of("src/orch/commander/validate.py").id == "a1"
    assert lmap.lane_of("src/orch/commander/views.py").id == "b1"
    assert lmap.lane_of("src/orch/contract/x.py").id == "contract"
    assert lmap.lane_of("anything/else.txt").id == "a2"


def test_lane_map_needs_a_catch_all_first_rule():
    broken = LANES.replace('pattern = "**"\nlane = "a2"', 'pattern = "src/**"\nlane = "a2"')
    with pytest.raises(lg.LaneMapError):
        lg.load_map(broken)


def test_lane_map_refuses_personal_emails():
    with pytest.raises(lg.LaneMapError, match="no-reply"):
        lg.load_map(LANES.replace('"bob@example.invalid"', '"bob@gmail.com"'))


def test_sections_fences_and_blocks():
    lmap = lg.load_map(LANES)
    owners = lg.doc_line_lanes(lmap, "DESIGN.md", DESIGN)
    by_text = {line: owners[i] for i, line in enumerate(DESIGN.splitlines())}
    assert by_text["text a2"] == ("a2", "4.7")
    assert by_text["text b1"] == ("b1", "4.8")
    assert by_text["text a1"] == ("a1", "16.4")
    assert by_text["wrap rules b1"] == ("b1", "16.4")
    assert by_text["## 99. not a heading"] == ("a1", "16.4")
    assert by_text["tail a1"] == ("a1", "16.4")


def test_unnumbered_heading_takes_its_parent_number():
    text = "# T\n\n## 14. Phases\n\n### P1b commander\nx\n### P1c limits\ny\n"
    sids = [sid for sid, _ in lg.line_sections(text.splitlines())]
    assert sids[5] == "14/P1b commander"
    spec = lg.DocSpec("D.md", (("14/P1b", "a1"),))
    assert lg.section_lane(spec, "14/P1b commander", "a2") == "a1"
    assert lg.section_lane(spec, "14/P1c limits", "a2") == "a2"
    assert lg.section_lane(lg.DocSpec("D.md", (("1", "b1"),)), "16.4", "a2") == "a2"


def test_unchanged_line_pairs_follow_the_hunks():
    # old: 5 lines; insert 2 after line 3, delete old line 5
    diff = "@@ -3,0 +4,2 @@\n+x\n+y\n@@ -5 +6,0 @@\n-e\n"
    assert lg.unchanged_lines(diff, 5) == [(1, 1), (2, 2), (3, 3), (4, 6)]


# --------------------------------------------------------------------------- PR checks: paths


def test_own_lane_passes(repo: Path):
    on_branch(repo, "b/b1/views")
    commit(
        repo,
        {
            "src/orch/commander/views.py": BASE_FILES["src/orch/commander/views.py"] + "X = 2\n",
            "tests/test_commander_views.py": "x = 1\n",
        },
        BOB,
    )
    report = check(repo, "b/b1/views", "bob")
    assert report.ok, report.violations


def test_other_team_file_fails(repo: Path):
    on_branch(repo, "b/b1/views")
    commit(repo, {"src/orch/commander/validate.py": "V = 2\n"}, BOB)
    report = check(repo, "b/b1/views", "bob")
    assert any("validate.py" in v and "Team A" in v for v in report.violations)


def test_new_file_outside_the_lane_fails(repo: Path):
    on_branch(repo, "b/b1/helper")
    commit(repo, {"src/orch/helper_b.py": "x = 1\n"}, BOB)
    report = check(repo, "b/b1/helper", "bob")
    assert any("src/orch/helper_b.py" in v for v in report.violations)


def test_rename_counts_both_paths(repo: Path):
    on_branch(repo, "b/b1/move")
    git(repo, "mv", "src/orch/commander/views.py", "src/orch/views_moved.py", email=BOB)
    git(repo, "commit", "-qm", "move", email=BOB)
    report = check(repo, "b/b1/move", "bob")
    assert any("views_moved.py" in v for v in report.violations)


def test_fixup_commit_by_the_owning_team_passes(repo: Path):
    on_branch(repo, "b/b1/views")
    commit(repo, {"tests/test_commander_views.py": "x = 3\n"}, BOB)
    fix = {"tests/test_commander_validate.py": "def test_v():\n    assert True\n"}
    commit(repo, fix, ALICE, "fix-up by A")
    assert check(repo, "b/b1/views", "bob").ok


def test_fixup_commit_mixing_lanes_fails(repo: Path):
    on_branch(repo, "b/b1/views")
    commit(repo, {"tests/test_commander_views.py": "x = 3\n", "src/orch/router.py": "R = 9\n"}, ALICE)
    report = check(repo, "b/b1/views", "bob")
    assert any("test_commander_views.py" in v and "Team B" in v for v in report.violations)


def test_author_must_belong_to_the_branch_team(repo: Path):
    on_branch(repo, "b/b1/views")
    commit(repo, {"tests/test_commander_views.py": "x = 4\n"}, ALICE)
    report = check(repo, "b/b1/views", "alice")
    assert any("PR author 'alice'" in v for v in report.violations)


@pytest.mark.parametrize("branch", ["feature/x", "b/a1/x", "b/zz/x", "b/b1", "c/"])
def test_bad_branch_names(repo: Path, branch: str):
    report = check(repo, branch, "bob")
    assert report.violations and "branch" in report.violations[0]


def test_placeholder_logins_turn_off_the_author_check(repo: Path):
    lmap = lg.load_map(LANES.replace('["alice"]', '["TEAM_A_LOGIN"]'))
    on_branch(repo, "b/b1/views")
    commit(repo, {"tests/test_commander_views.py": "x = 7\n"}, BOB)
    report = lg.check_pr(lmap, lg.Git(repo), "main", "HEAD", "b/b1/views", "mallory", None, REVIEW)
    assert report.ok and any("placeholders" in n for n in report.notes)


def test_review_section_is_a_note_not_a_failure(repo: Path):
    on_branch(repo, "b/b1/views")
    commit(repo, {"tests/test_commander_views.py": "x = 5\n"}, BOB)
    template = "## Cross-vendor review\n<!-- tool, model, findings, what changed -->\n- \n"
    report = check(repo, "b/b1/views", "bob", body=template)
    assert report.ok and any("Cross-vendor review" in n for n in report.notes)
    assert lg.review_section_ok(REVIEW, "Cross-vendor review")


# --------------------------------------------------------------------------- c/ branches


def test_c_branch_does_not_open_the_other_teams_lanes(repo: Path):
    on_branch(repo, "c/anything")
    commit(repo, {"src/orch/commander/views.py": "W = 0\n", "src/orch/router.py": "R = 0\n"}, ALICE)
    report = check(repo, "c/anything", "alice")
    assert any("views.py" in v and "Team B" in v for v in report.violations)
    assert not any("router.py" in v for v in report.violations)


def test_c_branch_with_stubs_pushed_by_their_owner_passes(repo: Path):
    on_branch(repo, "c/p1b-contract")
    commit(
        repo,
        {
            "src/orch/contract/ports.py": "P = 1\n",
            "src/orch/contract/changes/20261209-ports.md": "kind: additive\nports\n",
            "src/orch/router.py": "R = 2\n",
        },
        ALICE,
    )
    commit(repo, {"src/orch/commander/link.py": "L = 1\n", "tests/fakes_b.py": "F = 1\n"}, ALICE)
    report = check(repo, "c/p1b-contract", "alice")
    assert any("fakes_b.py" in v for v in report.violations)  # b1 file written by Team A
    git(repo, "reset", "-q", "--hard", "HEAD~1")
    commit(repo, {"tests/fakes_b.py": "F = 1\n"}, BOB, "b1 stub by Team B")
    assert check(repo, "c/p1b-contract", "alice").ok


def test_c_branch_commit_by_an_unknown_author_fails(repo: Path):
    on_branch(repo, "c/infra")
    commit(repo, {".github/x.yml": "a: 1\n"}, STRANGER)
    assert any("cannot tell which team" in v for v in check(repo, "c/infra").violations)
    assert check(repo, "c/infra", "alice").ok  # the PR author's team stands in


# --------------------------------------------------------------------------- contract


def test_contract_needs_a_c_branch(repo: Path):
    on_branch(repo, "a/a1/limit")
    commit(
        repo,
        {
            "src/orch/model.py": MODEL.replace("LIMIT = 3", "LIMIT = 4"),
            "src/orch/contract/changes/20261209-limit.md": "kind: additive\nlimit\n",
        },
        ALICE,
    )
    report = check(repo, "a/a1/limit", "alice")
    assert any("c/<topic>" in v for v in report.violations)


def test_contract_change_needs_a_note(repo: Path):
    on_branch(repo, "c/enum")
    commit(repo, {"src/orch/model.py": MODEL.replace("LIMIT = 3", "LIMIT = 4")}, ALICE)
    report = check(repo, "c/enum", "alice")
    assert any("add a note" in v for v in report.violations)
    commit(repo, {"src/orch/contract/changes/20261209-enum.md": "kind: breaking\nLIMIT 4\n"}, ALICE)
    assert check(repo, "c/enum", "alice").ok


def test_note_needs_a_kind_line(repo: Path):
    on_branch(repo, "c/enum")
    commit(
        repo,
        {
            "src/orch/model.py": MODEL.replace("LIMIT = 3", "LIMIT = 4"),
            "src/orch/contract/changes/20261209-enum.md": "LIMIT 4\n",
        },
        ALICE,
    )
    assert any("first line" in v for v in check(repo, "c/enum", "alice").violations)


def test_notes_are_never_edited(repo: Path):
    on_branch(repo, "c/history")
    commit(repo, {"src/orch/contract/changes/20261208-c1.md": "kind: additive\nrewritten\n"}, ALICE)
    assert any("never edited" in v for v in check(repo, "c/history", "alice").violations)


def test_new_enum_member_on_a_lane_branch_passes_with_an_additive_note(repo: Path):
    on_branch(repo, "a/a2/notice")
    grown = MODEL.replace('    A = "a"\n', '    A = "a"\n    B = "b"\n')
    commit(repo, {"src/orch/model.py": grown}, ALICE)
    assert any("add a note" in v for v in check(repo, "a/a2/notice", "alice").violations)
    commit(repo, {"src/orch/contract/changes/20261209-kind-b.md": "kind: additive\nKind.B\n"}, ALICE)
    report = check(repo, "a/a2/notice", "alice")
    assert report.ok, report.violations
    assert any("new enum members only" in n for n in report.notes)


def test_breaking_note_on_a_lane_branch_fails(repo: Path):
    on_branch(repo, "a/a2/notice")
    grown = MODEL.replace('    A = "a"\n', '    A = "a"\n    B = "b"\n')
    commit(
        repo,
        {
            "src/orch/model.py": grown,
            "src/orch/contract/changes/20261209-kind-b.md": "kind: breaking\nKind.B\n",
        },
        ALICE,
    )
    assert any("breaking" in v for v in check(repo, "a/a2/notice", "alice").violations)


@pytest.mark.parametrize(
    "new",
    [
        MODEL.replace('    A = "a"\n', '    A = "z"\n'),  # changed value
        MODEL + "\nEXTRA = 1\n",  # new module-level statement
        MODEL.replace('    A = "a"\n', '    A = "a"\n\n    def f(self):\n        return 1\n'),
    ],
)
def test_additive_only_refuses_anything_but_new_members(new: str):
    assert not lg.additive_only(MODEL, new)
    assert lg.additive_only(MODEL, MODEL.replace('    A = "a"\n', '    A = "a"\n    B = "b"\n'))
    assert lg.additive_only(MODEL, MODEL.replace('    A = "a"\n', '    B = "b"\n    A = "a"\n'))


def test_additive_only_keeps_auto_numbering():
    old = "from enum import IntEnum, auto\n\n\nclass N(IntEnum):\n    A = auto()\n    B = auto()\n"
    assert lg.additive_only(old, old + "    C = auto()\n")
    assert not lg.additive_only(old, old.replace("    B = auto()\n", "    X = auto()\n    B = auto()\n"))


# --------------------------------------------------------------------------- merges


def test_clean_merge_from_main_passes(repo: Path):
    on_branch(repo, "b/b1/views")
    commit(repo, {"tests/test_commander_views.py": "x = 6\n"}, BOB)
    git(repo, "checkout", "-q", "main")
    commit(repo, {"src/orch/router.py": "R = 7\n"}, ALICE)
    git(repo, "checkout", "-q", "b/b1/views")
    git(repo, "merge", "-q", "--no-edit", "main", email=BOB)
    report = check(repo, "b/b1/views", "bob")
    assert report.ok, report.violations


def test_merge_commit_carrying_its_own_edit_fails(repo: Path):
    on_branch(repo, "b/b1/evil")
    commit(repo, {"tests/test_commander_views.py": "x = 6\n"}, BOB)
    git(repo, "checkout", "-q", "main")
    commit(repo, {"src/orch/model.py": MODEL.replace("LIMIT = 3", "LIMIT = 5")}, ALICE)
    git(repo, "checkout", "-q", "b/b1/evil")
    git(repo, "merge", "-q", "--no-commit", "main", email=BOB)
    write(repo, {"src/orch/router.py": "R = 666\n"})
    git(repo, "add", "-A", email=BOB)
    git(repo, "commit", "-qm", "merge main", email=BOB)
    report = check(repo, "b/b1/evil", "bob")
    assert any("router.py" in v for v in report.violations)


# --------------------------------------------------------------------------- docs


def test_doc_lines_by_section(repo: Path):
    on_branch(repo, "b/b1/doc")
    commit(repo, {"DESIGN.md": DESIGN.replace("text b1", "text b1 changed")}, BOB)
    assert check(repo, "b/b1/doc", "bob").ok
    commit(repo, {"DESIGN.md": design(repo).replace("wrap rules b1", "wrap v2")}, BOB)
    assert check(repo, "b/b1/doc", "bob").ok
    commit(repo, {"DESIGN.md": design(repo).replace("text a1", "text a1 by b")}, BOB)
    report = check(repo, "b/b1/doc", "bob")
    assert any("§16.4" in v for v in report.violations)


def test_deleting_lines_of_another_section_fails(repo: Path):
    on_branch(repo, "b/b1/del")
    commit(repo, {"DESIGN.md": DESIGN.replace("text a2\n", "")}, BOB)
    report = check(repo, "b/b1/del", "bob")
    assert any("§4.7" in v for v in report.violations)


def test_self_granted_lane_block_fails(repo: Path):
    on_branch(repo, "b/b1/grant")
    block = "more a2\n<!-- lane:b1 -->\nmine\n<!-- /lane -->\n"
    commit(repo, {"DESIGN.md": DESIGN.replace("more a2\n", block)}, BOB)
    report = check(repo, "b/b1/grant", "bob")
    assert any("lane marker" in v for v in report.violations)


def test_lane_block_granted_on_a_c_branch_passes(repo: Path):
    on_branch(repo, "c/grant-b1")
    commit(
        repo, {"DESIGN.md": DESIGN.replace("more a2\n", "more a2\n<!-- lane:b1 -->\n<!-- /lane -->\n")}, ALICE
    )
    assert check(repo, "c/grant-b1", "alice").ok


def test_heading_that_takes_existing_lines_fails(repo: Path):
    on_branch(repo, "b/b1/steal")
    commit(repo, {"DESIGN.md": DESIGN.replace("text a2\n", "text a2\n### 4.9 Mine\n")}, BOB)
    report = check(repo, "b/b1/steal", "bob")
    assert any("change lane" in v for v in report.violations)


def test_heading_inside_another_teams_section_fails(repo: Path):
    on_branch(repo, "a/a2/usage")
    commit(repo, {"DESIGN.md": DESIGN.replace("text b1\n", "text b1\n### 4.8b Mine\nnew a2 text\n")}, ALICE)
    report = check(repo, "a/a2/usage", "alice")
    assert any("new heading inside §4.8" in v for v in report.violations)


def test_reserved_heading_with_only_new_lines_passes(repo: Path):
    on_branch(repo, "b/b1/reserved")
    commit(repo, {"DESIGN.md": DESIGN.replace("text b1\n", "text b1\n\n### 4.9 Proxy\nnew b1 text\n")}, BOB)
    report = check(repo, "b/b1/reserved", "bob")
    assert report.ok, report.violations


def test_reserved_heading_at_the_end_of_another_section_passes(repo: Path):
    on_branch(repo, "b/b1/reserved")
    text = DESIGN.replace("more a2\n\n", "more a2\n\n### 4.9 Proxy\nnew b1 text\n\n")
    commit(repo, {"DESIGN.md": text}, BOB)
    report = check(repo, "b/b1/reserved", "bob")
    assert report.ok, report.violations


def test_reserved_heading_of_the_other_team_fails(repo: Path):
    on_branch(repo, "a/a2/reserved")
    text = DESIGN.replace("more a2\n\n", "more a2\n\n### 4.9 Proxy\nnew text\n\n")
    commit(repo, {"DESIGN.md": text}, ALICE)
    report = check(repo, "a/a2/reserved", "alice")
    assert any("§4.9" in v and "Team B" in v for v in report.violations)


def test_fence_that_hides_a_heading_fails(repo: Path):
    on_branch(repo, "a/a2/fence")
    commit(
        repo,
        {"DESIGN.md": DESIGN.replace("more a2\n", "more a2\n```\n").replace("text b1\n", "text b1\n```\n")},
        ALICE,
    )
    report = check(repo, "a/a2/fence", "alice")
    assert report.violations


def test_owning_team_may_retitle_its_heading(repo: Path):
    on_branch(repo, "a/a1/title")
    commit(repo, {"DESIGN.md": DESIGN.replace("### 16.4 Validation", "### 16.4 Validation (v5)")}, ALICE)
    report = check(repo, "a/a1/title", "alice")
    assert report.ok, report.violations


# --------------------------------------------------------------------------- features, test names


def test_ready_ids_never_go_away(repo: Path):
    on_branch(repo, "b/b1/ready")
    shrunk = 'W = 1\nFEATURES = ("views.basic",)\nREADY = frozenset()\n'
    commit(repo, {"src/orch/commander/views.py": shrunk}, BOB)
    report = check(repo, "b/b1/ready", "bob")
    assert any("READY lost views.basic" in v for v in report.violations)


def test_duplicate_test_file_names_fail(repo: Path):
    on_branch(repo, "a/a1/dup")
    commit(repo, {"tests/contract/team_a/test_commander_validate.py": "x = 1\n"}, ALICE)
    report = check(repo, "a/a1/dup", "alice")
    assert any("used twice" in v for v in report.violations)


# --------------------------------------------------------------------------- CODEOWNERS, imports


def test_codeowners_lists_both_teams_and_round_trips():
    lmap = lg.load_map(LANES)
    text = lg.codeowners_text(lmap)
    assert "* @alice @bob" in text
    assert "/src/orch/commander/views.py @bob @alice" in text
    assert "/DESIGN.md @alice @bob" in text
    other = lg.load_map(LANES.replace("[settings]", '[settings]\ncodeowners_mode = "other"'))
    assert "/src/orch/commander/views.py @alice\n" in lg.codeowners_text(other)


def test_cross_imports_flag_modules_and_test_helpers_of_the_other_team(repo: Path):
    commit(
        repo,
        {
            "src/orch/__init__.py": "",
            "src/orch/commander/__init__.py": "",
            "tests/test_commander_views_x.py": "from orch.commander import validate\n",
            "tests/test_commander_views_y.py": "from test_commander_validate import test_v\n",
            "tests/test_commander_views_z.py": "from fakes.world import World\n",
            "tests/fakes/world.py": "World = 1\n",
            "tests/contract/test_ok.py": "from orch.commander import validate\n",
        },
        ALICE,
    )
    pairs = lg.cross_imports(lg.load_map(LANES), lg.Git(repo), "HEAD")
    assert pairs == [
        ("tests/test_commander_views_x.py", "src/orch/commander/validate.py"),
        ("tests/test_commander_views_y.py", "tests/test_commander_validate.py"),
    ]


def test_grandfather_list_only_shrinks(repo: Path, tmp_path: Path, capsys: pytest.CaptureFixture[str]):
    allow = ".github/lane-cross-imports.txt"
    commit(repo, {allow: "a.py -> b.py\n"}, ALICE)
    base = git(repo, "rev-parse", "HEAD").strip()
    commit(repo, {allow: "a.py -> b.py\nc.py -> d.py\n"}, ALICE)
    config = tmp_path / "lanes.toml"
    config.write_text(LANES, encoding="utf-8")
    args = ["--root", str(repo), "--config", str(config), "cross-imports", "--rev", "HEAD"]
    args += ["--base-rev", base]
    assert lg.main(args) == 1
    assert "only shrinks" in capsys.readouterr().out


# --------------------------------------------------------------------------- lines as git counts them


@pytest.mark.parametrize("sep", ["\r", "\x0b", "\x0c", "\x1c", "\x85", "\u2028", "\u2029"])
def test_line_numbers_follow_git_newlines_only(repo: Path, sep: str):
    # Python's splitlines (and text-mode reads, for "\r") see extra lines where git sees one,
    # so line numbers from git diff would land five lines too high, in Team B's own section.
    on_branch(repo, "c/x")
    raw = (repo / "DESIGN.md").read_bytes()
    (repo / "DESIGN.md").write_bytes(raw.replace(b"text b1", b"text b1" + sep.encode() * 5))
    git(repo, "commit", "-qam", "own line", email=BOB)
    raw = (repo / "DESIGN.md").read_bytes()
    (repo / "DESIGN.md").write_bytes(raw.replace(b"text a1", b"text a1 x"))
    git(repo, "commit", "-qam", "edit a1", email=BOB)
    assert any("§16.4" in v and "Team A" in v for v in check(repo, "c/x", "bob").violations)


def test_odd_author_email_is_a_violation_not_a_crash(repo: Path):
    on_branch(repo, "c/infra")
    commit(repo, {".github/x.yml": "a: 1\n"}, "odd\u2028name@example.com")
    assert any("cannot tell which team" in v for v in check(repo, "c/infra").violations)


def test_nul_byte_does_not_hide_a_doc_edit(repo: Path):
    # A NUL byte makes git call the doc binary: no hunk, so no line was checked. The second
    # commit takes the NUL out again and leaves only the edit of Team A's line.
    on_branch(repo, "b/b1/x")
    sneaky = design(repo).replace("# Title", "# Title\x00").replace("text a1", "text a1 x")
    commit(repo, {"DESIGN.md": sneaky}, BOB)
    commit(repo, {"DESIGN.md": design(repo).replace("\x00", "")}, BOB)
    report = check(repo, "b/b1/x", "bob")
    assert any("§16.4" in v and "Team A" in v for v in report.violations)
    assert any("NUL" in v for v in report.violations)


@pytest.mark.parametrize("config", [("diff.external", "true"), ("diff.hide.textconv", "true")])
def test_local_diff_config_does_not_hide_doc_lines(repo: Path, config: tuple[str, str]):
    (repo / ".git" / "info").mkdir(exist_ok=True)
    (repo / ".git" / "info" / "attributes").write_text("DESIGN.md diff=hide\n", encoding="utf-8")
    git(repo, "config", *config)
    on_branch(repo, "b/b1/x")
    commit(repo, {"DESIGN.md": DESIGN.replace("text a1", "text a1 x")}, BOB)
    assert any("§16.4" in v and "Team A" in v for v in check(repo, "b/b1/x", "bob").violations)


def test_doc_change_that_git_shows_no_line_of_fails(repo: Path, monkeypatch: pytest.MonkeyPatch):
    on_branch(repo, "b/b1/x")
    commit(repo, {"DESIGN.md": DESIGN.replace("text a1", "text a1 x")}, BOB)
    binary = "Binary files a/DESIGN.md and b/DESIGN.md differ\n"
    monkeypatch.setattr(lg.Git, "diff0", lambda self, a, b, path: binary)
    assert any("no changed line" in v for v in check(repo, "b/b1/x", "bob").violations)


# --------------------------------------------------------------------------- lane markers


def test_inline_lane_marker_is_text_not_structure(repo: Path):
    # A marker that shares its line with text no longer skips that line's ownership check.
    on_branch(repo, "c/x")
    commit(repo, {"DESIGN.md": design(repo).replace("text a1\n", "text a1\nnew <!-- /lane -->\n")}, BOB)
    assert any("§16.4" in v and "Team A" in v for v in check(repo, "c/x", "bob").violations)


def test_inline_lane_marker_does_not_open_a_block():
    lmap = lg.load_map(LANES)
    text = DESIGN.replace("text a2\n", "text a2 <!-- lane:b1 -->\n")
    owners = lg.doc_line_lanes(lmap, "DESIGN.md", text)
    by_text = {line: owners[i] for i, line in enumerate(text.splitlines())}
    assert by_text["more a2"] == ("a2", "4.7")
    assert by_text["text b1"] == ("b1", "4.8")


def test_lane_marker_on_its_own_line_allows_blanks_and_crlf():
    lmap = lg.load_map(LANES)
    spaced = DESIGN.replace("<!-- lane:b1 -->", "  <!-- lane:b1 -->\t")
    for text in (spaced, spaced.replace("\n", "\r\n")):
        owners = lg.doc_line_lanes(lmap, "DESIGN.md", text)
        by_text = {line.strip(): owners[i] for i, line in enumerate(text.splitlines())}
        assert by_text["wrap rules b1"] == ("b1", "16.4")
        assert by_text["tail a1"] == ("a1", "16.4")


# --------------------------------------------------------------------------- additive enum members


@pytest.mark.parametrize(
    "stmt",
    [
        "_missing_ = classmethod(lambda cls, v: cls.A)",  # Kind("zzz") would return Kind.A
        "__str__ = lambda self: 'x'",
        "_generate_next_value_ = staticmethod(lambda *a: 'x')",
        "helper = staticmethod(lambda: 1)",
        "B = __import__('os').getcwd()",  # runs code at import
        "B = A",  # an alias, not a new member
        "B = 'a'",  # an alias by value
        "B = 'b'\n    C = 'b'",  # C is an alias of the new B
        "B = ...",
        "b = 'b'",
        "A = 'b'",  # rebinds an existing name
    ],
)
def test_additive_only_refuses_hooks_aliases_and_code(stmt: str):
    assert not lg.additive_only(MODEL, MODEL.replace('    A = "a"\n', f'    A = "a"\n    {stmt}\n'))


def test_additive_only_wants_auto_in_a_class_numbered_with_auto():
    old = "from enum import IntEnum, auto\n\n\nclass N(IntEnum):\n    A = auto()\n    B = auto()\n"
    assert not lg.additive_only(old, old + "    C = 2\n")  # auto() gave B the value 2: an alias
    assert lg.additive_only(old, old + "    C = auto()\n")


# --------------------------------------------------------------------------- cross-team test imports


def test_cross_imports_follow_from_package_import_module_and_tests_prefix(repo: Path):
    extra = '\n[[rule]]\nlane = "b1"\npatterns = ["tests/fakes/fake_b.py"]\n'
    commit(
        repo,
        {
            "tests/fakes/__init__.py": "",
            "tests/fakes/fake_b.py": "X = 1\n",
            "tests/test_commander_e1.py": "from fakes import fake_b\n",
            "tests/test_commander_e2.py": "import tests.fakes.fake_b\n",
            "tests/test_commander_e3.py": "from tests.fakes.fake_b import X\n",
            "tests/test_commander_e4.py": "from fakes import World\n",  # a name of the package only
        },
        ALICE,
    )
    pairs = lg.cross_imports(lg.load_map(LANES + extra), lg.Git(repo), "HEAD")
    assert pairs == [
        ("tests/test_commander_e1.py", "tests/fakes/fake_b.py"),
        ("tests/test_commander_e2.py", "tests/fakes/fake_b.py"),
        ("tests/test_commander_e3.py", "tests/fakes/fake_b.py"),
    ]


# --------------------------------------------------------------------------- contract notes


def test_notes_live_directly_in_the_changes_folder(repo: Path):
    lmap = lg.load_map(LANES)
    assert lmap.is_note("src/orch/contract/changes/20261214-x.md")
    assert not lmap.is_note("src/orch/contract/changes/sub/20261214-x.md")
    on_branch(repo, "c/enum")
    nested = {
        "src/orch/model.py": MODEL.replace("LIMIT = 3", "LIMIT = 4"),
        "src/orch/contract/changes/sub/20261214-enum.md": "kind: breaking\nLIMIT 4\n",
    }
    commit(repo, nested, ALICE)
    assert any("add a note" in v for v in check(repo, "c/enum", "alice").violations)


# --------------------------------------------------------------------------- commit authors from GitHub

AGENT = "agent@example.com"  # a coding agent's commit email, linked to the GitHub login "claude"
AGENT_LANES = LANES.replace("[settings]", '[settings]\nagent_logins = ["claude"]')


def head_sha(root: Path) -> str:
    return git(root, "rev-parse", "HEAD").strip()


def empty_commits(root: Path, n: int, email: str) -> None:
    """``n`` empty commits on the current branch, written by one git fast-import run."""
    ref = git(root, "symbolic-ref", "HEAD").strip()
    stream = []
    for i in range(1, n + 1):
        parent = f":{i - 1}" if i > 1 else head_sha(root)
        who = f"x <{email}> {1_700_000_000 + i} +0000"
        stream.append(f"commit {ref}\nmark :{i}\nauthor {who}\ncommitter {who}\ndata 2\nx\nfrom {parent}\n\n")
    env = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
    subprocess.run(
        ["git", "-C", str(root), "fast-import", "--quiet"],
        input="".join(stream),
        text=True,
        check=True,
        env=env,
    )


class FakeGitHub:
    """GitHub's REST answers for one PR: pulls/N/commits stops at 250 commits, as GitHub's
    does; compare pages through all of them. ``logins`` maps a sha to its author login."""

    def __init__(self, shas: list[str], logins: dict[str, str | None], total: int | None = None):
        self.items = [{"sha": s, "author": {"login": logins[s]} if logins.get(s) else None} for s in shas]
        self.total = len(shas) if total is None else total
        self.urls: list[str] = []

    def __call__(self, req, timeout: float = 0) -> io.BytesIO:
        url = req.full_url
        self.urls.append(url)
        page, per = (int(re.search(rf"[?&]{k}=(\d+)", url).group(1)) for k in ("page", "per_page"))
        if "/pulls/" in url:
            body: object = self.items[:250][(page - 1) * per : page * per]
        else:
            body = {"total_commits": self.total, "commits": self.items[(page - 1) * per : page * per]}
        return io.BytesIO(json.dumps(body).encode())


def ci_check(
    root: Path,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    fake: FakeGitHub,
    branch: str,
    author: str,
    commits: int | None = None,
) -> int:
    """Run check-pr as guard.yml does: an event file, a token, and GitHub answering through ``fake``."""
    base = git(root, "rev-parse", "main").strip()
    pr = {"head": {"ref": branch}, "base": {"sha": base}, "user": {"login": author}, "body": REVIEW}
    pr["commits"] = len(fake.items) if commits is None else commits
    event = tmp_path / "event.json"
    event.write_text(json.dumps({"number": 7, "pull_request": pr}), encoding="utf-8")
    config = tmp_path / "lanes.toml"
    config.write_text(LANES, encoding="utf-8")
    monkeypatch.setenv("GITHUB_TOKEN", "t")
    monkeypatch.setenv("GITHUB_REPOSITORY", "o/r")
    monkeypatch.delenv("GITHUB_STEP_SUMMARY", raising=False)
    monkeypatch.setattr(lg.urllib.request, "urlopen", fake)
    args = ["--root", str(root), "--config", str(config), "check-pr", "--event", str(event), "--head", "HEAD"]
    return lg.main(args)


def test_ci_check_reads_the_authors_of_commits_past_250(
    repo: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
):
    # Commit 260 is Bob's (an email the lane map does not list) and edits a Team A file. The
    # PR commits list never shows it, so its author used to be the PR author's team.
    on_branch(repo, "c/big")
    empty_commits(repo, 259, ALICE)
    commit(repo, {"src/orch/commander/validate.py": "V = 2\n"}, "bob@laptop.example.com")
    shas = git(repo, "rev-list", "--reverse", "main..HEAD").split()
    logins = {s: "alice" for s in shas} | {shas[-1]: "bob"}
    fake = FakeGitHub(shas, logins)
    assert ci_check(repo, tmp_path, monkeypatch, fake, "c/big", "alice") == 1
    out = capsys.readouterr().out
    assert "validate.py: lane 'a1' belongs to Team A" in out and "(team b)" in out
    assert all("/compare/" in u for u in fake.urls) and len(fake.urls) == 3


def test_ci_check_fails_when_github_lists_fewer_commits_than_it_counts(
    repo: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
):
    on_branch(repo, "c/infra")
    commit(repo, {".github/x.yml": "a: 1\n"}, ALICE)
    commit(repo, {".github/y.yml": "a: 1\n"}, ALICE)
    shas = git(repo, "rev-list", "--reverse", "main..HEAD").split()
    fake = FakeGitHub(shas, {s: "alice" for s in shas}, total=3)
    assert ci_check(repo, tmp_path, monkeypatch, fake, "c/infra", "alice") == 1
    assert "cannot read the commit authors" in capsys.readouterr().out
    fake = FakeGitHub(shas, {s: "alice" for s in shas})
    assert ci_check(repo, tmp_path, monkeypatch, fake, "c/infra", "alice", commits=3) == 1
    assert ci_check(repo, tmp_path, monkeypatch, fake, "c/infra", "alice") == 0


def test_pr_commit_logins_pages_through_compare(monkeypatch: pytest.MonkeyPatch):
    shas = [f"{i:040d}" for i in range(260)]
    fake = FakeGitHub(shas, {s: "bob" for s in shas[:-1]})
    monkeypatch.setattr(lg.urllib.request, "urlopen", fake)
    logins = lg.pr_commit_logins("o/r", "b", "h", "t", 260)
    assert len(logins) == 260 and logins[shas[0]] == "bob" and logins[shas[-1]] is None
    assert [u.rsplit("/", 1)[1] for u in fake.urls] == [f"b...h?per_page=100&page={p}" for p in (1, 2, 3)]
    with pytest.raises(lg.GitHubError, match="listed 260 commits"):
        lg.pr_commit_logins("o/r", "b", "h", "t", 261)


@pytest.mark.parametrize("login", ["mallory", None, "missing"])
def test_commit_with_no_team_login_fails_in_ci_mode(repo: Path, login: str | None):
    # Before: a commit GitHub links to no team login counted as the PR's (here the author's) team.
    on_branch(repo, "c/p1b")
    commit(repo, {"src/orch/commander/validate.py": "V = 2\n"}, STRANGER)
    logins = {} if login == "missing" else {head_sha(repo): login}
    report = lg.check_pr(lg.load_map(LANES), lg.Git(repo), "main", "HEAD", "c/p1b", "alice", logins, REVIEW)
    assert any("cannot tell which team" in v for v in report.violations), report.violations


@pytest.mark.parametrize(("login", "fails"), [("mallory", True), (None, False)])
def test_a_team_email_counts_only_for_a_commit_github_linked_to_no_login(
    repo: Path, login: str | None, fails: bool
):
    # Before: a login in no team still passed when the commit claimed a team email. A login
    # is GitHub's evidence; the team emails stand in only where GitHub linked no account.
    on_branch(repo, "c/p1b")
    commit(repo, {"src/orch/commander/validate.py": "V = 2\n"}, ALICE)
    report = lg.check_pr(
        lg.load_map(LANES), lg.Git(repo), "main", "HEAD", "c/p1b", "alice", {head_sha(repo): login}, REVIEW
    )
    assert any("cannot tell which team" in v for v in report.violations) is fails, report.violations


@pytest.mark.parametrize(
    ("branch", "author", "path", "team"),
    [
        ("a/a1/x", "alice", "src/orch/commander/validate.py", "a"),
        ("b/b1/x", "bob", "src/orch/commander/views.py", "b"),
        ("c/x", "bob", "src/orch/commander/views.py", "b"),
    ],
)
def test_agent_login_counts_as_the_prs_team(repo: Path, branch: str, author: str, path: str, team: str):
    on_branch(repo, branch)
    commit(repo, {path: BASE_FILES[path] + "X = 2\n"}, AGENT)
    logins = {head_sha(repo): "claude"}
    report = lg.check_pr(
        lg.load_map(AGENT_LANES), lg.Git(repo), "main", "HEAD", branch, author, logins, REVIEW
    )
    assert report.ok, report.violations
    assert f"1 commit(s) by the agent login 'claude': counted as team {team}, the PR's team" in report.notes
    report = lg.check_pr(lg.load_map(LANES), lg.Git(repo), "main", "HEAD", branch, author, logins, REVIEW)
    assert any("'claude' is in no team" in v for v in report.violations)  # not listed: fails


def test_agent_commit_on_a_c_branch_stays_in_the_authors_lanes(repo: Path):
    on_branch(repo, "c/x")
    commit(repo, {"src/orch/commander/validate.py": "V = 2\n"}, AGENT)
    logins = {head_sha(repo): "claude"}
    report = lg.check_pr(lg.load_map(AGENT_LANES), lg.Git(repo), "main", "HEAD", "c/x", "bob", logins, REVIEW)
    assert any("validate.py: lane 'a1' belongs to Team A" in v for v in report.violations)


def test_local_check_labels_the_stand_in_team(repo: Path):
    on_branch(repo, "c/infra")
    commit(repo, {".github/x.yml": "a: 1\n"}, STRANGER)
    report = check(repo, "c/infra", "alice")
    assert report.ok
    assert any("local check" in n and "counted as team a" in n for n in report.notes)


def test_agent_logins_are_not_team_logins():
    with pytest.raises(lg.LaneMapError, match="agent_logins"):
        lg.load_map(LANES.replace("[settings]", '[settings]\nagent_logins = ["Alice"]'))
