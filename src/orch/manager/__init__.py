"""The P1a manager (DESIGN §2.1, §14 P1a). ``python -m orch.manager`` runs it.

``Manager`` is exported lazily so ``python -m orch.manager.watch`` stays light.
"""

from __future__ import annotations

from typing import Any

__all__ = ["Manager", "ManagerLocked"]


def __getattr__(name: str) -> Any:
    if name in __all__:
        from orch.manager import core

        return getattr(core, name)
    raise AttributeError(name)
