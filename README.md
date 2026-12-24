<div align="center">

<img src="docs/assets/banner.png" alt="agent-orchestrator" width="100%" />

# agent-orchestrator

**여러 코딩 에이전트 CLI를 동시에 돌리고, 코드로 강제되는 검증·교차 판정·원자 병합을 거쳐 `main`까지 완주시키는 멀티 에이전트 오케스트레이터**

[![CI](https://img.shields.io/github/actions/workflow/status/jaewon0502/agent-orchestrator/ci.yml?branch=main&style=flat-square&label=CI&logo=githubactions&logoColor=white)](https://github.com/jaewon0502/agent-orchestrator/actions/workflows/ci.yml)
![Rust 1.100](https://img.shields.io/badge/Rust-1.100-B7410E?style=flat-square&logo=rust&logoColor=white)
![Stage: 2-alpha](https://img.shields.io/badge/Stage-2--alpha-8957E5?style=flat-square)
[![License: MIT](https://img.shields.io/github/license/jaewon0502/agent-orchestrator?style=flat-square&color=F59E0B)](LICENSE)

[왜 만드나요](#왜-만드나요) · [아키텍처](#어떻게-돌아가나요) · [검증·병합 파이프라인](#검증병합-파이프라인) · [핵심 엔지니어링 결정](#핵심-엔지니어링-결정) · [써 보기](#써-보기) · [로드맵](#로드맵) · [검증](#검증)

</div>

> [!IMPORTANT]
> **현재 상태: Rust 판 2-alpha입니다. 지금까지는 가짜 CLI로만 끝까지 돌려 봤습니다.**
> `orch`를 열어 하려는 일을 문장으로 쓰면 역질문 → 설계안 → 준비 → 계획을 거쳐 카드마다 작업·검사·판정·병합을 하고, 끝나면 완료 브리핑에서 결과를 내 저장소에 반영하거나 되돌립니다. 이 흐름은 진짜 `orch`를 가상 터미널에 띄우고 `claude` 자리에 가짜 CLI를 붙인 시험([`crates/orch/tests/`](crates/orch/tests/))으로 확인했습니다.
> **실제 `claude`·`agy`·`codex`로 목표 하나를 끝까지 돌린 기록은 아직 없습니다.** 지휘관(P1b)과 원격 호스트(P1c)도 아직 없고, 이 글에서 단계 이름을 붙여 적은 기능은 설계입니다.

> [!NOTE]
> **Python 판(`src/orch/`)은 얼려 둔 참조 구현입니다.** 2026-12-09에 새 코드는 전부 Rust로 짜기로 했고, Python 판은 동작의 정답지로만 남겨 두었다가 Rust 판이 같은 시나리오를 통과하면 지웁니다. 그날 정한 것(보안 격리는 빼고 품질 격리만 남기기 등)은 [docs/DECISIONS_2026-12-09.md](docs/DECISIONS_2026-12-09.md), 크레이트 구조는 [docs/RUST_ARCHITECTURE.md](docs/RUST_ARCHITECTURE.md), 전체 설계는 [DESIGN.md](DESIGN.md)에 있습니다. [USAGE.md](USAGE.md)의 설치와 화면 안내는 아직 Python 판 기준입니다.

---

## 한눈에 보는 핵심 특징

| 축 | 설계 원칙 | 구현 근거 |
|---|---|---|
| **코드로 강제** | 코드로 검사할 수 있는 규칙은 프롬프트·LLM 판단·기억에 맡기지 않음 | [`AGENTS.md`](AGENTS.md), [`DESIGN.md`](DESIGN.md) §0 |
| **다른 모델의 블라인드 판정** | 구현한 모델과 다른 모델(되도록 다른 회사)이 누가 만들었는지 모른 채 읽기만 하고 판정. 같은 모델밖에 없으면 병합하지 않고 기다리고, 사람이 그 목표만 모델 하나로 진행하기로 받아들이면 브랜치까지만 착지 | [`judging.rs`](crates/orch-engine/src/manager/judging.rs), [`router.rs`](crates/orch-engine/src/router.rs) |
| **실측으로 정하는 동시 실행** | 잰 메모리·CPU·디스크 여유로 새 작업자를 띄울지 정함. 최대 개수를 숫자로 정할 수도 있음 | [`sample.rs`](crates/orch-engine/src/manager/sample.rs), [`admission.rs`](crates/orch-engine/src/admission.rs) |
| **고정한 CLI 사본** | 시험한 버전이거나 필요한 플래그가 모두 있는 CLI를 상태 폴더에 복사해 두고 그 사본으로 작업자를 띄움 | [`pinned.rs`](crates/orch-engine/src/manager/pinned.rs) |
| **화면과 엔진의 분리** | 둘은 계약 크레이트로만 만나고, 화면이 엔진을 부르면 의존 방향 검사가 실패함 | [`orch-contract`](crates/orch-contract), [`xtask`](xtask) |

---

## 왜 만드나요

코딩 에이전트를 서너 개만 띄워도 사람이 바빠집니다. 터미널을 오가며 누가 막혔는지, 둘이 같은 일을 하고 있지 않은지, 한도가 찼는지 살피고, 결과를 합치기 전에 테스트를 돌리고 다른 모델에게 리뷰를 맡겨야 합니다. 에이전트를 늘릴수록 결국 **사람이 병목**이 됩니다.

어려운 점이 두 가지 더 있습니다.
1. 모델과 요금제는 자주 바뀌고 `agy`나 Codex 같은 CLI는 거의 매일 새 버전이 나와, **모델 이름을 박아 둔 스크립트는 금방 낡습니다.**
2. 병합까지 사람 없이 맡기려면, AI가 실수하거나 작업자 출력에 몰래 심어진 지시(**프롬프트 인젝션**)에 넘어가도 **나쁜 변경이 `main`에 들어가지 않아야 합니다.**

그래서 이 설계는 판단을 셋으로 나눕니다. 작업자를 지켜보고 교체할지는 **지휘관 AI**가, 어떤 모델을 쓸지는 **설정 파일**이, 병합할지는 **규칙대로만 움직이는 비-AI 관리 프로그램**이 정합니다.

---

## 어떻게 돌아가나요

시스템은 **네 층**으로 분리되어 각 층의 권한과 금지선이 명확합니다.

```mermaid
flowchart TD
    H["사람<br/>목표 입력 · 설계안 확정 · 지켜보기 · 정지"]
    M["관리 프로그램 (AI 아님)<br/>규칙 확인 · 실행 · 측정 · 테스트 · 병합"]
    C["지휘관 (AI 세션, 다음 판)<br/>감시 · 교체 · 재배정 · 재계획 판단"]
    W["작업자 (claude, agy, codex 같은 코딩 에이전트 CLI)<br/>카드 하나씩 구현 · 테스트 작성 · 판정"]
    R[("main")]

    H -- "orch 홈 화면 · orch stop" --> M
    M -- "이벤트 · 사람 메시지" --> C
    C -- "조치 요청 (MCP 도구)" --> M
    M -- "띄우기 · 끄기" --> W
    W -- "결과 · diff" --> M
    M -- "테스트 통과 + 다른 모델 PASS일 때만" --> R
```

| 층 | 하는 일 | 못 하는 일 |
|---|---|---|
| **사람** | 목표를 넣고, 역질문에 답하고, 설계안을 확정한 뒤 지켜보다가 언제든 멈춥니다. 끝나면 결과를 반영할지 정합니다 | - |
| **지휘관 (AI 세션, P1b)** | 작업자를 지켜보다가 방향이 틀렸거나 막힌 것은 죽이고 다시 배정합니다. 작업을 쪼개거나 계획을 고칩니다 | 병합, 판정, 키 사용, 셸, 파일 쓰기, 규칙 변경 |
| **관리 프로그램 (AI 아님)** | 작업자를 켜고 끄고, 메모리와 사용량을 재고, 테스트를 돌립니다. 지휘관의 요청이 규칙에 맞는지 확인한 뒤 대신 실행하고, 통과한 변경만 `main`에 합칩니다 | 판단. 코드에 적힌 대로만 움직입니다 |
| **작업자 (코딩 에이전트 CLI)** | 카드(작업 단위) 하나를 맡아 구현, 테스트 작성, 판정(다른 작업자의 변경에 PASS/FAIL 부여)을 합니다 | 정본 저장소에 커밋하거나 병합하기, 지휘관에게 직접 말 걸기. push·배포용 환경 변수는 넘겨주지 않습니다 |

지휘관은 다음 판(P1b)에 들어옵니다. 지금 판은 지휘관 없이 관리 프로그램이 정해진 규칙대로 배정하고 다시 시도합니다. 관리 프로그램과 작업자는 사람의 맥에서 사람 계정으로 돌고, 원격 Linux 호스트(선택)는 P1c에 들어옵니다.

---

## 검증·병합 파이프라인

목표 하나는 계획부터 `main` 병합까지 **기계적 게이트**를 순서대로 통과합니다. 기본 설정에서 수락 테스트는 구현과 다른 모델이 먼저 씁니다. 실패하는 수락 테스트가 `main`에 먼저 올라가지 않도록 전용 ref에 고정했다가, 구현이 통과할 때 **한 커밋으로 함께 병합**합니다. 여기서 `main`은 orch가 따로 두는 정본 저장소의 `main`이고, 내 저장소에는 완료 브리핑에서 반영을 골라야 들어갑니다.

```mermaid
flowchart LR
    A["목표 · 설계안 · 카드<br/>(역질문과 계획)"] --> B["수락 테스트 고정<br/>(refs/orch/acceptance)"]
    B --> C["작업자 구현<br/>(claude / agy / codex)"]
    C --> D["비실행 검사<br/>(경로 · 정적 · 보호파일)"]
    D --> E["결정적 검사<br/>(이 컴퓨터에서 저장소의 시험 도구)"]
    E --> F["다른 모델의 블라인드 판정<br/>(읽기만)"]
    F --> G["직렬 병합 큐<br/>(merge-tree + CAS)"]
    G --> H[("정본 main")] --> I["완료 브리핑<br/>(반영 · 되돌리기)"]
```

### 핵심 규칙

괄호 안의 `P1b`, `P2` 같은 표시는 그 기능이 들어올 단계이고, 아직 없다는 뜻입니다.

- **병합하려면 두 조건을 모두 채워야 합니다.** 수락 테스트, 전체 테스트, 경로 검사 같은 결정적 검사를 통과하고, 만든 모델과 **다른 회사 모델(불가 시 같은 회사의 다른 모델)**이 PASS를 줘야 합니다. 병합 큐는 저장소마다 하나씩 차례로 돌고, 마일스톤이 끝나면 병합된 `main`에서 증거 명령을 두 번 돌려 확인합니다. 병합 뒤 `main`이 깨졌을 때 자동으로 되돌리는 일은 P2입니다.
- **지휘관은 손이 묶여 있습니다(P1b).** 쓸 수 있는 도구는 관리 프로그램이 주는 MCP 도구뿐이고, 병합·판정·키 사용·셸·파일 쓰기 도구는 아예 없습니다. 사람이 건 정지와 보류도 풀 수 없으며, 대량 정지 조치는 2분 대기 후 실행되어 그사이 사람이 취소할 수 있습니다.
- **동시에 돌리는 작업자 수는 컴퓨터에 맞춥니다.** 잰 메모리·CPU·디스크 여유로 그때그때 정합니다. 직접 정하려면 `policy.toml`의 `[memory] max_workers`에 숫자를 적으세요. 그 수까지 돌리고, 작업자가 앞으로 얼마나 커질지는 따지지 않습니다. 그래서 자동일 때보다 많이 돌 수도 있습니다. 메모리가 실제로 모자라면 새로 시작하지 않고, 심하면 가장 늦게 시작한 작업자부터 하나씩 멈춥니다. 그 카드는 실패로 세지 않고 대기열로 돌려보냅니다. 제공사가 속도 제한으로 자주 거절하는 계정은 동시에 돌리는 수를 절반으로 줄였다가 천천히 되돌립니다. 카드의 우선순위나 진행 정도를 보고 고르는 일은 아직 없습니다. `agy`처럼 로그인을 나눠 쓸 수 없는 경로는 로그인 수만큼만 돌리고, 병합 대기가 1시간을 넘을 것 같으면 새 구현을 잠시 멈춥니다.
- **용량은 원격 호스트로 늘립니다(선택, P1c).** SSH로 접속되는 Linux 서버를 붙여 그 서버의 사람 계정에서 CLI를 돌립니다. 맥 안 Docker VM은 맥 메모리를 떼어 쓰므로 용량으로 세지 않습니다. Docker는 대회용 채점에만 쓸 계획이고, 이 채점은 아직 없습니다.
- **코드에 모델 이름이 없습니다.** `routes.toml`에 역할(`plan`, `test`, `build`, `verify`, `chore`)마다 offering 순서를 적고, 모델 칸에는 별칭이나 `"default"`만 씁니다.
- **일을 멈추고 사람에게 오는 보고는 세 가지입니다.** ① 사전 허가 없는 되돌릴 수 없는 외부 행동(배포·공개 push·결제 등, P3), ② 그 행동의 결과 불명(P3), ③ 같은 작업의 3연속 실패. 키 유출을 자동으로 차단하고 교체하는 기능은 2026-12-09 결정으로 뺐고, 로그와 화면에서 비밀값을 가리는 일만 남겼습니다.
- **중요한 동작은 사람이 확인합니다.** 착지, 설정 반영, 보류 해제 같은 동작은 화면의 확인창에서 `Enter`를 눌러야 실행됩니다. 승인 모드가 Auto인 목표만 끝나면 설계안에 적힌 곳(기본은 `orch/<목표>` 브랜치)에 스스로 반영합니다. 판정할 다른 모델이 없으면 `main` 대신 이 브랜치에 반영합니다. 에이전트 CLI 아래에서 보낸 조작은 거절합니다. 이 장치는 실수를 막는 것이지, 같은 계정에서 작정하고 도는 프로그램을 막는 것은 아닙니다. Touch ID·키체인 서명은 2026-12-09 결정으로 뺐습니다.

---

## 핵심 엔지니어링 결정

프롬프트를 감싸는 데 그치지 않고 **운영체제·DB·Git**을 코드로 직접 다룹니다. 괄호 안은 DESIGN.md의 절입니다.

| 영역 | 핵심 문제와 해결 방식 | 코드 |
|---|---|---|
| **Git 원자 병합 · 치팅 방지** | 작업자의 `.git`을 신뢰하지 않고 bare 정본에서 plumbing(`merge-tree --write-tree`, `commit-tree`, `update-ref`, `patch-id --verbatim`)만 실행. build 카드는 테스트 파일 수정이 금지되며 수락 테스트 ref와 구현을 단일 커밋으로 CAS 병합 (`§2.1`, `§9.1`) | [`gitops/`](crates/orch-engine/src/gitops)<br>[`merging.rs`](crates/orch-engine/src/manager/merging.rs) |
| **병합 큐의 복구** | 병합을 두 단계(COMMITTING → CAS → MERGED)로 기록하는 상태 기계를 입출력 없이 따로 떼고, 멈춤·바깥 잠금·사람 커밋이 끼어드는 모든 순서를 훑는 모델 시험을 붙임 (`§9.1`) | [`orch-mergeq`](crates/orch-mergeq)<br>[`orch-mergeq-model`](crates/orch-mergeq-model) |
| **실측 기반 입장 심사** | 맥에서는 프로세스를 띄우지 않고 `host_statistics64`·`sysctl`로 메모리와 압박을 읽고, 작업자 점유는 RSS 대신 `phys_footprint`로 잼. 위험하면 단계별로 덜어내고, 여유가 돌아와도 바로 다시 채우지 않음 (`§17.3`, `§17.5`) | [`sample.rs`](crates/orch-engine/src/manager/sample.rs)<br>[`admission.rs`](crates/orch-engine/src/admission.rs) |
| **쓰는 곳이 하나인 SQLite** | WAL + `synchronous=FULL` + `BEGIN IMMEDIATE`. 관리 프로그램이 도는 동안 DB는 그 메인 스레드만 쓰고, 화면의 요청은 메시지로 받아 걸음 사이에 처리함. 시계를 주입하므로 시험에서 시간을 마음대로 정할 수 있음 (`§2.2`) | [`orch-store`](crates/orch-store)<br>[`resident.rs`](crates/orch-engine/src/manager/resident.rs) |
| **소켓 상대 확인** | 유닉스 소켓 상대를 macOS는 `LOCAL_PEERTOKEN`(PID 재사용 구분), Linux는 `SO_PEERCRED`와 프로세스 트리로 확인하고, 확인하지 못하면 거절함 (`§2.1`) | [`peercheck.rs`](crates/orch-engine/src/peercheck.rs) |
| **CLI 버전 고정** | 사람의 CLI가 바뀌거나 지워져도 고정한 사본으로 계속 돌고, 띄운 것과 다르게 동작하면(`harness_drift`) 그 경로를 끔. 새 버전은 돈이 들지 않는 확인을 거쳐 따라가고, 어긋나면 앞 사본으로 되돌림 (`§4.7`) | [`pinned.rs`](crates/orch-engine/src/manager/pinned.rs) |

---

## 예시 설정이 가정하는 CLI와 구독

| 회사 | CLI | 구독 | 쓰임 |
|---|---|---|---|
| Anthropic | Claude Code (`claude -p`) | Claude 구독 | 작업자와 판정. 처음 만드는 설정은 설치되고 로그인된 CLI를 모두 씁니다. P1b의 첫 지휘관 후보 |
| Google | Antigravity CLI (`agy -p`) | Google AI Pro | 두 번째 회사의 작업자와 판정 |
| OpenAI | Codex | ChatGPT 구독(Rust 판) | Python 참조판(`orch`)에서는 꺼 둠: 설정 검사가 `codex` 하네스를 거절하므로 자격증명을 등록해도 쓸 수 없음. Rust 판은 ChatGPT 구독 로그인 경로(`codex_chatgpt`)로 작업자를 연결함 |

이것은 예시일 뿐이며, 구독이 바뀌면 코드는 두고 `routes.toml`만 바꿉니다. 지금 판이 띄우는 경로는 이 세 구독 로그인뿐이고, API 키 경로는 P3입니다. 교차 검증에서 '다른 회사' 여부는 구독을 판 곳이 아니라 **답을 만든 모델의 제작사**로 판정합니다(`agy`로 Claude 모델을 부르면 Anthropic 판정으로 계산).

지휘관은 P1b부터 Claude 세션이 맡습니다. `agy`는 내장 도구 잠금 시험과 Google의 서면 확인을 모두 통과해야 지휘관 후보가 됩니다(실제 사용은 P2부터). 후보가 하나도 없으면 지휘관 없이 관리 프로그램만으로 계속 돕니다.

---

## 써 보기

macOS와 Linux에서 작업자를 띄웁니다. 다만 Linux에서는 가짜 CLI로 하는 자동 시험만 해 봤습니다.

```bash
cargo build --release --locked -p orch   # target/release/orch
```

준비물은 git, Claude Code·agy·Codex 가운데 하나 이상, pytest가 있는 Python(예: 작업할 폴더의 `.venv`)입니다. Claude Code는 평소 로그인을 그대로 쓰고, agy와 Codex는 첫 화면의 `l`이나 `orch login agy`, `orch login codex`로 orch 전용 폴더에 한 번 로그인합니다. 작업할 폴더에서 `orch`를 열면 찾은 것과 만들 것을 보여 주고, `Enter`를 눌러야 만듭니다. 폴더는 커밋이 있는 Git 저장소, 일반 폴더, 빈 폴더를 모두 받지만 한 번에 한 폴더만 맡습니다.

| 명령 | 하는 일 |
|---|---|
| `orch` | 폴더를 준비하고 관리 프로그램을 띄운 뒤 화면을 엽니다 |
| `orch "하려는 일"` | 새 목표로 넘길지 물어봅니다. `멈춰`, `L42 보류 풀어 줘`처럼 이미 있는 동작이면 그 동작과 대상을 보여 줍니다. `Enter`를 눌러야 실행합니다 |
| `orch login agy\|codex [--home N \| --status]` | orch 전용 폴더에서 그 CLI의 로그인을 띄우거나, 로그인됐는지 알려 줍니다 |
| `orch stop` | 화면을 거치지 않고 바로 전체 정지합니다 |
| `orch status [--json]` | 지금 상태를 글이나 JSON으로 보여 줍니다 |
| `orch doctor` | 이 컴퓨터의 준비 상태와 최근 한 달의 비용 지표를 봅니다 |
| `orch cred add <종류>` | CLI에 로그인하거나, 웹훅 주소와 토큰을 숨은 입력으로 받아 보관합니다 |

화면을 닫을 때 진행 중인 목표가 있으면 일시정지, 백그라운드로 계속, 모두 멈추기 가운데 고릅니다. 화면이 갑자기 끊겨도 일시정지하고, 다시 열면 이어 갑니다. Python 판에서 쓰던 설치는 `yes`를 입력해야 DB를 백업한 뒤 새 판으로 바꾸며, 그 뒤로 Python 판에서는 열 수 없습니다.

실제 CLI로 돌리면 구독 한도를 씁니다.

---

## 로드맵

| 단계 | 상태 | 주요 내용 |
|---|---|---|
| **Python P0·P1a** | 끝(참조 구현) | `claude`·`agy` 어댑터와 측정, 수동 카드 하나의 흐름을 가짜 CLI로 검증 |
| **Rust 2-alpha** | **현재** | 화면 0~5(폴더 선택부터 완료 브리핑까지), 검사·판정·병합, CLI 증거와 M1 미리 보기, 착지와 되돌리기, 재시작 복구, 설정, doctor, 자리 비움 브리핑, 상주 등록과 알림, CLI 따라가기 |
| **Rust 2-beta** | 다음 | 나머지 플레이북과 품질 장치(가드레일, 웹 증거, 2안 비교, 교훈 등) |
| **실제 CLI 첫 완주** | 예정 | 사람이 자기 계정으로 목표 하나를 계획부터 `main` 병합까지 돌림. 끝나면 Python 판을 지움 |
| **P1b** | 다음 판 | 지휘관(Claude 헤드리스부터)과 교체, 대량 조치 2분 대기·취소, 메시지함 |
| **P1c** | 다음 판 | 주간 한도 경고, 원격 Linux 호스트 등록과 적합성 시험, 재배정 |
| **P2** | 예정 | breaker, 자동 revert, 결정 기록, 쪼개기·재계획, 지휘관 후보 대체 |
| **P3** | 예정 | API 경로용 게이트웨이와 가상 키, 되돌릴 수 없는 행동 브로커, 리드(하위 지휘관) |
| **P4** | 예정 | 모델 자동 발견, 실제 서빙 모델 확인, 판정자 품질 측정, CLI 새 버전의 유료 적합성 시험 자동 실행 |
| **P5** | 예정 | 실행 중인 작업자에게 말 걸기, HF Jobs·Colab, 원격 지휘관, 웹 대시보드 |

2-alpha와 2-beta의 경계는 [결정 기록](docs/DECISIONS_2026-12-09.md) 7절과 [PORTING.md](crates/orch-engine/PORTING.md) 2절에, P1b부터의 완료 기준은 [DESIGN.md](DESIGN.md) §14에 있습니다.

---

## 문서 안내

[DESIGN.md](DESIGN.md)는 4,000줄이 넘습니다. 0~19장은 구조와 규칙, 20~34장은 화면·품질 전략·계약입니다. 처음 읽으신다면 아래 순서를 권합니다.

1. **한눈에 보기, 용어 풀이**: 네 층의 역할과 문서 핵심 용어
2. **§0 고정 조건과 해석**: 설계 고정점과 약관 경계 정리
3. **§25 화면 0~5**: 문장 하나가 설계안, 실행, 완료 브리핑으로 이어지는 흐름
4. **§8 검증, §9 병합 게이트**: `main` 병합의 결정적 검사와 판정 조건
5. **§17 용량과 배치**: 실행 장소, 입장 심사, 덜어내기
6. **§27 화면과 엔진의 계약, §29 담당 경계**: 코드를 고칠 때
7. **§14 구현 단계, §15 남은 위험, §16 지휘관**: 앞으로 할 일

라우터(§4), 자격증명(§6), 사람 개입과 정지(§11)는 필요할 때 찾아보시면 됩니다. 함께 개발하는 규칙은 [CONTRIBUTING.md](CONTRIBUTING.md), Rust로 옮긴 순서와 남은 일은 [PORTING.md](crates/orch-engine/PORTING.md)에 있고, 합치기 전 설계 원문은 [docs/archive/](docs/archive/)에 있습니다.

---

## 한계 · 약관 경계 · 출처

> [!WARNING]
> **약관 회색지대 안내:** 공식 CLI를 자기 구독으로 헤드리스 실행(`-p`)하는 것은 문서상 근거가 있으나, 소비자 구독을 무인·대량 병렬로 돌려도 되는지는 제공사 정책이 유동적입니다. Google은 2026-12-01 약관 개정 이후 저장소 담당자 답변을 통해 수정하지 않은 `agy`의 다중 세션 호출은 허용(한도·남용 방지 동일 적용)하나 다른 에이전트의 모델 통로(proxy) 용도는 금지한다고 밝혔습니다. 실제 운용 전 각 회사의 최신 약관을 직접 확인하세요([DESIGN.md](DESIGN.md) §0, §15).

<details>
<summary>현재 기술적 한계와 미측정 항목 자세히 보기</summary>

- **실제 CLI로 완주한 적 없음**: 끝까지 이어지는 시험은 모두 가짜 CLI로 했습니다. Python 판의 어댑터는 유료 적합성 시험을 통과했지만([USAGE.md](USAGE.md) 7절), Rust 판을 실제 CLI로 끝까지 돌리는 일은 남아 있습니다.
- **시험 도구는 다섯 가지**: 결정적 검사는 저장소를 보고 pytest, vitest, jest, `go test`, `cargo test` 가운데 하나를 고릅니다. 패키지는 잠금 파일(`uv.lock`, `requirements.txt`, `package-lock.json`, `pnpm-lock.yaml`, `go.sum`, `Cargo.lock`)대로 저장소 밖에 한 번 설치해 함께 씁니다. yarn·bun·poetry 잠금 파일은 아직 읽지 못합니다. `requirements.txt`가 저장소 자신을 설치하면(`-e .`) 그 파일은 쓰지 않고 orch를 띄운 Python으로 검사합니다. 이런 저장소에 필요한 새 패키지는 사람이 그 Python에 설치하고 `requirements.txt`에 적어야 합니다. 패키지를 설치하지 못한 동안 떨어진 검사는 작업자의 실패로 세지 않습니다. 빈 폴더에서 시작하는 새 프로젝트는 Python, JavaScript(vitest), Go, Rust 가운데 이 컴퓨터에 도구가 있는 것으로 만듭니다. 어느 언어든 처음 열 때는 pytest가 있는 Python이 필요합니다.
- **브라우저 증거 없음**: 구동 증거는 명령 실행과 HTTP 요청까지입니다. 화면을 눌러 보거나 그림을 남기는 증거는 아직 없습니다.
- **지표 채점은 이 컴퓨터에서만**: '수치 올리기' 목표는 상태 폴더의 `datasets/`(보통 `~/.local/state/agent-orchestrator/datasets/`)에 사람이 넣어 둔 채점 스크립트(`<이름>.py`)와 정답 파일로 점수를 잽니다. 작업자에게 알려 주지 않을 뿐 읽지 못하게 막지는 않습니다([DESIGN.md](DESIGN.md) §8.7).
- **숫자 실측 전**: 맥 메모리 기준값과 작업자의 실제 점유는 24시간 실측으로 보정해야 합니다.
- **보안 격리 없음**: 작업자와 검사는 이 컴퓨터에서 사람 계정으로 돌고, orch가 따로 치는 샌드박스는 없습니다. `agy`와 `codex` 작업자는 각 CLI에 든 샌드박스를 켜고 띄우고, `claude` 작업자와 검사는 샌드박스 없이 돕니다. orch는 작업 폴더 밖에 쓰는 것을 막지 않고, 정본 저장소가 어긋나면 병합 큐를 멈춥니다. push·배포용 환경 변수는 넘겨주지 않지만, 작업자가 사람의 SSH 키로 push하는 것까지 막지는 못합니다([결정 기록](docs/DECISIONS_2026-12-09.md) 2절, 6절).
- **비용 자동 상한 없음**: 목표를 시작할 때 구독 한도에 여유가 있는지 보고, 한도를 다 쓴 경로는 풀릴 때까지 쉽니다. 하지만 돌고 있는 작업을 쓴 양 때문에 멈추지는 않습니다.
- **맥이 깨어 있어야 함**: 관리 프로그램이 이 맥에서 돕니다. 사람 없이 할 일이 남아 있는 동안에는 맥이 저절로 잠들지 않게 하지만, 덮개를 닫거나 사람이 잠자기를 고르는 것은 막지 못합니다.
- **판정자 정확도를 모름**: 판정자의 품질 측정은 P4입니다. 그 전까지는 먼저 고정한 수락 테스트와 결정적 검사가 주 방어선입니다.
- **Google 소비자 요금제 telemetry**: 활성화 시 대화가 제품 개선 및 사람 검토 대상이 될 수 있습니다.

</details>

<details>
<summary>참고한 설계와 출처 (Project Neumann, affaan-m/ECC) 보기</summary>

- **[Project Neumann 개발기](https://insightspiritmarket.com/nais-project-neumann-ai-native-development-20261001/)**: 총괄 지휘관이 작업자를 감시·교체하는 운영 방식, 한도 소진 시 지휘관 후보 대체, breaker(퍼저/부하), 상태 스냅샷 수집기, 메시지함 개념을 차용했습니다. 단, 기계적인 병합 순서·판정 확인은 지휘관이 아닌 비-AI 관리 프로그램으로 분리했습니다.
- **[affaan-m/ECC](https://github.com/affaan-m/ecc)**: 관점별 검토와 반박 검증, 키 없는 교차 검증과 엄격한 JSON 판정 파싱, 작업자 레인 규칙, 헛돌기 감지 신호, `git merge-tree` 충돌 예측, 요청 해시 묶인 승인 개념을 가져와 관리 프로그램 코드로 재구현했습니다(모델명 하드코딩 방식은 배제). 자세한 비교는 [DESIGN.md](DESIGN.md) §13을 참고하세요.

</details>

---

## 검증

```bash
# 1. 무료 전체 검증 (LLM 호출 없음): Rust 포맷·Clippy·크레이트별 검사·워크스페이스 시험·의존성·워크플로 검사, ruff, 병렬 pytest
./verify.sh

# 2. Rust 시험만
cargo test --workspace --locked
```

`./verify.sh`에는 Python 3.12 이상, ruff, pytest와 Rust 도구 체인(rustup으로 설치한 `cargo`. 판은 [`rust-toolchain.toml`](rust-toolchain.toml)이 고정)이 필요합니다. `cargo`가 없으면 Rust 검사를 건너뛰지 않고 이유를 알리며 멈춥니다. 시험은 가짜 CLI만 쓰므로 로그인도 구독 한도도 필요 없습니다.

Rust 판을 실제 엔진과 가짜 CLI로 끝까지 돌리는 시험은 [`crates/orch/tests/`](crates/orch/tests/)의 `coupling*`에 있습니다. Python 참조 구현의 종단 시험([`tests/e2e/`](tests/e2e/)), Docker 검사(`ORCH_DOCKER_TESTS=1`), 유료 적합성 시험(`orch-p0`)을 돌리는 법은 [USAGE.md](USAGE.md)에 있습니다.

## 라이선스

[MIT](LICENSE)
