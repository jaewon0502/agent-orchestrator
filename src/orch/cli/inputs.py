"""Files and paths the person names on the command line or in the home screen."""

from __future__ import annotations

import os
import stat
from pathlib import Path

from orch import ids

__all__ = ["InputError", "read_text_file", "resolve_repo"]


class InputError(ValueError):
    def __init__(self, message_ko: str) -> None:
        super().__init__(message_ko)
        self.message_ko = message_ko


def _abs(text: str, cwd: str) -> Path:
    p = Path(text.strip()).expanduser()
    if not p.is_absolute():
        p = Path(cwd) / p
    return p


def resolve_repo(text: str, cwd: str) -> str:
    """A repo id ("R1") as is, else an existing directory as an absolute, resolved path
    (the protocol takes ids or absolute paths only)."""
    value = text.strip()
    if not value:
        raise InputError("저장소 폴더나 id를 적어 주세요")
    if ids.is_id(value, ids.Kind.REPO):
        return value
    path = _abs(value, cwd).resolve()
    if not path.is_dir():
        raise InputError(f"폴더가 아닙니다: {path}")
    return str(path)


def read_text_file(text: str, cwd: str, *, max_bytes: int) -> str:
    """UTF-8 text of a regular file no larger than ``max_bytes``."""
    if not text.strip():
        raise InputError("파일 경로를 적어 주세요")
    path = _abs(text, cwd)
    try:
        st = os.stat(path)
    except OSError:
        raise InputError(f"파일을 찾지 못했습니다: {path}") from None
    if not stat.S_ISREG(st.st_mode):
        raise InputError(f"일반 파일이 아닙니다: {path}")
    if st.st_size > max_bytes:
        raise InputError(f"파일이 너무 큽니다 ({max_bytes // 1024}KiB 이하): {path}")
    try:
        with open(path, "rb") as f:
            data = f.read(max_bytes + 1)
    except OSError as e:
        raise InputError(f"파일을 읽지 못했습니다 ({e.strerror}): {path}") from None
    if len(data) > max_bytes:
        raise InputError(f"파일이 너무 큽니다 ({max_bytes // 1024}KiB 이하): {path}")
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        raise InputError(f"UTF-8 글이 아닙니다: {path}") from None
