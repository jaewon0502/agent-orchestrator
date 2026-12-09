## Lane

<!-- Branch a/<lane>/<topic>, b/<lane>/<topic> or c/<topic>. One lane per PR when you can. -->
- Lane:
- Milestone (CONTRACT_PR_OUTLINE / CONTRIBUTING):

## What and why

## Contract

<!-- Contract notes added (src/orch/contract/changes/...), kind additive or breaking, and the
other team's consumer tests that cover the change. Enum members added from a lane branch go
here too. Otherwise "none". -->

## Readiness

<!-- READY ids this PR adds (module:feature) and the other team's needs() tests that now run
and pass in this PR. Otherwise "none". -->

## Verification

- [ ] `./verify.sh` on my machine (OS: )
- [ ] `python3 scripts/lane_guard.py check-pr --branch <branch> --base origin/main --author <login>`
- [ ] New or changed behaviour has tests in my lane; the other team's consumer tests still pass
- Paid checks run on my own account (check ids and result, or "none"):

## Requests to other lanes

<!-- Doc sections, registries or files you need the other team to change, with the exact
text or diff. The owning team pushes them to this branch or to their own PR. -->

## Cross-vendor review

<!-- Filled by the reviewer or copied from the approving review: the reviewing tool and model
(a different vendor than the author's: Team A reviews with Claude, Team B with Codex, Gemini as
second opinion), the findings, and what changed because of them. -->
