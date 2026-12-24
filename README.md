<div align="center">

<img src="docs/assets/banner.png" alt="agent-orchestrator" width="100%" />

# agent-orchestrator

**여러 코딩 에이전트 CLI를 동시에 돌리고, 코드로 강제되는 검증·교차 판정·원자 병합을 거쳐 `main`까지 완주시키는 멀티 에이전트 오케스트레이터**

[![CI](https://img.shields.io/github/actions/workflow/status/jaewon0502/agent-orchestrator/ci.yml?branch=main&style=flat-square&label=CI&logo=githubactions&logoColor=white)](https://github.com/jaewon0502/agent-orchestrator/actions/workflows/ci.yml)
![Python 3.12+](https://img.shields.io/badge/Python-3.12%2B-3776AB?style=flat-square&logo=python&logoColor=white)
![Dependencies: 0](https://img.shields.io/badge/Dependencies-0%20(stdlib%20only)-2EA043?style=flat-square)
![Tests: 3,000+](https://img.shields.io/badge/Tests-3%2C000%2B-0A9EDC?style=flat-square&logo=pytest&logoColor=white)
![Stage: P1a](https://img.shields.io/badge/Stage-P1a%20Single%20Flow-8957E5?style=flat-square)
[![License: MIT](https://img.shields.io/github/license/jaewon0502/agent-orchestrator?style=flat-square&color=F59E0B)](LICENSE)

[왜 만드나요](#왜-만드나요) · [아키텍처](#어떻게-돌아가나요) · [검증·병합 파이프라인](#검증병합-파이프라인) · [핵심 엔지니어링 결정](#핵심-엔지니어링-결정) · [로드맵](#로드맵) · [빠른 검증](#검증)

</div>

> [!IMPORTANT]
> **현재 상태: P1a(단일 흐름과 메모리)까지 구현했습니다.**
> 사람이 치는 `orch`(설정 안내·홈 화면)와 `orch stop`이 동작하며, 목표 하나가 수동 카드 → 수락 테스트 ref 고정 → build → 비실행 검사 → 컨테이너 결정적 검사 → 타사 모델 판정 → 로컬 `main` 원자 병합까지 이어집니다.
> 다만 지금까지의 종단 검증은 `claude`·`agy`를 흉내 내는 가짜 CLI(`tests/e2e/`)와 일부 유료 카나리 시험으로 수행했고, **실제 CLI로 목표를 끝까지 완주하는 실행과 지휘관(P1b)·원격 호스트(P1c)는 다음 단계**입니다. 중심 문서는 [DESIGN.md](DESIGN.md)와 [USAGE.md](USAGE.md)입니다. 설계서는 2026-12-09에 하나로 합쳤습니다. 0~19장은 지금 구조, 20~34장은 풀스크린 TUI·자유 양식 Phase 0 스캐폴딩·품질 전략을 담은 다음 개편이며, 합치기 전 원문과 뒤로 미룬 고급 보안 설계는 [docs/archive/](docs/archive/)에 있습니다.

> [!NOTE]
> **다음 판은 Rust로 새로 짭니다(2026-12-09 결정).** 지금 코드(`src/orch/`, Python)는 동작의 정답지로 얼려 두고, 새 코드는 전부 Rust로 짜며 화면은 Ratatui로 만듭니다. 크레이트 구조는 [docs/RUST_ARCHITECTURE.md](docs/RUST_ARCHITECTURE.md), 그날 정한 것 전체(보안 격리는 빼고 품질 격리만 남기기 등)는 [docs/DECISIONS_2026-12-09.md](docs/DECISIONS_2026-12-09.md)에 있습니다. 이 문서의 배지·설치·실행 안내는 지금의 Python 판 기준입니다.

---

## 한눈에 보는 핵심 특징

| 축 | 설계 원칙 | 구현 근거 |
|---|---|---|
| **Zero Runtime Dependencies** | Python 3.12+ 표준 라이브러리만으로 구현 (`dependencies = []`) | [`pyproject.toml`](pyproject.toml) |
| **Enforce by Code** | 코드로 검사할 수 있는 규칙은 프롬프트·LLM 판단·기억에 맡기지 않음 | [`AGENTS.md`](AGENTS.md), [`DESIGN.md`](DESIGN.md) §0 |
| **Cross-Vendor Blind Judge** | 구현한 모델과 다른 회사 모델이 스냅샷만 보고 블라인드 판정 | [`src/orch/judge.py`](src/orch/judge.py) |
| **Dynamic OS Admission** | 고정 동시성 없이 macOS `phys_footprint`·압박/Linux PSI 실측으로 제어 | [`src/orch/measure/mac.py`](src/orch/measure/mac.py), [`src/orch/admission.py`](src/orch/admission.py) |
| **CLI Drift Self-Healing** | CLI 사본 고정, 무료 `--help` 검사 후 자동 추적 및 `harness_drift` 자동 롤백 | [`src/orch/cliver.py`](src/orch/cliver.py) |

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
    H["사람<br/>목표 입력 · 지켜보기 · 정지"]
    M["관리 프로그램 (AI 아님)<br/>규칙 확인 · 실행 · 측정 · 테스트 · 병합"]
    C["지휘관 (AI 세션)<br/>감시 · 교체 · 재배정 · 재계획 판단"]
    W["작업자 (claude, agy 같은 코딩 에이전트 CLI)<br/>카드 하나씩 구현 · 테스트 작성 · 판정"]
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
| **사람** | 목표를 넣고 지켜보다가 언제든 멈춥니다. 그 밖에는 네 가지 보고만 받습니다 | - |
| **지휘관 (AI 세션)** | 작업자를 지켜보다가 방향이 틀렸거나 막힌 것은 죽이고 다시 배정합니다. 작업을 쪼개거나 계획을 고칩니다 | 병합, 판정, 키 사용, 셸, 파일 쓰기, 규칙 변경 |
| **관리 프로그램 (AI 아님)** | 작업자를 켜고 끄고, 메모리와 사용량을 재고, 테스트를 돌립니다. 지휘관의 요청이 규칙에 맞는지 확인한 뒤 대신 실행하고, 통과한 변경만 `main`에 합칩니다 | 판단. 코드에 적힌 대로만 움직입니다 |
| **작업자 (코딩 에이전트 CLI)** | 카드(작업 단위) 하나를 맡아 구현, 테스트 작성, 판정(다른 작업자의 변경에 PASS/FAIL 부여)을 합니다 | 커밋, 병합, push, 다른 키 사용, 지휘관에게 직접 말 걸기 |

관리 프로그램과 지휘관은 맥(macOS) 한 대에 상주하고, 작업자는 그 맥이나 원격 Linux 호스트(선택)에서 돕니다. 처음 준비([USAGE.md](USAGE.md) 1절)를 마치면 사람이 칠 명령은 **`orch`**(홈 화면: 상태판 · 지금 할 일 · 자연어 입력 칸)와 **`orch stop`**(즉시 전체 정지) 둘뿐입니다.

---

## 검증·병합 파이프라인

목표 하나는 계획부터 `main` 병합까지 **기계적 게이트**를 순서대로 통과합니다. 실패하는 수락 테스트가 `main`에 먼저 올라가는 일을 막기 위해, 수락 테스트는 전용 ref에 고정했다가 구현이 통과할 때 **한 커밋으로 원자적 병합**합니다.

```mermaid
flowchart LR
    A["목표 · 카드<br/>(계획/수동)"] --> B["수락 테스트 고정<br/>(refs/orch/acceptance)"]
    B --> C["작업자 구현<br/>(claude / agy)"]
    C --> D["비실행 검사<br/>(경로 · 정적 · 보호파일)"]
    D --> E["R2 결정적 검사<br/>(네트워크 차단 Docker)"]
    E --> F["타사 블라인드 판정<br/>(R0 도구 잠금)"]
    F --> G["직렬 병합 큐<br/>(merge-tree + CAS)"]
    G --> H[("로컬 main")]
```

### 핵심 규칙

괄호 안의 `P1a`, `P2` 같은 표시는 그 기능이 들어오는 구현 단계입니다.

- **병합하려면 두 조건을 모두 채워야 합니다.** 수락 테스트, 전체 테스트, 경로 검사 같은 결정적 검사를 통과하고, 만든 모델과 **다른 회사 모델(불가 시 같은 회사의 다른 모델)**이 PASS를 줘야 합니다. 병합 큐는 저장소마다 직렬로 돌며, 병합 뒤 `main`이 깨지면 자동으로 revert하고 카드를 다시 엽니다(P2).
- **지휘관은 손이 묶여 있습니다.** 쓸 수 있는 도구는 관리 프로그램이 주는 MCP 도구뿐이고, 병합·판정·키 사용·셸·파일 쓰기 도구는 아예 없습니다. 사람이 건 정지와 보류도 풀 수 없으며, 대량 정지 조치는 2분 대기 후 실행되어 그사이 사람이 취소할 수 있습니다.
- **동시에 돌리는 작업자 수는 컴퓨터에 맞춥니다.** 실행 장소마다 잰 메모리·CPU·디스크 여유와 제공사 속도 제한 신호로 그때그때 정합니다. 직접 정하려면 `policy.toml`의 `[memory] max_workers`에 숫자를 적으세요. 그 수까지 돌리고, 작업자가 앞으로 얼마나 커질지는 따지지 않습니다. 그래서 자동일 때보다 많이 돌 수도 있습니다. 메모리가 실제로 모자라면 새로 시작하지 않고, 심하면 돌던 작업도 멈췄다가 나중에 다시 합니다. (`agy`처럼 로그인을 나눠 쓸 수 없는 경로는 로그인 수만큼만 실행, 병합 대기열이 1시간 넘게 밀리면 새 구현 잠시 중지)
- **용량은 원격 호스트로 늘립니다(선택).** SSH와 Docker가 되는 Linux 서버를 붙일수록 작업자 자리가 늘어납니다. 맥 안 VM/Docker는 맥 메모리를 떼어 쓰므로 격리용으로만 쓰고 용량으로 세지 않습니다.
- **코드에 모델 이름이 없습니다.** `routes.toml`에 역할(`plan`, `test`, `build`, `verify`, `chore`)마다 offering 순서를 적고, 모델 칸에는 별칭이나 `"default"`만 씁니다([테스트로 코드 내 모델 ID 금지 강제](tests/test_no_model_ids.py)).
- **사람에게 오는 보고는 네 가지뿐입니다.** ① 사전 허가 없는 되돌릴 수 없는 외부 행동(배포·공개 push·결제 등), ② 그 행동의 결과 불명, ③ 같은 계보에서 3연속 실패, ④ 키 유출(자동 차단·격리·교체 후 보고).
- **본인 확인을 우회하지 못하게 합니다.** 승인·보류 해제·설정 반영은 Touch ID 키체인 서명(P1b) 또는 터미널 짧은 코드(P1a)를 거쳐야 통과하며, 같은 OS 계정의 에이전트 대리 실행을 막습니다.

---

## 핵심 엔지니어링 결정

이 프로젝트는 단순한 프롬프트 래핑이 아니라 **운영체제·DB·Git 내부 구조·보안 경계**를 코드로 통제하는 데 집중했습니다.

| 영역 | 핵심 문제와 해결 방식 | 코드 |
|---|---|---|
| **Git 원자 병합 · 치팅 방지** | 작업자의 `.git`을 신뢰하지 않고 bare 정본에서 plumbing(`merge-tree --write-tree`, `commit-tree`, `update-ref`, `patch-id --verbatim`)만 실행. build 카드는 테스트 파일 수정이 금지되며 수락 테스트 ref와 구현을 단일 커밋으로 CAS 병합 (`§2.1`, `§9.1`) | [`gitops.py`](src/orch/gitops.py)<br>[`mergeq.py`](src/orch/mergeq.py) |
| **OS 실측 기반 동적 스케줄링** | macOS에서 실제 점유보다 낮게 나오는 RSS 대신 `libproc` `phys_footprint`, `vm_stat`, `compressor` 압박을 측정하고, Linux에서는 PSI(`memory.full` 등)를 읽어 3단계 덜어내기(shedding)와 히스테리시스 재입장을 수행 (`§17.3`, `§17.5`) | [`measure/mac.py`](src/orch/measure/mac.py)<br>[`admission.py`](src/orch/admission.py) |
| **단일 Writer SQLite & 결정적 루프** | WAL + `synchronous=FULL` + `BEGIN IMMEDIATE` 및 중첩 `SAVEPOINT`를 한 메인 스레드만 소유. 워커 스레드는 결과를 콜백 큐로만 전달하고, `tick()`은 주입된 시계(clock)로 결정적 테스트 가능 (`§2.2`) | [`store/db.py`](src/orch/store/db.py)<br>[`manager/core.py`](src/orch/manager/core.py) |
| **소켓 피어 인증 · 인젝션 격리** | Unix 도메인 소켓 피어를 `LOCAL_PEERTOKEN` (`pidversion` 포함으로 PID 재사용 방어) / `SO_PEERCRED` 및 프로세스 트리로 검증(fail-closed). 표준 라이브러리로 직접 구현한 stdio JSON-RPC 2.0 MCP 서버 제공 (`§2.1`, `§16.2`) | [`peercheck.py`](src/orch/peercheck.py)<br>[`mcp/server.py`](src/orch/mcp/server.py) |
| **벤더 CLI 업데이트 내성** | `claude`·`agy` 실행 사본을 상태 디렉터리에 고정하고, 6시간마다 무료 `--version`/`--help` 호환성 검사 통과 시에만 자동 추적. 첫 3회 시도에서 `harness_drift` 발생 시 이전 사본으로 자동 롤백 (`§4.7`) | [`cliver.py`](src/orch/cliver.py) |

---

## 예시 설정이 가정하는 CLI와 구독

| 회사 | CLI | 구독 | 쓰임 |
|---|---|---|---|
| Anthropic | Claude Code (`claude -p`) | Claude 구독 | 작업자, 첫 지휘관 후보 |
| Google | Antigravity CLI (`agy -p`) | Google AI Pro | Anthropic이 아닌 두 번째 회사의 작업자, 교차 판정의 기본 경로 |
| OpenAI | Codex | ChatGPT 구독(Rust 판) | Python 참조판(`orch`)에서는 꺼 둠: 설정 검사가 `codex` 하네스를 거절하므로 자격증명을 등록해도 쓸 수 없음. Rust 판은 ChatGPT 구독 로그인 경로(`codex_chatgpt`)로 작업자를 연결함 |

이것은 기본 설정일 뿐이며, 구독이 바뀌면 코드는 두고 `routes.toml`과 자격증명 등록만 바꿉니다. 교차 검증에서 '다른 회사' 여부는 구독을 판 곳이 아니라 **답을 만든 모델의 제작사**로 판정합니다(`agy`로 Claude 모델을 부르면 Anthropic 판정으로 계산).

지휘관은 P1b부터 Claude 세션이 맡습니다. `agy`는 내장 도구 잠금 시험(P0)과 Google의 서면 확인을 모두 통과해야 지휘관 후보가 됩니다(실제 사용은 P2부터). 후보가 하나도 없으면 지휘관 없이 관리 프로그램만으로 계속 돕니다.

---

## 로드맵

단계마다 잘 되는 경우와 막아야 하는 경우의 완료 기준이 [DESIGN.md](DESIGN.md) §14에 정의되어 있습니다.

| 단계 | 상태 | 이름 | 주요 내용 |
|---|---|---|---|
| **P0** | 완료 | 어댑터 | `claude`·`agy` 격리 실행 및 공통 이벤트 정규화, 도구 잠금 시험, macOS 메모리 측정, 로그인/구독 확인 |
| **P1a** | **현재** (가짜 CLI 검증) | 단일 흐름과 메모리 | 목표 1개 수동 카드 → 수락 ref 고정 → 비실행/R2 검사 → R0 교차 판정 → 원자 병합, 맥 입장 심사/덜어내기, 3연속 보류, CLI 사본/자동 추적, `orch` 홈 화면 최소판 · `orch stop` |
| **P1b** | 다음 | 지휘관 핵심 | Claude 헤드리스 지휘관 및 교체, 대량 조치 2분 대기·취소, 홈 화면 지휘관/메시지함, 입력 칸 모델 해석, Touch ID + 키체인 ACL 서명 |
| **P1c** | 예정 | 한도와 원격 | 한도 묶음 속도 조절, 주간 한도 경고, 원격 Linux 호스트 등록/적합성 시험, SSH 단절 내성, 원격 자격증명, 재배정 |
| **P2** | 예정 | 병렬·품질·판단 | 의존성 스케줄러, 계획 자동 작성·심사, breaker, 자동 revert, 결정 기록, 알림, 쪼개기/재계획, 지휘관 후보 대체 |
| **P3** | 예정 | 자격증명과 리드 | API 경로용 LiteLLM 게이트웨이/가상 키, 되돌릴 수 없는 행동 브로커, 키 유출 대응, 리드(하위 지휘관) |
| **P4** | 예정 | 레지스트리 | 모델 자동 발견, 실제 서빙 모델 확인, 판정자 품질 측정, CLI 새 버전 유료 적합성 시험 자동 실행/승격 |
| **P5** | 예정 | 확장 | 실행 중인 작업자에게 말 걸기, HF Jobs·Colab, microVM 격리, 원격 지휘관, 웹 대시보드 |

---

## 문서 안내

[DESIGN.md](DESIGN.md)는 1,900줄이 넘습니다. 처음 읽으신다면 아래 순서를 권합니다.

1. **한눈에 보기, 용어 풀이**: 네 층의 역할과 문서 핵심 용어
2. **§0 고정 조건과 해석**: 설계 고정점과 약관 경계 정리
3. **§16.1~16.3 지휘관**: 지휘관 원칙, 허용/금지 권한
4. **§8 검증, §9 병합 게이트**: `main` 병합의 결정적·교차 판정 조건
5. **§17 용량과 배치**: 실행 장소, 입장 심사, 3단계 덜어내기
6. **§14 구현 단계, §15 남은 위험, §19 경로·설정·CLI 명세**

라우터(§4), 자격증명(§6), 사람 개입과 정지(§11)는 필요할 때 찾아보실 수 있으며, 전체 사용 흐름과 남은 세부 빈틈은 [USAGE.md](USAGE.md)에 정리되어 있습니다.

---

## 한계 · 약관 경계 · 출처

> [!WARNING]
> **약관 회색지대 안내:** 공식 CLI를 자기 구독으로 헤드리스 실행(`-p`)하는 것은 문서상 근거가 있으나, 소비자 구독을 무인·대량 병렬로 돌려도 되는지는 제공사 정책이 유동적입니다. Google은 2026-12-01 약관 개정 이후 저장소 담당자 답변을 통해 수정하지 않은 `agy`의 다중 세션 호출은 허용(한도·남용 방지 동일 적용)하나 다른 에이전트의 모델 통로(proxy) 용도는 금지한다고 밝혔습니다. 실제 운용 전 각 회사의 최신 약관을 직접 확인하세요([DESIGN.md](DESIGN.md) §0, §15).

<details>
<summary>현재 기술적 한계와 미측정 항목 자세히 보기</summary>

- **숫자 실측 진행 중**: 맥 메모리 기준값, 작업자 실제 점유, Docker·VM 메모리, 일부 CLI 플래그 동작은 P0~P3 실측으로 보정합니다.
- **실제 CLI 종단 완주 전**: P0·P1a 코드와 다수의 P0 유료 카나리 시험은 통과했으나, 24시간 메모리 실측 및 실제 CLI로 목표 1개를 끝까지 병합하는 실행은 남아 있습니다([USAGE.md](USAGE.md) 7절).
- **비용 자동 상한 없음**: 구독 한도 소진 후 원격 API 경로는 홈 화면 상태판 금액 표시와 알림(P2)으로만 경고합니다.
- **맥 상주 의존성**: 관리 프로그램과 지휘관이 맥에만 있어, 미완료 작업이 있는 동안 `caffeinate`로 자동 잠자기를 막습니다(덮개를 닫으면 잠듦).
- **판정자 정확도 측정은 P2·P4 이후**: 그 전까지는 수락 테스트 ref 분리와 R2 결정적 검사가 주 방어선입니다.
- **동일 OS 계정 격리 한계**: 피어 검사와 본인 확인(P1b Touch ID)으로 방어하나, 같은 OS 사용자 권한 안에서 도는 다른 에이전트에 대한 완전한 OS 격리는 아닙니다.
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

# 2. 실제 Docker 컨테이너 기반 R2 검사 포함
ORCH_DOCKER_TESTS=1 ORCH_R2_IMAGE=orch-r2:local ./verify.sh

# 3. 실제 유료 모델을 호출하는 P0 적합성 시험 (터미널에서 'yes' 직접 입력 필요)
orch-p0 checks run --kind paid --confirm-paid-tests
```

`./verify.sh`에는 Python 3.12 이상, ruff, pytest와 Rust 도구 체인(rustup으로 설치한 `cargo`. 판은 [`rust-toolchain.toml`](rust-toolchain.toml)이 고정)이 필요합니다. `cargo`가 없으면 Rust 검사를 건너뛰지 않고 이유를 알리며 멈춥니다.

P1a 완료 기준 종단 테스트는 [`tests/e2e/`](tests/e2e/)에서 가짜 `claude`·`agy`로 검증하며, 원격 VM 전송 시험은 `ORCH_R2_SSH_TARGET`을 추가로 지정해 실행합니다.

## 라이선스

[MIT](LICENSE)
