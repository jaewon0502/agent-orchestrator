# orch-engine 이식 계획: Python 참조 구현에서 Rust로

팀 A(a2)가 엔진 쪽 크레이트(`orch-engine`, `orch-store`, `orch-adapter-claude`, `orch-adapter-agy`)를 채우는 작업 계획이다. 무엇을 어떤 순서로 옮기는지, 옮기면서 구조를 어떻게 바꾸는지(리팩터링), 어디를 빠르게 만드는지(최적화)를 적는다.

이 문서는 설계서가 아니다. 엔진이 "무엇을 하는가"는 [DESIGN.md](../../DESIGN.md)가 정하고, 이 문서는 그 동작을 바꾸지 않는다. 엔진 내부 구조는 구현하면서 정한다는 결정([DECISIONS_2026-12-09.md](../../docs/DECISIONS_2026-12-09.md) 1절 7번)대로, 여기 적은 구조는 크레이트 담당의 작업 계획이고 코드가 들어오면 코드가 정본이다. 조각이 `main`에 들어갈 때마다 이 문서의 해당 부분을 고치거나 지운다.

기준: `main` adc8b86(#39 병합 뒤), 2026-12-11.

## 1. 지금 위치

이미 Rust인 것은 계약(`orch-contract`: §27 타입, `reduce`, `derive_limit_row`, `orch status --json` 스키마), 병합 큐 상태 기계와 그 모델(`orch-mergeq`, `orch-mergeq-model`, Python 비교 시험 포함), 동기식 `EngineClient` trait(`orch-client`), Mock 엔진과 시나리오(`orch-mock`), 의존 방향 검사(`xtask check-deps`)다. `orch-engine`, `orch-store`, `orch-harness`, 두 어댑터, `orch` 실행 파일은 아직 빈 뼈대다.

Python 참조 구현은 모듈 100개, 67,247줄이다. 갈 곳별로 나누면 이렇다(`src/orch/` 기준, 빈 줄과 주석 포함).

| 갈 곳 | 줄 수 | 내용 |
|---|---:|---|
| `orch-engine` | 41,125 | 관리 루프(`manager/`), 시도·파이프라인·판정, 검사, git, 프로세스, 측정, 설정 |
| `orch-harness`, 어댑터 | 7,270 | 정규화 이벤트(`types.py`), 어댑터 기반, claude·agy, CLI 사본 따라가기 |
| `orch-store` | 3,090 | SQLite 스키마·이전(`store/db.py`), 질의(`store/repo.py`) |
| `orch` 실행 파일, `orch-client` | 1,081 | 서브명령, `status`·`stop` 경로 |
| 이미 Rust에 있음 | 2,709 | `ids.py`, `model.py`, `human/protocol.py`, `mergeq.py`, `human/client.py` |
| 팀 B 화면이 대신함 | 4,238 | `cli/home.py`, `cli/setup.py`, `human/render.py`, `human/wordtable.py` 등 |
| 개발 도구 | 6,666 | `dev/`(P0 적합성·유료 시험 도구). 6절 질문 2 |
| P1b·P1c로 미룸 | 1,068 | `mcp/`, `runners/remote.py` |

팀 A가 옮길 몫은 약 5만 1천 줄이다. 이 가운데 2026-12-09 격리 결정으로 줄어드는 것이 있다. R2 Docker 검사 자리(`manager/r2places.py` 1,183줄)는 로컬 검사 실행기로 바뀌고, `runners/docker.py`(659줄)는 대회용 채점만 남으며, 확인 코드(`human/identity.py` 321줄)는 `ConfirmChallenge` Enter 확인으로 작아진다.

## 2. 순서: 결합 지점에 맞춘 조각

[CONTRIBUTING.md](../../CONTRIBUTING.md) '첫 Rust 판 순서와 결합 지점'의 세 지점에 맞춰 자른다. 결합 지점 1을 기다리는 팀 B가 있으므로 그 경로를 먼저 연다.

**S0. 엔진 쪽 외부 의존성과 하네스 타입 (`c/`, 공유).** `c/rust-workspace`가 크레이트 사이 의존을 미리 다 적어 둔 것처럼, 엔진 쪽 크레이트가 쓸 외부 크레이트(5절)를 한 번에 선언한다. 그래야 a2 브랜치에서 `Cargo.lock`이 바뀌지 않는다. 같은 PR에 `types.py`의 정규화 이벤트(`Init`, `Text`, `ToolUse`, `ToolResult`, `RateLimit`, `ApiRetry`, `Result`, `Compaction`, `Error`, `Unknown`, `ErrorKind`, `RateStatus`, `Problem`, `Usage`)를 `orch-harness`로 옮기고(`Outcome`은 이미 `orch-contract`에 있다), `store/db.py`의 이전 V1~V3 DDL을 `crates/orch-store/migrations/`에 그대로 옮긴다. 둘 다 계약 레인이라 변경 메모가 붙는다. V4(§32.1)는 그 표를 쓰는 기능과 함께 따로 낸다.

**S1. `orch-store` (a2).** DB 열기(WAL, `busy_timeout`, `synchronous` FULL 유지), 이전 적용, 결합 지점 1에 필요한 읽기 질의(목표·카드·시도·이벤트·정지·보류)부터 옮긴다. 관리 루프가 쓰는 쓰기 질의는 S5에서 그 기능과 함께 옮긴다.

**S2. 결합 지점 1, 상태 읽기 (a2).** 관리 프로그램 시동(잠금 파일 `flock`, 심장 박동 파일, DB), 사람용 소켓 서버(`ux_hello`, `ux_subscribe`, `ux_lease`, `ux_query`와 `stop`·`pause` 같은 정지 계열 액션 먼저), 피어 검사(`peercheck.py`), `Snapshot`·`UxEvent` 생성기(`uxview`, 참조 없음), `orch status`·`orch stop` 경로. 결합 시험은 `crates/orch/tests/coupling_status.rs`다.

**S3. 입출력 없는 판단 묶음 (a2).** Python에서도 이미 순수 함수인 것들을 1:1로 옮기고 Python 비교 시험(7절)을 붙인다: `problem_codes`, `classify`, `redact`, `sizing`, `admission`(덜어내기 대상 고르기 포함), `router`의 선택, `acceptance`, `checks/junit`, `checks/criteria`, `protected`, `handoff`(작업자 지시문), `cards`(카드 검사).

**S4. 입출력 셸 (a2).** `gitops`, `proc`·`session`·`watchdog`·`selfdeadline`, `measure/`(mac, linux, record), `launchd`와 플랫폼 경계(§27.11), `cliver`·`agyhome`·`homelock`·`settings_watch`, claude·agy 어댑터(녹화 fixture로 시험), 로컬 검사 실행기(`runners/local`, 새로 만듦), `envbuild`.

**S5. 관리 루프 조립, 결합 지점 2 (a2).** `attempt`, `pipeline`, `judge`, `manager/`(core, schedule, checking, judging, merging, ops, recovery, repos, places, setup_checks, watch)를 3절 구조로 조립한다. 가짜 CLI(Rust)로 목표 하나가 화면 0부터 `main` 병합까지 간다. `tests/e2e/`의 흐름을 Rust 결합 시험으로 옮긴다.

**S6. 결합 지점 3, 실제 CLI.** 유료 시험은 사람이 자기 계정으로 돌린다. 이것이 끝나면 Python 판을 지우는 PR을 따로 낸다([RUST_ARCHITECTURE.md](../../docs/RUST_ARCHITECTURE.md) 7절).

## 3. 리팩터링: 동작은 그대로, 구조만 바꾼다

동작의 정답지는 Python이다. 아래는 구조를 바꾸는 것이고, 바꾼 뒤에도 같은 입력에 같은 결과가 나와야 한다(7절 비교 시험).

**R1. 믹스인 7개짜리 한 객체를 하위 시스템으로 나눈다.** Python의 `Manager`는 `ScheduleMixin`, `CheckMixin`, `JudgeMixin`, `MergeMixin`, `OpsMixin`, `RecoveryMixin`, `SetupChecksMixin`을 한데 물려받아 `manager/` 아래 1만 1천여 줄이 `self` 하나로 모든 상태를 나눠 쓴다. 어느 단계든 어느 필드든 건드릴 수 있어서 단계 사이의 결합이 코드에 드러나지 않는다. Rust에서는 `Engine`이 하위 시스템 구조체(카드 배치, 검사, 판정, 병합, 측정, CLI 따라가기 등)를 갖고, 각 단계 함수는 자기가 쓰는 필드만 빌려 받는다. 경계는 빌림 검사기가 지킨다. `tick()`의 단계 순서와 "한 단계가 실패해도 나머지 단계는 돈다"는 규칙(`manager/core.py`의 `tick` 설명)은 그대로 둔다.

**R2. 판단은 입출력 없는 코어로, 실행은 셸로.** `orch-mergeq`가 이미 보인 방식이다. 관찰한 사실과 지금 시각을 넣으면 남길 기록과 할 일을 돌려주는 함수로 판단을 뗀다. 판단이 빽빽한 곳에만 쓴다: 결과 분류, 입장 심사와 덜어내기, 라우터 선택과 대체, 다음 카드 고르기, 재시작 복구, 판정 배치, CLI 따라가기·되돌리기, 감시 규칙. 그러면 스레드·git·프로세스 없이 결정적으로 시험하고, 같은 사실을 Python에 넣어 비교하고, 순서가 문제 되는 곳(복구 × 덜어내기 × 정지)에는 `orch-mergeq-model` 같은 전수 탐색을 붙일 수 있다. 출력 해석이나 git 호출처럼 입출력이 본업인 코드는 그냥 둔다.

**R3. 작업 스레드가 보내는 것은 클로저가 아니라 타입 있는 메시지.** Python은 작업 스레드가 `post(callback)`으로 메인 스레드에서 돌 클로저를 보낸다. Rust에서는 `enum Inbox { AttemptEnded, JudgeEnded, CheckEnded, CliFollow, AgyLogin, Human { request, reply } … }`를 `std::sync::mpsc`로 보낸다. DB를 쓰는 것은 여전히 메인 스레드 하나다(§2.2). 받은 메시지와 시계만 있으면 한 세션을 그대로 다시 돌릴 수 있어, 나중에 기록·재생 디버깅을 붙일 자리가 생긴다.

**R4. 주입하던 함수는 trait으로.** Python은 `footprint`, `peer_check`, `awake`, `identity`, 시계를 호출 가능한 값으로 넣는다. Rust에서는 `Clock`, `Measure`, `Spawner`, `Git` trait과 계약에 이미 있는 플랫폼 trait(§27.11)을 쓴다. 시험은 가짜 구현으로 돌고, 진짜 `claude`·`codex`·`agy`는 부르지 않는다.

**R5. 엔진은 한국어 문장을 만들지 않는다.** Python 엔진은 `text_ko`, `MSG_LOCKED`, "메모리 압박으로 덜어냄" 같은 화면 문장을 직접 만든다. v5 계약에서 엔진은 문구 키와 인자(`MessageRef`, `DisplayText`)만 보내고 글은 TUI가 로케일로 만든다. 엔진 로그는 영어다. "엔진 소스에 한글 리터럴 없음"은 사람이 기억할 규칙이 아니라 검사로 둔다(DESIGN §0): `orch-engine/src`에 한글 문자열 리터럴이 있으면 실패하는 시험을 S2에 넣는다.

**R6. 에러.** Python은 단계마다 `Exception`을 넓게 잡는다. Rust에서는 하위 시스템마다 에러 열거형을 두고 단계 함수가 `Result`를 돌려준다. DB 트랜잭션은 `Transaction`이 커밋 없이 버려지면 되돌아가므로 Python의 `rollback` 호출이 필요 없다. 작업 스레드의 panic은 스레드 경계에서 받아 Python의 "manager thread failed" 로그와 같이 남긴다.

**R7. 정규식에서 lookaround를 걷어낸다.** `redact.py`는 앞뒤 경계를 `(?<![A-Za-z0-9_\-])`, `(?![A-Za-z0-9])` 같은 lookaround로, `peercheck.py`는 앱 이름을 `(?P=app)` 역참조로 잡는다. Rust `regex`는 선형 시간을 보장하는 대신 둘 다 지원하지 않는다. 경계는 일치한 자리의 앞뒤 글자를 코드로 확인하고, 역참조는 경로를 조각으로 나눠 비교한다. 비밀값 패턴 전부를 `RegexSet` 한 번으로 훑으면 패턴마다 글을 다시 읽지 않아도 된다. `redact`는 작업자가 낸 믿을 수 없는 글을 읽으므로, 선형 시간 엔진으로 바꾸면 되돌이 폭주(catastrophic backtracking) 위험도 같이 없어진다. 비교 시험은 기존 `redact` 시험의 사례를 그대로 쓴다.

**R8. 설정 검증.** `control/schema.py`(877줄)는 `tomllib`이 준 사전을 손으로 검사한다. Rust에서는 `#[serde(deny_unknown_fields)]` 구조체로 읽고 값 사이의 규칙만 검증 함수로 남긴다. 오류는 문제 코드와 문구 키로 낸다.

**R9. 옮기지 않는 것.** 2026-12-09 격리 결정으로 없앤 것(Claude 작업자 샌드박스 설정, 빈 `CLAUDE_CONFIG_DIR`, 확인 코드와 시도 횟수, R2 Docker 검사, 키 유출 자동 대응, 원격 작업자 계정 분리), 팀 B 화면이 대신하는 Python 화면 코드, P1b의 `mcp/`. 옮기다가 이 코드에만 쓰이는 분기를 만나면 옮기지 않고 PR 본문에 적는다.

## 4. 최적화: 재고 나서 바꾼다

원칙은 셋이다. 먼저 재고 바꾼다. 동작은 Python과 같게 둔다. 숫자 없이 들어오는 최적화는 없다: PR 본문에 전후 숫자와 잰 방법을 적는다.

오늘 잰 기준값(이 맥, Python 3.14.8, `.venv`): `orch status`·`stop`이 지나는 `orch.cli.commands`를 import하는 데 누적 108ms(`-X importtime`), 실행 시간 최소 0.12초가 든다. 이 경로가 `human.server`, `launchd`, `owner_names`까지 끌어온다. `orch.manager.core` import는 0.17초다. 맨 인터프리터 시동은 0.01초다.

**O1. `orch status`·`orch stop` 시동.** Rust 실행 파일에서 이 경로는 `orch-client`만 부른다(RUST_ARCHITECTURE 4절). 목표는 관리 프로그램이 떠 있을 때 20회 실행 중앙값 20ms 미만이다.

**O2. 맥 측정 샘플에서 프로세스를 띄우지 않는다.** Python은 샘플마다 `/usr/bin/vm_stat`, `/usr/sbin/sysctl`(설정에 따라 `ps`도)을 띄워 글을 해석한다(작업별 메모리는 이미 `ctypes`로 `proc_pid_rusage`를 부른다). Rust에서는 `host_statistics64`, `sysctlbyname`, `proc_pid_rusage`를 직접 부른다. 메모리 압박을 재려고 프로세스를 띄우면 그 자체가 재는 값을 흔든다. 글 해석기는 녹화한 출력으로 계산 결과(여유, 속도)를 비교하는 시험에만 남긴다. Linux는 지금처럼 `/proc`와 cgroup 파일을 읽는다. 재는 것: 샘플 한 번의 지연 p50·p99, 대기 상태 한 시간의 CPU 시간.

**O3. 틱마다 DB를 묻지 않는다.** Python 루프는 `tick_s` 1초마다(일이 생기면 더 일찍) 돌고, 단계들이 매번 DB를 질의한다. 심장 박동이 낡았다고 보는 기준은 180초(`manager/watch.py`의 `STALE_S`)이지만, 정지 파일 확인 같은 바깥 입력을 틱에서 보므로 1초 주기는 그대로 둔다. 줄일 것은 틱 한 번의 비용이다. DB를 쓰는 것이 관리 프로그램 하나뿐이라 엔진은 모든 변경을 안다. 그래서 목표·카드·시도·보류의 메모리 투영을 들고, 쓸 때는 DB에 먼저 커밋한 뒤 투영을 고친다. 틱 안의 읽기는 투영에서 한다. 재시작하면 투영은 DB에서 다시 만든다. 재는 것: 대기 상태와 작업 N개일 때 틱 한 번의 시간, 틱당 SQL 문 수.

**O4. 스냅숏과 이벤트는 쓰는 자리에서 낸다.** `Snapshot`은 O3의 투영에서 만들고, `UxEvent`는 DB에 쓰는 같은 트랜잭션 경계에서 낸다. 그래서 `seq`는 커밋 순서와 같게 오르고, DB를 주기적으로 비교해 변화를 찾지 않는다. 구독자는 메모리 큐에서 이벤트를 받고, 5초마다 오는 `ux_lease`는 DB를 건드리지 않는다.

**O5. git 호출 수를 먼저 센다.** git은 계속 CLI로 부른다. 사람의 git 설정과 훅, 그리고 `orch-mergeq-model`이 검증한 CAS 의미를 그대로 지키기 위해서다. libgit2나 gix를 들이면 큰 의존성과 함께 모델이 보지 않는 두 번째 ref·잠금 구현이 생긴다. Python은 이미 `cat-file --batch`를 한 프로세스로 쓰는 곳이 있으니, 남은 단발 호출(`cat-file -e`, 단발 `update-ref` 등)이 시도 한 번·병합 한 번에 몇 번인지 가짜 `Git`으로 센 뒤에 줄인다. 줄이는 수단은 `cat-file --batch-check` 재사용과 `update-ref --stdin`의 트랜잭션이다. `Git` trait 뒤에 두어 나중에 구현을 바꿀 수 있게 한다.

**O6. 작업자 출력 읽기.** Python은 자식 프로세스마다 stdout·stderr·stdin 스레드 셋을 둔다. 동시 작업자가 수십 개라 Rust에서도 같은 스레드 구조로 충분하다. 다른 점은 둘이다. 줄을 `read_until`로 읽되 한 줄 길이에 상한을 두어 폭주한 CLI가 메모리를 다 먹지 못하게 하고, Claude stream-json은 필요한 칸만 빌려 읽는 구조체로 해석하며 모르는 종류는 `Unknown`으로 넘긴다. 작업자 수가 늘어 스레드 수가 문제로 재어지면 그때 poll 루프 하나로 바꾼다.

**O7. 상주 메모리.** Python 관리 프로그램의 대기 RSS와 작업 N개일 때 RSS를 S2 전에 재어 이 표에 적고, Rust 판을 같은 방법으로 잰다. 목표 숫자는 첫 측정 뒤에 정한다.

| 항목 | Python 기준 | Rust 목표 | 잰 방법 |
|---|---|---|---|
| O1 status 시동 | import 108ms, 실행 0.12초 이상 | 중앙값 20ms 미만 | 20회 실행 중앙값 |
| O2 측정 샘플 | 샘플마다 프로세스 2~3개 | 프로세스 0개 | 샘플 지연 p50·p99 |
| O3 틱 비용 | 미측정 | 첫 측정 뒤 | 틱 시간, 틱당 SQL 수 |
| O5 git 호출 | 미측정 | 첫 측정 뒤 | 시도·병합당 git 프로세스 수 |
| O7 상주 메모리 | 미측정 | 첫 측정 뒤 | 대기·작업 N개 RSS |

## 5. 외부 의존성 (S0의 `c/` PR로 선언)

버전은 S0 PR에서 고정한다. 비동기 런타임은 들이지 않는다. `EngineClient`가 이미 동기식이고 동시 작업자는 수십 개이며, Python도 스레드와 큐로 돌았다. 표준 라이브러리의 스레드, `mpsc`, `UnixListener`로 충분하다.

| Python 표준 라이브러리 | Rust | 쓰는 크레이트 | 이유 |
|---|---|---|---|
| `sqlite3` | `rusqlite`(`bundled`) | store(읽기 전용 status는 client가 store를 거쳐 연다) | 맥과 Linux에서 같은 SQLite 판을 쓴다 |
| `json` | `serde`, `serde_json`(이미 workspace에 있음) | engine, store, harness, 어댑터 | |
| `tomllib` | `toml` | engine | 설정, 크기 규칙, 보호 파일 |
| `re` | `regex` | engine, 어댑터 | 선형 시간. lookaround는 코드로(R7) |
| `os`, `fcntl`, `signal`, `ctypes`, `termios` | `libc` | engine, 어댑터 | `flock`, 프로세스 그룹, 신호, `sysctl`, `proc_pid_rusage`. unsafe는 크레이트마다 `sys` 모듈 하나에 가둔다 |
| `hashlib.sha256` | `sha2` | engine | 카드·수락 테스트 고정, 환경 캐시 키 |
| `xml.etree`(JUnit) | `quick-xml` | engine | 스트리밍 해석. `<!DOCTYPE`·`<!ENTITY`를 해석 전에 거절하는 Python 규칙은 그대로 옮긴다 |
| `unicodedata.normalize`(NFC·NFD·NFKC) | `unicode-normalization` | engine, claude 어댑터 | 작업자 글 정리(NFKC), 경로 이름 비교(NFC·NFD) |
| `threading`, `queue`, `select`, `socket` | 표준 라이브러리 | engine | |
| `secrets` | 표준 라이브러리(`/dev/urandom`) | engine | 크레이트를 더하지 않는다 |
| `ast`, `tokenize` | 미정 | engine | 6절 질문 1 |
| `tarfile`, `plistlib`, `difflib`, `shlex`, `base64`, `uuid` | 그 조각에서 정함 | engine | 대부분 손으로 쓰거나 작은 크레이트 |

## 6. 열린 질문

1. **대상 저장소의 Python 소스 분석.** `checks/static.py`(1,354줄)와 `acceptance.py`는 사람 저장소의 Python 파일을 `ast`로 해석한다. 선택지는 셋이다. (가) crates.io의 Python 해석기 크레이트: 새 문법에서 Python과 어긋날 위험이 있다. (나) 대상 저장소의 `python3`를 `-I -S`로 띄워 엔진이 싣고 다니는 작은 검사 스크립트로 `ast`를 돌린다: `ast` 의미가 정확히 같고, Python 판이 이미 'R2의 Python이 관리 프로그램 것보다 새로우면 해석 못 함'(`python_unparsable`)을 걱정한 문제가 줄어든다. 저장소 코드는 실행하지 않지만 `-I -S`가 빠지면 가상 환경의 `.pth`가 돌 수 있으므로 이것을 시험으로 막는다. (다) tree-sitter-python: C 빌드가 붙는다. S3에서 정하며 (나)를 먼저 검토한다.
2. **P0 적합성·유료 시험 도구(`dev/`, 6,666줄).** CLI 동작을 보는 시험이라 언어와 상관없다. Python 판을 지울 때까지는 `orch-p0`를 그대로 쓰고, 지우는 PR 전에 `xtask`나 숨은 서브명령으로 옮긴다.
3. **2026-12-07 점검에서 남은 소유자 결정 넷**(card_problem 보류의 unhold 거절, `blocked` 시도를 판정으로 보낼지, 단계 사다리 모양, 빈 후보의 수락 테스트만 병합)은 S5에서 다시 꺼낸다.

## 7. 검증

- 모든 조각: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test --workspace --locked`, `xtask check-deps`, 그리고 Python `./verify.sh`(참조 구현은 지울 때까지 초록이어야 한다).
- 판단 코어(S3, R2): `crates/orch-mergeq/tests/python_parity.rs`와 같은 방식이다. 크레이트의 `tests/parity/driver.py`가 얼린 참조 구현을 import하고, Rust 시험이 같은 사례를 양쪽에 넣어 결과 칸을 비교한다. `python3`가 없거나 참조를 import하지 못하면 이유를 내고 실패하며 건너뛰지 않는다. 주고받는 형식은 JSON 한 줄씩으로 통일해 모듈마다 드라이버를 새로 짜지 않게 한다.
- `orch-store`: Python이 이전을 적용한 DB와 Rust가 적용한 DB의 `sqlite_master`가 같은지 본다.
- 어댑터: `tests/fixtures/recorded/`의 녹화 출력. CLI가 실제로 낸 글이라 그대로 쓴다.
- 결합 지점마다 `crates/orch/tests/coupling*` 결합 시험이 `main`에서 통과해야 다음 지점으로 간다.
- 최적화(4절): 전후 숫자가 PR 본문에 있어야 한다.
