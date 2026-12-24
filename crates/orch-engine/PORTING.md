# orch-engine 이식 계획: Python 참조 구현에서 Rust로

엔진 쪽 크레이트(`orch-engine`, `orch-store`, `orch-adapter-claude`, `orch-adapter-agy`)를 채우는 작업 계획이다. 2-alpha까지는 팀 A(a2)가 맡고, #94가 병합되면 팀 B(b4)가 이어받는다([결정 기록](../../docs/DECISIONS_2026-12-09.md) 7절). 무엇을 어떤 순서로 옮기고 새로 만드는지, 옮기면서 구조를 어떻게 바꾸는지(리팩터링), 어디를 빠르게 만드는지(최적화)를 적는다.

이 문서는 설계서가 아니다. 엔진이 "무엇을 하는가"는 [DESIGN.md](../../DESIGN.md)가 정하고, 이 문서는 그 동작을 바꾸지 않는다. 엔진 내부 구조는 구현하면서 정한다는 결정([DECISIONS_2026-12-09.md](../../docs/DECISIONS_2026-12-09.md) 1절 7번)대로, 여기 적은 구조는 크레이트 담당의 작업 계획이고 코드가 들어오면 코드가 정본이다. 조각이 `main`에 들어갈 때마다 이 문서의 해당 부분을 고치거나 지운다.

기준: 2-alpha 엔진 PR이 모두 들어간 `main`. 1절과 '지금 판' 문단은 2026-12-24에 코드와 대조했다.

## 1. 지금 위치

**들어온 것.** S0a~S5a와 S5b 2-alpha다. `orch`가 폴더를 준비하고 관리 프로그램을 띄운 뒤 화면을 연다(`crates/orch/src/entry.rs`). 상주 관리 프로그램(`manager/resident.rs`)은 역질문·설계안·준비·계획을 스스로 진행하고(`manager/planning.rs`), 카드를 작업·검사·판정·병합까지 보내고, 끝난 마일스톤의 CLI 증거를 병합된 `main`에서 돌리고(`manager/proofs.rs`), M1 미리 보기 폴더를 만든다(`manager/previews.rs`). 작업자 출력 미리 보기(`PeekStore`), detect, doctor, 한도 관측도 실행 파일에서 이어진다. `crates/orch/tests/coupling_screen_e2e.rs`가 진짜 `orch`와 가짜 CLI로 문장 하나를 착지와 되돌리기까지 보낸다. 공식 Mock 시나리오는 **78개**다.

**아직 없는 것.** 2절의 2-beta 목록과 S6(실제 CLI)에 더해, 코드에서 다음이 비어 있다.

- CLI 따라가기와 되돌리기: `manager/pinned.rs`는 첫 사본을 고정하고 그 사본을 읽기만 한다.
- 감시와 상주: `manager/watch.rs`는 판단만 있고 실제 `Runtime` 구현이 없다(6절 5번). `launchd` 등록도, 계약의 플랫폼 trait(`DaemonBackend`, `Notifier`, `SecretStore`) 구현도 없다.
- 실제 Linux 확인: `manager/sample.rs`가 `/proc`, PSI, 자기 cgroup과 그 위 묶음의 상한, 디스크를 읽어 `admission.rs`의 Linux 규칙에 넘긴다. Linux에서는 가짜 CLI로 하는 시험만 했고, 실제 작업자로 압박이 걸린 때는 재지 못했다. 값이 없으면 새 작업자를 띄우지 않는다.
- 로컬 검사: `manager/local.rs`는 pytest, vitest, jest, `go test`, `cargo test`를 돌린다(`stacks.rs`). 브라우저가 있어야 하는 증거(`dom_check`, `screenshot`)와 `limit_check`, 산출물 검사는 없다.
- 3·4절의 목표 가운데 R1의 하위 시스템 분리, R3의 작업 결과 메시지, O3의 메모리 투영. R1·R3·O4의 '지금 판'에 적었다.

2-alpha에서 정하지 못하고 남긴 것은 [2alpha-contract-gaps.md](../../docs/collab/2alpha-contract-gaps.md)에 있다.

### 이식을 시작한 시점의 기록

여기부터 2절 앞까지는 `main` adc8b86 때의 기록이다. 그때 비어 있던 크레이트는 지금 모두 채워졌다.

그때 이미 Rust였던 것은 계약(`orch-contract`: §27 타입, `reduce`, `derive_limit_row`, `orch status --json` 스키마), 병합 큐의 2단계 커밋·복구 상태 기계와 그 모델(`orch-mergeq`, `orch-mergeq-model`, Python 비교 시험 포함), 동기식 `EngineClient` trait(`orch-client`), Mock 엔진과 시나리오(`orch-mock`), 의존 방향 검사(`xtask check-deps`)다. `orch-engine`, `orch-store`, `orch-harness`, 두 어댑터, `orch` 실행 파일, `orch-client` 소켓 구현은 비어 있었다.

Python 참조 구현(`src/orch/`, P0~P1a)은 모듈 100개, 67,247줄이다. 갈 곳별로 나누면 이렇다(빈 줄과 주석 포함).

| 갈 곳 | 줄 수 | 내용 |
|---|---:|---|
| `orch-engine` (`a2`) | 41,125 | 관리 루프(`manager/`), 시도·파이프라인·판정, 검사, git, 프로세스, 측정, 설정 |
| `orch-harness`(`contract`), 어댑터(`a2`) | 7,270 | 정규화 이벤트(`types.py`), 어댑터 기반, claude·agy, CLI 사본 따라가기 |
| `orch-store` (`a2`, 이전은 `contract`) | 3,090 | SQLite 스키마·이전(`store/db.py`), 질의(`store/repo.py`) |
| `orch` 실행 파일, `orch-client` (`infra`, `c/`) | 1,081 | 서브명령, `status`·`stop` 경로 |
| 이미 Rust에 있음 (부분 포함) | 2,709 | `ids.py`(완료), `model.py`·`human/protocol.py`·`mergeq.py`·`human/client.py`(아래 참고) |
| 팀 B 화면이 대신함 (`b3`) | 4,238 | `cli/home.py`, `cli/setup.py`, `human/render.py`, `human/wordtable.py` 등 |
| 개발 도구 (`xtask`) | 6,666 | `dev/`(P0 적합성·유료 시험 도구). 6절 질문 2 |
| P1b·P1c로 미룸 | 1,068 | `mcp/`, `runners/remote.py` |

위 표에서 '이미 Rust에 있음' 2,709줄 가운데 그때 온전히 끝난 것은 `ids.py`(62줄)뿐이었다. 나머지는 일부만 옮겨져 있었고, 아래 몫은 그 뒤에 옮겼다.

- `mergeq.py`(1,233줄): 2단계 커밋·복구 상태 기계(`Commit`, `Settle`)만 `orch-mergeq`에 있었다. 후보 조립(`build_candidate`, `build_e2e_candidate`), 재사용 판정, 충돌 예측, 큐 정렬, `e2e_gate`, `merge_blockers`는 `orch-engine`의 `mergeq`에 있다.
- `model.py`(412줄): 공유 열거형만 `orch-contract`에 있었다. 카드 같은 엔진 내부 도메인 타입은 `orch-engine`의 `model`과 그 타입을 쓰는 모듈에 둔다.
- `human/protocol.py`(668줄)와 `human/client.py`(334줄): v5 계약 페이로드와 `EngineClient` trait만 Rust에 있었다. 소켓 서버와 줄 프레이밍은 `orch-engine`의 `human/`에, 소켓 클라이언트는 `orch-client`에 있다.

Python 참조에서 팀 A가 옮길 몫은 약 5만 3천 줄이다(2026-12-09 격리 결정으로 줄어드는 몫 포함: R2 Docker 검사 자리 `manager/r2places.py` 1,183줄은 로컬 검사 실행기로 바뀌고, `runners/docker.py` 659줄은 대회용 채점만 남으며, 확인 코드 `human/identity.py` 321줄은 `ConfirmChallenge` Enter 확인으로 작아진다).

이에 더해 첫 Rust 판 결합 지점 2에는 **Python 참조가 없는 v5 신규 엔진 기능**이 들어간다([DESIGN.md](../../DESIGN.md) §28.2 확장, §28.3 신규 모듈, §32.1 DB V4 이전): `uxview`, `runners/local`, `envcache`, `quota`, `phase0/`(화면 0~3 백엔드), `skills/`, `parser_model`·`estimate`·`activity`, `landing`·`briefing`·`doctor`, `platform/`, 그리고 품질 전략(`playbooks`, `seed/guardrails`, `proof/`, `checks/{smoke,metric,artifact,gate_weakening,ratchet,deslop}`, `oneway`, `featuremap`, `lessons`, 전제 재점검, arena). 아래 2절에서 참조 이식(S5a)과 v5 백엔드(S5b)를 나눠 다룬다.

## 2. 순서: 결합 지점에 맞춘 조각

[CONTRIBUTING.md](../../CONTRIBUTING.md) '첫 Rust 판 순서와 결합 지점'의 세 지점에 맞춰 자른다. S0a~S5a와 S5b 2-alpha는 끝났고, 남은 것은 2-beta와 S6이다. 끝난 조각의 글은 그때의 계획이라, 적힌 모듈 이름이 지금 파일 이름과 다를 수 있다. S4 목록 가운데 `launchd`와 플랫폼 경계, CLI 따라가기(`cliver`의 `follow_up`), `envbuild`·`envcache`는 옮기지 않았다. 공유·계약 파일(`Cargo.toml`, `Cargo.lock`, `orch-harness`, `orch-store/migrations/`, `orch-client`, `crates/orch/src/`)은 레인 규칙대로 `c/` 브랜치에서 고치고, `a2` 브랜치와 섞지 않는다.

**S0a. 엔진 쪽 외부 의존성과 DB V1~V3 이전 (`c/`, `infra` + `contract`).** `c/rust-workspace`가 크레이트 사이 의존을 미리 적어 둔 것처럼, 엔진 쪽 크레이트가 쓸 외부 크레이트(5절)를 한 번에 선언해 `a2` 브랜치에서 `Cargo.lock`이 바뀌지 않게 한다. 같은 PR(또는 별도 작은 `c/` PR)로 `store/db.py`의 V1~V3 DDL을 `crates/orch-store/migrations/`에 그대로 옮긴다(DESIGN §32.1에서 열어 둔 선택지 중 기존 P1a DB 호환과 Python `migrate()` 비교 시험이 가능한 V1~V3 이식을 택한다). 계약 파일 변경이라 `crates/orch-contract/changes/`에 변경 메모가 붙는다. V4(§32.1)는 그 표를 쓰는 S5b 직전에 따로 낸다.

**S0b. `orch-harness` 계약: 정규화 이벤트, 어댑터 trait, 하네스 등록표 (`c/`, `contract`, 팀 B 합의).** `types.py`의 정규화 이벤트(`Init`, `Text`, `ToolUse`, `ToolResult`, `RateLimit`, `ApiRetry`, `Result`, `Compaction`, `Error`, `Unknown`, `ErrorKind`, `RateStatus`, `Problem`, `Usage`, `McpServer`)와 함께 `adapters/base.py`·등록표의 `WorkerAdapter` trait, `LaunchSpec`, `Launch`, `Capability`, `Detection`, 하네스 등록표를 `orch-harness`로 옮긴다([RUST_ARCHITECTURE.md](../../docs/RUST_ARCHITECTURE.md) 3절). `orch-adapter-codex`를 만드는 팀 B가 같은 trait을 구현하므로 S4 전에 `c/`로 확정한다. [RUST_ARCHITECTURE.md](../../docs/RUST_ARCHITECTURE.md) 5절 그래프에는 `orch-harness -> orch-contract` 간선이 없고 `xtask check-deps`가 이를 막으므로, `orch-harness`는 원시 이벤트·오류 종류(`ErrorKind`, `RateStatus`)만 두고 `orch_contract::Outcome`에 의존하지 않는다. 이벤트에서 `Outcome`을 고르는 `classify`는 양쪽을 모두 의존하는 `orch-engine`에 둔다.

**S1. `orch-store` (`a2`).** DB 열기(WAL, `busy_timeout`, `synchronous = FULL`, 파일 0600, 읽기 전용 `query_only`), 이전 적용, 결합 지점 1에 필요한 읽기 질의(목표·카드·시도·이벤트·정지·보류)부터 옮긴다. `xtask check-deps`가 `orch-store -> orch-contract` 의존을 막으므로, `orch-store`는 자체 행 구조체와 원시 타입을 돌려주고 계약 타입 변환은 `orch-engine`과 `orch-client`가 맡는다. 관리 루프가 쓰는 쓰기 질의와 V4 표 DAO는 S5a·S5b에서 그 기능과 함께 옮긴다.

**S2a. 결합 지점 1 — 엔진 서버와 `uxview` (`a2`).** 관리 프로그램 시동(잠금 파일 `flock`, 심장 박동 파일, DB), 사람용 소켓 서버(줄 프레이밍, `MAX_MESSAGE_BYTES`, `ux_hello`, `ux_subscribe`, `ux_lease`, `ux_query`와 `stop`·`pause` 정지 계열 액션 먼저), 피어 검사(`peercheck.py`), `Snapshot`·`UxEvent` 생성기(`uxview`, 참조 없음). V4가 들어오기 전까지 v5 전용 스냅숏 칸(`quota`, `phase0`, `verify_share` 등)은 계약에 맞는 안전한 기본값·빈 목록으로 채우고, V4 이후 S5b에서 실데이터로 갈아끼운다.

**S2b. 결합 지점 1 — 소켓 클라이언트와 `orch status`·`stop` 경로 (`c/`, `infra`, 팀 B 합의) + 결합 시험 (`a2`).** `crates/orch-client/**`와 `crates/orch/src/**`는 `infra` 레인이라 `c/` PR로 올린다: `orch-client`의 유닉스 소켓 `EngineClient` 구현(`ux_subscribe`·`ux_lease` 전송을 소켓 구현 내부에서 돌릴지 trait을 넓힐지는 팀 B `EngineLink`와 맞춤)과 관리 프로그램이 꺼졌을 때의 `orch-store` 읽기 전용 `status` 경로, `crates/orch/src/main.rs`의 `orch status`·`orch stop`·숨은 관리 프로그램 서브명령 배선, 그리고 DESIGN §29 경계 시험 2(PTY에서 `orch stop`·`orch status --json`이 터미널 raw 모드와 TUI·엔진 초기화를 건드리지 않는지 확인). 이어서 `a2`에 결합 시험 `crates/orch/tests/coupling_status.rs`를 넣어 결합 지점 1을 닫는다.

**S3. 입출력 없는 판단 묶음 (`a2`).** Python에서도 이미 순수 함수인 것들을 1:1로 옮기고 Python 비교 시험(7절)을 붙인다: `problem_codes`, `classify`(`orch_harness` 이벤트 → `orch_contract::Outcome`), `redact`, `sizing`, `admission`(덜어내기 대상 고르기 포함), `router` 선택, `acceptance` 순수 검증·해시 비교, `checks/junit`, `checks/criteria`, `protected`, `handoff`(작업자 지시문), `cards`(카드 검사), 그리고 `mergeq.py`에 남은 순수 판단(재사용 판정, 충돌 예측, 큐 정렬, 병합 차단 조건).

**S4. 입출력 셸과 어댑터 (`a2`).** `gitops`(후보 조립과 `acceptance`의 git 쓰기 포함), `proc`·`session`·`watchdog`·`selfdeadline`, `measure/`(mac, linux, record), `launchd`와 플랫폼 경계(`platform/{daemon,notify,secrets}`, §27.11), `cliver`·`agyhome`·`homelock`·`settings_watch`, claude·agy 어댑터(S0b의 `orch-harness` trait 구현, 녹화 fixture로 시험), 로컬 검사 실행기(`runners/local`, 새로 만듦), `envbuild`·`envcache`. [CONTRIBUTING.md](../../CONTRIBUTING.md) 결합 지점 3 규칙대로 어댑터 이식 전에 팀 B의 Python 판 실제 CLI 첫 실행 기록(결정 기록 4절 4번)을 확인해 반영한다.

**S5a. P1a 관리 루프 조립 (`a2`).** `attempt`, `pipeline`, `judge`, `manager/`(core, schedule, checking, judging, merging, ops, recovery, repos, places, setup_checks, watch)를 3절 구조로 조립한다. 가짜 CLI(Rust)로 `tests/e2e/`의 P1a 핵심 흐름(수동 카드 접수 → 검사 → 판정 → 병합 큐 → `main` 병합)을 Rust 결합 시험으로 옮겨 통과시킨다.

**S5b. V4 스키마와 v5 화면 0~5·품질 전략 백엔드, 결합 지점 2.** Python 참조가 없는 v5 백엔드(§28.3)를 채운다: `phase0/`(intake, `folder` 질의, 역질문, `Blueprint`, Seed 커밋, 환경 준비, `Planner Lite`), `quota`(`quota_observations` + `derive_limit_row` + AIMD), `skills/`, `parser_model`·`estimate`·`activity`, `ConfirmChallenge`와 `ux_act`·`ux_query` 나머지 핸들러, `landing`·`briefing`·`doctor`, 품질 전략(`playbooks`, `seed/guardrails`, `proof/`, `checks/{smoke,metric,artifact,gate_weakening,ratchet,deslop}`, `oneway`, `featuremap`, `lessons`, 전제 재점검, arena, `hillclimb` `NegativeResult`). 2026-12-16 결정([결정 기록](../../docs/DECISIONS_2026-12-09.md) 7절)으로 2-alpha와 2-beta 두 단계로 나눈다. 시나리오별 경계는 결정 기록 7절 4번 표에 있다.

- **V4 이전 (끝남).** DDL은 #149가 `crates/orch-store/migrations/`에 넣었고, 이전을 켜는 일은 #251(`c/db-v4-wire`)이 했다. 스키마 3 DB를 처음 4로 올릴 때 경고하고, WAL까지 든 한 시점 백업을 먼저 만든다. 백업이 실패하면 업그레이드도 관리 프로그램 시작도 하지 않고 스키마 3으로 둔다(결정 기록 7절 5번).
- **2-alpha (팀 A, a2. 공유 파일이 섞이면 `c/`).** MVP에 꼭 필요한 것만 넣는다. 가짜 CLI 목표 하나가 화면 0부터 역질문, 설계안, 준비, 계획, 작업·검사·판정·병합, M1 미리 보기를 지나 화면 5(브리핑, 착지)까지 간다. 들어가는 것:
  - `phase0/` 전체(화면 0~3). 플레이북은 `feature`·`prototype`·`bugfix` 틀과 신호로 고르는 자동 선택만 넣는다.
  - 가벼운 `quota`(관측 기록과 `derive_limit_row`), `activity`, 2-alpha 화면이 쓰는 `ux_act`·`ux_query`와 `ConfirmChallenge`.
  - CLI 구동 증거, 증거 묶음과 그 게이트(CLI 스모크, CLI 형태 M1 미리 보기), 완료 브리핑.
  - `landing`(착지와 되돌리기. 병합 큐에 되돌림 종류를 더한다)과 `doctor`.
  - 정책 파이프라인(control 폴더 틀과 기본 루브릭, 정책 스냅숏 기록).
  - 기본 복구(포그라운드 임대를 잃었을 때 멈춤, 복구 배너, `recovery_resume`, `exit_choice`, 복구에 필요한 최소한의 away 브리핑).
  - 설정 읽기·쓰기와 X8 약화 판정, 검증 몫의 `role_tag`·`verify_share`.

  팀 B 몫은 따로 연다. Codex 도구 이름과 화면 동사의 대응, Codex 계획 호출의 `json_schema`는 b2이고, 확인 정책의 화면 후속과 스냅숏 수락은 b3이다. 해당 엔진 PR의 'Requests to other lanes'에 적는다. 결함 목록에서 2-alpha PR이 옮기거나 고치는 모듈의 항목은 그 PR에서 함께 고친다. 합격선은 MVP 핵심 흐름 시나리오(화면 0~5, 착지·되돌리기·복구·설정·doctor·CLI 증거)를 실제 엔진에 붙인 결합 시험이 `main`에서 통과하는 것이다. 2-alpha 엔진 PR이 모두 `main`에 들어가고, 이 결합 시험이 통과하고, 열린 팀 A 엔진 브랜치가 없으면 #94를 병합한다.
- **2-beta (#94 뒤 팀 B, b4).** 나머지 U49~U57 품질 백엔드다. 나머지 플레이북과 수동 선택, `seed/guardrails`와 래칫, artifact 검사, 웹 증거(HTTP 증거와 로컬 지표 채점은 들어왔다), `gate_weakening`, `deslop`, `oneway`, `featuremap`, `lessons`와 규칙 발동 기록, 전제 재점검, arena, `hillclimb`가 여기에 든다. 남은 운영 백엔드도 함께 간다. 전체 away·morning 브리핑, 데몬 승격과 알림, 비밀값 쓰기와 `cred_connect`, 피드백(패키지 요청과 envcache는 들어왔다), `parser_model`과 라우터 선택, 스킬 매처, quota AIMD·예약·예측, `autocomplete`, CLI 따라가기가 그것이다. 합격선은 공식 Mock 시나리오 73개(2026-12-16 `main` 기준) 전부가 실제 엔진 결합 시험으로 통과하는 것이다. U49~U57 가운데 v1.1로 빼는 항목이 생기면 이 합격선을 함께 고친다. 결함 목록의 남은 항목도 b4가 처리한다. `deslop`에서는 판정자에게 주는 주석 비율(`judging.rs`)과 루브릭의 이름 붙은 항목이 이미 들어왔고, 가짜 테스트 거부(X34)도 `execution.rs`의 `tests_on_base`가 한다.

결합 시험(`crates/orch/tests/coupling*.rs`, DESIGN §29 경계 시험 3)은 `crates/orch-mock/scenarios/`를 실제 엔진과 가짜 CLI에 재생한다. 2-alpha 동안 결합 시험과 공식 Mock 시나리오는 팀 A가 맡는다. 화면 렌더링 단언과 스냅숏은 팀 B의 b3 시험에 둔다. 새 시나리오나 단언이 필요하면 팀 B가 'Requests to other lanes'에 적고 팀 A가 넣는다. [CONTRIBUTING.md](../../CONTRIBUTING.md)의 결합 지점 2(가짜 CLI로 목표 하나가 화면 0부터 화면 5까지)는 2-alpha 결합 시험이 보여 주고, 공식 시나리오 전부의 재생은 2-beta 합격선이다.

**S6. 결합 지점 3, 실제 CLI.** 유료 시험은 사람이 자기 계정으로 돌린다. 이것이 끝나면 Python 판을 지우는 PR을 따로 낸다([RUST_ARCHITECTURE.md](../../docs/RUST_ARCHITECTURE.md) 7절).

## 3. 리팩터링: 동작은 그대로, 구조만 바꾼다

참조 기능이 있는 부분은 Python이 동작의 정답지다. 아래는 구조를 바꾸는 것이고, 바꾼 뒤에도 같은 입력에 같은 결과가 나와야 한다(7절 비교 시험).

**R1. 믹스인 7개짜리 한 객체를 하위 시스템으로 나눈다.** Python의 `Manager`는 `ScheduleMixin`, `CheckMixin`, `JudgeMixin`, `MergeMixin`, `OpsMixin`, `RecoveryMixin`, `SetupChecksMixin`을 한데 물려받아 `manager/` 아래 1만 1천여 줄이 `self` 하나로 모든 상태를 나눠 쓴다. 어느 단계든 어느 필드든 건드릴 수 있어서 단계 사이의 결합이 코드에 드러나지 않는다. Rust에서는 `Engine`이 하위 시스템 구조체(카드 배치, 검사, 판정, 병합, 측정, CLI 따라가기 등)를 갖고, 각 단계 함수는 자기가 쓰는 필드만 빌려 받는다. 경계는 빌림 검사기가 지킨다. `tick()`의 단계 순서와 "한 단계가 실패해도 나머지 단계는 돈다"는 규칙(`manager/core.py`의 `tick` 설명)은 그대로 둔다.

지금 판: 오래 사는 상태는 `Resident`가 하위 구조체(`Places`, `Planning`, `Proofs`, `Live`, `Setup`)와 `Pool`로 나눠 갖고, 걸음마다 짧게 사는 `Engine`을 만들어 필요한 것만 빌려준다. 하지만 `Engine` 안에서는 배정·판정·병합 단계가 아직 한 구조체의 메서드(`attempt.rs`, `judging.rs`, `merging.rs` 등의 `impl Engine`)라 서로의 필드를 볼 수 있다. 단계별로 나누는 일은 남아 있다.

**R2. 판단은 입출력 없는 코어로, 실행은 셸로.** `orch-mergeq`가 이미 보인 방식이다. 관찰한 사실과 지금 시각을 넣으면 남길 기록과 할 일을 돌려주는 함수로 판단을 뗀다. 판단이 빽빽한 곳에만 쓴다: 결과 분류, 입장 심사와 덜어내기, 라우터 선택과 대체, 다음 카드 고르기, 재시작 복구, 판정 배치, CLI 따라가기·되돌리기, 감시 규칙. 그러면 스레드·git·프로세스 없이 결정적으로 시험하고, 같은 사실을 Python에 넣어 비교하고, 순서가 문제 되는 곳(복구 × 덜어내기 × 정지)에는 `orch-mergeq-model` 같은 전수 탐색을 붙일 수 있다. 출력 해석이나 git 호출처럼 입출력이 본업인 코드는 그냥 둔다.

**R3. 작업 스레드가 보내는 것은 클로저가 아니라 타입 있는 메시지.** Python은 작업 스레드가 `post(callback)`으로 메인 스레드에서 돌 클로저를 보낸다. Rust에서는 `enum Inbox { AttemptEnded, JudgeEnded, CheckEnded, CliFollow, AgyLogin, Human { request, reply } … }`를 `std::sync::mpsc`로 보낸다. DB를 쓰는 것은 여전히 메인 스레드 하나다(§2.2). 메인 루프는 `recv_timeout(tick_s)`로 기다려 새 메시지가 오면 1초를 기다리지 않고 곧바로 깨어나며, 오래 걸리는 I/O(git, 하위 프로세스, 모델 호출)는 절대 메인 스레드에서 직접 돌리지 않고 작업 스레드로 넘긴다. 그래야 `orch stop` 요청이 느린 `tick()` 뒤에 밀리지 않는다(§31 I3). 받은 메시지와 시계만 있으면 한 세션을 그대로 다시 돌릴 수 있어, 나중에 기록·재생 디버깅을 붙일 자리가 생긴다.

지금 판(S5b 2-alpha α09, `human::handler`): 사람용 소켓의 `snapshot` 질의와 구독은 소켓 스레드가 답한다. 관리 프로그램 스레드가 걸음마다 올려 두는 `Board`(O4의 이벤트 피드와 화면 임대 하나)를 읽을 뿐 DB에는 손대지 않는다. 액션은 `Inbox::Human`으로 관리 프로그램 스레드에 넘기고 답을 4초(`HUMAN_TIMEOUT_S`), 정지는 2초(`STOP_ANSWER_S`)까지 기다린다. 그동안 시작하지 못한 액션은 거둬들이고 `busy`로 답하므로, 다시 보내도 두 번 돌지 않는다. 이미 시작한 액션은 끝까지 기다린다. 전체 정지는 소켓 스레드가 정지 요청 파일부터 남기고 넘긴다. 돌고 있는 작업자와 검증기가 그 파일을 곧바로 보고, 관리 프로그램이 제때 답하지 못해도 `accepted`로 답한다(참조의 `_stop_off_main`). 관리 프로그램 스레드는 걸음 시작과 걸음 사이(`Resident::wait`)에 받은 액션을 처리한다. 로컬 검사(`checks.run`), 병합 재검사, 검증기 호출(`try_judge`)은 보조 스레드에서 돌리고, 그동안 관리 프로그램 스레드는 같은 연결로 액션을 처리한다(`ports::aside`, `Pump`). 그래서 DB를 쓰는 스레드는 여전히 하나다. 위 `Inbox`의 작업 결과 메시지(`AttemptEnded` 등)는 아직 없고, 작업자 완료는 지금처럼 `Pool::try_join`으로 걷는다. 시도를 걷고 병합하는 git 호출은 아직 관리 프로그램 스레드에서 돈다. 소켓은 실행 파일(`crates/orch/src/main.rs`)이 열고(`Resident::serve_humans_with_board`) 걸음 사이에 `wait`를 부른다. 확인 모달을 거치는 첫 액션은 `control_apply`다(§27.4, §27.5). 관리 프로그램 스레드의 `ConfirmGate`가 사람 전용 challenge를 담아 `needs_confirm`으로 답하고, 같은 challenge의 `confirm`이 오면 그때 control 폴더의 계획을 적용한다. 그사이 파일이 바뀌었으면 `conflict`다. control 폴더를 받은 `Board`(`Board::reading`)는 피드를 올릴 때마다 폴더를 다시 읽어, 무언가 바꾸는 계획만 `control_apply:all` 행으로 보인다. 모드 값은 마지막으로 적용된 `policy.toml`을 따르고(§32.2, `[ui] locale = "auto"`는 관리자가 받은 `LANG`, 적용 전에도 언어는 이 규칙), 폴더에만 있는 변경은 행에만 보인다. 준비 검사·기준 시험·완료 검사 도중 적용이 있었으면 상주 관리자는 먼저 읽은 정책으로 작업자도 검증기도 시작하지 않고, 그 정책으로 낸 검사 결과도 기록하지 않는다. 다음 걸음에 같은 시도를 새 정책으로 다시 검사한다. 저장소 무결성 확인은 그대로다. 폴더가 없으면 `control_apply`는 `refused`다. 실행 파일은 설정 경로(`$ORCH_CONFIG_HOME`, 없으면 `~/.config/agent-orchestrator`)의 `control`을 넘긴다.

**R4. 주입하던 함수는 trait으로.** Python은 `footprint`, `peer_check`, `awake`, `identity`, 시계를 호출 가능한 값으로 넣는다. Rust에서는 `manager/ports.rs`의 `Clock`, `Worker`, `Checker`, `Judge`, `LiveJudge`, `Pump`와 `Pool`(`resident.rs`), `Planner`(`planning.rs`), `Adapter`(`cli.rs`) trait을 쓴다. 측정은 trait 대신 함수 하나(`FnMut() -> Option<Point>`, 맥이나 Linux 한 점)로 넣는다. git은 trait이 아니라 구체 타입 `gitops::Git`이고, 시험도 임시 저장소에서 진짜 `git`을 부른다. 계약의 플랫폼 trait(§27.11)은 아직 구현이 없다. 진짜 `claude`·`codex`·`agy`는 시험에서 부르지 않는다.

**R5. 엔진은 한국어 문장을 만들지 않는다.** Python 엔진은 `text_ko`, `MSG_LOCKED`, "메모리 압박으로 덜어냄" 같은 화면 문장을 직접 만든다. v5 계약에서 엔진은 문구 키와 인자(`MessageRef`, `DisplayText`)만 보내고 글은 TUI가 로케일로 만든다. 엔진 로그는 영어다. "엔진 소스에 한글 리터럴 없음"은 사람이 기억할 규칙이 아니라 검사로 둔다(DESIGN §0): 엔진 쪽 크레이트(`orch-engine`, `orch-store`, `orch-adapter-claude`, `orch-adapter-agy`, `orch-client`)의 비테스트 `src/` 코드(`#[cfg(test)]` 모듈 제외)에 한글 문자열 리터럴이 있으면 실패하는 시험을 S2에 넣는다(한글 경로 NFC/NFD나 `DisplayText` 시험 픽스처는 `tests/`나 `#[cfg(test)]`에 둔다. V3 DDL의 `notices.text_ko` 열 이름은 기존 DB 호환으로만 남기고 Rust 엔진은 쓰지 않는다).

**R6. 에러와 DB 트랜잭션.** Python은 단계마다 `Exception`을 넓게 잡는다. Rust에서는 하위 시스템마다 에러 열거형을 두고 단계 함수가 `Result`를 돌려준다. DB 쓰기는 Python `store/db.py`의 `BEGIN IMMEDIATE` 규칙을 그대로 지켜 `TransactionBehavior::Immediate`로 열고(기본 `DEFERRED`는 읽기→쓰기 승격 때 `SQLITE_BUSY` 위험이 있다), 쓰기 DAO 함수는 `&Transaction`을 받아 호출자가 트랜잭션 경계를 명시적으로 잡는다. `Transaction`이 커밋 없이 버려지면 자동으로 되돌아가며, 중첩이 필요하면 `savepoint`를 쓴다. 작업 스레드의 panic은 스레드 경계에서 받아 Python의 "manager thread failed" 로그와 같이 남긴다.

**R7. 정규식에서 lookaround와 역참조를 걷어낸다.** lookaround(`(?<!...)`, `(?!...)`, `(?=...)`, `(?<=...)`)나 역참조(`(?P=app)`)를 쓰는 곳은 `redact.py`와 `peercheck.py`뿐 아니라 `adapters/base.py`(`UPGRADE_REQUIRED_RE`, `_FLAG_RE`), `adapters/agy.py`, `checks/static.py`, `judge.py`, `sizing.py`(나중에 `xtask`로 옮길 `dev/checks.py` 포함)에도 있다. Rust `regex`는 선형 시간을 보장하는 대신 둘 다 지원하지 않는다. 앞뒤 경계는 일치한 자리의 앞뒤 바이트·문자를 코드로 확인하고, `peercheck.py`의 역참조는 경로를 조각으로 나눠 비교한다. `redact`는 `RegexSet`으로 한 번 훑어 아무것도 걸리지 않은 평문 로그를 곧바로 넘기는 사전 필터로 쓰고, 걸린 패턴만 개별 `Regex`로 돌려 위치·캡처 그룹(`group=1`)·겹침 우선순위(`rank`)·엔트로피(`needs_random`)를 계산한다. 믿을 수 없는 작업자 글을 선형 시간 엔진으로 읽으므로 되돌이 폭주(catastrophic backtracking) 위험도 함께 없어진다. 비교 시험은 기존 시험 사례를 그대로 쓴다.

**R8. 설정 검증.** `control/schema.py`(877줄)는 `tomllib`이 준 사전을 손으로 검사하며, 트리 어디에든 숨어 있는 고정 동시 개수 키(`is_concurrency_key`, §14 P1a)와 비밀값(`_secret_scan`)을 잡고, 모든 오류를 한 번에 모아 돌려준다. Rust에서 `#[serde(deny_unknown_fields)]`로 바로 디코드하면 첫 오류에서 멈추고 금지된 동시 개수 키가 일반 "모르는 키" 오류로 묻힌다. 그래서 먼저 `toml::Table`로 읽어 금지 키 순회·비밀값 검사(필요 시 알 수 없는 키 수집)를 먼저 돌린 뒤, 구조체 디코드와 값 사이 교차 검증을 수행해 모든 오류를 문제 코드와 문구 키로 모은다.

**R9. 옮기지 않는 것.** 2026-12-09 격리 결정으로 없앤 것(Claude 작업자 샌드박스 설정, 빈 `CLAUDE_CONFIG_DIR`, 확인 코드와 시도 횟수, R2 Docker 검사, 키 유출 자동 대응, 원격 작업자 계정 분리), 팀 B 화면이 대신하는 Python 화면 코드, P1b의 `mcp/`. 옮기다가 이 코드에만 쓰이는 분기를 만나면 옮기지 않고 PR 본문에 적는다.

## 4. 최적화: 재고 나서 바꾼다

원칙은 셋이다. 먼저 재고 바꾼다. 동작은 Python과 같게 둔다. 숫자 없이 들어오는 최적화는 없다: PR 본문에 전후 숫자와 잰 방법을 적는다.

오늘 잰 기준값(이 맥, Python 3.14.8, `.venv`): `orch status`·`stop`이 지나는 `orch.cli.commands`를 import하는 데 누적 108ms(`-X importtime`), 실행 시간 최소 0.12초가 든다. 이 경로가 `human.server`, `launchd`, `owner_names`까지 끌어온다. `orch.manager.core` import는 0.17초다. 맨 인터프리터 시동은 0.01초다.

**O1. `orch status`·`orch stop` 시동.** Rust 실행 파일에서 이 경로는 `orch-client`만 부른다([RUST_ARCHITECTURE.md](../../docs/RUST_ARCHITECTURE.md) 4절, S2b). 목표는 관리 프로그램이 떠 있을 때 20회 실행 중앙값 20ms 미만이다.

**O2. 맥 측정 샘플에서 프로세스를 띄우지 않는다.** Python은 샘플마다 `/usr/bin/vm_stat`, `/usr/sbin/sysctl`, 그리고 `user_procs`·`docker_vm_processes`·`tree_footprint` 자손 탐색을 위해 `/bin/ps`를 띄워 글을 해석한다(작업별 메모리는 이미 `ctypes`로 `proc_pid_rusage`를 부른다). Rust에서는 `host_statistics64`, `sysctlbyname`, `proc_pid_rusage`에 더해 프로세스 목록·부모-자식 관계도 `proc_listallpids` + `proc_pidinfo(PROC_PIDTBSDINFO)`(또는 `sysctl` `KERN_PROC_ALL`)로 직접 읽어 프로세스 생성을 0개로 만든다(모든 `unsafe`는 `sys` 모듈 하나에 가둔다). 메모리 압박을 재려고 프로세스를 띄우면 그 자체가 재는 값을 흔든다. 글 해석기는 녹화한 출력으로 계산 결과(여유, 속도)를 비교하는 시험에만 남긴다. Linux는 지금처럼 `/proc`와 cgroup 파일을 읽는다. 재는 것: 샘플 한 번의 지연 p50·p99, 대기 상태 한 시간의 CPU 시간.

지금 판(2026-12-20, `manager/sample.rs`): 관리 프로그램이 쓰는 맥 샘플(`ps`를 끈 `sample_mac`)은 이제 프로세스를 띄우지 않는다. `vm_stat`·`sysctl`이 찍던 값을 `host_statistics64`와 `sysctlbyname`으로 바로 읽고, 쪽 크기는 `vm_stat`과 같이 `vm_kernel_page_size`를 쓴다. `unsafe`는 `host::sys`에만 있다. 글 해석기는 시험에만 남아 녹화한 출력과 비교하고, 맥에서는 같은 순간을 두 길로 읽어 값이 맞는지, 프로세스를 만들 수 없게 한 자식(`ulimit -u 0`)에서도 샘플이 나오는지 확인한다. 이 맥에서 release로 200회 잰 샘플 한 번의 지연은 p50 15ms에서 9~20µs로, p99 18~45ms에서 10~27µs로 줄었다. 다만 커널은 플랫폼 바이너리가 아닌 프로세스들의 `host_statistics64`를 합쳐서 1초에 2~10번까지만 새로 읽고, 그 뒤로는 마지막 결과(최대 1초 전)를 돌려준다(xnu `rate_limit_host_statistics`). 플랫폼 바이너리인 `vm_stat`은 이 제한을 받지 않는다. 관리 프로그램은 샘플이 나오는 동안 `MAC_PERIOD_S`(2초)에 한 번만 재므로(`Places::sample`) 자기 호출로는 이 제한에 걸리지 않고, 다른 프로세스 탓에 받는 최대 1초 전 값도 이미 받아들인 2초 주기 안이다. 프로세스 목록(`user_procs`·`docker_vm_processes`·`tree_footprint`)은 이 샘플에서 꺼져 있어 아직 옮기지 않았다.

**O3. 틱마다 DB를 묻지 않는다.** Python 루프는 `tick_s` 1초마다(일이 생기면 더 일찍) 돌고, 단계들이 매번 DB를 질의한다. 심장 박동이 낡았다고 보는 기준은 180초(`manager/watch.py`의 `STALE_S`)이지만, 정지 파일 확인·15초 임대 만료·카운트다운·`derive_limit_row`의 시간 경과 전이(정확 → 하한 → 모름) 같은 바깥·시간 입력을 틱에서 보므로 1초 주기는 그대로 둔다. 줄일 것은 틱 한 번의 비용이다. DB를 쓰는 것이 관리 프로그램 하나뿐이라 엔진은 모든 변경을 안다. 그래서 목표·카드·시도·보류의 메모리 투영을 들고, 쓸 때는 DB에 먼저 커밋한 뒤 투영을 고친다. 틱 안의 읽기는 투영에서 하고, 재시작하면 투영은 DB에서 다시 만든다. 투영이 DB와 어긋나지 않는지는 시험에서 "DB에서 다시 만든 투영 == 메모리 투영"으로 확인한다. 재는 것: 대기 상태와 작업 N개일 때 틱 한 번의 시간, 틱당 SQL 문 수.

**O4. 스냅숏과 이벤트는 쓰는 자리에서 낸다.** `Snapshot`은 O3의 투영에서 만들고, `UxEvent`는 DB에 쓰는 같은 트랜잭션 커밋 직후에 낸다(시간 경과로 바뀌는 `limit_upsert`·`countdown`·임대 만료 이벤트도 틱에서 낸다). 그래서 `seq`는 커밋 순서와 같게 오르고, DB를 주기적으로 비교해 변화를 찾지 않는다. 최근 1,000개 이벤트를 링 버퍼에 두고 넘치면 `resync_required`를 보낸다(§27.6). 구독자는 메모리 큐에서 이벤트를 받고, 5초마다 오는 `ux_lease`는 DB를 건드리지 않는다. 이벤트 누락 여부는 §27.6의 리듀서 일치 시험("스냅숏 N + 그 뒤 이벤트 = 새로 받은 스냅숏")으로 막는다.

지금 판(S5b 2-alpha α08b, `uxview::Feed`): 쓰기 한 번마다가 아니라 관리 프로그램의 한 걸음(틱, 카드 파일, 사람의 액션)이 끝날 때마다 `refresh`가 지난 스냅숏과 새 스냅숏의 차이를 이벤트로 낸다. 이 연결의 새 쓰기(`Connection::total_changes`)도, 다른 연결의 커밋(`PRAGMA data_version`)도 없고 관리 프로그램의 사실과 날짜가 같으면 표를 읽지 않고 끝난다. 새 스냅숏은 아직 DB에서 만들고(O3의 메모리 투영은 아직 없음), 낸 이벤트를 계약의 리듀서로 지난 스냅숏에 적용해 새 스냅숏과 같은지 매번 확인한 뒤 보낸다. 같지 않거나 이벤트로 나를 수 없는 변화(목표가 빠짐 등)면 `resync_required` 하나를 보낸다. 투영이 생기면 `refresh` 안에서 DB 읽기만 바꾼다.

**O5. git 호출 수를 먼저 센다.** git은 계속 CLI로 부른다. `gitops.py`는 의도적으로 사람의 시스템·전역 설정과 훅을 끈 채(`GIT_CONFIG_NOSYSTEM=1`, `core.hooksPath=/dev/null`, `fsmonitor=false`) plumbing 명령만 실행하며, `merge-tree --write-tree`·`patch-id --verbatim`·`update-ref` CAS·`fast-import`·reftable 등 git 2.38+ 동작과 `orch-mergeq-model`이 검증한 CAS 의미를 그대로 지키려면 `git` CLI를 유지하는 편이 안전하다. libgit2나 gix를 들이면 큰 의존성과 함께 모델이 보지 않는 두 번째 ref·잠금·병합 구현이 생긴다. Python은 이미 `cat-file --batch`/`--batch-check`와 일부 `update-ref --stdin`을 쓰지만 `cat-file -e`/`-s`와 단발 `update-ref`가 남아 있으므로, 시도 한 번·병합 한 번의 호출 수를 먼저 센 뒤에 줄인다. 단, `orch-mergeq`의 단일 ref CAS `update-ref`는 `Swapped`/`Lost`/`Failed` 판정 의미를 흐리지 않게 배치 트랜잭션과 섞지 않는다. 정본 저장소의 git과 사람 저장소의 착지·폴더 확인은 거의 다 `gitops::Git`의 `run`과 `stream`을 지난다. 이 둘을 거치지 않고 git을 따로 띄우는 파일이 두 개 있어, 호출을 세거나 구현을 바꿀 때 함께 봐야 한다. `diff.rs`는 화면에 보일 변경 내용을 읽는다. `manager/undo.rs`는 되돌리기를 할 때 임시 폴더와 정본 저장소에서 git을 돌리고, 그때 정본 `main`을 옮기는 CAS `update-ref`까지 직접 한다.

첫 측정(2026-12-12, git 2.43, Python 3.13): `crates/orch-engine/tests/measure/git_calls.py`로 `tests/test_manager_flow.py`의 두 시험을 재면 카드 둘인 목표가 git 391번, 카드 다섯인 목표가 896번(세 번 재어 894~896)이다. 둘의 차이를 3으로 나눈 약 167번이 첫 시도에 통과하는 카드 하나의 몫이다. 가장 큰 덩어리는 `rev-parse`(896번 중 374번)이고, 그중 328번은 40자 객체 id 28개에 `^{tree}`·`^{commit}`을 거듭 묻는 호출이다. 객체 id가 가리키는 트리는 바뀌지 않으므로 `Canonical` 하나 안에서 이 답을 기억하면 약 3분의 1이 준다(`reclaim`이 객체를 지울 수 있으니 그 뒤에는 기억을 비운다). 다음은 `cat-file -s`(37번)와 단발 `cat-file blob`(39번)을 이미 있는 `--batch` 하나로 모으는 것이다.

지금 판(`gitops/canonical.rs`): `Canonical`이 객체 id가 가리키는 트리와 트리 목록을 기억하고, `reclaim` 뒤에 비운다. 여러 blob을 한꺼번에 읽는 자리(`blob_bytes`, `file_hashes`, 변경분 회수)는 `cat-file --batch` 하나를 쓴다. `blob_text`는 아직 blob 하나마다 `cat-file -s`와 `cat-file blob`을 따로 띄운다. 검사(`manager/checker.rs`, `nonexec.rs`, `pytest_collect.rs`), 판정(`judging.rs`), 병합 후보(`mergeq/candidate.rs`) 등이 파일마다 이 함수를 부르므로, 위에서 다음 차례로 꼽은 줄이기는 아직 남아 있다. Rust 판의 호출 수는 아직 세지 않았으므로 아래 표의 목표도 비어 있다.

**O6. 작업자 출력 읽기.** Python은 자식 프로세스마다 stdout·stderr·stdin 스레드 셋을 둔다. 동시 작업자가 수십 개라 Rust에서도 같은 스레드 구조로 충분하다. 다른 점은 둘이다. 줄을 읽을 때 단순 `BufRead::read_until`은 개행 없는 거대한 줄에서 메모리를 제한하지 못하므로, `Read::take(MAX_LINE_BYTES + 1)`(또는 고정 버퍼 청크 읽기)으로 한 줄 상한을 강제하고 상한을 넘긴 나머지는 다음 개행까지 버리며 잘림을 표시한다. Claude stream-json은 필요한 칸만 읽는 구조체로 해석하고 모르는 종류는 `Unknown`으로 넘기되, JSON 문자열에 이스케이프(`\n`, `\"`)가 흔하므로 텍스트 필드는 `&str` 대신 `Cow<'a, str>`(또는 `String`)을 쓴다. 작업자 수가 늘어 스레드 수가 문제로 재어지면 그때 poll 루프 하나로 바꾼다.

**O7. 상주 메모리.** Python 관리 프로그램의 대기 RSS와 작업 N개일 때 RSS를 S2 전에 재어 이 표에 적고, Rust 판을 같은 방법으로 잰다. 목표 숫자는 첫 측정 뒤에 정한다.

| 항목 | Python 기준 | Rust 목표 | 잰 방법 |
|---|---|---|---|
| O1 status 시동 | import 108ms, 실행 0.12초 이상 | 중앙값 20ms 미만 | 20회 실행 중앙값 |
| O2 측정 샘플 | 샘플마다 프로세스 2~3개 | 프로세스 0개 | 샘플 지연 p50·p99 |
| O3 틱 비용 | 미측정 | 첫 측정 뒤 | 틱 시간, 틱당 SQL 수 |
| O5 git 호출 | 첫 시도에 통과하는 카드 하나에 약 167번(시도 39, 검사 68, 판정 13, 병합 47) | 첫 측정 뒤 | 시도·병합당 git 프로세스 수(Python은 `crates/orch-engine/tests/measure/git_calls.py`) |
| O7 상주 메모리 | 미측정 | 첫 측정 뒤 | 대기·작업 N개 RSS |

## 5. 외부 의존성 (S0a의 `c/` PR로 선언)

버전은 S0a PR에서 고정한다. 비동기 런타임은 들이지 않는다. `EngineClient`가 이미 동기식이고 동시 작업자는 수십 개이며, Python도 스레드와 큐로 돌았다. 표준 라이브러리의 스레드, `mpsc`, `UnixListener`로 충분하다.

| Python 표준 라이브러리 | Rust | 쓰는 크레이트 | 이유 |
|---|---|---|---|
| `sqlite3` | `rusqlite`(`bundled`) | `orch-store` (읽기 전용 status는 `orch-client`가 `orch-store`를 거쳐 연다) | 맥과 Linux에서 같은 SQLite 판을 쓴다 |
| `json` | `serde`, `serde_json`(이미 workspace에 있음) | `orch-engine`, `orch-store`, `orch-harness`, 어댑터 | 정규화 이벤트와 내부 직렬화 |
| `tomllib` | `toml` | `orch-engine` | 설정, 크기 규칙, 보호 파일(`toml::Table` 선행 검사 포함, R8) |
| `re` | `regex` | `orch-engine`, `orch-harness`, 어댑터 | 선형 시간. lookaround·역참조는 코드로(R7) |
| `os`, `fcntl`, `signal`, `ctypes`, `termios` | `libc` | `orch-engine`, `orch-adapter-agy` (`agyhome`/`homelock`) | `flock`, 프로세스 그룹, 신호, macOS `host_statistics64`·`sysctlbyname`·`proc_pid_rusage`·`proc_listallpids`. unsafe는 크레이트마다 `sys` 모듈 하나에 가둔다 |
| `hashlib.sha256` | `sha2` | `orch-engine`, `orch-adapter-agy` | 카드·수락 테스트 고정, 환경 캐시 키, agy 홈 파일 해시 |
| `xml.etree`(JUnit), `plistlib` | `quick-xml` | `orch-engine` | 스트리밍 해석. JUnit `<!DOCTYPE`·`<!ENTITY` 거절 규칙 유지; `launchd.py` XML plist 읽기·쓰기도 같은 크레이트로 처리 |
| `unicodedata.normalize`(NFC·NFD·NFKC) | `unicode-normalization` | `orch-engine`, `orch-adapter-claude` | 작업자 글 정리(NFKC), 경로 이름 비교(NFC·NFD) |
| `tarfile` | `tar` | `orch-engine` | `git archive` 스트림 풀기(`gitops.py`)와 PAX tar 쓰기(`pipeline.py`, `runners/docker.py`) |
| `tempfile` | `tempfile` | `orch-engine`, `orch-store`(dev), 어댑터 | `detect`·`cliver`·`gitops`·`runners` 임시 폴더와 전 크레이트 시험 |
| `threading`, `queue`, `select`, `socket` | 표준 라이브러리 | `orch-engine`, `orch-client` | |
| `secrets`, `uuid`, `datetime`, `shlex`, `configparser`, `difflib` | 표준 라이브러리·작은 자체 구현 | `orch-engine`, 어댑터 | `/dev/urandom`으로 토큰·UUIDv4, RFC3339 시각 변환, POSIX 셸 분리, pytest INI, 정책 unified diff. 별도 크레이트 없이 두어 `a2`에서 `Cargo.lock`이 바뀌지 않게 한다 |
| `ast`, `tokenize` | `ruff_python_parser`·`ruff_python_ast`·`ruff_text_size` 0.0.24, `unicode-ident` | `orch-engine` | 6절 질문 1의 (가). 파이썬을 띄우지 않는다. 문법·식별자·표준 라이브러리 목록·코덱 표는 3.13에 맞춘다(`manager/python/`) |

## 6. 열린 질문

1. **대상 저장소의 Python 소스 분석.** `checks/static.py`(1,354줄)와 `acceptance.py`는 사람 저장소의 Python 파일을 `ast`·`tokenize`로 해석한다. 선택지는 셋이다. (가) crates.io의 Python 해석기 크레이트: 새 문법에서 Python과 어긋날 위험이 있다. (나) 변경된 파일에 `.py`가 있을 때만 대상 저장소의 `python3`를 `-I -S`로 한 번 띄워(파일마다 띄우지 않고 stdin 배치 처리, 시간 제한·프로세스 그룹 종료) 엔진이 싣고 다니는 작은 검사 스크립트로 `ast`·`tokenize`를 돌린다: `ast`·PEP 263 인코딩 의미가 정확히 같고, Python 판이 이미 'R2의 Python이 관리 프로그램 것보다 새로우면 해석 못 함'(`python_unparsable`)을 걱정한 문제가 줄어든다. 저장소 코드는 실행하지 않지만 `-I -S`가 빠지면 가상 환경의 `.pth`가 돌 수 있으므로 이것을 시험으로 막고, Python 저장소인데 `python3`가 없으면 통과시키지 않고 `python_unparsable`로 실패한다(§27.8 '못 돌림 ≠ 통과'). (다) tree-sitter-python: C 빌드가 붙는다. S3에서 정하며 (나)를 먼저 검토한다.
   - 2026-12-14 (나)로 정했다(PR #88). 비실행 단계는 검사마다 운영자 `python3`를 개인 복사 폴더에서 `-I -S -B -c`로 한 번 띄워 `static.scan`처럼 파일 전체를 해석하고 추가된 줄의 결과만 남긴다. 참조와 일부러 다른 점: 관리 프로그램이 아닌 운영자 Python의 문법 판과 `stdlib_module_names`를 쓴다. 색인용 다른 `.py`가 64 MiB를 넘으면 읽지 못한 것으로 본다. 로컬 Python이 없거나 Rust의 인코딩 선언 해석이 Python과 다르면 실패로 내지 않고 대기(Pending)로 둔다. 줄 규칙 실패가 이미 있어도 AST 검사를 돌려 실패 수가 참조와 같다.
   - 2026-12-14 다시 정해 (가)로 바꿨다. AGENTS.md의 '새 코드는 전부 Rust'(2026-12-09 소유자 결정)에 맞추려는 것이며, 소유자가 `ruff_python_parser`를 골랐다. 의존성 추가는 별도 `c/` PR(#130)로 올렸다. 이제 엔진은 어디서도 Python을 띄우지 않고, `manager/python_checks.py`는 지웠다. Rust 판(`manager/python/`)은 얼린 참조 `checks/static.py` 333–1186행과 `pipeline.repo_module_names`를 옮긴 것이며 한국어 메시지는 키로 바꿨다. 줄 규칙 실패가 이미 있어도 AST 검사를 돌려 실패 수가 참조와 같고, `.py` 변경도 검사가 끝까지 완료된다.
   - 참조와 일부러 다른 점:
     - 문법: ruff가 받는 3.14 문법(t-string 등)도 해석된 것으로 본다. `<>`(FLUFL)는 거절한다. 괄호 중첩은 200단, f-string 안 괄호는 199단, 들여쓰기는 99단까지 받아 CPython과 같지만, 그 밖의 깊이 한도는 CPython의 재귀 한도 대신 문법 깊이 10,000으로 어림한다.
     - 인코딩: UTF-8(BOM 포함), Latin-1, ASCII만 직접 푼다. 다른 PEP 263 선언이 있는 파일은 가로채기 파일을 포함해 모두 `python_unparsable`로 낸다. 코덱 별칭과 표준 라이브러리 모듈 이름은 CPython 3.13 표를 고정해 싣는다(`python/tables.rs`).
     - 식별자: `unicode-ident`에서 유니코드 15.1 뒤에 들어온 문자 87구간을 빼서, 모든 코드포인트에서 Python 3.13의 `str.isidentifier`와 같다(시험이 개수를 센다). `Cargo.lock`이 `unicode-ident`를 올리면 이 표를 다시 만든다.
     - 깊은 속성 사슬: 참조의 재귀 `_chain`·`_dotted`는 `RecursionError`로 죽지만 Rust는 반복문이라 끝까지 본다.
     - pytest 플러그인 모듈: 기준 시험 설정이 `-p`로 불러오는 모듈은 줄 규칙과 AST 검사 모두 가로채기 파일로 보고 제품 규칙(`tripwire`)을 걸지 않는다(PR #101). 참조의 `static.scan`은 플러그인 목록을 받지 않아 이런 파일에 `tripwire`를 내지만, `conftest.py` 같은 다른 가로채기 파일은 참조도 제품 규칙에서 뺀다. 가로채기 자체는 두 쪽 모두 `import_hijack`으로 낸다. `check_parity`의 플러그인 사례는 이 차이(`rust_drops`)만 빼고 비교한다.
   - 확인: 시험 `check_parity`(참조 `nonexec_stage`와 같은 Git 트리로 비교)에 더해, 표준 라이브러리 등 1,391개 파일을 새 제품·시험·앱 모듈·편집으로 넣은 5,564건과, 규칙을 건드리는 조각을 끼운 변이본 5,564건(참조 발견 6,801건)에서 실패 목록이 개수까지 참조와 같았다.
2. **P0 적합성·유료 시험 도구(`dev/`, 6,666줄).** CLI 동작을 보는 시험이라 언어와 상관없다. Python 판을 지울 때까지는 `orch-p0`를 그대로 쓰고, 지우는 PR 전에 `xtask`로 옮긴다([DESIGN.md](../../DESIGN.md) §28.1).
3. **2026-12-07 점검에서 남은 소유자 결정 넷**(card_problem 보류의 unhold 거절, `blocked` 시도를 판정으로 보낼지, 단계 사다리 모양, 빈 후보의 수락 테스트만 병합)은 핵심 관리 루프 동작에 걸리므로 S5a 착수 전에 다시 꺼내 확정한다.
4. **팀 B 합류 지점(S0b, S2b, S4).** `orch-harness`의 `WorkerAdapter` trait·정규화 이벤트(S0b)와 `orch-client`의 유닉스 소켓 전송·`ux_lease` 경계(S2b)는 `orch-adapter-codex`·`orch-tui` `EngineLink`와 맞물리므로 `c/` PR에서 팀 B와 먼저 맞춘다. S4 어댑터 이식 전에는 팀 B의 Python 판 실제 CLI 첫 실행 기록(결정 기록 4절 4번)을 받아 반영한다.
5. **관리자 감시가 관리자를 알아보는 방법(`manager/watch.rs`).** `is_our_manager`는 `ps` 명령줄을 공백으로 나눈 결과가 실제 실행 형태(`PYTHON [옵션] -m orch.manager`, `orch __manager --resident-local REPO PYTHON`)와 정확히 맞을 때만 관리자로 본다(`tests/watch_parity.rs` GA-1~GA-3, PR #101). 두 가지가 남았다.
   - 경로에 공백이 있으면 진짜 관리자도 알아보지 못한다. `ps`는 인자를 공백으로 이어 붙여 보여 주므로 `My Projects/.venv/bin/python` 같은 인터프리터, 그런 폴더에서 `cargo run`으로 띄운 `orch`, 공백이 든 `PYTHON` 인자는 원래 인자로 되돌릴 수 없다. 이때 감시는 "no live manager"로 판정해 신호를 보내지 않는다. 하트비트가 멈춘 관리자를 끝내지 못하니 launchd `KeepAlive`가 다시 띄워 주지도 않는다. 참조 구현은 이런 실행도 관리자로 봤다. uv가 관리하는 Python으로 만든 가상 환경은 `ps`에 가상 환경 경로가 그대로 찍혀 영향을 받고, Homebrew·Xcode 프레임워크 빌드와 그것으로 만든 가상 환경은 공백 없는 `Python.app` 경로가 찍혀 영향이 없다.
   - 같은 사용자의 다른 진짜 관리자가 오래된 잠금의 pid를 다시 쓰면 구별하지 못한다. 다른 설치의 `python -m orch.manager`나 다른 저장소의 `orch __manager --resident-local R2 /abs/python`이 그렇다. 참조 구현도 같다.
   - 고칠 방향은 둘이다. `ps` 대신 커널에서 인자를 하나씩 읽거나(macOS `sysctl` `KERN_PROCARGS2`, Linux `/proc/PID/cmdline`, 둘 다 NUL로 나뉜다), 프로세스 시작 시각을 잠금 파일 시각과 비교한다. 어느 쪽이든 `ProcRow`와 `peercheck`의 프로세스 표를 같이 고쳐야 한다. Rust 감시에는 아직 실제 `Runtime` 구현이 없으니 연결할 때 정하고, 그때까지는 모호하면 신호를 보내지 않는 쪽을 유지한다.

## 7. 검증

- 모든 조각: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, `cargo run --quiet --locked -p xtask -- check-deps`, 그리고 Python `./verify.sh`(참조 구현은 지울 때까지 초록이어야 한다).
- 판단 코어(S3, R2): `crates/orch-mergeq/tests/python_parity.rs`와 같은 방식이다. 크레이트의 `tests/parity/driver.py`가 얼린 참조 구현을 import하고, Rust 시험이 같은 사례를 양쪽에 넣어 결과 칸을 비교한다. `python3`가 없거나 참조를 import하지 못하면 이유를 내고 실패하며 건너뛰지 않는다. 주고받는 형식은 JSON 한 줄씩으로 통일해 모듈마다 드라이버를 새로 짜지 않게 한다.
- `orch-store`(S1): Python이 이전을 적용한 DB와 Rust가 적용한 DB의 `sqlite_master`가 같은지 본다.
- 결합 지점 1 불변식(S2a·S2b): 비테스트 엔진 소스의 한글 리터럴 금지 시험(R5), DESIGN §29 경계 시험 2(`orch stop`·`orch status --json` PTY 경로 시험), §27.6 리듀서 일치 시험("스냅숏 N + 그 뒤 이벤트 = 새로 받은 스냅숏"), O3 투영 일치 시험("DB 재구성 == 메모리 투영").
- 어댑터(S4): `tests/fixtures/recorded/`의 녹화 출력. CLI가 실제로 낸 글이라 그대로 쓴다.
- 결합 지점 2(S5b): `crates/orch-mock/scenarios/`를 실제 엔진과 가짜 CLI에 재생하는 결합 시험(`crates/orch/tests/coupling*.rs`, DESIGN §29 경계 시험 3). 2-alpha는 MVP 핵심 흐름 시나리오, 2-beta는 공식 시나리오 전부가 합격선이다. 착지·되돌리기 시나리오는 증거 행과 Git 초기 상태를 미리 준비하고 동작 응답, 뒤따르는 이벤트, 최종 Git 상태를 비교한다. `doctor_report`의 `idle_rules`는 저장된 마지막 진단 보고를 준비해 읽는다(결정 기록 7절 4번). 각 결합 지점의 `coupling*` 시험이 `main`에서 통과해야 다음 지점으로 간다.
- 최적화(4절): 전후 숫자와 측정 방법이 PR 본문에 있어야 한다.

## 8. 판정 지시문·루브릭·판독기

- **조건부 통과(`PASS_CONDITIONAL`, DESIGN §8.5)**는 참조와 같이 한 번만 고친다: `judging/fix.rs`가 판정받은 트리를 다음 시도의 `resume_seed`로 넘기고, 번호 붙은 `fix_list`를 인계에 넣고, 고친 뒤에는 그 트리와의 차이만 판정자에게 보여 준다. 판정자의 답이 규칙에 어긋나면(`judge_pass_with_high`, `judge_fix_outside_owns`, `judge_diff_unread`) 지적을 둔 채 `ERROR`로 남기고 다른 판정자에게 맡기며, 같은 후보에서 두 번째면 보류한다. 참조와 다른 점: 잘린 파일을 읽지 않아 다시 판정할 때는 앞뒤 줄을 뺀 diff(`-U0`)를 보여 준다.
- **"관리 프로그램이 증명함" 줄(§8.2, DN-25)**은 판정 직전 `judging.rs`가 영어 `Proved by the manager:` 줄로 붙인다(R5: 엔진 소스에 한글 문자열 없음). 지시문이 루브릭의 그 줄이 이것이라고 알려 준다. 판정 대상의 `from_tree`·`tree`로 남은 통과 기록이 있을 때만 붙이고, 수락 기준과 전체 테스트는 로컬 해석기가 실행했을 때만 적는다. 참조의 "수락 테스트 고정 해시 일치"는 그 사실을 따로 확인할 기록이 없어 적지 않는다.
