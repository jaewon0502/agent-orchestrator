# Codex 작업자 결합 시험

이 시험은 팀 A의 `CliWorker`와 팀 B의 `CodexAdapter`, `LaunchSpec::run_with_limits`를 연결한다. 임시 Git 저장소와 SQLite DB를 만들고 [가짜 실행 파일](../../../orch-engine/tests/fixtures/fake_codex.rs)을 직접 컴파일한다. 로그인 확인과 작업 실행 모두 이 파일만 호출한다. 실제 계정이나 모델은 사용하지 않는다.

일반 `cargo test --locked -p orch-engine --test manager`는 같은 네 가지 시나리오를 가짜 어댑터로 실행한다. [시나리오](../../../orch-engine/tests/manager/cli.rs)는 정상 변경의 검사·판정·재검사·병합, 변경이 있는 `blocked`의 검사 후 보류, 변경 없는 완료의 실패 집계, 로그인 거절 시 경로 비활성화를 확인한다. 작업 폴더에서 숨긴 규칙 파일의 보존과 캐시 입력의 중복 집계 여부도 확인한다.

## 두 브랜치의 코드로 시험하기

S5a 브랜치에는 Codex 크레이트가 없고 팀 B 브랜치에는 이 엔진이 없다. 두 브랜치의 기존 잠금 파일로 각각 빌드하고 시험 바이너리 하나에 두 결과를 연결한다. 이 시험은 현재 워크스페이스의 자동 실행 대상에서 빠져 있다. 공용 워크스페이스에 두 구현이 들어오면 `orch`의 결합 시험 대상으로 등록하고 실행 파일에서 같은 방식으로 어댑터를 주입한다.

팀 B의 검증 기준은 `c/team-b-codex-harness`의 `ac8ea4a`다. 해당 커밋이 로컬에 있는 상태에서 저장소 루트의 Bash 셸로 아래 블록을 실행한다. 임시 빌드 디렉터리는 서브셸 종료 시 지워진다.

```bash
(
set -euo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/b"
git archive ac8ea4a1287b2722c07b9cb8216e8364a81813af | tar -x -C "$tmp/b"
cargo build --locked -q -p orch-engine --target-dir "$tmp/engine"
cargo build --locked -q -p orch-adapter-codex --manifest-path "$tmp/b/Cargo.toml" --target-dir "$tmp/adapter"
args=()
while IFS= read -r dir; do
  args+=(-L "dependency=$dir")
done < <(find "$tmp/engine/debug" "$tmp/adapter/debug" -type f \( -name '*.rlib' -o -name '*.so' -o -name '*.dylib' \) -exec dirname {} \; | sort -u)
for crate in orch_engine orch_store serde_json tempfile orch_harness orch_adapter_codex; do
  case "$crate" in
    orch_harness|orch_adapter_codex) dir="$tmp/adapter/debug" ;;
    *) dir="$tmp/engine/debug" ;;
  esac
  lib="$dir/lib$crate.rlib"
  if [[ ! -f "$lib" ]]; then
    lib=$(find "$dir" -name "lib$crate-*.rlib" -print -quit)
  fi
  args+=(--extern "$crate=$lib")
done
CARGO_MANIFEST_DIR="$PWD/crates/orch-engine" rustc --edition 2024 --test \
  crates/orch/tests/coupling/codex.rs "${args[@]}" -o "$tmp/coupling"
"$tmp/coupling" --exact external_codex_adapter
)
```
