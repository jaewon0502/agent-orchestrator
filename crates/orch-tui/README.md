# 매듭 · orch-tui

여러 에이전트가 진행하는 카드, 지금 필요한 결정, 병목을 한 화면에서 확인하는 Ratatui 위젯입니다. 저장소 루트에서 실행합니다.

```sh
cargo run --locked -p orch-tui --example maedeup
```

첫 화면에서 **Enter**를 누르면 홈이 열립니다. 기본값은 가상 프로젝트 `teamcal`의 시연입니다. 결정을 승인하거나 작업을 멈춰도 화면 안의 예시 데이터만 바뀝니다. 실제 엔진이나 유료 CLI를 실행하지 않습니다.

## 키보드

| 키 | 동작 |
| --- | --- |
| Enter | 시작, 선택한 결정 검토, 시연에서 승인 또는 재개 |
| ↑ ↓ | 결정 선택, 병목 목록 스크롤 |
| Page Up / Page Down | 작업 카드 목록 스크롤 |
| d / m / n | 카드 상세, 메모리, 누리 표시를 각각 전환 |
| Space | 애니메이션 켜기와 끄기 |
| t | 병목 원인과 메모리 보기 |
| ! / r | 시연에서 전체 멈춤, 시연 데이터 초기화 |
| ? / Esc | 조작법 보기, 돌아가기 |
| q / Ctrl+C | 종료 확인, 즉시 종료 |

100열 × 30행에서 일곱 단계와 에이전트별 메모리 예시를 함께 볼 수 있습니다. 창이 좁아지면 단계 이름을 줄이고, 더 작은 창에서는 현재 상태를 우선합니다. 48열 × 14행 미만에서는 크기 안내를 표시합니다. 한글이 두 칸으로 표시되는 고정폭 글꼴과 트루컬러 터미널을 권장합니다.

## 읽기 전용 모드와 정적 출력

```sh
cargo run --locked -p orch-tui --example maedeup -- --scenario home_running
cargo run --locked -p orch-tui --example maedeup -- --still
cargo run --locked -p orch-tui --example maedeup -- --dump 80x24
cargo test --locked -p orch-tui
```

- `--scenario`는 공식 모의 시나리오를 `EngineLink`로 열어 검증된 첫 상태를 보여 줍니다. 읽기 전용이라 승인, 멈춤, 초기화 동작은 비활성화됩니다.
- `--still`은 움직임을 끈 채 시작합니다. `--dump`는 지정한 크기의 홈을 색상 없는 텍스트로 한 번 출력합니다.
- 계약에서 제공하는 메모리 정보는 호스트별 여유 용량과 압박 상태입니다. 에이전트별 사용량은 시연에서만 예시로 표시합니다.

## 연결 지점

`maedeup::Maedeup::from_snapshot(link.snapshot())`으로 화면을 만들고, 동기화 상태가 바뀔 때 `refresh`에 새 값을 넘깁니다. `None`을 받으면 기존 행을 지우고 연결 대기를 표시합니다. 화면 소유자가 `key`, `set_tick`에 키 입력과 100밀리초 단위 시간을 전달한 뒤 `frame.render_widget(&ui, area)`로 그립니다. `moving()`이 거짓이면 입력이나 크기 변경을 기다릴 수 있습니다.

누리의 색, 표정과 고리 표현은 [nuri.rs](src/maedeup/nuri.rs)에 분리했습니다. 홈은 12열 × 6행, 시작 화면은 창 크기에 따라 최대 44열 × 24행을 사용합니다. 이 예제는 독립 실행용이며 기본 `orch` 명령의 실행 경로는 변경하지 않습니다.
