"""Control directory bundles, hashes and diffs for `orch policy diff|apply` (DESIGN §19.3).

A bundle is the four TOML files plus ``rubrics/*.md``, keyed by their path
relative to the control directory and sorted. Other files (commander.toml and
commander_prompt.md belong to P1b, editor backups, .DS_Store) are left out and
listed so the person sees they were not applied.

File rules: no symlinks anywhere in the control directory; every file read
must be a regular file owned by the current user and not writable by group or
others. Problems are reported; nothing is chmod-ed (the person fixes them).

Apply is all or nothing: :func:`prepare_apply` validates the whole bundle
first and raises ControlError with every problem, so an invalid edit never
reaches the DB. Recording the snapshot is ``store.repo.insert_policy_snapshot``.
"""

from __future__ import annotations

import difflib
import errno
import hashlib
import json
import os
import stat
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path

from orch.control.schema import (
    RUBRIC_DIR,
    TOML_FILES,
    ControlConfig,
    ControlError,
    apply_problems,
    parse_control,
)
from orch.store.repo import PolicySnapshot

#: P1a-DEFAULT: a control file larger than this is refused.
MAX_FILE_BYTES = 1 << 20


@dataclass(frozen=True, kw_only=True)
class Bundle:
    files: dict[str, str]  # "policy.toml", "rubrics/default.md", ... -> text, sorted by name
    ignored: tuple[str, ...]  # other entries, not applied
    errors: tuple[str, ...]  # file problems (Korean), empty when readable


@dataclass(frozen=True, kw_only=True)
class ApplyPlan:
    config: ControlConfig
    files: dict[str, str]
    hash: str
    diff_text: str  # unified diff against the last applied snapshot; "" when unchanged
    changed: bool
    ignored: tuple[str, ...]


def _check_owner_mode(label: str, st: os.stat_result, errors: list[str]) -> bool:
    ok = True
    if st.st_uid != os.getuid():
        errors.append(f"{label}: 다른 사용자 소유입니다. 내 계정 소유여야 합니다")
        ok = False
    if st.st_mode & 0o022:
        errors.append(f"{label}: 그룹이나 다른 사용자가 쓸 수 있습니다. chmod go-w 로 고치세요")
        ok = False
    return ok


def _check_dir(path: Path, label: str, errors: list[str]) -> bool:
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        errors.append(f"{label}: 폴더가 없습니다. `orch init`으로 만들 수 있습니다")
        return False
    if stat.S_ISLNK(st.st_mode):
        errors.append(f"{label}: 심볼릭 링크는 쓸 수 없습니다")
        return False
    if not stat.S_ISDIR(st.st_mode):
        errors.append(f"{label}: 폴더가 아닙니다")
        return False
    return _check_owner_mode(label, st, errors)


def _read_file(path: Path, label: str, errors: list[str]) -> str | None:
    try:
        # O_NOFOLLOW: a symlink swapped in after listing fails here (ELOOP).
        # O_NONBLOCK: opening a FIFO does not hang.
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError as e:
        if e.errno == errno.ELOOP:
            errors.append(f"{label}: 심볼릭 링크는 쓸 수 없습니다")
        else:
            errors.append(f"{label}: 열 수 없습니다 ({e.strerror})")
        return None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            errors.append(f"{label}: 일반 파일이 아닙니다")
            return None
        if not _check_owner_mode(label, st, errors):
            return None
        if st.st_size > MAX_FILE_BYTES:
            errors.append(f"{label}: 너무 큽니다 ({MAX_FILE_BYTES // 1024}KiB 이하)")
            return None
        chunks = []
        while chunk := os.read(fd, 65536):
            chunks.append(chunk)
    finally:
        os.close(fd)
    try:
        return b"".join(chunks).decode("utf-8")
    except UnicodeDecodeError:
        errors.append(f"{label}: UTF-8 글이 아닙니다")
        return None


def read_bundle(control_dir: Path) -> Bundle:
    """Read the bundle from disk with the file rules above. Missing TOML files are
    not an error here; :func:`orch.control.schema.parse_control` reports them."""
    control_dir = Path(control_dir)
    errors: list[str] = []
    files: dict[str, str] = {}
    ignored: list[str] = []
    if not _check_dir(control_dir, str(control_dir), errors):
        return Bundle(files={}, ignored=(), errors=tuple(errors))
    for entry in sorted(os.scandir(control_dir), key=lambda e: e.name):
        name = entry.name
        if entry.is_symlink():
            errors.append(f"{name}: 심볼릭 링크는 쓸 수 없습니다")
        elif name in TOML_FILES:
            text = _read_file(control_dir / name, name, errors)
            if text is not None:
                files[name] = text
        elif name == RUBRIC_DIR:
            _read_rubrics(control_dir / RUBRIC_DIR, files, ignored, errors)
        else:
            ignored.append(name + ("/" if entry.is_dir(follow_symlinks=False) else ""))
    return Bundle(files=dict(sorted(files.items())), ignored=tuple(ignored), errors=tuple(errors))


def _read_rubrics(rdir: Path, files: dict[str, str], ignored: list[str], errors: list[str]) -> None:
    if not _check_dir(rdir, RUBRIC_DIR, errors):
        return
    for entry in sorted(os.scandir(rdir), key=lambda e: e.name):
        rel = f"{RUBRIC_DIR}/{entry.name}"
        if entry.is_symlink():
            errors.append(f"{rel}: 심볼릭 링크는 쓸 수 없습니다")
        elif entry.name.endswith(".md") and not entry.name.startswith("."):
            text = _read_file(rdir / entry.name, rel, errors)
            if text is not None:
                files[rel] = text
        else:
            ignored.append(rel + ("/" if entry.is_dir(follow_symlinks=False) else ""))


def bundle_hash(files: Mapping[str, str]) -> str:
    """sha256 hex over a canonical encoding: JSON of sorted [name, text] pairs."""
    canon = json.dumps(sorted(files.items()), ensure_ascii=False, separators=(",", ":"))
    return hashlib.sha256(canon.encode("utf-8")).hexdigest()


def _lines(text: str) -> list[str]:
    return [line if line.endswith("\n") else line + "\n" for line in text.splitlines(keepends=True)]


def diff(applied_files: Mapping[str, str] | None, current_files: Mapping[str, str]) -> str:
    """Unified diff per file, applied -> current. Added and removed files diff
    against nothing. Returns "" when the bundles are equal."""
    applied = dict(applied_files or {})
    out: list[str] = []
    for name in sorted(set(applied) | set(current_files)):
        a, b = applied.get(name), current_files.get(name)
        if a == b:
            continue
        out.extend(
            difflib.unified_diff(
                _lines(a or ""),
                _lines(b or ""),
                fromfile=f"applied/{name}" if a is not None else "/dev/null",
                tofile=f"current/{name}" if b is not None else "/dev/null",
            )
        )
    return "".join(out)


def prepare_apply(control_dir: Path, last_snapshot: PolicySnapshot | Mapping[str, str] | None) -> ApplyPlan:
    """Read, validate and diff the control directory against the last applied
    snapshot. Raises ControlError (file problems or schema problems) without
    side effects; the caller records the plan only when this returns."""
    bundle = read_bundle(Path(control_dir))
    if bundle.errors:
        raise ControlError(bundle.errors)
    config = parse_control(bundle.files)
    problems = apply_problems(config)  # DN-04, DN-24: refused at apply, not on load
    if problems:
        raise ControlError(problems)
    last = last_snapshot.files if isinstance(last_snapshot, PolicySnapshot) else last_snapshot
    digest = bundle_hash(bundle.files)
    return ApplyPlan(
        config=config,
        files=bundle.files,
        hash=digest,
        diff_text=diff(last, bundle.files),
        changed=last is None or bundle_hash(last) != digest,
        ignored=bundle.ignored,
    )
