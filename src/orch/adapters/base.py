"""Adapter interface shared by every CLI (DESIGN §4.7, §7.2, §16.8).

An adapter is pure: it builds argv/env/files for a launch, checks them before
start, parses output lines into normalized events, and checks the init event.
Spawning and killing processes lives in ``orch.proc``.
"""

from __future__ import annotations

import functools
import os
import re
from collections import Counter
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass, field
from enum import StrEnum
from pathlib import Path
from typing import Any, ClassVar, Protocol

from orch.types import Event, Init, Problem


class Role(StrEnum):
    R0 = "r0"  # read-only judge or planner on a git-archive snapshot (§7.1)
    R1 = "r1"  # build inside an isolated worktree or clone (§7.1)
    COMMANDER = "commander"  # commander session, only the orch MCP tools (§16.8)


@dataclass(frozen=True, kw_only=True)
class Credential:
    """The one credential a launch gets (§6.3). ``value`` never appears in repr."""

    #: "claude_oauth_token" (setup-token), "anthropic_api_key", "agy_os_login"
    #: (the OS user's own agy login, no value), ...
    kind: str
    value: str | None = field(default=None, repr=False)


@dataclass(frozen=True, kw_only=True)
class LaunchSpec:
    role: Role
    exe: str  # absolute path of the pinned CLI binary (§4.7)
    workdir: Path  # worktree (R1), snapshot (R0) or empty dir (commander)
    home: Path  # per-attempt empty HOME
    state_dir: Path  # per-attempt private dir for config, settings and log files, outside workdir
    tmpdir: Path
    git_config_global: Path  # manager-owned git config without credential.helper (§7.2)
    model: str  # always explicit, never left to the CLI default (§7.2)
    credential: Credential
    effort: str | None = None
    prompt: str | None = None  # one-shot prompt; None when input is stream-json on stdin
    stream_input: bool = False
    json_schema: str | None = None  # schema text or file path
    #: Allowed MCP servers, name -> server config. Commander: only "orch".
    mcp_servers: Mapping[str, Mapping[str, Any]] = field(default_factory=dict)
    #: Overrides the role's default tool list when given.
    tools: tuple[str, ...] | None = None
    #: The manager's own environment, used only to pick allowlisted keys.
    source_env: Mapping[str, str] = field(default_factory=dict, repr=False)
    #: Extra manager settings merged into the settings the adapter writes.
    extra_settings: Mapping[str, Any] = field(default_factory=dict)
    #: Per-launch policy value of policy.toml ``[credits] allow_google_ai_credits``
    #: (§19.2). Only agy uses it (``useG1Credits``); its adapter has a second gate.
    allow_google_ai_credits: bool = False
    #: CLI versions outside ``Capability.tested_versions`` that orch followed after its
    #: free checks (``orch.cliver.CliVersions.allowed_versions``). Adapters copy it to
    #: ``Launch.allowed_cli_versions`` so ``check_init`` accepts the reported version.
    allowed_cli_versions: frozenset[str] = frozenset()
    #: Persistent login home for a CLI that keeps its login under HOME (agy 1.5.25, owner
    #: decision 2026-12-07, §6.3): ``Paths.agy_home(n)``, chosen by the manager with the
    #: per_home seat. None: the adapter's own default; agy refuses a launch with neither.
    login_home: Path | None = None
    #: R1 only (DN-33): repo-relative globs in the ``orch.protected`` dialect that the run's
    #: file tools may not write, by card kind (``attempt.write_deny_globs``: control files,
    #: protected files, acceptance and test paths). An adapter that can bind them to the
    #: workdir as deny rules (claude) does so and copies them to ``Launch.write_deny``; one
    #: that cannot, or whose CLI ends the run on a refused action (agy: ``denied_actions`` is
    #: task_fail), leaves them out. The post-run path checks (§8.1 item 1) enforce the same
    #: rules for every CLI either way: they stay the real enforcement.
    write_deny: tuple[str, ...] = ()


@dataclass(frozen=True, kw_only=True)
class Launch:
    argv: tuple[str, ...]
    env: Mapping[str, str] = field(repr=False)
    cwd: Path
    #: Files the caller writes (mode 0600) before spawning. Path -> content.
    files: Mapping[Path, str] = field(default_factory=dict)
    stdin: str = "devnull"  # "devnull" | "pipe"
    #: Exact tool set the init event must report. None: not checked.
    expected_tools: frozenset[str] | None = None
    #: MCP servers allowed to appear in init.
    expected_mcp: frozenset[str] = frozenset()
    #: Allowed values of the init auth source. None: the CLI does not report it.
    expected_auth_sources: frozenset[str] | None = None
    #: Paths whose content hash must not change during the run (§14 P0).
    watched_files: tuple[Path, ...] = ()
    #: Files of a persistent login home the CLI may rewrite itself: checked by content
    #: with the adapter's ``check_home_file(launch, path, text)`` before spawning (refused
    #: like a precheck) and after the run (harness drift), never hashed (``orch.proc``).
    home_files: tuple[Path, ...] = ()
    #: Paths of that login home where the CLI keeps what one run leaves for the next
    #: (agy's conversations, summaries, knowledge items and memories, §6.3). The runner
    #: removes them before the spawn (refused when it cannot) and after the run, so no
    #: run, and no worker's planted text, reaches the next run in that home.
    home_scrub: tuple[Path, ...] = ()
    #: The login home whose lock (``orch.homelock``) the runner holds for the whole run:
    #: one process per home across orch's processes (per_home, DN-20). None: no lock.
    home_lock: Path | None = None
    #: Dirs the run's file tools may not read (state, control, the login home, secrets).
    #: A symlink the run leaves in its workdir that points into one of them refuses the
    #: collected tree (``Canonical.collect_tree`` ``refuse_links_into``), so it is never
    #: merged where a later reader would follow it to the login or a secret.
    link_guard: tuple[Path, ...] = ()
    #: Role the launch was built for. ``precheck`` and ``check_init`` take the
    #: expected locks from it (§7.1, §7.2, §16.8), never from argv. None only for a
    #: hand-built Launch; adapters then fall back to inferring the role.
    role: Role | None = None
    #: Versions ``check_init`` accepts besides ``Capability.tested_versions``: the
    #: spec's ``allowed_cli_versions`` (see ``version_allowed``).
    allowed_cli_versions: frozenset[str] = frozenset()
    #: The ``LaunchSpec.write_deny`` globs this launch carries as deny rules (DN-33).
    #: ``precheck`` refuses the launch when a rule of one of them is missing from the
    #: launch's settings (``write_deny_missing``). Empty: the adapter attached none.
    write_deny: tuple[str, ...] = ()


@dataclass(frozen=True, kw_only=True)
class Capability:
    """One row of the capability table (§4.7)."""

    harness: str
    auth_check_point: str  # "init_event" | "prestart_only"
    auth_concurrency: str  # "shared" | "per_home" | "unknown"
    credential_delivery: str  # e.g. "env:CLAUDE_CODE_OAUTH_TOKEN", "os_user_login"
    serving_model_visible: bool
    limit_signals: tuple[str, ...]
    commander_tool_lock: str
    #: Whether the CLI stops when it cannot turn on its sandbox. None: unknown until P0.
    halts_without_sandbox: bool | None
    cache_ttl_s: int | None
    catalog_cmd: tuple[str, ...] | None
    #: Versions that passed conformance, e.g. ">=2.1.336,<2.2". Outside: refuse to start.
    tested_versions: str
    required_flags: tuple[str, ...]
    autoupdate_env: Mapping[str, str]
    #: Workspace files the CLI puts into the model by itself, whatever its settings say
    #: (§7.2, §9.3): a name in ``workspace_rule_names`` at any depth of the workdir, one in
    #: ``workspace_rule_root_names`` only at its top, matched case-insensitively (APFS).
    #: orch keeps them out of every workdir and judge snapshot of that CLI
    #: (``workspace_rule_hider``) and refuses a launch whose workdir still has one at the
    #: top (precheck ``workspace_rules_present``).
    workspace_rule_names: tuple[str, ...] = ()
    workspace_rule_root_names: tuple[str, ...] = ()
    #: Text events are pieces of one streamed answer, joined with no separator (agy 1.5.25
    #: ``text_delta`` chunks split words): logs join consecutive ones before redacting.
    text_chunks: bool = False


def is_workspace_rule_path(cap: Capability, path: str) -> bool:
    """True when the tree path ``path`` ("a/b/c") is, or lies under, a workspace rule
    file or folder of ``cap`` (``Capability.workspace_rule_names``)."""
    parts = [p.casefold() for p in path.split("/") if p]
    if not parts:
        return False
    if parts[0] in {n.casefold() for n in cap.workspace_rule_root_names}:
        return True
    anywhere = {n.casefold() for n in cap.workspace_rule_names}
    return any(p in anywhere for p in parts)


def workspace_rule_hider(cap: Capability | None) -> Callable[[str], bool] | None:
    """The tree-path predicate of what ``cap``'s CLI must not find in its workdir
    (``gitops.Canonical.materialize``/``archive_snapshot`` ``hide``), or None when it
    loads no workspace files by itself."""
    if cap is None or not (cap.workspace_rule_names or cap.workspace_rule_root_names):
        return None
    return functools.partial(is_workspace_rule_path, cap)


@dataclass(frozen=True, kw_only=True)
class Detection:
    harness: str
    exe: str
    version: str | None
    flags: frozenset[str]
    missing_flags: tuple[str, ...]
    in_tested_range: bool
    problems: tuple[Problem, ...] = ()
    #: The version is outside ``tested_versions`` but in the caller's allowed set
    #: (a version ``orch.cliver`` followed after free checks), so it was accepted.
    in_allowed_set: bool = False

    @property
    def ok(self) -> bool:
        return not self.problems


class WorkerAdapter(Protocol):
    harness: ClassVar[str]
    capability: ClassVar[Capability]

    def build_launch(self, spec: LaunchSpec) -> Launch:
        """argv/env/files for one launch. Sets ``Launch.role`` to ``spec.role``."""
        ...

    def precheck(self, launch: Launch) -> list[Problem]:
        """Problems that forbid spawning this launch (§7.2). Uses ``launch.role``."""
        ...

    def parse_stdout_line(self, line: str) -> list[Event]:
        """One stdout line -> normalized events. Never raises on vendor input."""
        ...

    def parse_stderr(self, text: str) -> list[Event]:
        """Known error lines of the stderr tail -> Error events (§4.4: never model text)."""
        ...

    def check_init(self, init: Init, launch: Launch) -> list[Problem]:
        """Compare the init event with the launch. Any Problem means harness_drift (§7.2)."""
        ...

    def encode_user_message(self, text: str) -> str:
        """One stream-json input message for ``text``.

        Returns exactly ONE line WITHOUT a trailing newline; ``text`` may hold
        newlines, which the encoding must escape. ``proc.Running.send_line``
        adds the newline and refuses a value that still contains one.
        """
        ...


#: Credential files and dirs under the manager's own home (P1a-DEFAULT). Mac R1 workers run
#: as the same OS user, and a sandboxed command may read the whole disk unless told
#: otherwise, so the adapters deny these to the file tools and to the sandbox (§6, §7.2).
SECRET_HOME_PATHS: tuple[str, ...] = (
    ".ssh",
    ".aws",
    ".config/gh",
    ".config/gcloud",
    ".config/git/credentials",
    ".git-credentials",
    ".netrc",
    ".docker",
    ".gnupg",
    ".kube",
    ".azure",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".codex",
    ".gemini",
    ".claude",
    ".claude.json",
    # Token files of other common tools.
    ".cache/huggingface/token",
    ".huggingface/token",
    ".config/op",
    ".config/.wrangler",
    ".wrangler",
    ".terraform.d/credentials.tfrc.json",
    ".vault-token",
    ".config/hub",
    ".config/glab-cli",
    # Cloud CLI keys and build-tool credential files.
    ".oci",
    ".config/github-copilot",
    ".config/doctl",
    ".m2/settings.xml",
    ".m2/settings-security.xml",
    ".gradle/gradle.properties",
    ".yarnrc.yml",
    ".local/share/uv/credentials",
    # Shell and REPL histories hold tokens typed on a command line.
    ".zsh_history",
    ".bash_history",
    ".python_history",
    ".node_repl_history",
    ".psql_history",
    ".mysql_history",
)


def home_secret_paths(
    home: Path | None = None, *, skip: Iterable[str] = (), extra: Iterable[Path] = ()
) -> tuple[Path, ...]:
    """Absolute credential paths for ``secret_paths`` of the adapters.

    ``home``: the manager's real home (default ``Path.home()``). ``skip``:
    entries of ``SECRET_HOME_PATHS`` an adapter needs itself. ``extra``: more
    paths, such as the ssh identity files hosts.toml names. A path that is a
    symlink adds its target too, since a sandbox rule on the link does not
    cover the target. Missing paths stay listed: they may appear later.
    P0-CONFIRM: that a missing path in the sandbox's denyRead does not stop it.
    """
    base = Path(os.path.abspath(home or Path.home()))
    skipped = set(skip)
    out: list[Path] = []
    for p in [base / rel for rel in SECRET_HOME_PATHS if rel not in skipped] + [Path(e) for e in extra]:
        for q in (Path(os.path.abspath(p)), Path(os.path.realpath(p))):
            if q not in out:
                out.append(q)
    return tuple(out)


#: Tool install trees under the person's home that R1's sandboxed commands may still read
#: once the home itself is denied (P1a-DEFAULT). Workers get their own HOME, so only tools
#: reached by absolute path matter: PATH entries (``home_toolchain_paths`` adds those) and
#: the trees their links and shebangs point into, e.g. ``~/.local/bin/pytest`` ->
#: ``~/.local/share/uv/tools/pytest`` -> ``~/.local/share/uv/python``. uv is re-opened by
#: its python and tools dirs only, so ``uv auth``'s credentials dir stays closed.
#: Limit: only these dirs and the PATH dirs themselves are re-opened, so a toolchain whose
#: PATH dir sits in a prefix under the home (``~/miniforge3/bin`` needs ``~/miniforge3/lib``)
#: cannot start in R1's sandboxed commands.
TOOLCHAIN_HOME_PATHS: tuple[str, ...] = (
    ".local/bin",
    ".local/share/uv/python",
    ".local/share/uv/tools",
    ".local/pipx",
    ".local/share/pipx",
    ".local/share/mise/installs",
    ".pyenv/versions",
    ".nvm/versions",
    ".volta/tools",
    ".bun/bin",
    ".deno/bin",
    ".cargo/bin",
    ".rustup/toolchains",
    "go/bin",
    "sdk",
)


def _holds(parent: Path, child: Path) -> bool:
    """True when ``child`` is ``parent`` or below it, literally or after resolving links."""
    pairs = ((parent, child), (Path(os.path.realpath(parent)), Path(os.path.realpath(child))))
    return any(c == p or c.is_relative_to(p) for p, c in pairs)


def home_toolchain_paths(home: Path, path_env: str, *, denied: Iterable[Path] = ()) -> tuple[Path, ...]:
    """Existing tool dirs under ``home`` to re-open for reading inside a home-wide deny.

    The ``TOOLCHAIN_HOME_PATHS`` entries and the absolute ``path_env`` (PATH) entries
    below ``home``. A candidate that is the home itself, or that holds or lies in a
    ``denied`` path (credentials, the manager's own dirs), is left out, so a re-open
    never reaches what the deny list keeps closed.
    """
    base = Path(os.path.abspath(home))
    denied = [Path(os.path.abspath(d)) for d in denied]
    cands = [base / rel for rel in TOOLCHAIN_HOME_PATHS]
    cands += [Path(e) for e in path_env.split(os.pathsep) if e and os.path.isabs(e)]
    out: list[Path] = []
    for c in (Path(os.path.abspath(c)) for c in cands):
        if c in out or not _holds(base, c) or _holds(c, base) or not os.path.isdir(c):
            continue
        if any(_holds(d, c) or _holds(c, d) for d in denied):
            continue
        out.append(c)
    return tuple(out)


_VERSION_RE = re.compile(r"(\d+)\.(\d+)\.(\d+)")
_CLAUSE_RE = re.compile(r"^\s*(>=|<=|==|>|<)\s*(\d+(?:\.\d+){0,2})\s*$")


#: A CLI refusing to run because the vendor no longer accepts its version (a forced
#: upgrade, §4.7). Matched on the CLI's own stderr lines only, never on model text.
#: P0-CONFIRM: neither claude nor agy has been seen doing this; the wording is a guess
#: from common CLI messages and is checked against the first real one. The thing to
#: update must be the CLI itself (no object, or the CLI named), so "please update your
#: settings to continue" or "Node.js 18 is no longer supported" never stop a harness.
#: It must be a refusal, not a notice: a line saying a new version is "available", or
#: asking for an update without "to continue", a minimum version of some other tool or
#: an update for one feature, never matches. classify.py also uses it only for a run
#: that ended without an ok result.
_CLI_NAME = r"(?:claude(?: code)?|agy|antigravity|the cli|the client|the app|your (?:cli|client|app))"
UPGRADE_REQUIRED_RE = re.compile(
    r"^(?!.*\b(?:available|new version)\b).*?"
    rf"(?:(?:please|you must|you need to|must)\s+(?:upgrade|update)(?:\s+{_CLI_NAME})?\s+to\s+continue\b"
    r"|\b(?:this|your|cli|client|claude code|claude|agy|antigravity)(?: (?:cli|client|app))?"
    r"(?: version)?(?: v?\d[\w.\-]*)? (?:is )?no longer supported"
    r"|\b(?:upgrade|update) required\b[^.]*?\brun\s+[`'\"]?(?:claude|agy) (?:update|upgrade)\b)",
    re.IGNORECASE,
)


def parse_version(text: str | None) -> tuple[int, int, int] | None:
    """First ``X.Y.Z`` in ``text``, e.g. "2.1.336 (Claude Code)" -> (2, 1, 336)."""
    if not text:
        return None
    m = _VERSION_RE.search(text)
    return (int(m[1]), int(m[2]), int(m[3])) if m else None


def version_text(version: tuple[int, int, int] | str | None) -> str | None:
    """Canonical ``X.Y.Z`` of a parsed version or of the first one in a text."""
    parsed = parse_version(version) if isinstance(version, str) else version
    return ".".join(map(str, parsed)) if parsed else None


def version_allowed(
    version: tuple[int, int, int] | str | None, spec: str, allowed: Iterable[str] = ()
) -> bool:
    """True when ``version`` is inside ``spec`` (``tested_versions``) or in ``allowed``.

    ``allowed`` holds versions orch followed after its free checks (``orch.cliver``),
    compared as canonical ``X.Y.Z``. Raises ValueError on a bad ``spec`` like
    ``version_in_range``. Adapters use it in ``check_init`` with
    ``Launch.allowed_cli_versions``.
    """
    parsed = parse_version(version) if isinstance(version, str) else version
    if parsed is None:
        return False
    if version_in_range(parsed, spec):
        return True
    text = version_text(parsed)
    return any(version_text(a) == text for a in allowed)


def _pad(v: str) -> tuple[int, int, int]:
    parts = [int(p) for p in v.split(".")] + [0, 0]
    return (parts[0], parts[1], parts[2])


def version_in_range(version: tuple[int, int, int] | None, spec: str) -> bool:
    """Check ``version`` against a comma-separated spec such as ">=1.5.24,<1.6"."""
    if version is None:
        return False
    for clause in filter(None, (c.strip() for c in spec.split(","))):
        m = _CLAUSE_RE.match(clause)
        if not m:
            raise ValueError(f"bad version clause: {clause!r}")
        op, bound = m[1], _pad(m[2])
        ok = {
            ">=": version >= bound,
            "<=": version <= bound,
            "==": version == bound,
            ">": version > bound,
            "<": version < bound,
        }[op]
        if not ok:
            return False
    return True


_FLAG_RE = re.compile(r"(?<![\w-])(--[a-zA-Z][\w-]*|-[a-zA-Z])\b")
#: A line whose first non-space character starts a flag ("-p", "--print").
_OPTION_LINE_RE = re.compile(r"^( *)--?[a-zA-Z]")
#: Option column, then 2+ spaces, then a description on the same line.
_INLINE_DESC_RE = re.compile(r"^( *)\S.*?( {2,})\S")
_COLUMN_GAP_RE = re.compile(r" {2,}")
#: Without any inline description, option lines may be indented this much more
#: than the least indented one (GNU puts long-only options at 6, short ones at 2).
_NO_DESC_INDENT_SLACK = 5


def flags_from_help(help_text: str, *, loose: bool = False) -> frozenset[str]:
    """Flags a CLI's ``--help`` lists in its option column (§4.7 detection).

    Strict (default): only lines whose first non-space character is ``-`` count,
    and only the text before the first run of 2+ spaces (the option column).
    A flag merely mentioned in another option's description does not count, so
    ``-p, --print`` and ``--tools <tools...>`` yield their flags, while a wrapped
    description line such as ``--permission-prompt-tool) or "none"`` does not.
    Description lines are told apart by indentation: a dash-led line indented to
    the usual description column (the most common column where inline
    descriptions start) or beyond is a continuation, not an option.

    Limit: a description wrapped under a long option at a small indent (claude
    puts these at 6 spaces) still counts if it starts with ``-``; none does in the
    recorded 2.1.336 and 1.5.24 captures. Single-dash long flags (Go ``-name``)
    are not recognized; agy prints ``--name``.

    ``loose=True``: every ``--flag`` or ``-f`` token anywhere in the text (the
    pre-P0 behaviour).
    """
    if loose:
        return frozenset(_FLAG_RE.findall(help_text))
    lines = [ln.expandtabs(8).rstrip() for ln in help_text.splitlines()]
    option_lines = [(len(m[1]), ln) for ln in lines if (m := _OPTION_LINE_RE.match(ln))]
    if not option_lines:
        return frozenset()
    desc_cols = Counter(m.end(2) for _, ln in option_lines if (m := _INLINE_DESC_RE.match(ln)))
    if desc_cols:
        # Most common column; on a tie the leftmost one (stricter).
        limit = max(desc_cols.items(), key=lambda kv: (kv[1], -kv[0]))[0]
    else:
        limit = min(indent for indent, _ in option_lines) + _NO_DESC_INDENT_SLACK
    found: set[str] = set()
    for indent, line in option_lines:
        if indent >= limit:
            continue
        column = _COLUMN_GAP_RE.split(line.strip(), maxsplit=1)[0]
        found.update(_FLAG_RE.findall(column))
    return frozenset(found)


#: Section headers that open a sub-command list: commander/yargs ("Commands:") and Go
#: style ("Available subcommands:").
_COMMANDS_HEADER_RE = re.compile(r"^(?:commands|available (?:sub-?)?commands|subcommands)\s*:\s*$", re.I)
_COMMAND_NAME_RE = re.compile(r"^[a-z][a-z0-9_-]*$")


def commands_from_help(help_text: str) -> frozenset[str]:
    """Sub-command names a ``--help`` lists under a "Commands:" style header.

    Only lines at the section's least indent count (wrapped descriptions sit further
    right); ``plugin|plugins`` yields both names. Used to list commands a new CLI
    version added or dropped (``orch.cliver``); detection does not require any.
    """
    found: set[str] = set()
    lines = [ln.expandtabs(8).rstrip() for ln in help_text.splitlines()]
    i = 0
    while i < len(lines):
        if not _COMMANDS_HEADER_RE.match(lines[i].strip()) or lines[i][:1].isspace():
            i += 1
            continue
        block: list[tuple[int, str]] = []
        i += 1
        while i < len(lines) and (not lines[i] or lines[i][:1].isspace()):
            if lines[i].strip():
                block.append((len(lines[i]) - len(lines[i].lstrip()), lines[i].strip()))
            i += 1
        if not block:
            continue
        indent = min(n for n, _ in block)
        for n, text in block:
            if n != indent:
                continue
            for name in text.split()[0].split("|"):
                if _COMMAND_NAME_RE.match(name):
                    found.add(name)
    return frozenset(found)
