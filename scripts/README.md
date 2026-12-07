# scripts

## provision-remote-vm.sh

원격 Linux 호스트를 P0 측정용으로 한 번 준비하는 스크립트다(DESIGN §19.4 3번, §17.1, §17.2). 원격 호스트는 있는 사람만 쓰는 선택이고, 클라우드 VM이든 개인 서버든 SSH와 docker가 되는 Linux면 된다(사용자 결정 2026-12-06). 원격 호스트가 없으면 이 스크립트는 쓰지 않는다. P0 완료 기준 중 "원격 Linux 호스트가 있으면 MemAvailable·PSI 값을 작업자와 다른 계정으로 24시간 기록한다"(§14)에 필요한 것만 만든다. 작업자별 cgroup 값은 P1c 전에 본다(§14 P1c '시작 전 확인').

만드는 것은 넷이다.

- 측정 전용 시스템 계정 `orch-metrics`. 로그인 셸, 홈, 비밀번호, sudo, 자기 그룹 말고 다른 그룹이 없다. 작업자 계정이 아니어서 작업자가 측정값을 고칠 수 없다(§17.1).
- `/opt/agent-orchestrator/src`. `--src`에서 `orch/__init__.py`와 `orch/measure/*.py`만 복사한다. root 소유이고 디렉터리는 0755, 파일은 0644다. 심볼릭 링크가 있으면 멈춘다. 파일 해시는 `/opt/agent-orchestrator/MANIFEST.sha256`에 남는다.
- `/var/lib/orch-metrics`. `orch-metrics` 소유 0700이고 기록 파일이 여기 쌓인다.
- `orch-metrics-record.service`. `python3 -m orch.measure.record linux`로 5초마다 24시간 기록한다. 네트워크, 권한 상승, 쓰기 위치를 막아 두었고 부팅 때 저절로 켜지지 않는다.

SSH 설정, 방화벽, 기존 계정, docker, agy·claude 로그인은 건드리지 않는다. agy·claude는 `--probe`에서 `--version`만 부른다.

작업자 계정 풀(`orch-w*`, `agy-w*`), `AuthorizedKeysFile`, `orch-mgr`와 `orch-agent-ctl`·sudoers, rootless docker, AppArmor bwrap 프로필, 작업자 송신 차단은 P1c에서 이 스크립트에 더한다. 목록은 스크립트 머리 주석에 있다.

## 쓰는 순서

사람이 스크립트를 읽고 승인한 뒤 원격 호스트에서 저장소 루트를 기준으로 실행한다(§19.4).

```sh
bash scripts/provision-remote-vm.sh --probe > probe.txt   # root 필요 없음, 아무것도 바꾸지 않음
sudo bash scripts/provision-remote-vm.sh --dry-run        # 할 일만 출력
sudo bash scripts/provision-remote-vm.sh                  # 적용. 여러 번 돌려도 결과가 같다
sudo bash scripts/provision-remote-vm.sh --check          # PASS/FAIL. FAIL이 하나라도 있으면 종료 코드 1
sudo bash scripts/provision-remote-vm.sh --start          # 적용한 뒤 24시간 기록 시작
sudo bash scripts/provision-remote-vm.sh --stop           # 기록 중지
```

- `--src`를 주지 않으면 스크립트 옆의 `../src`를 쓴다.
- 기록은 `/var/lib/orch-metrics/p0-linux.jsonl`에 쌓인다. 맥으로 가져와 `python -m orch.measure.record summarize <파일>`로 요약한다.
- 작업자 서비스의 cgroup은 `--cgroup 'system.slice/<패턴>'`으로 넘긴다. 적용 때 준 `--python`, `--record-name`, `--hours`, `--interval`, `--cgroup`은 `MANIFEST.sha256` 옆의 `/opt/agent-orchestrator/apply-options`(root 0644, 비밀값 없음)에 남는다. 다음 적용, `--start`, `--check`는 다시 주지 않은 값을 이 파일에서 읽고, 값마다 어디서 왔는지 찍는다. `--check`에 적용 때와 다른 값을 주면 그 옵션 이름을 적은 FAIL 줄이 나온다.
- 기록 중에 코드나 유닛이 바뀌어도 서비스를 다시 띄우지 않는다. 안내가 나오면 기록을 끝내도 될 때 `--stop` 뒤 `--start`를 한다.
- 서비스는 죽어도 저절로 다시 뜨지 않는다. 다시 뜨면 같은 파일에 두 번째 기록이 몰래 이어 붙기 때문이다. `--check`에 `failed`로 나오면 사람이 `--start`로 다시 시작한다.

## --probe가 보는 것

OS와 커널, cgroup v2, PSI 파일(cpu의 `full` 줄 포함), MemAvailable, 스왑, python3 버전(3.12 이상), systemd 버전, 사용자 네임스페이스와 AppArmor 제한, bubblewrap·socat 유무와 실제 동작, peercheck가 쓰는 `ps` 인자 그대로의 실행 결과, 계정별 D-Bus 세션 버스 경로, 설치된 agy·claude 버전이다.

- bwrap과 user namespace 시험은 일반 계정으로 돌릴 때만 뜻이 있다. root로 돌리면 건너뛴다.
- agy 토큰 저장 위치(원격에서 agy를 돌릴 때 P1c 전에 확인할 항목, §14 P1c '시작 전 확인')를 보려면 agy에 로그인할 계정을 `--probe-user <계정>`으로 준다. 토큰 파일은 읽지 않고 `/run/user/<uid>/bus` 같은 경로만 본다.

## 종료 코드

| 코드 | 뜻 |
|---|---|
| 0 | 성공 |
| 1 | 실패, 또는 `--check`에 FAIL이 있음 |
| 2 | 인자 오류, 또는 bash가 4.4보다 낮음 |
| 3 | Linux가 아님(적용, `--check`, `--start`, `--stop`) |
| 4 | Ubuntu나 Debian이 아님. `--force-distro`로 넘길 수 있다 |
| 5 | root가 아님 |

## 시험

`tests/test_provision_script.py`가 문법, shellcheck, `--probe`, `--dry-run --root <임시 디렉터리>`, `--check --root <임시 디렉터리>`를 맥에서도 돌린다. `--root`를 주면 유닛 파일과 코드 사본을 그 디렉터리에만 그려서 내용을 확인할 수 있다. 실제 적용과 서비스 동작은 VM에서만 확인된다.
