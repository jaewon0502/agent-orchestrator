# Rust 엔진 이관 전 공동 확인표

팀 A와 팀 B가 기존 엔진 변경을 정리하고 [#94](https://github.com/jaewon0502/agent-orchestrator/pull/94)의 적용 시점을 결정할 때 사용한다. 이 문서의 병합은 소유권을 변경하지 않는다. 실제 PR의 기준 브랜치에 있는 [레인 지도](lanes.toml)와 [기여 절차](../CONTRIBUTING.md)를 따른다.

## 동시에 진행할 일

| 담당 | 작업 | 완료 근거 |
|---|---|---|
| A · 결합 시험 | [#96](https://github.com/jaewon0502/agent-orchestrator/pull/96)에 모의 실행 기록 시각을 바로잡는 별도 커밋을 추가한다. | 아래 결합 시험 2건과 날짜 회귀 시험 1건, 해당 커밋의 CI 결과 |
| A · 엔진 | [#89](https://github.com/jaewon0502/agent-orchestrator/pull/89)의 연결 종료 시험을 Ubuntu에서 재현한다. | 실패 원인 또는 재현 조건, 변경 여부와 같은 환경에서 다시 실행한 결과 |
| A · 검토 | [#87](https://github.com/jaewon0502/agent-orchestrator/pull/87)을 검토하고 아래 세 갈래의 반영 순서와 중복 처리 방안을 정한다. | 유지할 PR 번호, 적용 순서, 반영 후 기준 커밋 |
| B · 통합 | A팀과 합의한 기준에서 [#97](https://github.com/jaewon0502/agent-orchestrator/pull/97)의 중복 부분을 분리한다. #96의 수정이 반영되면 [#98](https://github.com/jaewon0502/agent-orchestrator/pull/98)의 기준을 갱신한다. | 직전 기준과 비교한 변경 목록, 해당 브랜치의 레인 검사와 결합 시험 |

## 모의 실행 기록과 연결 종료

**#96에서 한 번 수정한다.** 두 모의 실행기가 기록을 2026년 1월 17일 경로에 쓰면 실제 세션 기간을 기준으로 탐색할 때 해당 기록을 찾을 수 없다. 기록마다 시각을 한 번 읽고 같은 값에서 UTC 날짜 폴더, 초 단위 파일명, UUIDv7의 시간 부분과 세션 메타데이터를 만든다. 시작 이벤트에서도 그 ID를 사용한다. 제품의 검색 기간이나 기존 시험의 판정 조건은 유지한다.

- `crates/orch-engine/tests/coupling_rollout.rs`에 공통 생성 함수와 날짜 경계 회귀 시험을 둔다.
- `crates/orch-engine/tests/fixtures/fake_codex.rs`와 `crates/orch/tests/coupling/fake_verifier.rs`에서 같은 함수를 호출한다.
- #96의 `b/b2/codex-runtime`에서 아래 두 명령을 실행한다. #98에서는 수정 커밋을 중복 적용하지 않고 갱신된 기준에서 같은 시험을 반복한다.

```sh
cargo test --locked -p orch --test coupling codex::
cargo test --locked -p orch-engine --test coupling_rollout
```

**#89는 따로 확인한다.** [Ubuntu 실패 기록](https://github.com/jaewon0502/agent-orchestrator/actions/runs/49109282227/job/151072677971)에서 연결 종료를 확인하는 `at_eof(&mut r)` 단언이 실패했다. 해당 브랜치에서 아래 시험을 단독 실행한 뒤 같은 환경에서 전체 라이브러리 시험을 다시 실행한다.

```sh
cargo test --locked -p orch-engine --lib human::server::tests::operate_peer_gets_answers -- --exact
cargo test --locked -p orch-engine --lib
```

## 기존 엔진 변경을 합칠 순서

2026년 12월 14일 기준으로 세 갈래 모두 [#85](https://github.com/jaewon0502/agent-orchestrator/pull/85)의 `c/s5a-resident`에서 출발한다. 화살표는 뒤의 PR이 앞의 브랜치를 기준으로 삼는다는 뜻이다. 기준이 바뀌면 커밋과 파일 차이를 다시 대조한다.

| 갈래 | 의존 관계 | 확인할 점 |
|---|---|---|
| 작업자 연결 | [#87](https://github.com/jaewon0502/agent-orchestrator/pull/87) → #95, #96, #97 각각. #96 → #98 | #87 검토 결과와 세 후속 PR의 새 기준을 공유한다. |
| 판정 및 사용량 | [#86](https://github.com/jaewon0502/agent-orchestrator/pull/86) → [#89](https://github.com/jaewon0502/agent-orchestrator/pull/89) → [#90](https://github.com/jaewon0502/agent-orchestrator/pull/90) | #89의 시험 오류가 해소된 뒤 #90의 사용량 기록을 검증한다. |
| 엔진 수정 | [#88](https://github.com/jaewon0502/agent-orchestrator/pull/88) → [#91](https://github.com/jaewon0502/agent-orchestrator/pull/91), [#92](https://github.com/jaewon0502/agent-orchestrator/pull/92) 각각 | #91의 구조 변경과 #92의 정지 처리를 따로 대조한다. |

**#92와 #97의 중복 처리 제안**　#92에서 `crates/orch-client/src/process.rs`의 `signal_worker`를 먼저 반영하고 #97에서는 소켓과 명령 처리 변경을 유지한다. 반영 순서가 바뀌어도 구현과 동명 시험은 한 번만 남긴다. `crates/orch-client/src/process/tests.rs`에서는 #97의 `assert_ne!(parent.pid, child.pid);`도 유지한다. 통합 기준에서 `cargo test --locked -p orch-client`를 실행한다.

## 소유권 전환

1. 팀 A와 팀 B가 기존 엔진 PR별로 먼저 반영할 변경과 이관 뒤 이어갈 변경을 구분하고 기준 커밋을 기록한다.
2. 기존 작성자 권한으로 처리할 변경을 반영한다. 양 팀이 #94의 대상 경로와 전환 시점에 합의하고 승인 절차를 거친다.
3. #94가 실제 기준 브랜치에 반영된 뒤에만 팀 B가 `b/b4/` PR을 올린다. 다른 레인의 승인은 별도로 받고, 승인 검토에는 사용한 도구와 모델, 발견 사항과 반영 내역을 기록한다.
