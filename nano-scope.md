# nano-scope: agent-orchestrator

## target
사용자가 목표 하나를 넣으면 지휘관 AI 세션과 여러 회사의 코딩 에이전트 CLI가 사람 개입 없이 계획·구현·교차검증·병합까지 끝낸다. 모델·구독이 바뀌거나 한도가 차도 자동으로 다른 경로로 넘어가고, 동시 실행 폭은 맥과 (있으면) 원격 Linux 호스트의 실측 여유와 제공사 신호로만 정한다.

## smallest-runnable
DESIGN.md §14 P1a: 예제 저장소에서 수동 작업 카드 5개가 수락 테스트 전용 ref 고정, claude 작업자, 비실행 안전 검사 + R2 결정적 검사(맥 Docker 권장, 원격 호스트 1대의 컨테이너도 됨), R0 도구 잠금 상태의 agy(Google)로 받는 다른 회사 판정 1회, 직렬 병합 큐(수락 테스트+구현 원자적 병합)를 거쳐 사람 없이 로컬 main에 병합된다. 가짜 측정값으로 메모리 입장 심사와 덜어내기가 동작하고, 설정에 고정 동시 개수가 없다. P1a 안에서 `orch stop`/`resume`, `unhold`, `policy apply`까지 자립한다.

## verify-command
./verify.sh

## out-of-scope
- 웹 대시보드 (P5까지 `orch` 홈 화면과 macOS 알림만)
- LiteLLM 게이트웨이·API 경로·녹화 재생 (P3 이후)
- microVM, OpenCode·Gemini CLI(API 키 전용) 어댑터 (P5)
- Codex 어댑터: 사용자 결정으로 꺼 둔다(2026-12-04). 나중에 ChatGPT 로그인이나 OpenAI API 키를 등록하면 그때 켠다
- 자동 지출 상한 (사용자 결정: 직접 정지)
- 관리 프로그램이 VM을 만들거나 켜고 끄는 일 (사용자가 managed로 지정한 경우만)

## progress
2026-12-05: P0(어댑터·측정·시험 목록) 구현 시작. 브랜치 `feat/p0-adapters`. 무료 시험과 단위 시험은 `./verify.sh`로 돌고, 유료 시험(`orch-p0 checks run --kind paid --confirm-paid-tests`)과 맥 24시간 측정, 원격 VM 준비는 사람이 직접 돌린다. 같은 날 claude가 2.1.337로 자동 업데이트돼 도움말을 비교한 뒤 시험 범위를 `>=2.1.336,<=2.1.337`로 넓혔다.

2026-12-06: P1a(단일 흐름과 메모리) 구현. 브랜치 `feat/p1a-single-flow`. `orch`(설정 안내, 홈 화면 최소판)와 `orch stop`, 그리고 관리 프로그램이 들어왔다. 관리 프로그램이 하는 일은 카드 접수 심사, 수락 테스트 ref 고정, 맥 메모리 입장 심사와 덜어내기, 비실행 검사, R2 검사, R0 agy 판정, 원자적 병합 큐, 3연속 보류, 재시작 복구다. P1a 완료 기준은 가짜 claude·agy로 `tests/e2e/`에서 확인했다. R2는 실제 Docker에서도 돌렸다(원격 VM의 `docker_local`, 맥에서 원격 VM으로 보내는 `docker_remote`). 다관점 검토와 반박 검증을 네 번 돌려 확인된 문제를 고쳤다. 실제 CLI로 목표를 끝까지 돌리기, 유료 시험, 맥 24시간 측정은 아직이다.

구현하면서 정한 것(설계서 반영):
- build 카드는 테스트 파일을 더하거나 고치거나 지우지 못한다. 테스트는 test·chore 카드가 쓴다.
- R2 pytest는 플러그인 자동 로드를 끄고 돈다.
- 러너나 표준 라이브러리와 이름이 같은 맨 위 모듈은 막는다.
- 테스트 카드를 나눠 쓰는 build 카드끼리 수락 경로가 겹치면 접수에서 거절한다.
- build가 싣고 가는 고정 수락 테스트가 실패하면 그 카드를 실패로 세지 않고 보류한다.

2026-12-06(사용자 결정): P0는 PR #3으로 main에 병합됐고, P1a는 PR #4에서 검토 중이다. P1a 구현 뒤 사용자가 다음을 정했다. 같은 날 여섯 가지를 모두 코드로 구현하고 DESIGN·USAGE·README와 원격 준비 스크립트 설명, 수동 시험 문구를 코드에 맞췄다. 검증이 끝날 때까지는 `feat/p1a-single-flow`에 커밋하지 않은 변경으로 둔다.
- 원격 Linux 호스트는 있는 사람만 쓰는 선택이다. 클라우드 VM이든 개인 서버든 SSH와 docker가 되는 Linux면 된다. P0 스크립트는 측정 준비만 하고, 나머지 Linux 확인은 원격 호스트가 있을 때 P1c 전에 한다. P1c 전에는 R2를 맥 Docker에서 돌리기를 권한다(rootful docker에서는 `docker_remote`의 ssh 계정이 root와 같다).
- `orch`는 주로 Rex나 macOS 터미널에서 친다. Claude 데스크톱 앱의 터미널 패널에서는 상태 보기와 `orch stop`만 받는다. 이 검사는 방지턱이고, 실제로 막는 장치는 P1b의 Touch ID다.
- 관리 프로그램은 CLI마다 자기 사본을 두고, 사람의 CLI가 업데이트되면 무료 검사(버전, `--help` 플래그)를 통과할 때 따라간다. 떨어지면 옛 사본을 쓰며 묻고, 따라간 뒤 첫 시도들에서 `harness_drift`가 나면 되돌린다. 유료 적합성 시험은 P4 전까지 사람이 돌린다.
- launchd 라벨과 커밋 작성자 이름은 GitHub 로그인에서, 안 되면 컴퓨터 이름에서 정하고 로컬 상태 파일에만 둔다.
- 기본값: agy 로그인은 무료 `agy usage`로 확인, 감시 180초, 인프라 실패 5연속이면 카드 보류(작업자·병합 경로 모두 점점 길게 기다림), 사람을 기다리지 않는 미완료 카드가 있는 동안 맥을 깨워 둔다.
- Codex는 계속 꺼 둔다. agy는 작업자·판정자로만 쓰고, agy 지휘관에 대해 Google에 묻는 일은 P2 가까이에서 한다. 유료 잠금 시험이 셸 명령과 파일 쓰기만 보는 것과, 어댑터가 읽기 도구를 남기는 것도 P2 전에 정한다.

구현한 것(커밋 전, 가짜 claude·agy와 가짜 프로세스 표로만 시험):
- 사람용 소켓의 접속 단계에 '상태 보기와 정지만'을 더했다. 설치된 에이전트 앱(Claude 데스크톱 앱)의 터미널 패널은 `status`·`top`·`stop`만 받고, 사이에 에이전트 CLI가 있으면 거부한다. 거부에는 한국어 이유가 붙고, `peer_refused` 이벤트는 같은 이유·동작·이름마다 60초에 한 번만 남긴다.
- `src/orch/cliver.py`: 상태 디렉터리 `cli/<harness>/`의 CLI 사본(못 만들면 원래 파일 경로). 관리 프로그램이 시작할 때와 6시간마다 무료 검사로 따라가고, 따라가지 않은 버전은 '지금 할 일'에 띄운다. 저절로 따라간 버전이 처음 시도 3개 안에서 `harness_drift`를 내면 되돌린다. 유료 시험은 따라간 버전을 받아들이되 PATH의 CLI를 띄운다.
- `src/orch/owner_names.py`: launchd 라벨 앞부분과 커밋 작성자 이름을 GitHub 로그인이나 컴퓨터 이름에서 정해 `setup.json`에만 둔다.
- agy 로그인 확인: 설정 안내와 관리 프로그램(시작할 때, 6시간마다, 로그인이 필요한 동안 15분마다)이 `agy usage`로 본다. 로그인이 없으면 agy offering을 끄고, 확인되면 저절로 다시 켠다. 망 오류처럼 알 수 없는 실패로는 끄지 않는다.
- 나머지 기본값: 감시 180초, 인프라 실패 5연속이면 카드 보류, 사람을 기다리지 않는 카드가 있는 동안만 `caffeinate`, P1c 전 R2는 맥 `docker_local` 권장. Codex는 꺼 둔 그대로다.

아직 열린 것:
- P0-CONFIRM: Claude 데스크톱 앱 터미널 패널에서 연 셸의 실제 프로세스 트리. 지금 판별은 패널 셸의 부모가 앱 본체나 도우미라고 가정한다.
- 유료 적합성 시험과 실제 claude·agy로 목표를 끝까지 돌리는 첫 실행, 맥 24시간 측정. 그 전까지 위 구현은 가짜 CLI로만 확인한 것이다.
- agy 지휘관을 Google에 묻는 일과 잠금 시험 범위(위 마지막 항목)는 P2 가까이에서 정한다.

2026-12-07: '코드로 강제' 점검. 브랜치 `feat/code-enforcement`. 원칙(코드가 검사할 수 있는 규칙은 지시문, LLM 판단, 사람의 기억에 맡기지 않는다)을 DESIGN §0에, 단계마다 이 원칙과 대조하라는 줄을 §14에 넣었다. 검증된 후보 77개(반박된 9개는 뺌)를 나눴다. 지금 P1a 코드로 할 것은 44개이고 40항목으로 묶었다. 이 항목들은 아직 구현하지 않았고 구현을 기다린다. 뒤 단계(P1b·P1c·P2·P3)로 넘긴 30개와 지금 항목의 뒷부분 5개는 DESIGN 본문 해당 절에 '(코드로 강제, 2026-12-06 점검)'으로 적었다. 단, card_replace 명령과 macOS 알림을 P1b로 당기는 것은 범위 결정이라 적지 않았다. 측정이나 P0 결과를 기다리는 3개(Docker VM 메모리 읽기, `agy models`로 모델 이름 고르기, Google AI 크레딧 사용 감지)는 보류했다. 동시 개수, 메모리 상한, 확인 주기는 실제 CLI 측정 뒤 P1c 전에 정한다. 소유자 결정이 필요한 부분(card_problem 보류의 unhold 거절, `blocked` 시도를 판정으로 보낼지, R2 작업자 배치 단계, 단계 사다리 모양, 빈 후보의 수락 테스트만 병합, Claude 거부 규칙을 확인하는 유료 시험)은 결정을 받은 뒤 그 부분만 구현한다.

2026-12-09: 병합 커밋과 재시작 복구의 Rust 모델. 브랜치 `a/a2/rust-merge-model`(공용 파일은 먼저 `c/rust-model-infra`). DeepMind의 AlphaProof Code 논문(2026-11-10)에서 돈이 들지 않는 방법만 가져왔다. 불변식마다 실제로 도달하는 예를 요구하고, 과거형 버그를 다시 넣어 검사가 실패하는지 확인한다. `model/`은 의존성 없는 Rust 크레이트이고, `mergeq.py`의 2단계 기록(COMMITTING → CAS → MERGED)과 `recover`·`_settle`을 그대로 옮겨 카드 2개, 멈춤 2번, 바깥 잠금, 사람 커밋 1개의 모든 순서를 훑는다(상태 31,464개, 0.1초 미만). 불변식은 main은 앞으로만 간다, 카드는 main에 한 번만 들어간다, MERGED 행은 main에 있다, main에 든 카드는 COMMITTING이나 MERGED 기록이 있다, 네 가지다. 도달 확인 7개와 일부러 넣은 버그 4개(기록을 CAS 뒤에, 조상 검사 빼기, main==old를 병합으로, CAS 없이 ref 쓰기)가 시험이다. 사람 커밋 없이도 '잠금 때문에 복구가 건너뛴 행을 두고 큐가 움직이는' 순서만으로 조상 검사가 꼭 필요하다는 것을 따로 확인했다. `./verify.sh`와 CI의 test 작업이 `cargo test`로 돌리고, cargo가 없으면 이유를 출력하고 실패한다. PR #14·#15 뒤에도 `_commit_locked`·`recover`·`_settle`과 `manager/merging.py`의 `_dispatch_merges`는 바뀌지 않아 모델은 그대로 들였다. 모델은 손으로 옮긴 것이라 `mergeq.py`의 해당 단계를 바꾸면 같은 커밋에서 모델도 바꿔야 한다.

2026-12-09(소유자 결정): 앞으로 새로 짜는 코드는 전부 Rust로 한다. 브랜치 `c/rust-docs`. `src/orch/`(Python P0~P1a)는 동작의 정답지로 얼리고, Rust 판이 같은 e2e 시나리오를 통과하면 별도 PR로 지운다. 크레이트 경계와 담당은 `docs/RUST_ARCHITECTURE.md`, 그날 정한 것 전체(보안 격리는 빼고 품질 격리만 남기기, v5 미결정 질문 다섯 가지의 답, Rust 첫 판 범위)는 `docs/DECISIONS_2026-12-09.md`에 적었다. 이 PR은 설계 문서에서 orch 자체 구현에 관한 Python 전제(Textual, dataclass 계약, import 경계 시험)를 걷어냈고, 격리 결정과 문서 통합은 다음 PR에서 본문에 반영한다. 코드는 바꾸지 않았다.

2026-12-09(문서 통합과 격리 결정 반영): 브랜치 `c/design-merge`. 설계서를 DESIGN.md 하나로 합쳤다. 0~19장은 v4 번호 그대로 두고(코드 주석, 시험, `lanes.toml`이 이 번호를 쓴다) v5 개편안을 20~34장으로 이었으며, 둘이 다르면 20장 이후가 맞다. 보안 격리는 없애고 품질 격리만 남긴 결정(`docs/DECISIONS_2026-12-09.md` 2절)과 v5 미결정 질문의 답(3절)을 본문 전체에 반영했다. 통합 전 v4·v5 원문과 고급 보안 보관 문서는 `docs/archive/`로 옮겼다. Python 참조 구현(`src/orch/`)에는 없앤 보안 격리(작업자 샌드박스, 빈 설정 폴더, R2 Docker 검사, 확인 코드)가 그대로 있고, 얼려 둔 코드라 고치지 않는다.

2026-12-10(협업 규칙 Rust판): 브랜치 `c/collab-rust`. 엔진은 팀 A(소유자), 화면은 팀 B로 담당을 확정하고(결정 기록 5절을 닫음) CONTRIBUTING.md와 AGENTS.md를 Rust 기준으로 고쳤다. `lanes.toml`에 크레이트 경로와 레인을 미리 예약하고 CODEOWNERS를 다시 만들었으며, 계약 변경 메모 폴더를 `crates/orch-contract/changes/`로 바꿨다. 새 규칙은 여섯 가지다. Mock 시나리오와 결합 시험은 팀 A가 맡아 엔진 동작이 바뀌는 PR에서 함께 고친다. 화면 스냅숏은 팀 B만 받아들인다. Rust 판에는 `needs`/`READY`를 두지 않는다. DESIGN.md의 화면 장(§22.2·§23·§25·§26)은 팀 B, 계약 §27은 공유다. 크레이트를 만들거나 의존성을 바꾸면 공유 파일 `Cargo.lock`이 바뀌므로 `c/` 브랜치에서 한다. 첫 Rust 판은 0-B 뒤 결합 지점 세 개(상태 읽기, 가짜 CLI로 끝까지, 실제 CLI로 끝까지)로 나눈다. 바통 U4는 Python을 얼려서 하지 않는다. 코드는 바꾸지 않았다.

2026-12-11(0-B 첫 단계, Cargo workspace): 브랜치 `c/rust-workspace`. 루트에 Cargo workspace(edition 2024, 툴체인 1.100.1 고정)를 만들고, RUST_ARCHITECTURE 2절의 크레이트 중 팀 B 몫(`orch-tui`, `orch-adapter-codex`)을 뺀 뼈대를 만들었다. 크레이트 사이 의존은 5절 그림대로 지금 다 적어, 레인 브랜치에서 `Cargo.lock`이 바뀌지 않게 했다. `model/`은 `crates/orch-mergeq-model`로 옮겼고 탐색 상태 수(31,464)와 시험 3개는 그대로다. `xtask check-deps`가 `cargo metadata`로 5절의 허용 그래프와 금지 규칙 1~5를 확인하고, 규칙마다 일부러 어긴 그래프로 검사 자체도 시험한다. `verify.sh`와 CI는 fmt, clippy, `cargo test --workspace --locked`, 의존 방향 검사를 돌린다. 계약 타입, Mock, `CONTRACT_VERSION` 위치는 다음 0-B 변경이다.

2026-12-11(병합 큐 상태 기계): 브랜치 `a/a2/rust-mergeq`(기준 `c/rust-workspace`). `orch-mergeq`에 COMMITTING → CAS → MERGED 기록과 `recover`·`_settle`의 결정을 입출력 없는 상태 기계 둘(`Commit`, `Settle`)로 옮겼다. 관찰한 사실(잠금, main 값, CAS 결과, 조상 여부)을 넣으면 남길 기록과 다음에 할 일을 돌려주고, 결과 이름은 Python과 같다(MERGED, REQUEUED, BUSY, GIT_ERROR / MERGED, RETRY, REBUILD, SKIPPED). `orch-mergeq-model`은 자기 사본 대신 이 상태 기계를 직접 부르고, 탐색 상태 수(31,464), 도달 확인 7개, 다시 넣은 버그 4개의 결과가 그대로다. 버그는 모델 쪽(기록을 실행하는 부분과 관찰을 넣는 부분)에서만 넣으므로 엔진 빌드에는 들어가지 않는다. 같은 14개 상황을 진짜 `mergeq.py`(임시 git 저장소와 DB)와 `orch-mergeq`에 넣어 결과 종류, 행 상태, 카드 상태, main 위치가 같은지 보는 비교 시험이 `cargo test`에 들어갔다.

2026-12-11(교차 검토 대응): 다른 회사 모델의 검토를 항목마다 다시 돌려 확인했다. `check-deps`의 금지 규칙 2가 계약 기능을 이어서 따라가고(`extra = ["schema"]`) 이름을 바꾼 의존(`c = { package = "orch-contract" }`의 `c/schema`)도 잡는다. `orch-mergeq-model`은 결과가 SKIPPED여도 단계의 기록을 먼저 쓰고, 이를 지키는지 보는 버그 `RecordOnSkipped`를 더해 다시 넣는 버그가 5개가 되었다. Python 비교 시험은 21개 상황으로 늘어 기록 전 main 없음, CAS 실패 뒤 main 없음, 후보가 없는 COMMITTING 행, 잠금이 바쁠 때 main이 이미 후보이거나 그 뒤인 경우를 더 덮는다. `Commit`은 CAS를 기다릴 때 `GitFailed`를 받지 않고 `Cas(Failed)`로만 받는다.

2026-12-11(0-B 계약 바탕): 브랜치 `c/contract-base`(base `c/rust-workspace`). `orch-contract`에 serde·serde_json을 들이고 §27.1의 공유 열거형(`CardState`, `CardKind`, `HoldKind`, `VerdictValue`, `Diversity`, `Outcome`, `Level`, `ids::Kind`, v5 값 포함)과 §27.2의 `TextOrigin`, `DisplayText`, `TargetRef`, `Scalar`를 옮겼다. JSON 규칙 중 serde가 스스로 지키지 않는 두 가지(맵 안 중복 키, 인코딩 때 NaN·Infinity가 `null`이 되는 것)는 `json::strict_map`과 `json::finite`가 막고, 시험이 정상 왕복과 거절 다섯 가지를 실제 타입으로 확인한다. `CONTRACT_VERSION`은 빌드 스크립트가 변경 메모에서 계산한다. `MessageKey`의 멤버 목록이 설계서에 없어 `MessageRef`·`PlainMessageRef`는 다음 변경으로 미뤘다.

2026-12-11(0-B 계약 타입): 브랜치 `c/contract-types`(base `c/contract-base`). §27.2~§27.14의 타입 전부(구조체·열거형 230여 개, 태그 유니언 5개, 플랫폼 trait 3개)를 설계서 스케치에서 기계적으로 만들어 커밋했다. `MessageKey`는 설계서에 멤버 목록이 없어 문구가 붙는 열거형 값에서 뽑았고(160개), 팀 B가 locale 골격과 함께 검토한다. 시험은 모든 타입을 같은 규칙으로 훑는다: 모든 선택 칸을 채운 표본의 왕복, 모르는 키·빠진 필수 키·중복 필드 거절, 기본값 있는 키 생략, 모든 숫자 칸의 NaN 인코딩 거절, `ActionSpec`·`CommandSpec`·`TargetRef`·`StatusJson`에 `DisplayText`가 없음. 이 시험이 설계의 충돌 하나(`GuardrailCheck.kind`와 `Check` 태그)를 찾아 `guardrail_kind`로 바꿨다. `reduce`, `derive_limit_row`, `StatusJson` 스키마, Mock은 다음 조각이다.

2026-12-11(0-B 리듀서·한도 줄): 브랜치 `c/contract-reduce`(base `c/contract-types`). 순수 도우미 `derive_limit_row`(지금 시각을 인자로 받음, 30분 이내 정확·리셋 전 하한·그 밖은 모름, 관측 없는 계정은 창 없는 모름 줄 하나)와 순수 리듀서 `reduce`를 넣었다. 설계의 `reduce(snapshot, event) -> Snapshot`과 달리 `Result`를 돌려준다. 다른 run, 다음 번호가 아닌 `seq`, 스냅숏에 없는 목표·카드·할 일·세션, `prev`가 맞지 않는 `goal_phase`, 오래된 `version`은 받지 않고 거절해 TUI가 스냅숏을 다시 받게 한다. 설계가 비워 둔 이벤트별 효과(화면 3을 지나면 phase0 세션을 뺌 등)는 변경 기록에 적고 PR에서 확인을 받는다. 앞 조각에서 빠진 `UxEvent` 봉투도 여기서 찾아 `c/contract-types`에 고쳤다. `StatusJson` 스키마와 Mock은 다음 조각이다.

2026-12-11(0-B 상태 스키마): 브랜치 `c/contract-schema`(base `c/contract-reduce`). `orch status --json`의 JSON Schema(2020-12)를 `schemars`로 Rust 타입에서 만들어 `crates/orch-contract/status_schema.json`에 커밋했다. `schemars`는 `orch-contract`의 선택 기능 `schema`로만 들어오고 `xtask`만 켠다. `cargo test`가 "만든 것 == 커밋된 것"을 확인하고, 좋은 값과 나쁜 값 15가지에서 스키마와 디코더의 판정이 같은지도 본다. `TargetRef.id`의 id 형식은 스키마에 없고 디코더만 검사한다. Mock은 다음 조각이다.

2026-12-11(0-B Mock 엔진): 브랜치 `c/mock-engine`(base `c/contract-schema`). `orch-client`에 동기식 `EngineClient` trait(`hello`, `snapshot`, `events(since_seq)`, `act`, `query`)을, `orch-mock`에 시나리오 JSON을 재생하는 `MockEngine`을 넣었다. 시계는 시험이 `advance`로 돌리고, 대본·응답·한도의 모든 이벤트가 `reduce`를 지나며, 한도 줄은 `derive_limit_row`로 만든다. 시나리오는 `home_quota_levels`, `confirm_modal_human_only`, `engine_offline` 셋으로 시작했고, §27.13의 나머지 시나리오는 화면 조각마다 더한다. 시나리오 형식에 설계에 없던 `about`, `quota`, `offline`, 응답 뒤 `events`를 더한 것은 PR에서 확인을 받는다.

2026-12-11(0-B 화면 0 시나리오): 브랜치 `c/mock-phase0`(base `c/mock-engine`). 화면 0 시나리오 `s0_empty_folder`, `s0_three_questions`, `s0_auto_one_question`, `s0_plain_folder`를 더했다. Mock은 이제 시나리오의 질의 이름이 §27.5 목록에 있는지, 응답 이벤트가 파일 순서대로 리듀서를 지나는지도 본다. 모든 시나리오의 질문이 고정 포맷(선지 셋, 1번만 추천)이고 Auto는 질문이 하나 이하이며 빈 폴더는 `bugfix`·`gardening`을 고르지 않는지 시험이 확인한다. 화면 1~3 시나리오는 설계안(`Blueprint`)이 커서 다음 조각이다.

2026-12-11(0-B 폴더 질의): 브랜치 `c/folder-query`(base `c/mock-phase0`). #32 결정으로 읽기 전용 질의 `folder{path}`(답 `FolderInfo`)를 계약에 더했다(additive). 화면 0이 `phase0_start` 전에 폴더 종류를 엔진에 물어 '파일은 있는데 git이 아님' 선택지를 그린다. `s0_plain_folder` 시나리오가 이 질의를 보인다.

2026-12-11(0-B 화면 1 시나리오): 브랜치 `c/mock-screens13`(base `c/folder-query`). 화면 1 시나리오 `s1_web`, `s1_cli`, `s1_ml`, `s1_auto_countdown`, `s1_stale_confirm`, `s1_violations`, `s1_playbook_auto`를 더했다. 모든 시나리오의 설계안이 플레이북 틀(§25.4: 마일스톤 역할, `hillclimb` 멈춤 조건은 실험 마일스톤에만, 2안 비교는 `prototype`만)을 따르고, 위반이 있는 설계안은 확정되지 않으며, 상태 전이는 `states` 안에서만 쓰는지 시험이 확인한다. 화면 1 Auto 카운트다운을 멈추는 액션이 계약에 없어 PR 질문으로 올렸다. 이어서 화면 2·3 시나리오 `s2_progress_ok`, `s2_local_fail`, `s2_metric_docker_down`, `s3_launch_countdown`, `s3_plan_failed`, `s3_arena`를 더했다. 시험은 준비 단계가 §25.3 순서로만 나아가고 6단계는 빈 폴더에만 반영되며, 복구 메뉴가 메뉴 종류마다 정해진 액션(`prepare`, `metric_docker_down`, `plan`)을 1·2·3 키로 싣고 '지금 결정' 항목도 같은 메뉴를 싣는지, 계획이 플레이북을 물려받고 build 카드마다 같은 마일스톤에 test 카드가 있으며 2안 비교 카드는 `prototype`의 M1 build 하나뿐인지 확인한다. 이벤트 순서는 `phase0_update`(세션 전체)가 먼저, `goal_phase`가 다음이다. 계획 실패 메뉴의 `[1] 다시`에 맞는 액션이 계약에 없어 `launch_revise`(글 생략 가능)로 두고 PR 질문으로 올렸다.

2026-12-11(0-B 계약 §27.14 마저): 브랜치 `c/contract-ext14`(base `c/mock-screens13`). 병합 전 독립 검토가 찾은 빠진 것을 넣었다. 계약 타입 조각이 §27.14의 코드 블록 타입만 옮기고 그 아래 글로 적힌 확장(액션 다섯과 `hold_ask_ai`의 답, 질의 셋, 설정 키 일곱, `FailureDiagnosis` 다섯 칸, `Blueprint`·`PlanPreview` 여섯 칸)을 빠뜨렸다. 새 칸은 모두 필수 키로 두었고, 어느 칸이 어느 타입에 붙는지는 §27.14에 적었다. 시험은 이 이름들이 모두 있는지, 시나리오의 설계안 예상은 임시이고 계획표 예상은 다시 계산한 값이며 카운트다운은 한도 판정이 멈추지 않을 때만 도는지 확인한다. 같은 검토의 계약 쪽 후속 둘도 여기 넣었다(계약 파일은 변경 메모가 있어야 해서). `CONTRACT_VERSION` 시험은 부 번호가 1 이상이라고만 봐서 첫 breaking 메모에서 깨졌을 것이라 메모를 다시 세어 비교하게 했고, 빌드 스크립트는 `changes/` 아래 폴더를 조용히 건너뛰었는데 레인 검사는 그 안의 `.md`도 메모로 받으므로 폴더가 있으면 빌드가 멈추게 했다.

2026-12-11(Mock 후속): 브랜치 `c/mock-followups`(base `c/contract-ext14`). 병합 전 독립 검토가 #31·#32에 남긴 Mock 쪽 후속. `confirm`이 `challenge_id`를 보지 않던 것을 §27.5대로 고쳤다(준 적 없는 id는 `challenge_unknown`, 쓴 것이나 늦은 것은 `confirm_expired`). 응답의 `match`에 `params`(요청이 가져야 할 키와 값)를 더해 질문 답이 질문 id와 선택까지 맞아야 통하게 했다. 질문 id를 §27.7대로 `q1`~`q3`로 바꿨다. `check_responses`는 설명대로 대본 끝의 상태에서 시작하고 엔진을 움직이지 않는다. `hello` 확인이 `if let Ok` 안에 있어 실패를 놓치던 것, 응답이 있는데 어떤 흐름 시험도 `act`로 부르지 않던 시나리오 셋(`s0_auto_one_question`, `s1_cli`, `s1_ml`)을 고쳤고, 응답이 있는 시나리오는 모든 응답을 쓰는 흐름 시험이 있어야 한다는 확인을 더했다. 알 수 없는 질의와 리듀서가 거절하는 응답의 실패 시험도 더했다.

2026-12-11(검사 보강): 브랜치 `c/check-hardening`(base `main`). 병합 전 독립 검토의 후속. `check-deps`는 경로가 아닌 orch 의존성(git, 저장소)을 바깥 크레이트로 보고 그래프와 금지 규칙 1을 건너뛰었다. 이제 이름으로 orch 크레이트를 알아보고, 경로 의존성이 아니면 그것만으로 실패한다. 같은 검토의 계약 쪽 둘(`CONTRACT_VERSION` 시험, `changes/` 아래 폴더)은 계약 파일이라 변경 메모가 필요해서, 이미 메모가 있는 `c/contract-ext14`로 옮겼다.

2026-12-11(계약 엄격화): 브랜치 `c/contract-strict`(base `main`). 병합 전 독립 검토의 계약 쪽 남은 후속. 계약에 맞지 않는 입력을 거절하게 했다. 대부분은 DESIGN이 이미 거절한다고 적은 것이고, `Scalar` 실수의 |값| < 2^63은 새로 좁힌 것이다. `Scalar`는 i64를 넘는 정수와 |값| ≥ 2^63인 실수를 양방향으로 거절하고(예전에는 u64를 넘는 정수가 조용히 실수가 됨), 작업 공간의 serde_json에 `float_roundtrip`을 켜 실수 열 개에 하나쯤이 정확히 돌아오지 않던 것을 고쳤다. 리듀서는 신호의 목표와, 카드가 끝나기 전에 나는 신호의 카드가 스냅숏에 있어야 받는다. 행이 스냅숏에서 빠진 뒤에도 날 수 있는 id(`merged.card_id`, `arena_decided.card_id` 등)는 근거와 함께 확인에서 뺐다. 상태 스키마의 정수 열둘에 i64 범위를 넣고, 스키마로 막을 수 없는 `1.0`은 알려진 차이로 적었다. 시험 빈틈(실제 맵 칸의 중복 키, `BriefItemKind::Other`, `copy`·`query`인 `ActionSpec`, 리듀서 효과, 한도 줄의 `vendor`·`resets_at`)도 채웠다.

2026-12-12(0-B M1·피드백·패키지·스킬 시나리오): 브랜치 `c/mock-m1`(base `main`). §27.13의 `m1_preview_web`, `feedback_applied`, `feedback_archived`, `package_request_review`, `package_auto_logged`, `skills_confirm_batch`를 더했다. M1 미리 보기는 정본 `main`에서 돈 관리 프로그램의 M1 구동 증거가 통과한 뒤에만 뜨고 증거가 실행 명령·diff보다 먼저 온다. 피드백은 시작 전 카드만 바꾸고 바꾼 카드도 §3.2를 다시 지키며, 반영할 카드가 없으면 메모로 보관한다. 패키지 요청은 보류·실패 횟수 없이 한 키로 승인·거절하고, Auto에서도 시스템 패키지는 묻는다. 스킬 확인은 모달 없이 한 번의 Enter다. 시나리오마다 흐름 시험과, 모든 상태에서 카드·계수·마일스톤 줄이 맞는지 보는 시험을 붙였다. 계약에 없는 문구 키는 있는 키로 대신하고 시험에서 읽지 않는다(빈틈 목록은 PR 본문).

2026-12-12(0-B 화면 5 시나리오): 브랜치 `c/mock-s5`. §27.13의 `s5_web`, `s5_ml`, `s5_landing_branch`, `s5_landing_main_refused_dirty`, `s5_undo`, `s5_proof_web`, `s5_proof_cli`, `s5_proof_ml`, `s5_trusted_base`, `s5_lesson_suggest`, `brief_away`, `brief_morning`을 더했다. 완료 브리핑은 배너와 알림 줄만 올리고 사람이 열 때만 화면 5가 뜬다. 착지는 보통 확인 한 번이고, 더러운 `main`이면 브랜치로 물러나며 까닭을 말한다. 되돌리기는 `expect.merge_id`로 마지막 병합 하나만 되돌리고 실패 횟수 없이 보류한다. 구동 증거, 믿는 범위, 교훈 제안, 자리 비움·아침 요약도 각각 흐름 시험이 있고, 모든 상태에서 카드·계수가 맞는지 보는 시험을 붙였다.

2026-12-12(0-B 온보딩·설정·복구 시나리오): 브랜치 `c/mock-onboard`. §27.13의 `onboard_single_claude`, `onboard_two_clis`, `onboard_no_cli`, `settings_default`, `settings_weaken_human_only`, `promote_macos`, `promote_linux`, `exit_foreground_busy`, `recovery_lease_lost`, `recovery_restart`를 더했다. 1단 확인 화면의 경로 제안(검증은 다른 회사 모델이 먼저, 한 회사뿐이면 다른 등급), CLI가 없을 때 막는 Blocker, 약하게 바꾸는 설정만 Auto에서도 사람 전용 확인을 받는 것, macOS·Linux의 2단 승격 차이, `q` 모달의 세 갈래(백그라운드, 일시정지, 전체 정지)와 그 재개 항목, 임대를 잃었거나 다시 시작했을 때의 복구 배너를 흐름 시험으로 고정했다. 전체 정지는 `main`의 `confirm_modal_human_only`처럼 `paused`·`human`·`stops`에 `all`로 보인다.

2026-12-12(0-B 홈·오케스트레이션·엿보기 시나리오): 브랜치 `c/mock-home`. §27.13의 `home_running`, `home_single_judge`, `home_metric_isolation_weak`, `home_stopped`, `peek_testing`, `orch_mixed_models`, `orch_route_skipped_login`, `orch_model_mismatch`, `orch_commander_not_yet`를 더했다. 홈의 카드별 활동 줄(증거 진행, 전제 검토 포함)과 두 열 번호 매김, 같은 회사 심판일 때의 빨간 배지와 무인 운전 거절, 지역 채점 목표에만 붙는 격리 약함 배지, `!` 전체 정지와 사람만 푸는 정지, 시도 타임라인과 원시 로그, 역할별 경로·모델 표시와 로그인 빠진 경로 건너뛰기, 요청한 모델과 실제 모델이 다를 때, 지휘자 역할이 아직 없을 때를 흐름 시험으로 고정했다. 이 영역의 모든 상태가 실제 엔진이 보낼 수 있는 상태인지(계수, 일꾼 수, 마일스톤 줄, 시도 번호 순서, 활동 줄과 카드 상태의 짝) 따로 시험한다.

2026-12-12(0-B 보류 진단·품질 전략 시나리오): 브랜치 `c/mock-hold`. §27.13의 `hold_three_strikes`, `hold_blocked`, `s4_gate_weakening`, `s4_premise_review`, `s4_premise_amendment_weaken`, `s4_proof_failed`, `s4_hillclimb_decision`, `s4_one_way_review`를 더했다. 세 번 실패한 보류는 세 탭 진단을 보이고 AI에게는 읽기 전용으로만 묻고 사람 전용 확인으로만 푼다. 막힘 보류는 실패 횟수를 늘리지 않는다. 검사 약화는 검사 코드와 파일·줄을 알림과 진단에 남긴다. 같은 관문에서 두 번 실패하면 세 번째 시도는 다른 회사 모델로 전제를 검토하고, 계획 수정은 사람이, 약하게 바꾸는 수정은 Auto에서도 사람 전용 확인을 받는다. M1 구동 증거가 실패하면 미리 보기를 막고 어떤 키로도 건너뛸 수 없다. 언덕 오르기 예산이 끝나면 더 할지 끝낼지 묻고, 되돌릴 수 없는 일은 한 키로 승인한다. 모든 상태에서 카드·계수·미리 보기 여부와 시도 번호 순서가 맞는지 시험한다.

2026-12-12(0-B 범위 조정): 브랜치 `c/zero-b-scope`. 소유자 결정대로 DESIGN §33을 고쳐, 팀 B 첫 산출물(팀 B 크레이트 뼈대, 문구 파일과 그 시험, `Ctrl+T` PTY 시험, 화면 순서)과 엔진 이식 결합 지점의 일(`orch-client` 소켓 구현과 경로 시험은 S2b, 시나리오 결합 시험은 S5b)을 0-B 밖으로 옮겼다. 완주 확인 방법(멈춤별 시나리오와 이어 달리기 시험), CI의 흔들리는 Python 시험 처리, 품질 전략 범위 메모의 빠진 항목도 적었다. §29 경계 시험의 들어오는 때도 맞췄다.

2026-12-12(0-B DisplayText 격리 시험): 브랜치 `c/contract-isolation-tests`. §33 항목 7·14. `ActionSpec`·`CommandSpec`·`TargetRef`·`StatusJson`에 `DisplayText`가 없음을 구조적으로 확인한다. 표본에 빈 값이 없는지 보는 시험, 필드를 선에서 감추는 serde 속성 금지, `schema` 기능의 `JsonSchema` 컴파일 검사를 두었다. 격리 결정으로 없앤 이름(`IsolationMode`, `IdentityChallenge`, `identity_confirm`, `sandbox`)이 계약에 나오면 실패하는 시험도 더했다. 선 모양은 바뀌지 않는다(additive 메모).

2026-12-12(0-B Mock 한도 줄): 브랜치 `c/mock-limit-rows`. §33 항목 6. Mock의 한도 줄이 늘 `derive_limit_row`에서 나오고 뒤의 시각 진행에도 남게 했다. 대본·응답의 `limit_upsert`·`limits`는 Mock이 이어 만드는 계정 목록을 바꾸고, 시나리오를 읽을 때 `derive_limit_row`가 주지 않을 줄(스냅숏의 `limits`, 관측이 있는 줄, 회사가 다른 줄, 한 묶음 안의 같은 계정)은 시나리오와 계정 이름을 단 오류로 거절한다. DESIGN §27.13에 규칙을 적었다.

2026-12-12(0-B 이어 달리기 시험): 브랜치 `c/mock-handoff-test`. §33 항목 8. 화면 0부터 자동 중단 복구까지의 멈춤을 순서대로 놓고, 멈춤마다 시나리오가 리듀서를 지나고 흐름 시험이 있으며 앞 멈춤이 끝난 목표 단계에서 시작하는지 본다. 이어지지 않는 두 곳(되돌리기, 자동 중단 복구)과 다시 재생하는 한 곳(착지)은 시험 안에 까닭과 함께 적었다.

2026-12-12(0-B 문구 키): 브랜치 `c/message-keys`(base `main`). 소유자 결정 1대로 메시지를 싣는 모든 칸에 키 묶음을 채웠다. `MessageKey`에 335개를 더했고(171 → 506), 키마다 보낼 인자 이름을 `MessageKey::args()`·`text_args()`로 정했다. 엔진 값은 `args`, 사람·모델·작업자가 쓴 글은 `text_args`(`DisplayText`, 실제 출처)로 간다. `TodoKind::R2PlaceMissing`과 그 키를 뺀 것과 `AttemptBrief.failed_tests`를 작업자 글(`Vec<DisplayText>`, origin worker)로 바꾼 것을 breaking 메모 하나에 묶어 `CONTRACT_VERSION`이 1.1이 되었고, 시나리오 65개는 모두 `contract_version` 1.0을 적는다. 설계의 시나리오 지도 759줄을 적용해 대역 키를 다 바꿨고, Mock 시험은 모든 메시지가 그 키의 인자 이름과 글 출처를 그대로 보내는지 본다. 팀 B 몫으로 남은 것은 §26.4 L2821에서 `r2_place_missing`을 빼는 것과 새 키 335개의 ko/en 문구다(`todo.r2_place_missing.title`은 넣지 않는다).

2026-12-12(0-B 목록·맵 설정과 doctor 답): 브랜치 `c/setting-lists-doctor`(base `main`, #61 뒤). `quota.save_order`(목록)와 `parser.pins`(맵)를 `SettingRow.list`·`map`, `SettingOption.entry`, 액션 `settings_set_list`·`settings_pin`으로 싣고, 질의 `doctor`의 답 `DoctorReport`·`DoctorFinding`과 점검 표 `DOCTOR_CHECKS`를 더했다. additive 메모 둘이라 `CONTRACT_VERSION`은 1.4다. 새 문구 키는 두 액션 이름 둘뿐이고(506 → 508), 선택지·점검 줄 키는 `c/message-keys`의 것을 쓴다. 소유자 결정대로 판정 다양성을 낮추는 역할 고정도 중립이고, 아낄 순서에 없는 회사는 목록 뒤·API 키 앞에 쓰며, 질의 `doctor`는 마지막 보고를 돌려주고 새 보고와 스킬 다시 훑기는 `orch doctor` 몫이다. 설정 시나리오 넷을 새 모양으로 바꾸고 `doctor_report`를 더했다. 보고가 아직 없으면 질의는 대상이 없는 질의처럼 `UnknownQuery`로 답한다. §24.4 L2247(a2)도 같은 규칙으로 고쳤다(끄기는 설정 `[o]` 6번, 다시 스캔은 `orch doctor`). 팀 B 몫은 §23.1 L2075, §23.3 L2133·L2138·L2143 네 줄(설정 `[o]` 1번은 마지막 보고를 보이고 새 점검과 스킬 다시 스캔은 `orch doctor`)과 새 키 둘의 ko/en 문구, 보고가 없을 때 `[o]` 1번에 보일 글이다. 관리 프로그램 없이 `orch doctor`가 도는 방법은 엔진 이식(S2b) 몫으로 남긴다.

2026-12-12(0-B §27.14 시나리오): 브랜치 `c/mock-27-14`. §27.14가 요구하는 Mock 시나리오 일곱(`s4_ask_ai_explain`, `s4_recommend_unseen_vendor`, `s5_undo_goal`, `s6_auto_resume_lease`, `skills_auto_matched`, `skills_host_only`, `autocomplete_ghost`)과 흐름 시험을 더했다(`doctor_report`는 `c/setting-lists-doctor`). 계약은 바꾸지 않았다. 이어 달리기 시험의 빈틈 둘(되돌리기, 자동 중단 복구)이 `s5_undo_goal`과 `s6_auto_resume_lease`로 이어져, 열한 쌍 가운데 열 쌍이 이어지고 착지만 다시 재생한다. 소유자 결정을 기다리는 해석 둘은 시나리오 설명과 시험 주석에만 적었다: `undo_goal` 뒤 착지한 목표는 `running`으로 돌아간다(#42 질문 1의 추천), 카드에서 판정만 한 회사는 아직 안 써 본 회사로 친다(U26). 브랜치에 착지한 목표를 되돌린 뒤의 브랜치 정리 안내는 문구 키가 없어(계약 빈틈) 보이지 않는다.

2026-12-12(0-B 닫음): 브랜치 `c/zero-b-closeout`. §33을 항목마다 `main`에서 감사했고, 빈틈 둘을 메운 뒤 0-B 안의 항목에 모두 표시했다. 첫째, `proof_open`의 답은 계약 시험에서 `{kind, path}`뿐이다. Mock 시험은 모든 시나리오에서 그 답이 엔진의 상태 폴더 아래 `proofs/<목표>/`의 그림 파일 하나이고, 다른 동작은 그 답을 주지 않는지 본다. 둘째, `s5_landing_branch`는 `s5_web`이 끝난 브리핑 단계에서 시작한다. 그래서 이어 달리기 시험의 열한 쌍이 모두 그대로 이어진다. 통째로 0-B 밖인 항목 둘(문구 파일, PTY)은 팀 B 첫 산출물로 남는다.

2026-12-12(0-B 소유자 결정 반영: 목표 되돌리기와 U26): 브랜치 `c/owner-decisions-undo`. 소유자가 #63의 추천(#42 질문 1 포함)을 받아들여, 시나리오 설명과 시험 주석에만 있던 해석 둘을 정한 규칙으로 적었다. `undo_goal`은 `briefing`·`landed` 목표를 `running`으로 돌리고, 되돌린 카드는 모두 실패 횟수 없이 `human_undo`로 보류하며, 착지·M1 미리 보기·안 읽은 브리핑 항목을 지운다. 착지 항목은 다음 브리핑 때 새로 생긴다. U26의 '이 카드에 아직 안 써 본 회사'는 이 카드의 어느 시도에서도 작업자로 쓰지 않은 회사이고, 판정만 한 회사도 여기에 든다. DESIGN §27.13·§27.14에 적고, 부록 A에는 U58(U32 보강)·U59(U26 보강) 두 줄을 새로 달고 U26·U32 줄 끝에 가리킴을 붙였다. 계약 빈틈이던 브랜치 정리 안내에는 additive 문구 키 `brief.landing.reverted_branch{ref}`를 더했다(508 → 509, `CONTRACT_VERSION` 1.5 → 1.6). `s5_undo_goal`은 이제 착지 배너를 이 키로 바꿔 만료 없이 띄우고, 흐름 시험이 키와 `ref`, 확인 뒤에도 배너가 살아 있는지 본다. 팀 B 몫은 §25.0 한 줄, §25.6 ② 줄, §25.5 `2` 줄과 새 키의 ko/en 문구다.

2026-12-15(문구 키 인자 정리, breaking): 브랜치 `c/message-key-args`. #64 검토에서 나온 세 가지를 계약에서 고쳤다(§27.12). 패키지 할 일 제목은 변경 종류(추가·올림·제거)마다 키가 다르고, 작업자가 준 이름과 판 조건은 작업자 글 `package` 하나로 간다. 생태계는 TUI가 `TodoItem.package`에서 그린다. 제출 제한 증거 제목은 형식이 맞았는지를 키로 나눴다(`proof.title.limit_check_format_mismatch`). 사람의 기본 브랜치 이름은 사람 글 `branch`로 착지 확인 모달과 결과 줄에 실린다. 다섯 키의 인자가 바뀌어 breaking 메모를 썼고(`CONTRACT_VERSION` 1.11 → 2.0, `MessageKey` 509 → 515), 시나리오 73개가 모두 `"2.0"`을 적는다. `s5_landing_main_refused_dirty`는 기본 브랜치가 `master`인 저장소다. 팀 B 몫은 #64 문구 파일의 새 인자와 새 키 여섯, §26.5 문구 예다.

## declared deviation
지휘관(P1b)과 한도·원격 실행(P1c)은 P1a 다음 단계로 둔다. v1의 P1 하나를 셋으로 나눈 것이다.

구현 언어(2026-12-09, 소유자 결정): DESIGN.md는 관리 프로그램을 Python으로 적었지만 다음 판부터는 Rust로 짠다. 동작(병합 조건, 판정 규칙, 카드 흐름)은 바꾸지 않고 언어만 바꾸며, 지금 Python 코드는 그 동작의 정답지로 남긴다. 설계 문서 본문의 Python 표기는 참조 구현을 가리키는 이름표로 읽는다.

v3(2026-12-04, 사용자 답): 구독이 Claude Ultra와 Gemini Pro라서 Antigravity CLI(agy) 어댑터를 P5에서 P0로 당기고, Codex를 P1 주 경로에서 뺐다. 용량은 원격 VM으로 늘린다. 같은 날 사용자가 agy는 원격 VM에서도 구독 로그인으로 쓰고 Codex는 꺼 두기로 정했다.

v4(2026-12-05, 교차 검토·보완): 수락 테스트 단독 main 병합과 자동 되돌림 충돌을 전용 ref + 원자적 병합으로 해결하고, 원격 VM의 Tailscale·사설망 송신 차단, R0 판정자 도구 잠금, Touch ID 키체인 서명을 더하고, §8.1 검사 순서와 맥 H 메모리 공식을 고쳤다. 플래그는 2026-12-05 기준 CLI 도움말(`claude 2.1.336`, `agy 1.5.24`)에 맞췄고, §19 경로·설정 스키마·CLI 명세와 P1a 자립성을 채웠다. 같은 날 사용자 제안으로 사람이 치는 명령을 `orch`(홈 화면)와 `orch stop` 둘로 줄이고 나머지는 홈 화면이 부르는 내부 명령으로 돌렸다(§18.1).

P0 원격 VM 준비 범위(2026-12-05, 검토 결과): DESIGN §19.4 3항은 원격 VM 1대 준비를 P0로 잡았지만, P0 스크립트(`scripts/provision-remote-vm.sh`)는 `orch-metrics` 계정과 24시간 기록 유닛만 만든다. 3항의 1~5(패키지·rootless docker·고정 버전 CLI, AppArmor bwrap 프로필, orch-w/agy-w 계정과 SSH 강화, orch-agent-ctl과 sudoers, 망 격리 확인)는 P1c로 옮긴다. 그때까지 수동 시험 `manual-linux-agy-token-location`, `manual-linux-r2-token-mount`와 24시간 기록의 작업자별 cgroup 부분은 agy-w 계정, rootless docker, `orch-*.service` 이름의 systemd-run 작업자 유닛을 손으로 만들어야 돌릴 수 있다. 2026-12-06 사용자 결정으로 DESIGN §14와 §19.4 3번을 이 범위에 맞췄다. 원격 호스트는 선택이 됐고, 위 수동 시험과 작업자별 cgroup 기록은 원격 호스트가 있을 때 P1c 전에 한다(§14 P1c '시작 전 확인'). 그래서 이 항목은 이제 설계와 어긋나지 않는다.
