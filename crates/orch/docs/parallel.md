# 매듭 · Rust 관리자 하나에서 세 작업자 실행하기

**동업자 인계용** · 기준 브랜치 `c/codex/maedeup-parallel` · [매듭 #82](https://github.com/jaewon0502/agent-orchestrator/pull/82)와 [로컬 실행 #83](https://github.com/jaewon0502/agent-orchestrator/pull/83)의 `9a219f0`까지 통합

한 프로세스에서 이미 승인된 세 작업을 동시에 실행하고, 먼저 끝난 작업부터 결과를 회수하는 경로를 모의 CLI로 확인했다. **현재 배포용 실행 명령은 한 번에 한 작업만 처리한다.** 실제 Claude와 Gemini를 함께 실행하려면 아래 세 단계를 마쳐야 한다.

## 동업자 작업 순서

| 순서 | 담당 위치 | 완료 조건 |
| --- | --- | --- |
| 1. 실행기 두 개 연결 | `crates/orch-adapter-claude`, `crates/orch-adapter-agy`, 공용 `crates/orch/src/workers.rs` | Claude와 Gemini가 각각 지정된 구독과 실행 파일을 사용한다. 자리가 없으면 시도를 만들기 전에 대기한다. |
| 2. 관리자 루프 연결 | `crates/orch-engine/src/manager/{runtime,engine,attempt,places,recovery}.rs` 및 실행 파일 진입점 | 관리자 잠금과 DB 쓰기 주체는 각각 하나다. 자원이 허락할 때 독립 카드 세 개가 겹쳐 실행되고, 하나가 끝나면 즉시 수거한다. |
| 3. 결합 검증 | `crates/orch/tests/coupling`과 `crates/orch-mock/scenarios` | 보류·시간 초과·중단·재시작에서 중복 실행이 없고 매듭 화면, 작업 기록과 메모리 예약이 일치한다. |

### 1. Claude와 Gemini 실행기

각 어댑터 크레이트에서 `orch_harness::WorkerAdapter`와 실제 CLI의 실행·응답 검증을 구현한다. `orch-engine`에 대한 의존성은 실행 파일 쪽에만 둔다. `crates/orch/src/codex.rs`와 [workers.rs](../src/workers.rs)의 `codex` 함수를 참고해 공용 크레이트에 각각 `claude`, `agy` 함수를 만든다.

| 화면 | harness | route | model_vendor | limit_owner |
| --- | --- | --- | --- | --- |
| C · Claude | `claude` | `claude_plan` | `anthropic` | `anthropic:subscription` |
| G · Gemini | `agy` | `google_plan` | `google` | `google:subscription` |
| X · Codex | `codex` | `codex_chatgpt` | `openai` | `openai:subscription` |

`agy`로 Anthropic 모델을 고른 경우에도 실행기와 한도는 Google 쪽이다. Gemini 결합 테스트에서는 `model_vendor = "google"`을 명시한다.

```rust
pub type Factory = fn(&StatePaths, &str, &Offering, &Arc<Group>) -> BindingResult;
pub type BindingResult = Result<Option<Box<dyn Adapter + Send>>, WorkerFailure>;
```

- 인자는 설치 경로, 카드 ID, 적용된 설정에서 고른 제공 항목이다. `pinned::resolve`와 `workspace_for`로 실행 파일과 작업 폴더 규칙을 검증한다. 계정별 동시 사용 규칙을 지키고, agy 로그인 홈은 작업이 끝날 때까지 선점한다.
- 사용 중이면 `Ok(None)`, 로그인 문제면 `LoginRequired`, 모델·경로·실행 파일 불일치면 `Drift`를 반환한다. 다른 계정이나 공급사로 임의 전환하지 않는다. 입력은 표준 입력으로 보내고, 응답·오류·사용량을 검증해 정해진 결과만 반환한다.
- 작업자는 관리자 직계 자식으로 `current_dir(workdir).process_group(0)`에서 띄운다. 시작 직후 입력을 보내기 전에 `orch_client::local::observe_agent(root, harness, card, workdir, pid)`를 호출한다. 가드는 자식 PID를 회수하기 직전까지 유지한다. 로그인 확인·읽기 전용 검증에는 등록하지 않는다. 등록 실패는 측정 불가로 처리한다.
- 각 실행기가 준비되면 `Bindings::managed()`에 아래 두 줄을 적용한다. `workers/tests.rs`에서 미등록 거부 검사는 명시적으로 빈 팩터리를 주입하는 방식으로 유지한다.

```diff
-            claude: None,
-            agy: None,
+            claude: Some(claude),
+            agy: Some(agy),
```

### 2. 한 관리자에서 승인과 결과 반영을 분리

`runtime::open_phase`는 기존 단건 명령의 중복 실행을 차단한다. `--worker-once`를 세 번 호출하면 같은 설치의 잠금에서 막힌다. 단건 경로는 유지하고, 상주 경로에서 다음 순서를 구현한다.

1. `runtime.rs`에서 설치당 `manager.lock`을 한 번 획득하고 복구를 마친다. DB 연결과 `Places`는 관리자 스레드에 둔다. 공용 실행 파일에서 `InFlight::new(&paths)`를 한 번 만들고 관리자 루프에 연결한다. 의존성은 `orch → orch-engine` 방향을 유지한다.
2. `attempt.rs`의 `schedule`에서 의존성, 계보, 경로 충돌, 적용 설정, 계정 한도, 중단, 검증기와 자원 여유를 확인한다. 기존 `worker_with_environment`의 로컬 검사와 병합 대기열 제한을 유지한다. `Bindings::managed().bind(&paths, card_id, offering)`가 성공했을 때만 시도를 기록한다.
3. `Engine::attempt`에서 `worker.run(job)` 앞뒤를 나눈다. 시도 발급, `running` 전환과 시작 이벤트는 기존 트랜잭션에 둔다. 작업에 필요한 값들을 소유하는 `Claim`과 `Claim::work(&self) -> Work<'_>`를 엔진에 제공한다. `Arc<Canonical>`과 불변 카드 목록을 공유한다. 관리자도 완료 처리용 `Arc<Claim>`을 유지한다.
4. `gate.record_admit` 후 공용 실행 파일에서 `pool.start(bound, Arc::clone(&claim), Claim::work)`를 호출한다. 시작 실패 시 그 시도만 인프라 실패로 마감하고 예약을 회수한다. 작업 스레드에서는 기존 `CliWorker`가 시도별 폴더와 스냅샷을 관리한다.
5. 매 주기 `pool.try_join()`으로 완료된 결과를 모두 꺼낸다. DB의 진행 중인 카드·시도·제공 항목과 `Completion`의 세 ID를 다시 대조한 뒤 `finish`를 관리자에서 한 번만 실행한다. `record_ended`로 예약을 정리한다. 저장 실패 시 추가 승인을 멈추고 진행 중인 다른 작업과 복구 대상을 구분한다.
6. `engine.rs`의 `places.sample(now, &[])`와 `places.rs`의 `places.admit(now, &[], peak)`에 활성 예약 목록을 전달한다. macOS에서는 `pool.samples()`의 각 항목에 `sample.mac_reservation(승인_당시_예상_최대치)`를 적용한다. 측정이 없으면 전체 예약을 유지한다. Linux의 화면용 RSS를 cgroup 사용량으로 대입하지 않는다. 안정 상태에 맞춰 `record_stable`·`record_unstable`을 호출하고 기존 30초 안정 또는 120초 경과 조건을 유지한다.
7. 중단 시 새 승인을 막고 기존 작업을 정책에 맞게 종료·회수한 뒤 관리자 잠금을 푼다. `Drop`은 스레드를 기다리지만 결과를 저장하지 않는다. 정상 종료에는 반드시 결과를 먼저 수거한다. 재시작 시 남은 시도를 확인하고, 이미 반영한 결과와 이전 세대의 늦은 응답을 다시 적용하지 않는다.

### 3. 출하 전 확인

- [ ] 서로 다른 파일을 맡은 독립 카드 세 개를 같은 설치에서 실행한다. 실행 중인 PID 세 개와 작업 폴더 세 개를 확인하고 세 카드의 메모리를 각각 대조한다.
- [ ] 한 작업이 `missing_env`나 한도 초과로 멈추면 그 작업만 보류 또는 재시도가 된다. 다른 두 작업은 계속 진행한다. 같은 사용자 경로·계보의 동시 편집은 막힌다.
- [ ] 같은 로그인 자리 경합, 중단 직후 실행, 외부에서 바뀐 실행 파일, 잘못된 PID, 이전 시도의 늦은 결과를 거부한다. 중간에 관리자를 재시작해도 결제 가능 작업을 중복 전송하지 않는다.
- [ ] 한 작업의 메모리 등록이 끊기면 그 작업만 측정 불가로 표시한다. 검증·병합·실패 정리 후 남은 예약과 이전 카드의 수치가 없어야 한다.
- [ ] 자동 검사는 모의 CLI로 진행한다. 실제 계정 검증은 저장소 규칙에 따라 Claude는 Team A, Codex는 Team B, agy는 본인 계정 소유자가 각각 수행한다. 로그인 자료를 전달할 필요가 없다.

## 이번 브랜치에서 확인한 범위

관리자가 승인한 뒤의 실행부, Codex 로그인 선점, 메모리 집계와 매듭 표시를 확인했다. 아래는 macOS 임시 Git 저장소에서 모의 CLI를 실행해 측정한 한 회의 결과다. 실제 모델의 평상시 사용량과는 차이가 있다.

| 작업자 | 작업자와 자식·손자 합계 | 매듭 표시 | 환경 오류를 넣은 뒤 |
| --- | ---: | ---: | --- |
| C · Claude 모의 어댑터 | 10.329 MiB | 10.3 MiB | 계속 실행 |
| G · Gemini 모의 어댑터 | 19.407 MiB | 19.4 MiB | 보류 · 실행 환경 부족 |
| X · Codex 어댑터 + 모의 실행 파일 | 24.235 MiB | 24.2 MiB | 계속 실행 |

모의 작업자 3개와 하위 프로세스 6개를 동시에 실행했다. `vmmap` 합계와 각 작업의 수치를 대조했다. Gemini 등록을 임시로 분리하자 해당 작업만 미측정이 되었고 시험용 256 MiB 예약은 유지됐다. 모의 `missing_env` 결과를 수거한 뒤 **테스트 도구가 임시 DB에 보류 상태를 기록**했다. 110×32와 48×14에서 실행 2건과 병목 1건을 확인했다. 운영 엔진이 보류를 자동 반영하는 결합 시험은 3단계에 남아 있다.

저장소에서 공용 실행부, 관측, 로그인 선점을 확인하는 명령이다. 위의 임시 DB 실험과 별개로 실행된다.

```sh
cargo test --locked -p orch --lib workers::
cargo test --locked -p orch --lib codex::
cargo test --locked -p orch-client live_workers_are_matched_independently
cargo test --locked -p orch-adapter-codex --test process
```
