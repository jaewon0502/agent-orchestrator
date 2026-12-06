"""Manager-issued ids (DESIGN §3.1 v4, §18.1).

The manager issues every id; plans and people use slugs, which are resolved to
ids at intake. Ids are the only canonical reference in events, logs and
commands. The word table of the input box (§18.1) recognizes these shapes.
"""

from __future__ import annotations

import re
from enum import StrEnum


class Kind(StrEnum):
    REPO = "R"
    GOAL = "G"
    CARD = "C"
    LINEAGE = "L"
    ATTEMPT = "A"
    VERDICT = "V"
    MERGE = "M"
    EVENT = "E"


#: Zero padding per kind. Cards are padded to five digits as in "C00123" (§3.1).
_WIDTH = {Kind.CARD: 5}

#: ASCII-only boundaries: Hangul counts as a word character for ``\b``, so "L42를" must still match.
ID_RE = re.compile(r"(?<![A-Za-z0-9_])([RGCLAVME])(\d+)(?![A-Za-z0-9_])")
_FULL = {k: re.compile(rf"^{k.value}(\d+)$") for k in Kind}


def format_id(kind: Kind, n: int) -> str:
    if n < 1:
        raise ValueError("ids start at 1")
    width = _WIDTH.get(kind, 0)
    return f"{kind.value}{n:0{width}d}"


def parse_id(text: str, kind: Kind | None = None) -> tuple[Kind, int]:
    """Parse one whole id. Raises ValueError for anything else."""
    kinds = (kind,) if kind else tuple(Kind)
    for k in kinds:
        m = _FULL[k].match(text)
        if m and int(m.group(1)) >= 1:
            if k is Kind.CARD and len(m.group(1)) < _WIDTH[Kind.CARD]:
                break
            return k, int(m.group(1))
    raise ValueError(f"not a {kind.name.lower() if kind else 'manager'} id: {text!r}")


def is_id(text: str, kind: Kind | None = None) -> bool:
    try:
        parse_id(text, kind)
    except ValueError:
        return False
    return True


def find_ids(text: str) -> list[str]:
    """Every id-shaped token in free text, in order (§18.1 word table)."""
    return [m.group(0) for m in ID_RE.finditer(text) if is_id(m.group(0))]
