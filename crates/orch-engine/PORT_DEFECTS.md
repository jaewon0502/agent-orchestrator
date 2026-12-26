# Rust 이식 결함 목록

얼린 Python 참조 구현(`src/orch/`)과 이식 중인 Rust 엔진에서 외부 감사가 찾은 결함을 2026-12-14에 코드와 하나씩 대조해 확인한 목록이다. 감사 항목 가운데 정본 무결성·작업자 git·agy 로그인 홈·JUnit(P4a), 검사·판정·실행(P4b), 병합 큐(P3-A1~P3-C2)를 담는다.

규칙은 하나다. **Rust 엔진은 이 목록의 결함을 옮기지 않는다.** 참조 구현은 동작의 정답지고 이식은 같은 입력에 같은 결과를 내야 하지만([DECISIONS_2026-12-09.md](../../docs/DECISIONS_2026-12-09.md) 1절 2번, [PORTING.md](PORTING.md) 3절), 이 목록의 항목만은 예외다. 참조 구현은 얼렸으므로 고치지 않는다(같은 결정). 이미 옮겨 온 결함은 Rust에서 고치고, 아직 옮기지 않은 모듈은 옮길 때 이 목록부터 본다.

담당은 이렇다. 이 파일은 지금 `a2`(팀 A)이고, #94가 들어가면 엔진 크레이트와 함께 `b4`(팀 B)로 넘어간다. [결정 기록](../../docs/DECISIONS_2026-12-09.md) §7.7에 따라 2-alpha까지 팀 A가 이미 반영한 항목(`#101`·`#111`·`#113`·`#171`~`#173`·`#299`)은 아래 표에 최신 `main` 기준으로 구분해 적었고, 나머지 미해결·부분 해결 항목은 #94 병합 뒤 `b4`가 인수한다. Codex 어댑터 몫은 `b2`이고, 설계서([DESIGN.md](../../DESIGN.md)) 문장을 바꾸는 일은 #94 뒤에도 `a2`다.

이식 계획([PORTING.md](PORTING.md))과 따로 둔다. 계획은 조각이 `main`에 들어가면 지우는 문서지만, 이 목록은 고친 뒤에도 남겨 둔다. 공개 저장소이므로 결함과 해야 할 동작만 적고 재현 절차는 적지 않는다.

## 1. 읽는 법

줄 번호는 아래 커밋 기준이다. `@`가 없는 위치는 `main` f4df6a8이다. 브랜치가 움직이면 줄 번호를 다시 확인한다.

| 표기 | 브랜치 (PR) | 담긴 것 |
|---|---|---|
| (없음) | `main` f4df6a8 | Python 참조 구현, `orch-mergeq`, `orch-mergeq-model`, DESIGN.md |
| `@9486a9a` | `c/review-infra` (#92) | #88 위. 엔진 쌓기의 끝 |
| `@a21dfdf` | `a/a2/review-fixes` (#88) | |
| `@01bd19e` | `c/s5a-claude-agy` (#87) | claude·agy 어댑터와 `manager/turn.rs`가 여기서 생긴다 |
| `@3a7645c` | `c/port-socket-client` (#97) | #87 위 |
| `@d2e9883` | `b/b2/port-worker-schema` (#98) | Codex 어댑터 |
| `@09e8f06` | `a/a2/gemini-engine-hardening` (#101) | #92 위 |
| `@8d167f0` | `a/a2/engine-audit-fixes` (#111) | #91 위 |
| `@a15601b` | `c/s5a-claude-agy-audit-fixes` (#113) | #87 위 |

블록마다 이렇게 적는다.

- **참조**: 결함이 있는 참조 위치. 참조 구현에는 없고 `main`의 Rust에만 있는 결함(P3-B1, P3-B2, P3-C2)은 '위치'로 적고 그 Rust 위치를 든다.
- **결함**: 무엇이 틀렸는지.
- **Rust**: '이미 맞음', '결함을 옮김', '아직 옮기지 않음' 가운데 하나와 그 위치. 열린 PR이 고치고 있으면 그 뒤에 '고치는 중: PR(커밋)'과 남은 것을 덧붙이고, 병합되면 2절 3번대로 '고침'으로 바꾼다.
- **해야 할 동작**: Rust가 해야 하는 것.
- **회귀 시험**: 더할 시험의 이름과 확인할 내용. 이름은 제안이고, 고치는 PR이 실제 이름으로 바꾼다.
- **비교 시험**: 고칠 동작에 닿는 비교 시험 파일, 또는 '없음'과 그 까닭. [2절](#2-참조와-다르게-고칠-때) 1번의 차이 표는 여기에 파일을 적은 항목에만 필요하다.
- **결정**: 소유자가 정할 것. '결정 대기'에는 선택지와 권장을 적는다.

## 2. 참조와 다르게 고칠 때

이 목록의 수정은 모두 얼린 참조와 일부러 다르게 간다. 그런데 비교 시험(`crates/orch-engine/tests/*_parity.rs`와 그 드라이버 `crates/orch-engine/tests/parity/*_driver.py`, 그리고 `crates/orch-mergeq/tests/python_parity.rs`처럼 다른 크레이트에 있는 것)은 Rust 답이 참조 답과 같은지만 보고, 다른 답을 받아들이는 장치가 없다(`9486a9a`와 `3a7645c`의 시험에서 `diverg`나 `intentional`을 찾아도 나오지 않는다). 이대로 고치면 비교 시험이 실패하고, 나중에 누군가 시험을 맞추려다 결함을 되살릴 수 있다. 다만 모든 항목에 비교 시험이 있지는 않다. 사람 소켓 서버, 어댑터 환경, 로컬 검사 실행부, 병합 틱처럼 비교 시험이 닿지 않는 곳도 많다. 그래서 블록마다 '비교 시험' 줄에 고칠 동작에 닿는 비교 시험을 적거나 '없음'이라고 적었고, 고치는 PR은 아래를 함께 한다.

1. **비교 시험의 차이 표.** '비교 시험' 줄에 파일이 적힌 항목만 해당한다. Rust가 참조와 일부러 다르게 고치는 PR은 그 비교 시험 파일 안에 차이 표를 함께 더한다. 이유 표(`WHY`: 번호와 이유)와 사례 표(`DEPARTURES`: 번호, 입력, Rust 답)이고, 번호는 파일마다 `GA-1`부터 매긴다(#111에서 쓰기 시작한 방식). 표에 오른 사례는 Rust 답이 참조 답과 달라야 통과하고, Rust가 참조 답으로 돌아가면 실패한다. 이 파일의 항목을 고친 PR은 그 항목의 '비교 시험' 줄에 파일과 GA 번호를 적는다. GA 번호는 이 파일의 ID와 일대일이 아니다. 한 항목이 GA 번호 여럿을 쓰기도 하고, 이 파일에 없는 결함을 고친 GA 번호도 있다. `b4`가 메타 시험을 넣는다면 '비교 시험' 줄에 적힌 GA 번호가 그 파일의 표에 있는지를 본다. '비교 시험: 없음'인 항목은 표에 넣지 않고 4번의 회귀 시험이 차이를 지킨다. 차이 표 없이 비교 시험이 닿는 동작을 고치지 않는다.
2. **모듈 문서.** 고친 모듈의 문서 주석에 `Planned difference from the reference (PORT_DEFECTS.md <ID>)`로 시작하는 한 줄을 쓴다. `crates/orch-engine/src/control.rs:10@9486a9a`의 'One difference by design (PORTING.md R5)'와 같은 방식이다.
3. **이 파일.** 해당 블록의 'Rust' 줄을 '고침(#PR 번호)'으로 바꾸고 회귀 시험 이름을 실제 이름으로 맞춘다. 블록은 지우지 않는다.
4. **회귀 시험.** 블록의 회귀 시험은 고치기 전 코드에서 실패하고 고친 뒤 통과해야 한다. 두 결과를 PR 본문에 적는다.
5. **설계서.** 정책이 바뀌는 항목(P4-1d, P4-2, P4-4c, P4b-01, P4b-06, P4b-07)은 소유자가 정한 뒤 `a2`가 DESIGN.md에 한 줄을 더한다.
6. **아직 옮기지 않은 모듈.** 그 모듈을 옮기는 PR이 커밋 메시지와 PR 본문에 ID를 적고 회귀 시험을 함께 넣는다. 처음부터 참조와 다르게 짜므로, 그 모듈에 비교 시험을 두면 그 시험에 1번의 표 키를 두고 이 파일의 '비교 시험' 줄을 채운다.

## 3. 한눈에 보기

2026-12-20 `main` (`ef8d907`) 기준 대조 결과: **해결 4건**(`P4-1d`(2026-12-24에 고침), `P4b-09`, `P4b-17`, `P4b-18`), **부분 해결 10건**(`P4-2`, `P4-3a`, `P4-4a`, `P4b-01`, `P4b-03`, `P4b-07`, `P4b-10`, `P4b-13`, `P4b-15`, `P4b-16`), **미해결 20건**(모두 `#94` 뒤 `b4` 인수 대상; 결정 대기 항목은 소유자 결정 필요).

| ID | 결함 | 심각도 | Rust (`main` 기준) | 결정 |
|---|---|---|---|---|
| [P4-1a](#p4-1a) | 정본 `main` 값을 대조하지 않음 | 중간 | 미해결 (`b4` 인수) | 없음 |
| [P4-1b](#p4-1b) | `shallow`·commit-graph를 대조하지 않음 | 낮음 | 미해결 (`b4` 인수) | 없음 |
| [P4-1d](#p4-1d) | 무결성 정지가 저절로 풀림, 기준값을 다시 잡음 | 중간 | 고침(2026-12-24, 코드·시험 반영) | 사람만 재개(2026-12-24) |
| [P4-2](#p4-2) | 작업자 환경이 ssh push를 막지 않음 | 중간 | 일부 고침(#113, #299; 작업자·검사 환경 전송 제한 남음 → `b4`·`b2`) | 결정 대기 |
| [P4-3a](#p4-3a) | agy 홈 `settings.json`의 훅·MCP를 거부하지 않음 | 중간 | 일부 고침(#113; `--settings` 훅·MCP·작업자 `agentMode` 명시 남음 → `b4`) | 없음 |
| [P4-3b](#p4-3b) | agy 홈 정리가 지울 것 목록 방식 | 낮음 | 미해결 (`b4` 인수) | 결정 대기 |
| [P4-4a](#p4-4a) | BOM 없는 UTF-16 JUnit이 DTD 거부를 피함 | 낮음 | 이미 맞음(우연; 선행 NUL 거부·회귀 시험 남음 → `b4`) | 없음 |
| [P4-4b](#p4-4b) | pytest 합계가 없거나 묶음이 겹치면 대조를 건너뜀 | 낮음 | 미해결 (`b4` 인수) | 없음 |
| [P4-4c](#p4-4c) | jest·vitest 결과 파일에 조작 감지가 없음 | 낮음 | 미해결(설계 범위 → `b4`) | 결정 대기 |
| [P4-4d](#p4-4d) | pytest 출력의 제어 문자열 제거가 좁음 | 낮음 | 미해결 (`b4` 인수) | 없음 |
| [P4b-01](#p4b-01) | 카드 테스트 옵션 검사가 금지 목록 | 중간 | 일부 고침(#111; pytest 허용 목록·`-rfE` 남음 → `b4`) | 결정 대기 |
| [P4b-02](#p4b-02) | `sitecustomize/` 패키지를 막지 않음 | 낮음 | 미해결 (`b4` 인수) | 없음 |
| [P4b-03](#p4b-03) | JS·cargo 테스트 설정 일부가 보호 목록에 없음 | 낮음 | 일부 고침(#111 cargo; JS 설정 잠복 → `b4`) | 없음 |
| [P4b-04](#p4b-04) | 보호 경로 비교에 NFC가 없음 | 낮음 | 미해결 (`b4` 인수) | 없음 |
| [P4b-05](#p4b-05) | JS 주석 뒤 다른 줄 끝이 diff 모드 tripwire를 피함 | 낮음 | 미해결(잠복 → `b4`) | 없음 |
| [P4b-06](#p4b-06) | 새 테스트나 건너뛰던 테스트의 실패가 병합됨 | 중간 | 미해결 (`b4` 인수) | 결정 대기 |
| [P4b-07](#p4b-07) | 모델 이름 비교가 철자 차이를 다른 모델로 봄 | 중간 | 일부 고침(#111; 정규화 키 남음 → `b4`) | 결정 대기 |
| [P4b-08](#p4b-08) | 판정에 여러 모델이 답하면 지정 모델만 봄 | 낮음 | 미해결 (`b4` 인수) | 없음 |
| [P4b-09](#p4b-09) | 일부 `file:` URI를 스냅숏 안으로 침 | 낮음 | 고침(#113, fail-closed) | 없음 |
| [P4b-10](#p4b-10) | 잘린 diff에서 반드시 읽을 파일이 빠짐 | 낮음 | 일부 고침(#111; manifest 제외 축소 남음 → `b4`) | 없음 |
| [P4b-11](#p4b-11) | 관리 프로그램 gitconfig가 무결성 대조에 없음 | 낮음 | 미해결 (`b4` 인수) | 없음 |
| [P4b-12](#p4b-12) | CLI 따라가기가 새 바이너리를 확인 없이 고정 | 낮음 | 아직 옮기지 않음 (`b4` 인수) | 결정 대기 |
| [P4b-13](#p4b-13) | 비밀값 가리기가 JWT·주소 비밀번호·감싼 JSON을 놓침 | 중간 | 일부 고침(#111; `\"` JSON·가리기 등급 남음 → `b4`) | 결정 대기 |
| [P4b-14](#p4b-14) | Rust git 출력 읽기에 상한이 없음 | 낮음 | 미해결 (`b4` 인수) | 없음 |
| [P4b-15](#p4b-15) | 사람 소켓에 요청 전체 시간 제한이 없음 | 중간 | 일부 고침(#111; 비스트리밍 슬롯 예약 남음 → `b4`) | 없음 |
| [P4b-16](#p4b-16) | 검사 실행부가 리더를 거둔 뒤 그룹을 죽임 | 낮음 | 일부 고침(#101 핵심 수정 병합; 공유 도우미·회귀 시험 남음 → `b4`) | 없음 |
| [P4b-17](#p4b-17) | 앞쪽 프로세스 그룹을 모르면 조작 권한을 줌 | 낮음 | 고침(#111, 코드·시험 반영) | 없음 |
| [P4b-18](#p4b-18) | 설정 TOML이 `nan`·`inf`를 받음 | 낮음 | 고침(#171, #172, #173) | 없음 |
| [P3-A1](#p3-a1) | 복구 중 git 오류를 '조상 아님'으로 읽음 | 낮음 | 미해결 (`b4` 인수) | 결정 대기 |
| [P3-A2](#p3-a2) | 복구 중 `main` 읽기 오류를 'main 없음'으로 읽음 | 낮음 | 미해결 (`b4` 인수) | 결정 대기 |
| [P3-B1](#p3-b1) | 잠금 단계에서 'git 실패' 관찰을 받음 | 낮음 | 미해결(`main`의 기계 → `b4`) | 없음 |
| [P3-B2](#p3-b2) | 후보와 기존 `main`이 같아도 병합 완료로 기록 | 낮음 | 미해결(`main`의 기계 → `b4`) | 없음 |
| [P3-C1](#p3-c1) | 병합 기록에 이전 상태 확인이 없음 | 낮음 | 미해결 (`b4` 인수) | 없음 |
| [P3-C2](#p3-c2) | 병합 큐 모델이 실패·오류·중간 죽음을 안 봄 | 낮음 | 미해결(`main`의 모델 → `b4`) | 없음 |

반박됐거나 이미 처리된 항목은 [7절](#7-반박됐거나-이미-처리된-것)에 있다.

## 4. 정본 무결성, 작업자 git, agy 로그인 홈, JUnit (P4a)

### P4-1a

**정본 `main`이 병합 게이트 밖에서 움직여도 무결성 대조가 모른다.**

- 참조: `src/orch/gitops.py:2320-2375`, `src/orch/manager/merging.py:743-766`, `src/orch/mergeq.py:421-422`, `src/orch/mergeq.py:1099-1102`
- 결함: `check_integrity`는 설정·훅·worktree 파일과 ref 이름공간의 집합만 보고 ref 값은 보지 않는다. 그래서 `refs/heads/main`의 OID가 바뀌어도 문제없다고 답한다. 병합 경로는 이 대조를 저장소 잠금 밖에서 돌리고, CAS는 `main`을 후보를 만들 때 읽은 `main_old`와만 비교한다. 그래서 바깥에서 옮긴 `main`은 다음 후보에 흡수되어 그대로 통과한다. DESIGN §7.1(`DESIGN.md:556`)은 `refs`/`packed-refs`를 대조한다고 적었다.
- Rust: 결함을 옮김. `crates/orch-engine/src/gitops/canonical.rs:1500-1574@9486a9a`, `crates/orch-engine/src/manager/merging.rs:591-608@9486a9a`(잠금 밖 대조), `crates/orch-engine/src/manager/commit.rs:372-392@9486a9a`.
- 해야 할 동작: 기대하는 `main` 값을 DB의 kv `repo:<id>:main`에 둔다(이전 없음). 저장소 등록·가져오기 기준값, 그리고 모든 MERGED 기록(일반 병합, `close_in_main`, 복구)과 같은 트랜잭션에서 쓴다. 커밋 경로는 잠금을 잡은 채 COMMITTING을 쓰기 전에 `refs/heads/<branch>`를 읽어 `candidate.main_old`와 kv 값 둘 다와 같은지 본다. kv와 다르면 다시 대기열로 보내지 않고 무결성 정지로 끝낸다(새 결과 종류, 카드 실패로 세지 않음, HIGH `integrity` 이벤트). `check_integrity`도 `main`을 kv와 비교하고 `refs/heads/*`에 기본 브랜치만 있는지 본다. ref는 `packed-refs` 바이트가 아니라 값으로 비교한다.
- 회귀 시험(manager 시험): `integrity_catches_main_moved_outside_the_gate`는 기준값을 잡은 뒤 관리 프로그램 밖에서 `main`을 옮기면 `check_integrity`가 `refs: main moved`를 내고, 다음 병합 틱이 `main`을 옮기지 않고 행을 MERGED로 표시하지 않으며 HIGH 무결성 이벤트를 내는지 본다. `integrity_ignores_pack_refs`는 정상 병합 뒤 `git pack-refs --all`이 문제가 아닌지 본다. `commit_compares_main_under_the_lock`은 사전 대조와 커밋 사이에 `main`이 움직이면 잠금 안 비교가 잡는지 본다.
- 비교 시험: `crates/orch-engine/tests/canonical_parity.rs@9486a9a`(`check_integrity`). 병합 틱과 커밋 경로(`manager/merging.rs`, `manager/commit.rs`)에는 비교 시험이 없다.
- 결정: 없음.

### P4-1b

**`shallow`와 commit-graph를 바꿔도 대조에 걸리지 않는다.**

- 참조: `src/orch/gitops.py:2320-2330`(대조 파일 목록), `src/orch/gitops.py:163-177`과 `src/orch/gitops.py:579-589`(관리 프로그램 git 설정과 환경)
- 결함: 대조 목록에 `shallow`가 없다. 그래서 `shallow` 파일로 `main`의 조상을 끊어도 문제없다고 답한다. 관리 프로그램 git은 `core.commitGraph`를 끄지 않으므로, 바꿔 놓은 commit-graph의 부모 정보를 `merge-base --is-ancestor`와 `X^`가 그대로 믿는다. 둘 다 복구, `close_in_main`, 커밋 경로가 쓴다.
- Rust: 결함을 옮김. `crates/orch-engine/src/gitops/canonical.rs:49-59@9486a9a`, `crates/orch-engine/src/gitops/runner.rs:42-55@9486a9a`.
- 해야 할 동작: `INTEGRITY_FILES`에 `shallow`를 더한다. 정본은 전체 fetch라 이 파일이 늘 없어야 한다. `SAFE_CONFIG`에 `core.commitGraph=false`와 `fetch.writeCommitGraph=false`를 더한다. commit-graph 파일을 지문으로 잡는 것보다 싸고 오탐이 없다. 예전 기준값에는 `shallow` 키가 없지만 없는 것끼리는 같다고 읽으므로 거짓 정지는 없다.
- 회귀 시험: `canonical.rs`의 `integrity_reports_an_added_shallow_file`(기준값 뒤 `shallow`를 쓰면 `shallow: added`), `runner.rs`의 `safe_config_turns_commit_graph_off`(git 인자에 `core.commitGraph=false`가 있다).
- 비교 시험: `crates/orch-engine/tests/canonical_parity.rs@9486a9a`(`integrity_baseline`과 `check_integrity`), `crates/orch-engine/tests/gitops_parity.rs@9486a9a`(`constants_match`가 `SAFE_CONFIG`를 그대로 비교한다).
- 결정: 없음.

### P4-1d

**무결성 때문에 멈춘 병합 큐가 사람 확인 없이 다시 돈다. Rust는 기준값이 없으면 새로 잡는다.**

- 참조: `src/orch/manager/merging.py:47-49`, `src/orch/manager/merging.py:177-202`, `src/orch/manager/merging.py:242-246`
- 결함: 문제가 사라지면 30초마다 하는 재점검이 `merge_stopped`를 지우고 INFO 이벤트만 남긴 채 병합을 다시 시작한다. 설계서는 다시 돌리는 일을 사람 전용 동작으로 정했다(`DESIGN.md:556`, `DESIGN.md:719`, `DESIGN.md:2810`). 따로, Rust는 `repo:<id>:integrity` 기준값이 없는 틱마다 작업자가 이미 돈 뒤라도 기준값을 새로 잡는다. 참조는 이때 `baseline: missing`으로 멈춘다.
- Rust: 고침(2026-12-24). 대조와 정지는 `crates/orch-engine/src/manager/integrity.rs`, 재개는 `crates/orch-engine/src/control.rs`의 `resume`에 있다. 고치기 전에는 자동 재개를 그대로 옮겼고(`crates/orch-engine/src/manager/merging.rs:657-700@9486a9a`), 기준값을 다시 잡는 것은 Rust에서 새로 생긴 결함이었다(`crates/orch-engine/src/manager/engine.rs:346-353@9486a9a`).
- 해야 할 동작: 기준값은 저장소를 등록할 때, 또는 그 저장소에 시도 행이 아직 하나도 없을 때만 잡는다. 그 밖에 기준값이 없으면 정지다. 재개는 소유자 결정을 따른다.
- 회귀 시험(manager 시험): `integrity_stop_waits_for_a_human_resume`는 정본에 훅을 심어 정지를 본 뒤 훅을 지우고 시계를 30초 넘게 돌려도, 사람의 재개 동작 전까지 큐가 멈춰 있는지 본다(사람 전용으로 정했을 때). `missing_baseline_after_an_attempt_stops`는 시도 하나가 돈 뒤 kv 기준값을 지우면 틱이 새 기준값을 쓰지 않고 정지를 내는지 본다.
- 비교 시험: 없음. `manager/merging.rs`와 `manager/engine.rs`에는 비교 시험이 없다.
- 결정(2026-12-24): 사람만 재개한다. 어긋남은 관리 프로그램을 끝내지 않고 시작을 막지도 않는다. 병합 큐와 새 시도가 `repository_changed`라는 이유로 멈추고, 사람이 `resume_pause:all` 줄에서 바뀐 것을 보고 확인하면 그때 본 상태가 새 기준값이 된다. 전체 정지를 푸는 재개는 이 정지를 함께 풀지 않는다. 저절로 다시 점검하는 것은 ref 잠금 실패뿐이다. 관리 프로그램 하나가 저장소 하나를 맡으므로 재개 동작에 저장소 범위는 필요 없다.

### P4-2

**작업자 환경이 ssh push 경로를 막지 않는다.**

- 참조: `src/orch/envbuild.py:14-68`
- 결함: 작업자 환경은 HOME을 바꾸고 자격증명 도우미를 빼고 `SSH_AUTH_SOCK`을 지워서 HTTPS push는 막지만, git의 ssh 전송은 열어 둔다. OpenSSH는 `HOME`이 아니라 계정의 홈 디렉터리에서 설정과 키를 찾으므로 작업자 프로세스가 사람의 ssh 키로 원격에 push할 수 있다. DESIGN §7.2(`DESIGN.md:563`)는 이 틈을 인정하고 정본 `main`을 병합 게이트로 지키지만, 사람의 GitHub 원격은 병합 게이트 밖이어서 [2026-12-09 결정 기록](../../docs/DECISIONS_2026-12-09.md) 2절 표의 2번('작업자에게 push·배포 자격증명 주지 않기')이 막으려던 길이 남는다.
- Rust: 결함을 옮김. `crates/orch-adapter-claude/src/launch.rs:18-27@01bd19e`, `crates/orch-adapter-claude/src/launch.rs:146-170@01bd19e`, `crates/orch-adapter-agy/src/launch.rs:186-197@01bd19e`, `crates/orch-engine/src/manager/turn.rs:403@01bd19e`(시도별 gitconfig에 `[credential] helper =`만 있고 참조의 `hooksPath`·`fsmonitor` 줄이 빠졌다), `crates/orch-engine/src/manager/local.rs:140-153@01bd19e`(검사 환경), `crates/orch-adapter-codex/src/launch.rs:211-216@d2e9883`, `crates/orch-adapter-codex/src/launch.rs:414-422@d2e9883`. 일부 고침(#113·#299 병합): #113(커밋 `55e5771`)이 시도별 gitconfig에 `core.hooksPath = /dev/null`과 `core.fsmonitor = false`를 되살렸고(`crates/orch-engine/src/manager/turn.rs`, 시험 `git_run_during_a_turn_skips_repository_hooks_and_fsmonitor`), #299가 관리자 git 실행부에 `TRANSPORT_ENV`(`GIT_ALLOW_PROTOCOL=file`)를 적용했다(`crates/orch-engine/src/gitops/runner.rs`). 남은 것(`b4`·`b2` 인수): 모든 작업자·검사 환경의 `GIT_ALLOW_PROTOCOL`과 `GIT_SSH_COMMAND`, 그리고 같은 전송 정책을 시도별 gitconfig에 쓰는 일.
- 해야 할 동작: 모든 작업자 환경과 검사 환경(claude, agy, codex, 로컬 검사)에 `GIT_ALLOW_PROTOCOL`(소유자가 고른 값)과, 늘 실패하는 `GIT_SSH_COMMAND`를 넣는다. `GIT_ALLOW_PROTOCOL`은 설정 파일과 `-c`보다 우선한다. 같은 정책을 시도별 gitconfig에도 쓰고, 그 파일에 `core.hooksPath=/dev/null`과 `core.fsmonitor=false`를 되살린다. `protocol.allow=never`만 따로 쓰지는 않는다. 로컬 경로 clone까지 막아서 git을 쓰는 시험이 깨진다. 같은 계정의 프로세스는 이 환경을 우회할 수 있으므로 이것은 강제가 아니라 속도를 늦추는 장치라고 DESIGN §7.2에 한 줄 적는다(`a2`).
- 회귀 시험: 어댑터 단위 시험 `worker_env_blocks_ssh_transport`(claude·agy는 `b4`, codex는 `b2`)는 만든 `Launch.env`에 `GIT_ALLOW_PROTOCOL`과 `GIT_SSH_COMMAND`가 있는지 본다. 엔진 시험 `worker_git_refuses_ssh_and_keeps_local_clone`은 가짜 작업자 단계에서 ssh 주소에 대한 git 명령이 `transport 'ssh' not allowed`로 끝나고 네트워크에 닿지 않으며, 로컬 경로 clone은 되는지 본다. 어댑터 시험(`crates/orch-adapter-claude/tests/adapter.rs@01bd19e`, `crates/orch-adapter-agy/tests/adapter.rs@01bd19e`)의 환경 목록 기대값과 결합 시험 픽스처(`crates/orch/tests/coupling/subscription_fixture.rs@01bd19e`)도 같이 고친다.
- 비교 시험: 없음. 어댑터 환경과 로컬 검사 환경에는 비교 시험이 없다.
- 결정 대기: (1) 작업자 git에 로컬 경로만(`file`) 허용할지, 로컬과 https(`file:https`)까지 허용할지. `file`만 두면 git으로 받는 의존성 설치가 깨진다. https push는 자격증명이 없어 이미 막히므로 권장은 `file:https`다. (2) orch만으로는 같은 계정 프로세스의 push를 완전히 막지 못하므로 GitHub 쪽 보호를 둘지. 권장은 `main` 규칙을 소유자 계정도 우회할 수 없게 두는 것이고, ssh 키 암호는 선택이다.

### P4-3a

**agy 로그인 홈의 `settings.json`에 훅이나 MCP 서버가 있어도 거부하지 않는다.**

- 참조: `src/orch/adapters/agy.py:675-691`(`check_disk_settings`), `src/orch/adapters/agy.py:553-580`(세션 `--settings`)
- 결함: 홈 `settings.json`에서 `modelProvider`, 정책 없는 `useG1Credits: true`, `toolPermission: always-proceed`, 허용 규칙만 거부하고 `hooks`, `mcpServers`, `agentMode`, `enableTerminalSandbox: false`는 통과시킨다. 세션 `--settings`는 `hooks`·`mcpServers`를 적지 않고 R1에서는 `agentMode`도 적지 않으므로, 디스크 값과 키 단위로 합쳐진다면(`DESIGN.md:583`, 아직 P0 확인 전) 작업자가 이 로그인 홈에 쓴 값이 다음 판정자에게 적용된다. DESIGN §6.3(`DESIGN.md:513`)은 MCP 서버나 훅이 있으면 `home_file_unsafe`로 멈춘다고 적었다.
- Rust: 결함을 옮김. `crates/orch-adapter-agy/src/home.rs:233-249@01bd19e`가 같은 네 키만 본다. 일부 고침(#113 병합): #113(커밋 `74553dd`). 홈 `settings.json`과 공유 `config.json`에서 `hooks`와 `mcpServers`는 비어 있어야 하고, `agentMode`·`enableTerminalSandbox`·`toolPermission`·`modelProvider`·`useG1Credits`는 없거나 orch가 그 턴의 `--settings`에 쓴 값과 같아야 한다(`crates/orch-adapter-agy/src/home.rs`, 시험 `home_settings_may_only_repeat_what_orch_writes_for_the_session`). 남은 것(`b4` 인수): 세션 `--settings`에 역할마다 `agentMode`, `hooks: {}`, `mcpServers: {}`를 늘 적는 일. 지금은 판정자 턴만 `agentMode: ""`를 적는다(`crates/orch-adapter-agy/src/launch.rs:64-73`). 블록과 다른 점: `agentMode`를 P0 확인 전에 거부한다. 작업자 턴은 orch가 이 키를 쓰지 않으므로 홈에 이 키가 있기만 해도 거부된다.
- 해야 할 동작: `home.rs`의 `safe()` SETTINGS 갈래에서 비어 있지 않은 `hooks`, 비어 있지 않은 `mcpServers`, `enableTerminalSandbox: false`를 거부한다. `agentMode`는 agy가 스스로 그 값을 저장하지 않는다는 P0 확인 뒤에만 거부한다. agy는 실행마다 이 파일을 다시 쓰므로 오탐이면 agy가 꺼진다. 세션 `--settings`에는 역할마다 `agentMode`(R1은 `--mode`와 같은 값), `hooks: {}`, `mcpServers: {}`를 늘 적어서, 키 단위로 합쳐져도 디스크 값이 이기지 못하게 한다.
- 회귀 시험: `home.rs`의 `home_settings_refuse_hooks_mcp_and_sandbox_off`는 `hooks`, `mcpServers`, `enableTerminalSandbox: false`가 있는 좌석을 `validate()`가 거부하는지 본다. `launch.rs`의 `session_settings_pin_safety_keys`는 R0와 R1의 `--settings` JSON에 `agentMode`, `hooks: {}`, `mcpServers: {}`가 있는지 본다.
- 비교 시험: 없음. agy 어댑터에는 비교 시험이 없다.
- 결정: 없음. agy가 `--settings`의 빈 키나 모르는 키를 거부하는지는 P0에서 확인한다. 거부한다면 조용히 넘어가지 않고 시작할 때 실패한다.

### P4-3b

**agy 로그인 홈 정리가 '지울 것 목록' 방식이라 목록 밖 파일이 다음 실행까지 남는다.**

- 참조: `src/orch/adapters/agy.py:108-126`(`CUSTOMIZATION_REL`), `src/orch/adapters/agy.py:146-155`(`HOME_FILES_REL`), `src/orch/adapters/agy.py:174-201`(`CARRYOVER_REL`, `HOME_SCRUB_REL`)
- 결함: 쉘 시작 파일(`.zshenv`, `.zprofile`, `.bashrc` 등), 홈의 `.agent/`, `antigravity-cli/cache/` 아래 다른 파일, `antigravity-cli/builtin/`, `antigravity-cli/mcp/`는 어느 목록에도 없어서 검사도 정리도 하지 않는다(`builtin/`과 `mcp/`는 일부러 뺐다). DESIGN §6.3(`DESIGN.md:514`)이 적은 의도는 '로그인 토큰, 설정, agy가 설치한 파일만 남는다'여서 허용 목록에 가깝다. 같은 줄에 적힌 대로 첫 `agy-home-carryover` 실행에서 목록 밖 저장소가 이미 한 번 나왔다. agy가 띄우는 쉘이 쉘 시작 파일을 읽는지는 아직 재지 않았다.
- Rust: 결함을 옮김. `crates/orch-adapter-agy/src/home.rs:17-71@01bd19e`가 같은 목록이다. 머리말 `crates/orch-adapter-agy/src/home.rs:1-3@01bd19e`는 로그인 프로필을 훑지 말라고 해서, 허용 목록 방식은 지금 규칙으로는 쓸 수 없다.
- 해야 할 동작(지금 할 작은 몫): 관리 프로그램이 가진 로그인 홈에서 쉘 시작 파일(`.zshenv`, `.zprofile`, `.zshrc`, `.zlogin`, `.profile`, `.bash_profile`, `.bashrc`)과 홈 `.agent`는 없거나 비어 있어야 하는 홈 파일로 다룬다. 지우지 않고 거부해서 심은 것이 드러나게 한다. `mcp/`와 `builtin/`은 좌석을 만들 때 이름·크기·해시를 적어 두고, 달라지면 `home_file_unsafe`로 본다. agy를 올리면 이 지문은 버전 고정과 같은 자리에서 다시 잡는다.
- 회귀 시험: `home.rs`의 `finish_home_refuses_shell_rc_and_agent_dir`는 비어 있지 않은 `.zshenv`나 `.agent/rules/x.md`가 있는 좌석을 거부하는지 본다. `home_fingerprints_builtin_and_mcp`는 실행 뒤 `builtin/` 파일이 바뀌면 `home_file_unsafe`인지 본다. 허용 목록 단계는 유료 `agy-home-carryover` 확인이 목록 밖 코드워드에서 실패하는지로 본다(사람이 자기 계정으로 돌린다).
- 비교 시험: 없음. agy 어댑터에는 비교 시험이 없다.
- 결정 대기: 로그인 홈 정리를 '알려진 저장소 지우기'에서 '허용 목록만 남기기'로 바꿀지. 바꾸려면 유료 P0로 파일 이름 목록부터 재고, Rust의 '훑지 않는다' 규칙을 이름만 보는 쪽으로 풀어야 한다. 권장은 위 작은 몫을 먼저 하고 이름 목록을 잰 뒤 정하는 것이다. 감사가 제안한 시도별 임시 HOME은 권하지 않는다. 2026-12-07 결정(전용 로그인 홈, `DESIGN.md:509`)과 어긋나고, 토큰 파일을 복사했다가 다시 합쳐야 한다.

### P4-4a

**참조의 JUnit 읽기는 BOM 없는 UTF-16 파일에서 DTD 거부를 놓친다.**

- 참조: `src/orch/checks/junit.py:166-195`
- 결함: ASCII 범위의 UTF-16은 NUL이 섞인 올바른 UTF-8이라 `<!DOCTYPE` 바이트 검색에 걸리지 않고, expat은 UTF-16을 스스로 알아보고 읽는다. 그래서 DTD와 엔티티가 있는 파일이 받아들여진다. 영향은 작다. 그 파일을 쓸 수 있는 프로세스는 DTD 없이도 위조 XML을 쓸 수 있다.
- Rust: 이미 맞음(우연). Rust는 입력을 UTF-8로 읽고, XML 문자 검사(`crates/orch-engine/src/junit/xml.rs:171-173@9486a9a`)가 U+0000을 거부해서 형식 오류로 끝난다. 그런데 모듈은 'expat이 받는 문서를 그대로 받는다'를 목표로 하므로(`crates/orch-engine/src/junit/xml.rs:3-6@9486a9a`), 나중의 비교 수정이 이 구멍을 다시 들일 수 있다.
- 해야 할 동작: `junit/mod.rs`의 `check_bytes`에서 NUL 바이트가 있으면 해석 전에 `JunitError::NotUtf8`로 거부하고, 모듈 문서에 계획된 차이로 적는다.
- 회귀 시험: `junit`의 `bomless_utf16_is_not_utf8`는 DTD가 있든 없든 BOM 없는 UTF-16LE·BE 문서가 `JunitError::NotUtf8`인지 본다. 지금은 XML 오류로 거부되므로 오류 종류까지 단정해 의도를 고정한다.
- 비교 시험: `crates/orch-engine/tests/junit_parity.rs@9486a9a`(`_check_bytes`).
- 결정: 없음.

### P4-4b

**pytest 결과 파일에 합계가 없거나 묶음이 겹치면 합계 대조를 건너뛴다.**

- 참조: `src/orch/checks/junit.py:388-407`
- 결함: 합계 속성이 없으면 비교하지 않고, 안에 다른 `testsuite`가 있는 묶음은 통째로 건너뛴다. 결과는 어느 깊이의 `testcase`에서든 모으므로 안쪽 `<failure>`가 통과로 바뀌지는 않지만, 결과 파일 조작 감지는 빠져나간다. pytest junitxml은 합계 넷을 늘 쓰고 묶음을 겹치지 않으므로 둘 다 거부해도 정직한 파일이 걸리지 않는다.
- Rust: 결함을 옮김. `crates/orch-engine/src/junit/mod.rs:583-608@9486a9a`.
- 해야 할 동작: pytest 형식에서만, `tests`·`failures`·`errors`·`skipped` 가운데 하나라도 없는 묶음과 겹친 `testsuite`를 거부한다. 묶음을 정당하게 겹치는 JUnit 생산자가 있으므로 다른 형식은 그대로 둔다.
- 회귀 시험: `junit`의 `pytest_file_without_totals_is_refused`(`JunitError::Totals`나 새 `MissingTotals`)와 `pytest_nested_suite_is_refused`.
- 비교 시험: `crates/orch-engine/tests/junit_parity.rs@9486a9a`(`parse_junit`).
- 결정: 없음.

### P4-4c

**jest·vitest 결과 파일에는 조작 감지가 없다.**

- 참조: `src/orch/checks/junit.py:327-328`, `src/orch/pipeline.py:1189-1190`(둘 다 pytest만)
- 결함: 합계 대조와 출력 대조가 pytest 형식에서만 돈다. jest 파일이 `failures=1`이라 적고 통과한 `testcase`만 담아도 받아들인다. 다만 DESIGN §8.1 3번(`DESIGN.md:637`)이 일부러 pytest로 범위를 정했으므로, 설계와 어긋난 것이 아니라 범위를 넓히는 일이다.
- Rust: 결함을 옮김(설계 범위). `crates/orch-engine/src/junit/mod.rs:502@9486a9a`, `crates/orch-engine/src/junit/mod.rs:655@9486a9a`.
- 해야 할 동작(넓히기로 하면): 1단계로 jest-junit과 vitest에 합계와 요소 수 대조를 넣는다. 먼저 실제 실행에서 얻은 픽스처로 확인한다. jest-junit은 묶음 오류를 세는 방식이 다르다. 2단계(선택)는 한 방향 출력 대조다. 러너 자신의 요약이 JUnit 파일보다 실패를 더 많이 말할 때만 잡는다. 요약 형식이 버전마다 바뀌고 같은 프로세스의 코드가 같은 stdout에 쓸 수 있어서 반대 방향은 오탐이 많다.
- 회귀 시험: 실제 jest-junit·vitest 실행에서 얻은 픽스처(통과, 실패, 묶음 오류)와, 그 사본에서 `<failure>`를 지운 파일. `jest_junit_totals_mismatch_is_refused`는 지운 파일이 거부되는지 본다. 지금은 받아들인다.
- 비교 시험: `crates/orch-engine/tests/junit_parity.rs@9486a9a`(`parse_junit`).
- 결정 대기: 조작 감지를 jest·vitest로 넓힐지(DESIGN §8.1 범위 변경, `a2`). 권장은 1단계만 하는 것이다.

### P4-4d

**pytest 출력의 제어 문자열 제거가 좁아서 일부 꼴이 출력 대조를 피한다.**

- 참조: `src/orch/checks/junit.py:411`(`_ANSI`), `src/orch/checks/criteria.py:144`(넣는 인자에 `--color=no`가 없다)
- 결함: 지우는 규칙이 `\x1b\[[0-9;]*[A-Za-z]` 꼴만 본다. 콜론 인자 SGR, 사설 CSI, OSC 8 하이퍼링크가 섞인 줄은 요약 블록 줄로 읽히지 않아 FAILED 줄을 놓친다. 실제 pytest는 기본 SGR만 내고 그것도 tty나 `PY_COLORS`·`FORCE_COLOR`·`--color=yes`일 때뿐이라, 이 틈을 쓰려면 pytest 출력을 이미 바꿀 수 있는 코드가 있어야 한다.
- Rust: 결함을 옮김. `crates/orch-engine/src/junit/mod.rs:610-611@9486a9a`, `crates/orch-engine/src/criteria.rs:250-258@9486a9a`.
- 해야 할 동작: 넣는 pytest 인자 끝에 `--color=no`를 붙이고(명령줄이 `addopts`보다 우선한다) 검사 환경에 `PY_COLORS=0`을 둔다. 지우는 규칙을 ECMA-48 CSI(`\x1b\[[0-?]*[ -/]*[@-~]`), OSC(`\x1b\][^\x07\x1b]*(\x07|\x1b\\)`), 두 바이트 ESC 시퀀스로 넓힌다.
- 회귀 시험: `pytest_output_problem`의 `summary_survives_exotic_escapes`는 콜론 SGR, 사설 CSI, OSC 8로 감싼 id가 각각 FAILED로 잡히는지 본다. `criteria`의 `pytest_plan_forces_color_off`는 계획한 argv에 `--color=no`가 있는지 본다.
- 비교 시험: `crates/orch-engine/tests/junit_parity.rs@9486a9a`(`pytest_output_problem`), `crates/orch-engine/tests/criteria_parity.rs@9486a9a`(`inject_junit`이 넣는 인자).
- 결정: 없음.

## 5. 검사, 판정, 실행 (P4b)

### P4b-01

**카드 테스트 명령의 옵션 검사가 금지 목록이라 빠진 옵션이 많다.**

- 참조: `src/orch/cards.py:262-343`
- 결함: 금지 이름과 접두어에 걸리는 옵션만 거부한다. pytest의 `--no-summary`, `-rN`, `--noconftest`, `--confcutdir`, `--pyargs`, `--import-mode`와 jest·vitest·go·cargo의 실행기·환경·설정 옵션 여럿이 통과한다. 특히 `-rN`과 `--no-summary`는 짧은 요약 블록을 없애서, 결과 파일과 출력을 맞대 보는 §8.1 3번 대조(`src/orch/checks/junit.py:419-458`)를 끈다. 관리 프로그램은 `-r`를 넣지 않고, 카드는 빌드 작업자가 아니라 계획자와 AI 계획 검토가 쓴다. DESIGN §8.1 3번(`DESIGN.md:637`)은 `-rN`이 요약을 끄면 이 대조를 못 한다고 이미 적었으므로, 이것은 놓친 명세가 아니라 정책을 바꾸는 일이다.
- Rust: 결함을 옮김. `crates/orch-engine/src/cards.rs:512-628@3a7645c`, `crates/orch-engine/src/criteria.rs:250-262@3a7645c`. 이 대조를 믿는 곳은 `crates/orch-engine/src/manager/local.rs:186-189@3a7645c`다. Rust는 지금 pytest만 돌리므로(`crates/orch-engine/src/manager/execution.rs:97-99@3a7645c`) JS·go·cargo 쪽은 잠복해 있다. 일부 고침(#111 병합): #111(커밋 `a7d28ef`, `5fd31ac`)이 jest·vitest의 `-c`·`-u`를 값이 붙은 꼴(`-c=x.js`, `-cx.js`, 글자만이 아닌 묶음)과 두 대시 꼴(`--c`, `--u`)까지 거부한다(`crates/orch-engine/src/cards.rs`). 남은 것(`b4` 인수): pytest 허용 목록, 카드 argv 뒤의 `-rfE`, `--no-summary` 거부. 블록과 다른 점: 허용 목록이 아니라 금지 목록을 넓혔다.
- 해야 할 동작: 러너마다 허용 목록을 둔다. 지금은 pytest만 `-q`, `-v`, `-x`, `--maxfail`, `-k`, `-m`, `--tb`, `-s`, `--capture`, `-W`, `--durations`, `--strict-markers`, `-p no:<이름>`을 허용하고, 모르는 옵션은 계획자가 고칠 수 있는 이유와 함께 거부한다. 허용 목록만으로는 모자라다. 관리 프로그램이 카드 argv 뒤에 늘 `-rfE`를 붙이고(pytest는 마지막 `-r`를 쓴다) `--no-summary`를 거부해서 요약 대조를 끌 수 없게 한다. vitest·jest·go·cargo 허용 목록은 그 러너가 Rust에서 실제로 돌 때 더한다. Mock 시나리오와 시험은 `pytest`와 `pytest -q`만 써서 영향이 없다.
- 회귀 시험: `cards`의 `pytest_flags_are_an_allowlist`는 `--no-summary`와 `-rN`이 거부되고 `-q`와 `-k x`가 허용되는지 본다. `criteria`의 `pytest_plan_ends_with_rfe`는 `pytest -rN`의 계획이 `-rfE`로 끝나는지 본다. `local`의 `rewritten_junit_is_caught_with_rn`은 제품 코드가 종료할 때 JUnit을 다시 쓰고 카드가 `-rN`을 넘겨도 검사가 실패하는지 본다.
- 비교 시험: `crates/orch-engine/tests/cards_parity.rs@3a7645c`(`refused_flag`), `crates/orch-engine/tests/criteria_parity.rs@3a7645c`(`inject_junit`). `manager/local.rs`에는 비교 시험이 없다. #111는 jest·vitest 쪽 차이를 `cards_parity.rs`의 `GA-3`, `GA-4`, `GA-5`, `GA-8`로 적었다(`crates/orch-engine/tests/cards_parity.rs:71-76@8d167f0`).
- 결정 대기: 허용할 pytest 옵션의 범위, 그리고 목록 밖 옵션을 사람 승인으로 카드마다 허용할지. 권장은 위 기본 옵션만 허용하고 요약 출력은 관리 프로그램이 늘 켜는 것이다. 카드별 예외는 필요가 생기면 그때 정한다.

### P4b-02

**`sitecustomize.py`는 막지만 같은 이름의 패키지 폴더는 막지 않는다.**

- 참조: `src/orch/protected.py:383`, `src/orch/protected.py:566-582`, `src/orch/protected.py:272-276`
- 결함: 가로채기 이름이 파일 이름(`sitecustomize.py`, `usercustomize.py`)으로만 있어서, 어느 깊이에 있든 `sitecustomize/__init__.py`는 가로채기도 보호 파일도 아니다. 검사 환경에서는 영향이 없지만(아래 Rust 줄), 병합 뒤 사람이 `PYTHONPATH=src` 같은 설정으로 돌리면 import된다. `.py` 꼴을 막는 것과 맞지 않는다.
- Rust: 결함을 옮김(패키지 꼴). `crates/orch-engine/src/protected.rs:393@3a7645c`. 사용자 `PYTHONPATH` 쪽은 이미 맞음: 검사는 환경을 비우고 새 HOME·TMPDIR과 `PYTEST_DISABLE_PLUGIN_AUTOLOAD=1`로 돈다(`crates/orch-engine/src/manager/local.rs:140-151@3a7645c`).
- 해야 할 동작: casefold한 경로 조각이 `sitecustomize`나 `usercustomize`인 폴더 꼴을 `.py` 꼴과 똑같이 가로채기이자 보호 테스트 설정으로 본다.
- 회귀 시험: `protected`의 `sitecustomize_package_is_a_hijack`는 `is_import_hijack("src/sitecustomize/__init__.py")`가 참이고 `is_protected`가 `test_config`인지 본다.
- 비교 시험: `crates/orch-engine/tests/protected_parity.rs@3a7645c`(`is_import_hijack`, `is_protected`), `crates/orch-engine/tests/check_parity.rs@3a7645c`(비실행 검사가 보호 경로 판정을 쓴다).
- 결정: 없음.

### P4b-03

**JS·cargo 테스트 설정 몇 가지가 보호 목록에 없다.**

- 참조: `src/orch/protected.py:272-297`(`TEST_CONFIG_GLOBS`), `src/orch/protected.py:759`(`PACKAGE_JSON_TEST_KEYS`)
- 결함: `.cargo/config.toml`(`[target.*].runner`가 테스트 바이너리를 감싼다), `tsconfig*.json`·`jsconfig.json`·`.swcrc`(테스트를 어떻게 컴파일할지 바꾼다), `node_modules/` 아래 파일(러너 패키지를 바꿔 끼운다), `package.json`의 `imports`·`exports` 조건(테스트에서만 쓰는 모듈 경로)이 보호되지 않는다. 코드를 읽고 판단했고 재현하지는 않았다.
- Rust: 결함을 옮김, 잠복. `crates/orch-engine/src/protected.rs:309@3a7645c`, `crates/orch-engine/src/protected.rs:818@3a7645c`. Rust는 pytest만 돌린다. 일부 고침(#111 병합): #111(커밋 `f53ce05`)이 `**/.cargo/config.toml`과 `**/.cargo/config`를 보호 테스트 설정에 더했다(`crates/orch-engine/src/protected.rs`). 남은 것(`b4` 인수): `tsconfig*.json`·`jsconfig.json`·`.swcrc`, `node_modules` 아래 경로 거부, `package.json`의 `imports`·`exports` 같은 키. 블록과 다른 점: 그 PR은 `tsconfig.json`을 빌드 설정으로 보고 일부러 넣지 않았고, 보호하지 않는다는 것을 시험으로 고정했다(`crates/orch-engine/tests/protected_parity.rs`).
- 해야 할 동작: JS나 cargo 러너를 옮길 때 `**/.cargo/config`, `**/.cargo/config.toml`, `**/tsconfig*.json`, `**/jsconfig.json`, `**/.swcrc`를 보호 테스트 설정에 더하고, `node_modules` 조각 아래 바뀐 경로는 거부한다. 보호하는 `package.json` 키에 `imports`, `exports`, `type`, `main`, `module`, `browser`와 `scripts`의 `preinstall`·`install`·`postinstall`·`prepare`를 더한다. `setup.py`는 넣지 않는다(7절).
- 회귀 시험: `protected` 표 시험 `js_and_cargo_test_config_is_protected`(새 경로마다 한 줄). `package_json_protected_change`는 `exports`만 바뀌어도 참이어야 한다.
- 비교 시험: `crates/orch-engine/tests/protected_parity.rs@3a7645c`(`protected_globs`, `package_json_protected_change`), `crates/orch-engine/tests/check_parity.rs@3a7645c`. #111는 cargo 설정을 `protected_parity.rs`의 `GA-6`으로 적었다(`crates/orch-engine/tests/protected_parity.rs:68-72@8d167f0`).
- 결정: 없음.

### P4b-04

**보호 경로 비교가 casefold만 하고 NFC로 맞추지 않는다.**

- 참조: `src/orch/protected.py:81-84`, `src/orch/protected.py:674-689`
- 결함: NFD로 쓴 한글 경로는 NFC로 쓴 수락 테스트 glob에 걸리지 않는다. 맥 APFS에서는 이미 있는 NFC 폴더 아래 NFD 이름이 같은 폴더로 합쳐지므로 노출은 작다. 남는 것은 아직 없는 경로를 가리키는 비ASCII glob과, Linux에서 만든 트리(두 꼴이 함께 있을 수 있다)다.
- Rust: 결함을 옮김. `crates/orch-engine/src/protected.rs:121-134@3a7645c`. `unicode-normalization`은 이미 의존성이다(`crates/orch-engine/Cargo.toml:27@3a7645c`). 지금은 `crates/orch-engine/src/manager/worker_status.rs:119@3a7645c`의 NFKC에만 쓴다.
- 해야 할 동작: `glob_match`, `matches_any`, `globs_may_overlap`, `glob_covers` 앞에서 경로와 glob을 둘 다 NFC로 맞춘다. `manager/nonexec.rs`는 NFC가 아닌 경로나, 한 폴더 안에서 NFC와 casefold를 거쳐 같아지는 두 항목이 있는 변경을 새 안정 코드(예: `path_not_nfc`)로 실패시킨다. 새 의존성은 없다.
- 회귀 시험: `protected`의 `nfd_path_matches_nfc_acceptance_glob`(결과가 ACCEPTANCE), `nonexec`의 `nfd_path_fails_with_path_not_nfc`.
- 비교 시험: `crates/orch-engine/tests/protected_parity.rs@3a7645c`(`glob_match`, `glob_covers`, `globs_may_overlap`), `crates/orch-engine/tests/check_parity.rs@3a7645c`(`manager/nonexec.rs`).
- 결정: 없음.

### P4b-05

**JS 주석 줄 안에 `\n` 아닌 줄 끝이 있으면 diff 모드 tripwire가 그 줄을 통째로 버린다.**

- 참조: `src/orch/checks/static.py:302-327`(주석 판정), `src/orch/checks/static.py:1316-1331`
- 결함: git은 더한 줄을 `\n`으로만 나누는데, JS는 `\r`, U+2028, U+2029도 줄 끝으로 본다. `//`로 시작하는 더한 줄 안에서 그런 줄 끝 뒤에 코드가 오면, 파일 전체 검사에서는 잡히지만 diff 모드에서는 주석 줄로 통째로 버려진다. 감사의 Python 쪽 지적은 대부분 이미 잡힌다(7절).
- Rust: 결함을 옮김, 잠복. `crates/orch-engine/src/manager/line_checks.rs:167-222@9486a9a`, `crates/orch-engine/src/manager/added.rs:121@9486a9a`(`\n`으로만 나눈다). 같은 것이 `crates/orch-engine/src/manager/line_checks.rs:128-183@3a7645c`에도 있다. Rust는 지금 JS 테스트를 돌리지 않는다. Python 검사는 두 줄이 다르다. #87 줄은 좁은 허용 AST 관문이라 그 밖은 Pending으로 남아 통과하지 못하고(`crates/orch-engine/src/manager/python.rs:21-60@3a7645c`), #88 줄은 참조의 ast 검사를 통째로 옮겨 참조와 같다(`crates/orch-engine/src/manager/python.rs:1-4@a21dfdf`).
- 해야 할 동작: 주석을 벗기기 전에, 더한 줄 안에 그 언어가 줄 끝으로 보는 문자(JS는 `\r`, U+2028, U+2029, Python은 `\r`)가 있으면 그 줄을 벗기지 않고 코드로 읽거나 그 문자로 나눈다. 나중에 AST 쪽에서 str·bytes 이어 붙이기를 상수로 접는 것까지는 해도 되지만, 그 밖의 난독화는 판정자 몫으로 둔다.
- 회귀 시험: `line_checks`의 `js_comment_with_line_separator_is_scanned`는 U+2028 뒤에 tripwire 코드가 오는 `//` 줄과, 홀로 쓴 `\r` 뒤에 오는 줄이 diff 모드에서 `tripwire`로 잡히는지 본다.
- 비교 시험: `crates/orch-engine/tests/check_parity.rs@9486a9a`(diff 모드 `line_checks`).
- 결정: 없음.

### P4b-06

**새로 생긴 테스트나 기준에서 건너뛰던 테스트가 후보에서 실패해도 병합된다.**

- 참조: `src/orch/checks/criteria.py:382-408`
- 결함: 기준에서 통과하던 테스트만 본다. 후보에 새로 생긴 실패 테스트나, 기준에서 SKIP이던 테스트의 실패는 이유가 되지 않는다. DESIGN §8.1 4번(`DESIGN.md:638`)을 그대로 따른 결과다. 그래서 chore 카드가 실패하는 새 테스트를 병합할 수 있고, build 카드가 기준에서 건너뛰던 테스트(`importorskip`, `skipif`)를 실패로 바꿀 수 있으며, 병합 뒤에는 그 실패가 '원래 있던 실패'로 계속 허용된다.
- Rust: 결함을 옮김. `crates/orch-engine/src/criteria.rs:620-654@3a7645c`. `manager/execution.rs`는 고정 파일 규칙만 더한다.
- 해야 할 동작: 후보에서 FAILED나 ERROR인데 기준에 없거나 SKIPPED인 테스트에 `Reason::NewFailures { ids }`를 낸다. 기준에서 이미 FAILED·ERROR인 테스트는 그대로 허용한다. 안 그러면 이미 빨간 스위트에서 모든 카드가 막힌다. 새 실패는 flaky 규칙을 거치고, 새 테스트는 `flaky_decision`대로 `task_fail`이다. DESIGN §8.1 4번에 한 문장을 더한다(`a2`).
- 회귀 시험: `criteria`의 `new_and_base_skipped_failures_block`는 기준 `{a: PASS, skipme: SKIP, err: ERROR}`에서 후보의 `new: FAILED`와 `skipme: FAILED`가 `NewFailures`를 내고 `err: FAILED`는 내지 않는지 본다. `execution`의 `chore_card_with_a_failing_new_test_fails`.
- 비교 시험: `crates/orch-engine/tests/criteria_parity.rs@3a7645c`(`compare_with_baseline`). `manager/execution.rs`에는 비교 시험이 없다.
- 결정 대기: 기준에 없거나 건너뛰던 테스트가 후보에서 실패하면 병합을 막을지(DESIGN §8.1 4번이 바뀐다). 권장은 막는 것이고, 기준에서 이미 실패하던 테스트는 그대로 허용한다.

### P4b-07

**모델 이름 비교가 점·밑줄·날짜 차이와 점으로 붙인 공급자 접두어를 다른 모델로 본다.**

- 참조: `src/orch/router.py:190-212`(`same_model`)
- 결함: `fam-4-5`와 `fam-4.5`, 점으로 붙인 공급자·지역 접두어(`<vendor>.`, `us.`)가 붙은 id, `vendor/` 뒤에 점 표기 버전이 오는 id(`vendor/fam-4.5`와 `fam-4-5`), `fam_2.5_pro`와 `fam-2.5-pro`, 날짜만 다른 두 id, 사람이 읽는 표시 이름을 모두 다른 모델로 본다(여기 적은 이름은 자리표시자다). `/`는 이미 이름 조각을 나누므로 `vendor/fam-4-5`와 `fam-4-5`는 지금도 같다. agy는 실제로 답한 모델을 알려 주지 않으므로(`src/orch/adapters/agy.py:1458`) 다양성은 `aliases.toml` 이름으로 정해진다. 그래서 철자 하나만 달라도 같은 모델이 자기 작업을 판정한 것이 '같은 회사의 다른 모델'로 인정될 수 있다.
- Rust: 결함을 옮김. `crates/orch-engine/src/router.rs:77-99@3a7645c`. 조각을 나누는 문자도 참조와 같은 `-`, `@`, `/`, `:`다(`crates/orch-engine/src/router.rs:64-68@3a7645c`). 일부 고침(#111 병합): #111(커밋 `dd110a7`)이 `.`와 `_`로도 조각을 나누고, 조각이 같으면 같은 모델로 본다(`crates/orch-engine/src/router.rs`). 그래서 점·밑줄 차이, 점으로 붙인 공급자·지역 접두어, `vendor/` 뒤의 점 표기 버전은 같은 모델이 된다. 남은 것(`b4` 인수): 날짜만 다른 두 id, 표시 이름(공백, NFKC). 표준 키를 따로 만들지 않고 조각 규칙을 넓혔다.
- 해야 할 동작: 표준 키로 비교한다. NFKC와 소문자로 바꾸고, `.`·`_`·공백을 `-`로 바꾸고, 공급자 접두어(`anthropic.`, `us.`·`eu.`·`apac.`, `models/`, `<vendor>/`)를 떼고, 끝의 `-YYYYMMDD`, `@…`, `-v\d+(:\d+)?`, `:latest`를 뗀다. 그 뒤 지금의 접두어·조각 창 규칙을 쓴다. 늘 '같음' 쪽으로 기운다.
- 회귀 시험: `router` 표 시험 `same_model_ignores_spelling_variants`(지금 다르게 보는 위 쌍이 모두 같음. `vendor/fam-4-5`와 `fam-4-5`는 지금도 통과하므로 지킴 사례로만 둔다)와 지킴 시험 `same_model_keeps_tiers_apart`(`fam-2-pro`와 `fam-2-lite`는 다름).
- 비교 시험: `crates/orch-engine/tests/router_parity.rs@3a7645c`(`same_model`). #111는 이 차이를 `router_parity.rs`의 `GA-1`(`.`·`_`도 조각을 나눔)과 `GA-2`(조각이 같으면 같은 모델)로 적었다(`crates/orch-engine/tests/router_parity.rs:49-52@8d167f0`).
- 결정 대기: 넓힌 '같음' 규칙 때문에 일부 판정이 결정 3번(교차 판정)으로 인정되지 않아 기다림이 조금 늘어도 되는지. 안전이 아니라 처리량의 비용이므로 권장은 받아들이는 것이다.

### P4b-08

**판정 중 여러 모델이 답했으면 지정한 모델 하나만 본다.**

- 참조: `src/orch/judge.py:1266-1306`(`served_identity`)
- 결함: 지정한 모델이 `Result.served_models`(Claude `modelUsage`)에 있으면 그것을 답한 모델로 삼고 다른 모델은 보지 않는다. 지정 모델과 작업 모델이 함께 답한 실행(예: 대체 모델로 넘어간 경우)도 지정 모델의 판정으로 친다. 두 모델이 담긴 녹화가 없어 실제로 재현하지는 않았다.
- Rust: 결함을 옮김(모양은 다르다). `crates/orch-engine/src/manager/turn/events.rs:344-350@3a7645c`는 이름이 정확히 같은 것, 그다음 `same_model`, 그다음 첫 항목 하나를 고른다. 고른 이름이 지정 모델과 다르면 `crates/orch-engine/src/manager/blind.rs:305-311@3a7645c`가 `Drift`로 닫지만, 함께 답한 다른 모델은 보지 않는다(`crates/orch-engine/src/manager/judging.rs:395-411@3a7645c`).
- 해야 할 동작: assistant 메시지를 실제로 쓴 모델(assistant 이벤트마다의 `message.model`)을 모두 모아 그중 가장 낮은 다양성을 쓴다. 그 안에 작업 모델이 있으면 `same_model_fresh`다. assistant 턴을 쓰지 않은 `modelUsage` 보조 모델(제목 짓기 같은 것)은 세지 않는다. `modelUsage` 전체에서 최솟값을 고르면 보조 모델 때문에 판정이 막힌다.
- 회귀 시험: `events`의 `served_models_collect_every_assistant_model`(모델이 다른 assistant 메시지 둘이면 둘 다 들어간다), `judging`의 `a_build_model_among_served_is_same_model_fresh`.
- 비교 시험: 없음. `manager/turn/events.rs`와 `manager/judging.rs`에는 비교 시험이 없다. `crates/orch-engine/tests/events_parity.rs@3a7645c`는 이벤트 기록(`events.emit`)만 본다.
- 결정: 없음.

### P4b-09

**판정자가 일부 `file:` URI 꼴로 읽으면 스냅숏 밖 읽기를 안으로 친다.**

- 참조: `src/orch/judge.py:978-991`(`_outside`)
- 결함: 앞의 `file://`만 떼고 나머지를 스냅숏 기준 상대 경로로 읽는다. 그래서 authority가 `localhost`인 URI, 슬래시가 하나뿐인 `file:` URI, 대문자 scheme이 스냅숏 안으로 계산된다. claude Read나 agy `read_file`이 이런 URI를 받는지는 기록이 없다(P0 확인). 받는다면 R0 판정자가 스냅숏 밖을 읽어도 들키지 않아 읽기 전용 잠금과 블라인드가 깨진다.
- Rust: 결함을 옮김(일부). `crates/orch-engine/src/manager/turn/events.rs:69-77@3a7645c`는 `localhost` URI와 슬래시 하나 URI를 안으로 친다. 대문자 scheme은 `://`가 남아 밖으로 친다. 고침(#113 병합, fail-closed): #113(커밋 `f733906`). `file://` 뒤가 `/`로 시작하지 않는 URI, 다른 scheme, 대소문자와 상관없이 `file:`이 남은 꼴은 알 수 없는 읽기로 받지 않고, 퍼센트 인코딩을 푼 꼴도 스냅숏 안에 있어야 한다(`crates/orch-engine/src/manager/turn/events.rs`, 시험 `judge_paths_fail_closed_on_hosts_escapes_braces_search_patterns_and_bare_inputs`). 블록과 다른 점: authority가 `localhost`인 URI와 대문자 `FILE:`도 경로로 읽지 않고 턴을 끝낸다.
- 해야 할 동작: 한 번 엄격하게 해석한다. 문자열이 scheme(`^[A-Za-z][A-Za-z0-9+.-]*:`)으로 시작하면 대소문자를 가리지 않는 `file:`에 authority가 비었거나 `localhost`인 것만 받고, 퍼센트 인코딩을 푼 뒤 절대 경로여야 한다. 다른 scheme이나 꼴은 밖이다. 그다음 지금의 `contained()` 검사를 쓴다. 떼어 낼 접두어를 하나 더 늘리는 식으로는 고치지 않는다.
- 회귀 시험: `events` 표 시험 `file_uri_forms_outside_the_snapshot`은 `file://localhost/<밖>`, `file:/<밖>`, `FILE:///<밖>`, `file:///<root>/%2E%2E/x`가 밖이고 `file:///<root>/a.py`가 안인지 본다.
- 비교 시험: 없음. `manager/turn/events.rs`에는 비교 시험이 없다.
- 결정: 없음.

### P4b-10

**diff가 잘렸을 때 반드시 읽을 파일 목록에서 일부 파일이 빠진다.**

- 참조: `src/orch/judge.py:116-119`, `src/orch/judge.py:525-549`, `src/orch/judge.py:1155-1159`, `src/orch/sizing.py:77-114`
- 결함: 잘린 파일의 머리말 목록이 200개나 8,000바이트를 넘으면 '… 외 N개'로만 세어진 파일은 must_read가 아니다. 또 must_read는 의존성 목록 파일을 모두 빼는데, 그 목록에 `package.json`(scripts)과 `*.gemspec`(Ruby 코드)도 있다. 그래서 판정자가 읽지 않은 실행 코드가 있어도 PASS가 받아들여질 수 있다.
- Rust: 결함을 옮김(#88 줄). `crates/orch-engine/src/manager/blind.rs:176-190@a21dfdf`(must_read가 의존성 목록 파일을 뺀다), `crates/orch-engine/src/manager/diff_view.rs:233-251@a21dfdf`(목록이 차면 이름이 안 나온 파일은 `named_cut_paths`에 없다), `crates/orch-engine/src/manager/blind.rs:425-432@a21dfdf`. #87 줄은 아직 잘린 diff가 없다. `crates/orch-engine/src/manager/blind.rs:40-52@3a7645c`는 80,000바이트를 넘거나 바이너리 패치가 있는 diff를 판정하지 않고 돌려보낸다. 일부 고침(#111 병합): #111(커밋 `9cd4055`). 머리말 목록이 찬 뒤에 나온 파일, UTF-8이 아니거나 읽지 못한 경로처럼 이름을 댈 수 없는 잘린 텍스트 파일이 있으면 `DiffView.unverified_cut`을 켜고 PASS를 `Unverified`로 돌린다(`crates/orch-engine/src/manager/diff_view.rs`, `crates/orch-engine/src/manager/blind.rs`). 남은 것(`b4` 인수): must_read가 아직 의존성 목록 파일을 모두 뺀다(`crates/orch-engine/src/manager/blind.rs:178-190`). 블록과 다른 점: '검토하기에 너무 큼' 보류가 아니라 기존 DN-26 `Unverified` 보류를 쓴다.
- 해야 할 동작: must_read에서는 생성된 잠금 파일만 뺀다. 실행 가능한 내용이 있는 목록 파일(`package.json`, `*.gemspec`, `setup.py`, `build=`가 있는 `Cargo.toml`)은 잘렸으면 읽어야 한다. 크기 계산이 쓰는 `sizing::is_dependency_manifest`는 그대로 두고, `blind.rs`에 잠금 파일만 고르는 판정을 따로 둔다. 머리말 목록이 차서 이름이 안 나온 잘린 파일이 하나라도 있으면 PASS를 받지 않고 '검토하기에 너무 큼'으로 카드를 보류한다.
- 회귀 시험: `blind`의 `unnamed_cut_file_holds_the_card`(파일 300개짜리 diff에서 마지막 파일 이름이 안 나오면 PASS가 아니라 보류), `cut_package_json_is_must_read`.
- 비교 시험: 없음. 고칠 곳은 `manager/blind.rs`이고 비교 시험이 없다. `crates/orch-engine/tests/diff_view_parity.rs@a21dfdf`와 `crates/orch-engine/tests/sizing_parity.rs@a21dfdf`가 보는 diff 보기와 의존성 목록은 바꾸지 않는다.
- 결정: 없음.

### P4b-11

**관리 프로그램 자신의 git 설정 파일이 무결성 대조에 없다.**

- 참조: `src/orch/paths.py:146-148`, `src/orch/gitops.py:2320-2342`
- 결함: 관리 프로그램 git은 상태 폴더의 `gitconfig`를 `GIT_CONFIG_GLOBAL`로 쓴다. git은 이 파일을 보호된 설정으로 읽고, 보호된 설정에서만 따르는 명령 실행 키가 있다. 그런데 이 파일은 정본 무결성 기준값에 들어 있지 않다. 감사가 제안한 설정 세 가지는 7절을 본다.
- Rust: 결함을 옮김. `crates/orch-engine/src/gitops/runner.rs:259-261@3a7645c`(관리 프로그램 설정 파일이 `GIT_CONFIG_GLOBAL`), `crates/orch-engine/src/manager/runtime.rs:250@9486a9a`, `crates/orch-engine/src/gitops/canonical.rs:49-61@9486a9a`(대조 목록에 없다).
- 해야 할 동작: 관리 프로그램 gitconfig를 `integrity_baseline`에 넣고 그 안의 `include.*`를 거부한다. 아니면 `GIT_CONFIG_GLOBAL=/dev/null`로 두고 필요한 몇 키만 `-c`로 넘긴다(`manager/local.rs`는 이미 `/dev/null`을 쓴다). 기준값을 잡기 전에 파일을 써 둔다. fsck는 지금처럼 번들 fetch에만 둔다.
- 회귀 시험: `canonical`의 `integrity_reports_a_changed_manager_gitconfig`는 관리 프로그램 gitconfig를 바꾸면 `check_integrity`가 바뀌었다고 내는지 본다.
- 비교 시험: `crates/orch-engine/tests/canonical_parity.rs@9486a9a`(`integrity_baseline`과 `check_integrity`).
- 결정: 없음.

### P4b-12

**CLI 사본 따라가기가 PATH의 새 바이너리를 확인 없이 고정한다.**

- 참조: `src/orch/cliver.py:347-351`(폴더 주인·권한 확인은 있다), `src/orch/cliver.py:1300`(`follow_up`)
- 결함: 고정 폴더가 사용자 소유 0700인지는 본다. 그러나 PATH의 원본 바이너리는 확인하지 않고, `follow_up`은 `--version`과 `--help`만 보고 더 새 바이너리를 고정한다. 같은 사용자가 만든 감싸개가 더 새 버전인 척하면 자동으로 올라가 판정자에게 쓰인다. DESIGN §15는 같은 계정의 변조를 남은 위험으로 받아들였다.
- Rust: 아직 옮기지 않음(찾기와 자동 따라가기). 지금 있는 `crates/orch-engine/src/manager/pinned.rs:39-89@3a7645c`는 이미 있는 사본만 읽고 주인 uid, 0700 폴더, group·other 쓰기 금지, `nlink == 1`, sha256을 본다.
- 해야 할 동작(`follow_up`을 옮길 때): 네이티브 바이너리를 자동으로 올리기 전에 `codesign --verify --strict`와 공급자 Team ID를 요구한다. 서명이 없거나 npm으로 설치한 것(node 스크립트)은 자동으로 따라가지 않고 사람이 받아들일 때만 올린다. npm 설치에는 서명이 없으므로 서명 검사를 필수로 할 수는 없다.
- 회귀 시험(그 이식 때): `follow_up`의 `unsigned_newer_binary_asks`는 버전이 더 새 가짜 무서명 바이너리에 고정이 아니라 'ask'가 나오는지 본다.
- 비교 시험: 없음. 아직 옮기지 않았다. 옮기는 PR이 비교 시험을 두면 2절 6번을 따른다.
- 결정 대기: 서명 없는(npm) CLI 설치에서 자동 따라가기를 끌지. 권장은 끄는 것이다.

### P4b-13

**비밀값 가리기가 JWT, 주소 속 비밀번호, 한 번 더 감싼 JSON을 놓친다.**

- 참조: `src/orch/redact.py:76-158`(`PATTERNS`, 이름 칸 규칙은 `src/orch/redact.py:147-157`)
- 결함: 앞에 `Bearer`가 없는 JWT, `scheme://user:비밀번호@host` 꼴의 비밀번호, 한 번 더 문자열로 감싼 JSON 안의 `password`·`api_key`를 가리지 못한다. 이름 칸 규칙이 이름과 `:` 사이에 `["']?`만 허용해서 `\"` 꼴을 못 읽는다. 스트리밍 조각 문제는 이미 해결돼 있다(7절).
- Rust: 결함을 옮김. `crates/orch-engine/src/redact.rs:451-472@3a7645c`. Rust는 작업자 stdout 줄이나 stderr 전체에 걸리는 것이 있으면 턴을 `SensitiveOutput`으로 멈춘다(`crates/orch-engine/src/manager/turn/events.rs:222-224@3a7645c`, `crates/orch-engine/src/manager/turn.rs:278-280@3a7645c`). 일부 고침(#111 병합): #111(커밋 `6eca8a3`)이 `jwt`와 `url_password` 패턴을 더했다(`crates/orch-engine/src/redact.rs`). 남은 것(`b4` 인수): 이름 칸 규칙이 `\"`로 감싼 JSON을 읽게 하는 일. 블록과 다른 점: 주소 비밀번호는 무작위로 보일 때만 가린다. 또 가리기만 하는 등급을 두지 않아서, 새 두 패턴도 `redact::find`를 쓰는 모든 곳(비실행 검사의 `secret`, `SensitiveOutput` 멈춤)에 걸린다. 결정 대기의 권장과 다르다.
- 해야 할 동작: `jwt` 패턴(`eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}`, 원하면 디코드한 머리에 `alg`가 있는지까지)과 비밀번호 부분만 가리는 `url_userinfo`를 더한다. 이름과 구분자 둘레에 `\\*["']`를 받아서 감싼 JSON도 맞게 한다. 개인정보는 넣지 않는다.
- 회귀 시험: `redact`의 `masks_jwt_url_password_and_escaped_json`(놓친 세 경우)과 음성 사례(`eyJ`로 시작하는 낱말, 비밀번호 없는 주소).
- 비교 시험: `crates/orch-engine/tests/redact_parity.rs@3a7645c`(`redact`, `find`). #111는 새 두 패턴을 `redact_parity.rs`의 `GA-3`(주소 비밀번호)과 `GA-4`(JWT)로 적었다(`crates/orch-engine/tests/redact_parity.rs:162-173@8d167f0`).
- 결정 대기: 작업자 출력에서 JWT나 주소 비밀번호가 보이면 지금 규칙대로 시도를 멈출지, 가리기만 할지. 지금 규칙으로는 웹 프로젝트 테스트 픽스처의 JWT 때문에 시도가 멈출 수 있다. 권장은 새 두 패턴을 가리기만 하는 등급으로 두는 것이다. 개인정보(이메일, 전화번호) 가리기는 DESIGN §6.4 범위 밖이라 넣지 않기를 권한다.

### P4b-14

**Rust의 git 출력 읽기에 크기 상한이 없다.**

- 참조: `src/orch/adapters/base.py:379-386`(`UPGRADE_REQUIRED_RE`), `src/orch/proc.py:39`
- 결함: 참조의 업그레이드 문구 정규식은 되돌이가 커서 긴 stderr 줄에서 시간이 제곱으로 늘고, stderr 꼬리는 256 KB까지 둔다. 이 위험은 얼린 참조에만 있다. Rust에는 다른 틈이 있다. git 명령의 stdout과 stderr를 상한 없이 끝까지 읽으므로 큰 작업자 diff 하나를 통째로 메모리에 올린다.
- Rust: 정규식은 옮기지 않음(선형 `regex`, `crates/orch-harness/src/version.rs:100-107@3a7645c`, PORTING.md R7). 상한 없는 읽기는 옮김: `crates/orch-engine/src/gitops/runner.rs:508-526@3a7645c`. 턴 출력(`crates/orch-engine/src/manager/turn/process.rs:10-13@3a7645c`)과 로컬 트리(`crates/orch-engine/src/manager/local.rs:30@3a7645c`)에는 상한이 있다.
- 해야 할 동작: `Run`에 `max_stdout`을 둔다(기본값은 예를 들어 256 MiB, `diff_text`를 부르는 쪽은 필요한 한도를 준다). 넘으면 `GitNote`로 다룬다. stderr는 링 버퍼 꼬리만 둔다. 전체 출력이 필요한 호출(archive, bundle)은 큰 한도를 명시한다.
- 회귀 시험: `runner`의 `git_output_over_the_cap_is_a_note`는 한도보다 많이 찍는 명령이 '너무 큼' 메모를 돌려주고 메모리가 한도 안에 머무는지 본다.
- 비교 시험: 없음. `crates/orch-engine/tests/gitops_parity.rs@3a7645c`가 git 실행부를 돌리지만 한도에 닿는 출력은 내지 않는다.
- 결정: 없음.

### P4b-15

**사람 소켓에 요청 전체 시간 제한이 없어서 아주 느린 연결이 자리를 오래 잡는다.**

- 참조: `src/orch/human/server.py:497-516`, `src/orch/human/server.py:650-664`
- 결함: 시간 제한이 읽기 한 번마다(10초, DENY 상대는 1초) 걸려서, 같은 사용자 프로세스가 아주 천천히 보내는 연결이 메시지 상한에 닿을 때까지 자리 하나를 오래 잡는다. 자리 16개가 다 차면 `orch stop`은 정지 파일로 물러나는데(DESIGN §11.2), 그 파일은 재시작과 새 배치 전에만 읽으므로 도는 작업자가 바로 멈추지 않는다.
- Rust: 결함을 옮김. `crates/orch-engine/src/human/server.rs:56@3a7645c`, `crates/orch-engine/src/human/server.rs:573-598@3a7645c`(읽기마다 시간 제한), `crates/orch-engine/src/human/server.rs:634-641@3a7645c`(스트리밍 연결은 제한 없이 자리를 잡는다). 일부 고침(#111 병합): #111(커밋 `70dc3ea`, `946e035`). 요청 한 줄은 기다림까지 포함해 읽기 시한 안에 다 와야 하고, DENY 상대의 시한은 1초다(`crates/orch-engine/src/human/server.rs`, 시험 `a_trickled_line_is_cut_off_at_the_read_timeout`). 답을 읽지 않고 줄만 보내는 스트림 구독자는 끊는다. 남은 것(`b4` 인수): 스트리밍이 아닌 요청 몫으로 자리 남기기(스트리밍 구독자는 `MAX_CONNECTIONS - 2`까지)와 `stop_is_served_while_slots_trickle`.
- 해야 할 동작: 요청마다 전체 시간 제한을 둔다(첫 바이트부터 줄 끝까지 `read_timeout` 안, DENY 상대는 모두 합쳐 1초). 스트리밍이 아닌 요청 몫으로 자리를 둘 이상 남겨 `stop`과 `status`가 늘 들어오게 하고, 스트리밍 구독자는 `MAX_CONNECTIONS - 2`까지만 받는다. 이 한도는 TUI가 여는 창 수보다 커야 하므로 팀 B TUI의 `EngineLink`와 맞춘다.
- 회귀 시험: `server`의 `stop_is_served_while_slots_trickle`은 천천히 보내는 연결 16개(또는 스트림 14개와 느린 연결)를 연 뒤에도 `stop` 요청이 2초 안에 답을 받고, 느린 DENY 상대가 1초쯤 안에 닫히는지 본다.
- 비교 시험: 없음. 사람 소켓 서버에는 비교 시험이 없다.
- 결정: 없음.

### P4b-16

**pytest 검사 실행부가 리더를 거둔 뒤 프로세스 그룹을 죽인다.**

- 참조: `src/orch/proc.py:486-531`(`terminate`)
- 결함: `poll()`이 리더를 이미 거둔 뒤에도 남은 그룹에 `killpg`를 보낸다. 그룹이 오래전에 비었다면 그 번호가 다른 그룹에 다시 쓰였을 수 있다.
- Rust: 작업자·판정자 턴은 이미 맞음(`crates/orch-engine/src/manager/turn/process.rs:77-93@3a7645c`, `waitid(WNOWAIT)`). 로컬 pytest 검사 실행부는 결함을 옮김. `crates/orch-engine/src/manager/local.rs:328-341@3a7645c`(같은 내용이 `crates/orch-engine/src/manager/local.rs:334-347@9486a9a`)는 `try_wait()`로 거둔 뒤 `killpg(SIGKILL)`을 보낸다. 틈은 좁다. 일부 고침(#101 병합): #101(커밋 `09e8f06`)의 `waitid(WNOWAIT)` 도우미로 종료를 보고(`crates/orch-engine/src/manager/local.rs:299-314`) 리더를 거두기 전에 `killpg`를 보낸다(`crates/orch-engine/src/manager/local.rs:433-449`). 남은 것(`b4` 인수): 도우미를 `turn::process::sys::exited`와 공유하는 정리 및 전용 회귀 시험(`check_runner_kills_group_before_reaping`).
- 해야 할 동작: `local.rs`의 `execute()`에서 WNOWAIT 도우미로 종료를 알아내고(`turn::process::sys::exited`를 공유 모듈로 옮긴다), 리더를 거두기 전에 `killpg`를 보낸 뒤 `wait()`한다. 거둔 뒤에는 그룹이 있는지만 본다.
- 회귀 시험: `local`의 `check_runner_kills_group_before_reaping`은 리더보다 오래 사는 자식을 둔 pytest에서 `execute`가 끝나면 그룹이 없고, `killpg` 전까지 리더가 좀비로 남아 있었는지(시험 고리 안에서 `waitid WNOWAIT`로) 본다. 아니면 `local.rs`가 공유 도우미를 쓰는지 보는 구조 시험을 둔다.
- 비교 시험: 없음. `manager/local.rs`에는 비교 시험이 없다.
- 결정: 없음.

### P4b-17

**터미널은 있는데 앞쪽 프로세스 그룹을 모르면 조작 권한을 준다.**

- 참조: `src/orch/peercheck.py:256`, `src/orch/peercheck.py:688-689`
- 결함: `tpgid <= 0`을 None으로 바꾸고, None이면 앞쪽 그룹 검사를 건너뛴다. 그래서 tty가 있고 앞쪽 그룹을 모르는 상대가 OPERATE를 받는다. DESIGN은 상대 검사를 자물쇠가 아니라 속도를 늦추는 장치로 본다.
- Rust: 결함을 옮김. `crates/orch-engine/src/peercheck.rs:250@3a7645c`, `crates/orch-engine/src/peercheck.rs:688-698@3a7645c`. 고침(#111 병합, 코드·시험 반영): #111(커밋 `516555a`). 전경 확인이 켜져 있고 tty는 있는데 tpgid를 모르면 READONLY `terminal_foreground_unknown:pgid=N`이다(`crates/orch-engine/src/peercheck.rs:724-736`, 시험 `a_terminal_with_an_unknown_foreground_group_is_read_only`, `peercheck_parity.rs` `GA-6`). 남은 기록: 맥 TUI 실기기 확인 메모.
- 해야 할 동작: tty가 있고 tpgid가 None이면 READONLY 이유 `terminal_foreground_unknown`을 더한다. 실제 터미널에서 ps가 tpgid를 0으로 내면 조작 권한을 잃을 수 있으므로, 넣기 전에 맥에서 TUI로 확인한다.
- 회귀 시험: `peercheck`의 `unknown_foreground_is_readonly`는 `ProcRow { tty: Some(..), tpgid: None }`이 READONLY인지 본다.
- 비교 시험: `crates/orch-engine/tests/peercheck_parity.rs@3a7645c`(`parse_ps`, `check_human_peer`). #111는 이 차이를 `peercheck_parity.rs`의 `GA-6`으로 적었다(`crates/orch-engine/tests/peercheck_parity.rs:86-89@8d167f0`).
- 결정: 없음.

### P4b-18

**설정 TOML이 일부 칸에서 `nan`과 `inf`를 받는다.**

- 참조: `src/orch/control/schema.py:151-162`, `src/orch/control/schema.py:276`, `src/orch/control/schema.py:691-694`
- 결함: `<= 0`과 `< 0` 꼴 검사는 NaN에서 거짓이라 `hosts.toml`의 `memory_gib_hint`와 `usd_per_hour`가 NaN을 받는다. `inf`는 `transfer_time_to_gib_per_min`과 `cost_usd_thresholds`에서 받는다. 소유자가 쓰는 파일이라 오타 위험이지만, 용량 계산에 NaN이 들어가면 한도가 조용히 꺼진다.
- Rust: `policy.toml` 몫은 고침(#171, `crates/orch-engine/src/policy/schema.rs`의 `read_toml`). `aliases.toml`·`routes.toml`도 같은 선행 검사를 쓴다(#172). 참조도 그 두 파일의 `nan`·`inf`는 형 오류로 거부했으므로 고친 결함은 없고, 문제 종류만 `non_finite`로 바뀐다(비교 시험 `GA-1`). `hosts.toml` 몫도 고침(#173, `crates/orch-engine/src/policy/hosts.rs`의 `parse_hosts`가 같은 선행 검사를 쓴다).
- 해야 할 동작: R8의 `toml::Table` 선행 검사에서, 형 디코드 전에 트리 어디에 있든 유한하지 않은 float를 자기 문제 코드로 거부한다.
- 회귀 시험: `policy::schema::tests::non_finite_floats_are_refused`는 `parse_policy`와 `parse_hosts`에 `nan`, `inf`를 넣으면 `non_finite` 문제이고 그 키를 읽지 않는지 본다.
- 비교 시험: `crates/orch-engine/tests/policy_parity.rs`의 `GA-1`.
- 결정: 없음.

## 6. 병합 큐 (P3)

병합 큐의 순수 기계(`crates/orch-mergeq`)와 모델(`crates/orch-mergeq-model`)은 `main`에 있고 진행 중인 어느 브랜치도 바꾸지 않았다. 엔진 실행부(`manager/commit.rs`)는 #77부터 쌓인 브랜치에만 있다. 이 절의 수정은 #94 뒤 `b4`가 맡는다(소유자 결정).

### P3-A1

**복구 중 git 오류(128)를 '조상 아님'으로 읽어 이미 `main`에 들어간 카드를 다시 대기열로 보낸다.**

- 참조: `src/orch/mergeq.py:1168-1170`(`_is_ancestor`, `ok=(0, 1, 128)`), `src/orch/mergeq.py:1207-1212`(`_settle`), 순수 기계 문서 `crates/orch-mergeq/src/lib.rs:113`('an error counts as no')
- 결함: `merge-base --is-ancestor`의 1(조상 아님)과 128(오류)을 가르지 않는다. 병합 교체 직후 관리 프로그램이 죽고, 복구할 때 저장소 객체가 망가져 128이 나면 `main`에 이미 들어간 COMMITTING 카드를 다시 대기열로 보낸다. 같은 커밋이 두 번 들어가거나 카드를 잃지는 않지만, 이벤트에 카드 커밋 대신 사람의 `main` 커밋이 남거나(DN-35 `close_in_main`) 이미 들어간 일을 새 시도가 다시 할 수 있다. 일어날 확률은 아주 낮다.
- Rust: 결함을 옮김. `crates/orch-engine/src/manager/commit.rs:343-357@01bd19e`(같은 내용이 `crates/orch-engine/src/manager/commit.rs:351-365@a21dfdf`). 순수 기계는 이 행을 지킬 수 있다. `WaitAncestor`에 `GitFailed`가 오면 `Unsettled`다(`crates/orch-mergeq/src/lib.rs:403`). Rust는 COMMITTING 행 하나라도 Skipped면 큐를 멈추므로(`crates/orch-engine/src/manager/merging.rs:115-117@01bd19e`), `main`이 그 행을 지나 움직이는 길은 바깥 커밋뿐이다.
- 해야 할 동작: `Observation`과 `Ancestor` 타입은 그대로 두고 엔진 실행부의 `IsAncestor` 갈래만 바꾼다. (1) 먼저 `cat-file -e <older>`를 엄격하게 돌린다. 1과 128을 모두 거짓으로 바꾸는 지금의 `has_object`는 쓰지 않는다. 객체가 없으면 조상일 수 없으므로 `Ancestor(false)`다. (2) 객체가 있으면 is-ancestor의 0은 참, 1은 거짓, 그 밖(128)은 `Observation::GitFailed`로 보낸다. 그러면 Settle이 `Unsettled`를 내고 행은 COMMITTING으로 남는다. (3) `cas_error`처럼 git 오류를 들고 있다가 `Next::Unsettled`가 `Invalid("unsettled merge")`가 아니라 stderr 꼬리가 담긴 `CommitError::Git`이 되게 하고, 무결성 이벤트를 한 번 낸다. (4) `crates/orch-mergeq/src/lib.rs:113-114` 문서를 고친다. 원하면 엔진과 모델이 함께 부르는 순수 도우미(예: `ancestor_observation(older_present, exit_code)`)를 `orch-mergeq`에 더한다. 감사 방식대로 '128은 무조건 GitFailed'만 하면 git gc로 후보가 사라진 경우(`crates/orch-engine/src/manager/commit.rs:344@01bd19e`의 주석이 이것을 예상한다) 행이 영영 COMMITTING으로 남고, 정리 오류가 `dispatch_merges`를 멈추므로 그 저장소의 큐가 막힌다. 객체 확인이 이 수정을 안전하게 만든다.
- 회귀 시험(엔진): `settle_keeps_committing_on_a_git_error`는 교체 뒤 죽은 픽스처에서 `main`에 커밋 하나를 더하고 그 새 객체를 망가뜨린 뒤(후보 객체는 그대로 있다) `settle()`이 `Err`이고 행은 `committing`, 카드는 `merging`인지 본다. 지금은 `Ok(Rebuild)`에 행과 카드가 모두 `queued`다. `settle_rebuilds_when_the_candidate_is_gone`은 후보 객체를 지우면 지금처럼 Rebuild인지 본다. 모델에서는 `Bug::GitErrorIsAnswer`가 잡혀야 한다(P3-C2).
- 비교 시험: 없음. 고칠 곳(`manager/commit.rs`의 `drive()`)에는 비교 시험이 없다. `crates/orch-mergeq/tests/python_parity.rs`는 Settle 기계를 돌리지만 `GitFailed`를 보내지 않으므로 그대로 통과해야 한다.
- 결정 대기: 여기서 Rust가 얼린 참조와 다르게 가도 되는지(참조는 다시 대기열로 보낸다). 권장은 다르게 가는 것이고, 결정 기록과 이 파일에 남긴다. 누가 할지는 이미 정해졌다(#94 뒤 `b4`).

### P3-A2

**복구 중 `main`을 읽지 못해도 'main 없음'으로 보고 다시 대기열로 보낸다.**

- 참조: `src/orch/gitops.py:1491-1493`(`ref_value`, `ok=(0, 1, 128)`), `src/orch/mergeq.py:1210-1212`, `crates/orch-mergeq/src/lib.rs:396`
- 결함: `rev-parse --verify --quiet`의 128(저장소를 못 읽음, 객체 폴더를 못 읽음)도 None이 되어 Settle에 `Main(None)`으로 가고, `RecoveredRebuild { main_missing: true }`로 다시 대기열에 들어간다. 진짜로 ref가 없거나 loose ref가 깨진 경우는 1이다.
- Rust: 결함을 옮김. `crates/orch-engine/src/gitops/canonical.rs:499-508@01bd19e`, 실행부 `crates/orch-engine/src/manager/commit.rs:327-329@01bd19e`.
- 해야 할 동작: 다른 호출자가 None에 기대므로 `ref_value`는 그대로 둔다. `drive()`에서 두 기계 모두 엄격한 읽기를 쓴다. 0은 `Main(Some)`, 1은 지금처럼 `Main(None)`(Python 비교 시나리오 `recover_main_missing`과 맞춘다), 그 밖은 `Observation::GitFailed`다. Settle은 이미 이것을 `Unsettled`로 바꾸고, Commit에서는 COMMITTING 기록 전의 오류라 해가 없다. P3-A1과 같은 PR로 낸다. 모든 `Main(None)`을 `Unsettled`로 만들지는 않는다. 그러면 `recover_main_missing`이 깨지고 참조와 필요 이상으로 멀어진다.
- 회귀 시험(엔진): `settle_keeps_committing_when_the_repo_is_unreadable`는 교체 뒤 죽은 픽스처에서 정본 폴더를 옆으로 옮기고 `settle()`을 부른 뒤 되돌렸을 때, `Err`이고 행이 `committing`인지 본다. 지금은 `Ok(Rebuild)`에 행과 카드가 모두 `queued`다.
- 비교 시험: 없음. P3-A1과 같은 까닭이다. `crates/orch-mergeq/tests/python_parity.rs`의 `recover_main_missing`은 그대로 통과해야 한다.
- 결정 대기: '`main`이 진짜로 없음(1)은 다시 만들기'를 참조처럼 둘지, `main`이 없으면 늘 복구를 멈출지. 권장은 참조처럼 두는 것이다. 기존 비교 시험도 그대로 통과한다.

### P3-B1

**잠금 단계에서 'git 실패' 관찰을 오류 없이 받는다.**

- 위치: `crates/orch-mergeq/src/lib.rs:305-306`(Commit), `crates/orch-mergeq/src/lib.rs:402-403`(Settle)
- 결함: `(_, Observation::GitFailed) => Step::unsettled()` 갈래가 모든 단계를 받는다. 그래서 git 요청이 아닌 `TakeLock`의 답을 기다리는 `WaitLock`에서도 `GitFailed`를 받는다. 지금은 해가 없다. 엔진은 Busy가 아닌 잠금 오류를 `CommitError::Lock`으로 바꾸고(`crates/orch-engine/src/manager/commit.rs:153-159@01bd19e`), git 오류는 `?`로 먼저 빠져나가서 `GitFailed`를 보내지 않는다. 모델과 비교 시험도 `WaitLock`에서는 보내지 않는다.
- Rust: `main`의 순수 기계에 있다. 엔진은 이 갈래에 닿지 않는다.
- 해야 할 동작: `GitFailed`는 git 요청의 답으로만 받는다. Commit은 `(ReadMain | ReadMainAfterFailure, GitFailed) => unsettled`, Settle은 `(ReadMain | WaitAncestor { .. }, GitFailed) => unsettled`다. `WaitLock`에서 `GitFailed`가 오면 단계 이름 `"WaitLock"`이 붙은 `Err(Unexpected)`다. 기존 사례 `commit_outcomes`의 `vec![LockTaken, GitFailed]`(`crates/orch-mergeq/src/lib.rs:570`)는 `ReadMain` 단계의 답이라 그대로 맞다.
- 회귀 시험: `commit_refuses_git_failed_for_the_lock`와 `settle_refuses_git_failed_for_the_lock`는 `start()` 바로 뒤의 `observe(GitFailed)`가 단계 `"WaitLock"`의 `Err`인지 본다. 둘 다 지금 실패한다.
- 비교 시험: 없음. `crates/orch-mergeq/tests/python_parity.rs`가 이 기계를 돌리지만 `WaitLock`에서 `GitFailed`를 보내지 않는다.
- 결정: 없음.

### P3-B2

**후보와 기존 `main`이 같은 값으로 들어오면 `main`이 그대로인데도 병합 완료로 기록한다.**

- 위치: `crates/orch-mergeq/src/lib.rs:296`, `crates/orch-mergeq/src/lib.rs:387`. 참조 구현은 같은 입력을 앞에서 막는다(`src/orch/mergeq.py:1097-1098`).
- 결함: `Commit::start("x", "x")` 뒤에 `LockTaken`과 `Main(Some("x"))`이 오면 COMMITTING을 쓰고 x에서 x로 가는 CAS를 묻는다. `Cas(Swapped)`가 오면 `Merged { commit: x, main_old: x }`다. 교체가 실패해 다시 읽은 값이 x여도 후보를 먼저 보므로 GitError가 아니라 Merged다. `Settle::start(Some(x), Some(x), true)`도 `Main(Some(x))`에서 Retry가 아니라 복구된 Merged를 낸다. 엔진에서는 지금 생기지 않는다. `commit_merge`가 `check_parent`를 넘기고 `drive()`가 `rev_parse(commit^) != expected`를 거부한다(`crates/orch-engine/src/manager/commit.rs:315-321@01bd19e`). 빈 후보는 DN-35 `close_in_main`이 따로 다룬다.
- Rust: `main`의 순수 기계에 있다. 엔진은 앞에서 막는다.
- 해야 할 동작: 서명은 바꾸지 않는다. `Commit::start`에서 `candidate == expected_old`면 단계를 Finished로 두고 `Step::unsettled()`를 돌려준다(엔진은 이미 이것을 오류로 바꾼다). `Settle::start`에서는 그 경우를 후보 없음으로 본다. 그러면 기존 규칙대로 Retry나 Rebuild만 나온다. `start()`가 `Result`를 돌려주게 바꾸면 `crates/orch-engine/src/manager/commit.rs:376@01bd19e`, 모델(`crates/orch-mergeq-model/src/lib.rs:277`), 비교 시험이 깨지고 얻는 것이 없다.
- 회귀 시험: `commit_rejects_a_candidate_equal_to_main_old`(`start("x", "x")`의 첫 단계가 `Next::Unsettled`), `settle_never_merges_a_candidate_equal_to_main_old`(`Main(Some("x"))`에서 Retry). 둘 다 지금 실패한다.
- 비교 시험: 없음. `crates/orch-mergeq/tests/python_parity.rs`는 서로 다른 후보와 `main_old`만 쓰고, 참조는 같은 값을 앞에서 막는다.
- 결정: 없음.

### P3-C1

**병합 기록을 쓸 때 '바로 전 상태가 이것일 때만 바꾼다'는 확인이 없다.**

- 참조: `src/orch/mergeq.py:950-951`, `src/orch/mergeq.py:973-974`
- 결함: `set_merge_status`가 예전 상태를 보지 않고 `WHERE id = ?`로만 쓴다. 실행부의 Committing과 Merged 기록은 조건 없이 쓰고(Merged는 카드도 `expect` 없이 쓴다), 다시 대기열로 보낼 때는 카드에 `expect=['merging']`을 주지만 돌아온 bool을 버린다. 그래서 행은 `queued`가 됐는데 카드는 다른 상태에 남을 수 있다. 지금은 카드와 병합 행을 쓰는 쪽이 엔진 스레드의 `manager/` 하나뿐이라 문제가 없다. 참조도 똑같으므로 회귀가 아니다.
- Rust: 참조와 같게 옮김. `crates/orch-store/src/work.rs:1310-1342@01bd19e`, `crates/orch-engine/src/manager/commit.rs:212-213@01bd19e`, `crates/orch-engine/src/manager/commit.rs:241-247@01bd19e`, `crates/orch-engine/src/manager/commit.rs:270-279@01bd19e`.
- 해야 할 동작: `Record` 모양은 바꾸지 않고 실행부에서 막는다. `orch-store`에 적용했는지를 돌려주는 `set_merge_status_if(tx, id, expect_status, expect_candidate, m)`를 더한다. Committing은 `queued`를 기대한다. Commit의 Requeued 가운데 MainMoved는 `queued`를, CasLost와 GitError는 같은 후보의 `committing`을 기대한다. Commit의 Merged는 같은 후보의 `committing`을, Settle의 모든 기록은 행의 `candidate_sha`인 `committing`을 기대한다. 0행이면 트랜잭션 안에서 `CommitError::Invalid("merge row moved")`를 돌려 이벤트까지 아무것도 쓰지 않는다. 다시 대기열로 보낼 때 버리던 카드 결과도 같은 오류로 바꾼다. MERGED의 카드 쓰기는 일부러 조건 없이 둔다. `main`에 들어간 변경은 그사이 카드가 취소됐어도 병합된 것이다(참조와 같다).
- 회귀 시험: `commit.rs`의 `merged_step_refuses_a_moved_row`는 COMMITTING 기록 뒤(임시 트리거나 단계별 drive로) 행을 직접 `failed`로 바꾸면 Merged와 Requeued 단계가 `Err`이고, 행은 `failed`로 남고, `merged` 이벤트가 없는지 본다. 지금은 덮어쓴다.
- 비교 시험: 없음. `crates/orch-store/tests/work_parity.rs@01bd19e`가 보는 `set_merge_status`는 그대로 두고 새 함수를 더한다. 실행부(`manager/commit.rs`)에는 비교 시험이 없다.
- 결정: 없음. 엔진 스레드 밖에서 병합 행이나 카드를 쓰는 동작(예: 참조의 목표 취소, `src/orch/manager/ops.py:397-410`)을 옮기기 전에 넣는다.

### P3-C2

**병합 큐 모델이 '교체 실패', 'git 오류', '복구 도중 죽음'을 탐색하지 않는다.**

- 위치: `crates/orch-mergeq-model/src/lib.rs:216-333`(동작), `crates/orch-mergeq-model/src/lib.rs:314-319`(Cas는 Swapped와 Lost만), `crates/orch-mergeq-model/src/lib.rs:410-422`(Settle 관찰자는 잠금, `Main(Some)`, `Ancestor(bool)`만)
- 결함: 모델은 `CasResult::Failed`, `Main(None)`, `GitFailed`, 복구 한 번 안에서 행 사이의 죽음, 사실처럼 답한 git 오류를 만들지 않는다. 그래서 P3-A1이나 P3-A2 같은 실수를 잡지 못한다.
- Rust: `main`의 모델 크레이트에 있다. 진행 중인 브랜치에서 바뀌지 않았다.
- 해야 할 동작: `CasFailed { wrote }`(update-ref가 실패했는데 `main`을 옮겼을 수도 있는 경우, 기계를 거쳐 다시 읽는다), `RecoverGitFault { at_read }`, `RecoverThenCrash`, 오류 예산 하나, 증인 다섯, 엔진의 지금 128 해석을 흉내 내는 `Bug::GitErrorIsAnswer`를 더한다. 확인 단계에서 만든 시험판(저장소에 넣지 않았다)은 0.3초 안에 끝났고, 모든 증인에 닿았으며, `GitFailed`에서 위반이 없었다. 모델을 엔진의 실제 해석에 묶으려면 둘 다 P3-A1의 순수 도우미를 부르게 한다. 그러면 도우미가 '오류 = 아님'인 동안 모델이 먼저 실패한다. 기존 시험 `skipped_recovery_alone_needs_the_ancestor_check`(`crates/orch-mergeq-model/src/lib.rs:592`)는 행이 COMMITTING으로 남는 이유로 `LockTake`뿐 아니라 `RecoverGitFault`도 받아야 한다.
- 회귀 시험: `protocol_holds_and_every_witness_is_reached`(`ALL_WITNESSES`가 12비트)와, `(Bug::GitErrorIsAnswer, INV_RECORDED)`를 더한 `each_reinjected_bug_is_caught`. 시험판에서는 둘 다 0.3초 안에 끝났다.
- 비교 시험: 없음. 모델은 Rust에만 있다.
- 결정: 없음.

## 7. 반박됐거나 이미 처리된 것

다시 보고하지 않도록 한 줄씩 남긴다.

- **P4-1c** git 설정 파일을 대조하지 않는다는 지적은 틀렸다. `config`와 `config.worktree`를 sha256으로 대조하고(`src/orch/gitops.py:2320-2322`, `crates/orch-engine/src/gitops/canonical.rs:49-51@9486a9a`), 전역·시스템 설정은 관리 프로그램 git에 들어오지 않는다(`src/orch/gitops.py:579-589`).
- **P4-1a의 고정 ref** 수락 테스트 고정 ref는 OID를 따로 둘 필요가 없다. DB에 적은 파일 해시로 다시 확인한다(`src/orch/acceptance.py:161-182`, `crates/orch-engine/src/acceptance/pin.rs:239@9486a9a`).
- **P4-4a의 UTF-32 절반** BOM 없는 UTF-32는 expat이 읽지 못해 이미 거부된다.
- **P4b-02의 사용자 `PYTHONPATH` 절반** Rust 검사는 환경을 비우고 돈다(P4b-02 블록).
- **P4b-03의 `setup.py`와 `package.json` `scripts`** 테스트 실행이 불러오지 않으므로 테스트 설정 목록에 넣을 것이 아니다. `scripts`의 설치 고리는 P4b-03 블록에서 따로 다룬다.
- **P4b-05의 Python 쪽** 키워드 인자로 부른 `import_module`, `getattr(sys, "modules")`, `vars(sys)`, `os.environb`, 홀로 쓴 `\r`은 참조가 이미 잡는다(`src/orch/checks/static.py:399`, `src/orch/checks/static.py:1308-1311`). 문자열을 이어 붙여 이름을 만드는 꼴은 원리상 다 막을 수 없으므로 판정자 몫으로 둔다.
- **P4b-11의 제안 세 가지** `core.alternateRefsCommand=`, `uploadpack.packObjectsHook=`, 전역 `transfer.fsckObjects=true`는 효과가 없거나 해롭다. 로컬 전송은 `-c`를 receive-pack·upload-pack에 넘기지 않고, git은 빈 값을 명령으로 읽으며, 전역 fsck는 오래된 원본 저장소의 fetch를 거부한다. fsck는 이미 번들 fetch에 있다(`src/orch/gitops.py:2295-2299`, `crates/orch-engine/src/gitops/canonical.rs:1364-1370@3a7645c`). 남은 틈은 P4b-11 블록이다.
- **P4b-12의 주인 확인** 이미 있다(`src/orch/cliver.py:347-351`, `crates/orch-engine/src/manager/pinned.rs:52-57@3a7645c`). 서명 검사를 필수로 할 수는 없다(npm 설치에는 서명이 없다).
- **P4b-13의 스트리밍 버퍼** 필요 없다. 참조는 텍스트 조각을 합친 뒤 가리고(`src/orch/attempt.py:743-779`), Rust는 줄 전체와 stderr 전체를 보고 걸리면 멈춘다. 개인정보 가리기는 설계 범위 밖이다.
- **P4b-14의 정규식 되돌이 폭주** Rust에는 옮겨지지 않는다. 선형 `regex`를 쓴다(PORTING.md R7).
- **P4b-15의 경로 열기** 소켓 경로 검사와 살펴본 Rust 읽기 몇 곳은 이미 `O_NONBLOCK|O_NOFOLLOW`와 일반 파일 확인을 쓴다. FIFO 쪽은 표본만 봤다.
- **P4b-16의 작업자·판정자 턴** 이미 `waitid(WNOWAIT)`를 쓴다(`crates/orch-engine/src/manager/turn/process.rs:77-93@3a7645c`). Codex 어댑터도 `waitid`를 쓴다(`crates/orch-adapter-codex/src/run.rs:328@d2e9883`).
- **P4b-19** 관리 프로그램을 상태를 가진 actor로 나누자는 제안. PORTING.md R1·R3가 이미 하위 시스템과 타입 있는 메시지로 계획했고, 코드도 DB를 쓰는 루프 하나와 타입 있는 결과로 가고 있다. 상태를 가진 actor는 DESIGN §2.2의 단일 쓰기 규칙이 피한 스레드 경쟁을 되살리고, 지금 크게 뜯으면 진행 중인 엔진 PR과 모두 부딪힌다.
- **P4b-20** 이 목록을 둘 자리와 비교 시험의 예외 장치. 이 파일과 [2절](#2-참조와-다르게-고칠-때)이 답이고, 예외 장치 코드는 `b4`의 첫 PR이 넣는다.
