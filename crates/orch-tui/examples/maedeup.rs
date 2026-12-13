//! Offline design preview and read-only socket or scenario monitoring.
#[path = "maedeup/live.rs"]
mod live;
use orch_mock::{MockEngine, scenario_names};
use orch_tui::{
    link::{EngineLink, LinkError, Sync},
    maedeup::{Maedeup, Preferences, metrics::LocalAgents},
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    layout::Size,
    text::Span,
};
use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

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

fn dimensions(value: &str) -> Option<(u16, u16)> {
    let (cols, rows) = value.split_once('x')?;
    let size = (cols.parse().ok()?, rows.parse().ok()?);
    matches!(size, (1..=500, 1..=200)).then_some(size)
}

fn dump(mut ui: Maedeup, (width, height): (u16, u16)) -> io::Result<()> {
    ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let mut terminal =
        Terminal::new(TestBackend::new(width, height)).expect("infallible test backend");
    terminal
        .draw(|f| f.render_widget(&ui, f.area()))
        .expect("infallible test backend");
    let buffer = terminal.backend().buffer();
    let mut out = io::stdout().lock();
    for y in 0..height {
        let mut row = String::new();
        let mut x = 0;
        while x < width {
            let symbol = buffer[(x, y)].symbol();
            row.push_str(symbol);
            // Omit the continuation cell of each wide glyph, including Hangul.
            x += Span::raw(symbol).width().max(1) as u16;
        }
        if let Err(error) = writeln!(out, "{}", row.trim_end()) {
            // A downstream pager may have finished reading the frame early.
            if error.kind() == io::ErrorKind::BrokenPipe {
                break;
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Keep display preferences separate from engine data and project files.
fn config_home() -> io::Result<PathBuf> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("홈 경로가 없습니다. --no-save로 실행하세요."))?
        .canonicalize()?;
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    if home.starts_with(checkout) {
        return Err(io::Error::other(
            "저장소 안에는 화면 설정을 저장할 수 없습니다. --no-save로 실행하세요.",
        ));
    }
    Ok(home)
}

fn config_path(home: &Path, create: bool) -> io::Result<PathBuf> {
    let mut path = home.to_owned();
    for dir in [".config", "agent-orchestrator"] {
        path.push(dir);
        match path.symlink_metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::other(
                    "설정 폴더가 일반 디렉터리가 아닙니다. --no-save로 실행하세요.",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if create {
                    let mut dir = fs::DirBuilder::new();
                    #[cfg(unix)]
                    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
                    dir.create(&path)?;
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(path.join("maedeup.json"))
}

fn read_config(path: &Path) -> io::Result<Option<String>> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() && m.len() <= 16 * 1024 => fs::read_to_string(path).map(Some),
        Ok(_) => Err(io::Error::other(
            "일반 설정 파일만 읽을 수 있습니다. --no-save로 실행하세요.",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn save_config(home: &Path, original: Option<&str>, prefs: Preferences) -> io::Result<()> {
    let path = config_path(home, true)?;
    let temp = path.with_file_name(format!(".maedeup-{}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    let result = (|| {
        writeln!(file, "{}", prefs.to_json())?;
        file.sync_all()?;
        drop(file);
        // A second session or editor may have changed this file since launch.
        if read_config(&path)?.as_deref() != original {
            return Err(io::Error::other(
                "실행 중 화면 설정 파일이 바뀌어 기존 파일을 유지했습니다.",
            ));
        }
        fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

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

fn run(
    mut ui: Maedeup,
    agents: &LocalAgents,
    save: bool,
    still: bool,
    mut replay: Option<EngineLink<MockEngine>>,
    observer: Option<live::Observer>,
) -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "터미널에서 실행하거나 --dump 100x30을 사용하세요.",
        ));
    }
    let home = save.then(config_home).transpose()?;
    let original = if let Some(home) = &home {
        read_config(&config_path(home, false)?)?
    } else {
        None
    };
    let initial = original
        .as_deref()
        .map(Preferences::from_json)
        .transpose()
        .map_err(|e| io::Error::other(format!("{e} --no-save로 임시 실행할 수 있습니다.")))?
        .unwrap_or_default();
    ui.set_preferences(Preferences {
        animate: initial.animate && !still,
        ..initial
    });
    let mut feed = observer.map(live::Observer::start).transpose()?;
    if feed.is_some() {
        ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }
    let mut temporary_still = still;
    let start = Instant::now();
    let tick = || (start.elapsed().as_millis() / 100) as u64;
    let mut next = (!agents.is_empty()).then_some(start);
    let mut elapsed = 0;
    ratatui::run(|terminal| -> io::Result<()> {
        loop {
            if let Some(feed) = feed.as_mut() {
                feed.poll(&mut ui);
            }
            if next.is_some_and(|deadline| deadline <= Instant::now()) {
                ui.set_local_memory(agents.sample());
                next = Some(Instant::now() + Duration::from_secs(2));
            }
            if let Some(link) = &mut replay {
                let now = start.elapsed().as_secs();
                if now > elapsed {
                    advance(link, &mut ui, (now - elapsed) as f64)?;
                    elapsed = now;
                }
                if link.snapshot().is_none() || link.client_mut().finished() {
                    replay = None;
                }
            }
            ui.set_tick(tick());
            let drawn = terminal.draw(|f| f.render_widget(&ui, f.area()))?.area;
            // Block indefinitely on idle pages without active measurements.
            let wait = if ui.moving() {
                Some(Duration::from_millis(100))
            } else {
                next.map(|deadline| deadline.saturating_duration_since(Instant::now()))
            };
            let wait = if replay.is_some() {
                let until = (start + Duration::from_secs(elapsed + 1))
                    .saturating_duration_since(Instant::now());
                Some(wait.unwrap_or(until).min(until))
            } else {
                wait
            };
            let wait = if feed.is_some() {
                let quantum = Duration::from_millis(250);
                Some(wait.unwrap_or(quantum).min(quantum))
            } else {
                wait
            };
            if let Some(timeout) = wait
                && !event::poll(timeout)?
            {
                continue;
            }
            if let Event::Key(key) = event::read()? {
                // A key can reach us before the resize notification does. Don't
                // accept it against a stale decision layout, even in demo mode.
                if terminal.size()? != Size::from(drawn) {
                    continue;
                }
                ui.set_tick(tick());
                let animated = ui.preferences().animate;
                if ui.key(key) {
                    return Ok(());
                }
                temporary_still &= animated == ui.preferences().animate;
            }
        }
    })?;
    let mut prefs = ui.preferences();
    if temporary_still {
        prefs.animate = initial.animate;
    }
    if let Some(home) = home
        && prefs != initial
    {
        save_config(&home, original.as_deref(), prefs)?;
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
    let observer = socket.map(|path| live::Observer::new(path, map));
    let mut replay = None;
    let mut ui = if observer.is_some() {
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
                    replay = Some(link);
                }
                view
            }
            Err(LinkError::Offline) => Maedeup::scenario(None),
            Err(e) => return Err(format!("모의 상태를 읽을 수 없습니다 ({e:?}).").into()),
        }
    } else {
        Maedeup::demo()
    };
    match size {
        Some(size) => {
            if let Some(mut client) = observer {
                client.sample().apply(&mut ui);
            }
            if !agents.is_empty() {
                ui.set_local_memory(agents.sample());
            }
            dump(ui, size)?;
        }
        None => run(ui, &agents, save, still, replay, observer)?,
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn save_is_private_and_preserves_an_external_edit_or_symlink() -> io::Result<()> {
        let home = env::temp_dir().join(format!("maedeup-config-test-{}", std::process::id()));
        fs::create_dir(&home)?;
        let path = config_path(&home, false)?;
        assert!(!home.join(".config").exists());
        let prefs = Preferences::default();
        save_config(&home, None, prefs)?;
        let original = read_config(&path)?.unwrap();
        assert_eq!(Preferences::from_json(&original), Ok(prefs));
        for file in [&path, path.parent().unwrap(), &home.join(".config")] {
            assert_eq!(file.metadata()?.permissions().mode() & 0o077, 0);
        }
        fs::write(&path, "changed")?;
        assert!(save_config(&home, Some(&original), prefs).is_err());
        assert_eq!(fs::read_to_string(&path)?, "changed");

        let other = home.join("other.json");
        fs::rename(&path, &other)?;
        symlink(&other, &path)?;
        assert!(read_config(&path).is_err());
        assert!(save_config(&home, None, prefs).is_err());
        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(&other)?, "changed");
        fs::remove_dir_all(home)
    }
}
