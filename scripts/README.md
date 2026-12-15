# scripts

## provision-remote-vm.sh

원격 Linux 호스트를 P0 측정용으로 한 번 준비하는 스크립트다(DESIGN §19.4 3번, §17.1, §17.2). 원격 호스트는 있는 사람만 쓰는 선택이고, 클라우드 VM이든 개인 서버든 SSH와 docker가 되는 Linux면 된다(사용자 결정 2026-12-06). 원격 호스트가 없으면 이 스크립트는 쓰지 않는다. P0 완료 기준 중 "원격 Linux 호스트가 있으면 MemAvailable·PSI 값을 작업자와 다른 계정으로 24시간 기록한다"(§14)에 필요한 것만 만든다. 작업자별 cgroup 값은 P1c 전에 본다(§14 P1c '시작 전 확인').

만드는 것은 넷이다.

- 측정 전용 시스템 계정 `orch-metrics`. 로그인 셸, 홈, 비밀번호, sudo, 자기 그룹 말고 다른 그룹이 없다. 작업자 계정이 아니어서 작업자가 측정값을 고칠 수 없다(§17.1).
- `/opt/agent-orchestrator/src`. `--src`에서 `orch/__init__.py`와 `orch/measure/*.py`만 복사한다. root 소유이고 디렉터리는 0755, 파일은 0644다. 심볼릭 링크가 있으면 멈춘다. 파일 해시는 `/opt/agent-orchestrator/MANIFEST.sha256`에 남는다.
- `/var/lib/orch-metrics`. `orch-metrics` 소유 0700이고 기록 파일이 여기 쌓인다.
- `orch-metrics-record.service`. `python3 -m orch.measure.record linux`로 5초마다 24시간 기록한다. 네트워크, 권한 상승, 쓰기 위치를 막아 두었고 부팅 때 저절로 켜지지 않는다. `ExecStart=`에는 `--python`이 가리키는 실제 파일 경로(예: `/usr/bin/python3`가 아니라 `/usr/bin/python3.12`)가 들어간다. 그 파일과, `/`부터 그 파일까지 거치는 디렉터리와 심볼릭 링크가 모두 root 소유이고 그룹·다른 사용자가 쓸 수 없을 때만 적용한다. 그래서 나중에 누가 링크를 바꿔도 서비스가 실행하는 파일은 바뀌지 않는다. 대신 배포판이 파이썬을 올려 `python3` 링크가 다른 파일을 가리키게 되면 적용을 다시 해야 한다. 그 전까지 `--check`는 유닛 내용이 다르다고 FAIL을 낸다. 가상환경의 `bin/python`을 주면 링크를 따라간 원래 인터프리터가 들어가서 가상환경에 설치한 패키지는 쓰이지 않는다. 기록 프로그램은 표준 라이브러리만 쓰므로 문제는 없다.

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
- 작업자 서비스의 cgroup은 `--cgroup 'system.slice/<패턴>'`으로 넘긴다. 패턴은 `-`로 시작할 수 없고, 유닛에는 `--cgroup=<패턴>` 꼴로 들어간다. 기록 프로그램이 패턴을 옵션으로 잘못 읽지 않게 하려는 것이다.
- 적용 때 준 `--python`, `--record-name`, `--hours`, `--interval`, `--cgroup`은 `MANIFEST.sha256` 옆의 `/opt/agent-orchestrator/apply-options`(root 0644, 비밀값 없음)에 남는다. 다음 적용, `--start`, `--check`는 다시 주지 않은 값을 이 파일에서 읽고, 값마다 어디서 왔는지 찍는다. `--check`에 적용 때와 다른 값을 주면 그 옵션 이름을 적은 FAIL 줄이 나온다. 이 파일은 OS·root 확인을 마친 뒤에만 읽는다. 파일이나 그 위 디렉터리가 root 소유가 아니거나 그룹·다른 사용자가 쓸 수 있으면, 또는 심볼릭 링크이면, 기본값으로 넘어가지 않고 멈춘다. 누가 바꿨는지 확인한 뒤 손으로 고치거나 지운다.
- `--check`는 서비스 추가 설정 파일(drop-in)도 본다. 이 서비스 전용 파일(`orch-metrics-record.service.d/`, `orch-` 접두 디렉터리, `systemctl set-property`가 만든 파일)이 있으면 FAIL이다. 배포판이 모든 서비스에 거는 공통 파일(`service.d/`)은 INFO로 적기만 한다. 대신 systemd가 실제로 쓰는 `ExecStart`, `Environment`, `EnvironmentFiles`, `PassEnvironment`를 적용이 쓸 값과 비교하므로, 공통 파일이 실행 명령이나 환경을 바꾸면 그것도 FAIL로 나온다.
- 적용 중에 실패하거나 중간에 끊겨도 임시 파일(`.orch-provision.*`, `--probe`의 임시 HOME)은 남지 않는다.
- 기록 중에 코드나 유닛이 바뀌어도 서비스를 다시 띄우지 않는다. 안내가 나오면 기록을 끝내도 될 때 `--stop` 뒤 `--start`를 한다.
- 서비스는 죽어도 저절로 다시 뜨지 않는다. 다시 뜨면 같은 파일에 두 번째 기록이 몰래 이어 붙기 때문이다. `--check`에 `failed`로 나오면 사람이 `--start`로 다시 시작한다.

## --probe가 보는 것

OS와 커널, cgroup v2, PSI 파일(cpu의 `full` 줄 포함), MemAvailable, 스왑, python3 버전(3.12 이상), systemd 버전, 사용자 네임스페이스와 AppArmor 제한, bubblewrap·socat 유무와 실제 동작, peercheck가 쓰는 `ps` 인자 그대로의 실행 결과, 계정별 D-Bus 세션 버스 경로, 설치된 agy·claude 버전이다.

- bwrap과 user namespace 시험은 일반 계정으로 돌릴 때만 뜻이 있다. root로 돌리면 건너뛴다.
- root로 돌리면 다른 계정이 바꿀 수 있는 프로그램은 실행하지 않는다. python3, bwrap, socat, claude, agy 가운데 파일이나 거치는 디렉터리·링크가 root 전용이 아닌 것은 경로만 적고 버전 칸에 `skipped(root, <이유>)`를 쓴다. 스크립트가 쓰는 보조 명령도 마찬가지다. PATH의 디렉터리가 root 전용인지 가리는 데 쓰는 `stat`, `readlink`는 시스템 디렉터리(`/usr/sbin`, `/usr/bin`, `/sbin`, `/bin`)의 것을 쓰고, `awk`, `timeout` 같은 나머지는 PATH 중 root 전용 디렉터리에서만 찾는다. 뺀 디렉터리는 `probe.root_path_dropped`에 적는다. 다만 스크립트를 돌리는 bash와 그 bash가 받은 환경은 스크립트가 고를 수 없다. 환경에 든 `BASH_ENV`는 스크립트보다 먼저 돌고, 내보낸 셸 함수는 같은 이름의 명령(`stat` 등) 대신 돈다. 그래서 root로 돌릴 때는 `sudo bash scripts/provision-remote-vm.sh --probe`처럼 부른다. sudo는 root의 PATH(`secure_path`)에서 bash를 찾고 환경도 새로 만든다. `-` 없이 쓴 `su`처럼 호출한 사람의 환경을 그대로 넘기면 이 보장이 없다.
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
