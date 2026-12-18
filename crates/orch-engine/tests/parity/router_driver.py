"""Python side of the router parity test (crates/orch-engine/tests/router_parity.rs).

Builds seeded cases and prints, as JSON, each with the frozen reference's answer:
- ``same_model`` on pairs of model names;
- ``diversity`` and ``least_diversity`` on (vendor, model) identities;
- ``effort_ladder`` on lists of offerings and a card size.

Usage: python3 -I router_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import sys

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import router  # noqa: E402
from orch.model import Offering, Size  # noqa: E402

rng = random.Random(20261213)

MODELS = [
    "",
    " ",
    "opus",
    "Opus",
    "sonnet",
    "claude-sonnet-5",
    "claude-sonnet-5-20260101",
    "claude-opus-4-5@001",
    "x-4-5",
    "x-4-5-20251101",
    "x-4.5",
    "x_4_5",
    "x-4",
    "x-45",
    "gemini-3-pro",
    "models/gemini-3-pro",
    "gemini-3-pro:latest",
    "gemini",
    "pro",
    "-",
    "a--b",
    "a-b",
    "a/b",
    "opus@",
    "opus@@x",
    "-opus",
    "İstanbul",
    "éclair-1",
]
VENDORS = ["anthropic", "google", "", " Anthropic", "openai"]
EFFORTS = [None, "low", "medium", "high", "xhigh", "max", "High"]
HARNESSES = [("claude", "claude_plan"), ("agy", "google_plan")]


def offering() -> Offering:
    harness, route = rng.choice(HARNESSES)
    model = rng.choice(["opus", "sonnet", "claude-sonnet-5", "gemini-3-pro", "gemini", "x-4-5", "x-4-5-1"])
    effort = rng.choice(EFFORTS)
    alias = rng.choice(["default", "alt_tier", model])
    return Offering(
        id=Offering.make_id(harness, route, alias, effort),
        harness=harness,
        route=route,
        model_alias=alias,
        model=model,
        effort=effort,
        model_vendor=rng.choice(VENDORS[:3]),
        limit_owner=rng.choice(["anthropic:subscription", "google:subscription"]),
    )


def off_dict(o: Offering) -> dict[str, object]:
    return {
        "id": o.id,
        "harness": o.harness,
        "route": o.route,
        "model_alias": o.model_alias,
        "model": o.model,
        "effort": o.effort,
        "model_vendor": o.model_vendor,
        "limit_owner": o.limit_owner,
    }


same = [[a, b, router.same_model(a, b)] for a in MODELS for b in MODELS]
div = []
for _ in range(300):
    b = (rng.choice(VENDORS), rng.choice(MODELS))
    v = (rng.choice(VENDORS), rng.choice(MODELS))
    div.append([list(b), list(v), router.diversity(b, v).value])
least = []
for _ in range(200):
    builds = [(rng.choice(VENDORS), rng.choice(MODELS)) for _ in range(rng.randint(1, 3))]
    v = (rng.choice(VENDORS), rng.choice(MODELS))
    least.append([[list(b) for b in builds], list(v), router.least_diversity(builds, v).value])
ladders = []
for _ in range(400):
    offs = [offering() for _ in range(rng.randint(0, 5))]
    size = rng.choice(list(Size))
    steps = router.effort_ladder(offs, size)
    ladders.append(
        {
            "offerings": [off_dict(o) for o in offs],
            "size": size.value,
            "steps": [[offs.index(o), e] for o, e in steps],
        }
    )

print(json.dumps({"same_model": same, "diversity": div, "least_diversity": least, "ladders": ladders}))
