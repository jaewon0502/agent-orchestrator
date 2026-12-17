#!/usr/bin/env python3
"""Lane guard: which team may change which file, checked by code (stdlib only).

The lane map is ``.github/lanes.toml``. Each ``[[rule]]`` maps path patterns to a lane;
the last matching pattern wins, as in CODEOWNERS (``**`` any depth, ``*`` one path
segment). Files listed under ``[[doc]]`` are owned by section: a line belongs to the
heading above it (``### 16.4 ...`` is section "16.4"; an unnumbered heading is
"<parent>/<title>", e.g. "14/P1b 지휘관 핵심"), and a ``<!-- lane:b3 -->`` ...
``<!-- /lane -->`` block overrides the section for the lines inside it (each marker on a
line of its own).

Branches name the team and the lane: ``a/<lane>/<topic>`` (Team A), ``b/<lane>/<topic>``
(Team B), ``c/<topic>`` for shared and contract files (either team writes, the other
approves). Every commit of a PR, merge commits included (only the edits a merge adds on
top of the automatic merge), must stay inside its author's lanes, on every branch kind:
``c/`` only adds the right to change shared and contract files. So the owning team can
push a fix-up commit for its own files or sections to the other team's branch, and a
``c/`` PR that needs the other team's stubs gets them as that team's commits.

A commit's team comes from its GitHub author login. In CI the guard reads the login of
every commit of the PR (the compare endpoint, page by page) and fails a commit whose
login is in no team, except the ``agent_logins`` of the lane map (coding agents such as
Claude that both teams commit as), which count as the PR's team: the branch team on
``a/`` and ``b/`` branches, the PR author's team on ``c/``. A local check has no logins:
a commit whose email is listed for no team counts as the PR's team, with a note.

Further checks: headings and lane markers of sectioned docs change only on ``c/``
branches (except a new heading that takes no existing line and belongs to the author's
team); a frozen contract change adds a note under ``contract_changes_dir`` (notes are
never edited); on ``a/`` and ``b/`` branches a frozen file may only gain enum members;
``READY``/``FEATURES`` feature ids never go away; test file names stay unique; test files
import neither the other team's modules nor its test helpers (outside the cross-lane test
paths), and the grandfather list of such imports only shrinks.

    python3 scripts/lane_guard.py audit
    python3 scripts/lane_guard.py owner src/orch/mcp/server.py DESIGN.md:1180
    python3 scripts/lane_guard.py codeowners [--check] [--rev REV]
    python3 scripts/lane_guard.py cross-imports [--rev REV] [--base-rev REV]
    python3 scripts/lane_guard.py check-pr --branch b/b2/codex-adapter --base origin/main --author LOGIN
    python3 scripts/lane_guard.py check-pr --event "$GITHUB_EVENT_PATH" --head refs/remotes/pr/head

In CI the script and the lane map come from the base branch and the PR is only read with
git (never checked out or run). Exit 0: fine. 1: violations. 2: usage or lane-map error.
"""

from __future__ import annotations

import argparse
import ast
import json
import os
import re
import subprocess
import sys
import tomllib
import urllib.error
import urllib.request
from collections import Counter, defaultdict
from collections.abc import Sequence
from dataclasses import dataclass, field
from pathlib import Path

DEFAULT_CONFIG = ".github/lanes.toml"
SHARED = "both"
PLACEHOLDER_PREFIX = "TEAM_"
#: A next character that ends a section key: "16" covers "16", "16.4", "16/...", "16 (v2)".
SECTION_BOUNDARY = "./ ("
MIN_REVIEW_CHARS = 20
#: Commit emails in the public lane map: GitHub no-reply addresses only (``.invalid`` for tests).
EMAIL_RE = re.compile(r"[A-Za-z0-9._%+-]+@(?:users\.noreply\.github\.com|[A-Za-z0-9.-]+\.invalid)")
NOTE_KIND_RE = re.compile(r"kind:\s*(additive|breaking)\s*")
FEATURE_NAMES = ("READY", "FEATURES")
TEST_FILE_RE = re.compile(r"test_[^/]*\.py")


class LaneMapError(Exception):
    """The lane map is malformed (exit 2)."""


class GitHubError(Exception):
    """GitHub's answer does not add up, so the check cannot pass (exit 1)."""


class BranchError(Exception):
    """The branch name does not follow a/<lane>/<topic>, b/<lane>/<topic> or c/<topic>."""


# --------------------------------------------------------------------------- lane map


@dataclass(frozen=True)
class Team:
    id: str
    name: str
    logins: tuple[str, ...]
    emails: tuple[str, ...]
    review_vendor: str

    @property
    def placeholder(self) -> bool:
        return not self.logins or any(x.startswith(PLACEHOLDER_PREFIX) for x in self.logins)


@dataclass(frozen=True)
class Lane:
    id: str
    team: str  # a team id, or SHARED
    title: str
    frozen: bool  # a change needs a contract change note

    @property
    def shared(self) -> bool:
        return self.team == SHARED


@dataclass(frozen=True)
class Rule:
    pattern: str
    lane: str
    regex: re.Pattern[str]


@dataclass(frozen=True)
class DocSpec:
    path: str
    sections: tuple[tuple[str, str], ...]  # (section key, lane id)


@dataclass
class LaneMap:
    teams: dict[str, Team]
    lanes: dict[str, Lane]
    rules: list[Rule]
    docs: dict[str, DocSpec]
    contract_version_file: str
    contract_changes_dir: str
    review_heading: str
    codeowners_path: str
    codeowners_mode: str
    cross_import_allowlist: str
    cross_import_free: tuple[re.Pattern[str], ...]
    cross_import_ok: tuple[re.Pattern[str], ...]
    feature_files: tuple[re.Pattern[str], ...]
    #: Lowercase GitHub logins of coding agents both teams commit as: counted as the PR's team.
    agent_logins: tuple[str, ...] = ()

    def rule_for(self, path: str) -> Rule | None:
        found = None
        for rule in self.rules:
            if rule.regex.match(path):
                found = rule
        return found

    def lane_of(self, path: str) -> Lane:
        rule = self.rule_for(path)
        if rule is None:
            raise LaneMapError(f"no rule owns {path}; add a catch-all '**' rule")
        return self.lanes[rule.lane]

    @property
    def placeholder_logins(self) -> bool:
        return any(t.placeholder for t in self.teams.values())

    def team_of_login(self, login: str | None) -> str | None:
        if not login:
            return None
        for team in self.teams.values():
            if login.lower() in (x.lower() for x in team.logins):
                return team.id
        return None

    def team_of_email(self, email: str | None) -> str | None:
        if not email:
            return None
        for team in self.teams.values():
            if email.lower() in (x.lower() for x in team.emails):
                return team.id
        return None

    def other_team(self, team: str) -> str:
        others = [t for t in self.teams if t != team]
        return others[0]

    def is_note(self, path: str) -> bool:
        """A contract change note: a ``.md`` file directly in contract_changes_dir.

        The contract build script reads only those and fails on a folder there, so a file in
        a subfolder is a plain frozen file, not a note.
        """
        name = path.removeprefix(self.contract_changes_dir)
        return name != path and "/" not in name and name.endswith(".md")


def compile_glob(pattern: str) -> re.Pattern[str]:
    """CODEOWNERS-compatible subset, anchored at the repo root: ``**``, ``*``, trailing ``/``."""
    if any(ch in pattern for ch in "?[]!\\ "):
        raise LaneMapError(f"pattern {pattern!r}: only '*', '**' and '/' are supported")
    p = pattern.lstrip("/")
    if p.endswith("/"):
        p += "**"
    out: list[str] = []
    i = 0
    while i < len(p):
        if p.startswith("**/", i):
            out.append("(?:[^/]+/)*")
            i += 3
        elif p.startswith("**", i):
            out.append(".*")
            i += 2
        elif p[i] == "*":
            out.append("[^/]*")
            i += 1
        else:
            out.append(re.escape(p[i]))
            i += 1
    return re.compile("".join(out) + r"\Z")


def load_map(text: str) -> LaneMap:
    try:
        data = tomllib.loads(text)
    except tomllib.TOMLDecodeError as e:
        raise LaneMapError(f"lane map is not valid TOML: {e}") from e
    teams: dict[str, Team] = {}
    for tid, t in data.get("teams", {}).items():
        if tid in ("c", SHARED) or not re.fullmatch(r"[a-z]", tid):
            raise LaneMapError(f"team id {tid!r}: use one lowercase letter other than 'c'")
        emails = tuple(t.get("emails", ()))
        for email in emails:
            if not EMAIL_RE.fullmatch(email):
                raise LaneMapError(
                    f"team {tid}: email {email!r} is not a GitHub no-reply address; this file is "
                    "public, so list only <id>+<login>@users.noreply.github.com (or link the email "
                    "to the GitHub account instead)"
                )
        teams[tid] = Team(
            tid,
            str(t.get("name", tid)),
            tuple(t.get("logins", ())),
            emails,
            str(t.get("review_vendor", "")),
        )
    if len(teams) != 2:
        raise LaneMapError("the lane map needs exactly two teams")
    lanes: dict[str, Lane] = {}
    for lid, lane in data.get("lanes", {}).items():
        if not re.fullmatch(r"[a-z0-9][a-z0-9-]*", lid):
            raise LaneMapError(f"lane id {lid!r}: lowercase letters, digits and '-'")
        team = str(lane.get("team", ""))
        if team != SHARED and team not in teams:
            raise LaneMapError(f"lane {lid}: team {team!r} is not defined")
        lanes[lid] = Lane(lid, team, str(lane.get("title", lid)), bool(lane.get("frozen", False)))
    rules: list[Rule] = []
    for r in data.get("rule", []):
        lane_id = r.get("lane")
        if lane_id not in lanes:
            raise LaneMapError(f"rule {r!r}: lane {lane_id!r} is not defined")
        patterns = [r["pattern"]] if "pattern" in r else list(r.get("patterns", []))
        if not patterns:
            raise LaneMapError(f"rule for lane {lane_id} has no pattern")
        for pat in patterns:
            rules.append(Rule(pat, lane_id, compile_glob(pat)))
    if not rules or rules[0].pattern != "**":
        raise LaneMapError("the first rule must be the catch-all '**' (the default lane)")
    docs: dict[str, DocSpec] = {}
    for d in data.get("doc", []):
        sections = tuple((str(k), str(v)) for k, v in d.get("sections", {}).items())
        for key, lane_id in sections:
            if lane_id not in lanes:
                raise LaneMapError(f"doc {d.get('path')}: section {key!r} names unknown lane {lane_id!r}")
        docs[str(d["path"])] = DocSpec(str(d["path"]), sections)
    s = data.get("settings", {})
    mode = str(s.get("codeowners_mode", "both"))
    if mode not in ("both", "other"):
        raise LaneMapError("settings.codeowners_mode is 'both' or 'other'")
    changes_dir = str(s.get("contract_changes_dir", "src/orch/contract/changes")).strip("/") + "/"
    agents = s.get("agent_logins", [])
    if not (isinstance(agents, list) and all(isinstance(x, str) and x for x in agents)):
        raise LaneMapError("settings.agent_logins is a list of GitHub logins")
    team_logins = {x.lower() for t in teams.values() for x in t.logins}
    for login in agents:
        if login.lower() in team_logins:
            raise LaneMapError(f"settings.agent_logins: {login!r} is a team login; list it in one place only")
    return LaneMap(
        teams=teams,
        lanes=lanes,
        rules=rules,
        docs=docs,
        contract_version_file=str(s.get("contract_version_file", "src/orch/contract/__init__.py")),
        contract_changes_dir=changes_dir,
        review_heading=str(s.get("review_heading", "Cross-vendor review")),
        codeowners_path=str(s.get("codeowners_path", ".github/CODEOWNERS")),
        codeowners_mode=mode,
        cross_import_allowlist=str(s.get("cross_import_allowlist", ".github/lane-cross-imports.txt")),
        cross_import_free=tuple(compile_glob(p) for p in s.get("cross_import_free", [])),
        cross_import_ok=tuple(compile_glob(p) for p in s.get("cross_import_ok", [])),
        feature_files=tuple(compile_glob(p) for p in s.get("feature_files", ["src/**"])),
        agent_logins=tuple(x.lower() for x in agents),
    )


# --------------------------------------------------------------------------- markdown sections


def git_lines(text: str) -> list[str]:
    """The lines of ``text`` as git numbers them: only ``\\n`` ends a line.

    ``str.splitlines`` also splits on ``\\r``, ``\\x0b``, ``\\x0c``, ``\\x1c``-``\\x1e``, ``\\x85``,
    U+2028 and U+2029, so a few such characters on one's own line would shift every line
    number below it against the line numbers of ``git diff``.
    """
    lines = text.split("\n")
    if lines[-1] == "":
        lines.pop()
    return lines


HEADING_RE = re.compile(r"^(#{1,6})[ \t]+(.+?)[ \t]*#*[ \t]*$")
NUMBER_RE = re.compile(r"^(\d+(?:\.\d+)*)\.?(?=\s|$)")
FENCE_RE = re.compile(r"^[ \t]{0,3}(`{3,}|~{3,})")
#: Lane markers, matched against a whole line: a marker counts only on a line of its own.
BLOCK_OPEN_RE = re.compile(r"[ \t]*<!--\s*lane:([a-z0-9][a-z0-9-]*)\s*-->[ \t]*")
BLOCK_CLOSE_RE = re.compile(r"[ \t]*<!--\s*/lane\s*-->[ \t]*")


@dataclass(frozen=True)
class DocLine:
    section: str  # section id of the heading above
    block: str | None  # lane of an enclosing <!-- lane:x --> block
    token: tuple[str, ...] | None  # structure token: ("h", sid), ("open", lane) or ("close",)


def scan_doc(lines: Sequence[str]) -> list[DocLine]:
    """Section, lane block and structure token of every line.

    The document title (``#``) is not a section. Headings and lane markers inside code
    fences are ignored. A lane marker counts only on a line of its own (blanks around it
    allowed): a line that also holds text is that text's line, owned by its section, and
    neither opens nor closes a block.
    """
    out: list[DocLine] = []
    stack: list[tuple[int, str]] = []
    fence: str | None = None
    block: str | None = None
    current = ""
    for line in lines:
        line = line.removesuffix("\r")  # a CRLF file: git keeps the "\r" on the line
        if fence is not None:
            stripped = line.strip()
            if stripped.startswith(fence) and set(stripped) == {fence[0]}:
                fence = None
            out.append(DocLine(current, block, None))
            continue
        m = FENCE_RE.match(line)
        if m:
            fence = m.group(1)
            out.append(DocLine(current, block, None))
            continue
        token: tuple[str, ...] | None = None
        h = HEADING_RE.match(line)
        if h and len(h.group(1)) > 1:
            level, title = len(h.group(1)), h.group(2).strip()
            while stack and stack[-1][0] >= level:
                stack.pop()
            num = NUMBER_RE.match(title)
            if num:
                sid = num.group(1)
            else:
                parent = stack[-1][1] if stack else ""
                sid = f"{parent}/{title}" if parent else title
            stack.append((level, sid))
            current = sid
            token = ("h", sid)
        opened = BLOCK_OPEN_RE.fullmatch(line)
        if opened:
            block = opened.group(1)
            token = ("open", opened.group(1))
        closed = BLOCK_CLOSE_RE.fullmatch(line)
        if closed and not opened:
            token = ("close",)
        out.append(DocLine(current, block, token))
        if closed:
            block = None
    return out


def line_sections(lines: Sequence[str]) -> list[tuple[str, str | None]]:
    """(section id, lane of an enclosing ``<!-- lane:x -->`` block or None) for every line."""
    return [(d.section, d.block) for d in scan_doc(lines)]


def section_lane(spec: DocSpec, sid: str, default: str) -> str:
    best, best_len = default, -1
    for key, lane in spec.sections:
        if sid == key or (sid.startswith(key) and sid[len(key)] in SECTION_BOUNDARY):
            if len(key) > best_len:
                best, best_len = lane, len(key)
    return best


def doc_line_lanes(lmap: LaneMap, path: str, text: str) -> list[tuple[str, str]]:
    """(lane id, section id) for every line of a sectioned doc."""
    spec = lmap.docs[path]
    default = lmap.lane_of(path).id
    return [
        (d.block if d.block else section_lane(spec, d.section, default), d.section)
        for d in scan_doc(git_lines(text))
    ]


HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def hunk_lines(diff_text: str) -> tuple[list[int], list[int]]:
    """Removed (old file) and added (new file) line numbers of a ``git diff -U0``."""
    removed: list[int] = []
    added: list[int] = []
    for line in diff_text.split("\n"):
        m = HUNK_RE.match(line)
        if not m:
            continue
        old_start, old_n = int(m.group(1)), int(m.group(2) or 1)
        new_start, new_n = int(m.group(3)), int(m.group(4) or 1)
        removed.extend(range(old_start, old_start + old_n))
        added.extend(range(new_start, new_start + new_n))
    return removed, added


def unchanged_lines(diff_text: str, old_len: int) -> list[tuple[int, int]]:
    """(old line, new line) pairs of the lines a ``git diff -U0`` leaves as they were."""
    pairs: list[tuple[int, int]] = []
    o = n = 1
    for line in diff_text.split("\n"):
        m = HUNK_RE.match(line)
        if not m:
            continue
        old_start, old_n = int(m.group(1)), int(m.group(2) or 1)
        new_start, new_n = int(m.group(3)), int(m.group(4) or 1)
        keep = old_start - o if old_n else old_start - o + 1
        pairs.extend((o + i, n + i) for i in range(max(keep, 0)))
        o = old_start + old_n if old_n else old_start + 1
        n = new_start + new_n if new_n else new_start + 1
    pairs.extend((o + i, n + i) for i in range(max(old_len - o + 1, 0)))
    return pairs


def structure_problems(
    lmap: LaneMap, path: str, old_text: str, new_text: str, diff_text: str, actor: str
) -> list[str]:
    """Why a lane-branch commit may not make this change to a sectioned doc's structure.

    Empty when fine. On a/ and b/ branches: no lane marker is added or removed; every line
    the commit leaves as it was keeps its lane (so a new heading, a moved heading or a code
    fence cannot take another lane's lines); and a new heading starts inside a section of
    the author's team, unless its key is reserved in the lane map for a lane of that team
    (for example "4.8" for b2). Blank lines are not counted.
    """
    spec = lmap.docs[path]
    old = scan_doc(git_lines(old_text))
    new = scan_doc(git_lines(new_text))
    old_lanes = doc_line_lanes(lmap, path, old_text)
    new_lanes = doc_line_lanes(lmap, path, new_text)
    removed, added = hunk_lines(diff_text)
    problems: list[str] = []
    for doc, numbers, verb in ((old, removed, "removes"), (new, added, "adds")):
        for n in numbers:
            tok = doc[n - 1].token if 1 <= n <= len(doc) else None
            if tok and tok[0] in ("open", "close"):
                problems.append(
                    f"{path} line {n}: commit {verb} a lane marker; lane blocks change only on a c/ branch"
                )
    pairs = unchanged_lines(diff_text, len(old))
    old_lines = git_lines(old_text)
    # Blank lines carry no text, and git may align them either way around an insertion.
    moved = [
        (o, n) for o, n in pairs if old_lanes[o - 1][0] != new_lanes[n - 1][0] and old_lines[o - 1].strip()
    ]
    if moved:
        o, n = moved[0]
        problems.append(
            f"{path}: {len(moved)} unchanged line(s) would change lane (line {o}: "
            f"{old_lanes[o - 1][0]} §{old_lanes[o - 1][1]} -> {new_lanes[n - 1][0]} §{new_lanes[n - 1][1]}); "
            "a heading, fence or marker that moves lines between sections changes only on a c/ branch"
        )
    new_to_old = {n: o for o, n in pairs}
    reserved = {key for key, _ in spec.sections}
    for n in added:
        tok = new[n - 1].token if 1 <= n <= len(new) else None
        if not tok or tok[0] != "h":
            continue
        sid = tok[1]
        if sid in reserved and lmap.lanes[new_lanes[n - 1][0]].team == actor:
            continue
        before = next((new_to_old[k] for k in range(n - 1, 0, -1) if k in new_to_old), None)
        host = old_lanes[before - 1] if before else (lmap.lane_of(path).id, "(top)")
        if lmap.lanes[host[0]].team != actor:
            problems.append(
                f"{path} §{sid}: new heading inside §{host[1]} ({host[0]}), a section of the other team; "
                "ask that team, or reserve the section key in a c/ PR"
            )
    return problems


# --------------------------------------------------------------------------- python source checks


def _enum_class(node: ast.ClassDef) -> bool:
    for base in node.bases:
        name = base.id if isinstance(base, ast.Name) else base.attr if isinstance(base, ast.Attribute) else ""
        if name.endswith("Enum") or name in ("Flag", "IntFlag"):
            return True
    return False


def _class_head(node: ast.ClassDef) -> tuple[str, list[str], list[str]]:
    bases = [ast.dump(n) for n in node.bases + node.decorator_list]
    return node.name, bases, [ast.dump(k) for k in node.keywords]


def _uses_auto(stmts: Sequence[ast.stmt]) -> bool:
    for s in stmts:
        for node in ast.walk(s):
            if isinstance(node, ast.Call):
                f = node.func
                name = f.id if isinstance(f, ast.Name) else f.attr if isinstance(f, ast.Attribute) else ""
                if name == "auto":
                    return True
    return False


#: The name of a new enum member: UPPER_CASE, so never a ``_sunder_`` or ``__dunder__`` hook
#: (``_missing_``, ``__str__``), a method or an attribute of str, int or Enum.
MEMBER_NAME_RE = re.compile(r"[A-Z][A-Z0-9_]*")


def _is_auto(node: ast.expr) -> bool:
    """A bare ``auto()`` call."""
    return (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Name)
        and node.func.id == "auto"
        and not node.args
        and not node.keywords
    )


def _new_members_ok(old_body: Sequence[ast.stmt], new_stmts: Sequence[ast.stmt]) -> bool:
    """True when every new statement of an enum class body is a plain new member.

    A new member is ``NAME = <constant>``: NAME matches MEMBER_NAME_RE and is not a name the
    class already defines or mentions (members, methods, nested classes), and no other
    member has an equal value (that would make it an alias of that member, not a new one).
    In a class that numbers its members with ``auto()`` the value is a bare ``auto()``
    instead, since an explicit constant could equal a generated value; generated values are
    not computed here. Anything else (a hook, a method, an alias, a call that runs at import)
    is not an addition.
    """
    names: set[str] = set()
    values: list[object] = []
    for s in old_body:
        if isinstance(s, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            names.add(s.name)
        names.update(n.id for n in ast.walk(s) if isinstance(n, ast.Name))
        if isinstance(s, ast.Assign) and isinstance(s.value, ast.Constant):
            values.append(s.value.value)
    numbered = _uses_auto(old_body)
    for stmt in new_stmts:
        if not (isinstance(stmt, ast.Assign) and len(stmt.targets) == 1):
            return False
        target, value = stmt.targets[0], stmt.value
        if not (isinstance(target, ast.Name) and MEMBER_NAME_RE.fullmatch(target.id)) or target.id in names:
            return False
        names.add(target.id)
        if numbered:
            if not _is_auto(value):
                return False
            continue
        if not isinstance(value, ast.Constant) or value.value is Ellipsis or value.value in values:
            return False
        values.append(value.value)
    return True


def additive_only(old: str | None, new: str | None) -> bool:
    """True when ``new`` only adds members to enum classes of ``old`` (see _new_members_ok).

    Old statements keep their order; new members may sit between them unless the class
    numbers its members with ``auto()``, where they must come last.
    """
    if old is None or new is None:
        return False
    try:
        a, b = ast.parse(old), ast.parse(new)
    except SyntaxError:
        return False
    if len(a.body) != len(b.body):
        return False
    grew = False
    for x, y in zip(a.body, b.body, strict=True):
        if ast.dump(x) == ast.dump(y):
            continue
        if not (isinstance(x, ast.ClassDef) and isinstance(y, ast.ClassDef) and _enum_class(x)):
            return False
        if _class_head(x) != _class_head(y) or len(y.body) <= len(x.body):
            return False
        old_dumps = [ast.dump(s) for s in x.body]
        i = 0
        extras: list[int] = []
        for j, stmt in enumerate(y.body):
            if i < len(old_dumps) and ast.dump(stmt) == old_dumps[i]:
                i += 1
                continue
            extras.append(j)
        if i != len(old_dumps) or not _new_members_ok(x.body, [y.body[j] for j in extras]):
            return False
        if _uses_auto(y.body) and extras != list(range(len(x.body), len(y.body))):
            return False
        grew = True
    return grew


def feature_ids(text: str | None) -> dict[str, set[str]]:
    """String constants assigned at module level to ``READY`` or ``FEATURES``."""
    if not text:
        return {}
    try:
        tree = ast.parse(text)
    except SyntaxError:
        return {}
    out: dict[str, set[str]] = {}
    for node in tree.body:
        targets: list[ast.expr] = []
        value: ast.expr | None = None
        if isinstance(node, ast.Assign):
            targets, value = node.targets, node.value
        elif isinstance(node, ast.AnnAssign) and node.value is not None:
            targets, value = [node.target], node.value
        for t in targets:
            if isinstance(t, ast.Name) and t.id in FEATURE_NAMES and value is not None:
                consts = (c for c in ast.walk(value) if isinstance(c, ast.Constant))
                out[t.id] = {c.value for c in consts if isinstance(c.value, str)}
    return out


# --------------------------------------------------------------------------- git


@dataclass(frozen=True)
class Commit:
    sha: str
    email: str
    parents: tuple[str, ...]


@dataclass(frozen=True)
class Change:
    status: str
    paths: tuple[str, ...]  # one path, or (old, new) for a rename or copy


class Git:
    def __init__(self, root: Path) -> None:
        self.root = root

    def _proc(self, *args: str) -> subprocess.CompletedProcess[str]:
        # Read bytes and decode them here: text=True would also turn every lone "\r" of a
        # file into "\n" (universal newlines) and so add lines git does not count.
        proc = subprocess.run(
            ["git", "-C", str(self.root), "-c", "core.quotepath=off", *args], capture_output=True
        )
        return subprocess.CompletedProcess(
            proc.args,
            proc.returncode,
            proc.stdout.decode("utf-8", "replace"),
            proc.stderr.decode("utf-8", "replace"),
        )

    def run(self, *args: str) -> str:
        proc = self._proc(*args)
        if proc.returncode != 0:
            raise RuntimeError(f"git {' '.join(args)}: {proc.stderr.strip()}")
        return proc.stdout

    def ls_files(self, rev: str | None = None) -> list[str]:
        if rev:
            return [x for x in self.run("ls-tree", "-r", "--name-only", "-z", rev).split("\0") if x]
        return [x for x in self.run("ls-files", "-z").split("\0") if x]

    def merge_base(self, a: str, b: str) -> str:
        return self.run("merge-base", a, b).strip()

    def rev(self, ref: str) -> str:
        return self.run("rev-parse", "--verify", f"{ref}^{{commit}}").strip()

    def commits(self, base: str, head: str) -> list[Commit]:
        out = []
        log = self.run("log", "--reverse", "--format=%H%x00%ae%x00%P", f"{base}..{head}")
        for line in git_lines(log):  # one commit per line; an email may hold U+2028 and the like
            sha, email, parents = line.split("\0")
            out.append(Commit(sha, email, tuple(parents.split())))
        return out

    def merge_tree(self, ours: str, theirs: str) -> str | None:
        """Tree of the automatic merge of two commits (conflict markers included), or None."""
        proc = self._proc("merge-tree", "--write-tree", "--no-messages", ours, theirs)
        if proc.returncode not in (0, 1) or not proc.stdout.strip():
            return None
        return proc.stdout.split()[0]

    def changes(self, a: str, b: str) -> list[Change]:
        raw = self.run("diff", "--name-status", "-M", "-z", "--no-color", a, b).split("\0")
        out = []
        i = 0
        while i < len(raw) and raw[i]:
            status = raw[i]
            if status[0] in "RC":
                out.append(Change(status[0], (raw[i + 1], raw[i + 2])))
                i += 3
            else:
                out.append(Change(status[0], (raw[i + 1],)))
                i += 2
        return out

    def show(self, rev: str, path: str) -> str | None:
        proc = self._proc("show", f"{rev}:{path}")
        return proc.stdout if proc.returncode == 0 else None

    def diff0(self, a: str, b: str, path: str) -> str:
        """Changed lines of ``path`` between two commits, always as text.

        ``--text``: a NUL byte would make git print "Binary files differ" and no hunk at all.
        ``--no-ext-diff``, ``--no-textconv``: no external diff tool or text conversion from a
        local config or attribute changes what git reports.
        """
        args = ("-U0", "--no-color", "--text", "--no-ext-diff", "--no-textconv")
        return self.run("diff", *args, a, b, "--", path)


# --------------------------------------------------------------------------- PR check


@dataclass
class Report:
    pr_team: str = ""
    pr_lane: str | None = None
    violations: list[str] = field(default_factory=list)
    notes: list[str] = field(default_factory=list)
    lanes_touched: Counter[str] = field(default_factory=Counter)

    @property
    def ok(self) -> bool:
        return not self.violations


def parse_branch(lmap: LaneMap, branch: str) -> tuple[str, str | None]:
    parts = branch.split("/")
    if parts[0] == "c" and len(parts) >= 2 and all(parts[1:]):
        return "c", None
    if parts[0] in lmap.teams and len(parts) >= 3 and all(parts[2:]):
        lane = lmap.lanes.get(parts[1])
        if lane is None:
            raise BranchError(f"branch {branch!r}: unknown lane {parts[1]!r}")
        if lane.team != parts[0]:
            raise BranchError(
                f"branch {branch!r}: lane {lane.id} belongs to team {lane.team}, not {parts[0]}"
            )
        return parts[0], lane.id
    raise BranchError(
        f"branch {branch!r}: name it a/<lane>/<topic>, b/<lane>/<topic> or c/<topic> (see CONTRIBUTING.md)"
    )


def _verdict(lmap: LaneMap, lane: Lane, actor: str, report: Report, where: str, sha: str) -> None:
    report.lanes_touched[lane.id] += 1
    who = f"commit {sha[:9]} (team {actor})"
    if lane.shared:
        if report.pr_team != "c":
            report.violations.append(
                f"{where}: shared lane '{lane.id}'; {who}. Shared and contract files change only on a "
                "c/<topic> branch."
            )
    elif lane.team != actor:
        owner = lmap.teams[lane.team].name
        report.violations.append(
            f"{where}: lane '{lane.id}' belongs to {owner}; {who}. Ask that team to push the change "
            "to this branch, or move it to their PR."
        )
    elif actor == report.pr_team and report.pr_lane and lane.id != report.pr_lane:
        report.notes.append(
            f"{where}: also touches your team's lane '{lane.id}' (allowed; keep PRs to one lane)"
        )


def _check_path(
    lmap: LaneMap, git: Git, before: str, sha: str, change: Change, path: str, actor: str, report: Report
) -> None:
    lane = lmap.lane_of(path)
    if lane.frozen and lmap.is_note(path) and change.status == "A":
        report.lanes_touched[lane.id] += 1
        return  # a new contract change note: checked with the whole PR below
    if lane.frozen and report.pr_team != "c" and change.status == "M":
        if additive_only(git.show(before, path), git.show(sha, path)):
            report.lanes_touched[lane.id] += 1
            report.notes.append(f"{path}: new enum members only (additive contract change, allowed here)")
            return
    _verdict(lmap, lane, actor, report, path, sha)


def _check_doc(lmap: LaneMap, git: Git, before: str, sha: str, path: str, actor: str, report: Report) -> None:
    diff = git.diff0(before, sha, path)
    removed, added = hunk_lines(diff)
    old_text, new_text = git.show(before, path), git.show(sha, path)
    if new_text is not None and "\0" in new_text:
        report.violations.append(
            f"{path}: commit {sha[:9]} leaves a NUL byte in a doc owned by section; git and GitHub "
            "would show it as a binary file, so the doc stays plain text"
        )
    if old_text is not None and new_text is not None and old_text != new_text and not (removed or added):
        report.violations.append(
            f"{path}: commit {sha[:9]} changes the doc, but git diff shows no changed line, so the "
            "guard cannot tell whose sections it touches"
        )
    for rev, numbers, text in ((before, removed, old_text), (sha, added, new_text)):
        if not numbers or text is None:
            continue
        owners = doc_line_lanes(lmap, path, text)
        scanned = scan_doc(git_lines(text))
        seen: set[tuple[str, str]] = set()
        for n in numbers:
            tok = scanned[n - 1].token if 1 <= n <= len(scanned) else None
            if tok and tok[0] in ("open", "close"):
                continue  # lane markers are structure: c/ only (structure_problems refuses them elsewhere)
            if 1 <= n <= len(owners):
                lane_id, sid = owners[n - 1]
                if (lane_id, sid) in seen:
                    continue
                seen.add((lane_id, sid))
                where = f"{path} §{sid or '(top)'} (line {n} of {rev[:9]})"
                _verdict(lmap, lmap.lanes[lane_id], actor, report, where, sha)
    if report.pr_team != "c" and old_text is not None and new_text is not None:
        report.violations.extend(structure_problems(lmap, path, old_text, new_text, diff, actor))


def _unknown_author(lmap: LaneMap, c: Commit, commit_logins: dict[str, str | None] | None) -> str:
    """Why the guard cannot tell a commit's team, and what fixes it."""
    if commit_logins is None:
        return f"{c.email} is listed for no team; pass --author for a local check of a c/ branch"
    if c.sha not in commit_logins:
        return "GitHub did not list it among the PR's commits; push again or re-run the check"
    login = commit_logins[c.sha]
    if login is None:
        return f"GitHub links {c.email} to no account; link that email to a team member's GitHub account"
    if login.lower() in lmap.agent_logins:
        return f"the agent login {login!r} counts as the PR author's team, and the author is in no team"
    return (
        f"its GitHub login {login!r} is in no team of the lane map; commit as a team member, or list "
        "a coding agent's login under settings.agent_logins"
    )


def review_section_ok(body: str, heading: str) -> bool:
    lines = (body or "").splitlines()
    start = None
    for i, line in enumerate(lines):
        if re.match(rf"^#{{1,6}}\s*{re.escape(heading)}\b", line.strip(), re.I):
            start = i + 1
            break
    if start is None:
        return False
    text = []
    for line in lines[start:]:
        if re.match(r"^#{1,6}\s", line.strip()):
            break
        text.append(line)
    content = re.sub(r"<!--.*?-->", "", "\n".join(text), flags=re.S)
    content = re.sub(r"[-*\s]|\[[ x]\]", "", content)
    return len(content) >= MIN_REVIEW_CHARS and "TODO" not in content


def duplicate_test_names(files: Sequence[str]) -> dict[str, list[str]]:
    by: defaultdict[str, list[str]] = defaultdict(list)
    for f in files:
        name = f.rsplit("/", 1)[-1]
        if f.startswith("tests/") and TEST_FILE_RE.fullmatch(name):
            by[name].append(f)
    return {k: sorted(v) for k, v in by.items() if len(v) > 1}


def _check_contract(lmap: LaneMap, git: Git, mb: str, head: str, net: list[Change], report: Report) -> None:
    kinds: dict[str, str] = {}
    for ch in net:
        for p in ch.paths:
            if lmap.is_note(p) and ch.status != "A":
                report.violations.append(
                    f"{p}: contract change notes are never edited, moved or removed; add a new note"
                )
        new = ch.paths[-1]
        if ch.status == "A" and lmap.is_note(new):
            first = (git.show(head, new) or "").split("\n", 1)[0]
            m = NOTE_KIND_RE.fullmatch(first.strip())
            if m is None:
                report.violations.append(
                    f"{new}: the first line must be 'kind: additive' or 'kind: breaking'"
                )
            else:
                kinds[new] = m.group(1)
    frozen = sorted(
        {p for ch in net for p in ch.paths if lmap.lane_of(p).frozen and not lmap.is_note(p)}
        - {lmap.contract_version_file}
    )
    if frozen and not kinds:
        listed = ", ".join(frozen[:5]) + (" ..." if len(frozen) > 5 else "")
        report.violations.append(
            f"frozen contract files changed ({listed}); add a note "
            f"{lmap.contract_changes_dir}<yyyymmdd>-<topic>.md whose first line is 'kind: additive' or "
            "'kind: breaking' (CONTRACT_VERSION is derived from the notes)"
        )
    if report.pr_team != "c" and "breaking" in kinds.values():
        report.violations.append("a breaking contract change needs a c/<topic> branch")


def _check_features(lmap: LaneMap, git: Git, mb: str, head: str, net: list[Change], report: Report) -> None:
    for ch in net:
        old_path = ch.paths[0]
        if not old_path.endswith(".py") or not any(rx.match(old_path) for rx in lmap.feature_files):
            continue
        before = feature_ids(git.show(mb, old_path))
        if not before:
            continue
        after = feature_ids(git.show(head, ch.paths[-1])) if ch.status != "D" else {}
        for name, ids in sorted(before.items()):
            gone = sorted(ids - after.get(name, set()))
            if gone:
                report.violations.append(
                    f"{ch.paths[-1]}: {name} lost {', '.join(gone)}. Feature ids never go away: the other "
                    "team's acceptance tests run once an id is READY."
                )


def check_pr(
    lmap: LaneMap,
    git: Git,
    base: str,
    head: str,
    branch: str,
    author: str | None = None,
    commit_logins: dict[str, str | None] | None = None,
    body: str | None = None,
    draft: bool = False,
) -> Report:
    """Check a PR's commits against the lane map.

    ``commit_logins`` maps every commit of the PR to its GitHub author login (None: GitHub
    links its email to no account), as CI reads it from GitHub. None means a local check
    without GitHub: then a commit whose email is listed for no team counts as the PR's team.
    """
    report = Report()
    try:
        report.pr_team, report.pr_lane = parse_branch(lmap, branch)
    except BranchError as e:
        report.violations.append(str(e))
        return report
    author_team = None
    if author is not None:
        team = lmap.team_of_login(author)
        if lmap.placeholder_logins:
            report.notes.append("team logins are placeholders in the lane map; author checks are off")
        elif team is None:
            report.violations.append(f"PR author {author!r} is in no team of the lane map")
        elif report.pr_team != "c" and team != report.pr_team:
            report.violations.append(f"PR author {author!r} is in team {team}, but the branch is {branch!r}")
        author_team = team
    head_sha = git.rev(head)
    mb = git.merge_base(git.rev(base), head_sha)
    commits = git.commits(mb, head_sha)
    if not commits:
        report.notes.append("no commits between the merge base and the head")
    # The PR's team: the branch team, or the PR author's team on a c/ branch. It stands in
    # for agent logins, and for unknown authors in a local check (no logins to go by).
    stand_in = report.pr_team if report.pr_team != "c" else author_team
    if commit_logins is None:
        local = "with no team email (local check: no GitHub logins to go by)"
    elif lmap.placeholder_logins:
        local = "with no team email (the team logins are placeholders)"
    else:
        local = ""  # CI: a login in no team fails, unless it is an agent login
    stood_in: Counter[str] = Counter()
    checked: set[str] = set()
    for c in commits:
        if len(c.parents) == 1:
            before: str | None = c.parents[0]
        else:
            before = git.merge_tree(c.parents[0], c.parents[1]) if len(c.parents) == 2 else None
            if before is None:
                report.violations.append(
                    f"merge commit {c.sha[:9]}: cannot work out what it adds (git >= 2.38 needed, or an "
                    "octopus merge); rebase onto main instead"
                )
                continue
        changes = git.changes(before, c.sha)
        login = (commit_logins or {}).get(c.sha)
        # A login GitHub linked decides alone: a team email does not save a login in no team.
        # The team emails count where GitHub linked no account, in a local check, and while the
        # team logins are placeholders.
        trust_email = login is None or bool(local)
        actor = lmap.team_of_login(login) or (lmap.team_of_email(c.email) if trust_email else None)
        if actor is None and stand_in is not None:
            if local:
                actor = stand_in
                if changes:
                    stood_in[local] += 1
            elif login is not None and login.lower() in lmap.agent_logins:
                actor = stand_in
                if changes:
                    stood_in[f"by the agent login {login!r}"] += 1
        if changes and len(c.parents) > 1:
            report.notes.append(f"merge commit {c.sha[:9]}: checked the edits it adds on top of the merge")
        for change in changes:
            checked.update(change.paths)
            if actor is None:
                continue
            for path in dict.fromkeys(change.paths):
                if path in lmap.docs:
                    _check_doc(lmap, git, before, c.sha, path, actor, report)
                else:
                    _check_path(lmap, git, before, c.sha, change, path, actor, report)
        if changes and actor is None:
            reason = _unknown_author(lmap, c, commit_logins)
            report.violations.append(f"commit {c.sha[:9]}: cannot tell which team wrote it ({reason})")
    for why, n in sorted(stood_in.items()):
        report.notes.append(f"{n} commit(s) {why}: counted as team {stand_in}, the PR's team")
    net = git.changes(mb, head_sha)
    for path in sorted({p for ch in net for p in ch.paths} - checked):
        report.violations.append(f"{path}: changed by the PR but by no commit the guard could check")
    _check_contract(lmap, git, mb, head_sha, net, report)
    _check_features(lmap, git, mb, head_sha, net, report)
    old_dups = duplicate_test_names(git.ls_files(mb))
    for name, files in sorted(duplicate_test_names(git.ls_files(head_sha)).items()):
        if old_dups.get(name) != files:
            report.violations.append(
                f"test file name {name} is used twice ({', '.join(files)}); plain pytest cannot import both. "
                "Use the lane prefix (test_ca_*, test_cb_*, test_ux_*)."
            )
    if body is not None and not draft and not review_section_ok(body, lmap.review_heading):
        report.notes.append(
            f"PR body: the '## {lmap.review_heading}' section is empty; the approving review should say "
            "which tool and model reviewed, the findings and what changed"
        )
    return report


# --------------------------------------------------------------------------- cross-team test imports


def _module_file(files: set[str], module: str) -> str | None:
    base = "src/" + module.replace(".", "/")
    for cand in (base + ".py", base + "/__init__.py"):
        if cand in files:
            return cand
    return None


def _helper_file(files: set[str], test_path: str, module: str, level: int) -> str | None:
    """The tests/ module an import names.

    The test's own directory, tests/ and the repository root (``import tests.fakes.x``) are
    on sys.path.
    """
    here = test_path.rsplit("/", 1)[0]
    rel = module.replace(".", "/") if module else ""
    if level:
        base = here
        for _ in range(level - 1):
            base = base.rsplit("/", 1)[0]
        roots = [base]
    else:
        roots = [here, "tests", ""]  # "": the repository root
    for root in roots:
        stem = (f"{root}/{rel}" if root else rel) if rel else root
        for cand in (stem + ".py", stem + "/__init__.py"):
            if cand in files and cand != test_path:
                return cand
    return None


def imported_files(lmap: LaneMap, files: set[str], path: str, text: str) -> set[str]:
    """Repository files a test file imports: ``orch`` modules and tests/ helper modules."""
    try:
        tree = ast.parse(text or "")
    except SyntaxError:
        return set()
    out: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom):
            mod = node.module or ""
            if node.level == 0 and mod.split(".")[0] == "orch":
                for m in (mod, *(f"{mod}.{a.name}" for a in node.names)):
                    target = _module_file(files, m)
                    if target:
                        out.add(target)
            elif mod != "orch":
                # "from fakes import fake_b" imports the module fakes.fake_b, not only the package.
                for m in (mod, *(f"{mod}.{a.name}" if mod else a.name for a in node.names)):
                    target = _helper_file(files, path, m, node.level)
                    if target:
                        out.add(target)
        elif isinstance(node, ast.Import):
            for a in node.names:
                if a.name.split(".")[0] == "orch":
                    target = _module_file(files, a.name)
                else:
                    target = _helper_file(files, path, a.name, 0)
                if target:
                    out.add(target)
    return out


def cross_imports(lmap: LaneMap, git: Git, rev: str | None) -> list[tuple[str, str]]:
    """(test file, imported file) pairs where a team's test imports the other team's code.

    Covers ``orch`` modules and tests/ helper modules (another team's ``test_*.py`` or fake).
    Shared lanes (contract, infra), package ``__init__`` modules, the ``cross_import_ok``
    modules and the ``cross_import_free`` test paths (e2e and contract tests, whose job is
    to cross lanes) are exempt. Shared helpers are not followed further: what they import
    is reviewed by both teams. Only import statements are read: ``importlib`` calls and
    sys.path changes are out of reach (this guards cooperation, it is not a sandbox).
    """
    files = git.ls_files(rev)
    fileset = set(files)
    pairs: list[tuple[str, str]] = []
    for path in files:
        if not (path.startswith("tests/") and path.endswith(".py")):
            continue
        if any(rx.match(path) for rx in lmap.cross_import_free):
            continue
        tlane = lmap.lane_of(path)
        if tlane.shared:
            continue
        text = git.show(rev, path) if rev else (git.root / path).read_text(encoding="utf-8", errors="replace")
        for target in sorted(imported_files(lmap, fileset, path, text or "")):
            if target.endswith("/__init__.py") or any(rx.match(target) for rx in lmap.cross_import_ok):
                continue
            mlane = lmap.lane_of(target)
            if not mlane.shared and mlane.team != tlane.team:
                pairs.append((path, target))
    return sorted(set(pairs))


def parse_allowlist(text: str | None) -> set[tuple[str, str]]:
    out = set()
    for line in (text or "").splitlines():
        if " -> " in line and not line.lstrip().startswith("#"):
            t, m = line.split(" -> ", 1)
            out.add((t.strip(), m.strip()))
    return out


# --------------------------------------------------------------------------- CODEOWNERS


def _owners(lmap: LaneMap, lane: Lane) -> list[str]:
    def logins(team: str) -> list[str]:
        return [f"@{x}" for x in lmap.teams[team].logins]

    if lane.shared:
        return [o for t in lmap.teams for o in logins(t)]
    other = lmap.other_team(lane.team)
    if lmap.codeowners_mode == "other":
        return logins(other)
    return logins(lane.team) + logins(other)


def codeowners_text(lmap: LaneMap) -> str:
    lines = [
        "# GENERATED by scripts/lane_guard.py codeowners from .github/lanes.toml. Do not edit by hand.",
        "#",
        "# Who may WRITE a path is enforced by the lane guard (CI job 'lane-guard'), not by this file.",
        "# This file routes REVIEW. With one person per team, every path lists both teams: the",
        "# author cannot approve their own PR, so the approval always comes from the other team.",
        '# Set settings.codeowners_mode = "other" once a team has two or more members.',
        "",
    ]
    previous = None
    for rule in lmap.rules:
        lane = lmap.lanes[rule.lane]
        if lane.id != previous:
            team = "shared" if lane.shared else lmap.teams[lane.team].name
            lines.append(f"# lane {lane.id}: {lane.title} ({team})")
            previous = lane.id
        pattern = "*" if rule.pattern == "**" else "/" + rule.pattern.lstrip("/")
        lines.append(f"{pattern} {' '.join(_owners(lmap, lane))}")
    if lmap.docs:
        lines.append("# docs owned by section (see [[doc]] in lanes.toml)")
        for path in lmap.docs:
            both = [f"@{x}" for t in lmap.teams for x in lmap.teams[t].logins]
            lines.append(f"/{path} {' '.join(both)}")
    return "\n".join(lines) + "\n"


# --------------------------------------------------------------------------- GitHub


def pr_commit_logins(
    repo: str, base: str, head: str, token: str, expected: int | None = None
) -> dict[str, str | None]:
    """GitHub author login (None: no GitHub account) of every commit in ``base...head``.

    Pages through the compare endpoint, 100 commits a page: the PR commits list stops at 250
    commits, and so does an unpaged compare. Raises GitHubError unless the commits listed
    add up to GitHub's total_commits and to ``expected`` (the PR's commit count), so no
    commit goes unread.
    """
    api = os.environ.get("GITHUB_API_URL", "https://api.github.com")
    out: dict[str, str | None] = {}
    total: object = None
    page = 1
    while True:
        req = urllib.request.Request(
            f"{api}/repos/{repo}/compare/{base}...{head}?per_page=100&page={page}",
            headers={"Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json"},
        )
        with urllib.request.urlopen(req, timeout=30) as resp:
            data = json.load(resp)
        total = data.get("total_commits")
        items = data.get("commits") or []
        for item in items:
            out[item["sha"]] = (item.get("author") or {}).get("login")
        if len(items) < 100 or not isinstance(total, int) or page * 100 >= total:
            break
        page += 1
    if total != len(out) or (expected is not None and expected != len(out)):
        pr = f" and the PR has {expected}" if expected is not None else ""
        raise GitHubError(
            f"GitHub listed {len(out)} commits of {base[:9]}...{head[:9]}, but counts {total}{pr}; "
            "if the PR changed while the check ran, run it again"
        )
    return out


def _summary(markdown: str) -> None:
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if path:
        with open(path, "a", encoding="utf-8") as f:
            f.write(markdown + "\n")


# --------------------------------------------------------------------------- commands


def _load(args: argparse.Namespace, git: Git, rev: str | None = None) -> LaneMap:
    if Path(args.config).is_absolute():  # a lane map outside the repo (trying out a draft)
        return load_map(Path(args.config).read_text(encoding="utf-8"))
    if rev:
        text = git.show(rev, args.config)
        if text is None:
            raise LaneMapError(f"{args.config} is missing at {rev}")
    else:
        text = (git.root / args.config).read_text(encoding="utf-8")
    return load_map(text)


def cmd_audit(args: argparse.Namespace, git: Git) -> int:
    lmap = _load(args, git)
    files = git.ls_files()
    counts = Counter(lmap.lane_of(f).id for f in files)
    print(f"{len(files)} tracked files")
    for lane in lmap.lanes.values():
        team = "shared" if lane.shared else lmap.teams[lane.team].name
        print(f"  {lane.id:<9} {counts.get(lane.id, 0):>4}  {lane.title} ({team})")
    unused = [r.pattern for r in lmap.rules[1:] if not any(r.regex.match(f) for f in files)]
    if unused:
        print(
            f"{len(unused)} patterns match no file yet (new files of a lane): {', '.join(unused[:12])}"
            + (" ..." if len(unused) > 12 else "")
        )
    for path, spec in lmap.docs.items():
        if path not in files:
            print(f"warning: sectioned doc {path} is not tracked")
            continue
        text = (git.root / path).read_bytes().decode("utf-8", "replace")  # no newline translation
        sids = {sid for sid, _ in line_sections(git_lines(text))}
        missing = [k for k, _ in spec.sections if not any(s == k or s.startswith(k) for s in sids)]
        if missing:
            print(f"{path}: section keys with no heading yet (reserved): {', '.join(missing)}")
    for name, dup in sorted(duplicate_test_names(files).items()):
        print(f"warning: test file name {name} is used twice: {', '.join(dup)}")
    if lmap.placeholder_logins:
        print("note: team logins are placeholders; set them before turning on the guard")
    return 0


def cmd_owner(args: argparse.Namespace, git: Git) -> int:
    lmap = _load(args, git)
    for item in args.paths:
        path, _, line = item.partition(":")
        lane = lmap.lane_of(path)
        if line and path in lmap.docs:
            text = (git.root / path).read_bytes().decode("utf-8", "replace")  # line numbers as git counts
            lane_id, sid = doc_line_lanes(lmap, path, text)[int(line) - 1]
            lane = lmap.lanes[lane_id]
            path = f"{path}:{line} §{sid}"
        team = "shared (c/ branch)" if lane.shared else lmap.teams[lane.team].name
        print(f"{path}\t{lane.id}\t{team}\t{lane.title}")
    return 0


def cmd_codeowners(args: argparse.Namespace, git: Git) -> int:
    lmap = _load(args, git, args.rev)
    text = codeowners_text(lmap)
    if args.check:
        current = git.show(args.rev, lmap.codeowners_path) if args.rev else None
        if current is None and not args.rev:
            p = git.root / lmap.codeowners_path
            current = p.read_text(encoding="utf-8") if p.exists() else None
        if current != text:
            print(
                f"{lmap.codeowners_path} does not match the lane map; "
                "run: python3 scripts/lane_guard.py codeowners"
            )
            return 1
        print(f"{lmap.codeowners_path} matches the lane map")
        return 0
    target = git.root / lmap.codeowners_path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text, encoding="utf-8")
    print(f"wrote {lmap.codeowners_path}")
    return 0


def cmd_cross_imports(args: argparse.Namespace, git: Git) -> int:
    lmap = _load(args, git, args.rev)
    pairs = cross_imports(lmap, git, args.rev)
    allow_path = git.root / lmap.cross_import_allowlist
    head_text = (
        git.show(args.rev, lmap.cross_import_allowlist)
        if args.rev
        else (allow_path.read_text(encoding="utf-8") if allow_path.exists() else "")
    )
    allowed = parse_allowlist(head_text)
    grown: set[tuple[str, str]] = set()
    if args.base_rev:  # the list only shrinks: an entry must already be on the base branch
        base_allowed = parse_allowlist(git.show(args.base_rev, lmap.cross_import_allowlist))
        grown = allowed - base_allowed
        allowed &= base_allowed
    if args.write:
        lines = ["# Test files that import the other team's code (grandfathered). Only shrink this list."]
        lines += [f"{t} -> {m}" for t, m in pairs]
        allow_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        print(f"wrote {len(pairs)} pairs to {lmap.cross_import_allowlist}")
        return 0
    new = [p for p in pairs if p not in allowed]
    stale = sorted(allowed - set(pairs))
    for t, m in sorted(grown):
        print(f"violation: {lmap.cross_import_allowlist} gained '{t} -> {m}'; the list only shrinks")
    for t, m in new:
        print(
            f"violation: {t} imports {m} (owned by the other team). Test the other team's code only in "
            "tests/contract/ or tests/e2e/, through the frozen interface."
        )
    for t, m in stale:
        print(f"note: {t} -> {m} no longer crosses; remove it from {lmap.cross_import_allowlist}")
    print(f"{len(pairs)} cross-team test imports, {len(new)} new")
    return 1 if new or grown else 0


def cmd_check_pr(args: argparse.Namespace, git: Git) -> int:
    lmap = _load(args, git)
    branch, base, author, body, draft, logins = args.branch, args.base, args.author, None, False, None
    if args.event:
        event = json.loads(Path(args.event).read_text(encoding="utf-8"))
        pr = event["pull_request"]
        branch = branch or pr["head"]["ref"]
        base = base or pr["base"]["sha"]
        author = author or pr["user"]["login"]
        body, draft = pr.get("body") or "", bool(pr.get("draft"))
        token, repo = os.environ.get("GITHUB_TOKEN"), os.environ.get("GITHUB_REPOSITORY")
        if token and repo and not args.no_api:
            head_sha = git.rev(args.head)
            mb = git.merge_base(git.rev(base), head_sha)
            try:
                logins = pr_commit_logins(repo, mb, head_sha, token, pr.get("commits"))
            except (GitHubError, urllib.error.URLError) as e:
                why = f"cannot read the commit authors from GitHub: {e}"
                print(f"violation: {why}")
                _summary(f"### Lane guard\n`{branch}`: 1 violation(s)\n- ❌ {why}")
                return 1
    if args.body_file:
        body = Path(args.body_file).read_text(encoding="utf-8")
    if not branch or not base:
        print("check-pr needs --branch and --base, or --event", file=sys.stderr)
        return 2
    report = check_pr(lmap, git, base, args.head, branch, author, logins, body, draft)
    lane = f" lane {report.pr_lane}" if report.pr_lane else ""
    print(
        f"branch {branch}: team {report.pr_team or '?'}{lane}; lanes touched: "
        + (", ".join(f"{k} ({v})" for k, v in sorted(report.lanes_touched.items())) or "none")
    )
    for n in report.notes:
        print(f"note: {n}")
    for v in report.violations:
        print(f"violation: {v}")
    md = ["### Lane guard", f"`{branch}`: {'OK' if report.ok else f'{len(report.violations)} violation(s)'}"]
    md += [f"- ❌ {v}" for v in report.violations] + [f"- {n}" for n in report.notes]
    _summary("\n".join(md))
    return 0 if report.ok else 1


def main(argv: Sequence[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--root", help="repository root (default: the git top level of the current directory)")
    ap.add_argument(
        "--config", default=DEFAULT_CONFIG, help=f"lane map, relative to the root ({DEFAULT_CONFIG})"
    )
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("audit", help="count tracked files per lane, list reserved patterns and sections")
    p = sub.add_parser("owner", help="print the lane of paths (PATH or DOC:LINE)")
    p.add_argument("paths", nargs="+")
    p = sub.add_parser("codeowners", help="write or check CODEOWNERS from the lane map")
    p.add_argument("--check", action="store_true")
    p.add_argument("--rev", help="read the lane map and CODEOWNERS from this revision")
    p = sub.add_parser("cross-imports", help="fail on new test files that import the other team's code")
    p.add_argument("--rev", help="read the tree at this revision")
    p.add_argument("--base-rev", help="the base branch: the grandfather list may only lose entries")
    p.add_argument("--write", action="store_true", help="rewrite the grandfather list (c/ PR only)")
    p = sub.add_parser("check-pr", help="check a PR's commits against the lane map")
    p.add_argument("--event", help="GitHub event JSON (pull_request or pull_request_target)")
    p.add_argument("--branch")
    p.add_argument("--base")
    p.add_argument("--head", default="HEAD")
    p.add_argument("--author", help="PR author's GitHub login (needed for c/ branches)")
    p.add_argument("--body-file")
    p.add_argument("--no-api", action="store_true", help="do not ask GitHub for commit authors")
    args = ap.parse_args(argv)
    root = Path(args.root) if args.root else None
    if root is None:
        top = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True)
        if top.returncode != 0:
            print("not inside a git repository; pass --root", file=sys.stderr)
            return 2
        root = Path(top.stdout.strip())
    git = Git(root)
    handlers = {
        "audit": cmd_audit,
        "owner": cmd_owner,
        "codeowners": cmd_codeowners,
        "cross-imports": cmd_cross_imports,
        "check-pr": cmd_check_pr,
    }
    try:
        return handlers[args.cmd](args, git)
    except LaneMapError as e:
        print(f"lane map error: {e}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
