## Lane

<!-- Branch a/<lane>/<topic>, b/<lane>/<topic> or c/<topic>. One lane per PR when you can. -->
- Lane:
- Milestone (CONTRIBUTING '첫 Rust 판 순서와 결합 지점': 0-B, coupling point 1, 2 or 3):

## What and why

## Contract

<!-- Contract notes added (crates/orch-contract/changes/...), kind additive or breaking, the
Mock scenarios and `orch status --json` schema updated with it, and the other team's code and
tests that cover the change. Otherwise "none". -->

## Mock and snapshots

<!-- Mock scenarios this PR changes because engine behaviour changed (Team A), the coupling
tests that cover them, and the screen snapshots that change as a result (Team B accepts them
on this branch). Python reference only: READY ids added. Otherwise "none". -->

## Verification

- [ ] `./verify.sh` on my machine (OS: )
- [ ] Rust, once the workspace exists: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --locked`, the `xtask` dependency check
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
