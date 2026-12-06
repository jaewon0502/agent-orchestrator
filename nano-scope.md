# nano-scope: agent-orchestrator

## target
사용자가 목표 하나를 넣으면 지휘관 AI 세션과 여러 회사의 코딩 에이전트 CLI가 사람 개입 없이 계획·구현·교차검증·병합까지 끝낸다. 모델·구독이 바뀌거나 한도가 차도 자동으로 다른 경로로 넘어가고, 동시 실행 폭은 맥과 원격 VM의 실측 여유와 제공사 신호로만 정한다.

## smallest-runnable
DESIGN.md §14 P1a: 예제 저장소에서 수동 작업 카드 5개가 수락 테스트 전용 ref 고정, claude 작업자, 비실행 안전 검사 + R2 결정적 검사(원격 VM 1대의 컨테이너, 없으면 맥 Docker), R0 도구 잠금 상태의 agy(Google)로 받는 다른 회사 판정 1회, 직렬 병합 큐(수락 테스트+구현 원자적 병합)를 거쳐 사람 없이 로컬 main에 병합된다. 가짜 측정값으로 메모리 입장 심사와 덜어내기가 동작하고, 설정에 고정 동시 개수가 없다. P1a 안에서 `orch stop`/`resume`, `unhold`, `policy apply`까지 자립한다.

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

## declared deviation
지휘관(P1b)과 한도·원격 실행(P1c)은 P1a 다음 단계로 둔다. v1의 P1 하나를 셋으로 나눈 것이다.

v3(2026-12-04, 사용자 답): 구독이 Claude Ultra와 Gemini Pro라서 Antigravity CLI(agy) 어댑터를 P5에서 P0로 당기고, Codex를 P1 주 경로에서 뺐다. 용량은 원격 VM으로 늘린다. 같은 날 사용자가 agy는 원격 VM에서도 구독 로그인으로 쓰고 Codex는 꺼 두기로 정했다.

v4(2026-12-05, 교차 검토·보완): 수락 테스트 단독 main 병합과 자동 되돌림 충돌을 전용 ref + 원자적 병합으로 해결하고, 원격 VM의 Tailscale·사설망 송신 차단, R0 판정자 도구 잠금, Touch ID 키체인 서명을 더하고, §8.1 검사 순서와 맥 H 메모리 공식을 고쳤다. 플래그는 2026-12-05 기준 CLI 도움말(`claude 2.1.336`, `agy 1.5.24`)에 맞췄고, §19 경로·설정 스키마·CLI 명세와 P1a 자립성을 채웠다. 같은 날 사용자 제안으로 사람이 치는 명령을 `orch`(홈 화면)와 `orch stop` 둘로 줄이고 나머지는 홈 화면이 부르는 내부 명령으로 돌렸다(§18.1).

P0 원격 VM 준비 범위(2026-12-05, 검토 결과): DESIGN §19.4 3항은 원격 VM 1대 준비를 P0로 잡았지만, P0 스크립트(`scripts/provision-remote-vm.sh`)는 `orch-metrics` 계정과 24시간 기록 유닛만 만든다. 3항의 1~5(패키지·rootless docker·고정 버전 CLI, AppArmor bwrap 프로필, orch-w/agy-w 계정과 SSH 강화, orch-agent-ctl과 sudoers, 망 격리 확인)는 P1c로 옮긴다. 그때까지 수동 시험 `manual-linux-agy-token-location`, `manual-linux-r2-token-mount`와 24시간 기록의 작업자별 cgroup 부분은 agy-w 계정, rootless docker, `orch-*.service` 이름의 systemd-run 작업자 유닛을 손으로 만들어야 돌릴 수 있다.
