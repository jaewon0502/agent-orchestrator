# Rust 구조: 크레이트 경계와 계약 표기

2026-12-09 소유자 결정([DECISIONS_2026-12-09.md](DECISIONS_2026-12-09.md) 1절)으로 앞으로 새로 짜는 코드는 전부 Rust다. 이 문서는 Cargo workspace를 어떤 크레이트로 나누는지, 누가 어느 크레이트를 맡는지, 설계 문서의 계약 스케치를 Rust로 어떻게 옮기는지 정한다. workspace는 0-B([DESIGN.md](../DESIGN.md) §33)에서 이 문서대로 만든다.

## 1. 원칙

1. 크레이트는 셋 중 하나에 해당할 때만 따로 뗀다. 이 기준이 없으면 크레이트가 끝없이 잘게 쪼개진다.
   - 담당이 다를 때
   - 의존을 막아야 할 때(예: 화면이 엔진 내부를 쓰지 못하게)
   - 입출력 없는 순수 로직을 따로 검사하고 싶을 때
2. 설계 문서는 "무엇을 하는가"(병합 조건, 판정 규칙, 카드 흐름, 화면에 보일 것)를 정한다. 크레이트 안의 모듈 구성, 비동기 구조, 에러 타입 같은 "어떻게 짜는가"는 그 크레이트 담당이 구현하면서 정한다.
3. 경계는 사람의 기억이 아니라 코드로 지킨다(DESIGN §0 '코드로 강제하는 원칙'). 의존 금지는 Cargo와 `xtask`의 의존 방향 검사가, 레인은 `lanes.toml`이 지킨다(5절, 8절).

## 2. 배치

```
Cargo.toml                (workspace)
crates/
  orch-contract/          화면 ↔ 엔진 계약
  orch-client/            사람용 소켓 클라이언트, orch stop·status
  orch-mock/              가짜 엔진과 화면별 시나리오
  orch-tui/               Ratatui 화면
  orch-engine/            관리 프로그램
  orch-store/             SQLite 스키마·이전·질의
  orch-mergeq/            병합 큐 순수 상태 기계
  orch-mergeq-model/      병합 큐 전수 탐색 시험 (옛 model/을 옮김)
  orch-harness/           CLI 어댑터 공통 trait
  orch-adapter-claude/
  orch-adapter-agy/
  orch-adapter-codex/
  orch/                   실행 파일
xtask/                    저장소 도구
```

지휘관(P1b)은 Rust 첫 판 범위 밖이라 지금은 크레이트를 만들지 않는다. P1b를 시작할 때 `orch-commander`를 더하고 이 문서를 고친다.

## 3. 크레이트

엔진과 화면 모두 팀 B가 맡는다. 화면은 2026-12-10에 정했고, 엔진은 팀 A가 2-alpha까지 짓고 #94로 팀 B의 `b4`에 넘겼다([DECISIONS_2026-12-09.md](DECISIONS_2026-12-09.md) 6절 1번, 7절. 협업 규칙은 [CONTRIBUTING.md](../CONTRIBUTING.md)). 유료 시험은 어댑터 레인과 상관없이 자기 계정으로만 돌린다(CONTRIBUTING.md '유료 시험과 녹화'). 레인 열은 `lanes.toml`의 값이다.

| 크레이트 | 하는 일 | 담당 | 레인 |
|---|---|---|---|
| `orch-contract` | 화면과 엔진이 주고받는 타입(`Snapshot`, `UxEvent`, `ActionRequest`, `TodoKind`, `DisplayText` 등, DESIGN §27), 순수 리듀서 `reduce`, 순수 도우미 `derive_limit_row`, `orch status --json`의 모양과 JSON Schema | 공유 | contract |
| `orch-client` | 사람용 소켓 프로토콜의 클라이언트, `EngineClient` trait, `orch stop`·`orch status` 경로 | 공유 | infra |
| `orch-mock` | `EngineClient`를 구현한 가짜 엔진과 시나리오 JSON(DESIGN §27.13). 시나리오(`scenarios/`)는 실제 엔진이 낼 수 있는 흐름이라 엔진 담당이 엔진 동작과 함께 고친다 | 가짜 엔진 코드는 공유, 시나리오는 엔진 담당(팀 B) | infra, 시나리오는 b4 |
| `orch-tui` | Ratatui 화면 전부: 온보딩, 설정, 화면 0~5, 홈, 모달, 입력 칸, 로케일 | 화면 담당(팀 B) | b3 |
| `orch-engine` | 관리 프로그램: 카드 접수, 라우터, 입장 심사와 측정, 감시, 결정적 검사, 판정, 병합 실행(git), 착지, 사람용 소켓 서버, 플랫폼 경계(데몬, 알림, 비밀값) | 엔진 담당(팀 B) | b4 |
| `orch-store` | SQLite 스키마, 덧붙이기만 하는 이전, 질의. 엔진만 쓰고 `orch status`는 읽기 전용으로 연다 | 엔진 담당(팀 B). 이전(`migrations/`)은 공유 | b4, 이전은 contract |
| `orch-mergeq` | 병합 큐의 2단계 기록(COMMITTING → CAS → MERGED)과 복구를 입출력 없는 상태 기계로 | 엔진 담당(팀 B) | b4 |
| `orch-mergeq-model` | `orch-mergeq`를 직접 불러 멈춤·바깥 잠금·사람 커밋의 모든 순서를 훑는 시험 | 엔진 담당(팀 B) | b4 |
| `orch-harness` | CLI 어댑터가 구현하는 trait, 결과 분류, 한도 신호와 정규화한 이벤트 타입, 하네스 등록표 | 공유 | contract |
| `orch-adapter-claude`, `orch-adapter-agy` | 각 CLI 띄우기, 출력 해석, 버전 따라가기 | 엔진 담당(팀 B) | b4 |
| `orch-adapter-codex` | Codex 띄우기, 출력 해석, ChatGPT 로그인 홈 | 팀 B | b2 |
| `orch` | 실행 파일. 서브명령을 나누고 어댑터를 엔진에 꽂는다. 엔진과 TUI를 함께 부를 수 있는 유일한 크레이트라 결합 시험(`tests/coupling*`, DESIGN §29 경계 시험 3)이 여기 있다 | 공유(얇게 유지), 결합 시험은 엔진 담당(팀 B) | infra, 결합 시험은 b4 |
| `xtask` | 저장소 도구: 의존 방향 검사, `status --json` 스키마 생성, 녹화 가리기, 레인 검사(옮길 때) | 공유 | infra |

## 4. 실행 파일과 프로세스

- 실행 파일은 `orch` 하나다. `orch`(TUI), `orch stop`, `orch status [--json]`, `orch doctor`, 입력 칸과 같은 `orch "문장"`, 관리 프로그램을 띄우는 숨은 서브명령을 가진다.
- TUI와 관리 프로그램은 늘 다른 프로세스다(DESIGN §22.3 그대로). TUI가 죽어도 일은 이어지고, DB를 쓰는 것은 관리 프로그램 하나뿐이다.
- `orch stop`과 `orch status`는 `orch-client`만 부르고 TUI도 엔진도 초기화하지 않는다. 터미널을 raw 모드로 바꾸지 않고 모델도 부르지 않는다(DESIGN §31 I3). Python 판에서 "import하지 않는지" 시험하던 것을 Rust에서는 "그 경로가 무엇을 부르는가"로 시험한다.

## 5. 의존 방향

```
orch (실행 파일)
 ├─> orch-tui ─────> orch-client ─> orch-contract
 │       └─────────────────────────> orch-contract
 ├─> orch-client
 ├─> orch-contract
 ├─> orch-engine ─┬> orch-contract
 │                ├> orch-store
 │                ├> orch-mergeq
 │                └> orch-harness
 └─> orch-adapter-{claude,agy,codex} ─> orch-harness

orch-client ─> orch-store (관리 프로그램이 없을 때 status를 읽기 전용 DB로 만든다)
orch-mock ──> orch-client, orch-contract
orch-mergeq-model ─> orch-mergeq

시험 의존만:
orch-tui ··> orch-mock
orch ······> orch-mock, orch-store (결합 시험이 시험 DB 위에 엔진을 띄우고 Mock 시나리오를 재생한다)
```

어댑터는 엔진이 아니라 실행 파일이 엔진에 꽂는다. 그래서 엔진 시험은 가짜 어댑터로 돌고, 팀 B가 Codex 크레이트를 고쳐도 엔진 코드는 바뀌지 않는다.

**금지 규칙**

1. `orch-tui`는 `orch-contract`와 `orch-client`만 의존한다(`orch-mock`은 시험 의존으로만). 엔진, DB, 어댑터는 쓸 수 없다.
2. `orch-contract`는 다른 orch 크레이트에 의존하지 않고, 비동기 런타임이나 DB 크레이트도 쓰지 않는다. 외부 크레이트는 직렬화(serde, serde_json)만 쓴다. 예외는 `orch status --json`의 JSON Schema를 만드는 `schemars` 하나이고, `orch-contract`의 선택 기능 `schema`로만 들어오며 이 기능은 `xtask`만 켠다. `schemars`에 직접 의존하는 크레이트는 `orch-contract` 하나뿐이다. `xtask`도 `schemars`를 따로 의존하지 않고 `orch-contract`의 `schema` 기능을 거쳐 쓴다.
3. `orch-mergeq`는 표준 라이브러리만 쓴다. 파일, 프로세스, 시계, git을 부르지 않는다.
4. 어댑터 크레이트는 `orch-engine`과 `orch-store`에 의존하지 않는다.
5. `orch-engine`은 `orch-tui`에 의존하지 않는다.

**강제:** Cargo.toml에 없는 크레이트를 쓰면 컴파일이 실패한다. 누가 의존성 한 줄을 더해 이 규칙을 뚫는 것은 `xtask`가 `cargo metadata`로 의존 그래프를 읽어 위 표와 맞는지 CI에서 확인해 막는다. DESIGN §29의 Python import 경계 시험 1~3을 이 검사가 대신한다. 그래프와 금지 규칙은 이 작업 공간의 경로 의존성만 보므로, orch 크레이트(`orch`, `orch-*`, `xtask`)를 git이나 저장소에서 가져오는 의존성은 그 자체로 실패한다(가져오면 위 규칙을 비켜 간다). 경로 의존성도 작업 공간 멤버의 폴더만 가리킬 수 있고, orch 크레이트는 이름이 같은 멤버의 폴더에서만 온다. 멤버가 아닌 경로 크레이트(루트 Cargo.toml의 `exclude`로 뺀 폴더나 저장소 밖 폴더)는 검사가 그 의존성을 읽지 못하므로, 그 크레이트를 거치면 위 규칙을 비켜 갈 수 있기 때문이다. 멤버의 Cargo.toml에 드러나지 않는 간접 의존과 `[patch]`는 커밋된 `Cargo.lock`으로 확인한다. `Cargo.lock`에 git이나 저장소에서 온 orch 크레이트가 있거나, 경로에서 온 패키지 가운데 멤버가 아닌 것이 있거나, 멤버가 경로 패키지로 꼭 한 번씩 들어 있지 않으면 실패한다. `--locked`는 `Cargo.lock`의 글자가 아니라 Cargo가 읽어 낸 그래프를 비교하므로, 검사는 Cargo가 쓰는 모양의 줄만 받고 그 밖의 줄이 하나라도 있으면 실패한다. 두 검사 모두 네트워크 없이 돈다.

## 6. 계약 표기 번역 규칙

DESIGN §27의 계약 스케치는 Python 문법을 빌린 필드 수준 표기다. 0-B는 이 표기를 아래 규칙으로 `orch-contract`의 Rust 타입으로 옮긴다. 스케치를 Rust로 다시 쓰지는 않는다. 필드 이름, 의미, 열거형 값이 정본이고 표기는 그릇이다.

| 스케치 | Rust |
|---|---|
| `class X:`(설명에 `frozen=True, kw_only=True`) | 공개 필드를 가진 `struct`. `#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]`, `#[serde(deny_unknown_fields)]` |
| `class X(StrEnum)` | `enum`. 값은 `#[serde(rename_all = "snake_case")]`나 `#[serde(rename = "...")]`로 스케치의 문자열 값과 같게. 계약 열거형은 `#[non_exhaustive]` |
| `X \| None` | `Option<X>`(JSON `null`) |
| `tuple[X, ...]` | `Vec<X>`(JSON 배열) |
| `Mapping[K, X]`, `dict[K, X]` | `BTreeMap<K, X>`(키는 `String`이나 계약 열거형, 직렬화 순서 고정). 읽을 때는 같은 키가 두 번 오면 오류를 내는 맵 역직렬화(`deserialize_with`)를 단다. 기본 `BTreeMap`은 마지막 값만 남기고 오류를 내지 않는다. 스케치의 맵 필드 전부(`MessageRef.args`, `DisplayText` 인자, `VerificationSpec.red_on_base` 등)에 단다 |
| 태그 유니언(변형마다 `kind`) | `#[serde(tag = "kind")]`을 단 `enum` |
| `Protocol` | `trait` |
| 시각 `*_at: float`(epoch 초) | `f64` |
| 길이 `*_s: int`(초) | `u64` |
| 비동기 반복자(`events(since_seq)`) | `orch-client`의 스트림. 계약 크레이트에는 비동기 런타임을 두지 않는다 |

- 계약 열거형의 `#[non_exhaustive]` 덕분에 멤버를 더해도 다른 쪽 `match`가 깨지지 않는다. "레인 브랜치에서는 열거형 멤버 추가만" 규칙(CONTRIBUTING.md '계약과 공유 목록')이 언어 차원에서 자연스럽게 지켜진다.
- JSON 규칙(모르는 키, 빠진 필수 키, NaN·Infinity, 중복 키는 디코드 오류)은 DESIGN §27.1 그대로이고, 0-B의 왕복 시험이 serde 설정으로 실제로 그렇게 되는지 확인한다. 중복 키는 두 곳을 따로 본다. 구조체 필드의 중복은 serde derive가 거절하지만, 맵 안 키의 중복은 `deny_unknown_fields`가 막지 못하므로 위 표의 맵 역직렬화가 맡는다. 시험은 둘 다 넣는다.
- `CONTRACT_VERSION`은 지금처럼 변경 메모(`kind: additive` 또는 `kind: breaking`)에서 계산한다. 메모 폴더는 `crates/orch-contract/changes/`다.

## 7. Python 참조 구현과의 관계

- `src/orch/`와 Python 시험은 동작의 정답지다. 새 기능을 넣지 않고 고치지도 않는다.
- Rust 판은 같은 e2e 시나리오(`tests/e2e/`의 흐름)와 녹화 fixture(`tests/fixtures/recorded/`)로 시험한다. 녹화는 CLI가 실제로 낸 출력이라 언어와 상관없이 그대로 쓴다.
- 병합 큐: 옛 `model/`은 `mergeq.py`를 손으로 옮긴 것이라 둘을 같은 커밋에서 함께 고쳐야 했다. 지금은 `orch-mergeq`의 상태 기계를 엔진과 `orch-mergeq-model`이 함께 쓰므로, 모델이 실제 코드를 직접 훑고 둘이 어긋날 수 없다. `orch-mergeq`와 Python `mergeq.py`가 같은 결과를 내는지는 `orch-mergeq`의 비교 시험(`tests/python_parity.rs`)이 `cargo test`에서 본다.
- 지우는 때: Rust 판이 P1a 완료 기준(DESIGN §14 P1a)과 같은 e2e 시나리오를 통과하면 `src/orch/`, Python 시험, `pyproject.toml`을 별도 PR로 지운다. 그 PR이 `verify.sh`와 CI도 Rust 기준으로 바꾼다.
- 문서 읽는 법: 설계 문서에 남은 `*.py` 이름은 그 기능이 참조 구현의 어디에 있는지 가리키는 이름표다. 사용자 저장소를 다루는 Python 이야기(pytest, `conftest.py`, ruff 가드레일, `pyproject.toml` 감지 등)는 orch가 지원하는 대상 프로젝트의 기능이라 언어 전환과 상관없다.

## 8. 레인 규칙 옮기기

- 3절 표의 크레이트 경로와 레인은 `lanes.toml`에 미리 예약했고 CODEOWNERS도 다시 만들었다(2026-12-10, `c/collab-rust`). 0-B는 크레이트를 만든 뒤 `python3 scripts/lane_guard.py owner <경로>`로 각 크레이트가 제 레인에 들어갔는지 확인한다. 팀 B 크레이트(`orch-tui`, `orch-adapter-codex`)의 파일은 팀 B가 만든다. 크레이트를 만들거나 의존성을 바꾸면 공유 파일 `Cargo.lock`이 바뀌므로 그 PR은 `c/` 브랜치다(CONTRIBUTING.md '구현 언어와 크레이트').
- 계약 변경 메모 폴더(`contract_changes_dir`)는 `crates/orch-contract/changes/`로 바꿨다. `CONTRACT_VERSION`은 `orch-contract`의 빌드 스크립트(`crates/orch-contract/build.rs`)가 메모에서 계산하고(주 번호 = `breaking` 메모 수, 부 번호 = 마지막 `breaking` 뒤 `additive` 메모 수, 파일 이름 순서), `lanes.toml`의 `contract_version_file`도 그 파일을 가리킨다. 첫 줄이 두 종류가 아닌 메모는 빌드를 실패시킨다.
- 지금 레인 검사(`scripts/lane_guard.py`)의 "계약 파일은 열거형 멤버 추가만" 검사는 Python 문법을 읽는다. `xtask`로 옮기기 전까지 Rust 계약 크레이트(`orch-contract`, `orch-harness`, `orch-store`의 이전)는 `c/` 브랜치에서만 바꾼다.
- `xtask`로 옮길 때 함께 가져갈 규칙(CONTRIBUTING.md의 "작은 보안·정확성 수정은 Python에서 바로 고친다"는 예외로 `scripts/lane_guard.py`에 먼저 들어간 것). 옮긴 판은 아래 시험(`tests/test_lane_guard.py`)이 보는 동작을 그대로 지켜야 한다.
  - 줄 세기와 diff 읽기(#117): 줄 번호는 git처럼 줄바꿈 문자만으로 센다. diff는 `--text --no-ext-diff --no-textconv`로 읽어 로컬 diff 설정이 줄을 숨기지 못하게 하고, NUL 바이트나 git이 줄을 보여 주지 않는 문서 변경은 거부한다. `test_line_numbers_follow_git_newlines_only`, `test_nul_byte_does_not_hide_a_doc_edit`, `test_local_diff_config_does_not_hide_doc_lines`, `test_doc_change_that_git_shows_no_line_of_fails`, `test_odd_author_email_is_a_violation_not_a_crash`.
  - 레인 표시(#117): `<!-- lane:... -->`는 혼자 한 줄일 때만 구획을 연다. 글 속에 든 표시는 글자일 뿐이다. `test_inline_lane_marker_is_text_not_structure`, `test_inline_lane_marker_does_not_open_a_block`, `test_lane_marker_on_its_own_line_allows_blanks_and_crlf`.
  - 열거형은 멤버 추가만(#117): 새 멤버는 대문자 이름이고, 클래스에 아직 없는 이름이며, 다른 멤버와 겹치지 않는 상수 값이어야 한다. `auto()`로 번호를 매기는 클래스라면 값은 `auto()`뿐이다. `test_additive_only_refuses_hooks_aliases_and_code`, `test_additive_only_wants_auto_in_a_class_numbered_with_auto`.
  - 교차 import와 변경 메모 위치(#117): `test_cross_imports_follow_from_package_import_module_and_tests_prefix`, `test_notes_live_directly_in_the_changes_folder`.
  - 커밋 작성자(#118): 250개를 넘는 커밋도 작성자를 모두 읽고, GitHub가 보여 준 커밋 수가 센 수보다 적으면 실패한다. CI에서는 GitHub가 이은 로그인만으로 팀을 정한다. 어느 팀에도 없는 로그인은 팀 이메일을 써도 실패하고, 팀 이메일은 GitHub가 어느 계정에도 잇지 못한 커밋에만 쓴다. 에이전트 로그인(`agent_logins`)의 커밋은 PR의 팀 것으로 친다. `test_ci_check_reads_the_authors_of_commits_past_250`, `test_ci_check_fails_when_github_lists_fewer_commits_than_it_counts`, `test_pr_commit_logins_pages_through_compare`, `test_commit_with_no_team_login_fails_in_ci_mode`, `test_a_team_email_counts_only_for_a_commit_github_linked_to_no_login`, `test_agent_login_counts_as_the_prs_team`, `test_agent_commit_on_a_c_branch_stays_in_the_authors_lanes`, `test_local_check_labels_the_stand_in_team`, `test_agent_logins_are_not_team_logins`.
- 레인 사이 import 검사(`lane-cross-imports.txt`)는 Python 시험에만 해당한다. Rust 크레이트 사이의 경계는 5절의 의존 방향 검사가 맡는다.
