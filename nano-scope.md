# nano-scope: agent-orchestrator

## target
사용자가 목표 하나를 넣으면 지휘관 AI 세션과 여러 회사의 코딩 에이전트 CLI가 사람 개입 없이 계획·구현·교차검증·병합까지 끝낸다. 모델·구독이 바뀌거나 한도가 차도 자동으로 다른 경로로 넘어가고, 동시 실행 폭은 맥과 원격 VM의 실측 여유와 제공사 신호로만 정한다.

## smallest-runnable
DESIGN.md §14 P1a: 예제 저장소에서 수동 작업 카드 5개가 claude 작업자, R2 결정적 검사(원격 VM 1대의 컨테이너, 없으면 맥 Docker), agy(Google)로 받는 다른 회사 판정 1회, 직렬 병합 큐를 거쳐 사람 없이 main에 병합된다. 가짜 측정값으로 메모리 입장 심사와 덜어내기가 동작하고, 설정에 고정 동시 개수가 없다.

## verify-command
./verify.sh

## out-of-scope
- 웹 대시보드 (P5까지 `orch top`, `orch watch`, macOS 알림만)
- LiteLLM 게이트웨이·API 경로·녹화 재생 (P3 이후)
- microVM, OpenCode·Gemini CLI(API 키 전용) 어댑터 (P5)
- Codex 어댑터: 사용자 결정으로 꺼 둔다(2026-12-04). 나중에 ChatGPT 로그인이나 OpenAI API 키를 등록하면 그때 켠다
- 자동 지출 상한 (사용자 결정: 직접 정지)
- 관리 프로그램이 VM을 만들거나 켜고 끄는 일 (사용자가 managed로 지정한 경우만)

## declared deviation
지휘관(P1b)과 한도·원격 실행(P1c)은 P1a 다음 단계로 둔다. v1의 P1 하나를 셋으로 나눈 것이다.

v3(2026-12-04, 사용자 답): 구독이 Claude Ultra와 Gemini Pro라서 Antigravity CLI(agy) 어댑터를 P5에서 P0로 당기고, Codex를 P1 주 경로에서 뺐다. 용량은 원격 VM으로 늘린다. 같은 날 사용자가 agy는 원격 VM에서도 구독 로그인으로 쓰고 Codex는 꺼 두기로 정했다.
