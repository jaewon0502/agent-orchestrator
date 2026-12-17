#!/usr/bin/env bash
# Verification: the Rust workspace checks, lint and the free test suite of the Python reference.
# Never calls a paid CLI turn;
# paid conformance checks run only through `orch-p0 checks run --kind paid --confirm-paid-tests`.
# Tests run file by file on parallel pytest processes (scripts/test_parallel.py);
# ORCH_SERIAL_TESTS=1 runs the plain serial `pytest -q -rs` instead (-rs lists each skipped
# test with its reason, as the parallel summary groups them). Arguments go to either.
# Run it in a plain terminal (or an agent session with full access): some tests bind Unix
# sockets, call ps and use process groups, which an agent sandbox may refuse.
set -euo pipefail
cd "$(dirname "$0")"
# A target directory shared with another worktree can give stale results (Cargo trusts mtimes).
[ -z "${CARGO_TARGET_DIR:-}" ] || echo "warning: CARGO_TARGET_DIR is set ($CARGO_TARGET_DIR); a target directory shared with another worktree can give stale results" >&2
# The versions CI installs (.github/requirements-ci.txt); a mismatch is a warning, not a failure.
RUFF_PIN="$(sed -n 's/^ruff==\([^ ;]*\).*/\1/p' .github/requirements-ci.txt)"
PYTEST_PIN="$(sed -n 's/^pytest==\([^ ;]*\).*/\1/p' .github/requirements-ci.txt)"
[ -n "$RUFF_PIN" ] && [ -n "$PYTEST_PIN" ] || {
  echo "cannot read the ruff and pytest pins from .github/requirements-ci.txt" >&2
  exit 1
}
python3 - <<'PY' || exit 1
import sys
if sys.version_info < (3, 12):
    sys.exit(f"python3 is {sys.version.split()[0]}; orch needs Python 3.12 or newer "
             "(the macOS command line tools ship 3.9). Put a newer python3 first on PATH.")
PY
command -v ruff >/dev/null || { echo "ruff not found (CI uses ruff $RUFF_PIN: uvx ruff@$RUFF_PIN)" >&2; exit 1; }
# The Rust workspace is a check, not an extra: a missing cargo fails here with the reason
# instead of skipping the Rust checks quietly.
if ! command -v cargo >/dev/null; then
  echo "cargo not found: the Rust workspace (Cargo.toml, crates/, xtask/) runs in every verify." >&2
  echo "Install Rust (https://rustup.rs), then run ./verify.sh again; rust-toolchain.toml pins the version." >&2
  exit 1
fi
if command -v pytest >/dev/null; then
  PYTEST=(pytest)
elif python3 -m pytest --version >/dev/null 2>&1; then
  PYTEST=(python3 -m pytest)
else
  echo "pytest not found (CI uses pytest $PYTEST_PIN)" >&2
  exit 1
fi
ruff_v="$(ruff --version | awk '{print $2}')"
pytest_v="$("${PYTEST[@]}" --version 2>&1 | awk '{print $2}')"
[ "$ruff_v" = "$RUFF_PIN" ] || echo "warning: ruff $ruff_v here, CI pins $RUFF_PIN" >&2
[ "$pytest_v" = "$PYTEST_PIN" ] || echo "warning: pytest $pytest_v here, CI pins $PYTEST_PIN" >&2
ruff check src tests scripts
# Rust workspace (docs/RUST_ARCHITECTURE.md), the same commands as CI. cargo test includes the
# exhaustive merge-queue model (crates/orch-mergeq-model); check-deps is the §5 dependency check;
# check-workflows checks .github/workflows against the rules listed in xtask/src/workflows.rs.
cargo --version
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
# Then every member on its own, as `cargo build -p <crate>` builds it. The workspace-wide
# commands unify features (xtask turns on orch-contract's schema feature), so a crate that uses
# a feature only another member turns on passes them and fails alone. CI runs the cheaper
# `cargo check --workspace --exclude xtask`; this loop also catches unification between two
# other members.
members="$(cargo metadata --no-deps --format-version 1 --locked | python3 -c '
import json, sys
meta = json.load(sys.stdin)
ids = set(meta["workspace_members"])
print(" ".join(sorted(p["name"] for p in meta["packages"] if p["id"] in ids and p["name"] != "xtask")))
')"
[ -n "$members" ] || { echo "cargo metadata listed no workspace members" >&2; exit 1; }
echo "cargo check, one crate at a time: $members"
for member in $members; do
  cargo check --quiet -p "$member" --all-targets --locked
done
cargo test --workspace --locked
cargo run --quiet --locked -p xtask -- check-deps
cargo run --quiet --locked -p xtask -- check-workflows
if [ "${ORCH_SERIAL_TESTS:-0}" = 1 ]; then
  "${PYTEST[@]}" -q -rs "$@"
else
  python3 scripts/test_parallel.py --pytest "${PYTEST[*]}" "$@"
fi
