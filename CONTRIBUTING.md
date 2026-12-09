# 기여 안내: 두 팀이 겹치지 않게 개발하는 규칙

두 팀이 서로 다른 파일만 고치고, 서로의 작업을 시험으로 검증합니다. 누가 어떤 파일을 고칠 수 있는지는 `.github/lanes.toml`이 정하고, CI의 `lane-guard` 작업이 PR마다 커밋 단위로 검사합니다. 모든 PR은 다른 팀의 승인을 받아야 병합됩니다. 우선순위는 목표 하나가 실제 CLI로 계획부터 `main` 병합까지 끝나는 Rust 첫 판이 먼저이고, 지휘관(DESIGN.md §14 P1b)과 쉽게 설치하고 쓰는 일은 그다음입니다(2026-12-09 소유자 결정, [docs/DECISIONS_2026-12-09.md](docs/DECISIONS_2026-12-09.md) 4절). 목표는 Claude(setup-token), Codex(ChatGPT 로그인 홈), Gemini(agy 로그인) 셋 모두에 로그인해서 쓰는 프로그램이고, 사람이 보는 화면과 문구는 별도 레인(b3)에서 설계하고 시험합니다.

## 두 팀

| 팀 | 환경 | 맡는 것 |
|---|---|---|
| 팀 A (소유자) | 맥, Claude 구독, Google AI Pro, 원격 VM | C0·C1 계약 PR, 지휘관 핵심(검증·예산·기록·세션·사람 쪽 동작의 서버 쪽·본인 확인과 서명 검증·점검 기록), 하네스 읽기 쪽 정리(HX1·HX2), 첫 실제 실행과 24시간 측정, 성능, P1c 원격, 설계서 |
| 팀 B | 맥, Codex(ChatGPT 구독), Gemini, VM 없음 | C2 계약 PR, 지휘관 경계(MCP 프록시·링크 소켓·보기 도구·외부 글 감싸기)와 팀 A 지휘관의 수락 시험, Codex 하네스, 사람 화면과 UX(지휘관 화면·문구 목록·키 배치·입력 칸 해석·화면 시험·Touch ID 서명) |

유료 시험은 각자 자기 계정으로만 돌립니다. Claude 유료 시험은 팀 A, Codex 유료 시험은 팀 B가 돌립니다. agy 유료 시험은 팀 A가 돌리고, 팀 B의 Gemini가 Google AI Pro 개인 요금제라면 팀 B도 두 번째 계정 확인으로 돌릴 수 있습니다. VM이 필요한 일(P1c, 원격 측정)은 팀 A가 합니다.

## 구현 언어와 크레이트

- 앞으로 새로 짜는 코드는 전부 Rust입니다. 엔진, TUI, CI와 저장소 도구가 모두 들어갑니다(2026-12-09 소유자 결정, [docs/DECISIONS_2026-12-09.md](docs/DECISIONS_2026-12-09.md) 1절).
- `src/orch/`의 Python 코드는 P0~P1a 참조 구현으로 얼립니다. 새 기능을 넣지 않고, `./verify.sh`를 초록으로 지키는 수정만 합니다. Rust 판이 같은 e2e 시나리오를 통과하면 별도 PR로 지웁니다.
- 지금 있는 Python 도구(`scripts/lane_guard.py`, `verify.sh`가 부르는 검사)는 그대로 씁니다. 고칠 일이 생기면 그때 Rust(`xtask`)로 옮깁니다.
- 크레이트 경계, 담당, 의존 방향 규칙은 [docs/RUST_ARCHITECTURE.md](docs/RUST_ARCHITECTURE.md)에 있습니다. 담당 열은 지금 레인대로 적었고 두 팀이 협의한 뒤 바뀔 수 있습니다. Cargo workspace와 크레이트의 레인 등록은 0-B PR이 한꺼번에 합니다.

## 레인

레인은 파일을 고칠 수 있는 범위입니다. 정확한 경로는 `.github/lanes.toml`이 정본이고, 파일 하나의 주인은 이렇게 봅니다.

```sh
python3 scripts/lane_guard.py owner src/orch/mcp/server.py DESIGN.md:1170
```

| 레인 | 팀 | 맡는 것 | 대표 경로 |
|---|---|---|---|
| `contract` | 공유(고정) | 두 팀 사이의 약속: 열거형, DB 스키마, 사람용 소켓 동작, MCP 도구 스키마, Protocol, 외부 글 정리기, 하네스 등록표 | `src/orch/contract/**`, `model.py`, `types.py`, `events.py`, `ids.py`, `paths.py`, `human/protocol.py`, `mcp/tools.py`, `store/db.py`, `adapters/registry.py` |
| `infra` | 공유 | CI, 레인 지도, 이 문서, 공용 시험 도구와 가짜, 완료 기준 대응표 | `.github/**`, `scripts/lane_guard.py`, `verify.sh`, `tests/conftest.py`, `tests/e2e/harness.py`, `tests/fakes/scripted_commander.py`, `tests/contract/*.py` |
| `a1` | A | 지휘관 핵심 | `commander/**`(b1 몫 빼고), `manager/commander*.py`, `session.py`, `store/{commander,schema_p1b}.py`, `human/{identity,server,client,watch,topview}.py` |
| `a2` | A | 나머지 런타임과 설계서(기본 주인) | `manager/**`, `adapters/{claude,agy,base,detect}.py`, `cliver.py`, `mcp/server.py`, `cli/{home,setup,…}.py`(U4까지), `human/render.py`(U4까지), DESIGN.md 대부분 |
| `b1` | B | 지휘관 경계, a1 수락 시험 | `commander/{views,wrap,link,client}.py`, `mcp/proxy.py`, `tests/e2e/test_e2e_commander_{rules,massaction,restart,identity,human}.py`, `tests/contract/team_b/**` |
| `b2` | B | Codex 하네스 | `adapters/codex*.py`, `codexhome.py`, `dev/{checks_codex,codex_cli}.py`, `tests/fixtures/codex/**` |
| `b3` | B | 사람 화면과 UX | `src/orch/ui/**`(문구 목록·키 배치), `cli/home_commander.py`, `human/{wordtable,intent,signing}.py`, `notify.py`, `helpers/orch-sign/**`, `docs/ux/**`, `tests/ux/**` |

`cli/home.py`, `cli/setup.py`, `cli/fmt.py`, `cli/term.py`, `cli/inputs.py`, `human/render.py`와 USAGE §1은 첫 실제 실행(A-RUN-1)에서 나온 수정이 병합될 때까지 a2가 가집니다. 그 뒤 바통 U4로 b3에 넘깁니다. 그 전에도 지휘관과 Codex의 화면·'지금 할 일' 항목·문구는 C1이 만든 등록표(할 일 처리기, 키 배치, 문구 목록)를 거쳐 b3 파일에서 만듭니다.

## 브랜치와 커밋

- 브랜치 이름은 `a/<레인>/<주제>`, `b/<레인>/<주제>`, `c/<주제>` 셋 중 하나입니다. 예: `b/b2/codex-adapter`, `c/p1b-contract`.
- 커밋 하나하나가 그 커밋 작성자 팀의 레인 안에 있어야 합니다. 병합 커밋도 자동 병합 결과 위에 더한 수정만큼은 같은 검사를 받습니다. 다른 팀 파일이 필요하면 PR 본문 'Requests to other lanes'에 정확한 내용을 적고, 그 팀이 내 브랜치에 커밋을 올리거나 자기 PR로 처리합니다. 한 커밋에 두 팀 파일이 섞였으면 rebase로 나눕니다.
- `c/` 브랜치는 공유·계약 파일을 고칠 권리만 더합니다. 다른 팀 레인의 파일은 `c/`에서도 그 팀이 커밋합니다. 그래서 C1에서 b1·b3의 빈 모듈(stub)은 팀 B가 같은 브랜치에 올립니다.
- 계약 파일을 바꾸면 `src/orch/contract/changes/<날짜>-<주제>.md`를 새로 만들고 첫 줄에 `kind: additive` 또는 `kind: breaking`을 씁니다. `CONTRACT_VERSION`은 이 메모들로 계산하므로 손으로 올리지 않고, 이미 있는 메모는 고치지 않습니다. `a/`·`b/` 브랜치에서는 계약 파일의 열거형에 멤버를 더하는 것만 됩니다(additive 메모와 함께).
- DESIGN.md·USAGE.md에서 기존 줄을 다른 절로 옮기는 제목 추가·이동·삭제와 `<!-- lane:... -->` 표시는 `c/`에서만 합니다. 내 절 안에 새 글만 담은 제목, 또는 내 레인에 예약된 번호(예: b2의 §4.8)의 제목은 레인 브랜치에서 더할 수 있습니다.
- 시험 파일 이름은 `tests/` 전체에서 겹치지 않게 합니다. 소비자 시험은 `test_ca_*`(팀 A), `test_cb_*`(팀 B)로 시작합니다.
- 올리기 전에 로컬에서 검사합니다. `python3 scripts/lane_guard.py check-pr --branch <브랜치> --base origin/main --author <GitHub 로그인>`
- 커밋 이메일은 GitHub 계정에 연결해 둡니다. 연결할 수 없으면 `lanes.toml`에 GitHub no-reply 주소만 적습니다(이 파일은 공개이므로 개인 이메일은 guard가 거부합니다).
- `lane-guard`는 실수를 막는 장치이고, 믿음의 경계는 다른 팀의 승인과 브랜치 규칙입니다.

## 검토

- 모든 PR은 다른 팀의 승인 하나가 있어야 병합됩니다. 팀마다 사람이 한 명이라 작성자는 자기 PR을 승인할 수 없으므로 승인은 늘 다른 팀에서 옵니다.
- 승인할 때 작성자와 다른 회사의 모델로 검토합니다. 팀 B의 PR은 팀 A가 Claude로, 팀 A의 PR은 팀 B가 Codex로 보고, 필요하면 Gemini로 한 번 더 봅니다. 쓴 도구와 모델, 찾은 것, 그 때문에 바뀐 것을 승인 검토 글에 적습니다. PR 본문의 'Cross-vendor review'가 비어 있으면 guard가 알림을 남깁니다. 실제로 다른 회사 모델을 썼는지는 코드로 확인할 수 없으므로, 이 부분은 승인하는 사람의 책임입니다.
- 검토는 영업일 하루 안에 합니다. `c/` PR은 반나절 안에 봅니다. 팀 B의 Codex 사용량은 검토를 먼저 씁니다.
- 새 커밋이 올라오면 이전 승인은 사라집니다. 다른 팀이 내 PR에 수정 커밋을 올린 경우 그 팀이 다시 승인할 수 있습니다(마지막 푸시 승인 규칙은 끕니다).
- 검토 지연 대비: 팀 A의 PR이 하루 넘게 검토를 못 받고, 그 PR이 팀 A 레인만 고친다면(공유·계약·팀 B 레인·`tests/contract/**` 없음) Gemini로 자체 검토한 기록을 남기고 소유자가 우회 병합할 수 있습니다. `review-late` 라벨을 붙이고 팀 B가 48시간 안에 사후 검토합니다.

## 계약과 공유 목록

- C1(지휘관 계약)과 C2(하네스 등록표)가 두 팀 사이의 약속을 정합니다. 그 뒤 더하기는 작은 `c/` PR(열거형 멤버는 레인 브랜치에서도), 바꾸기·빼기는 `kind: breaking` 메모와 함께 두 팀의 소비자 시험을 같은 PR에서 고칩니다.
- 새 `events.Kind`는 같은 PR에서 `src/orch/contract/event_fields.py`에 보낼 수 있는 필드를 더합니다(시험이 검사).
- 새 문제 코드는 자기 레인의 코드 모듈에 둡니다. 모든 코드 값이 겹치지 않는지는 계약 시험이 봅니다.
- DB 스키마는 계약입니다. 새 표나 열은 '스키마 요청' 이슈(DDL, 읽고 쓰는 레인, 이유)로 요청하고 어느 팀이든 다음 번호 migration `c/` PR을 씁니다. 병합된 migration은 고치지 않습니다(DDL 해시 고정 시험). P1b 내부 표는 P1B-08까지 a1의 `store/schema_p1b.py`에서 초안으로 두고, 그때 고정합니다.
- 지휘관 쪽 DB 쓰기는 관리 프로그램 주 스레드 한 곳에서만 합니다. 팀 B의 보기 도구는 읽기 전용 연결과 주 스레드가 매 틱 내놓는 스냅숏만 씁니다.
- 외부 글(작업자가 쓴 글)은 `orch.contract.text` 하나로 정리합니다. 브리핑, 이벤트, 보기 도구가 모두 같은 함수를 씁니다.

## 문서

- DESIGN.md는 절 단위로 주인이 있습니다. 기본은 a2이고, §16과 §14의 'P1b 지휘관 핵심'은 a1, 새로 만들 §4.8과 §6.5(Codex)는 b2, 새로 만들 §18.2(화면과 문구 원칙)는 b3입니다. C1이 §16.7 감싸기 규칙과 §16.8 프록시 문단을 b1에, §18.1의 '지금 할 일'·입력 칸·확정 화면 문단을 b3에 `<!-- lane -->` 블록으로 줍니다. C2가 §19와 USAGE §1의 Codex 줄을 b2에 줍니다.
- USAGE.md는 '용어', '칠 명령은 두 개', §3~§5가 b3이고 나머지는 a2입니다(U4 뒤 §1도 b3). 팀 A가 만든 지휘관 기능의 사람용 설명도 b3가 씁니다.
- README.md, nano-scope.md는 a2입니다. 공개 문서에는 홈 경로, 호스트 주소, GitHub 이름을 쓰지 않습니다.

## 시험

- 지금 있는 시험은 Python 참조 구현의 시험입니다. Rust 시험(`cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test`, `xtask` 의존 방향 검사)은 0-B가 workspace를 만들 때 CI에 더하고, 그 뒤로는 둘 다 통과해야 병합됩니다.
- 로컬에서는 `./verify.sh`를 돌립니다. Python 3.12 미만이면 바로 멈추고, ruff·pytest 버전이 CI와 다르면 경고합니다. 소켓·ps·프로세스 그룹을 쓰는 시험이 있어 일반 터미널(또는 전체 권한의 에이전트 세션)에서 돌립니다. 샌드박스에서만 실패하는 시험은 고치지 말고 알려 주세요.
- CI는 ubuntu(Python 3.12와 최신)와 macOS(최신)에서 같은 무료 시험을 돌립니다. `macos` 시험은 리눅스에서 건너뜁니다. `ux` 화면 시험(pty)은 U4 전까지 참고용 작업에서만 돌고, U4부터 필수가 됩니다. Docker 시험은 `ORCH_DOCKER_TESTS=1`일 때만 돕니다.
- 다른 팀 코드는 `tests/contract/team_a/`(팀 A가 씀), `tests/contract/team_b/`(팀 B가 씀), `tests/e2e/`에서만 고정 인터페이스로 시험합니다. 레인 시험이 다른 팀 모듈이나 시험 도우미를 import하면 guard가 막습니다. 예외는 `lanes.toml`의 `cross_import_ok`(작업자 어댑터 공용 모듈 등)와 `.github/lane-cross-imports.txt`의 3건이고, 이 목록은 줄기만 합니다.
- 아직 없는 구현을 겨냥한 시험은 `@pytest.mark.needs("모듈:기능")`을 붙입니다. 그 모듈의 `FEATURES`에 선언됐지만 `READY`에 없으면 건너뛰고, 주인 레인이 `READY`에 넣는 PR부터 돌기 시작해 그 PR 안에서 통과해야 합니다. `READY`와 `FEATURES`에서 빼는 것은 guard가 막습니다. 다른 팀 시험을 skip·xfail로 끄지 않고, 틀렸다고 보면 그 팀에 고쳐 달라고 합니다.
- 화면 시험은 한국어 문장이 아니라 문구 목록의 키, `TodoKind`, `Op`를 확인합니다. 문장 자체는 b3의 문구 시험만 봅니다.
- 시험은 가짜 CLI와 주입한 시계를 씁니다. 실제 claude, codex, agy는 시험에서 부르지 않습니다.

## 유료 시험과 녹화

- 유료 시험은 CI에서 절대 돌지 않습니다. `orch-p0 checks run --kind paid --confirm-paid-tests`는 사람이 자기 계정의 터미널에서 직접 칩니다. 코딩 에이전트는 이 명령을 치지 않습니다. 결과는 점검 id로 PR에 남깁니다.
- 녹화는 `orch-p0 fixtures redact`를 거친 것만 커밋합니다. Codex 녹화는 b2의 Codex 가리기 규칙과 팀 A의 녹화 검사 시험이 들어간 뒤부터 커밋합니다. `codex login status` 출력이나 홈 목록은 이메일·계정 id·`/Users/<이름>`을 가린 뒤 PR에 붙입니다.

## 소유권 넘기기와 비상 병합

- 레인 주인을 바꾸는 일(바통)은 `lanes.toml`을 고치는 `c/` PR이고, CODEOWNERS도 함께 다시 만듭니다(`python3 scripts/lane_guard.py codeowners`).
- 정해 둔 바통 U4: A-RUN-1 수정이 병합되고 그 파일들을 고치는 a2 PR이 열려 있지 않을 때, `cli/{home,setup,fmt,term,inputs}.py`, `human/render.py`, 그 시험들, USAGE §1을 a2에서 b3로 넘깁니다. 그 뒤 팀 A가 이 파일에 바랄 것은 요청으로 보냅니다.
- 한 팀이 영업일 사흘 넘게 자기 레인을 움직이지 못하면 다른 팀이 그 레인의 바통을 요청할 수 있습니다.
- 비상 병합은 main이 깨졌거나 보안 수정이 급할 때만 합니다. 소유자가 우회 권한으로 되돌림이나 최소 수정만 넣고 `emergency` 라벨을 붙이며, 다른 팀이 48시간 안에 사후 검토합니다.

## 처음 하는 일

- 팀 B: 저장소 초대를 받아들이고, 맥에서 `./verify.sh`를 돌려 결과를 알립니다. C0와 C1 PR을 검토하고, C1에는 b1·b3 빈 모듈 커밋을 직접 올립니다. 그 사이에 Codex 사실 확인(X1)과 C2 작성, 수락 시험 초안, 문구 목록 초안을 시작합니다.
- 팀 A: 첫 실행 수정 병합, C0 작성, 소유자 설정(브랜치 규칙, 라벨), S0 확인(임대 fd, MCP 녹화), C1 작성을 합니다.
