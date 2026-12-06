"""Card file intake: §3.2 items 1-5 and lineage attachment (§3.1, §5).

Two steps, both pure:

- ``parse_cards(text)`` reads a card file (a JSON array, or ``{"cards": [...]}``)
  into ``CardSpec`` objects. It is strict: duplicate or unknown keys, wrong
  types, bad enums, manager-owned fields (§3.1: id, lineage_id, size, runner,
  verdict policy, credentials are the manager's) and unsafe paths or argv are
  errors. It raises ``CardFileError`` holding every error found.
- ``intake(specs, ...)`` runs the deterministic plan review of §3.2 items 1-5
  against the goal and the cards already stored, then attaches lineages. It is
  all-or-nothing: on any error nothing is accepted and no id is issued.

Item map (codes in parentheses):

1. schema (``validate_spec``) and no cycle in ``depends_on`` plus the
   acceptance edge "build after its test card's pin" (``cycle``);
2. path separation: cards that may run at the same time do not share
   ``owns_paths`` (``owns_overlap``); build and chore cards stay off every
   acceptance path, and build cards sharing a test card do not share
   acceptance paths (``acceptance_overlap``); a test card owns exactly its
   acceptance paths (``test_owns_mismatch``); non-plan cards cannot own
   protected files or import hijack names (``protected_path``), build cards
   cannot own globs that name only test files (``test_file_owned``), nobody
   owns control files (``control_file``), and plan cards that may touch
   protected files are raised to size standard (§9.3) with a note;
3. every build card names a test card and has done_criteria and test ids; a
   non-e2e test card's own test ids are among its build cards' test ids, and
   it lists none when it has own acceptance paths outside its build cards'
   (``unclaimed_test_ids``: test files there ride with no build card);
4. exactly one end-to-end acceptance card per goal;
5. ``effect_request`` within the goal's allowed effects; SE4 always refused
   before the P3 broker (§6.1); SE3 refused for worker cards (§9.2); a card that
   needs a worker runner the manager cannot place it in yet (``runner_for``:
   ``untrusted_inputs`` and SE2 need R2, which comes with P1c) refused
   (``no_runner_for_card``, owner decision 2026-12-07, DN-05).

Overlap with cards already stored is not an error: it is how a re-planned
card joins the lineage of earlier work (§3.1). Keeping two overlapping cards
from running at once is the scheduler's job.

With ``base_paths`` (the files of the repo's main tree, DN-14) intake also reads the
base tree while the card's author is there to fix it: a ``context_files`` entry that
neither main nor any card the card waits for provides (``context_missing``), and a
literal owns path that would add a module named like a standard library module at
the tree root or right under ``src/`` (``new_stdlib_module``, the §8.1 item 1 check
would fail every attempt) are refused; a path in the instructions that exists in main
but lies outside the card's paths, or a test file named to a build card, only adds a
note. The scheduler checks the first two again on the start tree (``base_tree_problems``).
"""

from __future__ import annotations

import json
import math
import re
import unicodedata
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from typing import Any

from orch import ids, redact
from orch import protected as prot
from orch.checks import is_test_file
from orch.checks.criteria import CriterionRefused, _strip_params, inject_junit
from orch.model import (
    Acceptance,
    Card,
    CardKind,
    CardSpec,
    CardState,
    DoneCriterion,
    Effect,
    Expect,
    Goal,
    GoalState,
    Runner,
    Size,
)

SLUG_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")

TIMEOUT_MIN, TIMEOUT_MAX = 1, 720
# P1a-DEFAULT: size limits of one card file.
MAX_CARDS = 200
TITLE_MAX = 200
INSTRUCTIONS_MAX = 20_000
LIST_MAX = 64
ARGV_MAX = 64
ARG_MAX_CHARS = 1000
PATH_MAX_CHARS = 400

# ---------------------------------------------------------------------------
# Error codes (stable; callers match on them)

E_JSON = "bad_json"
E_SHAPE = "bad_shape"
E_EMPTY_FILE = "empty_file"
E_TOO_MANY = "too_many_cards"
E_UNKNOWN_KEY = "unknown_key"
E_DUP_KEY = "duplicate_key"
E_MANAGER_FIELD = "manager_field"
E_MISSING = "missing_field"
E_TYPE = "bad_type"
E_ENUM = "bad_enum"
E_EMPTY = "empty_text"
E_TEXT = "bad_text"
E_SECRET = "secret_in_card"
E_SLUG = "bad_slug"
E_DUP_SLUG = "duplicate_slug"
E_SLUG_TAKEN = "slug_taken"
E_PATH = "bad_path"
E_TIMEOUT = "bad_timeout"
E_NUMBER = "bad_number"
E_KIND_FIELD = "kind_field"
E_ARGV = "bad_argv"
E_RUNNER = "bad_runner"
E_REPORT_FLAG = "report_flag"
E_EXPECT = "bad_expect"
E_REF = "unknown_ref"
E_GOAL = "goal_closed"
E_CYCLE = "cycle"
E_OVERLAP = "owns_overlap"
E_ACCEPTANCE_OVERLAP = "acceptance_overlap"
E_TEST_OWNS = "test_owns_mismatch"
E_PROTECTED = "protected_path"
E_TEST_FILE = "test_file_owned"
E_UNCLAIMED_TEST_IDS = "unclaimed_test_ids"
E_CONTROL = "control_file"
E_NO_ACCEPTANCE = "no_acceptance"
E_NO_CRITERIA = "no_done_criteria"
E_NO_TEST_IDS = "no_test_ids"
E_ACCEPTANCE_CARD = "bad_acceptance_card"
E_E2E_MISSING = "end_to_end_missing"
E_E2E_DUP = "end_to_end_duplicate"
E_EFFECT = "effect_not_allowed"
E_SE3 = "effect_se3"
E_SE4 = "effect_se4"
E_PLACEMENT = "no_runner_for_card"
E_CONTEXT_MISSING = "context_missing"
E_NEW_STDLIB = "new_stdlib_module"

#: Worker runner classes the manager can place a card in now (§7.1). P1a-DEFAULT (owner
#: decision 2026-12-07, DN-05): the Mac R1 only; R2 worker placement comes with P1c.
WORKER_RUNNERS: frozenset[Runner] = frozenset({Runner.R1})


def runner_for(spec: CardSpec) -> Runner:
    """The lowest runner class a worker card may run in (§6.1, §7.1): R2 for
    ``untrusted_inputs`` (never an R1 with the host's agy login or open egress) and for
    SE2 (package installs, tests that need the network); R1 otherwise. P1a-DEFAULT: SE0
    worker cards run in R1 like SE1 (R0 is for judges and planners)."""
    if spec.untrusted_inputs or spec.effect_request.rank >= Effect.SE2.rank:
        return Runner.R2
    return Runner.R1


def placement_problem(spec: CardSpec, runners: frozenset[Runner] = WORKER_RUNNERS) -> str | None:
    """Why no worker runner the manager has can take the card (Korean), or None (DN-05).
    Intake refuses such a card; ``_start_attempt`` holds one stored before this rule."""
    need = runner_for(spec)
    if need in runners:
        return None
    what = f"{spec.effect_request.value} 카드"
    if spec.untrusted_inputs:
        what = "외부 입력을 읽는 카드(untrusted_inputs)"
    return (
        f"{what}는 {need.value} 이상 작업자에서만 돌 수 있는데 {need.value} 작업자 배치는 "
        "P1c부터 있습니다(§6.1). 지금은 받지 않으니 외부 입력이나 네트워크 없이 할 수 있게 나누세요"
    )


@dataclass(frozen=True)
class IntakeError:
    """One refusal. ``slug`` names the card (or ``#n`` when it has no valid slug), None for the file."""

    code: str
    slug: str | None
    message_ko: str


class CardFileError(ValueError):
    """A card file that does not parse. ``errors`` holds every problem found."""

    def __init__(self, errors: Sequence[IntakeError]) -> None:
        self.errors = tuple(errors)
        super().__init__("; ".join(f"{e.slug or '-'}: {e.message_ko}" for e in self.errors))


# ---------------------------------------------------------------------------
# Keys

_KEYS = frozenset(
    {
        "slug",
        "kind",
        "title",
        "instructions",
        "depends_on",
        "owns_paths",
        "acceptance",
        "done_criteria",
        "size_planned",
        "effect_request",
        "untrusted_inputs",
        "timeout_min",
        "context_files",
        "milestone",
        "artifact_out_est_gb",
        "input_refs",
        "end_to_end",
    }
)
_REQUIRED = ("slug", "kind", "title", "instructions")

#: Fields the manager sets (§3.1). The goal and repo come from `orch card add <goal-id>`.
_MANAGER_KEYS = frozenset(
    {
        "id",
        "card_id",
        "lineage_id",
        "lineage",
        "goal_ref",
        "goal_id",
        "repo_id",
        "size",
        "runner",
        "runner_class",
        "verdict",
        "verdict_policy",
        "judge",
        "verifier",
        "credentials",
        "credential",
        "state",
        "acceptance_ref",
        "acceptance_hashes",
        "offering",
        "route",
        "model",
    }
)
_ACCEPTANCE_KEYS = frozenset({"card", "paths", "test_ids"})
_CRITERION_KEYS = frozenset({"runner", "argv", "expect"})
_EXPECT_KEYS = frozenset({"tests_min", "failed", "skipped"})


# ---------------------------------------------------------------------------
# done_criteria argv (§3.1)

#: argv must start with one of these prefixes, element for element (no paths, no shells).
#: P1a-DEFAULT: no uv/poetry/pnpm/yarn wrappers yet.
RUNNER_PREFIXES: dict[str, tuple[tuple[str, ...], ...]] = {
    "pytest": (("pytest",), ("py.test",), ("python", "-m", "pytest"), ("python3", "-m", "pytest")),
    "vitest": (("vitest",), ("npx", "vitest")),
    "jest": (("jest",), ("npx", "jest")),
    "go": (("go", "test"), ("gotestsum",)),
    "cargo": (("cargo", "nextest"),),
}
_SHELLS = frozenset({"sh", "bash", "zsh", "dash", "fish", "ksh", "env", "-c", "/bin/sh", "/bin/bash"})

#: Option names (lower case, leading dashes and "=value" removed) a card may not pass, for any
#: runner. Report and config output is the manager's (§3.1: it injects the JUnit path); the rest
#: would let a run pass without the tests passing: retries, snapshot updates, setup hooks,
#: other configs or roots, exec wrappers. P1a-DEFAULT: the list beyond the JUnit flags.
_REFUSED_NAMES = frozenset(
    {
        "reporter",
        "reporters",
        "outputfile",
        "output-file",
        "testresultsprocessor",
        "test-results-processor",
        "message-format",
        "profile",
        "tool-config-file",
        "config-file",
        "config",
        "result-log",
        "report-log",
        "html",
        "rootdir",
        "root",
        "override-ini",
        "passwithnotests",
        "retries",
        "reruns",
        "updatesnapshot",
        "update-snapshot",
        "snapshot-update",
        "update",
        "force-regen",
        "setupfiles",
        "setupfilesafterenv",
        "globalsetup",
        "globalteardown",
        "raw-command",
        "post-run-command",
        "watch",
        "exec",
        "toolexec",
        "overlay",
    }
)
_REFUSED_PREFIXES = ("junit", "json", "outputfile", "reporter", "rerun", "inline-snapshot")
#: pytest short options that take a value; a combined form like "-kfoo" is that option's value.
_PYTEST_VALUE_SHORT = frozenset("kmrnWw")


def _flag_name(arg: str) -> str:
    return arg.lstrip("-").split("=", 1)[0].lower()


def refused_flag(runner: str, argv: Sequence[str], index: int) -> str | None:
    """Korean reason when ``argv[index]`` is an option the card may not set, else None."""
    arg = argv[index]
    if not arg.startswith("-") or arg == "-" or arg == "--":
        return None
    single = not arg.startswith("--")
    if runner == "pytest" and single:
        body = arg[1:]
        if body.startswith("p"):
            value = body[1:] or (argv[index + 1] if index + 1 < len(argv) else "")
            return None if value.startswith("no:") else "플러그인(-p)은 카드에서 넣을 수 없습니다"
        if body[:1] in ("c", "o"):
            return f"'{arg}'(설정 파일·설정 덮어쓰기)는 카드에서 쓸 수 없습니다"
        if body[:1] in _PYTEST_VALUE_SHORT:
            return None
        if set(body) & {"p", "c", "o"}:
            return f"'{arg}'처럼 묶은 짧은 옵션에 -p, -c, -o를 넣을 수 없습니다"
        return None
    if runner in ("vitest", "jest") and single and arg[1:].isalpha() and set(arg[1:]) & {"c", "u"}:
        return f"'{arg}'(설정 파일·스냅샷 갱신)는 카드에서 쓸 수 없습니다"
    if runner == "cargo" and single and arg[1:2] in ("P", "Z"):
        return f"'{arg}'(프로필·불안정 옵션)는 카드에서 쓸 수 없습니다"
    name = _flag_name(arg)
    if runner != "go" and single and len(name) <= 1:
        return None
    if name in _REFUSED_NAMES or name.startswith(_REFUSED_PREFIXES):
        if name.startswith("junit") or name in ("reporter", "reporters", "outputfile", "message-format"):
            return f"'{arg}': 결과 파일 경로는 관리 프로그램이 넣습니다"
        return f"'{arg}'는 카드에서 쓸 수 없습니다"
    return None


def _value_part(arg: str) -> str:
    if arg.startswith("-") and "=" in arg:
        return arg.split("=", 1)[1]
    return arg


# ---------------------------------------------------------------------------
# Spec validation (item 1, also run on specs built in code)

#: Zero-width (non-)joiners stay allowed (emoji, some scripts); every other format character
#: (bidi controls, zero-width spaces, tag characters) is refused. P1a-DEFAULT.
_CF_ALLOWED = frozenset({chr(0x200C), chr(0x200D)})


def _text_problem(text: str, *, multiline: bool) -> str | None:
    for ch in text:
        if multiline and ch in "\n\t\r":
            continue
        cat = unicodedata.category(ch)
        if cat == "Cc":
            return "제어 문자가 있습니다"
        if cat == "Cf" and ch not in _CF_ALLOWED:
            return "보이지 않는 서식 문자(방향 제어, 폭 없는 공백 등)가 있습니다"
    return None


def path_problem(path: str) -> str | None:
    """Korean reason when ``path`` is not a safe repo-relative POSIX glob or path, else None."""
    if not isinstance(path, str) or not path.strip():
        return "경로가 비어 있습니다"
    if len(path) > PATH_MAX_CHARS:
        return "경로가 너무 깁니다"
    if path != path.strip():
        return "경로 앞뒤에 공백이 있습니다"
    if path.startswith(("/", "~")) or re.match(r"^[A-Za-z]:", path):
        return "절대 경로는 쓸 수 없습니다"
    if "\\" in path or _text_problem(path, multiline=False):
        return "경로에 쓸 수 없는 문자가 있습니다"
    segs = path[:-1].split("/") if path.endswith("/") else path.split("/")
    if any(s in ("", ".", "..") for s in segs):
        return "경로에 빈 칸, '.', '..'은 쓸 수 없습니다"
    if any(s.casefold() == ".git" for s in segs):
        return "'.git' 경로는 쓸 수 없습니다"
    return None


def _norm_glob(glob: str) -> str:
    return glob + "**" if glob.endswith("/") else glob


def validate_spec(spec: CardSpec) -> list[IntakeError]:
    """§3.2 item 1 on one spec: everything that can be judged from the card alone."""
    errs: list[IntakeError] = []
    slug = spec.slug if isinstance(spec.slug, str) and SLUG_RE.match(spec.slug) else None

    def err(code: str, msg: str) -> None:
        errs.append(IntakeError(code, slug or (spec.slug if isinstance(spec.slug, str) else None), msg))

    if slug is None:
        err(E_SLUG, "slug는 영문·숫자로 시작하고 영문·숫자·'.'·'_'·'-'로 64자 이내여야 합니다")
    elif ids.is_id(slug):
        err(E_SLUG, "slug가 관리 프로그램 id와 같은 모양입니다. 다른 이름을 쓰세요")
    if not isinstance(spec.kind, CardKind):
        err(E_ENUM, "kind는 build, test, plan, chore 중 하나여야 합니다")
        return errs
    for name, value, limit, multi in (
        ("title", spec.title, TITLE_MAX, False),
        ("instructions", spec.instructions, INSTRUCTIONS_MAX, True),
    ):
        if not isinstance(value, str) or not value.strip():
            err(E_EMPTY, f"'{name}'가 비어 있습니다")
            continue
        if len(value) > limit:
            err(E_TEXT, f"'{name}'가 너무 깁니다({limit}자 이내)")
        problem = _text_problem(value, multiline=multi)
        if problem:
            err(E_TEXT, f"'{name}'에 {problem}")
        if redact.find(value):
            err(E_SECRET, f"'{name}'에 비밀값으로 보이는 문자열이 있습니다")
    if not isinstance(spec.size_planned, Size):
        err(E_ENUM, "size_planned는 trivial, small, standard, large 중 하나여야 합니다")
    if not isinstance(spec.effect_request, Effect):
        err(E_ENUM, "effect_request는 SE0~SE4 중 하나여야 합니다")
    if (
        not isinstance(spec.timeout_min, int)
        or isinstance(spec.timeout_min, bool)
        or not TIMEOUT_MIN <= spec.timeout_min <= TIMEOUT_MAX
    ):
        err(E_TIMEOUT, f"timeout_min은 {TIMEOUT_MIN}~{TIMEOUT_MAX} 사이 정수여야 합니다")
    if spec.artifact_out_est_gb is not None and (
        isinstance(spec.artifact_out_est_gb, bool)
        or not isinstance(spec.artifact_out_est_gb, int | float)
        or not math.isfinite(spec.artifact_out_est_gb)
        or spec.artifact_out_est_gb < 0
    ):
        err(E_NUMBER, "artifact_out_est_gb는 0 이상의 수여야 합니다")

    for name, paths in (("owns_paths", spec.owns_paths), ("context_files", spec.context_files)):
        if len(paths) > LIST_MAX:
            err(E_SHAPE, f"'{name}' 항목이 너무 많습니다({LIST_MAX}개 이내)")
        for p in paths:
            problem = path_problem(p)
            if problem:
                err(E_PATH, f"{name} '{p}': {problem}")
        if len(set(paths)) != len(paths):
            err(E_SHAPE, f"'{name}'에 같은 경로가 두 번 있습니다")
    if len(set(spec.depends_on)) != len(spec.depends_on):
        err(E_SHAPE, "depends_on에 같은 카드가 두 번 있습니다")
    for ref in spec.depends_on:
        if not isinstance(ref, str) or not ref:
            err(E_TYPE, "depends_on 항목은 비지 않은 문자열이어야 합니다")
    for ref in spec.input_refs:
        if not isinstance(ref, str) or not ref.strip() or _text_problem(ref, multiline=False):
            err(E_TYPE, "input_refs 항목은 비지 않은 문자열이어야 합니다")

    kind = spec.kind
    if spec.end_to_end and kind is not CardKind.TEST:
        err(E_KIND_FIELD, "end_to_end는 test 카드에만 쓸 수 있습니다")
    if not spec.owns_paths and kind is not CardKind.PLAN:
        err(E_MISSING, "owns_paths가 비어 있습니다")

    acc = spec.acceptance
    if acc is not None:
        if kind in (CardKind.PLAN, CardKind.CHORE):
            err(E_KIND_FIELD, f"{kind.value} 카드에는 acceptance를 쓰지 않습니다")
        if kind is CardKind.TEST and acc.card != spec.slug:
            err(E_ACCEPTANCE_CARD, "test 카드의 acceptance.card는 비워 두거나 자기 slug여야 합니다")
        bad_ref = not isinstance(acc.card, str) or not acc.card or acc.card == spec.slug
        if kind is CardKind.BUILD and bad_ref:
            err(E_ACCEPTANCE_CARD, "build 카드의 acceptance.card에는 수락 테스트 카드를 적어야 합니다")
        if not acc.paths:
            err(E_MISSING, "acceptance.paths가 비어 있습니다")
        for p in acc.paths:
            problem = path_problem(p)
            if problem:
                err(E_PATH, f"acceptance.paths '{p}': {problem}")
        for t in acc.test_ids:
            if not isinstance(t, str) or not t.strip() or _text_problem(t, multiline=False):
                err(E_TYPE, "acceptance.test_ids 항목은 비지 않은 문자열이어야 합니다")
    if kind is CardKind.BUILD:
        if acc is None:
            err(E_NO_ACCEPTANCE, "build 카드에는 수락 테스트 카드(acceptance)가 있어야 합니다")
        elif not acc.test_ids:
            err(E_NO_TEST_IDS, "acceptance.test_ids가 비어 있습니다")
        if not spec.done_criteria:
            err(E_NO_CRITERIA, "build 카드에는 기계 판정 기준(done_criteria)이 있어야 합니다")
    if kind is CardKind.TEST:
        # P1a-DEFAULT: test cards need done_criteria too; the red check (§3.2 item 6) runs them.
        if not spec.done_criteria:
            err(E_NO_CRITERIA, "test 카드에는 red 확인에 쓸 done_criteria가 있어야 합니다")
        if spec.end_to_end and (acc is None or not acc.paths or not acc.test_ids):
            err(E_NO_TEST_IDS, "종단 수락 카드에는 acceptance.paths와 test_ids가 있어야 합니다")

    if len(spec.done_criteria) > LIST_MAX:
        err(E_SHAPE, "done_criteria가 너무 많습니다")
    for crit in spec.done_criteria:
        for code, msg in _criterion_problems(crit, kind):
            err(code, msg)
    return errs


def _criterion_problems(crit: DoneCriterion, kind: CardKind) -> list[tuple[str, str]]:
    out: list[tuple[str, str]] = []
    if crit.runner not in RUNNER_PREFIXES:
        out.append((E_RUNNER, f"runner '{crit.runner}'는 지원하지 않습니다(pytest, vitest, jest, go, cargo)"))
        return out
    argv = crit.argv
    if not argv or not all(isinstance(a, str) for a in argv):
        out.append((E_ARGV, "argv는 비지 않은 문자열 배열이어야 합니다"))
        return out
    if len(argv) > ARGV_MAX or any(len(a) > ARG_MAX_CHARS or "\x00" in a for a in argv):
        out.append((E_ARGV, "argv가 너무 길거나 쓸 수 없는 문자가 있습니다"))
        return out
    if argv[0] in _SHELLS or argv[0].rsplit("/", 1)[-1] in _SHELLS:
        out.append((E_ARGV, "셸(sh, bash, -c)로 실행할 수 없습니다. 실행 파일과 인자를 배열로 적으세요"))
        return out
    prefixes = RUNNER_PREFIXES[crit.runner]
    prefix = next((p for p in prefixes if tuple(argv[: len(p)]) == p), None)
    if prefix is None:
        allowed = " / ".join(" ".join(p) for p in prefixes)
        out.append((E_ARGV, f"{crit.runner}의 argv는 '{allowed}'로 시작해야 합니다"))
        return out
    for i in range(len(prefix), len(argv)):
        reason = refused_flag(crit.runner, argv, i)
        if reason:
            out.append((E_REPORT_FLAG, reason))
            continue
        value = _value_part(argv[i])
        if value.startswith(("/", "~")) or ".." in value.split("/"):
            out.append((E_ARGV, f"argv '{argv[i]}': 저장소 밖 경로는 쓸 수 없습니다"))
    # Same check R2 applies at run time, so a card is never accepted and then refused (§3.1).
    try:
        inject_junit(crit, "/out/intake-dry-run.xml")
    except CriterionRefused as e:
        out.append((E_RUNNER, str(e)))
    exp = crit.expect
    for name in ("tests_min", "failed", "skipped"):
        v = getattr(exp, name)
        if not isinstance(v, int) or isinstance(v, bool) or v < 0:
            out.append((E_EXPECT, f"expect.{name}은 0 이상의 정수여야 합니다"))
            return out
    if exp.tests_min < 1:
        out.append((E_EXPECT, "expect.tests_min은 1 이상이어야 합니다"))
    if exp.failed != 0:
        out.append((E_EXPECT, "expect.failed는 0이어야 합니다"))
    # P1a-DEFAULT: skipped > 0 is allowed only on plan and chore cards (not acceptance criteria).
    if exp.skipped != 0 and kind in (CardKind.BUILD, CardKind.TEST):
        out.append((E_EXPECT, "수락 기준의 expect.skipped는 0이어야 합니다"))
    return out


# ---------------------------------------------------------------------------
# Parsing


class _Collector:
    def __init__(self) -> None:
        self.errors: list[IntakeError] = []

    def add(self, code: str, label: str | None, msg: str) -> None:
        self.errors.append(IntakeError(code, label, msg))


def _pairs_hook(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for k, v in pairs:
        if k in out:
            raise ValueError(f"duplicate key {k!r}")
        out[k] = v
    return out


def _bad_constant(name: str) -> Any:
    raise ValueError(f"{name} is not allowed")


def _str_list(raw: Any, name: str, label: str, col: _Collector) -> tuple[str, ...] | None:
    if raw is None:
        return ()
    if not isinstance(raw, list) or not all(isinstance(x, str) for x in raw):
        col.add(E_TYPE, label, f"'{name}'는 문자열 배열이어야 합니다")
        return None
    return tuple(raw)


def _check_keys(
    obj: dict[str, Any], allowed: frozenset[str], where: str, label: str, col: _Collector
) -> None:
    for key in obj:
        if where == "" and key in _MANAGER_KEYS:
            col.add(E_MANAGER_FIELD, label, f"'{key}'는 관리 프로그램이 정합니다. 카드 파일에서 빼 주세요")
        elif key not in allowed:
            col.add(E_UNKNOWN_KEY, label, f"모르는 항목 '{where}{key}'")


def _int(raw: Any) -> bool:
    return isinstance(raw, int) and not isinstance(raw, bool)


def _parse_one(obj: Any, index: int, col: _Collector) -> CardSpec | None:
    label = f"#{index + 1}"
    if not isinstance(obj, dict):
        col.add(E_SHAPE, label, "카드는 JSON 객체여야 합니다")
        return None
    raw_slug = obj.get("slug")
    if isinstance(raw_slug, str) and SLUG_RE.match(raw_slug):
        label = raw_slug
    before = len(col.errors)
    _check_keys(obj, _KEYS, "", label, col)
    for key in _REQUIRED:
        if key not in obj:
            col.add(E_MISSING, label, f"'{key}' 항목이 필요합니다")
    if len(col.errors) > before and any(k not in obj for k in _REQUIRED):
        return None

    def get_str(key: str) -> str | None:
        v = obj.get(key)
        if not isinstance(v, str):
            col.add(E_TYPE, label, f"'{key}'는 문자열이어야 합니다")
            return None
        return v

    slug = get_str("slug")
    title = get_str("title")
    instructions = get_str("instructions")
    kind_raw = obj.get("kind")
    try:
        kind = CardKind(kind_raw)
    except ValueError:
        col.add(E_ENUM, label, "kind는 build, test, plan, chore 중 하나여야 합니다")
        kind = None

    kwargs: dict[str, Any] = {}
    for key in ("depends_on", "owns_paths", "context_files", "input_refs"):
        v = _str_list(obj.get(key), key, label, col)
        if v is not None:
            kwargs[key] = tuple(_norm_glob(p) for p in v) if key == "owns_paths" else v
    if "size_planned" in obj:
        try:
            kwargs["size_planned"] = Size(obj["size_planned"])
        except ValueError:
            col.add(E_ENUM, label, "size_planned는 trivial, small, standard, large 중 하나여야 합니다")
    if "effect_request" in obj:
        try:
            kwargs["effect_request"] = Effect(obj["effect_request"])
        except ValueError:
            col.add(E_ENUM, label, "effect_request는 SE0~SE4 중 하나여야 합니다")
    for key in ("untrusted_inputs", "end_to_end"):
        if key in obj:
            if not isinstance(obj[key], bool):
                col.add(E_TYPE, label, f"'{key}'는 true 또는 false여야 합니다")
            else:
                kwargs[key] = obj[key]
    if "timeout_min" in obj:
        if not _int(obj["timeout_min"]):
            col.add(E_TIMEOUT, label, f"timeout_min은 {TIMEOUT_MIN}~{TIMEOUT_MAX} 사이 정수여야 합니다")
        else:
            kwargs["timeout_min"] = obj["timeout_min"]
    if obj.get("milestone") is not None:
        if not isinstance(obj["milestone"], str) or not obj["milestone"].strip():
            col.add(E_TYPE, label, "'milestone'은 문자열이어야 합니다")
        else:
            kwargs["milestone"] = obj["milestone"]
    if obj.get("artifact_out_est_gb") is not None:
        v = obj["artifact_out_est_gb"]
        try:
            if isinstance(v, bool) or not isinstance(v, int | float):
                raise TypeError
            kwargs["artifact_out_est_gb"] = float(v)
        except (TypeError, OverflowError):
            col.add(E_NUMBER, label, "artifact_out_est_gb는 0 이상의 수여야 합니다")

    acc_raw = obj.get("acceptance")
    if acc_raw is not None:
        if not isinstance(acc_raw, dict):
            col.add(E_TYPE, label, "'acceptance'는 객체여야 합니다")
        else:
            _check_keys(acc_raw, _ACCEPTANCE_KEYS, "acceptance.", label, col)
            # A test card may leave acceptance.card out (or empty); it then names itself.
            card_ref = acc_raw.get("card") or (slug if kind is CardKind.TEST else None)
            paths = _str_list(acc_raw.get("paths"), "acceptance.paths", label, col)
            tids = _str_list(acc_raw.get("test_ids"), "acceptance.test_ids", label, col)
            if card_ref is not None and not isinstance(card_ref, str):
                col.add(E_TYPE, label, "'acceptance.card'는 문자열이어야 합니다")
            elif paths is not None and tids is not None:
                kwargs["acceptance"] = Acceptance(
                    card=card_ref or "", paths=tuple(_norm_glob(p) for p in paths), test_ids=tids
                )

    crit_raw = obj.get("done_criteria")
    if crit_raw is not None:
        if not isinstance(crit_raw, list):
            col.add(E_TYPE, label, "'done_criteria'는 배열이어야 합니다")
        else:
            crits = []
            for c in crit_raw:
                crit = _parse_criterion(c, label, col)
                if crit is not None:
                    crits.append(crit)
            kwargs["done_criteria"] = tuple(crits)

    if len(col.errors) > before or slug is None or title is None or instructions is None or kind is None:
        return None
    return CardSpec(slug=slug, kind=kind, title=title, instructions=instructions, **kwargs)


def _parse_criterion(raw: Any, label: str, col: _Collector) -> DoneCriterion | None:
    if not isinstance(raw, dict):
        col.add(E_TYPE, label, "done_criteria 항목은 객체여야 합니다")
        return None
    _check_keys(raw, _CRITERION_KEYS, "done_criteria.", label, col)
    runner, argv = raw.get("runner"), raw.get("argv")
    ok = True
    if not isinstance(runner, str):
        col.add(E_RUNNER, label, "done_criteria.runner는 문자열이어야 합니다")
        ok = False
    if not isinstance(argv, list) or not argv or not all(isinstance(a, str) for a in argv):
        col.add(E_ARGV, label, "done_criteria.argv는 비지 않은 문자열 배열이어야 합니다(셸 문자열 금지)")
        ok = False
    exp_raw = raw.get("expect", {})
    expect = Expect()
    if not isinstance(exp_raw, dict):
        col.add(E_EXPECT, label, "done_criteria.expect는 객체여야 합니다")
        ok = False
    else:
        _check_keys(exp_raw, _EXPECT_KEYS, "done_criteria.expect.", label, col)
        for key, value in exp_raw.items():
            if key in _EXPECT_KEYS and not _int(value):
                col.add(E_EXPECT, label, f"expect.{key}는 정수여야 합니다")
                ok = False
        if ok:
            expect = Expect(**{k: v for k, v in exp_raw.items() if k in _EXPECT_KEYS})
    if not ok:
        return None
    return DoneCriterion(runner=runner, argv=tuple(argv), expect=expect)


def parse_cards(text: str | bytes) -> list[CardSpec]:
    """Card file -> specs. Raises ``CardFileError`` with every problem (§3.2 item 1 schema part)."""
    col = _Collector()
    try:
        data = json.loads(text, object_pairs_hook=_pairs_hook, parse_constant=_bad_constant)
    except (ValueError, UnicodeDecodeError) as exc:
        code = E_DUP_KEY if "duplicate key" in str(exc) else E_JSON
        msg = "같은 항목이 두 번 있습니다" if code == E_DUP_KEY else "카드 파일이 올바른 JSON이 아닙니다"
        raise CardFileError([IntakeError(code, None, f"{msg}: {exc}")]) from None
    shape = IntakeError(E_SHAPE, None, '카드 파일은 배열이나 {"cards": [...]}여야 합니다')
    if isinstance(data, dict):
        if set(data) != {"cards"}:
            raise CardFileError([shape])
        data = data["cards"]
    if not isinstance(data, list):
        raise CardFileError([shape])
    if not data:
        raise CardFileError([IntakeError(E_EMPTY_FILE, None, "카드가 하나도 없습니다")])
    if len(data) > MAX_CARDS:
        raise CardFileError([IntakeError(E_TOO_MANY, None, f"카드는 한 파일에 {MAX_CARDS}개까지입니다")])
    specs = []
    for i, obj in enumerate(data):
        spec = _parse_one(obj, i, col)
        if spec is not None:
            for e in validate_spec(spec):
                col.errors.append(e)
            specs.append(spec)
    col.errors.extend(_duplicate_slugs(specs))
    if col.errors:
        raise CardFileError(col.errors)
    return specs


def _duplicate_slugs(specs: Sequence[CardSpec]) -> list[IntakeError]:
    seen: set[str] = set()
    out = []
    for s in specs:
        if s.slug in seen:
            out.append(IntakeError(E_DUP_SLUG, s.slug, "같은 slug가 파일 안에 두 번 있습니다"))
        seen.add(s.slug)
    return out


# ---------------------------------------------------------------------------
# Intake


@dataclass(frozen=True, kw_only=True)
class LineageInfo:
    """An existing lineage as the manager stores it (§3.1, §5)."""

    id: str  # "L1"
    owns_paths: tuple[str, ...] = ()
    test_ids: tuple[str, ...] = ()
    held: bool = False  # three strikes or a blocked attempt (§5, §10); `orch unhold` clears it


@dataclass(frozen=True, kw_only=True)
class AcceptedCard:
    card: Card
    new_lineage: bool
    #: True when the card overlaps a held lineage: it must not start until `orch unhold` (§3.1).
    blocked_by_hold: bool = False
    held_lineages: tuple[str, ...] = ()
    #: Other lineages the card overlapped but did not join (it joined the oldest).
    also_overlapped: tuple[str, ...] = ()
    #: ``runner_for`` is R2: must be placed in R2 at least, no SE3+ (§6.1). Never True
    #: before P1c (intake refuses such cards, DN-05).
    needs_r2: bool = False
    notes_ko: tuple[str, ...] = ()


@dataclass(frozen=True, kw_only=True)
class IntakeResult:
    errors: tuple[IntakeError, ...] = ()
    cards: tuple[AcceptedCard, ...] = ()
    new_lineages: tuple[LineageInfo, ...] = ()

    @property
    def ok(self) -> bool:
        return not self.errors

    @property
    def untrusted(self) -> tuple[str, ...]:
        """Card ids that need R2 placement (§6.1, ``runner_for``); empty before P1c."""
        return tuple(a.card.id for a in self.cards if a.needs_r2)


@dataclass
class _Node:
    """A card under review: a submitted spec or a stored card of the same goal."""

    spec: CardSpec
    acceptance_paths: list[str] = field(default_factory=list)  # AP(T) for test cards
    test_ids: set[str] = field(default_factory=set)


def _err(errors: list[IntakeError], code: str, slug: str | None, msg: str) -> None:
    errors.append(IntakeError(code, slug, msg))


def intake(
    specs: Iterable[CardSpec],
    *,
    goal: Goal,
    existing_cards: Iterable[Card],
    issue_id: Callable[[ids.Kind], str],
    lineages: Iterable[LineageInfo],
    now: float = 0.0,
    base_paths: Iterable[str] | None = None,
) -> IntakeResult:
    """§3.2 items 1-5 plus lineage attachment. All-or-nothing.

    ``existing_cards``: cards already stored for the goal's repo. References
    (``depends_on``, ``acceptance.card``) resolve to cards of this file or to
    stored cards of the same goal, by slug or id. Acceptance paths of every
    non-cancelled stored card of the repo stay off-limits to build and chore
    cards. ``issue_id`` is called only when every check passed: card ids in
    file order, then one lineage id per new lineage. ``base_paths``: every file
    of the repo's main tree (None: not read, the base-tree checks are skipped).
    """
    specs = list(specs)
    errors: list[IntakeError] = []
    if goal.state in (GoalState.DONE, GoalState.CANCELLED):
        _err(errors, E_GOAL, None, f"목표 {goal.id}는 이미 끝났거나 취소되어 카드를 받을 수 없습니다")
        return IntakeResult(errors=tuple(errors))
    if not specs:
        return IntakeResult(errors=(IntakeError(E_EMPTY_FILE, None, "카드가 하나도 없습니다"),))
    if len(specs) > MAX_CARDS:
        msg = f"카드는 한 번에 {MAX_CARDS}개까지입니다"
        return IntakeResult(errors=(IntakeError(E_TOO_MANY, None, msg),))

    # Item 1: schema.
    for s in specs:
        errors.extend(validate_spec(s))
    errors.extend(_duplicate_slugs(specs))
    if errors:
        return IntakeResult(errors=tuple(errors))

    repo_cards = [c for c in existing_cards if c.repo_id == goal.repo_id]
    goal_cards = [c for c in repo_cards if c.goal_id == goal.id]
    old_by_ref: dict[str, Card] = {}
    for c in goal_cards:
        old_by_ref[c.id] = c
        old_by_ref.setdefault(c.spec.slug, c)
    for s in specs:
        if s.slug in old_by_ref:
            _err(errors, E_SLUG_TAKEN, s.slug, "이 목표에 같은 slug의 카드가 이미 있습니다")
    if errors:
        return IntakeResult(errors=tuple(errors))

    nodes: dict[str, _Node] = {s.slug: _Node(spec=s) for s in specs}

    def resolve(ref: str) -> _Node | Card | None:
        if ref in nodes:
            return nodes[ref]
        return old_by_ref.get(ref)

    # References, and the edges among submitted cards (item 1 cycle check).
    edges: dict[str, list[str]] = {s.slug: [] for s in specs}
    for s in specs:
        for ref in s.depends_on:
            target = resolve(ref)
            if target is None:
                _err(errors, E_REF, s.slug, f"depends_on의 '{ref}' 카드를 찾을 수 없습니다")
            elif isinstance(target, Card) and target.state is CardState.CANCELLED:
                _err(errors, E_REF, s.slug, f"depends_on의 '{ref}' 카드는 취소되었습니다")
            elif isinstance(target, _Node):
                edges[s.slug].append(ref)
        if s.kind is CardKind.BUILD and s.acceptance is not None:
            ref = s.acceptance.card
            target = resolve(ref)
            t_spec = target.spec if target is not None else None
            if target is None:
                _err(errors, E_ACCEPTANCE_CARD, s.slug, f"수락 테스트 카드 '{ref}'를 찾을 수 없습니다")
            elif t_spec is None or t_spec.kind is not CardKind.TEST:
                _err(errors, E_ACCEPTANCE_CARD, s.slug, f"'{ref}'는 test 카드가 아닙니다")
            elif isinstance(target, Card) and target.state is CardState.CANCELLED:
                _err(errors, E_ACCEPTANCE_CARD, s.slug, f"수락 테스트 카드 '{ref}'는 취소되었습니다")
            elif t_spec.end_to_end:
                # §3.1: the end-to-end tests merge alone after every build; they cannot ride with one.
                msg = "종단 수락 카드는 build 카드 하나의 수락 테스트가 될 수 없습니다"
                _err(errors, E_ACCEPTANCE_CARD, s.slug, msg)
            elif isinstance(target, _Node):
                edges[s.slug].append(target.spec.slug)
    cycle = _find_cycle(edges)
    if cycle:
        _err(errors, E_CYCLE, cycle[0], "카드 순서가 돌고 돕니다: " + " → ".join(cycle))
    if errors:
        return IntakeResult(errors=tuple(errors))

    # Acceptance paths and test ids per test card (AP(T) of item 2).
    for s in specs:
        if s.kind is CardKind.TEST and s.acceptance is not None:
            nodes[s.slug].acceptance_paths.extend(s.acceptance.paths)
            nodes[s.slug].test_ids.update(s.acceptance.test_ids)
    named: set[str] = set()
    claimed: dict[str, set[str]] = {}  # test card slug -> test ids its build cards list
    build_paths: dict[str, list[str]] = {}  # test card slug -> its build cards' acceptance paths
    for s in specs:
        if s.kind is CardKind.BUILD and s.acceptance is not None:
            target = resolve(s.acceptance.card)
            if isinstance(target, _Node):
                target.acceptance_paths.extend(s.acceptance.paths)
                target.test_ids.update(s.acceptance.test_ids)
                named.add(target.spec.slug)
                claimed.setdefault(target.spec.slug, set()).update(s.acceptance.test_ids)
                build_paths.setdefault(target.spec.slug, []).extend(s.acceptance.paths)
    # P1a-DEFAULT (§3.1, §3.2 item 3): a non-e2e test card writes the acceptance tests of
    # build cards and merges with them; with no build card naming it, its pin would never
    # reach main and its goal could never finish. A new test card comes with its build card.
    for s in specs:
        if s.kind is CardKind.TEST and not s.end_to_end and s.slug not in named:
            msg = "이 test 카드를 수락 테스트로 쓰는 build 카드가 없습니다. build 카드와 함께 넣으세요"
            _err(errors, E_ACCEPTANCE_CARD, s.slug, msg)
    for s in specs:
        if s.kind is CardKind.TEST and not s.end_to_end and s.slug in named and s.acceptance is not None:
            _check_own_test_ids(s, claimed.get(s.slug, set()), build_paths.get(s.slug, []), errors)

    all_acceptance: list[tuple[str, str]] = []  # (glob, owner slug or id)
    for c in repo_cards:
        if c.state is not CardState.CANCELLED and c.spec.acceptance is not None:
            owner = c.spec.acceptance.card if c.spec.kind is CardKind.BUILD else c.id
            all_acceptance.extend((g, owner) for g in c.spec.acceptance.paths)
    for s in specs:
        if s.acceptance is not None:
            owner = s.slug if s.kind is CardKind.TEST else s.acceptance.card
            all_acceptance.extend((g, owner) for g in s.acceptance.paths)

    notes: dict[str, list[str]] = {s.slug: [] for s in specs}
    raised: set[str] = set()
    _check_paths(specs, nodes, edges, all_acceptance, resolve, errors, notes, raised)
    _check_shared_test_card(specs, repo_cards, resolve, errors)
    if base_paths is not None:
        _check_base_tree(specs, resolve, frozenset(base_paths), errors, notes)

    # Item 4: exactly one end-to-end acceptance card per goal.
    e2e_old = [c for c in goal_cards if c.spec.end_to_end and c.state is not CardState.CANCELLED]
    e2e_new = [s for s in specs if s.end_to_end]
    total = len(e2e_old) + len(e2e_new)
    if total == 0:
        msg = "목표 전체를 덮는 종단 수락 카드(test, end_to_end: true)가 하나 있어야 합니다"
        _err(errors, E_E2E_MISSING, None, msg)
    elif total > 1:
        names = ", ".join([c.id for c in e2e_old] + [s.slug for s in e2e_new])
        first = e2e_new[0].slug if e2e_new else None
        _err(errors, E_E2E_DUP, first, f"종단 수락 카드가 둘 이상입니다: {names}")

    # Item 5: effect within the goal's permission.
    ceiling = max((e.rank for e in goal.allowed_effects), default=0)
    for s in specs:
        eff = s.effect_request
        if eff is Effect.SE4:
            msg = "SE4(배포·공개·결제 등) 카드는 아직 받지 않습니다. 브로커가 생기는 P3부터 됩니다"
            _err(errors, E_SE4, s.slug, msg)
        elif eff is Effect.SE3:
            _err(errors, E_SE3, s.slug, "SE3(병합·push)는 작업자 카드가 아니라 관리 프로그램이 합니다")
        elif (why := placement_problem(s)) is not None:
            # DN-05 first: an SE2 card waits for P1c R2 placement whatever the goal allows,
            # so the person is not sent to widen a goal permission that would not help.
            _err(errors, E_PLACEMENT, s.slug, why)
        elif eff.rank > ceiling:
            _err(errors, E_EFFECT, s.slug, f"effect_request {eff.value}가 목표의 허가 범위를 넘습니다")
    if errors:
        return IntakeResult(errors=tuple(errors))

    return _accept(specs, nodes, old_by_ref, goal, lineages, issue_id, notes, raised, now)


def _waits_for(spec: CardSpec) -> list[str]:
    """Cards ``spec`` starts after: its depends_on and, for a build card, its test card."""
    refs = list(spec.depends_on)
    if spec.kind is CardKind.BUILD and spec.acceptance is not None:
        refs.append(spec.acceptance.card)
    return refs


def _prior_specs(spec: CardSpec, resolve: Callable[[str], _Node | Card | None]) -> list[CardSpec]:
    """Every card ``spec`` waits for, transitively (submitted or stored, same goal)."""
    out: list[CardSpec] = []
    seen: set[int] = set()
    stack = _waits_for(spec)
    while stack:
        target = resolve(stack.pop())
        if target is None or id(target) in seen:
            continue
        seen.add(id(target))
        out.append(target.spec)
        stack.extend(_waits_for(target.spec))
    return out


def _in_tree(entry: str, paths: frozenset[str]) -> bool:
    """A context_files entry (a path, a directory or a glob) names something in ``paths``."""
    if entry in paths:
        return True
    glob = _norm_glob(entry)
    if prot.is_literal(glob):
        return any(p.startswith(entry + "/") for p in paths)
    return any(prot.glob_match(p, glob) for p in paths)


def _new_stdlib_paths(spec: CardSpec, paths: frozenset[str]) -> list[str]:
    """Literal owns paths of a non-plan card that would add a root or ``src/`` module with
    a standard library name (``protected.is_stdlib_module``) the tree does not have yet.
    Runner-imported names are refused whatever the tree (``_check_paths``)."""
    if spec.kind is CardKind.PLAN:
        return []
    return [
        g
        for g in spec.owns_paths
        if prot.is_literal(g) and prot.is_stdlib_module(g) and not prot.is_import_hijack(g) and g not in paths
    ]


def provided_paths(spec: CardSpec, stored: Iterable[Card]) -> list[str]:
    """Owns globs of ``spec`` and of every stored card it waits for, transitively: what
    may exist once its run ends (DN-14, DN-18)."""
    by_id = {c.id: c for c in stored}
    return [_norm_glob(g) for s in (spec, *_prior_specs(spec, by_id.get)) for g in s.owns_paths]


def base_tree_problems(spec: CardSpec, paths: Iterable[str]) -> list[str]:
    """DN-14 on a card's start tree (Korean, empty when fine): context_files neither the
    tree nor the card's own owns_paths have, and owns paths that would add a
    standard-library-named module."""
    tree = frozenset(paths)
    out = []
    own = [_norm_glob(g) for g in spec.owns_paths]
    missing = [
        c
        for c in spec.context_files
        if not _in_tree(c, tree) and not any(prot.globs_may_overlap(_norm_glob(c), g) for g in own)
    ]
    if missing:
        out.append(f"context_files가 시작 트리에 없습니다: {', '.join(missing[:5])}")
    stdlib = _new_stdlib_paths(spec, tree)
    if stdlib:
        out.append(f"{prot.NEW_STDLIB_MODULE_KO} ({', '.join(stdlib[:5])})")
    return out


#: Path-like tokens of instructions (``calc.py에`` gives ``calc.py``).
_PATH_TOKEN_RE = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_./-]*")
#: P1a-DEFAULT: at most this many instruction notes per card.
INSTRUCTION_NOTES_MAX = 5


def _check_base_tree(
    specs: Sequence[CardSpec],
    resolve: Callable[[str], _Node | Card | None],
    base: frozenset[str],
    errors: list[IntakeError],
    notes: dict[str, list[str]],
) -> None:
    """DN-14: what intake can tell from main's files (module docstring)."""
    for s in specs:
        prior = _prior_specs(s, resolve)
        provided = [_norm_glob(g) for spec in (s, *prior) for g in spec.owns_paths]
        for c in s.context_files:
            if _in_tree(c, base) or any(prot.globs_may_overlap(_norm_glob(c), g) for g in provided):
                continue
            msg = (
                f"context_files '{c}'가 기준 트리(main)에 없고, 이 카드나 먼저 끝나는 카드(depends_on)의 "
                "owns_paths에도 없습니다. 경로를 고치거나 그 파일을 만드는 카드를 depends_on에 넣으세요"
            )
            _err(errors, E_CONTEXT_MISSING, s.slug, msg)
        plan_owns = [g for spec in prior if spec.kind is CardKind.PLAN for g in spec.owns_paths]
        for g in _new_stdlib_paths(s, base):
            if any(prot.glob_covers(pg, g) for pg in plan_owns):
                continue  # a plan card before it makes the module (plan cards may)
            _err(errors, E_NEW_STDLIB, s.slug, f"owns_paths '{g}': {prot.NEW_STDLIB_MODULE_KO}")
        # Instructions: paths main has that the card does not name (notes only; the
        # checks after the run stay the authority, wide globs are theirs).
        acc = s.acceptance.paths if s.acceptance is not None else ()
        mine = [_norm_glob(g) for g in (*s.owns_paths, *s.context_files, *acc)]
        found = 0
        for tok in dict.fromkeys(t.rstrip(".") for t in _PATH_TOKEN_RE.findall(s.instructions)):
            if found >= INSTRUCTION_NOTES_MAX:
                break
            path = tok.removeprefix("./")
            if path not in base:
                continue
            if s.kind is CardKind.BUILD and is_test_file(path):
                found += 1
                notes[s.slug].append(
                    f"지시문의 '{path}'는 테스트 파일입니다. build 카드는 테스트 파일을 바꿀 수 없습니다"
                    "(§8.1 1번). 고쳐야 하면 chore나 test 카드로 나누세요"
                )
            elif not prot.matches_any(path, mine):
                found += 1
                notes[s.slug].append(
                    f"지시문의 '{path}'가 owns_paths·context_files·수락 테스트 경로 밖입니다. "
                    "고칠 파일이면 owns_paths에, 읽을 파일이면 context_files에 넣으세요"
                )


def _find_cycle(edges: Mapping[str, list[str]]) -> list[str] | None:
    """A cycle as [a, b, ..., a], or None. Self-edges count."""
    WHITE, GREY, BLACK = 0, 1, 2
    color = dict.fromkeys(edges, WHITE)
    stack: list[str] = []

    def visit(n: str) -> list[str] | None:
        color[n] = GREY
        stack.append(n)
        for m in edges.get(n, ()):
            if color.get(m) == GREY:
                return stack[stack.index(m) :] + [m]
            if color.get(m) == WHITE:
                found = visit(m)
                if found:
                    return found
        stack.pop()
        color[n] = BLACK
        return None

    for n in edges:
        if color[n] == WHITE:
            found = visit(n)
            if found:
                return found
    return None


def _reach(edges: Mapping[str, list[str]]) -> dict[str, set[str]]:
    """slug -> every submitted card it must wait for (transitively)."""
    out: dict[str, set[str]] = {}

    def walk(n: str) -> set[str]:
        if n in out:
            return out[n]
        out[n] = set()
        acc: set[str] = set()
        for m in edges.get(n, ()):
            acc.add(m)
            acc |= walk(m)
        out[n] = acc
        return acc

    for n in edges:
        walk(n)
    return out


def _check_paths(
    specs: Sequence[CardSpec],
    nodes: Mapping[str, _Node],
    edges: Mapping[str, list[str]],
    all_acceptance: Sequence[tuple[str, str]],
    resolve: Callable[[str], _Node | Card | None],
    errors: list[IntakeError],
    notes: dict[str, list[str]],
    raised: set[str],
) -> None:
    """§3.2 item 2 and the protected-file rules of §9.3."""
    reach = _reach(edges)
    # (a) cards that may run at the same time must not share owns_paths.
    for i, a in enumerate(specs):
        for b in specs[i + 1 :]:
            if b.slug in reach[a.slug] or a.slug in reach[b.slug]:
                continue
            pair = next(
                ((ga, gb) for ga in a.owns_paths for gb in b.owns_paths if prot.globs_may_overlap(ga, gb)),
                None,
            )
            if pair:
                _err(
                    errors,
                    E_OVERLAP,
                    a.slug,
                    f"'{a.slug}'와 '{b.slug}'가 동시에 돌 수 있는데 owns_paths가 겹칩니다"
                    f"({pair[0]} / {pair[1]}). depends_on으로 순서를 정하거나 경로를 나누세요",
                )

    for s in specs:
        # (b) build and chore cards stay off every acceptance path.
        if s.kind in (CardKind.BUILD, CardKind.CHORE):
            for g in s.owns_paths:
                hit = next((ag for ag, _ in all_acceptance if prot.globs_may_overlap(g, ag)), None)
                if hit:
                    # U5: acceptance tests (earlier goals' included) are protected files
                    # (§9.3): only their test card writes them, and only a plan card changes them.
                    msg = (
                        f"owns_paths '{g}'가 수락 테스트 경로 '{hit}'와 겹칩니다. 수락 테스트는 "
                        "보호 파일이라 build·chore 카드는 바꿀 수 없습니다. owns_paths를 그 경로 "
                        "밖으로 좁히고, 이미 있는 수락 테스트를 함께 고쳐야 하는 일(이름 바꾸기 등)은 "
                        "plan 카드로 하세요"
                    )
                    _err(errors, E_ACCEPTANCE_OVERLAP, s.slug, msg)
        # T9/T19: a build card may not add, change or delete test files (§8.1 item 1), so
        # a glob that names only test files (``checks.is_test_file``) could never pass.
        if s.kind is CardKind.BUILD:
            for g in s.owns_paths:
                if _names_only_test_files(g):
                    msg = (
                        f"owns_paths '{g}'는 테스트 파일만 가리킵니다. build 카드는 테스트 파일을 "
                        "더하거나 고치거나 지울 수 없으니, 테스트를 바꿔야 하는 일(테스트 추가, "
                        "이름 바꾸기 등)은 chore 카드로, 새 수락 테스트는 test 카드로 나누세요. "
                        "이미 있는 수락 테스트를 함께 고쳐야 하면 plan 카드로 하세요"
                    )
                    _err(errors, E_TEST_FILE, s.slug, msg)
        # (c) a test card owns its acceptance paths and nothing else.
        if s.kind is CardKind.TEST:
            ap = nodes[s.slug].acceptance_paths
            if not ap:
                msg = "이 test 카드가 쓸 수락 테스트 경로가 없습니다(build 카드나 자기 acceptance)"
                _err(errors, E_TEST_OWNS, s.slug, msg)
            for g in s.owns_paths:
                if not any(prot.glob_covers(a, g) for a in ap):
                    msg = f"test 카드의 owns_paths '{g}'가 수락 테스트 경로 밖입니다"
                    _err(errors, E_TEST_OWNS, s.slug, msg)
            for g in s.acceptance.paths if s.acceptance is not None else ():
                if not any(prot.glob_covers(o, g) for o in s.owns_paths):
                    msg = f"acceptance.paths '{g}'가 이 카드의 owns_paths 밖입니다"
                    _err(errors, E_TEST_OWNS, s.slug, msg)
            for g, owner in all_acceptance:
                if owner != s.slug and any(prot.globs_may_overlap(o, g) for o in s.owns_paths):
                    msg = f"다른 카드({owner})의 수락 테스트 경로 '{g}'와 겹칩니다"
                    _err(errors, E_ACCEPTANCE_OVERLAP, s.slug, msg)
        # Build acceptance paths must be written by the named test card.
        if s.kind is CardKind.BUILD and s.acceptance is not None:
            target = resolve(s.acceptance.card)
            t_owns = target.spec.owns_paths if target is not None else ()
            for g in s.acceptance.paths:
                if not any(prot.glob_covers(o, g) for o in t_owns):
                    _err(
                        errors,
                        E_TEST_OWNS,
                        s.slug,
                        f"수락 테스트 경로 '{g}'가 test 카드 '{s.acceptance.card}'의 owns_paths 밖입니다",
                    )
        # Protected files (§9.3, §7.2).
        for g in s.owns_paths:
            ctl = next((c for c in prot.CONTROL_GLOBS if _inside(g, c)), None)
            if ctl:
                msg = f"owns_paths '{g}': 오케스트레이터 제어 파일은 카드로 바꿀 수 없습니다"
                _err(errors, E_CONTROL, s.slug, msg)
                continue
            if s.kind is CardKind.PLAN:
                continue
            hit = next(((pg, r) for pg, r in prot.PROTECTED if r != prot.CONTROL and _inside(g, pg)), None)
            if hit:
                reason = prot.REASON_KO[hit[1]]
                msg = f"owns_paths '{g}'는 보호 파일({reason})입니다. plan 카드만 바꿀 수 있습니다"
                _err(errors, E_PROTECTED, s.slug, msg)
            elif prot.is_import_hijack(g, shadow=False):
                # T9: every path g names is an import hijack file (§8.1 item 1), which the
                # checks refuse for every kind but plan, whatever the change.
                msg = (
                    f"owns_paths '{g}'는 임포트 가로채기 파일(.pth, 바이트코드, 네이티브 모듈, "
                    "패키지 메타데이터 등)입니다. 다른 이름을 쓰거나 plan 카드로 바꾸세요"
                )
                _err(errors, E_PROTECTED, s.slug, msg)
            elif prot.is_import_hijack(g):
                # T9: a runner or standard library module name at the tree root or right
                # under src/. The checks let a non-plan card only delete it, which intake
                # cannot tell from adding or changing one (three strikes), so deletes and
                # renames go to a plan card. P1a-DEFAULT.
                msg = (
                    f"owns_paths '{g}'는 저장소 맨 위나 src/ 바로 아래의 러너·표준 라이브러리 "
                    "이름 모듈이라 plan 카드가 아니면 만들거나 고칠 수 없고 지우기만 됩니다. "
                    "새 모듈이면 다른 이름을 쓰고, 지우거나 이름을 바꾸는 일은 plan 카드로 하세요"
                )
                _err(errors, E_PROTECTED, s.slug, msg)
        if s.kind is CardKind.PLAN and s.size_planned.rank < Size.STANDARD.rank:
            if any(_plan_touches_protected(g, all_acceptance) for g in s.owns_paths):
                raised.add(s.slug)
                notes[s.slug].append("보호 파일을 바꿀 수 있는 plan 카드라 크기를 standard로 올렸습니다")


#: Stands for any text a wildcard fills in (``_names_only_test_files``). No test-file
#: pattern names it, and it is never a path character a card can use.
_WITNESS = "\x00"


def _names_only_test_files(glob: str) -> bool:
    """Whether every path ``glob`` names is a test file to ``checks.is_test_file`` (T19, U4, U12).

    Decided on one witness path: each ``**`` segment and each run of ``*``/``?`` in a
    segment becomes ``_WITNESS``. ``checks.TEST_FILE_GLOBS`` are built from literal
    text, ``*`` and ``**`` only, so a pattern that matches the witness absorbs each
    witness character with a wildcard that absorbs any other text as well, and the
    code suffix that makes ``*.test.*``/``*.spec.*`` count (T8) lies after the glob's
    last wildcard. Sound, not complete: False can mean "not proven", and the checks
    still apply. The repo's pytest config is not known here (no ``test_roots``).
    """
    segs = [
        _WITNESS if seg == "**" else re.sub(r"[*?]+", _WITNESS, seg) for seg in _norm_glob(glob).split("/")
    ]
    return is_test_file("/".join(segs))


def _check_shared_test_card(
    specs: Sequence[CardSpec],
    repo_cards: Sequence[Card],
    resolve: Callable[[str], _Node | Card | None],
    errors: list[IntakeError],
) -> None:
    """Build cards that share one test card split its acceptance paths (§3.1, §8.1 item 3).

    Each build card's merge candidate carries the pinned files under its own
    ``acceptance.paths``; if two build cards' paths overlap (nested globs), the
    first to merge puts the other's red tests on main. P1a-DEFAULT: stored build
    cards that are cancelled or already merged do not count (their tests never
    reach main, or are there already).
    """
    claimed: list[tuple[tuple[str, str], str, tuple[str, ...]]] = []  # (test card key, build, paths)
    for c in repo_cards:
        acc = c.spec.acceptance
        if c.spec.kind is CardKind.BUILD and acc is not None:
            if c.state not in (CardState.CANCELLED, CardState.MERGED):
                claimed.append((("id", acc.card), c.id, acc.paths))
    for s in specs:
        if s.kind is not CardKind.BUILD or s.acceptance is None:
            continue
        target = resolve(s.acceptance.card)
        if isinstance(target, _Node):
            key = ("new", target.spec.slug)
        elif isinstance(target, Card):
            key = ("id", target.id)
        else:
            continue  # already reported as E_ACCEPTANCE_CARD
        for other_key, other, paths in claimed:
            if other_key != key:
                continue
            pair = next(
                ((g, h) for g in s.acceptance.paths for h in paths if prot.globs_may_overlap(g, h)),
                None,
            )
            if pair:
                _err(
                    errors,
                    E_ACCEPTANCE_OVERLAP,
                    s.slug,
                    f"수락 테스트 경로 '{pair[0]}'가 같은 test 카드를 쓰는 build 카드 '{other}'의 "
                    f"'{pair[1]}'와 겹칩니다. build 카드마다 수락 테스트 경로를 나누세요",
                )
        claimed.append((key, s.slug, s.acceptance.paths))


def _check_own_test_ids(
    s: CardSpec, claimed: set[str], build_paths: Sequence[str], errors: list[IntakeError]
) -> None:
    """P1a-DEFAULT (T2, §14): a non-e2e test card's own test ids (§3.2 item 3).

    Its tests reach main only with the build card whose criteria run them, and a
    build card carries only its own acceptance paths plus the non-test files of
    the test card's own paths (``schedule.build_card_pin``). So test files under
    own paths outside every build card's paths ride with no build card: a card
    with an own path that no build card's path reaches lists no test ids of its
    own (they would sit there and every build requiring them would fail), and
    otherwise each id must be one a build card lists (else it is required red and
    then never passes anywhere).

    P1a-DEFAULT (U13): an own path that holds build cards' paths
    (``tests/acceptance/**`` above ``mul/**`` and ``sub/**``, the shape intake
    requires when the test card owns the parent) is not a data-only path: its ids,
    each listed by a build card, are tests under those builds' paths, and the red
    check's ``pipeline.placement_problems`` strikes the test card once for one put
    outside them.
    """
    assert s.acceptance is not None
    if not s.acceptance.test_ids:
        return
    shared = next(
        (g for g in s.acceptance.paths if not any(prot.globs_may_overlap(b, g) for b in build_paths)),
        None,
    )
    if shared is not None:
        own_ids = ", ".join(s.acceptance.test_ids[:5])
        msg = (
            f"test 카드 자신의 acceptance.paths '{shared}'는 build 카드의 수락 테스트 경로 밖이라 "
            "테스트가 읽는 데이터·도우미 파일만 둘 수 있습니다(그곳의 테스트 파일은 어느 build "
            f"카드에도 실리지 않습니다). 이 카드의 acceptance.test_ids({own_ids})를 빼고, 테스트는 "
            "그것을 돌리는 build 카드의 acceptance.paths 아래에 두고 그 카드의 test_ids에 넣으세요. "
            "여러 build 카드에 걸친 테스트는 종단 수락 카드에 두세요"
        )
        _err(errors, E_UNCLAIMED_TEST_IDS, s.slug, msg)
        return
    for t in s.acceptance.test_ids:
        if any(_same_test(b, t) for b in claimed):
            continue
        cases = sorted(b for b in claimed if _same_test(_strip_params(b), t))
        if cases:
            # U14: the build lists parameter cases of t. Still refused: intake cannot
            # tell whether they are all of t's cases, and an unlisted one would be
            # required red here and never required green by a build.
            msg = (
                f"test 카드 자신의 test_ids '{t}'는 그 테스트의 매개변수 경우 전체를 가리키는데, "
                f"build 카드는 매개변수 id({', '.join(cases[:3])})만 적었습니다. 이 카드의 "
                "test_ids에도 build 카드와 같은 매개변수 id를 적거나, build 카드의 test_ids에 "
                f"'{t}'를 적으세요"
            )
        else:
            msg = (
                f"test 카드 자신의 test_ids '{t}'를 쓰는 build 카드가 없어 이 테스트는 "
                "어느 build 카드와도 main에 올라가지 않습니다. 그 build 카드의 "
                "acceptance.test_ids에 넣거나, 여러 build 카드에 걸친 테스트는 "
                "종단 수락 카드에 두세요"
            )
        _err(errors, E_UNCLAIMED_TEST_IDS, s.slug, msg)


def _same_test(build_id: str, own_id: str) -> bool:
    """Whether a build card's test id covers a test card's own one, matched as
    ``criteria.match_test_ids`` matches a case id: equal or a ``::``-suffix, with
    or without pytest parameters (or the other way round: a short own id)."""
    if any(x == build_id or x.endswith("::" + build_id) for x in (own_id, _strip_params(own_id))):
        return True
    return build_id.endswith("::" + own_id)


def _plan_touches_protected(glob: str, all_acceptance: Sequence[tuple[str, str]]) -> bool:
    """Whether a plan card's glob plainly reaches protected files (§9.3 size floor).

    P1a-DEFAULT: true when the glob names protected files, overlaps a protected
    glob tied to a location (``.github/workflows/**``, ``docs/contracts/**``) or
    an acceptance path, or names a pyproject.toml or package.json (their test
    settings). Anywhere-name globs such as
    ``**/CLAUDE.md`` are left out, or every directory glob would count; the size
    recomputed from the real diff (§8.3) has to catch those.
    """
    if prot.is_literal(glob) and (prot.is_pyproject(glob) or prot.is_package_json(glob)):
        return True
    for pg, _ in prot.PROTECTED:
        if _inside(glob, pg) or (not pg.startswith("**/") and prot.globs_may_overlap(glob, pg)):
            return True
    return any(prot.globs_may_overlap(glob, ag) for ag, _ in all_acceptance)


def _inside(glob: str, protected_glob: str) -> bool:
    """The card's glob names only protected files: literal and protected, or covered by it."""
    if prot.is_literal(glob):
        return prot.glob_match(glob, protected_glob, casefold=True)
    return prot.glob_covers(protected_glob, glob, casefold=True)


def _lineage_order(lid: str, position: int) -> tuple[int, int]:
    try:
        return ids.parse_id(lid, ids.Kind.LINEAGE)[1], position
    except ValueError:
        return 1 << 62, position


@dataclass
class _LView:
    key: str  # lineage id, or "new:<n>" before ids are issued
    owns: list[str]
    test_ids: set[str]
    held: bool
    order: tuple[int, int]


def _accept(
    specs: Sequence[CardSpec],
    nodes: Mapping[str, _Node],
    old_by_ref: Mapping[str, Card],
    goal: Goal,
    lineages: Iterable[LineageInfo],
    issue_id: Callable[[ids.Kind], str],
    notes: Mapping[str, list[str]],
    raised: set[str],
    now: float,
) -> IntakeResult:
    """Lineage attachment (§3.1, §5) and id issue. Runs only after every check passed."""
    views = [
        _LView(li.id, list(li.owns_paths), set(li.test_ids), li.held, _lineage_order(li.id, i))
        for i, li in enumerate(lineages)
    ]
    new_count = 0
    placement: dict[str, tuple[_LView, bool, tuple[str, ...], tuple[str, ...]]] = {}
    for s in specs:
        # P1a-DEFAULT: only build cards match lineages by test id. A test card's lineage is its
        # acceptance paths; if it carried the test ids too, a build and its own test card would
        # share one failure count, and a re-planned build could join the test card's lineage.
        tids: set[str] = set()
        if s.kind is CardKind.BUILD and s.acceptance is not None:
            tids = set(s.acceptance.test_ids)
        hits = [
            v
            for v in views
            if (tids & v.test_ids) or any(prot.globs_may_overlap(a, b) for a in s.owns_paths for b in v.owns)
        ]
        if hits:
            join = min(hits, key=lambda v: v.order)
            held = tuple(v.key for v in hits if v.held)
            others = tuple(v.key for v in hits if v is not join)
            # P1a-DEFAULT: the joined lineage's footprint grows, so later cards of this file see it.
            join.owns.extend(s.owns_paths)
            join.test_ids |= tids
            placement[s.slug] = (join, False, held, others)
        else:
            new_count += 1
            view = _LView(f"new:{new_count}", list(s.owns_paths), tids, False, (1 << 63, new_count))
            views.append(view)
            placement[s.slug] = (view, True, (), ())

    card_ids = {s.slug: issue_id(ids.Kind.CARD) for s in specs}
    new_ids: dict[str, str] = {}
    for v in views:
        if v.key.startswith("new:"):
            new_ids[v.key] = issue_id(ids.Kind.LINEAGE)

    def lid(key: str) -> str:
        return new_ids.get(key, key)

    def ref_id(ref: str) -> str:
        if ref in card_ids:
            return card_ids[ref]
        return old_by_ref[ref].id

    accepted = []
    for s in specs:
        view, is_new, held, others = placement[s.slug]
        deps = tuple(ref_id(r) for r in s.depends_on)
        acc = s.acceptance
        if acc is not None:
            acc = replace(acc, card=card_ids[s.slug] if s.kind is CardKind.TEST else ref_id(acc.card))
        spec = replace(s, depends_on=deps, acceptance=acc)
        if s.slug in raised:
            spec = replace(spec, size_planned=Size.STANDARD)
        card_notes = list(notes.get(s.slug, ()))
        if others:
            card_notes.append(
                f"여러 계보와 겹쳐 가장 오래된 {lid(view.key)}에 붙였습니다(함께 겹친 계보: "
                + ", ".join(lid(o) for o in others)
                + ")"
            )
        if held:
            names = ", ".join(lid(h) for h in held)
            card_notes.append(f"보류된 계보({names})와 겹쳐 보류가 풀릴 때까지 시작하지 않습니다")
        card = Card(
            id=card_ids[s.slug],
            goal_id=goal.id,
            repo_id=goal.repo_id,
            lineage_id=lid(view.key),
            spec=spec,
            state=CardState.WAITING,
            created_at=now,
        )
        accepted.append(
            AcceptedCard(
                card=card,
                new_lineage=is_new,
                blocked_by_hold=bool(held),
                held_lineages=tuple(lid(h) for h in held),
                also_overlapped=tuple(lid(o) for o in others),
                needs_r2=runner_for(s) is Runner.R2,
                notes_ko=tuple(card_notes),
            )
        )
    new_lineages = tuple(
        LineageInfo(id=new_ids[v.key], owns_paths=tuple(v.owns), test_ids=tuple(sorted(v.test_ids)))
        for v in views
        if v.key in new_ids
    )
    return IntakeResult(cards=tuple(accepted), new_lineages=new_lineages)
