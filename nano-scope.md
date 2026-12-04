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

## declared deviation
지휘관(P1b)과 한도·원격 실행(P1c)은 P1a 다음 단계로 둔다. v1의 P1 하나를 셋으로 나눈 것이다.

v3(2026-12-04, 사용자 답): 구독이 Claude Ultra와 Gemini Pro라서 Antigravity CLI(agy) 어댑터를 P5에서 P0로 당기고, Codex를 P1 주 경로에서 뺐다. 용량은 원격 VM으로 늘린다. 같은 날 사용자가 agy는 원격 VM에서도 구독 로그인으로 쓰고 Codex는 꺼 두기로 정했다.

v4(2026-12-05, 교차 검토·보완): 수락 테스트 단독 main 병합과 자동 되돌림 충돌을 전용 ref + 원자적 병합으로 해결하고, 원격 VM의 Tailscale·사설망 송신 차단, R0 판정자 도구 잠금, Touch ID 키체인 서명을 더하고, §8.1 검사 순서와 맥 H 메모리 공식을 고쳤다. 플래그는 2026-12-05 기준 CLI 도움말(`claude 2.1.336`, `agy 1.5.24`)에 맞췄고, §19 경로·설정 스키마·CLI 명세와 P1a 자립성을 채웠다. 같은 날 사용자 제안으로 사람이 치는 명령을 `orch`(홈 화면)와 `orch stop` 둘로 줄이고 나머지는 홈 화면이 부르는 내부 명령으로 돌렸다(§18.1).
