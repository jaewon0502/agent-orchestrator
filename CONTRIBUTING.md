# 기여 안내: 두 팀이 겹치지 않게 개발하는 규칙

두 팀이 서로 다른 파일만 고치고, 서로의 작업을 시험으로 검증합니다. 누가 어떤 파일을 고칠 수 있는지는 `.github/lanes.toml`이 정하고, CI의 `lane-guard` 작업이 `main`으로 가는 PR마다 커밋 단위로 검사합니다. 모든 PR은 다른 팀의 승인을 받아야 병합됩니다. 우선순위는 목표 하나가 실제 CLI로 계획부터 `main` 병합까지 끝나는 Rust 첫 판이 먼저이고, 지휘관(DESIGN.md §14 P1b)과 쉽게 설치하고 쓰는 일은 그다음입니다(2026-12-09 소유자 결정, [docs/DECISIONS_2026-12-09.md](docs/DECISIONS_2026-12-09.md) 4절). 목표는 Claude(사람의 평소 로그인), Codex(ChatGPT 로그인 홈), Gemini(agy 로그인) 셋 모두에 로그인해서 쓰는 프로그램입니다.

## 두 팀

[2026-12-16 양 팀 합의](https://github.com/jaewon0502/agent-orchestrator/pull/99#issuecomment-7761054133)에 따라 2-alpha를 마친 뒤 #94로 Rust 엔진과 결합 시험을 팀 B의 `b4`로 넘깁니다. 아래 표는 이관 후의 담당입니다. Python 참조 구현, 설계서 각 절, 유료 시험의 담당은 그대로입니다.

| 팀 | 환경 | 맡는 것 |
|---|---|---|
| 팀 A (소유자) | 맥, Claude 구독, Google AI Pro, 원격 VM | Python 관리 프로그램, 실제 실행과 측정, 성능, P1c 원격, 설계서(화면 장 빼고) |
| 팀 B | 맥, Codex(ChatGPT 구독), Gemini, VM 없음 | Rust 엔진 이식과 결합 시험(`b4`), Ratatui TUI(`orch-tui`: 온보딩, 설정, 화면 0~5, 홈, 모달, 입력 칸, 문구와 로케일, 키 배치, 화면 스냅숏), 화면 장 설계(DESIGN.md §22.2·§23·§25·§26), Codex 어댑터(`orch-adapter-codex`), Python 판 실제 CLI 첫 실행(결정 기록 4절 4번) |

- 계약(`orch-contract`, `orch-harness`, DB 이전)과 기반(`orch-client`, Mock 엔진 코드, 실행 파일 `orch`, `xtask`, workspace 파일)은 공유입니다. 두 팀이 `c/` PR로 함께 바꿉니다.
- 지휘관(P1b)은 다음 판입니다. 그때 `orch-commander` 크레이트와 그 담당을 이 문서와 `lanes.toml`에 더합니다.

유료 시험은 각자 자기 계정으로만 돌립니다. Claude 유료 시험은 팀 A, Codex 유료 시험은 팀 B가 돌립니다. agy 유료 시험은 팀 A가 돌리고, 팀 B의 Gemini가 Google AI Pro 개인 요금제라면 팀 B도 두 번째 계정 확인으로 돌릴 수 있습니다. VM이 필요한 일(P1c, 원격 측정)은 팀 A가 합니다.

## 구현 언어와 크레이트

- 앞으로 새로 짜는 코드는 전부 Rust입니다. 엔진, TUI, CI와 저장소 도구가 모두 들어갑니다(2026-12-09 소유자 결정, [docs/DECISIONS_2026-12-09.md](docs/DECISIONS_2026-12-09.md) 1절).
- `src/orch/`의 Python 코드는 P0~P1a 참조 구현으로 얼립니다. 새 기능을 넣지 않고, `./verify.sh`를 초록으로 지키는 수정만 합니다. Rust 판이 같은 e2e 시나리오를 통과하면 별도 PR로 지웁니다.
- 지금 있는 Python 도구의 작은 보안·정확성 수정은 바로 아래 규칙의 예외입니다. Python에서 바로 고치고, Rust(`xtask`)로 옮기는 일은 따로 기록해 둡니다.
- 지금 있는 Python 도구(`scripts/lane_guard.py`, `verify.sh`가 부르는 검사)는 그대로 씁니다. 고칠 일이 생기면 그때 Rust(`xtask`)로 옮깁니다.
- 크레이트 경계와 의존 방향 규칙은 [docs/RUST_ARCHITECTURE.md](docs/RUST_ARCHITECTURE.md)에 있습니다. 현재 크레이트별 담당은 `.github/lanes.toml`에서 확인합니다.
- 크레이트를 새로 만들거나 의존성(외부 크레이트, 크레이트 사이 의존)을 더하고 빼면 `Cargo.lock`이 바뀝니다. `Cargo.lock`과 루트 `Cargo.toml`은 공유(infra)라서 이런 변경은 `c/` 브랜치에서 하고, 레인 브랜치(`a/`, `b/`)에서는 `Cargo.lock`이 바뀌지 않는 변경만 합니다. 0-B부터 CI는 `--locked`로 돌아서 `Cargo.lock`을 빼먹으면 실패합니다. 그래서 0-B는 만드는 크레이트 사이의 의존을 처음부터 RUST_ARCHITECTURE 5절대로 적어 두고, 팀 B 크레이트(`orch-tui`, `orch-adapter-codex`)를 처음 만드는 PR도 `c/` 브랜치로 엽니다.

## 레인

레인은 파일을 고칠 수 있는 범위입니다. 정확한 경로는 `.github/lanes.toml`이 정본이고, 파일 하나의 주인은 이렇게 봅니다.

```sh
python3 scripts/lane_guard.py owner crates/orch-tui/src/lib.rs DESIGN.md:2040
```

| 레인 | 팀 | 맡는 것 | 대표 경로 |
|---|---|---|---|
| `contract` | 공유(고정) | 두 팀 사이의 약속: 화면↔엔진 계약 타입, 하네스 trait과 등록표, DB 이전, DESIGN.md §27 | `crates/orch-contract/**`, `crates/orch-harness/**`, `crates/orch-store/migrations/**` |
| `infra` | 공유 | workspace, 소켓 클라이언트, Mock 엔진 코드, 실행 파일, 저장소 도구, CI, 레인 지도, 이 문서 | `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `crates/orch-client/**`, `crates/orch-mock/**`(시나리오 빼고), `crates/orch/**`(결합 시험 빼고), `xtask/**`, `.github/**`, `verify.sh` |
| `a2` | A | 기본 주인, Python 관리 프로그램과 설계서 | DESIGN.md 대부분, README.md, nano-scope.md |
| `b2` | B | Codex 어댑터 | `crates/orch-adapter-codex/**` |
| `b3` | B | 화면과 UX | `crates/orch-tui/**`(화면 스냅숏 포함), DESIGN.md §22.2·§23·§25·§26, USAGE.md의 화면 절 |
| `b4` | B | Rust 엔진 이식, Mock 시나리오와 결합 시험 | `crates/orch-engine/**`, `crates/orch-store/**`(이전 빼고), `crates/orch-mergeq/**`, `crates/orch-mergeq-model/**`, `crates/orch-adapter-{claude,agy}/**`, `crates/orch-mock/scenarios/**`, `crates/orch/tests/coupling*.rs`, `crates/orch/tests/coupling/**` |

- Python 참조 구현의 파일은 지금 레인 그대로입니다. 지휘관 레인 `a1`(팀 A)과 `b1`(팀 B)은 얼린 Python 파일과 P1b 자리 예약에만 남습니다.
- Python 참조 구현을 얼렸으므로, 정해 두었던 바통 U4(Python 홈 화면 파일을 a2에서 b3로 넘기기)는 하지 않습니다. Rust TUI는 처음부터 b3입니다.

## 브랜치와 커밋

- 브랜치 이름은 `a/<레인>/<주제>`, `b/<레인>/<주제>`, `c/<주제>` 셋 중 하나입니다. 예: `b/b3/home-screen`, `c/contract-goal-phase`.
- 커밋 하나하나가 그 커밋 작성자 팀의 레인 안에 있어야 합니다. 병합 커밋도 자동 병합 결과 위에 더한 수정만큼은 같은 검사를 받습니다. 다른 팀 파일이 필요하면 PR 본문 'Requests to other lanes'에 정확한 내용을 적고, 그 팀이 내 브랜치에 커밋을 올리거나 자기 PR로 처리합니다. 한 커밋에 두 팀 파일이 섞였으면 rebase로 나눕니다.
- `c/` 브랜치는 공유·계약 파일을 고칠 권리만 더합니다. 다른 팀 레인의 파일은 `c/`에서도 그 팀이 커밋합니다. 그래서 0-B에서 `orch-tui`와 `orch-adapter-codex`의 뼈대는 팀 B가 같은 브랜치나 자기 PR로 올립니다.
- 계약 파일을 바꾸면 `crates/orch-contract/changes/<날짜>-<주제>.md`를 새로 만들고 첫 줄에 `kind: additive` 또는 `kind: breaking`을 씁니다. `CONTRACT_VERSION`은 이 메모들로 계산하므로 손으로 올리지 않고, 이미 있는 메모는 고치지 않습니다.
- 레인 검사의 "레인 브랜치에서는 열거형 멤버 추가만" 검사는 Python 문법만 읽습니다. `xtask`로 옮기기 전까지 Rust 계약 크레이트는 `c/` 브랜치에서만 바꿉니다([docs/RUST_ARCHITECTURE.md](docs/RUST_ARCHITECTURE.md) 8절).
- DESIGN.md·USAGE.md에서 기존 줄을 다른 절로 옮기는 제목 추가·이동·삭제와 `<!-- lane:... -->` 표시는 `c/`에서만 합니다. 내 절 안에 새 글만 담은 제목, 또는 내 레인에 예약된 번호(예: b2의 §4.8)의 제목은 레인 브랜치에서 더할 수 있습니다.
- Python 시험 파일 이름은 `tests/` 전체에서 겹치지 않게 합니다.
- 올리기 전에 로컬에서 검사합니다. `python3 scripts/lane_guard.py check-pr --branch <브랜치> --base origin/main --author <GitHub 로그인>`
- `lane-guard`는 `main`으로 가는 PR에서만 돌고, 대상을 `main`으로 바꿀 때도 다시 돕니다. 다른 PR 위에 쌓은 PR은 CI의 참고용 작업 `lane-guard (stacked, advisory)`가 부모 브랜치를 기준으로 같은 검사를 하고, 로컬에서는 `--base origin/<부모 브랜치>`로 돌립니다.
- 대상을 `main`으로 바꾼 뒤에는 일반 CI가 다시 돌지 않습니다. `main`을 합쳐 올리거나 PR을 닫았다가 다시 엽니다.
- 커밋 이메일은 GitHub 계정에 연결해 둡니다. 연결할 수 없으면 `lanes.toml`에 GitHub no-reply 주소만 적습니다(이 파일은 공개이므로 개인 이메일은 guard가 거부합니다).
- CI는 PR의 커밋마다 GitHub 로그인을 읽어 팀을 정하고, 어느 팀에도 없는 로그인의 커밋은 실패시킵니다. 커밋 이메일이 팀 이메일이어도 마찬가지입니다. `lanes.toml`의 팀 이메일은 GitHub가 어느 계정에도 잇지 못한 커밋에만 씁니다. Claude처럼 두 팀이 같이 쓰는 코딩 에이전트의 로그인은 `lanes.toml`의 `agent_logins`에 있고, 그 커밋은 PR의 팀(`a/`·`b/`는 브랜치의 팀, `c/`는 PR 작성자의 팀) 것으로 칩니다. 로컬 검사는 로그인을 모르므로, 팀 이메일이 아닌 커밋을 PR의 팀 것으로 보고 알림만 남깁니다.
- `lane-guard`는 실수를 막는 장치이고, 믿음의 경계는 다른 팀의 승인과 브랜치 규칙입니다.

## 검토

- 모든 PR은 다른 팀의 승인 하나가 있어야 병합됩니다. 팀마다 사람이 한 명이라 작성자는 자기 PR을 승인할 수 없으므로 승인은 늘 다른 팀에서 옵니다.
- 승인할 때 작성자와 다른 회사의 모델로 검토합니다. 팀 B의 PR은 팀 A가 Claude로, 팀 A의 PR은 팀 B가 Codex로 보고, 필요하면 Gemini로 한 번 더 봅니다. 쓴 도구와 모델, 찾은 것, 그 때문에 바뀐 것을 승인 검토 글에 적습니다. PR 본문의 'Cross-vendor review'가 비어 있으면 guard가 알림을 남깁니다. 실제로 다른 회사 모델을 썼는지는 코드로 확인할 수 없으므로, 이 부분은 승인하는 사람의 책임입니다.
- 검토는 영업일 하루 안에 합니다. `c/` PR은 반나절 안에 봅니다. 팀 B의 Codex 사용량은 검토를 먼저 씁니다.
- 새 커밋이 올라오면 이전 승인은 사라집니다. 다른 팀이 내 PR에 수정 커밋을 올린 경우 그 팀이 다시 승인할 수 있습니다(마지막 푸시 승인 규칙은 끕니다).
- 검토 지연 대비: 팀 A의 PR이 하루 넘게 검토를 못 받고, 그 PR이 팀 A 레인만 고친다면(공유·계약·팀 B 레인 없음) Gemini로 자체 검토한 기록을 남기고 소유자가 우회 병합할 수 있습니다. `review-late` 라벨을 붙이고 팀 B가 48시간 안에 사후 검토합니다.

## 계약과 공유 목록

- 계약은 0-B에서 DESIGN.md §27을 `orch-contract`로 옮겨 고정합니다. 그 뒤 더하기(새 구조체, 새 열거형 멤버, `Option`인 새 필드)는 `kind: additive` 메모와 함께 작은 `c/` PR로 합니다. 바꾸기·빼기는 `kind: breaking` 메모와 함께, 영향받는 두 팀의 코드와 시험을 같은 PR에서 고칩니다(다른 팀 파일은 그 팀이 커밋).
- 계약 변경 PR은 바뀐 계약을 보여 주는 Mock 시나리오와, 바뀌었으면 `orch status --json`의 JSON Schema를 함께 갱신하고, 엔진·화면 구현보다 먼저 `main`에 넣습니다(DESIGN.md §29). §27 본문도 같은 PR에서 고칩니다.
- DB 스키마는 계약입니다. 새 표나 열은 '스키마 요청' 이슈(DDL, 읽고 쓰는 쪽, 이유)로 요청하고 어느 팀이든 다음 번호 이전(`crates/orch-store/migrations/`) `c/` PR을 씁니다. 병합된 이전은 고치지 않습니다. DB를 쓰는 것은 관리 프로그램 하나뿐이고 화면은 DB를 열지 않습니다(DESIGN.md §22.3).
- 문제 코드는 그 코드를 내는 크레이트에 둡니다. 화면 문구 키(`MessageKey`)는 계약이고, 키에 붙는 문장은 b3의 로케일 파일에 있습니다.
- 작업자가 쓴 글은 `DisplayText`(DESIGN.md §27.2)로만 화면에 갑니다. 화면은 동작과 대상을 계약의 행 필드에서만 가져오고 글에서 꺼내지 않습니다.

## Mock과 결합 시험

팀 B는 Mock 엔진(`orch-mock`)에 대고 화면을 만듭니다. Mock이 실제 엔진과 어긋나면 화면이 실제와 다르게 맞춰지므로, 둘을 맞추는 책임을 이렇게 나눕니다.

1. Mock 시나리오(`crates/orch-mock/scenarios/`)는 실제 엔진이 낼 수 있는 흐름만 담고, 엔진 담당(팀 B, b4)이 관리합니다.
2. 엔진 동작을 바꾸는 PR은 그 동작을 보여 주는 시나리오를 같은 PR에서 고칩니다. 그 때문에 화면 스냅숏이 바뀌면 아래 '화면 스냅숏' 규칙을 따릅니다.
3. 결합 시험(팀 B, b4)은 시나리오의 액션 순서를 가짜 CLI로 띄운 실제 엔진에 넣고, 엔진이 낸 `Snapshot`과 `UxEvent`를 `reduce`한 화면 상태가 시나리오를 `reduce`한 화면 상태와 같은지 봅니다(시각과 id처럼 실행마다 다른 값은 빼고 비교, DESIGN.md §29 경계 시험 3). 다르면 엔진이나 시나리오를 고치고, 결합 시험을 끄지 않습니다.
4. 계약이 바뀌는 화면 상태는 계약 `c/` PR에서 b4 시나리오와 함께 더합니다. 기존 계약으로 표현할 수 있는 화면 상태는 `orch-tui` 시험 안에 픽스처를 만들거나 b4 시나리오로 추가합니다.
5. Mock 엔진 코드(`crates/orch-mock/src/`)는 공유라 `c/`에서만 바꿉니다.

## 화면 스냅숏

- `orch-tui`의 스냅숏 파일(`insta`의 `.snap`)은 b3입니다. 새로 만들거나 바뀐 것을 받아들이는 일은 팀 B만 합니다.
- CI는 스냅숏을 새로 쓰지 않고 비교만 합니다(`INSTA_UPDATE=no`). `.snap.new` 파일은 커밋하지 않습니다.
- 계약, 시나리오, 엔진 변경으로 스냅숏이 바뀌면 'Requests to other lanes'에 어느 시험이 왜 바뀌는지 적습니다. 팀 B가 바뀐 화면을 확인한 뒤 같은 브랜치에 받아들이는 커밋을 올립니다. 화면이 틀렸으면 받아들이지 않고 무엇을 고칠지 알려 줍니다.
- 화면 로직 시험은 한국어 문장이 아니라 문구 키, `TodoKind`, 액션 id를 확인합니다. 문장이 그대로 보이는지는 스냅숏과 b3의 로케일 시험이 봅니다.

## 문서

- DESIGN.md는 절 단위로 주인이 있습니다(2026-12-10).
  - 화면 장은 b3입니다: §22.2(Ratatui), §23(온보딩과 설정), §25(화면 0~5), §26(홈과 TUI 디테일).
  - 계약 스케치 §27은 공유이고 `c/`에서만 바꿉니다.
  - 나머지(0~21장, §22.1·§22.3·§22.4, §24, §28~§34)는 a2입니다. 0~19장 안의 예약(§16과 §14 'P1b' a1, §4.8·§6.5 b2, §18.2 b3)은 그대로입니다.
- 장 주인이 그 장의 문장을 씁니다. 화면 장 안의 엔진 동작 문단(예: §25.0 상태 기계, §25.3 Seed와 환경 준비 단계, §23.2 데몬 승격)을 바꿀 일이 생기면 팀 A가 'Requests to other lanes'에 정확한 문장을 적고 팀 B가 커밋합니다. 엔진이 무엇을 하는지는 팀 A가, 화면에 어떻게 보이는지는 팀 B가 정합니다.
- 반대로 `b4`가 DESIGN.md의 팀 A 담당 절에 설명된 엔진 동작을 바꾸면 팀 B가 'Requests to other lanes'에 바꿀 문장을 적고 팀 A가 그 브랜치에 커밋합니다.
- USAGE.md는 '용어', '칠 명령은 두 개', §3~§5가 b3이고 나머지는 a2입니다. 팀 A가 만든 기능의 사람용 설명도 b3가 씁니다.
- README.md, nano-scope.md는 a2입니다. 공개 문서에는 홈 경로, 호스트 주소, GitHub 이름을 쓰지 않습니다.

## 시험

- Rust 시험: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --locked`, `xtask` 의존 방향 검사. 0-B가 workspace를 만들 때 CI에 더하고, 그 뒤로는 Python 시험과 함께 둘 다 통과해야 병합됩니다.
- 지금 있는 Python 시험은 참조 구현의 시험입니다. 로컬에서는 `./verify.sh`를 돌립니다. Python 3.12 미만이면 바로 멈추고, ruff·pytest 버전이 CI와 다르면 경고합니다. 소켓·ps·프로세스 그룹을 쓰는 시험이 있어 일반 터미널(또는 전체 권한의 에이전트 세션)에서 돌립니다. 샌드박스에서만 실패하는 시험은 고치지 말고 알려 주세요.
- CI는 ubuntu(Python 3.12와 최신)와 macOS(최신)에서 같은 무료 시험을 돌립니다. `macos` 시험은 리눅스에서 건너뜁니다. Docker 시험은 `ORCH_DOCKER_TESTS=1`일 때만 돕니다.
- `orch-tui` 시험은 Mock 엔진과 계약 타입만 씁니다. `xtask` 의존 방향 검사가 TUI의 엔진 직접 호출을 막습니다. 팀 B는 실제 엔진을 가짜 CLI로 시험하는 결합 시험을 그 기능을 만드는 PR에 함께 넣습니다. `orch` 크레이트에서 b4가 맡는 경로는 위 표의 결합 시험 두 패턴뿐입니다. `crates/orch/tests/e2e*`는 공유(`infra`)이므로 이 경로에 시험을 추가하거나 수정하는 PR은 `c/` 브랜치에서 엽니다.
- 아직 없는 기능을 겨냥한 시험은 그 기능을 만드는 PR이 함께 넣습니다. Rust 판에는 Python의 `needs`/`READY` 장치를 두지 않습니다(그 장치는 얼린 Python 시험에만 남습니다). 다른 팀 시험을 `#[ignore]`나 skip으로 끄지 않고, 틀렸다고 보면 그 팀에 고쳐 달라고 합니다.
- 시험은 가짜 CLI와 주입한 시계를 씁니다. 실제 claude, codex, agy는 시험에서 부르지 않습니다.

## 유료 시험과 녹화

- 유료 시험은 CI에서 절대 돌지 않습니다. `orch-p0 checks run --kind paid --confirm-paid-tests`는 사람이 자기 계정의 터미널에서 직접 칩니다. 코딩 에이전트는 이 명령을 치지 않습니다. 결과는 점검 id로 PR에 남깁니다. Rust 판에 같은 명령이 생기면 여기에 적습니다.
- 녹화는 `orch-p0 fixtures redact`를 거친 것만 커밋합니다. Codex 녹화는 b2의 Codex 가리기 규칙과 팀 A의 녹화 검사 시험이 들어간 뒤부터 커밋합니다. `codex login status` 출력이나 홈 목록은 이메일·계정 id·`/Users/<이름>`을 가린 뒤 PR에 붙입니다.

## 소유권 넘기기와 비상 병합

- 레인 주인을 바꾸는 일(바통)은 `lanes.toml`을 고치는 `c/` PR이고, CODEOWNERS도 함께 다시 만듭니다(`python3 scripts/lane_guard.py codeowners`).
- `lane-guard`는 PR의 기준 브랜치에 있는 지도로 각 커밋을 검사합니다. `b/b4/` PR은 소유권 변경이 기준 브랜치에 반영된 뒤에 올립니다.
- 2-alpha 동안 팀 A가 엔진(`a2`), 공식 Mock 시나리오와 실제 엔진 결합 시험을 맡습니다. 공유 파일도 바꾸면 `c/`에서 작업합니다. 팀 B는 Codex 어댑터(`b2`), 화면과 실제 엔진 연결, 렌더링 시험과 스냅숏(`b3`), 엔진 교차 검토를 맡습니다. 새 시나리오나 결합 시험에 필요한 단언은 PR의 “Requests to other lanes”에 적어 팀 A에 요청합니다.
- 쌓인 PR은 원래 커밋을 보존하도록 병합 커밋으로 합칩니다. #95~#98을 #87 위에 맞춰 합친 뒤에도 #94는 초안으로 유지합니다. 아래 세 조건을 모두 확인한 뒤 최신 `main`을 반영하고 이관을 검토합니다.
  1. 팀 A의 2-alpha 엔진 PR이 모두 `main`에 들어갔습니다.
  2. 화면 0~5, 착지와 되돌리기, 복구, 설정, doctor, CLI 증거를 실제 엔진으로 확인하는 핵심 결합 시험이 `main`에서 통과했습니다.
  3. 팀 A의 열린 엔진 브랜치가 남아 있지 않습니다.
- 2-alpha에서 수정하는 모듈의 결함은 팀 A가 해당 PR에서 처리합니다. #94 병합 후에는 충돌 해결을 포함한 `b4` 변경과 남은 결함을 팀 B가 맡습니다. 2-beta는 남은 U49~U57 백엔드를 완성하고 공식 Mock 시나리오 전체(합의 당시 73개)가 실제 엔진 결합 시험에서 통과하면 마칩니다.
- 한 팀이 영업일 사흘 넘게 자기 레인을 움직이지 못하면 다른 팀이 그 레인의 바통을 요청할 수 있습니다.
- 비상 병합은 main이 깨졌거나 보안 수정이 급할 때만 합니다. 소유자가 우회 권한으로 되돌림이나 최소 수정만 넣고 `emergency` 라벨을 붙이며, 다른 팀이 48시간 안에 사후 검토합니다.

## 첫 Rust 판 순서와 결합 지점

엔진과 화면을 따로 만들다가 세 번 만나 붙여 봅니다. 결합 지점마다 결합 시험 하나가 `main`에서 통과해야 다음 지점으로 갑니다.

1. 0-B(공유, `c/`): workspace와 크레이트 뼈대, §27 계약 타입과 왕복 시험, Mock 엔진과 시나리오, `xtask` 검사(DESIGN.md §33). 이것이 끝나야 두 팀이 따로 시작합니다.
2. 결합 지점 1, 상태 읽기: 엔진이 사람용 소켓으로 `Snapshot`과 이벤트를 내고, TUI가 실제 엔진에 붙어 읽기만 합니다(홈 화면, `orch status`, `orch stop`). 팀 A는 소켓 서버와 스냅숏, 팀 B는 EngineLink(임대 심장 박동)와 홈 화면을 냅니다.
3. 결합 지점 2, 가짜 CLI로 끝까지: 가짜 CLI로 목표 하나가 화면 0부터 `main` 병합과 화면 5까지 갑니다. 팀 A는 카드 흐름, 검사, 판정, 병합 큐를, 팀 B는 화면 0~5와 액션을 냅니다.
4. 결합 지점 3, 실제 CLI로 끝까지: 실제 Claude, agy, Codex로 같은 흐름이 끝까지 갑니다. 유료 시험은 각자 자기 계정으로 돌립니다. 이것이 첫 Rust 판의 완료입니다(결정 기록 4절 1번). Python 판 실제 CLI 첫 실행(4절 4번, 팀 B)은 어댑터를 Rust로 옮기기 전에 끝내고, 그 기록을 어댑터 설계에 반영합니다.

## 처음 하는 일

- 팀 B: 저장소 초대를 받아들이고 GitHub 로그인을 팀 A에 알립니다(`lanes.toml`과 CODEOWNERS의 자리표시자를 바꾸는 `c/` PR). 맥에서 `./verify.sh`를 돌려 결과를 알리고, Python 판 실제 CLI 첫 실행을 합니다. 0-B PR을 검토하고 `orch-tui`·`orch-adapter-codex` 뼈대를 올리며, 화면 장(DESIGN.md §22.2·§23·§25·§26)을 읽습니다.
- 팀 A: 0-B PR을 씁니다. 소유자 설정(브랜치 규칙, 라벨)을 하고, 팀 B 로그인이 들어가면 `lane-guard`를 켭니다.
- `lane-guard`는 `pull_request_target`으로 돕니다. GitHub은 공개 저장소에서 이 이벤트를 Actions 정책이 허용할 때만 돌리므로, 저장소 설정 Actions > Policies에 `guard.yml` 한 파일에만 이 이벤트를 허용하는 정책을 둡니다(정책 내용은 `guard.yml` 머리말). 정책이 없으면 실행마다 작업 없이 `startup_failure`로 끝납니다.
