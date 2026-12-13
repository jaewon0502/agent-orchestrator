# Codex 작업자 결합 시험

저장소 루트에서 다음 명령을 실행한다. 두 팀의 구현이 같은 워크스페이스에 있어 별도로 브랜치를 내려받거나 시험 바이너리를 연결할 필요가 없다.

```bash
cargo test --locked -p orch --test coupling --test coupling_cli
cargo test --locked -p orch-engine --test manager
```

- [작업자 결합 시험](codex.rs)은 임시 Git 저장소에서 엔진의 `CliWorker`, 실행 파일의 `Codex`, 팀 B의 `CodexAdapter`와 `LaunchSpec::run_with_limits`를 연결한다. 로그인 확인과 작업 실행은 모두 [가짜 실행 파일](../../../orch-engine/tests/fixtures/fake_codex.rs)을 쓴다. 두 자리가 모두 사용 중인 경우, 정상 완료, 변경을 남긴 차단, 변경 없는 완료, 로그인 거절을 검사한다. 숨긴 규칙 파일 보존과 캐시 사용량 중복 집계도 확인한다.
- [명령 시험](../coupling_cli.rs)은 잘못된 인수나 상태 경로 때문에 다른 설치를 사용하거나 상태를 만들지 않는지 확인한다. 임시 디렉터리로 자리 번호 정렬과 접근 권한도 확인한다.
- [단일 작업 시험](../../../orch-engine/tests/manager/worker_once.rs)은 임시 SQLite DB와 Git 저장소에서 적용된 설정과 검사 환경, 중지 요청, 자원 측정, 관리자 잠금, 재시도와 카드 상태를 검사한다. [전체 루프 시험](../../../orch-engine/tests/manager/cli.rs)은 가짜 검사기와 판정기를 연결해 병합까지 확인한다.

## 내부 명령의 범위

`__manager --worker-once`는 저장소 ID, 카드 ID, 예상 offering ID를 순서대로 받는다. 적용된 역할과 스케줄러가 선택한 offering이 일치할 때만 해당 카드 한 건을 실행한다. 이번 연결은 macOS와 `codex_chatgpt` 구독 경로를 대상으로 한다. 기본 실행과 도움말은 작업자를 호출하지 않는다.

이미 초기화된 비공개 상태 저장소, 등록된 원본 저장소, 관리 프로그램이 검증한 실행 파일 사본과 같은 계정의 번호가 붙은 전용 자리가 필요하다. 이 명령은 계정 설정이나 사본 설치를 하지 않는다. 검사 환경은 적용된 정책 이후에 기록한 준비 확인과 이미지 측정 결과를 사용한다. 전체 테스트가 지정됐다면 현재 메인 트리와 검사 환경에 맞는 수집 가능한 기준 결과도 필요하다. 이 명령이 Docker에서 준비 확인을 새로 실행하지는 않는다.

변경은 검사 대기 상태에 남긴다. 다른 카드의 처리, 검사·판정·병합, 상주 관리자와 화면 연결은 이 명령의 범위 밖이다. 중지 요청을 인계 직전까지 다시 확인한다. 어댑터에 인계한 뒤에는 실행이 끝나거나 제한 시간에 도달해 자식 프로세스가 정리될 때까지 관리자 잠금을 유지한다.

## 시도 한 건 검사

`__manager --check-once`는 저장소 ID, 카드 ID, 시도 ID를 순서대로 받는다. 지정한 시도가 그 카드의 가장 최근 시도이고 검사 대기 중일 때만 진행한다. 오래된 요청이나 중복 요청에는 `idle`을 돌려준다. 일시 정지 중에도 검사는 가능하며 전체 중지나 대상 카드 중지가 설정되면 결과를 적용하지 않는다.

Git 트리에서 소유 범위, 보호된 파일, 테스트 경로와 추가된 줄을 검사한다. 검사가 끝나면 해당 입력의 검사 기록과 카드 상태를 한 트랜잭션에 저장한다. 변경을 남긴 차단은 검사 결과를 보류 사유와 함께 기록하며 실패 횟수를 올리거나 판정을 요청하지 않는다. 일반 변경의 검사 실패는 재시도 또는 보류로 이어진다.

이 명령은 저장소의 코드를 실행하지 않는다. Python 구문 트리 분석, 테스트 카드의 실패 확인, 빌드 인수 검사, 완료 조건 실행 또는 전체 테스트가 남으면 `checking`을 반환한다. 테스트 카드는 DB에서 `red_check`로 대기할 수 있다. 필요한 검사를 모두 마친 일반 작업과 계획 카드만 `judging`으로 넘어간다. 판정기 호출과 병합은 별도 단계다.

`cargo test --locked -p orch-engine --test check_parity`로 같은 임시 Git 트리에 대한 Python과 Rust의 검사 결과를 비교할 수 있다.

## 로컬 pytest와 판정, 자동 병합

세 명령은 등록된 저장소와 적용된 정책을 사용한다. `PYTHON`은 운영자가 지정한 pytest 설치 환경의 Python 실행 파일 절대 경로다. 작업자나 카드가 이 경로를 선택할 수 없다.

| 내부 명령 | 처리 범위 |
| --- | --- |
| `__manager --worker-local REPO CARD WORKER PYTHON` | 임시 프로젝트에서 pytest 환경을 점검하고 전체 테스트가 설정됐다면 현재 main에서 수집 가능한지 확인한다. 자원과 경로 조건을 만족하면 지정한 작업자를 한 번 호출한다. |
| `__manager --check-local REPO CARD ATTEMPT PYTHON` | 현재 시도 한 건을 일회용 Git 사본에서 검사한다. 판정 모델을 호출하거나 병합하지 않는다. |
| `__manager --finish-once REPO CARD ATTEMPT PYTHON VERIFIER` | 필요한 검사를 마치고 같은 시도에 대해 최대 한 번 판정한다. 테스트 카드는 통과한 테스트를 고정한다. 병합 순서가 된 카드는 실제 후보를 다시 검사한 뒤 등록된 정본의 main에 반영한다. |

작업자나 판정기를 호출할 때 `WORKER`와 `VERIFIER`는 각각 적용된 정책이 선택한 offering ID와 일치해야 한다. 두 명령은 설치된 Codex 구독 경로를 사용할 수 있다. 이미 판정이 끝난 카드의 병합을 재개하면 병합 큐가 기존 PASS의 재사용 조건을 확인한다. 이때 판정기를 새로 호출하지 않으면 `VERIFIER` 값은 병합 여부에 영향을 주지 않는다.

로컬 검사는 저장소 코드를 사용자 권한으로 실행한다. 별도의 사본, 제한된 환경 변수와 임시 홈을 쓰며 OS 샌드박스나 네트워크 차단을 제공하지 않는다. 신뢰하는 저장소와 Python 환경에만 사용한다.

판정과 병합을 재개할 때도 같은 시도 ID를 사용한다. `judging`은 판정 대기, `queued`는 병합 대기다. 검사와 판정 사이에 적용된 정책이나 검사 입력이 바뀌면 `checking`으로 돌아간다. main의 문맥이 바뀌면 새 후보에 대한 판정을 기다린다. 중지 요청이나 잘못된 판정 응답은 통과로 처리하지 않는다. 실제 병합은 원본 저장소나 GitHub 원격 브랜치를 수정하지 않는다.

현재 pytest와 JUnit을 지원한다. Python은 격리한 표준 라이브러리 구문 분석기로 읽고, 분석을 마칠 수 있는 제한된 구문만 실행 단계로 넘긴다. 지원하지 않는 구문이나 실행기, 모호한 빌드 미리보기는 검사 대기로 남는다. 판정은 읽기 전용 Codex 경로의 PASS와 FAIL을 다룬다. 조건부 수정, 생략된 diff의 추가 읽기, 응답 모델과 전체 도구 호출 내역의 독립 감사는 지원하지 않는다.

### 로컬 결합 시험

아래 명령은 시험용 임시 저장소, 합성 작업자와 판정기, 실제 pytest를 사용한다. `ORCH_TEST_PYTHON`이 없으면 GitHub Actions에서만 실제 pytest 시험을 자동으로 켠다.

```bash
export ORCH_TEST_PYTHON="$(python3 -c 'import sys, pytest; print(sys.executable)')"
cargo test --locked -p orch-engine --test manager worker_once::local_flow
cargo test --locked -p orch-engine --lib manager::
cargo test --locked -p orch --test coupling --test coupling_cli
```

[로컬 흐름 시험](../../../orch-engine/tests/manager/local_flow.rs)은 실패해야 하는 테스트가 실제로 실패하는지 확인하고, 테스트 고정, 빌드 수락, 판정, 재검사와 main 반영까지 확인한다. [Codex 결합 시험](codex.rs)은 독립된 가짜 작업자와 판정기 실행 파일로 계정 자리 점유, 읽기 전용 요청, 잘못된 판정과 모델 불일치를 검사한다.
