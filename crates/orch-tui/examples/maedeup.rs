//! Offline design preview and read-only socket or scenario monitoring.
use orch_mock::{MockEngine, scenario_names};
use orch_tui::{
    link::{EngineLink, LinkError, Sync},
    maedeup::{
        Maedeup,
        metrics::LocalAgents,
        terminal::{self, Observer, Options, Replay, dimensions},
    },
};

use std::{env, io, path::PathBuf};

const HELP: &str = "cargo run --locked -p orch-tui --example maedeup -- [옵션]
  --socket 경로              로컬 엔진의 상태를 읽기 전용으로 주기적으로 확인
  --agent-map 경로           런처의 실행·시도별 PID 파일과 연결 (--socket 전용)
  --scenario home_running   공식 모의 시나리오의 첫 상태를 읽기 전용으로 표시
  --at 15                   모의 시나리오의 15초 시점에서 시작
  --play                    모의 이벤트를 시간 순서대로 재생
  --agent-pid X1=1234       지정한 로컬 프로세스의 메모리 측정 (여러 번 지정 가능)
  --still                   이번 실행에서 움직임을 끈 채 시작
  --no-save                 기본 설정으로 시작하고 변경 사항을 저장하지 않음
  --dump 100x30             지정한 열과 행으로 홈을 한 번 출력하고 종료
  -h, --help                도움말
기본 화면은 예시 데이터로 동작합니다. Enter로 시작하고 o로 화면 설정, ?로 조작법을 확인하세요.";

// Drive the official mock through the same validated event path as a live
// client. No UI label is ever used as a query or an action target.
fn advance(link: &mut EngineLink<MockEngine>, ui: &mut Maedeup, seconds: f64) -> io::Result<()> {
    link.client_mut()
        .advance(seconds)
        .map_err(|e| io::Error::other(format!("시나리오 재생 오류 ({e})")))?;
    match link.poll() {
        Ok(Sync::Events(0)) => {}
        Ok(_) => ui.refresh(link.snapshot()),
        Err(LinkError::Offline) => ui.refresh(None),
        Err(e) => return Err(io::Error::other(format!("모의 이벤트 동기화 오류 ({e:?})"))),
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let (mut scenario, mut size, mut still) = (None, None, false);
    let mut agents = LocalAgents::default();
    let (mut socket, mut map) = (None, None);
    let mut save = true;
    let (mut at, mut play) = (None, false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--still" => still = true,
            "--no-save" => save = false,
            "--play" => play = true,
            "--at" if at.is_none() => {
                at = Some(
                    args.next()
                        .ok_or("시작 시점이 필요합니다.")?
                        .parse::<u32>()
                        .map_err(|_| "시작 시점은 0 이상의 정수로 입력하세요.")?,
                )
            }
            "--agent-pid" => agents.add(
                &args
                    .next()
                    .ok_or("X1=1234 형식의 이름과 PID가 필요합니다.")?,
            )?,
            "--socket" if socket.is_none() => {
                socket = Some(PathBuf::from(
                    args.next().ok_or("엔진 소켓 경로를 지정하세요.")?,
                ))
            }
            "--agent-map" if map.is_none() => {
                map = Some(PathBuf::from(
                    args.next().ok_or("런처의 PID 파일 경로를 지정하세요.")?,
                ))
            }
            "--scenario" if scenario.is_none() => {
                let name = args.next().ok_or("시나리오 이름이 필요합니다.")?;
                if !scenario_names()?.contains(&name) {
                    return Err("home_running 같은 공식 시나리오 이름을 지정하세요.".into());
                }
                scenario = Some(name);
            }
            "--dump" if size.is_none() => {
                size = Some(
                    args.next()
                        .as_deref()
                        .and_then(dimensions)
                        .ok_or("1x1부터 500x200까지 100x30 형식으로 지정하세요.")?,
                );
            }
            _ => return Err(HELP.into()),
        }
    }
    if scenario.is_none() && (at.is_some() || play) {
        return Err("--at과 --play에는 --scenario가 필요합니다.".into());
    }
    if size.is_some() && play {
        return Err("정적 출력에는 --play 대신 --at으로 시점을 선택하세요.".into());
    }
    if socket.is_some() && (!cfg!(unix) || scenario.is_some()) {
        return Err("--socket은 Unix에서 시나리오와 별도로 사용하세요.".into());
    }
    if map.is_some() && (socket.is_none() || !agents.is_empty()) {
        return Err(
            "--agent-map은 --socket과 함께 사용하며 --agent-pid와 함께 쓸 수 없습니다.".into(),
        );
    }
    let observer = socket.map(|path| Observer::new(path, map));
    let mut replay: Option<Replay> = None;
    let ui = if observer.is_some() {
        Maedeup::from_snapshot(None)
    } else if let Some(name) = scenario {
        let mut link = EngineLink::new(MockEngine::load(&name)?);
        match link.connect() {
            Ok(_) => {
                let mut view = Maedeup::scenario(link.snapshot());
                if let Some(secs) = at {
                    advance(&mut link, &mut view, f64::from(secs))?;
                }
                if play && link.snapshot().is_some() {
                    replay = Some(Box::new(move |ui, seconds| {
                        advance(&mut link, ui, seconds)?;
                        Ok(link.snapshot().is_none() || link.client_mut().finished())
                    }));
                }
                view
            }
            Err(LinkError::Offline) => Maedeup::scenario(None),
            Err(e) => return Err(format!("모의 상태를 읽을 수 없습니다 ({e:?}).").into()),
        }
    } else {
        Maedeup::demo()
    };

    terminal::run(
        ui,
        &agents,
        Options {
            dump: size,
            no_save: !save,
            still,
            ..Default::default()
        },
        replay,
        observer,
    )?;
    Ok(())
}
