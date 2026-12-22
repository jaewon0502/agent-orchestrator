# 2-alpha 남은 결정: 팀 B가 필요한 데이터, 새 기능, 팀 B 인계

팀 B와 소유자가 고를 수 있게 정리한 문서다. 코드는 바꾸지 않았다.

- 기준: `c/orch-entry` `614c3571` (2026-12-22). 파일 줄 번호는 이 커밋의 것이다.
- **(추정)** 이 붙은 문장은 코드에서 직접 확인하지 못한 판단이다. 새 칸 이름과 타입은 모두 제안이다.
- 새 칸을 더하는 것은 additive다. `Option`으로 두고, 비었으면 빼고, `contract_match`인 상대에게만 보낸다(DESIGN §27.1). 계약은 `c/` 가지에서 바꾸고 변경 메모를 붙인다.

## 0. 결정할 것

| # | 결정 | 추천 |
|---|---|---|
| 1 | 지금 PR 94(엔진을 팀 B로 넘김)를 병합할까 | **아니오.** 조건 세 가지가 모두 남았다(3.1) |
| 2 | M1 미리 보기를 엔진이 내지 않는다(1.5) | 2-alpha에서 엔진만 고친다 |
| 3 | 승인 모드 없이 온 `phase0_start`가 설정을 무시한다(1.6) | 설정을 따르게 고친다(2-alpha) |
| 4 | `orch "문장"`은 늘 검토 모드로 시작한다(1.6) | 그대로 두고 DESIGN에 적는다. 카운트다운을 볼 화면이 없는 명령이라 Auto는 위험하다 |
| 5 | 계약에 세 가지를 지금 더할까: 화면 1 Auto 정지, 보류 이유, 재시도 시각(1.1, 1.8) | `c/` PR 하나로 2-alpha에 넣는다 |
| 6 | 완료 브리핑의 빈 칸(1.4) | 산출물·모델·한도·믿는 범위는 2-alpha(엔진만). 검사 네 가지 수, 판정 지적, 되돌리기 어려운 변경은 2-beta |
| 7 | 카드 명세 질의(1.7), 목표별 승인 모드 바꾸기(1.9) | 2-beta |
| 8 | 새 기능 다섯 가지(2절) | 모두 2-beta. 순서는 요구 목록(행동 예시+번호) → 증거 자동 수리 → 완료 뒤 부분 변경 → 같은 원인 묶기 |
| 9 | 실사용 1차(Python 버그)를 언제 하나(3.3) | 2-alpha 수정(3.2의 2~4번)이 병합된 뒤. 유료 실행은 계정 소유자가 직접 시작한다 |

## 1. 팀 B가 필요한 데이터

| 항목 | 지금 | 계약 변경 | 단계 |
|---|---|---|---|
| 1.1 대기·보류 원인, 다음 재시도 | 없음 | additive 2개(2-alpha), 1개(2-beta) | 나눔 |
| 1.2 실패 횟수, 보류 시작 시각 | 횟수는 일부, 시각은 틀림 | 시각은 없음 | 2-alpha |
| 1.3 검사 수(통과·실패·못 돌림·불안정) | 통과 수만 | additive | 2-beta |
| 1.4 브리핑 빈 칸 | 비어 있음 | 대부분 없음 | 나눔 |
| 1.5 M1 미리 보기 명령·URL | 안 냄 | 없음 | 2-alpha |
| 1.6 승인 모드 기본값 | 설정과 다름 | 없음 | 2-alpha |
| 1.7 카드 전체 명세 질의 | 없음 | additive 질의 | 2-beta |
| 1.8 Auto 카운트다운 정지 | 화면 3만 됨 | additive 동작 | 2-alpha |
| 1.9 `goal_set_approval_mode` | 거절됨 | 없음 | 2-beta |

### 1.1 대기·보류 원인과 다음 재시도 시각

- 엔진은 보류 이유를 저장한다(`orch-engine/src/manager/holds.rs:176`, 비밀값 가림, 300자). 화면에는 종류·횟수·`since`만 간다(`uxview/snapshot.rs:759`).
- 재시도 시각은 `card_retry.not_before`에 저장된다(`manager/end_mark.rs:273`). 검사 환경 문제처럼 메모리에만 있는 대기(`manager/attempt.rs:937`)도 있다. 둘 다 화면에 안 간다.
- 지금 계약에서 쓸 수 있는 것은 `LimitRow.resets_at`뿐이고, 카드와 계정을 확실히 잇지 못한다.
- 제안: `HoldBrief.reason: Option<DisplayText>`, `CardRow.retry_at: Option<f64>`(저장된 시각만)를 2-alpha에. 대기 원인 분류 `CardRow.wait: Option<WaitBrief { cause, on_cards }>`는 2-beta.
- 함께 고칠 것: 검사 단계 없이 끝난 시도(한도, 로그인 실패 등)를 진단 요약이 '실행기 비정상 종료'로 보인다(`uxview/diagnosis.rs:902`). 엔진만 고치면 된다.

### 1.2 보류 전 실패 횟수와 실제 보류 시각

- 작업 실패 횟수는 `HoldBrief.strikes`로 간다. 인프라 실패 보류는 보류할 때 횟수를 0으로 지워 남지 않는다(`manager/end_mark.rs:250`, 상한 5는 `attempt.rs:33`).
- `since`는 보류 시각이 아니라 카드 행을 마지막으로 고친 시각이다(`uxview/snapshot.rs:762`).
- 2-alpha: `held` 이벤트 시각을 쓰게 고친다. 계약은 그대로다. 3연속 실패 보류는 계보로도 찾아야 한다 (추정).
- 2-beta: 인프라 횟수가 필요하면 `HoldBrief.infra_failures: Option<i64>`를 더한다. `strikes`에 섞지 않는다.

### 1.3 검사 수

- 계약의 `BriefStats`(`orch-contract/src/views.rs:731`)에는 `checks_passed`만 있다. 값은 목표 카드의 통과 기록 수다(`uxview/briefing.rs:611`). 재시도한 검사도 셀 수 있다 (추정).
- 카드 검사는 통과·실패·불안정만 저장한다. 못 돌린 검사는 남지 않는다(`manager/checker.rs:354`). 증거 산출물에는 `pass`·`fail`·`skipped`와 `flaky`가 있다.
- 2-alpha: 계약은 그대로 두고, 화면은 브리핑의 증거 산출물 수만 센다.
- 2-beta: `BriefStats.check_counts: Option<CheckCounts { passed, failed, flaky, not_run }>`(모두 `i64`)와 '못 돌림' 저장.

### 1.4 완료 브리핑에서 비어 있는 칸

`uxview/briefing.rs:395-407`(away 브리핑은 561-573)이 빈 값을 넣는다.

| 칸 | 지금 계약으로 충분한가 | 채울 원천 | 단계 |
|---|---|---|---|
| `outputs` | 충분(`OutputBlock`) | 증거 명령(`ProofStep.command`) | 2-alpha |
| `models` | 충분(`ModelUsage`) | `attempts`, `verdicts` 표 | 2-alpha |
| `limits` | 충분(`LimitDelta`) | `quota_observations` 표 | 2-alpha |
| `trusted_base` | 충분(`TrustedBase`) | 검증 명세, 판정 기록 | 2-alpha |
| `one_way` | 충분(`OneWayFlag`) | **분류기가 엔진에 없다** | 2-beta |
| 판정 지적 | 칸 없음(`verdicts.findings`에는 저장) | `verdicts` 표 | 2-beta: `Briefing.judge_notes: Option<Vec<{card_id, note: DisplayText}>>` |

`one_way`의 빈 목록은 '없음'이 아니라 '검사 안 함'이다. 2-beta에서 분류기를 넣을 때 `Briefing.one_way_checked: Option<bool>`을 함께 더한다. 그전까지 화면은 '제공되지 않음'으로 둔다. DESIGN §25.5는 검토 모드에서 이런 변경을 병합 전에 사람에게 묻게 하는데(2556줄), 2-alpha에는 이 확인이 없다.

### 1.5 M1 미리 보기의 실행 명령과 URL

- 계약은 충분하다: `PreviewInfo`(`views.rs:691`), `m1_preview_ready` 이벤트(`event.rs:85`), `m1_preview` 할 일(`todo.rs:92`).
- 엔진은 이 셋을 하나도 내지 않고 `previews/<goal_id>/` 폴더도 만들지 않는다. 있는 것은 `GoalRow.preview_ready`뿐이다(`uxview/snapshot.rs:654`).
- DESIGN 2515줄과 `PORTING.md`의 2-alpha 목록(CLI 형태 M1 미리 보기)에 있으므로 **PR 94 조건에 걸린다.** 엔진만 고치면 된다.
- 웹 URL은 이벤트에만 있어 화면이 다시 붙으면 잃는다. 웹 증거가 들어오는 2-beta에 `TodoItem.preview_url: Option<String>`을 더한다.

### 1.6 승인 모드 기본값

- 확인됨: 모드를 안 보낸 `phase0_start`는 설정과 상관없이 `ReviewImportant`다(`human/handler.rs:1554`). 화면이 받는 `modes.approval_default`는 설정값이라(`uxview/mod.rs:126`) 보이는 값과 적용값이 다를 수 있다.
- 2-alpha: 값이 없으면 설정 기본값을 쓴다. NULL을 검토 모드로 읽는 곳(`phase0/session.rs:1662`)도 함께 고친다.
- `orch "문장"`은 일부러 검토 모드를 보낸다(`orch-client/src/commands/sentence.rs:28`, 주석: 카운트다운을 보이기 전에 끝나는 프로세스). DESIGN 2040줄은 입력 칸과 같게 처리한다고 적어, 4번 결정대로면 문서에 이 예외를 넣는다.

### 1.7 카드 전체 명세 질의

- 질의 목록(`orch-contract/src/rules.rs:429`)에 없다. `plan` 응답의 `PlanCard`(`phase0.rs:702`)에는 지시와 수락 조건이 없다.
- 고치는 동작은 이미 있다. `launch_replace_cards`는 카드 파일 전체를 받고, `hold_edit_card`는 일부를 합친다. 읽을 수 없어 쓰지 못한다.
- 2-beta: additive 질의 `card_spec { goal_id }` → `{ goal_id, cards_json: String, hash: String }`. DESIGN에 없는 질의라 설계도 함께 고친다.

### 1.8 Auto 카운트다운 정지

- 화면 3은 `launch_hold`로 멈춘다(`action.rs:187`).
- 화면 1(설계안)은 멈출 동작이 없다. 20초가 지나면 엔진이 확정한다(`manager/planning.rs:891`). DESIGN 2418줄은 아무 키나 누르면 멈춘다고 한다.
- 2-alpha: additive 동작 `blueprint_hold { goal_id }`를 더한다. 엔진은 멈춘 상태를 저장해 카운트다운을 다시 걸지 않는다. 이벤트 `countdown`은 `deadline_at: None`으로 이미 표현할 수 있다.

### 1.9 `goal_set_approval_mode`

계약은 있다(`action.rs:161`). 엔진의 실행 목록(`human/handler.rs:1173`)에 없어 거절된다. 시작할 때 고르는 길은 있으므로 2-beta로 둔다.

## 2. 새 기능 (설계만, 지금 동작은 그대로)

2-beta 엔진은 결정 기록 7절대로 #94 뒤 팀 B(b4)가 맡고, 화면은 b3이다. DESIGN §25·§26은 b3 절이고 §3·§27·§32는 각 절의 담당을 따른다. 비용의 '작음·중간·큼'은 (추정)이다.

### 2.1 행동 예시 3~5개로 설계안 확정

- **설계와 다른 점:** 설계안(§25.2, 2364줄)에는 예시 칸이 없다. 입력·기대 출력·경계 조건은 카드마다 계획이 적는다(281줄).
- **가장 작은 첫 판:** 역질문을 한 번이라도 한 목표에서만, 설계안에 '행동 예시' 절을 3~5개 넣게 한다. 역질문이 0개인 분명한 목표에는 넣지 않는다. 사람은 `e`로 고친다. 카드 계획은 지금도 설계안 절을 받는다(`manager/planning/prompt.rs:155`). 판정자에게 전달하는 일은 `a/a2/requirements-flow`(`7a4f1449`, 아직 병합 전)가 병합되면 함께 된다.
- **둘째 판:** `Blueprint.examples: Option<Vec<{ id, when: DisplayText, expect: DisplayText }>>`를 해시에 넣고, 모든 `id`를 test 카드가 가리켜야 계획을 받는다.
- **비용:** 첫 판 작음(호출 수 같음), 둘째 판 중간. **담당:** b4, 화면 b3. **먼저:** 없음.
- **계약·스키마:** 첫 판 없음. 둘째 판 additive 하나.
- **위험:** 모델이 쓴 예시가 틀려도 사람이 읽지 않고 확정할 수 있다. 긴 예시는 판정자에게 갈 때 잘릴 수 있다(항목당 2,000바이트).
- **추천:** 2-beta 첫 작업.

### 2.2 완료 뒤 부분 변경

- **설계와 다른 점:** `[3]` 다음 기능 목표는 저장소 정보를 이어받는 새 목표다(2717줄). 엔진의 `goal_followup`은 빈 초안만 연다(`human/handler.rs:1580`). 진행 중 피드백(2535줄)은 시작하지 않은 카드만 고친다.
- **지금 알아둘 것:** `feedback_submit`은 접수만 저장한다. 반영 함수(`feedback.rs:144`)를 부르는 곳은 시험뿐이라 화면에는 '받음'만 남는다. `PORTING.md`상 2-beta 항목이다.
- **가장 작은 첫 판:** 초안에 이전 설계안(요약, 증거 단계)을 이어 싣고, 이전 증거 단계를 새 목표의 마지막 마일스톤에 더해 다시 돌린다. 이전 수락 테스트는 `main`에 남아 병합 때 전체 테스트로 다시 돈다.
- **비용:** 중간. **담당:** b4, 화면 b3. **먼저:** '통과한 요구' 단위로 다시 확인하려면 2.5.
- **계약·스키마:** 첫 판 없음. 이어받은 목표를 화면에 보이려면 `Blueprint.follows_goal: Option<String>`.
- **위험:** 바꾸려는 동작의 옛 테스트는 실패하는 것이 맞다. 무엇을 바꾸는지 사람이 먼저 확정하지 않으면 테스트 약화와 구분할 수 없다.
- **추천:** 2-beta.

### 2.3 같은 원인의 요청 묶기

- **설계와 다른 점:** §26.4(2813줄)는 카드마다 항목 하나다. 실패 서명 묶기(`lesson_suggest`)는 가드레일 카드를 제안할 뿐 요청을 합치지 않는다.
- **가장 작은 첫 판:** 원인이 엔진이 만든 코드로 같고(모델 글로 비교하지 않음) 결정 하나로 모두 풀리는 것만 묶는다. 예: 같은 계정 문제로 선 인프라 보류의 '다시 시도'. 3연속 실패 보류, 되돌리기 어려운 변경, 패키지 승인처럼 하나씩 봐야 하는 것은 묶지 않는다.
- **비용:** 중간. **담당:** b4, 화면 b3. **먼저:** 1.1의 원인 분류.
- **계약·스키마:** `TodoItem.covers: Option<Vec<String>>`과 새 동작 `hold_retry_group { card_ids }`. 둘 다 additive.
- **위험:** 원인이 실제로는 다른 카드까지 풀 수 있다.
- **추천:** 실사용에서 같은 원인 항목이 정말 여러 개 뜨는지 센 뒤 2-beta에.

### 2.4 마일스톤 증거 실패의 자동 수리 1회

- **설계와 다른 점:** 필수 증거가 떨어지면 사람이 고른다(2515, 2849, 3854줄). 자동 수리는 없다. 사람이 누르는 수리 길은 구현돼 있다(`phase0/gate.rs:141`, `manager/planning.rs:745`).
- **가장 작은 첫 판:** Auto 모드에서 마일스톤마다 한 번만 그 길을 엔진이 스스로 탄다. '분명한 구현 결함'은 코드로 판정한다: 명령이 실행돼 끝까지 돌았고, 흔들리지 않았고, **같은 증거가 앞 커밋에서 통과한 적이 있다.** 나머지는 사람에게 간다.

| 경우 | 처리 |
|---|---|
| 환경 문제(명령을 못 띄움, 시간 초과) | 사람. 지금은 이것도 `fail`로만 남아(`phase0/proof.rs:785`) 원인 구분을 먼저 넣어야 한다 |
| 흔들리는 증거, 한 번도 통과한 적 없는 증거 | 사람. 구현 탓인지 증거 명세 탓인지 코드로 가를 수 없다 |
| 요구가 서로 어긋나 수리 카드를 못 만듦 | 사람 |
| 두 번째 실패 | 지금처럼 `proof_failed` |

- **테스트와 범위:** build 카드는 테스트 파일을 고칠 수 없고, 증거 단계는 확정한 설계안 것만 쓴다. 다만 **수리 카드의 경로가 승인한 작업 구역 안인지 검사하는 코드가 없다.** 자동 수리 전에 거절 규칙을 넣는다. 사람이 누르는 지금의 길에도 같은 검사가 없다.
- **비용:** 중간. 실패 한 번에 계획 호출 최대 3번과 test·build 카드 실행이 더 든다. **담당:** b4. **먼저:** 증거 실패 원인 구분, 구역 검사.
- **계약·스키마:** 첫 판 없음. 화면에는 할 일의 설명 글로 '자동 수리 1회 함'을 알린다.
- **위험:** 사람 모르게 한도를 쓴다. 규칙이 좁아 첫 M1 실패는 거의 사람에게 간다.
- **추천:** 2-beta.

### 2.5 요구 번호 추적(요청 → 카드 → 테스트 → 판정 → 결과)

- **설계와 다른 점:** 설계에 요구 번호가 없다. 카드에는 `test_ids`와 완료 조건만 있다(262~281줄).
- **가장 작은 첫 판:** 확정한 설계안의 예시와 성공 기준에 `R1`부터 번호를 붙이고, 카드 파일에 `requirement_ids`를 더한다. 어느 test 카드도 가리키지 않는 번호가 있으면 계획을 거절한다. 결과는 그 카드의 검사와 판정으로 읽는다.
- **비용:** 중간. **담당:** b4, 화면 b3. **먼저:** 2.1(번호를 붙일 목록).
- **계약·스키마:** 첫 판은 카드 파일 키만 늘고 DB 이전은 없다 (추정). 화면에 보이려면 `Blueprint.requirements`, `PlanCard.requirement_ids`, `Briefing.requirements`(`{ id, status }`)를 additive로 더한다.
- **위험:** 번호가 붙었다고 요구가 제대로 시험된 것은 아니다. 판정자가 요구와 테스트의 대응을 따로 봐야 한다.
- **추천:** 2.1과 묶어 2-beta 첫머리.

## 3. 팀 B 인계

### 3.1 PR 94 병합 조건

조건은 [DECISIONS_2026-12-09.md](../DECISIONS_2026-12-09.md) 7절 1·3번이다. PR 상태는 2026-12-22에 확인했다.

| 조건 | 지금 | 판정 |
|---|---|---|
| 2-alpha 엔진 PR이 모두 `main`에 있다 | #306·#310 승인, #309 검토 대기, #316~#320 초안, #321(`c/`) 초안. M1 미리 보기와 1절의 2-alpha 수정은 PR이 없다 | **미충족** |
| MVP 핵심 흐름 결합 시험이 `main`에서 통과한다 | `coupling_2alpha_e2e`는 `main`에서 통과한다. 하지만 설계안·Seed·증거를 시험이 직접 넣는다(771, 820, 1035줄). `PORTING.md`의 합격선은 가짜 CLI 목표 하나가 화면 0부터 5까지 가는 것이다 | **미충족**(내 판단) |
| 열린 팀 A 엔진 브랜치가 없다 | 위 PR들의 브랜치와 `a/a2/requirements-flow`, `a/a2/stalled-cards` | **미충족** |

PR 94 댓글에서 함께 약속한 것 가운데 `DESIGN.md` §29와 `docs/RUST_ARCHITECTURE.md` 3절의 담당 갱신은 #94 diff에 없다. 결함 목록과 `PORTING.md` 갱신(#310)은 병합 전이다.

결정 기록 7절 4번 표의 2-alpha 시나리오 가운데 결합 시험이 **이름으로** 부르는 것은 `doctor_report`뿐이다. `s0_empty_folder`, `s1_violations`, `s2_progress_ok`, `s5_landing_*`, `s5_undo*`, `s5_proof_cli`, `home_stopped`, `peek_testing`, `hold_blocked`, `hold_three_strikes`, `resident_blocked`, `recovery_*`, `exit_foreground_busy`, `settings_*`, `s6_auto_resume_lease`는 이름이 안 나온다. 같은 흐름을 다른 방식으로 시험할 수 있으므로, 시나리오별 대응표를 만들어 확인해야 한다.

### 3.2 남은 일

**2-alpha (팀 A, #94 전)**

1. #306·#310 병합, #309 검토, 이어서 #316 → #321.
2. 작은 엔진 PR: M1 미리 보기 / 승인 모드 기본값 / 보류 시작 시각과 진단 요약 / 브리핑의 산출물·모델·한도·믿는 범위.
3. `c/` PR 하나: `blueprint_hold`, `HoldBrief.reason`, `CardRow.retry_at`과 엔진 처리.
4. 화면 0~5를 직접 넣기 없이 지나는 결합 시험(가짜 계획·작업·판정 CLI)과 시나리오 대응표.
5. `DESIGN.md` §29, `RUST_ARCHITECTURE.md` 3절 갱신 뒤 #94 병합.

**2-beta (팀 B b4, 화면 b3)**

`PORTING.md`의 2-beta 목록(나머지 플레이북, 가드레일, HTTP·지표·산출물 검사, 웹 증거, `gate_weakening`, `deslop`, `oneway`, `featuremap`, `lessons`, 전제 재점검, arena, `hillclimb`, away·morning 브리핑, 피드백 반영 등), 1절의 2-beta 칸, 2절의 다섯 기능. 합격선은 공식 Mock 시나리오 73개다.

### 3.3 실사용 계획

[UX v6 MVP 계획](ux-v6-mvp-plan.md)의 Step 0을 따른다. 모두 검토 모드이고, **유료 실행은 계정 소유자가 직접 시작한다.**

| 차례 | 과제 | 단계 |
|---|---|---|
| 1 | Python 버그 하나 고치기(`bugfix`) | 2-alpha |
| 2 | 작은 웹 기능(`prototype`) | 2-beta |
| 3 | Rust 리팩터링(`gardening`) | 2-beta |

2·3번이 2-beta인 이유는 지금 로컬 검사가 pytest만 돌리기 때문이다(`manager/local.rs:481`).

시작 전에 소유자가 요구를 번호로 적어 둔다. 끝나면 `docs/collab/`에 원장 하나를 남긴다. 사람 조작만 모은 표는 DB에 없으므로 개입은 손으로 적는다.

| 지표 | 정의 | 재는 법 |
|---|---|---|
| 첫 병합까지 시간 | `phase0_start`부터 첫 카드의 `main` 병합까지 | `goals`와 `merges.merged_at`. 단계별 시각은 `goal_state` 이벤트 |
| 목표당 개입 횟수 | 사람이 보낸 결정·조작(답, 확정, 재개, 풀기, 착지). 읽기는 뺀다 | 손 기록 |
| 개입에 쓴 시간 | 항목을 열어 조작을 보낼 때까지의 분. 사람을 기다린 시간은 따로 적는다 | 손 기록, 할 일의 `created_at` |
| 이유 없이 멈춘 카드 | 끝나지 않았고 도는 시도도 없이 10분이 지났는데 화면에 이유가 없는 카드 | 화면 기록을 `cards`·`attempts`와 대조 |
| 반복 실패 보류 | 같은 실패가 쌓여 보류된 카드 수(작업·인프라 나눠) | `held` 이벤트, `cards.hold_kind` |
| 혼자 통과한 뒤 병합 실패 | 카드 검사는 통과했는데 병합 단계에서 떨어지거나, 병합 뒤 `main` 증거가 떨어진 수 | `merges.status`·`reason`, `proof_bundles` |
| 착지 뒤 변경·되돌리기 | 7일 안에 되돌린 횟수와, 착지한 브랜치에 사람이 더 고친 커밋 수 | `landings`, `git log` |
| 놓친 요구 | 미리 적은 요구 가운데 없거나 틀린 것의 수 / 전체 | 소유자가 결과를 하나씩 실행해 확인 |
