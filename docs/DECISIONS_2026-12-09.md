# 2026-12-09 소유자 결정 기록

이날 소유자가 정한 것을 한곳에 모았다. 1절(구현 언어)은 `c/rust-docs` PR이, 2절(격리)·3절(v5 질문의 답)·4절 3번(문서 통합)은 `c/design-merge` PR이 [DESIGN.md](../DESIGN.md) 본문에 반영했다. 4절 1·2·4번(첫 Rust 판 범위, Codex 켜기, Python 판 실제 CLI 첫 실행)은 아직 본문에 넣지 않았으므로, 이 셋은 본문과 다르면 이 문서가 맞다. 5절의 담당 항목은 2026-12-10에 확정되어 `c/collab-rust` PR이 [CONTRIBUTING.md](../CONTRIBUTING.md)와 `.github/lanes.toml`에 반영했다. 통합 전 원문은 [archive/](archive/)에 있다. 6절은 2026-12-14에 정한 것을 모았고, 각 항목이 어느 PR로 반영되는지 그 절에 적었다. 7절은 2026-12-16에 정해 팀 B가 동의한 것으로, 6절 1·2번과 5번의 일부를 바꾼다.

## 1. 구현 언어: Rust

1. 앞으로 새로 짜는 코드는 전부 Rust다. 엔진, TUI, CI와 저장소 도구가 모두 여기에 든다.
2. `src/orch/`(Python)는 참조 구현으로 얼린다. 새 기능을 넣지 않고 고치지도 않는다. 동작의 정답지로 쓰다가, Rust 판이 같은 시나리오를 통과하면 별도 PR로 지운다([RUST_ARCHITECTURE.md](RUST_ARCHITECTURE.md) 7절).
3. 지금 있는 Python 도구(`scripts/lane_guard.py`, `verify.sh`가 부르는 검사 등)는 그대로 쓴다. 고칠 일이 생기면 그때 Rust(`xtask`)로 옮긴다.
4. TUI는 Ratatui로 만든다(DESIGN §22.2).
5. 화면과 엔진 사이의 내부 계약은 Rust 타입이 정본이다. 외부로 나가는 `orch status --json`만 JSON Schema를 커밋해 고정한다.
6. 크레이트 경계는 [RUST_ARCHITECTURE.md](RUST_ARCHITECTURE.md)를 따른다.
7. 엔진 내부 설계(비동기 구조, 모듈 구성, 에러 타입 등)는 미리 정하지 않고 구현하면서 정한다. 설계 문서는 "무엇을 하는가"를 정하고, "어떻게 짜는가"는 코드가 정한다.
8. 배포 방식(GitHub Releases, Homebrew, `cargo install` 등)은 나중에 정한다.

## 2. 격리: 보안 격리는 없애고 품질 격리만 남긴다

v5의 최상위 순서(`U37`: 결과물 품질 → 사람의 노력 최소화 → 편의)를 따라, 결과물을 지키지 않는 보안 격리는 없앤다.

**없애는 것**

- Claude 작업자 샌드박스(`bwrap`·`socat` 전제 포함)
- 빈 `CLAUDE_CONFIG_DIR`로 작업자 띄우기. 사람의 평소 Claude 로그인을 그대로 쓴다
- Docker 모드 강제(밤샘 실행, 외부 입력 카드 포함). 검사는 늘 로컬 모드로 돈다(아래 4번 예외)
- 시도별 자격증명 분리, 원격 호스트의 작업자 계정 분리·sudoers·망 차단
- 키 유출 자동 대응(DESIGN §6.4). 사람에게 오는 보고는 네 가지에서 세 가지가 된다
- Touch ID와 키체인 서명([보관 문서](archive/SECURITY_BACKLOG_FUTURE.md)에 이미 있는 고급 보안 전부)

**남기는 것 (품질 격리)**

- build 카드는 테스트 파일을 고치지 못한다
- 판정자는 읽기만 하고, 누가 만들었는지 모르는 상태로 판정한다
- 수락 테스트는 구현을 맡지 않은 다른 모델이 먼저 써서 고정한다
- 보호 파일, 병합 게이트(결정적 검사와 다른 모델의 PASS), 지휘관이 병합·판정 도구를 갖지 않는 것

**보안처럼 보이지만 품질을 지키던 장치 5개**

| 번호 | 장치 | 결정 |
|---|---|---|
| 1 | 작업 폴더 밖 쓰기 막기 | 막지 않고 잡아낸다. 관리 프로그램이 정본 저장소의 무결성을 매번 대조하고, 어긋나면 병합 큐를 멈춘다 |
| 2 | 작업자에게 push·배포 자격증명 주지 않기 | 유지(환경 변수 비우기). 작업자가 병합 게이트와 `U57`을 건너뛰지 못하게 한다 |
| 3 | 판정자와 작업자의 기억 분리(agy 로그인 홈 정리) | 유지. 블라인드 판정을 지킨다 |
| 4 | ML 채점 데이터 숨기기 | 대회용 목표만 선택으로 Docker에서 돌리고, 나머지는 "지표 격리 약함" 배지만 띄운다 |
| 5 | 사람 확인 코드 | 확인 코드 대신 Enter 확인으로 단순화한다 |

- 로그와 화면에서 비밀값을 가리는 기능(`redact`)은 남긴다. 오픈소스라 사용자가 로그를 그대로 이슈에 붙일 수 있다.
- 패키지 설치와 네트워크가 필요한 테스트는 Docker 없이 돈다. 패키지 추가 승인 흐름은 품질·자동화 장치라 남긴다.
- 원격 호스트 설계는 "SSH로 접속해 CLI 돌리기"로 단순해진다.

## 3. v5 미결정 질문의 답 (v5 14장, 지금 [DESIGN.md](../DESIGN.md) §34)

| 질문 | 답 |
|---|---|
| 1. 1단 온보딩의 Claude 자격증명 | 사람의 평소 로그인을 그대로 쓴다 |
| 2. 모델이 하나뿐일 때 | 추천안 그대로. 빨간 `단일 판정` 배지와 확인 뒤 포그라운드에서 브랜치 착지까지만 허용하고, `main` 자동 병합과 무인 상주는 막는다 |
| 3. 무인 상주의 격리 기본값 | 질문이 없어졌다. 늘 로컬 모드다(2절 4번 예외) |
| 4. Linux에서 Claude 샌드박스를 못 켤 때 | 샌드박스 없이 돌린다 |
| 5. 구현 언어 | Rust(1절) |

## 4. 범위와 순서

1. Rust 첫 판의 범위: 목표 하나가 실제 CLI로 계획부터 `main` 병합까지 끝나는 것과, v5 화면 중 꼭 필요한 부분. 지휘관(P1b)과 원격 호스트(P1c)는 다음 판이다.
2. Codex를 켠다. Codex 어댑터는 Codex 계정이 있는 팀 B가 맡는다(유료 시험은 자기 계정으로만 돌리는 규칙 때문).
3. 문서는 새 DESIGN.md 하나로 합치고, v4 문서와 보안 보관 문서는 `docs/archive/`로 옮긴다(다음 PR).
4. Rust로 옮기기 전에 Python 판으로 실제 CLI 첫 실행을 한 번 한다. 코드는 고치지 않고 돌릴 수 있는 데까지 돌려 막힌 곳과 실제 동작을 기록하고, 그 기록을 Rust 설계에 반영한다(팀 B).

## 5. 아직 열린 것

- (2026-12-10 닫음) 엔진 담당과 화면 담당: 엔진은 팀 A(소유자), 화면은 팀 B로 확정했다. 2026-12-14에 Rust 엔진 이식은 팀 B로 넘겼다(6절 1번). 2026-12-16에 S5b의 앞 단계(2-alpha)는 팀 A가 짓고 그 뒤를 팀 B로 넘기기로 했다(7절 2번). 어댑터 담당은 계정을 따르므로 그대로다(Claude·agy 팀 A, Codex 팀 B). 협업 규칙(레인, 계약 변경, Mock과 결합 시험, 화면 스냅숏, 설계서 절 주인, 결합 지점)은 [CONTRIBUTING.md](../CONTRIBUTING.md)에 있다.
- 배포 방식.
- 2026-12-07 '코드로 강제' 점검에서 남은 소유자 결정 4개(card_problem 보류의 unhold 거절, `blocked` 시도를 판정으로 보낼지, 단계 사다리 모양, 빈 후보의 수락 테스트만 병합): Rust 엔진을 설계할 때 다시 꺼낸다. 같은 목록의 'R2 작업자 배치 단계'는 2절로 질문이 없어졌고, 'Claude 거부 규칙 유료 시험'은 2026-12-08에 통과했다(USAGE.md 7절).

## 6. 2026-12-14 결정

이날 소유자가 정한 것이다. 1·2번은 #94가 [CONTRIBUTING.md](../CONTRIBUTING.md), [AGENTS.md](../AGENTS.md), `.github/lanes.toml`에 반영하고, 3·4번은 #99에 적은 결정이다. 5번은 외부 감사(Gemini 2차 감사 포함)를 코드와 대조한 뒤 정한 것으로, 적힌 PR들이 반영한다.

1. Rust 엔진 이식과 결합 시험은 팀 B의 새 레인 `b4`로 넘긴다(#94). `orch-engine`, `orch-store`(DB 이전 빼고), `orch-mergeq`, `orch-mergeq-model`, Claude·agy 어댑터, Mock 시나리오, 결합 시험이 여기에 든다. Python 참조 구현, 설계서 각 절, 유료 시험은 지금까지의 담당이 그대로 맡는다. 화면 설계 절과 Codex 유료 시험은 팀 B 담당으로 남는다. 2026-12-16에 S5b 2-alpha 엔진은 팀 A가 맡기로 바꿨다(7절 2번).
2. 넘기는 시점: 진행 중인 엔진 PR은 종전 레인 지도로 먼저 넣고, #94는 마지막에 병합한다. 순서는 #88 → #91·#92 → #101 → #86 → #89 → #90 → #87(검토에서 막은 것을 고친 뒤) → #95~#98을 #87 위에 다시 맞춤 → #94다. 감사 후속 PR(#111은 #91 위, #112는 #92 위, #113은 #87 위)은 바로 아래 PR과 함께 넣는다. 이 순서와 따로 도는 감사 PR(#114~#124)은 각자 `main`으로 넣고, #94는 #95~#98에서 살릴 변경과 결함 목록 PR(#125)이 모두 들어간 뒤 맨 마지막에 넣는다. 쌓인 PR은 커밋 번호가 바뀌지 않게 병합 커밋으로만 합친다. 2026-12-16에 #94는 2-alpha가 끝난 뒤로 옮겼다(7절 1번).
3. 작업자 그룹을 멈출 때 SIGTERM을 보내고 SIGKILL까지 10초 기다린다. 참조 판(`proc.py`)과 같은 값이고, 모든 실행기가 이 값을 쓰게 한다. [DESIGN.md](../DESIGN.md) §7.3에도 적었다.
4. Claude 작업자와 판정기 턴에는 `--no-session-persistence`를 붙인다. 시도 기록이 사람의 `~/.claude/projects/`와 `claude --resume` 목록에 남지 않게 하기 위해서다.
5. 감사 후속:
   - `lane-guard`는 `main`으로 들어가는 PR에서만 필수 검사로 돈다. 쌓인 PR은 이름이 다른 참고용 검사를 받고, 기준 브랜치에 대고 `scripts/lane_guard.py check-pr`를 직접 돌릴 수 있다(#114).
   - GitHub 로그인이 `claude`인 커밋은 PR을 낸 팀의 커밋으로 친다(`.github/lanes.toml`의 `agent_logins`, #118).
   - 1절 3번의 예외: 지금 있는 Python 도구의 작은 보안·정확성 수정은 Python에서 바로 고치고, Rust(`xtask`)로 옮기는 일은 따로 기록한다(#117).
   - 화면 글(`DisplayText`)의 위험한 터미널 제어 문자는 거부하지 않고 지운다. 로그 한 줄 때문에 화면 연결이 끊기지 않게 하기 위해서다(#120).
   - 만료된 배너는 리듀서가 이벤트 시각으로 뺀다. 계약 메모는 additive다(#122).
   - 할 일이 없는 `ux` CI 작업은 지운다(#116, 팀 B(b3)가 확인한 뒤).
   - `schemars`는 `orch-contract`만 직접 의존한다(#119).
   - 원격 VM 준비 스크립트는 확인한 실제 python 경로를 `ExecStart`에 쓴다. 배포판 업그레이드로 그 경로가 바뀌면 apply를 다시 한다(#124).
   - Python 참조 구현의 결함과 이식된 결함은 결함 목록(`crates/orch-engine/PORT_DEFECTS.md`, #125)에 모은다. Rust가 참조와 일부러 다르게 고칠 때는 그 비교 시험 파일 안에 차이 목록(번호, 이유, Rust 결과)을 두고, 나머지 비교는 그대로 둔다.
   - 병합 큐(`orch-mergeq`) 수정과, 진행 중인 PR이 고치지 않은 결함 목록 항목은 #94 뒤 `b4`가 맡는다. 2-alpha PR이 손대는 모듈은 2026-12-16에 팀 A 몫으로 좁혔다(7절 7번).
   - 2절은 그대로다. 같은 OS 계정에서 작정하고 도는 프로그램을 막는 장치([보관 문서](archive/SECURITY_BACKLOG_FUTURE.md) B1~B9)는 이번 감사로도 다시 넣지 않는다.
   - 아직 열린 것: 작업자가 사람의 SSH 키로 push할 수 있는 문제(같은 OS 계정이라 orch만으로는 막지 못한다)와 GitHub 쪽 `main` 보호를 어떻게 할지, 그리고 저장소의 액션 SHA 고정 설정을 언제 켤지.

## 7. 2026-12-16 결정

이날 소유자가 정하고, 팀 B가 #99에서 동의한 것이다([팀 A 제안](https://github.com/jaewon0502/agent-orchestrator/pull/99#issuecomment-7757220673), [팀 B 동의](https://github.com/jaewon0502/agent-orchestrator/pull/99#issuecomment-7761054133)). 1·2번은 6절 1·2번의 일부를 바꾸고, 7번은 6절 5번의 병합 큐·결함 항목을 좁힌다. 6절의 나머지는 그대로다. S5b를 2-alpha와 2-beta로 나눈 작업 계획은 [PORTING.md](../crates/orch-engine/PORTING.md) 2절에 있다. 괄호 안의 α·β 번호는 팀 A 제안에 쓴 계획 항목 번호다.

1. #94는 2-alpha가 끝날 때까지 초안으로 둔다. 2-alpha 엔진 PR이 모두 `main`에 들어가고, 3번의 2-alpha 합격선 결합 시험이 `main`에서 통과하고, 열린 팀 A 엔진 브랜치가 없을 때 병합한다. 6절 2번의 순서와 그 앞에 넣기로 한 #146·#134는 그대로이고, 맨 끝의 #94 자리에 2-alpha PR들이 먼저 온다. CONTRIBUTING.md의 #94 시점 문장은 #94가 고친다.
2. 담당:
   - 2-alpha 엔진은 팀 A가 지금 레인 지도대로 a2에서 짓는다. 공유 파일이 함께 바뀌는 항목만 `c/` PR로 연다. [#94 검토](https://github.com/jaewon0502/agent-orchestrator/pull/94#pullrequestreview-6325277210)에서 "팀 A는 새 엔진 PR을 열지 않는다"고 한 것은 거둔다.
   - 팀 B는 b2·b3 마무리, TUI를 실제 엔진에 붙이는 일, 팀 A 엔진 PR의 교차 검토를 맡는다. 2-alpha 안의 팀 B 몫은 Codex 도구 이름과 화면 동사의 대응(α13)과 Codex 계획 호출의 `json_schema`(b2), 확인 정책의 화면 후속(α05)과 스냅숏 수락(b3)이다. 팀 A가 해당 엔진 PR의 'Requests to other lanes'에 정확한 내용을 적는다.
   - 팀 A 엔진 PR의 승인 검토는 팀 B가 Codex로 한다. 그래서 PR은 항목 하나씩 작게 나눈다.
   - 2-beta 엔진은 #94 뒤 b4에서 팀 B가 맡는다. Python 참조 구현, 설계서 각 절, 유료 시험의 담당은 6절 1번 그대로다.
3. 범위와 합격선:
   - 2-alpha에는 MVP에 꼭 필요한 것만 넣는다. 화면 0~5와 착지·되돌리기·복구·설정·doctor·CLI 증거를 실제 엔진으로 검증한다. DB 스키마 4(#149)에 자리를 둔 CLI 구동 증거, 증거 묶음과 그 게이트, 완료 브리핑(α23·α23b·α24)이 여기에 든다.
   - 2-alpha 합격선: MVP 핵심 흐름 시나리오를 실제 엔진에 붙인 결합 시험이 `main`에서 통과한다.
   - 2-beta에는 나머지 U49~U57 백엔드가 간다. 합격선은 공식 Mock 시나리오 73개(2026-12-16 `main` 기준) 전부가 실제 엔진 결합 시험으로 통과하는 것이다. U49~U57 가운데 v1.1로 빼는 항목이 생기면 그때 이 합격선을 함께 고친다.
4. 단계 경계는 팀 A 제안의 표를 따르고, 고를 곳은 아래처럼 정했다.

   | 항목 | 2-alpha | 2-beta |
   |---|---|---|
   | 복구 | 포그라운드 임대를 잃었을 때 멈춤, 복구 배너, `recovery_resume`, `exit_choice`(`recovery_restart`, `recovery_lease_lost`, `exit_foreground_busy`). `s6_auto_resume_lease`에 필요한 최소한의 away 브리핑 | 전체 away·morning 브리핑(`brief_away`, `brief_morning`) |
   | 설정 | 설정 읽기·쓰기와 X8 약화 판정(`settings_set`, `settings_set_list`, `settings_pin`, `settings` 질의. `settings_default`, `settings_weaken_human_only`) | 데몬 승격과 알림(`settings_promote`, `promote_macos`, `promote_linux`, 데몬 없음 할 일) |
   | 착지·되돌리기 | 증거 행과 Git 초기 상태를 미리 준비하고, 실제 엔진의 동작 응답, 뒤따르는 이벤트, 최종 Git 상태를 검증한다(`s5_landing_branch`, `s5_landing_main_refused_dirty`, `s5_undo`, `s5_undo_goal`). 이 넷에는 웹 증거(`http_check`, `screenshot`)가 있지만, CLI 형태의 짝 시나리오는 더하지 않는다 | |
   | 플레이북(U53) | `feature`·`prototype`·`bugfix` 틀과 신호로 고르는 자동 선택(`s0_empty_folder`, `s1_violations`, `s2_progress_ok`) | 나머지 틀, 수동 선택(`blueprint_set_playbook`), `s1_ml`, `s1_playbook_auto` |
   | 검증 몫(U56) | `role_tag`와 `verify_share`(`home_stopped`, `peek_testing`, `s5_proof_cli`가 실제 값을 기대한다) | |
   | doctor | `doctor_report`의 `idle_rules`는 저장된 마지막 진단 보고를 준비해 읽어 검증한다 | 규칙 발동 기록 만들기(β11) |

   `s2_local_fail`(가드레일 규칙 실패), `home_running`(패키지 요청, CLI 따라가기, 전제 재점검), `onboard_no_cli`는 2-beta 백엔드가 있어야 돌아서 2-beta에 둔다. 2-alpha에서 화면 2·4는 `s2_progress_ok`, `peek_testing`, `hold_blocked`, `hold_three_strikes`와, #136 줄기로 들어올 `resident_blocked`가 확인한다.
5. 스키마 4(#148, #149):
   - #149는 팀 A의 새 표 DAO 초안(α07)과 대조한 뒤 승인한다. 이전을 켜는 일은 #97·#149 뒤 팀 A의 `c/db-v4-wire`(α01b)에서 한다. #94를 기다리지 않는다.
   - 스키마 3 DB를 처음 4로 올릴 때, 고정된 Python 참조 구현이 그 DB를 다시 열지 못한다고 문서와 시작 로그에 경고한다.
   - 올리기 전에 WAL에 있는 내용까지 든 한 시점 백업을 만든다. 파일을 그대로 복사하지 않는다.
   - 백업이 실패하면 업그레이드도 관리 프로그램 시작도 하지 않는다. DB는 스키마 3 그대로 남는다. 이미 4인 DB는 다시 백업하지 않는다.
   - [DESIGN.md](../DESIGN.md) §32.1과 계약 메모에는 #149가 적었다. 백업 위치와 이름, 남길 개수, 실패할 때 화면에 보일 것은 `c/db-v4-wire` PR에서 정한다.
6. 시험 분담:
   - 화면 렌더링 단언과 스냅숏은 팀 B의 b3 시험에 둔다. 실제 엔진 결합 시험(`crates/orch/tests/coupling*`)과 공식 Mock 시나리오는 2-alpha 동안 팀 A가 맡는다.
   - 새 시나리오나 결합 시험 단언이 필요하면 팀 B가 PR의 'Requests to other lanes'에 구체적으로 적고, 팀 A가 넣는다.
7. 결함 목록(`crates/orch-engine/PORT_DEFECTS.md`): 2-alpha PR이 옮기거나 고치는 모듈의 결함 항목은 팀 A가 그 PR에서 함께 고친다. 남은 항목은 #94 뒤 팀 B가 b4에서 처리한다. 6절 5번은 병합 큐 수정을 #94 뒤 b4에 두었지만, 2-alpha의 착지·되돌리기(α25)가 병합 큐에 되돌림 종류를 더하므로 이렇게 나눈다.
